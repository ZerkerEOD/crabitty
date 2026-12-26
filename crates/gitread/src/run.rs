//! Finding git, building every command line and environment, and running
//! it with limits. No other code of the product starts git.
//!
//! Every command goes the same way: the folder must still be the
//! repository it was, its config is judged, the command line and a cleared
//! environment are built here, and git runs with standard input closed,
//! its output read through pipes, and a limit on time and output
//! (`run/process.rs`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::config::{self, Judgement};
use crate::find::{self, Repo};
use crate::status::{self, Status};
use crate::worktree::{self, Listed};

mod process;

use process::Done;

/// Where the caller runs, which decides how git is found.
#[derive(Clone, Debug, Default)]
pub struct Finder {
    /// Folders tried first, in order (the screen: its own `PATH`; the
    /// plugin host: empty).
    pub first: Vec<PathBuf>,
    /// Tests: replaces the fixed folders of the system.
    pub fixed: Option<Vec<PathBuf>>,
}

/// A git program that was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Git {
    /// Its full path.
    pub program: PathBuf,
}

impl Finder {
    /// The first `git` in [`Finder::first`], then in the system's fixed
    /// folders. On macOS `/usr/bin/git` counts only when the developer
    /// tools are installed (the stub would open an install window).
    pub fn find(&self) -> Option<Git> {
        let fixed = self.fixed.clone().unwrap_or_else(fixed_folders);
        self.first
            .iter()
            .chain(&fixed)
            // An empty or relative entry of a `PATH` means the current
            // folder, which may be a repository.
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(if cfg!(windows) { "git.exe" } else { "git" }))
            .find(|program| {
                is_program(program)
                    && !(cfg!(target_os = "macos")
                        && program == Path::new("/usr/bin/git")
                        && !developer_tools(Path::new("/")))
            })
            .map(|program| Git { program })
    }
}

/// The folders git is looked for in when the caller names none.
fn fixed_folders() -> Vec<PathBuf> {
    if cfg!(windows) {
        let under = |variable: &str, rest: &str| Some(env_folder(variable)?.join(rest));
        [
            under("ProgramFiles", r"Git\cmd"),
            under("LOCALAPPDATA", r"Programs\Git\cmd"),
        ]
        .into_iter()
        .flatten()
        .collect()
    } else {
        unix_folders().map(PathBuf::from).collect()
    }
}

fn unix_folders() -> impl Iterator<Item = &'static str> {
    let homebrew = cfg!(target_os = "macos").then_some("/opt/homebrew/bin");
    homebrew
        .into_iter()
        .chain(["/usr/local/bin", "/usr/bin", "/bin"])
}

/// The folder an environment variable names, when it is an absolute path.
fn env_folder(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn is_program(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    let runs = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
    #[cfg(not(unix))]
    let runs = true;
    meta.is_file() && runs
}

/// macOS: whether `/usr/bin/git` has a real git behind it. That program
/// only passes the call on to the developer tools and opens an install
/// window when there are none, so it must not be started to find out.
///
/// `xcode-select` records the chosen developer folder as the link
/// `/var/db/xcode_select_link`. Without that link the system uses Xcode in
/// its usual place, or else the command line tools in theirs. Whichever
/// applies must hold a git. `root` is `/` (another folder in tests).
fn developer_tools(root: &Path) -> bool {
    let has_git = |folder: &Path| folder.join("usr/bin/git").is_file();
    let link = root.join("var/db/xcode_select_link");
    match std::fs::read_link(&link) {
        // A relative target is relative to the link's own folder.
        Ok(target) => has_git(&root.join("var/db").join(target)),
        Err(_) => [
            "Applications/Xcode.app/Contents/Developer",
            "Library/Developer/CommandLineTools",
        ]
        .iter()
        .any(|folder| has_git(&root.join(folder))),
    }
}

/// Limits of one run.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The whole process tree is ended after this.
    pub time: Duration,
    /// More output than this is an error, never a shortened answer.
    pub output: usize,
}

impl Limits {
    /// For status and the worktree list: 10 s, 8 MiB.
    pub const STATUS: Self = Self {
        time: Duration::from_secs(10),
        output: 8 << 20,
    };
    /// For log: 20 s, 8 MiB.
    pub const LOG: Self = Self {
        time: Duration::from_secs(20),
        output: 8 << 20,
    };
    /// For fetch: 120 s, 1 MiB.
    pub const FETCH: Self = Self {
        time: Duration::from_secs(120),
        output: 1 << 20,
    };
    /// For the plugin host's branch state: 5 s, 8 MiB.
    pub const HOST: Self = Self {
        time: Duration::from_secs(5),
        output: 8 << 20,
    };
}

/// Why a run gave no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunError {
    /// The repository's own config is not plain and the caller did not
    /// say it is trusted.
    NotPlain(Vec<String>),
    /// git could not be started.
    Start(String),
    /// It ran longer than the limit and was ended.
    TimedOut,
    /// It wrote more than the limit.
    TooMuch,
    /// It ended with an error; the first line of what it said, cleaned
    /// and cut to 200 characters.
    Failed {
        /// The exit code, when there was one.
        code: Option<i32>,
        /// The first line of its error output.
        said: String,
    },
    /// Its output was not understood.
    Parse(&'static str),
    /// A fetch that would have needed a key, a password or an answer.
    NeedsPerson,
    /// The caller ended it ([`Cancel::cancel`]); nothing is known.
    Cancelled,
}

/// Ends runs from another thread. Clones are one: when one is cancelled,
/// every run of every [`Runner`] that holds it ends with
/// [`RunError::Cancelled`], those that begin later too. There is no way
/// back; a new one is made for new runs.
#[derive(Clone, Debug, Default)]
pub struct Cancel(Option<Arc<AtomicBool>>);

impl Cancel {
    /// One that can be cancelled.
    #[must_use]
    pub fn new() -> Self {
        Self(Some(Arc::default()))
    }

    /// For runs that only their limits end.
    #[must_use]
    pub const fn never() -> Self {
        Self(None)
    }

    /// Ends the runs, each within a few hundredths of a second, with
    /// everything git started.
    pub fn cancel(&self) {
        if let Some(flag) = &self.0 {
            flag.store(true, Ordering::Release);
        }
    }

    /// Whether [`Self::cancel`] was called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.as_ref().is_some_and(|f| f.load(Ordering::Acquire))
    }
}

/// Whether the person trusts a repository whose config is not plain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust {
    /// Run only when [`crate::config::judge`] says plain.
    PlainOnly,
    /// The person said to read it.
    Person,
}

/// An empty folder of the caller's, given to git as its hooks folder so
/// that no hook file of the repository runs. The caller makes it.
#[derive(Clone, Debug)]
pub struct Runner {
    /// The program.
    pub git: Git,
    /// The empty folder.
    pub empty_dir: PathBuf,
    /// The home folder given to git (the person's own config is theirs).
    pub home: PathBuf,
    /// Ends the runs before their limits.
    pub cancel: Cancel,
}

/// One commit of a log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    /// The full object name.
    pub oid: String,
    /// Committer time, seconds since 1970.
    pub time: i64,
    /// Author name, as written.
    pub author: String,
    /// The first line of the message, as written.
    pub subject: String,
}

/// The largest count [`Runner::recent`] answers.
const MAX_RECENT: u8 = 50;
/// The most times [`Runner::commit_times`] answers.
const MAX_TIMES: usize = 20_000;
/// The most commits looked at for one author's.
const MAX_LOOKED_AT: usize = 100_000;

/// What a forced key is set to.
#[derive(Clone, Copy)]
pub(crate) enum Forced {
    /// `false`.
    Off,
    /// The caller's empty folder ([`Runner::empty_dir`]).
    EmptyFolder,
}

/// The keys every command sets on its command line, for reading and for
/// fetching alike. Git takes a value given there over the one of any
/// config file, so what a repository says for them has no effect, and
/// [`crate::config`] takes them for plain **because they are in this
/// list**: the command line is built from it, so neither can change alone.
///
/// Only a key of which git uses one value, the last, may be here. For a
/// key that may have several (`safe.directory`, `credential.helper`) the
/// repository's would still count beside ours.
pub(crate) const FORCED: &[(&str, Forced)] = &[
    ("core.fsmonitor", Forced::Off),
    ("core.hooksPath", Forced::EmptyFolder),
    ("log.showSignature", Forced::Off),
];

/// What a command is for, which decides what git may contact.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    Reading,
    Fetching,
}

impl Runner {
    /// Judges the config, then `status --porcelain=v2 --branch
    /// --show-stash -z --ignore-submodules=all`.
    pub fn status(&self, repo: &Repo, trust: Trust, limits: Limits) -> Result<Status, RunError> {
        allowed(repo, trust)?;
        let done = self.git(&repo.root, STATUS, Use::Reading, limits)?;
        status::parse(&succeeded(done)?)
            .map_err(|status::ParseError::Malformed(why)| RunError::Parse(why))
    }

    /// `worktree list --porcelain -z` of the repository. A git before 2.36
    /// does not know `-z` there and is asked again without it.
    pub fn worktrees(&self, repo: &Repo, trust: Trust) -> Result<Vec<Listed>, RunError> {
        allowed(repo, trust)?;
        let list = |args: &[&str]| self.git(&repo.root, args, Use::Reading, Limits::STATUS);
        let done = list(&["worktree", "list", "--porcelain", "-z"])?;
        let out = if done.code == Some(USAGE) {
            let mut out = succeeded(list(&["worktree", "list", "--porcelain"])?)?;
            for b in &mut out {
                if *b == b'\n' {
                    *b = 0;
                }
            }
            out
        } else {
            succeeded(done)?
        };
        let listed = worktree::parse(&out);
        // The first entry is the main work tree (or the bare repository)
        // the shared folder belongs to; anything else is the answer of
        // another repository.
        let main = listed.first().map(|l| l.path.as_path());
        let parent = repo
            .common_dir
            .parent()
            .filter(|_| repo.common_dir.file_name().is_some_and(|n| n == ".git"));
        let ours = main.is_some_and(|main| {
            same_folder(main, &repo.common_dir) || parent.is_some_and(|p| same_folder(main, p))
        });
        if !ours {
            return Err(RunError::Parse("another repository answered"));
        }
        Ok(listed)
    }

    /// The newest `count` commits reachable from `HEAD` (at most 50); none
    /// before the first commit.
    pub fn recent(&self, repo: &Repo, trust: Trust, count: u8) -> Result<Vec<Commit>, RunError> {
        allowed(repo, trust)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let count = format!("--max-count={}", count.min(MAX_RECENT));
        let out = self.log(repo, &[&count, "--format=%H%x00%ct%x00%an%x00%s"])?;
        parse_commits(&out)
    }

    /// Committer times (seconds) of commits of the last `days` days
    /// reachable from `HEAD`, newest first, at most 20 000; only those of
    /// `author_email` when given (compared here: it may come from the
    /// repository's own config, so git does not get it as a pattern).
    pub fn commit_times(
        &self,
        repo: &Repo,
        trust: Trust,
        days: u16,
        author_email: Option<&str>,
    ) -> Result<Vec<i64>, RunError> {
        allowed(repo, trust)?;
        let looked_at = if author_email.is_some() {
            MAX_LOOKED_AT
        } else {
            MAX_TIMES
        };
        let count = format!("--max-count={looked_at}");
        let since = format!("--since={days}.days.ago");
        let out = self.log(repo, &[&count, &since, "--format=%ct%x00%ae"])?;
        let mut times = parse_times(&out, author_email)?;
        times.sort_unstable_by(|a, b| b.cmp(a));
        times.truncate(MAX_TIMES);
        Ok(times)
    }

    /// `log` without anything but the given format; empty before the first
    /// commit.
    fn log(&self, repo: &Repo, args: &[&str]) -> Result<Vec<u8>, RunError> {
        let mut all = vec![
            "log",
            "-z",
            "--no-patch",
            "--no-color",
            "--no-decorate",
            "--no-show-signature",
            "--encoding=UTF-8",
        ];
        all.extend(args);
        // Nothing after this is a name of anything.
        all.push("--");
        let done = self.git(&repo.root, &all, Use::Reading, Limits::LOG)?;
        let unborn = "does not have any commits yet";
        if done.code != Some(0) && String::from_utf8_lossy(&done.err).contains(unborn) {
            return Ok(Vec::new());
        }
        succeeded(done)
    }

    /// Fetches the remote the current branch follows, without prompts,
    /// tags, submodules or maintenance, over https or ssh only. The config
    /// is judged with the stricter rule for fetching whatever `trust` is.
    pub fn fetch(&self, repo: &Repo, trust: Trust) -> Result<(), RunError> {
        // The stricter judgement holds for a trusted repository too, so
        // there is nothing left for `trust` to decide.
        let _ = trust;
        unchanged(repo)?;
        if let Judgement::NotPlain { keys } = config::judge_for_fetch(repo) {
            return Err(RunError::NotPlain(keys));
        }
        let not_possible = |said: &str| RunError::Failed {
            code: None,
            said: said.to_owned(),
        };
        let find::Head::Branch(branch) = find::head(repo) else {
            return Err(not_possible("No branch is checked out."));
        };
        let remote = config::branch_remote(repo, &branch)
            .ok_or_else(|| not_possible("The branch does not follow a branch of a remote."))?;
        // With an address in this config git does not look for one in the
        // old `remotes` and `branches` folders, which nobody judged.
        if !config::is_remote_name(&remote) || config::remote_url(repo, &remote).is_none() {
            return Err(not_possible(
                "The remote the branch follows has no address in this repository's config.",
            ));
        }
        let mut args = FETCH.to_vec();
        args.push(&remote);
        let done = self.git(&repo.root, &args, Use::Fetching, Limits::FETCH)?;
        if done.code != Some(0) && needs_person(&done.err) {
            return Err(RunError::NeedsPerson);
        }
        succeeded(done).map(|_| ())
    }

    /// The whole command line of a status run (program first), for tests
    /// and for the capability log. Never holds anything from the
    /// repository but its folder.
    pub fn status_argv(&self, folder: &Path) -> Vec<String> {
        std::iter::once(self.git.program.clone().into_os_string())
            .chain(self.arguments(folder, STATUS))
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// The arguments of every command: the forced options, the folder, and
    /// what is asked.
    fn arguments(&self, root: &Path, asked: &[&str]) -> Vec<OsString> {
        let root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
        let mut args: Vec<OsString> = ["--no-pager", "--no-optional-locks"]
            .map(OsString::from)
            .into();
        for (key, forced) in FORCED {
            let mut option = OsString::from(format!("{key}="));
            match forced {
                Forced::Off => option.push("false"),
                Forced::EmptyFolder => option.push(&self.empty_dir),
            }
            args.extend(["-c".into(), option]);
        }
        args.push("-C".into());
        args.push(root.into_os_string());
        // A folder laid out like a bare repository is never taken for one.
        args.extend(["-c", "safe.bareRepository=explicit"].map(OsString::from));
        args.extend(asked.iter().map(OsString::from));
        args
    }

    /// The whole environment of a command; nothing else is passed on.
    fn environment(&self, root: &Path, what: Use) -> Vec<(&'static str, OsString)> {
        let mut env: Vec<(&'static str, OsString)> = vec![
            ("LC_ALL", "C".into()),
            ("PATH", self.search_path()),
            ("GIT_OPTIONAL_LOCKS", "0".into()),
            ("GIT_TERMINAL_PROMPT", "0".into()),
            ("GIT_ASKPASS", "".into()),
            ("GIT_NO_LAZY_FETCH", "1".into()),
        ];
        match what {
            Use::Reading => env.push(("GIT_ALLOW_PROTOCOL", "".into())),
            Use::Fetching => {
                env.push(("GIT_ALLOW_PROTOCOL", "https:ssh".into()));
                env.push(("GIT_SSH_COMMAND", "ssh -o BatchMode=yes".into()));
                // Nobody is asked in a window either: not by ssh, not by
                // Git Credential Manager.
                env.push(("SSH_ASKPASS", "".into()));
                env.push(("SSH_ASKPASS_REQUIRE", "never".into()));
                env.push(("GCM_INTERACTIVE", "never".into()));
            }
        }
        // Git must not go on to a folder above when it finds no repository
        // here: that one's config was not judged.
        let above = std::fs::canonicalize(root)
            .ok()
            .and_then(|real| find::ordinary(real).parent().map(Path::to_path_buf));
        if let Some(Ok(list)) = above.map(|a| std::env::join_paths([a])) {
            env.push(("GIT_CEILING_DIRECTORIES", list));
        }
        let home = self.home.clone().into_os_string();
        let passed_on: &[&'static str] = if cfg!(windows) {
            env.push(("USERPROFILE", home));
            &[
                "SystemRoot",
                "SystemDrive",
                "APPDATA",
                "LOCALAPPDATA",
                "ProgramFiles",
                "TEMP",
                "USER",
                "LOGNAME",
            ]
        } else {
            env.push(("HOME", home));
            &["USER", "LOGNAME"]
        };
        let to_fetch: &[&'static str] = match what {
            Use::Reading => &[],
            // The person's ssh agent holds their keys.
            Use::Fetching if cfg!(windows) => &["SSH_AUTH_SOCK"],
            // A credential helper of the person's own config reaches their
            // keyring through the session bus. The display is never passed
            // on: no window can open.
            Use::Fetching => &[
                "SSH_AUTH_SOCK",
                "XDG_RUNTIME_DIR",
                "DBUS_SESSION_BUS_ADDRESS",
            ],
        };
        for name in passed_on.iter().chain(to_fetch) {
            if let Some(value) = std::env::var_os(name) {
                env.push((*name, value));
            }
        }
        env
    }

    /// The folder git is in, then the system's own.
    fn search_path(&self) -> OsString {
        let system: Vec<PathBuf> = if cfg!(windows) {
            let root = system_root();
            vec![
                root.join("System32"),
                root.clone(),
                root.join(r"System32\OpenSSH"),
            ]
        } else {
            unix_folders()
                .chain(["/usr/sbin", "/sbin"])
                .map(PathBuf::from)
                .collect()
        };
        let own = self.git.program.parent().map(Path::to_path_buf);
        std::env::join_paths(own.iter().chain(&system))
            // A folder with the list's separator in its name is left out.
            .or_else(|_| std::env::join_paths(&system))
            .unwrap_or_default()
    }

    fn git(
        &self,
        root: &Path,
        asked: &[&str],
        what: Use,
        limits: Limits,
    ) -> Result<Done, RunError> {
        // The hooks folder must be empty, or its hooks would run.
        let filled = match std::fs::read_dir(&self.empty_dir) {
            Ok(mut entries) => entries.next().is_some(),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        };
        if filled || !self.empty_dir.is_absolute() {
            return Err(RunError::Start(
                "The empty folder kept for git cannot be used.".to_owned(),
            ));
        }
        let mut command = Command::new(&self.git.program);
        command
            .args(self.arguments(root, asked))
            .env_clear()
            .envs(self.environment(root, what))
            .stdin(Stdio::null());
        // Not the caller's own folder, which may be gone or be a
        // repository.
        if self.home.is_dir() {
            command.current_dir(&self.home);
        }
        process::run(command, limits, &self.cancel)
    }
}

const STATUS: &[&str] = &[
    "status",
    "--porcelain=v2",
    "--branch",
    "--show-stash",
    "-z",
    "--ignore-submodules=all",
];

const FETCH: &[&str] = &[
    "fetch",
    "--no-tags",
    "--no-recurse-submodules",
    "--no-auto-maintenance",
    "--quiet",
    "--upload-pack=git-upload-pack",
];

/// Git's exit code for an option it does not know.
const USAGE: i32 = 129;

/// Windows' own folder.
fn system_root() -> PathBuf {
    env_folder("SystemRoot").unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

/// Whether git may be run in `repo` for reading.
fn allowed(repo: &Repo, trust: Trust) -> Result<(), RunError> {
    unchanged(repo)?;
    match (trust, config::judge(repo)) {
        (Trust::Person, _) | (_, Judgement::Plain) => Ok(()),
        (Trust::PlainOnly, Judgement::NotPlain { keys }) => Err(RunError::NotPlain(keys)),
    }
}

/// The folder must still be the repository `repo` describes (it may have
/// been found long ago): the config judged must be the one git reads.
fn unchanged(repo: &Repo) -> Result<(), RunError> {
    if find::at(&repo.root).as_ref() == Some(repo) {
        Ok(())
    } else {
        Err(RunError::Parse("the repository is not there any more"))
    }
}

fn same_folder(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The output of a command that ended well.
fn succeeded(done: Done) -> Result<Vec<u8>, RunError> {
    if done.code == Some(0) {
        return Ok(done.out);
    }
    Err(RunError::Failed {
        code: done.code,
        said: first_line(&done.err),
    })
}

/// The first line that says something, without control characters and
/// those that turn text around, at most 200 characters.
fn first_line(err: &[u8]) -> String {
    let hidden = |c: char| {
        c.is_control()
            || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}')
    };
    String::from_utf8_lossy(err)
        .lines()
        .map(|line| {
            let shown: String = line.chars().filter(|c| !hidden(*c)).collect();
            shown.trim().chars().take(200).collect::<String>()
        })
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

/// Whether a fetch ended because nobody could be asked. The messages are
/// git's and ssh's own (the locale is fixed to `C`).
fn needs_person(err: &[u8]) -> bool {
    let said = String::from_utf8_lossy(err).to_ascii_lowercase();
    [
        "terminal prompts disabled",
        "could not read username",
        "could not read password",
        "authentication failed",
        "permission denied (",
        "host key verification failed",
        "passphrase",
        "agent refused operation",
    ]
    .iter()
    .any(|sign| said.contains(sign))
}

/// NUL-ended strings in groups of `N`.
fn groups<const N: usize>(out: &[u8]) -> Result<Vec<[&[u8]; N]>, RunError> {
    if out.is_empty() {
        return Ok(Vec::new());
    }
    let body = out
        .strip_suffix(&[0])
        .ok_or(RunError::Parse("the log is cut short"))?;
    let strings: Vec<&[u8]> = body.split(|b| *b == 0).collect();
    let (groups, rest) = strings.as_chunks::<N>();
    if !rest.is_empty() {
        return Err(RunError::Parse("a commit with too few fields"));
    }
    Ok(groups.to_vec())
}

fn seconds(field: &[u8]) -> Result<i64, RunError> {
    std::str::from_utf8(field)
        .ok()
        .and_then(|t| t.parse().ok())
        .ok_or(RunError::Parse("a commit's time is no number"))
}

fn parse_commits(out: &[u8]) -> Result<Vec<Commit>, RunError> {
    let text = |field: &[u8]| String::from_utf8_lossy(field).into_owned();
    groups::<4>(out)?
        .into_iter()
        .map(|[oid, time, author, subject]| {
            let oid = text(oid);
            if !find::is_oid(&oid) {
                return Err(RunError::Parse("a commit without an object name"));
            }
            Ok(Commit {
                oid,
                time: seconds(time)?,
                author: text(author),
                subject: text(subject),
            })
        })
        .collect()
}

fn parse_times(out: &[u8], author_email: Option<&str>) -> Result<Vec<i64>, RunError> {
    groups::<2>(out)?
        .into_iter()
        .filter(|[_, email]| {
            author_email.is_none_or(|want| email.eq_ignore_ascii_case(want.as_bytes()))
        })
        .map(|[time, _]| seconds(time))
        .collect()
}

/// Convenience for the plugin host: the repository of `folder`, its
/// judgement, and its status when plain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderState {
    /// The repository.
    pub repo: Repo,
    /// `HEAD`, read without git.
    pub head: crate::find::Head,
    /// The judgement of its config.
    pub judgement: Judgement,
    /// The status; `None` when not plain or when the run failed.
    pub status: Option<Status>,
    /// Why there is no status, when the run failed.
    pub error: Option<RunError>,
}

/// `None` when `folder` is in no repository.
pub fn folder_state(runner: &Runner, folder: &Path, limits: Limits) -> Option<FolderState> {
    let repo = find::enclosing(folder)?;
    let head = find::head(&repo);
    // Judged by the run itself, so the answer is about the config the run
    // was allowed with.
    let (judgement, status, error) = match runner.status(&repo, Trust::PlainOnly, limits) {
        Ok(status) => (Judgement::Plain, Some(status), None),
        Err(RunError::NotPlain(keys)) => (Judgement::NotPlain { keys }, None, None),
        Err(error) => (Judgement::Plain, None, Some(error)),
    };
    Some(FolderState {
        repo,
        head,
        judgement,
        status,
        error,
    })
}

#[cfg(test)]
#[path = "run/tests.rs"]
mod tests;
