//! The host side of the interfaces of plugin API 1.8.
//!
//! - `ui3.set-status-icon`: `ui2.set-status-icon` with the icon `branch`
//!   (the same checks and the same choice, [`PluginCtx::set_icon`]), for
//!   components and services.
//! - `own-program.open` (services only): the plugin's own program in a
//!   pane. The plugin gives arguments, never a program: the path is the
//!   one the host started the service from ([`PluginShared::program`]).
//!   Only for plugins that come with the terminal, since the pane runs
//!   outside the plugin's sandbox. The window never hands the path to a
//!   session that runs elsewhere (`PluginRequest::OpenPane`'s `own`).
//! - `git.pane-state` (services only): the state of the repository a
//!   pane's folder is in. The folder is what a program in the pane
//!   reported, so it is hostile: it is used only when the report names
//!   this computer ([`PaneFolder::Here`]), and everything about git (which
//!   repository, whether git may run in it, the command line, environment
//!   and limits) is the git-reading crate's. The plugin gets facts, never
//!   git's output. At most one read at a time and [`CALLS_PER_SECOND`]
//!   calls a second for each plugin. It runs on the call's own thread.
//!
//! [`PluginShared::program`]: crate::env::PluginShared::program

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crabitty_core::layout::PaneId;
use crabitty_core::plugins::{PaneFolder, StatusIcon as CoreIcon};
use crabitty_gitread::config::Judgement;
use crabitty_gitread::find::{self, Head};
use crabitty_gitread::run::{self, Finder, FolderState, Limits, RunError, Runner};
use crabitty_gitread::status::Status;
use crabitty_plugin_api::{Capability, TrustLevel};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::own as ro;
use crabitty_plugin_rpc::value::Value;

use crate::bindings::plugin::crabitty::plugin::{terminal, types, ui3};
use crate::caps::Check;
use crate::ctx::PluginCtx;
use crate::env::lock;
use crate::limits::RateLimiter;
use crate::sanitize;

type Error = types::Error;
type R<T> = Result<T, Error>;

/// `git.pane-state` calls a second for one plugin.
pub const CALLS_PER_SECOND: u32 = 4;
/// Most characters of a branch's name, and of what it follows.
pub const MAX_BRANCH: usize = 256;
/// Most characters of the repository's folder.
const MAX_ROOT: usize = 4096;
/// Characters of a commit.
const COMMIT: usize = 12;

// --------------------------------------------------------------- the icon

/// The core's icon for the WIT's.
pub fn core_icon(i: ui3::StatusIcon) -> CoreIcon {
    use ui3::StatusIcon as W;
    match i {
        W::Check => CoreIcon::Check,
        W::Cross => CoreIcon::Cross,
        W::Robot => CoreIcon::Robot,
        W::Shield => CoreIcon::Shield,
        W::Record => CoreIcon::Record,
        W::Plug => CoreIcon::Plug,
        W::People => CoreIcon::People,
        W::Lock => CoreIcon::Lock,
        W::Alert => CoreIcon::Alert,
        W::Bell => CoreIcon::Bell,
        W::Search => CoreIcon::Search,
        W::Branch => CoreIcon::Branch,
    }
}

/// The WIT's icon for the channel's (the same case, by name).
pub fn wit_icon(i: ro::StatusIcon) -> ui3::StatusIcon {
    use ro::StatusIcon as C;
    use ui3::StatusIcon as W;
    match i {
        C::Check => W::Check,
        C::Cross => W::Cross,
        C::Robot => W::Robot,
        C::Shield => W::Shield,
        C::Record => W::Record,
        C::Plug => W::Plug,
        C::People => W::People,
        C::Lock => W::Lock,
        C::Alert => W::Alert,
        C::Bell => W::Bell,
        C::Search => W::Search,
        C::Branch => W::Branch,
    }
}

impl ui3::Host for PluginCtx {
    fn set_status_icon(
        &mut self,
        item: String,
        window: Option<u64>,
        icon: Option<ui3::StatusIcon>,
        short: Option<String>,
    ) -> R<()> {
        self.set_icon(item, window, icon.map(core_icon), short)
    }
}

// -------------------------------------------------------- the own program

impl PluginCtx {
    /// `own-program.open`.
    pub(crate) fn open_own_program(
        &mut self,
        args: Vec<String>,
        cwd: Option<String>,
        placement: terminal::Placement,
        window: Option<u64>,
    ) -> R<u64> {
        self.no_ui()?;
        if self.shared.trust != TrustLevel::Bundled {
            return Err(Error::Denied(
                "own-program.open (only for plugins that come with the terminal)".into(),
            ));
        }
        let Some(program) = self.shared.program.get().and_then(|p| p.to_str()) else {
            return Err(Error::Unsupported(
                "the plugin has no program to open in a pane".into(),
            ));
        };
        let name = Path::new(program)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        match self.shared.grants.pane_open(Some(name)) {
            Check::Granted => {}
            Check::Denied(n) => return Err(Error::Denied(n)),
            Check::Ask => return Err(Error::Denied("pane.open".into())),
        }
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push(program.to_owned());
        argv.extend(args);
        crate::ctx::check_argv(&argv)?;
        if let Some(cwd) = &cwd {
            crate::ctx::open_folder_check(cwd, false)?;
        }
        self.open_pane(
            terminal::OpenRequest {
                profile: None,
                argv: Some(argv),
                cwd,
                placement,
                window,
            },
            true,
        )
    }
}

// ---------------------------------------------------- a pane's repository

/// Where reading a folder finds what it needs besides the folder.
#[derive(Clone, Debug)]
pub struct GitPlaces {
    /// The home folder given to git.
    pub home: PathBuf,
    /// The host's own empty folder, given to git as its hooks folder.
    pub empty: PathBuf,
}

/// What was found out about a folder's repository.
#[derive(Clone, Debug)]
pub struct Seen {
    /// The top folder of its work tree.
    pub root: PathBuf,
    /// `HEAD`, read without git.
    pub head: Head,
    /// What git said, when it was asked and answered.
    pub status: Option<Status>,
    /// Why there is no `status`: one of [`ro::why_not`].
    pub why_not: Option<&'static str>,
    /// Whether a git was started for it (the capability log tells only
    /// what happened).
    pub started: bool,
}

/// Reads the repository a folder is in (`None`: in none). A value, so
/// that tests of the rules around it need neither git nor a repository.
pub type ReadFolder = dyn Fn(&GitPlaces, &Path) -> Option<Seen> + Send + Sync;

/// One plugin instance's `git.pane-state` calls.
pub struct GitCalls {
    rate: Mutex<RateLimiter>,
    running: AtomicBool,
    read: Arc<ReadFolder>,
}

impl std::fmt::Debug for GitCalls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitCalls").finish_non_exhaustive()
    }
}

impl Default for GitCalls {
    fn default() -> Self {
        Self::with(Arc::new(read_folder))
    }
}

impl GitCalls {
    /// Calls that read folders with `read`.
    pub fn with(read: Arc<ReadFolder>) -> Self {
        Self {
            rate: Mutex::new(RateLimiter::new(CALLS_PER_SECOND)),
            running: AtomicBool::new(false),
            read,
        }
    }
}

/// Lets the next call in when this one ends, however it ends.
struct Running<'a>(&'a AtomicBool);

impl<'a> Running<'a> {
    fn start(flag: &'a AtomicBool) -> Option<Self> {
        (!flag.swap(true, Ordering::AcqRel)).then_some(Self(flag))
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Makes `dir` a folder of this account's alone and says whether it is
/// empty: whatever lies in git's hooks folder would run.
pub fn empty_folder(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    // The folder itself, not what a link of its name points at.
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(std::io::Error::other("it is not a folder"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    if std::fs::read_dir(dir)?.next().is_some() {
        return Err(std::io::Error::other("it is not empty"));
    }
    Ok(())
}

/// [`ReadFolder`] with git.
fn read_folder(places: &GitPlaces, folder: &Path) -> Option<Seen> {
    // Without git, or without a safe hooks folder for it: what the files
    // alone tell.
    let files_only = |why: &'static str| {
        let repo = find::enclosing(folder)?;
        Some(Seen {
            head: find::head(&repo),
            root: repo.root,
            status: None,
            why_not: Some(why),
            started: false,
        })
    };
    // Nothing goes first: the host never looks for git on a `PATH`.
    let Some(git) = Finder::default().find() else {
        return files_only(ro::why_not::NO_GIT);
    };
    if empty_folder(&places.empty).is_err() {
        return files_only(ro::why_not::FAILED);
    }
    let runner = Runner {
        git,
        empty_dir: places.empty.clone(),
        home: places.home.clone(),
        cancel: run::Cancel::never(),
    };
    run::folder_state(&runner, folder, Limits::HOST).map(seen_of)
}

/// What the reading crate found, with the reason a plugin is told.
fn seen_of(s: FolderState) -> Seen {
    let why_not = match (&s.status, &s.judgement, &s.error) {
        (Some(_), _, _) => None,
        (None, Judgement::NotPlain { .. }, _) | (None, _, Some(RunError::NotPlain(_))) => {
            Some(ro::why_not::SETTINGS)
        }
        (None, _, Some(RunError::TimedOut)) => Some(ro::why_not::TIMED_OUT),
        (None, _, _) => Some(ro::why_not::FAILED),
    };
    // Settings that are not plain are found before git is started.
    let started = match &s.error {
        None => s.status.is_some(),
        Some(RunError::NotPlain(_) | RunError::Start(_)) => false,
        Some(_) => true,
    };
    Seen {
        root: s.repo.root,
        head: s.head,
        status: s.status,
        why_not,
        started,
    }
}

/// A name from the repository as a plugin gets it: one line, bounded;
/// nothing when nothing is left of it.
fn name(s: &str) -> Option<String> {
    Some(sanitize::line(s, MAX_BRANCH)).filter(|s| !s.trim().is_empty())
}

/// The first characters of a commit; nothing when it is no commit.
fn commit(oid: &str) -> Option<String> {
    (oid.len() >= COMMIT && oid.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| oid[..COMMIT].to_owned())
}

/// The record of what was seen.
fn record_of(seen: Seen) -> ro::RepositoryState {
    let mut out = ro::RepositoryState {
        root: sanitize::line(&seen.root.to_string_lossy(), MAX_ROOT),
        state_read: seen.status.is_some(),
        why_not: seen.why_not.map(str::to_owned),
        ..ro::RepositoryState::default()
    };
    match &seen.head {
        Head::Branch(b) => out.branch = name(b),
        Head::Detached(oid) => out.commit = commit(oid),
        Head::Unknown => {}
    }
    if let Some(s) = seen.status {
        // git's own word on both, when it was asked.
        out.branch = s.branch.as_deref().and_then(name);
        out.commit = match out.branch {
            Some(_) => None,
            None => s.oid.as_deref().and_then(commit),
        };
        out.follows = s.follows.as_deref().and_then(name);
        (out.ahead, out.behind) = s.ahead_behind.unzip();
        out.staged = s.staged;
        out.changed = s.changed;
        out.untracked = s.untracked;
        out.conflicts = s.conflicts;
        out.stashes = s.stashes;
    }
    out
}

impl PluginCtx {
    /// `git.pane-state`.
    pub(crate) fn repository_of_pane(&mut self, pane: u64) -> R<Option<ro::RepositoryState>> {
        if self.shared.env.mode.is_headless() {
            return Err(Error::Unsupported(
                "not available in the session daemon".into(),
            ));
        }
        self.need(Capability::TerminalInfo)?;
        // The grant set holds only what the plugin's trust allows.
        let git = |c: &Capability| matches!(c, Capability::ProcessSpawn { programs } if programs.iter().any(|p| p == "git"));
        if !self.shared.grants.holds(git) {
            self.shared
                .env
                .services
                .capability_log
                .denied(&self.shared.id, "process.spawn", "git");
            return Err(Error::Denied("process.spawn:git".into()));
        }
        let shared = self.shared.clone();
        if !lock(&shared.git.rate).allow() {
            return Err(Error::Limited);
        }
        let Some(_running) = Running::start(&shared.git.running) else {
            return Err(Error::Limited);
        };
        self.used("terminal.info", &pane.to_string());
        let folder = match shared.env.panes.pane_folder(PaneId(pane)) {
            None => return Err(Error::Gone),
            Some(PaneFolder::Unknown) => {
                return Err(Error::Unsupported(
                    "the folder of this pane is not known".into(),
                ));
            }
            Some(PaneFolder::Elsewhere) => {
                return Err(Error::Unsupported(
                    "the folder of this pane is not one of this computer".into(),
                ));
            }
            Some(PaneFolder::Here(f)) => f,
        };
        let places = GitPlaces {
            home: shared
                .env
                .services
                .service
                .home
                .clone()
                .unwrap_or_else(crate::service_broker::default_home),
            // Under the host's cache folder, which no plugin's file grant
            // reaches.
            empty: shared.env.layout.cache.join("plugins").join("git-no-hooks"),
        };
        let seen = (shared.git.read)(&places, &folder);
        // Not for a folder in no repository, nor for one whose state was
        // read from its files alone.
        if seen.as_ref().is_some_and(|s| s.started) {
            self.used("process.spawn", "git");
        }
        Ok(seen.map(record_of))
    }
}

/// Runs the API 1.8 host call `name` of a service
/// (`plugin_rpc::own::names::HOST`). `None` when `name` is not one of them.
pub fn dispatch(c: &mut PluginCtx, name: &str, args: &[u8]) -> Option<Response> {
    use ui3::Host as _;
    fn run<A: Value, T: Value>(name: &str, args: &[u8], f: impl FnOnce(A) -> T) -> Response {
        match A::from_bytes(args) {
            Ok(a) => Response::Returned(f(a).to_bytes()),
            Err(e) => Response::Failed(format!("{name}: {e}")),
        }
    }
    // `types::Error` and `terminal::Placement` have the channel encodings
    // of `WitError` and `hosts::Placement` (`crate::service_calls`).
    type OpenArgs = (
        Vec<String>,
        Option<String>,
        terminal::Placement,
        Option<u64>,
    );
    Some(match name {
        ro::names::OPEN_OWN_PROGRAM => run(name, args, |(a, cwd, p, w): OpenArgs| {
            c.open_own_program(a, cwd, p, w)
        }),
        ro::names::PANE_STATE => run(name, args, |(p,): ro::PaneStateArgs| {
            c.repository_of_pane(p)
        }),
        ro::names::SET_STATUS_ICON => run(name, args, |(i, w, icon, s): ro::SetStatusIconArgs| {
            c.set_status_icon(i, w, icon.map(wit_icon), s)
        }),
        _ => return None,
    })
}

#[cfg(test)]
mod tests;
