//! `ctl access allow | deny | ls`: the list of other accounts of this
//! machine that may attach to the owner's sessions (`[sharing]` in the
//! config, [`crabitty_config::sharing`]).
//!
//! - `allow USER [--rw | --ro] [-t SESSION]... [--yes] [--json]`: adds an
//!   entry or changes one. USER must be an account of this machine. Giving
//!   an account the right to type prints what that means and asks for the
//!   word `yes` first.
//! - `deny USER [-t SESSION]... [--json]`: removes an entry, or session
//!   names from it. It never widens: removing the last name removes the
//!   entry.
//! - `ls [--json]`: the list, where it comes from, and the state of each
//!   entry; and root, which no list holds, while it is connected (`root`
//!   in the JSON: `null`, or its connections and attachments).
//!
//! The commands edit a config file with the lossless editor, as `sync
//! enable` does: `local.toml` when it holds the list, else the user file
//! when it holds the list, else a new list in `local.toml`. A file that
//! cannot be written fails the command with nothing written; the list is
//! never moved to another file behind the owner's back.
//!
//! What the session daemon does with the list (who is attached, the
//! shared socket) comes from [`sharing_status`]: `ls` shows it, `allow`
//! says when the socket is not working, `deny` how many connections the
//! daemon closed. `allow` and `deny` return once the daemon reports that
//! it applied the list they wrote (the digest of its list in force), and
//! say so when that has not happened within the wait; with a daemon that
//! does not report it they wait as before, on what the report can show.
//! A daemon that does not report sharing is said to be one. A
//! daemon that names accounts by the system's own identifier (a uid, or a
//! Windows security identifier) is asked that way; an older one names
//! them by uid only, so accounts that have no uid are not reported by it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crabitty_config::edit::{self, Edit, EditError, FileStamp};
use crabitty_config::sharing::{
    self, AccountId, AccountIds, AccountState, Lookup, ROOT_REFUSED, ResolvedAccount, ShareRole,
    SharedAccount,
};
use crabitty_config::{LOCAL_FILE_NAME, Layer, Severity};
use crabitty_core::launch::exit_code;
use crabitty_session_client::ClientError;
use crabitty_session_proto::sharing::ListApplied;
use crabitty_session_proto::text::sanitize;
use crabitty_session_transport::TransportError;

use super::pair::common::{self, Args, Connect, Daemon};
use super::port;
use super::run::Console;

pub(super) fn usage() -> String {
    usage_for(cfg!(windows))
}

/// [`usage`] with the account forms of Windows (`windows`) or of Linux and
/// macOS.
fn usage_for(windows: bool) -> String {
    let user = if windows {
        "an account of this machine (name, DOMAIN\\name or name@domain), or its security \
         identifier (S-1-5-21-…)"
    } else {
        "an account of this machine, or # and its number, such as '#1001'"
    };
    format!(
        "usage: {0} access allow USER [--rw | --ro] [-t SESSION]... [--yes] [--json]\n       \
         {0} access deny USER [-t SESSION]... [--json]\n       \
         {0} access ls [--json]\n       \
         (USER: {user})",
        crabitty_brand::BINARY_NAME
    )
}

/// An `access` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    /// `allow`: `role` is `--rw` or `--ro` when given.
    Allow {
        user: String,
        role: Option<ShareRole>,
        sessions: Vec<String>,
        yes: bool,
    },
    /// `deny`.
    Deny { user: String, sessions: Vec<String> },
    /// `ls`.
    Ls,
}

/// Parses the words after `access`: the operation and `--json`.
pub(crate) fn parse(args: &[OsString]) -> Result<(Op, bool), String> {
    let mut w = Args::new(args)?;
    let Some(sub) = w.next() else {
        return Err("access: allow, deny or ls".into());
    };
    if !matches!(sub.as_str(), "allow" | "deny" | "ls" | "list") {
        return Err(format!("unknown subcommand {sub:?}"));
    }
    let (mut json, mut yes) = (false, false);
    let mut role = None;
    let mut sessions: Vec<String> = Vec::new();
    let mut pos: Vec<String> = Vec::new();
    while let Some(a) = w.next() {
        match a.as_str() {
            "--json" => json = true,
            "-t" if sub != "ls" && sub != "list" => {
                let name = w.value("-t")?;
                if let Some(e) = sharing::session_name_error(&name) {
                    return Err(format!("-t {name:?}: {e}"));
                }
                if !sessions.contains(&name) {
                    sessions.push(name);
                }
            }
            "--rw" | "--ro" if sub == "allow" => {
                let r = if a == "--rw" {
                    ShareRole::ReadWrite
                } else {
                    ShareRole::ReadOnly
                };
                if role.is_some_and(|old| old != r) {
                    return Err("--rw and --ro exclude each other".into());
                }
                role = Some(r);
            }
            "--yes" | "-y" if sub == "allow" => yes = true,
            o if o.starts_with('-') => return Err(common::unexpected(o)),
            o => pos.push(o.to_owned()),
        }
    }
    let user = |pos: &[String]| -> Result<String, String> {
        let [user] = pos else {
            return Err(format!("access {sub}: one account expected"));
        };
        match sharing::account_error(user) {
            Some(e) => Err(format!("{user:?}: {e}")),
            None => Ok(user.clone()),
        }
    };
    let op = match sub.as_str() {
        "allow" => Op::Allow {
            user: user(&pos)?,
            role,
            sessions,
            yes,
        },
        "deny" => Op::Deny {
            user: user(&pos)?,
            sessions,
        },
        _ => {
            if !pos.is_empty() {
                return Err(format!("access ls: unexpected {:?}", pos[0]));
            }
            Op::Ls
        }
    };
    Ok((op, json))
}

/// The config files the list can live in.
#[derive(Clone, Debug, Default)]
pub(crate) struct Files {
    /// The system file.
    pub system: Option<PathBuf>,
    /// The user file.
    pub user: Option<PathBuf>,
    /// `local.toml` beside the user file.
    pub local: Option<PathBuf>,
}

/// What the commands work with besides the console and the daemon.
pub(crate) struct Env<'a> {
    pub files: Files,
    /// How account names become uids.
    pub lookup: Lookup,
    /// This account's uid (`None` where there is none).
    pub own_uid: Option<u32>,
    /// `std::env::consts::OS`.
    pub os: &'a str,
    /// Whether this account's user manager stays after logout
    /// ([`Lookup::lingering`]); `None` when that cannot be told.
    pub lingering: &'a dyn Fn(u32) -> Option<bool>,
    /// Windows: how account names become security identifiers, and this
    /// account's own; `None` elsewhere (then [`Env::lookup`] and
    /// [`Env::own_uid`] are used).
    pub windows: Option<(&'a dyn AccountIds, AccountId)>,
}

/// This account as the system names it.
fn own_id(env: &Env<'_>) -> Option<AccountId> {
    match &env.windows {
        Some((_, own)) => Some(own.clone()),
        None => env.own_uid.map(AccountId::Uid),
    }
}

/// The account `user` names on this system.
fn resolve_id(env: &Env<'_>, user: &str) -> std::io::Result<Option<AccountId>> {
    match &env.windows {
        Some((ids, _)) => ids.resolve_id(user),
        None => env.lookup.resolve(user).map(|u| u.map(AccountId::Uid)),
    }
}

/// Whether the system says `id` is one person's account (Windows only;
/// `None` when it cannot say, and on Linux and macOS).
fn is_person(env: &Env<'_>, id: &AccountId) -> Option<bool> {
    match &env.windows {
        Some((ids, _)) => ids.is_person(id),
        None => None,
    }
}

/// The name to show for `id`.
fn name_of_id(env: &Env<'_>, id: &AccountId) -> Option<String> {
    match &env.windows {
        Some((ids, _)) => ids.name_of_id(id),
        None => id.uid().and_then(|u| env.lookup.name_of(u)),
    }
}

/// `list` with each entry's account and state, for the owner `own`.
fn resolved(env: &Env<'_>, own: &AccountId, list: &[SharedAccount]) -> Vec<ResolvedAccount> {
    sharing::resolve_list_checked(list, own, &mut |u| resolve_id(env, u), &mut |id| {
        is_person(env, id)
    })
}

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let (op, json) = match parse(args) {
        Ok(v) => v,
        Err(e) => return common::usage_error(&e, &usage()),
    };
    let sources = crabitty_config::Sources::platform_default(None);
    let lookup = Lookup::system();
    let linger_lookup = lookup.clone();
    let lingering = move |uid: u32| linger_lookup.lingering(uid);
    #[cfg(windows)]
    let win_ids = crabitty_session_transport::share::WindowsAccounts;
    #[cfg(windows)]
    let windows = crabitty_session_transport::share::own_token()
        .ok()
        .map(|t| (&win_ids as &dyn AccountIds, AccountId::Sid(t.sid)));
    #[cfg(not(windows))]
    let windows = None;
    let env = Env {
        files: Files {
            system: sources.system.clone(),
            user: sources.user.clone(),
            local: sources.local_file(),
        },
        lookup,
        own_uid: sharing::own_uid(),
        os: std::env::consts::OS,
        lingering: &lingering,
        windows,
    };
    common::with_console(|con| run(&op, json, &env, &common::Live, con))
}

/// Runs an `access` command; returns the exit status (spec 8.4's
/// meanings: 0 success, also when nothing had to change; 1 failure; 2
/// usage).
pub(crate) fn run(
    op: &Op,
    json: bool,
    env: &Env<'_>,
    c: &dyn Connect,
    con: &mut Console<'_>,
) -> u8 {
    if let Some(m) = sharing::platform_refusal(env.os) {
        return fail(con, exit_code::FAILURE, &m);
    }
    let Some(own) = own_id(env) else {
        return fail(
            con,
            exit_code::FAILURE,
            "Your account's number could not be found.",
        );
    };
    match op {
        Op::Ls => ls(env, &own, json, c, con),
        Op::Allow {
            user,
            role,
            sessions,
            yes,
        } => allow(env, &own, json, c, con, user, *role, sessions, *yes),
        Op::Deny { user, sessions } => deny(env, &own, json, c, con, user, sessions),
    }
}

fn fail(con: &mut Console<'_>, code: u8, msg: &str) -> u8 {
    common::fail(con, code, msg)
}

/// `allow` run as root.
const ROOT_OWNER_REFUSED: &str =
    "Root's sessions cannot be shared with other accounts. Nothing was changed.";

// ============================================================ the files

/// One config file as read: its text's stamp and, when it holds
/// `sharing.accounts`, the list.
#[derive(Clone, Debug)]
struct Read {
    path: PathBuf,
    stamp: Option<FileStamp>,
    /// `Some` when the file holds `sharing.accounts`.
    list: Option<Vec<SharedAccount>>,
}

/// A config file that cannot be used.
#[derive(Clone, Debug)]
struct Broken {
    path: PathBuf,
    /// 1-based line; 0 when the problem is not on a line.
    line: u32,
    message: String,
}

impl Broken {
    /// "The config file has an error (FILE, line N)." or "FILE cannot be
    /// read: REASON."
    fn text(&self) -> String {
        let file = shown(&self.path);
        if self.line > 0 {
            format!("The config file has an error ({file}, line {}).", self.line)
        } else {
            format!("{file} cannot be read: {}.", clean(&self.message))
        }
    }
}

/// A path for the terminal.
fn shown(path: &Path) -> String {
    sanitize(&path.display().to_string(), 4096)
}

fn clean(s: &str) -> String {
    common::clean(s.trim_end_matches('.'))
}

fn read_file(path: &Path, layer: Layer) -> Result<Read, Broken> {
    let broken = |line: u32, message: String| Broken {
        path: path.to_path_buf(),
        line,
        message,
    };
    let file = edit::read_config_file(path).map_err(|e| match e {
        EditError::Unparsable(m) => broken(1, m),
        e => broken(0, e.to_string()),
    })?;
    if file.stamp.is_none() {
        return Ok(Read {
            path: path.to_path_buf(),
            stamp: None,
            list: None,
        });
    }
    let loaded = crabitty_config::parse_str(&file.text, layer).map_err(|r| {
        let d = r
            .diagnostics
            .iter()
            .find(|d| d.severity == Severity::Error)
            .or(r.diagnostics.first());
        match d {
            Some(d) => broken(d.line.max(1), d.message.clone()),
            None => broken(1, "the file does not load".into()),
        }
    })?;
    let holds = edit::parse_table(&file.text)
        .is_some_and(|t| edit::lookup(&t, "sharing.accounts").is_some());
    Ok(Read {
        path: path.to_path_buf(),
        stamp: file.stamp,
        list: holds.then_some(loaded.config.sharing.accounts),
    })
}

/// Where the list is.
#[derive(Clone, Debug)]
struct Place {
    /// The file the commands write (6.7): `local.toml` when it holds the
    /// list, else the user file when it holds it, else `local.toml`.
    target: Read,
    /// The file the list in force comes from; `None` when no file has
    /// one (the list is empty).
    source: Option<PathBuf>,
    /// The list in force.
    list: Vec<SharedAccount>,
    /// The user file, when it has a list that `local.toml`'s hides.
    hidden: Option<PathBuf>,
}

fn locate(files: &Files) -> Result<Place, Broken> {
    let read = |p: &Option<PathBuf>, layer: Layer| -> Result<Option<Read>, Broken> {
        p.as_deref().map(|p| read_file(p, layer)).transpose()
    };
    let system = read(&files.system, Layer::System)?;
    let user = read(&files.user, Layer::User)?;
    let local = read(&files.local, Layer::Local)?;
    let Some(local) = local else {
        return Err(Broken {
            path: files.user.clone().unwrap_or_default(),
            line: 0,
            message: "there is no folder for the config file".into(),
        });
    };
    let holds = |r: &Option<Read>| r.as_ref().is_some_and(|r| r.list.is_some());
    let hidden = (local.list.is_some() && holds(&user))
        .then(|| user.as_ref().map(|u| u.path.clone()))
        .flatten();
    // The list in force: an array replaces the one of the layer below.
    let in_force = [Some(&local), user.as_ref(), system.as_ref()]
        .into_iter()
        .flatten()
        .find(|r| r.list.is_some());
    let (source, list) = match in_force {
        Some(r) => (Some(r.path.clone()), r.list.clone().unwrap_or_default()),
        None => (None, Vec::new()),
    };
    let target = if local.list.is_none() && holds(&user) {
        user.clone().unwrap_or(local)
    } else {
        local
    };
    Ok(Place {
        target,
        source,
        list,
        hidden,
    })
}

/// Writes `list` to the target file. Nothing is written when the write
/// fails; the error says why.
fn save(place: &Place, list: &[SharedAccount]) -> Result<(), String> {
    if let Some(e) = sharing::accounts_error(list) {
        return Err(e);
    }
    // Always the whole list, never a removed key: without the key in
    // `local.toml`, a list in the user file would count again.
    let edit = Edit::set("sharing.accounts", sharing::accounts_value(list));
    edit::write_user_file(&place.target.path, place.target.stamp, &[edit])
        .map(|_| ())
        .map_err(|e| match e {
            // The editor's own words: why the new text would not load, or
            // that a list written as `[[sharing.accounts]]` is left to the
            // hand.
            EditError::Invalid(m) => m,
            e => e.to_string(),
        })
}

// ============================================================ the daemon

/// The shared socket as the daemon reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SocketState {
    /// Listening at this path.
    Listening(String),
    /// No socket: the list is empty.
    Off,
    /// The socket could not be made; the reason.
    Failed(String),
}

/// One attachment of another account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Attachment {
    pub session: String,
    pub role: ShareRole,
    pub pid: Option<u32>,
    pub since_ms: u64,
}

/// What the daemon reports about sharing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SharingStatus {
    pub socket: SocketState,
    /// The attachments of each account; an account that is not here has
    /// none.
    pub attached: Vec<(AccountId, Vec<Attachment>)>,
    /// The connections of each account, attached or not.
    pub connections: Vec<(AccountId, u16)>,
    /// The list the daemon applied last, as far as the report says.
    pub applied: ListApplied,
}

/// The key under which the daemon reports root (on Windows an elevated
/// administrator or SYSTEM), which no list holds.
const ROOT: AccountId = AccountId::Uid(0);

impl SharingStatus {
    fn of(&self, id: Option<&AccountId>) -> Vec<Attachment> {
        id.and_then(|u| self.attached.iter().find(|(x, _)| x == u))
            .map(|(_, a)| a.clone())
            .unwrap_or_default()
    }

    /// The connections of `id`.
    fn connections_of(&self, id: &AccountId) -> u16 {
        self.connections
            .iter()
            .find(|(x, _)| x == id)
            .map_or(0, |(_, n)| *n)
    }

    /// What `ls` says about root, which no list holds and no setting keeps
    /// out: where it is attached while it is connected, else nothing. On
    /// Windows (`windows`) root's place is held by an elevated
    /// administrator or SYSTEM.
    fn root_line(&self, windows: bool) -> Option<String> {
        if self.connections_of(&ROOT) == 0 {
            return None;
        }
        let list: Vec<String> = self
            .of(Some(&ROOT))
            .into_iter()
            .map(|a| clean(&a.session))
            .collect();
        let who = if windows {
            "An administrator or SYSTEM"
        } else {
            "root"
        };
        Some(if list.is_empty() {
            format!("{who} is connected and attached to no session.")
        } else {
            format!("{who} is attached to: {}.", names(&list))
        })
    }

    /// `root` in `ls --json`: `null` unless root is connected.
    fn root_json(&self) -> serde_json::Value {
        let n = self.connections_of(&ROOT);
        if n == 0 {
            return serde_json::Value::Null;
        }
        let attached: Vec<serde_json::Value> = self
            .of(Some(&ROOT))
            .iter()
            .map(|a| {
                serde_json::json!({
                    "session": a.session,
                    "role": role_word(a.role),
                    "pid": a.pid,
                    "since_ms": a.since_ms,
                })
            })
            .collect();
        serde_json::json!({"connections": n, "attached": attached})
    }
}

/// The daemon's sharing state over the private socket; `None` when the
/// daemon does not report it (an older daemon, or one that refused). An
/// account the daemon names by a security identifier that is not one is
/// left out.
pub(crate) fn sharing_status(d: &mut dyn Daemon) -> Option<SharingStatus> {
    use crabitty_session_proto::sharing::{ShareAccountId, ShareSocket};
    let (socket, accounts, applied) = d.sharing_status().ok()?;
    let id = |i: &ShareAccountId| match i {
        ShareAccountId::Uid(n) => Some(AccountId::Uid(*n)),
        ShareAccountId::Sid(s) => AccountId::parse(s).filter(|a| matches!(a, AccountId::Sid(_))),
    };
    let socket = match socket {
        ShareSocket::Off => SocketState::Off,
        ShareSocket::Listening { path } => SocketState::Listening(path),
        ShareSocket::Failed { reason } => SocketState::Failed(reason),
    };
    let role = |r: crabitty_session_proto::msg::Role| match r {
        crabitty_session_proto::msg::Role::ReadOnly => ShareRole::ReadOnly,
        crabitty_session_proto::msg::Role::ReadWrite => ShareRole::ReadWrite,
    };
    Some(SharingStatus {
        socket,
        attached: accounts
            .iter()
            .filter_map(|a| {
                let list = a
                    .attached
                    .iter()
                    .map(|x| Attachment {
                        session: x.session.clone(),
                        role: role(x.role),
                        pid: x.pid,
                        since_ms: x.since_ms,
                    })
                    .collect();
                Some((id(&a.id)?, list))
            })
            .collect(),
        connections: accounts
            .iter()
            .filter_map(|a| Some((id(&a.id)?, a.connections)))
            .collect(),
        applied,
    })
}

/// How long `allow` and `deny` wait for the daemon to apply what they
/// wrote (the daemon reloads its configuration on its own, a moment after
/// the file changed).
const SETTLE: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether `now`, a report taken after `allow` saved a changed entry for
/// the account `id`, tells the daemon's state after that change, given
/// `before`, its report from just before the save.
///
/// The report carries no number of the list it comes from, and not the
/// role or the sessions of an entry: what tells that the daemon has read
/// the new file is the account entering (or leaving) the accounts it
/// admits, or the shared socket's state changing (the daemon tries to make
/// a socket that failed again whenever it takes a new list). A report that
/// equals the one from before is the old state, except where nothing can
/// change: an account admitted already while the socket listens keeps the
/// socket listening, because the daemon never closes it while the list
/// admits someone. A failure that was there before is therefore reported
/// only once the account has come in, the reason has changed, or it has
/// lasted to the end of the wait. Without a report from before, the rule
/// of the report alone holds: the account is in it, or the socket failed.
fn allow_settled(before: Option<&SharingStatus>, now: &SharingStatus, id: &AccountId) -> bool {
    let has = |s: &SharingStatus| s.connections.iter().any(|(u, _)| u == id);
    let Some(b) = before else {
        return matches!(now.socket, SocketState::Failed(_)) || has(now);
    };
    if has(now) != has(b) || now.socket != b.socket {
        return true;
    }
    has(b) && matches!(b.socket, SocketState::Listening(_))
}

/// Asks the running daemon (never starting one) until `done` holds or
/// [`SETTLE`] has passed; the last report, or `None` without a daemon that
/// reports sharing.
fn settle(c: &dyn Connect, done: &dyn Fn(&SharingStatus) -> bool) -> Option<SharingStatus> {
    let until = std::time::Instant::now() + SETTLE;
    let mut d = c.connect(None, false).ok()?;
    loop {
        let s = sharing_status(&mut *d)?;
        if done(&s) || std::time::Instant::now() >= until {
            return Some(s);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Whether the daemon has applied the list a command wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Applied {
    /// No daemon runs, or it does not say which list it applied (a
    /// daemon of an earlier build).
    Unknown,
    /// Its report shows the list the command wrote.
    Yes,
    /// The wait ran out first.
    NotYet,
}

/// Asks the running daemon (never starting one) until its report shows
/// that it applied the list whose digest is `want`
/// ([`sharing::list_digest`]), or [`SETTLE`] has passed. A daemon that does
/// not say which list it applied is asked until `fallback` holds instead,
/// as before. The last report (`None` without a daemon that reports
/// sharing), and whether the list is known to be applied.
fn settle_list(
    c: &dyn Connect,
    want: &[u8; 32],
    fallback: &dyn Fn(&SharingStatus) -> bool,
) -> (Option<SharingStatus>, Applied) {
    let until = std::time::Instant::now() + SETTLE;
    let Ok(mut d) = c.connect(None, false) else {
        return (None, Applied::Unknown);
    };
    loop {
        let Some(s) = sharing_status(&mut *d) else {
            return (None, Applied::Unknown);
        };
        let applied = match s.applied {
            ListApplied::Unknown => Applied::Unknown,
            ListApplied::Digest(got) if got == *want => Applied::Yes,
            ListApplied::Digest(_) | ListApplied::Nothing => Applied::NotYet,
        };
        let done = match applied {
            Applied::Unknown => fallback(&s),
            Applied::Yes => true,
            Applied::NotYet => false,
        };
        if done || std::time::Instant::now() >= until {
            return (Some(s), applied);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// What `allow` and `deny` say when the daemon has not applied their list
/// within [`SETTLE`].
const NOT_APPLIED: &str = "The session daemon has not applied this change within 2 seconds; \
                           until it does, connections get the access from before.";

/// What could be learnt from the local daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Live {
    /// No daemon runs.
    NotRunning,
    /// A daemon may run but could not be asked; the reason.
    Unreachable(String),
    /// A daemon runs and does not report the sharing state.
    Silent,
    /// The daemon's report.
    Known(SharingStatus),
}

/// Asks the local daemon, without starting one.
fn probe(c: &dyn Connect) -> Live {
    match c.connect(None, false) {
        Err(ClientError::Transport(TransportError::NotRunning)) => Live::NotRunning,
        Err(e) => Live::Unreachable(port::message_for(&e)),
        Ok(mut d) => match sharing_status(&mut *d) {
            Some(s) => Live::Known(s),
            None => Live::Silent,
        },
    }
}

// ============================================================ words

fn role_word(r: ShareRole) -> &'static str {
    r.as_str()
}

/// "watch" or "watch and type in".
fn verb(r: ShareRole) -> &'static str {
    match r {
        ShareRole::ReadOnly => "watch",
        ShareRole::ReadWrite => "watch and type in",
    }
}

fn names(list: &[String]) -> String {
    list.join(", ")
}

/// "dana can now watch every session of yours on this machine." and its
/// forms.
fn can(e: &SharedAccount, now: &str) -> String {
    match &e.sessions {
        None => format!(
            "{} can {now}{} every session of yours on this machine.",
            e.user,
            verb(e.role)
        ),
        Some(s) => format!(
            "{} can {now}{} these sessions: {}.",
            e.user,
            verb(e.role),
            names(s)
        ),
    }
}

/// The warning before an account may type (R5).
fn typing_warning(user: &str, sessions: Option<&[String]>) -> String {
    let first = match sessions {
        None => format!("{user} will be able to type in your sessions."),
        Some(s) => format!(
            "{user} will be able to type in these sessions: {}.",
            names(s)
        ),
    };
    let mut t = format!(
        "{first}\n\nWhatever is typed there runs as you. {user} will be able to read, change and \
         delete your\nfiles, use your saved logins and SSH keys, and start programs that keep \
         running after you\ntake the access away. Taking the access away later does not undo \
         anything already done.\n"
    );
    if sessions.is_some() {
        t.push_str(
            "This is not limited to those sessions: a program started there can do anything \
             you can.\n",
        );
    }
    t.push_str("\nGive this only to someone you would hand your unlocked computer to.\n\n");
    t
}

/// The text of an entry's state in `ls`. On Windows (`windows`) the
/// highest authority an entry can name is SYSTEM.
fn state_text(state: AccountState, windows: bool) -> &'static str {
    match state {
        AccountState::Active => "",
        AccountState::NoSuchAccount => "no such account",
        AccountState::Duplicate => "listed twice, this entry is not used",
        AccountState::OwnAccount => "that is your own account",
        AccountState::Root if windows => "SYSTEM can already reach every session; not used",
        AccountState::Root => "root can already read every session; not used",
        AccountState::LookupFailed => "could not be looked up",
        AccountState::NotAPerson => "not one person's account (a group or another kind); not used",
    }
}

fn account_json(user: &str, id: Option<&AccountId>, e: &SharedAccount) -> serde_json::Value {
    let mut v = serde_json::json!({
        "user": user,
        "uid": id.and_then(AccountId::uid),
        "role": role_word(e.role),
        "sessions": e.sessions,
    });
    with_sid(&mut v, id);
    v
}

/// Adds `"sid"` to an account object when its account is named by a
/// security identifier (Windows); the Linux and macOS form is unchanged.
fn with_sid(v: &mut serde_json::Value, id: Option<&AccountId>) {
    if let Some(AccountId::Sid(sid)) = id {
        v["sid"] = serde_json::Value::String(sid.clone());
    }
}

fn print_json(con: &mut Console<'_>, v: &serde_json::Value) {
    let _ = writeln!(con.out, "{v}");
}

// ============================================================ allow

/// Reads one answer line from standard input (at most 64 bytes kept).
fn read_answer(con: &mut Console<'_>) -> String {
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    while let Ok(1) = con.stdin.read(&mut b) {
        if b[0] == b'\n' {
            break;
        }
        if line.len() < 64 {
            line.push(b[0]);
        }
    }
    String::from_utf8_lossy(&line).trim().to_owned()
}

#[allow(clippy::too_many_arguments)]
fn allow(
    env: &Env<'_>,
    own: &AccountId,
    json: bool,
    c: &dyn Connect,
    con: &mut Console<'_>,
    user: &str,
    role: Option<ShareRole>,
    sessions: &[String],
    yes: bool,
) -> u8 {
    // Root's own sessions are never shared.
    if sharing::is_root_id(own) {
        return fail(con, exit_code::FAILURE, ROOT_OWNER_REFUSED);
    }
    let place = match locate(&env.files) {
        Ok(p) => p,
        Err(b) => {
            return fail(
                con,
                exit_code::FAILURE,
                &format!("{} Nothing was changed.", b.text()),
            );
        }
    };
    // USER must be an account of this machine (5.2), and not one that
    // cannot be listed.
    let uid = match resolve_id(env, user) {
        Ok(Some(id)) => id,
        Ok(None) if env.windows.is_some() => {
            return fail(
                con,
                exit_code::FAILURE,
                &format!(
                    "no account named {user} on this machine; for an account the system \
                     cannot look up, give its security identifier: `{} access allow S-1-5-21-…`",
                    crabitty_brand::BINARY_NAME
                ),
            );
        }
        Ok(None) => {
            return fail(
                con,
                exit_code::FAILURE,
                &format!(
                    "no account named {user} on this machine; for an account the system \
                     cannot look up, give its number: `{} access allow '#1001'`",
                    crabitty_brand::BINARY_NAME
                ),
            );
        }
        // The system knows the name and says it is no person's account
        // (Windows: a group given by its name).
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
            return fail(
                con,
                exit_code::FAILURE,
                &sharing::not_a_person_refused(user),
            );
        }
        Err(e) => {
            return fail(
                con,
                exit_code::FAILURE,
                &format!(
                    "{user} could not be looked up ({}). Nothing was changed.",
                    clean(&e.to_string())
                ),
            );
        }
    };
    if sharing::is_root_id(&uid) {
        let said = if matches!(uid, AccountId::Sid(_)) {
            sharing::SYSTEM_REFUSED
        } else {
            ROOT_REFUSED
        };
        return fail(con, exit_code::FAILURE, said);
    }
    if uid == *own {
        return fail(
            con,
            exit_code::FAILURE,
            &format!("{user} is your own account, which can always attach to your sessions."),
        );
    }
    // On Windows a group's security identifier has the form of a person's;
    // the system says which it is. One it cannot look up now (an account
    // of a directory that is offline) is taken as before.
    if is_person(env, &uid) == Some(false) {
        return fail(
            con,
            exit_code::FAILURE,
            &sharing::not_a_person_refused(user),
        );
    }
    // On Windows `Dana` is the entry `dana` ([`sharing::same_user`]).
    let at = place
        .list
        .iter()
        .position(|e| sharing::same_user(&e.user, user));
    if at.is_none()
        && let Some(other) = same_account(env, own, &place.list, &uid)
    {
        return fail(
            con,
            exit_code::FAILURE,
            &format!(
                "That account is already on the list as {other}. Nothing was changed; use \
                 `{} access allow {other}` to change it.",
                crabitty_brand::BINARY_NAME
            ),
        );
    }
    let old = at.map(|i| place.list[i].clone());
    let mut notes: Vec<String> = Vec::new();
    let new = match &old {
        None => SharedAccount {
            user: user.to_owned(),
            role: role.unwrap_or_default(),
            sessions: (!sessions.is_empty()).then(|| sessions.to_vec()),
        },
        Some(o) => {
            let mut n = o.clone();
            if let Some(r) = role {
                n.role = r;
            }
            match (&o.sessions, sessions.is_empty()) {
                (None, false) => notes.push(format!(
                    "{user} already has every session, so no session names were added."
                )),
                (Some(had), true) => {
                    notes.push(format!(
                        "{user} had only these sessions: {}. Now {user} has every session.",
                        names(had)
                    ));
                    n.sessions = None;
                }
                (Some(had), false) => {
                    let mut list = had.clone();
                    for s in sessions {
                        if !list.contains(s) {
                            list.push(s.clone());
                        }
                    }
                    n.sessions = Some(list);
                }
                (None, true) => {}
            }
            n
        }
    };
    let changed = old.as_ref() != Some(&new);
    // Typing is granted anew: a new read-write entry, a role raised to
    // read-write, or a read-write entry that reaches more sessions.
    let widens = |o: &SharedAccount| match (&o.sessions, &new.sessions) {
        (_, None) => o.sessions.is_some(),
        (None, Some(_)) => false,
        (Some(a), Some(b)) => b.iter().any(|s| !a.contains(s)),
    };
    let grants_typing = new.role == ShareRole::ReadWrite
        && match &old {
            None => true,
            Some(o) => o.role == ShareRole::ReadOnly || widens(o),
        };
    if grants_typing && !yes && !con.interactive {
        let flag = if role == Some(ShareRole::ReadWrite) {
            " --rw"
        } else {
            ""
        };
        return fail(
            con,
            exit_code::USAGE,
            &format!("access allow{flag} needs --yes when there is no terminal to ask in"),
        );
    }
    if grants_typing {
        let _ = write!(con.err, "{}", typing_warning(user, new.sessions.as_deref()));
        if !yes {
            let _ = write!(con.err, "Type yes to continue: ");
            let _ = con.err.flush();
            if read_answer(con) != "yes" {
                return fail(con, exit_code::FAILURE, "Nothing was changed.");
            }
        }
    }
    // The daemon's report from before the change, which the report after
    // it is told apart from (a daemon that has not read the new file yet
    // still answers with the old state).
    let before = if changed && !json {
        settle(c, &|_| true)
    } else {
        None
    };
    // The digest of the list written, which the daemon reports once it
    // has applied it.
    let written = if changed {
        let mut list = place.list.clone();
        match at {
            Some(i) => list[i] = new.clone(),
            None => list.push(new.clone()),
        }
        if let Err(e) = save(&place, &list) {
            return fail(
                con,
                exit_code::FAILURE,
                &format!(
                    "{} could not be saved: {}. Nothing was changed.",
                    shown(&place.target.path),
                    clean(&e)
                ),
            );
        }
        Some(sharing::list_digest(&list))
    } else {
        None
    };
    if json {
        let mut v = serde_json::json!({
            "v": 1,
            "changed": changed,
            "account": account_json(user, Some(&uid), &new),
        });
        // Until the daemon has applied the list; one that does not say
        // which list it applied is not waited for, as before.
        if let Some(want) = &written {
            match settle_list(c, want, &|_| true).1 {
                Applied::Yes => v["applied"] = serde_json::Value::Bool(true),
                Applied::NotYet => v["applied"] = serde_json::Value::Bool(false),
                Applied::Unknown => {}
            }
        }
        print_json(con, &v);
        return exit_code::SUCCESS;
    }
    // When a daemon runs: once it has applied the list written (or, for a
    // daemon that does not say, once its report shows the state after this
    // change), or after a while, whether its shared socket works.
    let (live, applied) = match &written {
        Some(want) => settle_list(c, want, &|s| allow_settled(before.as_ref(), s, &uid)),
        None => (settle(c, &|_| true), Applied::Unknown),
    };
    let out = &mut *con.out;
    if !changed {
        let _ = writeln!(out, "Nothing changed.");
    }
    for n in &notes {
        let _ = writeln!(out, "{n}");
    }
    let _ = writeln!(out, "{}", can(&new, if changed { "now " } else { "" }));
    let _ = writeln!(out, "That includes earlier output still in the scrollback.");
    let owner = name_of_id(env, own).unwrap_or_else(|| match own {
        AccountId::Uid(n) => format!("'#{n}'"),
        AccountId::Sid(s) => s.clone(),
    });
    let _ = writeln!(
        out,
        "{user} attaches with: {} attach --of {owner}",
        crabitty_brand::BINARY_NAME
    );
    if own.uid().and_then(|u| (env.lingering)(u)) == Some(false) {
        let _ = writeln!(
            out,
            "Sharing stops when you log out of this machine. `loginctl enable-linger` keeps \
             your sessions running."
        );
    }
    // A report from before the daemon applied the change says nothing
    // about the socket after it.
    if applied == Applied::NotYet {
        let _ = writeln!(out, "{NOT_APPLIED}");
    } else if let Some(SharingStatus {
        socket: SocketState::Failed(reason),
        ..
    }) = &live
    {
        let _ = writeln!(
            out,
            "Saved, but sharing is not working: {}",
            common::clean(reason)
        );
    }
    exit_code::SUCCESS
}

/// The `user` of an entry other than by that name that resolves to `id`.
fn same_account(
    env: &Env<'_>,
    own: &AccountId,
    list: &[SharedAccount],
    id: &AccountId,
) -> Option<String> {
    resolved(env, own, list)
        .into_iter()
        .find(|r| r.id.as_ref() == Some(id))
        .map(|r| r.user)
}

/// The `user` of the entry of `list` that admits the account `id`.
fn still_admitted(
    env: &Env<'_>,
    own: &AccountId,
    list: &[SharedAccount],
    id: &AccountId,
) -> Option<String> {
    resolved(env, own, list)
        .into_iter()
        .find(|r| r.id.as_ref() == Some(id) && r.state.is_active())
        .map(|r| r.user)
}

// ============================================================ deny

fn deny(
    env: &Env<'_>,
    own: &AccountId,
    json: bool,
    c: &dyn Connect,
    con: &mut Console<'_>,
    user: &str,
    sessions: &[String],
) -> u8 {
    let place = match locate(&env.files) {
        Ok(p) => p,
        Err(b) => {
            return fail(
                con,
                exit_code::FAILURE,
                &format!(
                    "{} Nothing was changed; whatever access {user} had, {user} still has.",
                    b.text()
                ),
            );
        }
    };
    let nothing = |con: &mut Console<'_>, account: Option<&SharedAccount>, text: &str| -> u8 {
        if json {
            let a = account.map_or(serde_json::Value::Null, |a| {
                let id = resolve_id(env, &a.user).ok().flatten();
                account_json(&a.user, id.as_ref(), a)
            });
            print_json(
                con,
                &serde_json::json!({"v": 1, "changed": false, "account": a}),
            );
        } else {
            let _ = writeln!(con.out, "{text}");
        }
        exit_code::SUCCESS
    };
    let Some(at) = place
        .list
        .iter()
        .position(|e| sharing::same_user(&e.user, user))
    else {
        // Not under that name; the same account under another name is
        // not quietly left in place.
        if let Ok(Some(id)) = resolve_id(env, user)
            && let Some(other) = same_account(env, own, &place.list, &id)
        {
            return fail(
                con,
                exit_code::FAILURE,
                &format!(
                    "{user} is not on the list under that name, but the same account is listed \
                     as {other}. Nothing was changed; {other} still has access. Remove it with \
                     `{} access deny {other}`.",
                    crabitty_brand::BINARY_NAME
                ),
            );
        }
        return nothing(con, None, &format!("{user} is not on the list."));
    };
    let old = place.list[at].clone();
    // The daemon's count before the change, to say how many connections
    // it closed, and whether it says which list it applied.
    let id = resolve_id(env, user).ok().flatten();
    let before = settle(c, &|_| true);
    let mut list = place.list.clone();
    let mut kept: Option<SharedAccount> = None;
    let mut missing: Vec<String> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    if sessions.is_empty() {
        list.remove(at);
    } else {
        let Some(had) = &old.sessions else {
            let b = crabitty_brand::BINARY_NAME;
            return fail(
                con,
                exit_code::FAILURE,
                &format!(
                    "{user} has every session. Remove the account with `{b} access deny \
                     {user}`, then allow only the sessions to keep with `{b} access allow {user} -t NAME`."
                ),
            );
        };
        let left: Vec<String> = had
            .iter()
            .filter(|s| !sessions.contains(s))
            .cloned()
            .collect();
        for s in sessions {
            if had.contains(s) {
                removed.push(s.clone());
            } else {
                missing.push(s.clone());
            }
        }
        if removed.is_empty() {
            return nothing(
                con,
                Some(&old),
                &format!(
                    "{user} does not have these sessions: {}. Nothing changed.",
                    names(&missing)
                ),
            );
        }
        if left.is_empty() {
            // Never widened: without names the entry would mean every
            // session.
            list.remove(at);
        } else {
            let mut e = old.clone();
            e.sessions = Some(left);
            list[at] = e.clone();
            kept = Some(e);
        }
    }
    if let Err(e) = save(&place, &list) {
        return fail(
            con,
            exit_code::FAILURE,
            &format!(
                "{} could not be saved: {}. Nothing was changed; {user} still has access.",
                shown(&place.target.path),
                clean(&e)
            ),
        );
    }
    // The entry is gone. A second entry for the same account (written by
    // hand; `allow` refuses to add one) did not count while this one was
    // there and counts from now on, so the account is not said to have
    // lost its access.
    let also = if kept.is_none() {
        id.as_ref()
            .and_then(|id| still_admitted(env, own, &list, id))
    } else {
        None
    };
    // The digest of the list written, which the daemon reports once it has
    // applied it.
    let want = sharing::list_digest(&list);
    // A daemon that says which list it applied is waited for until it has
    // applied this one; with one that does not, the wait is as before.
    let reports_list = before
        .as_ref()
        .is_some_and(|b| b.applied != ListApplied::Unknown);
    if json {
        let a = kept.as_ref().map_or(serde_json::Value::Null, |a| {
            let id = resolve_id(env, &a.user).ok().flatten();
            account_json(&a.user, id.as_ref(), a)
        });
        let mut v = serde_json::json!({"v": 1, "changed": true, "account": a});
        if let Some(other) = &also {
            v["also_listed_as"] = serde_json::Value::String(other.clone());
        }
        if reports_list {
            match settle_list(c, &want, &|_| true).1 {
                Applied::Yes => v["applied"] = serde_json::Value::Bool(true),
                Applied::NotYet => v["applied"] = serde_json::Value::Bool(false),
                Applied::Unknown => {}
            }
        }
        print_json(con, &v);
        return if also.is_some() {
            exit_code::FAILURE
        } else {
            exit_code::SUCCESS
        };
    }
    if let Some(other) = also {
        return fail(
            con,
            exit_code::FAILURE,
            &format!(
                "The entry {user} was removed, but the same account is also listed as {other} \
                 and still has access. Remove it with `{} access deny {other}`.",
                crabitty_brand::BINARY_NAME
            ),
        );
    }
    // Until the daemon has closed what it must (or after a while): its
    // count after. A report taken before the daemon has read the new file
    // still shows the old state, so the wait ends only on a change that the
    // new list makes, never on what already held before the save.
    let mut applied = Applied::Unknown;
    let closed = match (&id, &before) {
        // The daemon applies the list, closes what the new list no longer
        // covers and takes its count in one turn: its first report with
        // the new list counts what was closed.
        _ if reports_list => {
            let (after, a) = settle_list(c, &want, &|_| true);
            applied = a;
            match (&id, &before, &after) {
                (Some(id), Some(b), Some(s)) if a == Applied::Yes => {
                    Some(b.connections_of(id).saturating_sub(s.connections_of(id)))
                }
                _ => None,
            }
        }
        (Some(id), Some(b)) => {
            let had = b.connections_of(id);
            let shown = b.of(Some(id));
            // Attachments to a removed session, which the daemon ends.
            let ending = shown.iter().any(|a| removed.contains(&a.session));
            // Connections the report shows no attachment of: a control
            // attachment to a removed session ends too, and the report
            // does not name it.
            let unseen = usize::from(had) > shown.len();
            if had == 0 || (kept.is_some() && !ending && !unseen) {
                // Nothing of the account's can be closed by this change.
                Some(0)
            } else {
                let gone = |s: &SharingStatus| match &kept {
                    None => s.connections_of(id) == 0,
                    Some(_) if ending => {
                        s.of(Some(id)).iter().all(|a| !removed.contains(&a.session))
                    }
                    Some(_) => s.connections_of(id) < had,
                };
                settle(c, &gone).map(|a| had.saturating_sub(a.connections_of(id)))
            }
        }
        _ => None,
    };
    let count = match closed {
        Some(1) => " 1 connection closed.".to_owned(),
        Some(n) => format!(" {n} connections closed."),
        None => String::new(),
    };
    let out = &mut *con.out;
    match &kept {
        None => {
            let _ = writeln!(out, "{user} no longer has access.{count}");
        }
        Some(e) => {
            let _ = writeln!(
                out,
                "{user} can no longer attach to these sessions: {}.{count}",
                names(&removed)
            );
            let _ = writeln!(out, "{}", can(e, "still "));
        }
    }
    if !missing.is_empty() {
        let _ = writeln!(
            out,
            "{user} did not have these sessions: {}.",
            names(&missing)
        );
    }
    if applied == Applied::NotYet {
        let _ = writeln!(out, "{NOT_APPLIED}");
    }
    exit_code::SUCCESS
}

// ============================================================ ls

fn ls(env: &Env<'_>, own: &AccountId, json: bool, c: &dyn Connect, con: &mut Console<'_>) -> u8 {
    let place = match locate(&env.files) {
        Ok(p) => p,
        Err(b) => {
            let detail = if b.line > 0 {
                format!(" {}", clean(&b.message))
            } else {
                String::new()
            };
            return fail(con, exit_code::FAILURE, &format!("{}{detail}", b.text()));
        }
    };
    let resolved = resolved(env, own, &place.list);
    let live = probe(c);
    // The words of the system the commands run on (its shared pipe, its
    // highest authority), from the environment they were given.
    let windows = env.os == "windows";
    let status = match &live {
        Live::Known(s) => Some(s),
        _ => None,
    };
    if json {
        let socket = match status.map(|s| &s.socket) {
            Some(SocketState::Listening(p)) => {
                serde_json::json!({"state": "listening", "path": p, "reason": null})
            }
            Some(SocketState::Off) => {
                serde_json::json!({"state": "off", "path": null, "reason": null})
            }
            Some(SocketState::Failed(r)) => {
                serde_json::json!({"state": "failed", "path": null, "reason": r})
            }
            None => serde_json::json!({"state": "unknown", "path": null, "reason": null}),
        };
        let accounts: Vec<serde_json::Value> = resolved
            .iter()
            .map(|r| {
                let attached = status.map(|s| {
                    s.of(r.id.as_ref())
                        .iter()
                        .map(|a| {
                            serde_json::json!({
                                "session": a.session,
                                "role": role_word(a.role),
                                "pid": a.pid,
                                "since_ms": a.since_ms,
                            })
                        })
                        .collect::<Vec<_>>()
                });
                let mut v = serde_json::json!({
                    "user": r.user,
                    "uid": r.uid,
                    "role": role_word(r.role),
                    "sessions": r.sessions,
                    "state": r.state.as_str(),
                    "attached": attached,
                });
                with_sid(&mut v, r.id.as_ref());
                v
            })
            .collect();
        print_json(
            con,
            &serde_json::json!({
                "v": 1,
                "file": place.source.as_ref().map(|p| p.display().to_string()),
                "socket": socket,
                "accounts": accounts,
                "root": status.map_or(serde_json::Value::Null, SharingStatus::root_json),
            }),
        );
        return exit_code::SUCCESS;
    }
    let out = &mut *con.out;
    match &place.source {
        Some(file) if !resolved.is_empty() => {
            let _ = writeln!(
                out,
                "Accounts that can attach to your sessions (from {}):\n",
                shown(file)
            );
            table(out, &resolved, status, windows);
            let _ = writeln!(out);
        }
        _ => {
            let _ = writeln!(out, "No other account can attach to your sessions.");
        }
    }
    if let Some(line) = status.and_then(|s| s.root_line(windows)) {
        let _ = writeln!(out, "{line}");
    }
    if let Some(user_file) = &place.hidden {
        let _ = writeln!(
            out,
            "{} also has a list. It is not used while {LOCAL_FILE_NAME} has one.",
            shown(user_file)
        );
    }
    match &live {
        Live::NotRunning => {
            let _ = writeln!(out, "The session daemon is not running.");
        }
        Live::Unreachable(m) => {
            let _ = writeln!(
                out,
                "The session daemon could not be reached: {}.",
                clean(m)
            );
        }
        Live::Silent => {
            let _ = writeln!(
                out,
                "This build of the session daemon does not report who is attached."
            );
        }
        Live::Known(s) => {
            let line = match &s.socket {
                SocketState::Listening(p) => format!("listening at {}", common::clean(p)),
                SocketState::Off => "off".into(),
                SocketState::Failed(r) => format!("not working: {}", common::clean(r)),
            };
            let what = if windows {
                "Shared pipe"
            } else {
                "Shared socket"
            };
            let _ = writeln!(out, "{what}: {line}");
        }
    }
    exit_code::SUCCESS
}

/// The rows of `ls`, in the words of Windows (`windows`) or of Linux and
/// macOS.
fn table(
    out: &mut dyn std::io::Write,
    rows: &[ResolvedAccount],
    status: Option<&SharingStatus>,
    windows: bool,
) {
    let scope = |r: &ResolvedAccount| match &r.sessions {
        None => "every session".to_owned(),
        Some(s) => names(s),
    };
    let wu = rows.iter().map(|r| r.user.len()).max().unwrap_or(0);
    let ws = rows.iter().map(|r| scope(r).len()).max().unwrap_or(0);
    for r in rows {
        let state = match (r.state, status) {
            (AccountState::Active, Some(s)) => {
                let a = s.of(r.id.as_ref());
                if a.is_empty() {
                    "not attached".to_owned()
                } else {
                    let list: Vec<String> = a.iter().map(|x| x.session.clone()).collect();
                    format!("attached: {}", names(&list))
                }
            }
            (st, _) => state_text(st, windows).to_owned(),
        };
        let line = format!(
            "  {:wu$}   {:10}   {:ws$}   {state}",
            r.user,
            role_word(r.role),
            scope(r)
        );
        let _ = writeln!(out, "{}", line.trim_end());
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::super::pair::common::ShareState;
    use super::super::pair::common::testing::{Fake, FakeConnect, Io, words};
    use super::*;
    use crabitty_session_proto::msg::Role;
    use crabitty_session_proto::sharing::{
        ShareAccountById, ShareAccountId, ShareAttachment, ShareSocket,
    };

    const PASSWD: &str = "\
root:x:0:0::/root:/bin/sh
alex:x:1000:1000:Alex:/home/alex:/bin/sh
dana:x:1001:1001::/home/dana:/bin/sh
sam:x:1002:1002::/home/sam:/bin/sh
kim:x:1003:1003::/home/kim:/bin/sh
toor:x:0:0::/root:/bin/sh
";

    /// A private folder with a passwd file and a config folder; the files
    /// of `Files` point into it. Nothing of the real machine is read: no
    /// lookup program is named.
    struct Fixture {
        dir: PathBuf,
        files: Files,
        lookup: Lookup,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = crabitty_sessiond::testing::private_root().expect("dir");
            let passwd = dir.join("passwd");
            std::fs::write(&passwd, PASSWD).expect("passwd");
            let conf = dir.join("config");
            std::fs::create_dir_all(&conf).expect("config dir");
            Self {
                files: Files {
                    system: Some(dir.join("system.toml")),
                    user: Some(conf.join("config.toml")),
                    local: Some(conf.join(LOCAL_FILE_NAME)),
                },
                lookup: Lookup {
                    passwd,
                    getent: Vec::new(),
                    loginctl: Vec::new(),
                    deadline: std::time::Duration::from_secs(2),
                },
                dir,
            }
        }

        fn user(&self) -> &Path {
            self.files.user.as_deref().unwrap()
        }

        fn local(&self) -> &Path {
            self.files.local.as_deref().unwrap()
        }

        fn system(&self) -> &Path {
            self.files.system.as_deref().unwrap()
        }

        fn read(p: &Path) -> String {
            std::fs::read_to_string(p).unwrap_or_default()
        }

        /// The list `local.toml`, then the user file, give.
        fn users(p: &Path) -> Vec<String> {
            crabitty_config::parse_str(&Self::read(p), Layer::Local)
                .expect("loads")
                .config
                .sharing
                .accounts
                .iter()
                .map(|a| {
                    let mut s = format!("{}:{}", a.user, a.role.as_str());
                    if let Some(n) = &a.sessions {
                        s.push(':');
                        s.push_str(&n.join(","));
                    }
                    s
                })
                .collect()
        }

        /// Runs `args` (the words after `access`) with `io`.
        fn run_with(
            &self,
            io: &mut Io,
            args: &[&str],
            lingering: Option<bool>,
            c: &dyn Connect,
        ) -> u8 {
            let (op, json) = parse(&words(args)).expect("parses");
            let linger = move |_: u32| lingering;
            // The fixture's accounts as this system names them: by uid
            // through the passwd file on Linux and macOS; on Windows by
            // security identifier, where the forms of the list and of the
            // config file are Windows' own.
            let ids = FixtureIds;
            let (own_uid, os, windows) = if cfg!(windows) {
                (
                    None,
                    "windows",
                    Some((&ids as &dyn AccountIds, AccountId::Sid(sid(1000)))),
                )
            } else {
                (Some(1000), "linux", None)
            };
            let env = Env {
                files: self.files.clone(),
                lookup: self.lookup.clone(),
                own_uid,
                os,
                lingering: &linger,
                windows,
            };
            io.run(|con| run(&op, json, &env, c, con))
        }

        fn run(&self, args: &[&str]) -> (u8, String, String) {
            let mut io = Io::new("");
            let c = no_daemon();
            let code = self.run_with(&mut io, args, Some(true), &c);
            (code, io.out(), io.err())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn no_daemon() -> FakeConnect {
        let mut c = FakeConnect::new(Fake::default());
        c.down = true;
        c
    }

    /// The security identifier the fixture gives the account with the
    /// uid `n` of [`PASSWD`] on Windows.
    fn sid(n: u32) -> String {
        format!("S-1-5-21-7-{n}")
    }

    /// The fixture's account `n` as a list entry names it by number:
    /// `#n` on Linux and macOS, its security identifier on Windows.
    fn num(n: u32) -> String {
        if cfg!(windows) {
            sid(n)
        } else {
            format!("#{n}")
        }
    }

    /// The fixture's account `n` as this system names it.
    fn id(n: u32) -> AccountId {
        if cfg!(windows) {
            AccountId::Sid(sid(n))
        } else {
            AccountId::Uid(n)
        }
    }

    /// An account object of the JSON output for the fixture's account `n`:
    /// `uid` on Linux and macOS; `"uid": null` and `sid` on Windows.
    fn with_id(mut v: serde_json::Value, n: u32) -> serde_json::Value {
        if cfg!(windows) {
            v["uid"] = serde_json::Value::Null;
            v["sid"] = serde_json::Value::String(sid(n));
        } else {
            v["uid"] = n.into();
        }
        v
    }

    /// The accounts of [`PASSWD`] as Windows' lookup would give them:
    /// `toor`, a second name of the highest authority there, is SYSTEM.
    struct FixtureIds;

    impl AccountIds for FixtureIds {
        fn resolve_id(&self, user: &str) -> std::io::Result<Option<AccountId>> {
            if let Some(id @ AccountId::Sid(_)) = AccountId::parse(user) {
                return Ok(Some(id));
            }
            // Windows looks names up without regard to case.
            Ok(match user.to_ascii_lowercase().as_str() {
                "toor" => Some(AccountId::Sid(sharing::SYSTEM_SID.into())),
                "alex" => Some(AccountId::Sid(sid(1000))),
                "dana" => Some(AccountId::Sid(sid(1001))),
                "sam" => Some(AccountId::Sid(sid(1002))),
                "kim" => Some(AccountId::Sid(sid(1003))),
                _ => None,
            })
        }

        fn name_of_id(&self, id: &AccountId) -> Option<String> {
            (*id == AccountId::Sid(sid(1000))).then(|| "alex".to_owned())
        }
    }

    /// Broken, this shows a command read wrongly, an account of the wrong
    /// form for this system (root on Linux and macOS, SYSTEM or a group on
    /// Windows) accepted, or the usage naming the other system's forms.
    #[test]
    fn parses() {
        let p = |w: &[&str]| parse(&words(w));
        let by_number = num(1001);
        let n = by_number.as_str();
        assert_eq!(
            p(&["allow", "dana"]).unwrap(),
            (
                Op::Allow {
                    user: "dana".into(),
                    role: None,
                    sessions: vec![],
                    yes: false
                },
                false
            )
        );
        assert_eq!(
            p(&[
                "allow", n, "--rw", "-t", "build", "-t", "deploy", "-t", "build", "--yes", "--json"
            ])
            .unwrap(),
            (
                Op::Allow {
                    user: by_number.clone(),
                    role: Some(ShareRole::ReadWrite),
                    sessions: vec!["build".into(), "deploy".into()],
                    yes: true
                },
                true
            )
        );
        assert_eq!(
            p(&["allow", "dana", "--ro"]).unwrap().0,
            Op::Allow {
                user: "dana".into(),
                role: Some(ShareRole::ReadOnly),
                sessions: vec![],
                yes: false
            }
        );
        assert_eq!(
            p(&["deny", "dana", "-t", "build"]).unwrap().0,
            Op::Deny {
                user: "dana".into(),
                sessions: vec!["build".into()]
            }
        );
        assert_eq!(p(&["ls", "--json"]).unwrap(), (Op::Ls, true));
        assert_eq!(p(&["list"]).unwrap(), (Op::Ls, false));
        for bad in [
            &[][..],
            &["--json"],
            &["grant", "dana"],
            &["allow"],
            &["allow", "dana", "sam"],
            &["allow", "dana", "--rw", "--ro"],
            &["allow", "#0"],
            &["allow", "1001"],
            &["allow", "-dana"],
            &["allow", "da:na"],
            &["allow", "dana", "-t"],
            &["allow", "dana", "-t", "tmux:main"],
            &["allow", "dana", "-t", "a b"],
            &["deny", "dana", "--rw"],
            &["deny", "dana", "--yes"],
            &["deny"],
            &["ls", "dana"],
            &["ls", "-t", "build"],
            &["allow", "dana", "-H", "box"],
        ] {
            assert!(p(bad).is_err(), "{bad:?}");
        }
        // Root's names on Linux and macOS (`da na` is a name only Windows
        // allows); on Windows SYSTEM's and a group's identifier.
        let tops: &[&str] = if cfg!(windows) {
            &["SYSTEM", "NT AUTHORITY\\SYSTEM", "S-1-5-18", "S-1-5-32-544"]
        } else {
            &["root", "da na"]
        };
        for &top in tops {
            assert!(p(&["allow", top]).is_err(), "{top:?}");
        }
        // No word at all is a usage error, with the usage.
        assert!(p(&[]).unwrap_err().contains("allow, deny or ls"));
        assert!(usage().contains("access allow USER"));
        assert!(usage_for(false).contains("'#1001'"));
        assert!(usage_for(true).contains("DOMAIN\\name"));
        assert!(!usage_for(true).contains('#'));
    }

    #[test]
    fn other_platforms_answer_and_write_nothing() {
        assert_eq!(sharing::platform_refusal("linux"), None);
        assert_eq!(sharing::platform_refusal("macos"), None);
        assert_eq!(sharing::platform_refusal("windows"), None);
        for (os, name) in [("freebsd", "FreeBSD"), ("ios", "iOS")] {
            assert_eq!(
                sharing::platform_refusal(os).unwrap(),
                format!("Sharing sessions with other accounts is not available on {name} yet.")
            );
        }
        let f = Fixture::new();
        for args in [&["allow", "dana"][..], &["deny", "dana"], &["ls"]] {
            let (op, json) = parse(&words(args)).unwrap();
            let linger = |_: u32| -> Option<bool> { None };
            let env = Env {
                files: f.files.clone(),
                lookup: f.lookup.clone(),
                own_uid: Some(1000),
                os: "freebsd",
                lingering: &linger,
                windows: None,
            };
            let mut io = Io::new("");
            let c = no_daemon();
            assert_eq!(io.run(|con| run(&op, json, &env, &c, con)), 1);
            assert!(
                io.err().contains("not available on FreeBSD yet"),
                "{}",
                io.err()
            );
            assert!(c.hosts.borrow().is_empty(), "no daemon asked");
        }
        assert!(!f.local().exists() && !f.user().exists());
    }

    #[test]
    fn root_cannot_share_its_sessions_and_nothing_is_written() {
        let f = Fixture::new();
        let (op, json) = parse(&words(&["allow", "dana", "--rw", "--yes"])).unwrap();
        let linger = |_: u32| -> Option<bool> { None };
        let env = Env {
            files: f.files.clone(),
            lookup: f.lookup.clone(),
            own_uid: Some(0),
            os: "linux",
            lingering: &linger,
            windows: None,
        };
        let mut io = Io::new("");
        let c = no_daemon();
        assert_eq!(io.run(|con| run(&op, json, &env, &c, con)), 1);
        assert!(
            io.err().contains(
                "Root's sessions cannot be shared with other accounts. Nothing was changed."
            ),
            "{}",
            io.err()
        );
        assert!(c.hosts.borrow().is_empty(), "no daemon asked");
        assert!(!f.local().exists() && !f.user().exists());
    }

    #[test]
    fn a_new_entry_goes_to_local_toml() {
        let f = Fixture::new();
        let (code, out, err) = f.run(&["allow", "dana"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(Fixture::users(f.local()), ["dana:read-only"]);
        assert!(!f.user().exists(), "the user file is not created");
        assert_eq!(
            out,
            format!(
                "dana can now watch every session of yours on this machine.\n\
                 That includes earlier output still in the scrollback.\n\
                 dana attaches with: {} attach --of alex\n",
                crabitty_brand::BINARY_NAME
            )
        );
        // With session names, and an account given by number (on Windows
        // by its security identifier).
        let n = num(1002);
        let n = n.as_str();
        let (code, out, _) = f.run(&["allow", n, "-t", "build", "-t", "deploy"]);
        assert_eq!(code, 0);
        let said = format!("{n} can now watch these sessions: build, deploy.\n");
        assert!(out.starts_with(&said), "{out}");
        assert_eq!(
            Fixture::users(f.local()),
            [
                "dana:read-only".to_owned(),
                format!("{n}:read-only:build,deploy"),
            ]
        );
    }

    /// Windows' lookup, standing in: `dana` and `sam` are accounts named by
    /// a security identifier, `me` is this account.
    struct WinIds;

    const ME_SID: &str = "S-1-5-21-9-1001";

    impl AccountIds for WinIds {
        fn resolve_id(&self, user: &str) -> std::io::Result<Option<AccountId>> {
            Ok(match user {
                "dana" => Some(AccountId::Sid("S-1-5-21-9-1002".into())),
                "sam" => Some(AccountId::Sid("S-1-5-21-9-1002".into())),
                "me" => Some(AccountId::Sid(ME_SID.into())),
                "SYSTEM" => Some(AccountId::Sid("S-1-5-18".into())),
                _ => None,
            })
        }

        fn name_of_id(&self, id: &AccountId) -> Option<String> {
            (*id == AccountId::Sid(ME_SID.into())).then(|| "PC1\\alex".to_owned())
        }
    }

    /// Broken, this shows the commands refused on Windows, an account
    /// there given a made-up uid or written without its security
    /// identifier in the JSON, the owner's own account or a second name of
    /// a listed account let onto the list, or the attach line naming the
    /// owner wrongly.
    #[test]
    fn on_windows_accounts_are_named_by_their_sid() {
        let f = Fixture::new();
        let ids = WinIds;
        let go = |args: &[&str]| {
            let (op, json) = parse(&words(args)).expect("parses");
            let linger = |_: u32| -> Option<bool> { Some(false) };
            let env = Env {
                files: f.files.clone(),
                lookup: f.lookup.clone(),
                own_uid: None,
                os: "windows",
                lingering: &linger,
                windows: Some((&ids as &dyn AccountIds, AccountId::Sid(ME_SID.into()))),
            };
            let mut io = Io::new("");
            let c = no_daemon();
            let code = io.run(|con| run(&op, json, &env, &c, con));
            (code, io.out(), io.err())
        };
        let (code, out, _) = go(&["allow", "dana", "--json"]);
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["account"],
            serde_json::json!({"user": "dana", "uid": null, "sid": "S-1-5-21-9-1002",
                "role": "read-only", "sessions": null})
        );
        assert_eq!(Fixture::users(f.local()), ["dana:read-only"]);
        // The same account under another name, the owner, SYSTEM.
        let (code, _, err) = go(&["allow", "sam"]);
        assert_eq!(code, 1);
        assert!(err.contains("already on the list as dana"), "{err}");
        let (code, _, err) = go(&["allow", "me"]);
        assert_eq!(code, 1);
        assert!(err.contains("is your own account"), "{err}");
        assert_eq!(Fixture::users(f.local()), ["dana:read-only"]);
        // Text: the attach line names the owner from its SID; nothing
        // about lingering, which Windows does not have.
        let (code, out, _) = go(&["allow", "dana", "-t", "x"]);
        assert_eq!(code, 0);
        assert!(out.contains("attach --of PC1\\alex"), "{out}");
        assert!(!out.contains("loginctl"), "{out}");
        // `ls --json` carries the SID, and no uid.
        let (code, out, _) = go(&["ls", "--json"]);
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["accounts"][0]["sid"], "S-1-5-21-9-1002");
        assert!(v["accounts"][0]["uid"].is_null());
        assert_eq!(v["accounts"][0]["state"], "active");
        // `deny` takes it away again.
        let (code, out, _) = go(&["deny", "dana"]);
        assert_eq!(code, 0, "{out}");
        assert!(Fixture::users(f.local()).is_empty());
    }

    /// Broken, `ls` on Windows would say "not attached" for an account the
    /// daemon names by its security identifier, `deny` would not say how
    /// many of its connections were closed, and `allow` would wait its
    /// whole settle time for an account it never finds in the report.
    #[test]
    fn on_windows_who_is_attached_is_known_for_an_account_named_by_its_sid() {
        const DANA: &str = "S-1-5-21-9-1002";
        let f = Fixture::new();
        let ids = WinIds;
        let by_sid = |connections: u16, sessions: &[&str]| -> ShareState {
            (
                ShareSocket::Listening {
                    path: r"\\.\pipe\x-share-S-1-5-21-9-1001".into(),
                },
                vec![ShareAccountById {
                    id: ShareAccountId::Sid(DANA.into()),
                    connections,
                    attached: sessions
                        .iter()
                        .map(|s| ShareAttachment {
                            session: (*s).into(),
                            role: Role::ReadOnly,
                            pid: Some(4242),
                            since_ms: 7,
                        })
                        .collect(),
                }],
                ListApplied::Unknown,
            )
        };
        let go = |args: &[&str], c: &FakeConnect| {
            let (op, json) = parse(&words(args)).expect("parses");
            let linger = |_: u32| -> Option<bool> { None };
            let env = Env {
                files: f.files.clone(),
                lookup: f.lookup.clone(),
                own_uid: None,
                os: "windows",
                lingering: &linger,
                windows: Some((&ids as &dyn AccountIds, AccountId::Sid(ME_SID.into()))),
            };
            let mut io = Io::new("");
            let code = io.run(|con| run(&op, json, &env, c, con));
            (code, io.out(), io.err())
        };
        // `allow`: the first report after the save already holds the
        // account, so the command does not wait for more (one report from
        // before the save, one after).
        let before = (
            ShareSocket::Listening {
                path: r"\\.\pipe\x-share-S-1-5-21-9-1001".into(),
            },
            Vec::new(),
            ListApplied::Unknown,
        );
        let c = reporting(vec![before, by_sid(0, &[]), by_sid(0, &[])]);
        let (code, out, _) = go(&["allow", "dana"], &c);
        assert_eq!(code, 0, "{out}");
        assert_eq!(asked(&c), 2, "allow asked again for an account it had");
        // `ls`: where the account is attached, in the text and the JSON.
        let c = reporting(vec![by_sid(1, &["build"])]);
        let (code, out, _) = go(&["ls"], &c);
        assert_eq!(code, 0);
        assert!(out.contains("attached: build"), "{out}");
        // In Windows' words, whatever system runs the test.
        assert!(
            out.ends_with("\nShared pipe: listening at \\\\.\\pipe\\x-share-S-1-5-21-9-1001\n"),
            "{out}"
        );
        let (code, out, _) = go(&["ls", "--json"], &c);
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["accounts"][0]["sid"], DANA);
        assert_eq!(v["accounts"][0]["attached"][0]["session"], "build");
        assert!(v["root"].is_null());
        // `deny`: how many of its connections the daemon closed.
        let c = reporting(vec![
            by_sid(2, &["a", "b"]),
            by_sid(2, &["a", "b"]),
            (ShareSocket::Off, Vec::new(), ListApplied::Unknown),
        ]);
        let (code, out, _) = go(&["deny", "dana"], &c);
        assert_eq!(code, 0, "{out}");
        assert_eq!(out, "dana no longer has access. 2 connections closed.\n");
        // An identifier that is not one is left out, never shown.
        let bad = Fake::default();
        bad.sharing.borrow_mut().push_back((
            ShareSocket::Off,
            vec![ShareAccountById {
                id: ShareAccountId::Sid("dana".into()),
                connections: 1,
                attached: Vec::new(),
            }],
            ListApplied::Unknown,
        ));
        let mut d: Box<dyn Daemon> = Box::new(bad);
        let got = sharing_status(&mut *d).expect("a report");
        assert!(got.connections.is_empty(), "{got:?}");
    }

    #[test]
    fn an_entry_changes_role_and_scope() {
        let f = Fixture::new();
        std::fs::write(
            f.local(),
            "# mine\n[sharing]\naccounts = [{ user = \"dana\", role = \"read-only\", sessions = [\"build\"] }]\n",
        )
        .unwrap();
        // `-t` adds names.
        let (code, out, _) = f.run(&["allow", "dana", "-t", "deploy", "-t", "build"]);
        assert_eq!(code, 0);
        assert!(out.starts_with("dana can now watch these sessions: build, deploy."));
        assert_eq!(Fixture::users(f.local()), ["dana:read-only:build,deploy"]);
        assert!(Fixture::read(f.local()).starts_with("# mine\n"), "lossless");
        // No `-t`: widened to every session, and said so.
        let (code, out, _) = f.run(&["allow", "dana"]);
        assert_eq!(code, 0);
        assert!(
            out.starts_with(
                "dana had only these sessions: build, deploy. Now dana has every session.\n\
                 dana can now watch every session"
            ),
            "{out}"
        );
        assert_eq!(Fixture::users(f.local()), ["dana:read-only"]);
        // `-t` on an entry with every session changes nothing, and says so.
        let before = Fixture::read(f.local());
        let (code, out, _) = f.run(&["allow", "dana", "-t", "build"]);
        assert_eq!(code, 0);
        assert!(
            out.starts_with(
                "Nothing changed.\ndana already has every session, so no session names were \
                 added.\ndana can watch every session"
            ),
            "{out}"
        );
        assert_eq!(Fixture::read(f.local()), before);
        // `--ro` on a read-only entry: nothing to change.
        let (code, out, _) = f.run(&["allow", "dana", "--ro", "--json"]);
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let account = with_id(
            serde_json::json!({"user": "dana", "role": "read-only", "sessions": null}),
            1001,
        );
        assert_eq!(
            v,
            serde_json::json!({"v": 1, "changed": false, "account": account})
        );
        // Lowering needs no question.
        std::fs::write(
            f.local(),
            "[sharing]\naccounts = [{ user = \"dana\", role = \"read-write\" }]\n",
        )
        .unwrap();
        let (code, out, err) = f.run(&["allow", "dana", "--ro"]);
        assert_eq!(code, 0, "{err}");
        assert!(err.is_empty(), "{err}");
        assert!(out.starts_with("dana can now watch every session"));
        assert_eq!(Fixture::users(f.local()), ["dana:read-only"]);
    }

    #[test]
    fn typing_is_granted_only_after_the_word_yes() {
        let f = Fixture::new();
        // No terminal and no --yes: usage error, nothing written.
        let (code, out, err) = f.run(&["allow", "dana", "--rw"]);
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert!(
            err.contains("access allow --rw needs --yes when there is no terminal to ask in"),
            "{err}"
        );
        assert!(!f.local().exists());
        // A terminal and any answer but `yes`: nothing written.
        for answer in ["", "y\n", "Yes\n", "no\n", "yes please\n"] {
            let mut io = Io::new(answer);
            io.interactive = true;
            let code = f.run_with(&mut io, &["allow", "dana", "--rw"], None, &no_daemon());
            assert_eq!(code, 1, "{answer:?}");
            assert!(io.err().contains("Type yes to continue: "));
            assert!(io.err().contains("Nothing was changed."));
            assert!(!f.local().exists(), "{answer:?}");
        }
        // `yes`: written.
        let mut io = Io::new("yes\n");
        io.interactive = true;
        let code = f.run_with(&mut io, &["allow", "dana", "--rw"], None, &no_daemon());
        assert_eq!(code, 0, "{}", io.err());
        assert_eq!(Fixture::users(f.local()), ["dana:read-write"]);
        let err = io.err();
        assert!(err.starts_with("dana will be able to type in your sessions.\n\n"));
        assert!(err.contains("Whatever is typed there runs as you."));
        assert!(
            err.contains("Give this only to someone you would hand your unlocked computer to.")
        );
        assert!(!err.contains("not limited to those sessions"));
        assert!(
            io.out().starts_with(
                "dana can now watch and type in every session of yours on this machine."
            )
        );
        // `--yes` skips the question and still prints the text; with
        // names the text says that they are no limit.
        let (code, out, err) = f.run(&["allow", "sam", "--rw", "-t", "build", "--yes"]);
        assert_eq!(code, 0, "{err}");
        assert!(err.starts_with("sam will be able to type in these sessions: build.\n"));
        assert!(err.contains(
            "This is not limited to those sessions: a program started there can do anything you can."
        ));
        assert!(!err.contains("Type yes"));
        assert!(out.starts_with("sam can now watch and type in these sessions: build."));
        // A read-write entry that reaches more sessions asks too, even
        // without --rw.
        let (code, _, err) = f.run(&["allow", "sam", "-t", "deploy"]);
        assert_eq!(code, 2);
        assert!(err.contains("access allow needs --yes"), "{err}");
        assert_eq!(
            Fixture::users(f.local()),
            ["dana:read-write", "sam:read-write:build"]
        );
        // Already read-write with the same sessions: nothing granted,
        // nothing asked.
        let (code, out, err) = f.run(&["allow", "sam", "--rw", "-t", "build"]);
        assert_eq!(code, 0, "{err}");
        assert!(out.starts_with("Nothing changed.\n"), "{out}");
    }

    /// Broken, this shows an account let onto the list that is no
    /// account, the highest authority under another name (root on Linux
    /// and macOS, SYSTEM on Windows), the owner, or an account already
    /// listed under another name.
    #[test]
    fn accounts_that_cannot_be_listed_are_refused() {
        let f = Fixture::new();
        let own = num(1000);
        let own_said = format!("{own} is your own account");
        let top_said = if cfg!(windows) {
            sharing::SYSTEM_REFUSED
        } else {
            ROOT_REFUSED
        };
        for (user, says) in [
            (
                "nobody-here",
                "no account named nobody-here on this machine",
            ),
            ("toor", top_said),
            ("alex", "alex is your own account"),
            (own.as_str(), own_said.as_str()),
        ] {
            let (code, out, err) = f.run(&["allow", user]);
            assert_eq!(code, 1, "{user}");
            assert!(out.is_empty());
            assert!(err.contains(says), "{user}: {err}");
        }
        assert!(!f.local().exists());
        // The same account under another name.
        f.run(&["allow", "dana"]);
        let other = num(1001);
        let other = other.as_str();
        let (code, _, err) = f.run(&["allow", other, "--json"]);
        assert_eq!(code, 1);
        assert!(err.contains("already on the list as dana"), "{err}");
        let (code, _, err) = f.run(&["deny", other]);
        assert_eq!(code, 1);
        assert!(
            err.contains("listed as dana. Nothing was changed; dana still has access."),
            "{err}"
        );
        assert_eq!(Fixture::users(f.local()), ["dana:read-only"]);
        if cfg!(windows) {
            // Names do not depend on case there: `DANA` is the entry `dana`,
            // not a second entry for the same account.
            let (code, out, _) = f.run(&["allow", "DANA"]);
            assert_eq!(code, 0);
            assert!(out.starts_with("Nothing changed.\n"), "{out}");
            assert_eq!(Fixture::users(f.local()), ["dana:read-only"]);
        }
    }

    /// Broken, this shows `deny` saying an account lost its access while
    /// a second entry for it (by number, on Windows by its security
    /// identifier) still admits it.
    #[test]
    fn deny_says_so_when_a_second_entry_still_admits_the_account() {
        // Two entries for one account can only be written by hand. The
        // second does not count until the first is removed.
        let n = num(1001);
        let n = n.as_str();
        let two = format!(
            "[sharing]\naccounts = [\n  {{ user = \"dana\", sessions = [\"build\"] }},\n  {{ user = \"{n}\", role = \"read-write\" }},\n]\n"
        );
        let f = Fixture::new();
        std::fs::write(f.local(), &two).unwrap();
        let (code, out, err) = f.run(&["deny", "dana"]);
        assert_eq!(code, 1);
        assert!(out.is_empty(), "{out}");
        assert!(
            err.contains(&format!(
                "The entry dana was removed, but the same account is also listed as {n} and \
                 still has access. Remove it with `{} access deny {n}`.",
                crabitty_brand::BINARY_NAME
            )),
            "{err}"
        );
        assert_eq!(Fixture::users(f.local()), [format!("{n}:read-write")]);
        // The second entry is the last one for that account.
        let (code, out, _) = f.run(&["deny", n]);
        assert_eq!(code, 0);
        assert_eq!(out, format!("{n} no longer has access.\n"));

        // The same when the last session name of the first entry goes,
        // and in the JSON form.
        std::fs::write(f.local(), &two).unwrap();
        let (code, out, _) = f.run(&["deny", "dana", "-t", "build", "--json"]);
        assert_eq!(code, 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out).unwrap(),
            serde_json::json!({
                "v": 1, "changed": true, "account": null, "also_listed_as": n
            })
        );
        assert_eq!(Fixture::users(f.local()), [format!("{n}:read-write")]);
    }

    #[test]
    fn deny_removes_and_never_widens() {
        let f = Fixture::new();
        std::fs::write(
            f.local(),
            "[sharing]\naccounts = [\n  { user = \"dana\" },\n  { user = \"sam\", role = \"read-write\", sessions = [\"build\", \"deploy\"] },\n]\n",
        )
        .unwrap();
        // `-t` on an entry with every session: refused.
        let (code, _, err) = f.run(&["deny", "dana", "-t", "build"]);
        assert_eq!(code, 1);
        assert!(
            err.contains(&format!(
                "dana has every session. Remove the account with `{0} access deny dana`, then \
                 allow only the sessions to keep with `{0} access allow dana -t NAME`.",
                crabitty_brand::BINARY_NAME
            )),
            "{err}"
        );
        // A name the entry does not have.
        let (code, out, _) = f.run(&["deny", "sam", "-t", "other"]);
        assert_eq!(code, 0);
        assert_eq!(
            out,
            "sam does not have these sessions: other. Nothing changed.\n"
        );
        // One name of two.
        let (code, out, _) = f.run(&["deny", "sam", "-t", "build", "-t", "other"]);
        assert_eq!(code, 0);
        assert_eq!(
            out,
            "sam can no longer attach to these sessions: build.\n\
             sam can still watch and type in these sessions: deploy.\n\
             sam did not have these sessions: other.\n"
        );
        assert_eq!(
            Fixture::users(f.local()),
            ["dana:read-only", "sam:read-write:deploy"]
        );
        // The last name removes the entry.
        let (code, out, _) = f.run(&["deny", "sam", "-t", "deploy", "--json"]);
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"v": 1, "changed": true, "account": null})
        );
        assert_eq!(Fixture::users(f.local()), ["dana:read-only"]);
        // The whole entry; the list stays in the file, empty.
        let (code, out, _) = f.run(&["deny", "dana"]);
        assert_eq!(code, 0);
        assert_eq!(out, "dana no longer has access.\n");
        assert!(Fixture::users(f.local()).is_empty());
        let table = edit::parse_table(&Fixture::read(f.local())).unwrap();
        assert_eq!(
            edit::lookup(&table, "sharing.accounts").and_then(|v| v.as_array().map(Vec::len)),
            Some(0),
            "{}",
            Fixture::read(f.local())
        );
        // Not on the list.
        let (code, out, _) = f.run(&["deny", "dana"]);
        assert_eq!(code, 0);
        assert_eq!(out, "dana is not on the list.\n");
        let (code, out, _) = f.run(&["deny", "kim", "--json"]);
        assert_eq!(code, 0);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out).unwrap(),
            serde_json::json!({"v": 1, "changed": false, "account": null})
        );
    }

    #[test]
    fn the_last_entry_of_local_toml_does_not_bring_back_the_user_files_list() {
        let f = Fixture::new();
        std::fs::write(
            f.user(),
            "[sharing]\naccounts = [{ user = \"dana\" }, { user = \"sam\" }]\n",
        )
        .unwrap();
        std::fs::write(f.local(), "[sharing]\naccounts = [{ user = \"dana\" }]\n").unwrap();
        let (code, _, _) = f.run(&["deny", "dana"]);
        assert_eq!(code, 0);
        assert!(Fixture::users(f.local()).is_empty());
        let sources = crabitty_config::Sources {
            system: None,
            user: f.files.user.clone(),
            overrides: Vec::new(),
            prefers_dark: None,
        };
        let loaded = crabitty_config::load(&sources).unwrap();
        assert!(
            loaded.config.sharing.accounts.is_empty(),
            "sam must not appear"
        );
    }

    #[test]
    fn which_file_is_written() {
        // 1. local.toml holds the list: there, even when the user file
        //    has one too.
        let f = Fixture::new();
        std::fs::write(f.user(), "[sharing]\naccounts = [{ user = \"sam\" }]\n").unwrap();
        std::fs::write(f.local(), "[sharing]\naccounts = []\n").unwrap();
        let user_before = Fixture::read(f.user());
        assert_eq!(f.run(&["allow", "dana"]).0, 0);
        assert_eq!(Fixture::users(f.local()), ["dana:read-only"]);
        assert_eq!(Fixture::read(f.user()), user_before);
        let (_, out, _) = f.run(&["ls"]);
        assert!(
            out.contains(&format!(
                "{} also has a list. It is not used while local.toml has one.",
                f.user().display()
            )),
            "{out}"
        );
        drop(f);

        // 2. Only the user file holds it: there; local.toml is left alone.
        let f = Fixture::new();
        std::fs::write(
            f.user(),
            "# by hand\n[sharing]\naccounts = [{ user = \"sam\" }]\n",
        )
        .unwrap();
        std::fs::write(f.local(), "font.size = 13\n").unwrap();
        assert_eq!(f.run(&["allow", "dana"]).0, 0);
        assert_eq!(
            Fixture::users(f.user()),
            ["sam:read-only", "dana:read-only"]
        );
        assert!(Fixture::read(f.user()).starts_with("# by hand\n"));
        assert_eq!(Fixture::read(f.local()), "font.size = 13\n");
        assert_eq!(f.run(&["deny", "sam"]).0, 0);
        assert_eq!(Fixture::users(f.user()), ["dana:read-only"]);
        drop(f);

        // 3. Neither: a new list in local.toml (a list in the system file
        //    is the one in force, so it is carried over).
        let f = Fixture::new();
        std::fs::write(f.user(), "font.size = 12\n").unwrap();
        std::fs::write(f.system(), "[sharing]\naccounts = [{ user = \"kim\" }]\n").unwrap();
        assert_eq!(f.run(&["allow", "dana"]).0, 0);
        assert_eq!(
            Fixture::users(f.local()),
            ["kim:read-only", "dana:read-only"]
        );
        assert_eq!(Fixture::read(f.user()), "font.size = 12\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_user_file_is_refused_with_nothing_written() {
        let f = Fixture::new();
        let real = f.dir.join("dotfiles.toml");
        let text = "[sharing]\naccounts = [{ user = \"sam\" }]\n";
        std::fs::write(&real, text).unwrap();
        std::os::unix::fs::symlink(&real, f.user()).unwrap();
        for args in [&["allow", "dana"][..], &["deny", "sam"]] {
            let (code, out, err) = f.run(args);
            assert_eq!(code, 1, "{args:?}");
            assert!(out.is_empty());
            assert!(err.contains("could not be saved"), "{err}");
            assert!(err.contains("symbolic link"), "{err}");
            assert!(err.contains("Nothing was changed"), "{err}");
        }
        let (_, _, err) = f.run(&["deny", "sam"]);
        assert!(err.contains("sam still has access"), "{err}");
        assert_eq!(std::fs::read_to_string(&real).unwrap(), text);
        assert!(!f.local().exists(), "not quietly written to local.toml");
    }

    #[test]
    fn a_broken_file_changes_nothing_and_says_where() {
        let f = Fixture::new();
        let text = "[sharing]\naccounts = [{ user = \"dana\" }]\n\n[font]\nsize = \"big\"\n";
        std::fs::write(f.local(), text).unwrap();
        let (code, _, err) = f.run(&["deny", "dana"]);
        assert_eq!(code, 1);
        assert!(
            err.contains(&format!(
                "The config file has an error ({}, line 5). Nothing was changed",
                f.local().display()
            )),
            "{err}"
        );
        let (code, _, err) = f.run(&["allow", "sam"]);
        assert_eq!(code, 1);
        assert!(err.contains("line 5"), "{err}");
        let (code, _, err) = f.run(&["ls"]);
        assert_eq!(code, 1);
        assert!(err.contains("line 5"), "{err}");
        assert_eq!(Fixture::read(f.local()), text);
        // A list written as an array of tables is left to the hand.
        let text = "[[sharing.accounts]]\nuser = \"dana\"\n";
        std::fs::write(f.local(), text).unwrap();
        let (code, _, err) = f.run(&["deny", "dana"]);
        assert_eq!(code, 1);
        assert!(err.contains("dana still has access"), "{err}");
        assert_eq!(Fixture::read(f.local()), text);
    }

    #[test]
    fn ls_shows_the_list_and_what_is_known() {
        let f = Fixture::new();
        let (code, out, _) = f.run(&["ls"]);
        assert_eq!(code, 0);
        assert_eq!(
            out,
            "No other account can attach to your sessions.\nThe session daemon is not running.\n"
        );
        // The number is `#1001` on Linux and macOS, a security identifier
        // on Windows; the column of names is as wide as the longest.
        let n = num(1001);
        std::fs::write(
            f.local(),
            format!("[sharing]\naccounts = [\n  {{ user = \"dana\" }},\n  {{ user = \"sam\", role = \"read-write\", sessions = [\"build\", \"deploy\"] }},\n  {{ user = \"gone\" }},\n  {{ user = \"{n}\" }},\n  {{ user = \"alex\" }},\n  {{ user = \"toor\" }},\n]\n"),
        )
        .unwrap();
        let (code, out, _) = f.run(&["ls"]);
        assert_eq!(code, 0);
        let w = n.len();
        let top = if cfg!(windows) {
            "SYSTEM can already reach every session; not used"
        } else {
            "root can already read every session; not used"
        };
        assert_eq!(
            out,
            format!(
                "Accounts that can attach to your sessions (from {}):\n\n\
                 \x20 {:w$}   read-only    every session\n\
                 \x20 {:w$}   read-write   build, deploy\n\
                 \x20 {:w$}   read-only    every session   no such account\n\
                 \x20 {:w$}   read-only    every session   listed twice, this entry is not used\n\
                 \x20 {:w$}   read-only    every session   that is your own account\n\
                 \x20 {:w$}   read-only    every session   {top}\n\
                 \nThe session daemon is not running.\n",
                f.local().display(),
                "dana",
                "sam",
                "gone",
                n,
                "alex",
                "toor",
            )
        );
        // A daemon that runs but does not report sharing.
        let mut io = Io::new("");
        let c = FakeConnect::new(Fake::default());
        assert_eq!(f.run_with(&mut io, &["ls"], None, &c), 0);
        assert!(
            io.out()
                .ends_with("\nThis build of the session daemon does not report who is attached.\n")
        );
        assert_eq!(c.hosts.borrow().as_slice(), [None]);
        // JSON.
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["ls", "--json"], None, &c), 0);
        let v: serde_json::Value = serde_json::from_str(&io.out()).unwrap();
        assert_eq!(v["v"], 1);
        assert_eq!(v["file"], f.local().display().to_string());
        assert_eq!(
            v["socket"],
            serde_json::json!({"state": "unknown", "path": null, "reason": null})
        );
        assert_eq!(
            v["accounts"][1],
            with_id(
                serde_json::json!({"user": "sam", "role": "read-write",
                    "sessions": ["build", "deploy"], "state": "active", "attached": null}),
                1002
            )
        );
        let states: Vec<&str> = v["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["state"].as_str().unwrap())
            .collect();
        assert_eq!(
            states,
            [
                "active",
                "active",
                "no-such-account",
                "duplicate",
                "own-account",
                "root"
            ]
        );
        // Empty, as JSON.
        let f = Fixture::new();
        let (_, out, _) = f.run(&["ls", "--json"]);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out).unwrap(),
            serde_json::json!({"v": 1, "file": null,
                "socket": {"state": "unknown", "path": null, "reason": null}, "accounts": [],
                "root": null})
        );
    }

    /// Broken, this shows the line about `loginctl` missing while lingering
    /// is off, shown otherwise, or shown on Windows, which has no
    /// lingering.
    #[test]
    fn the_lingering_line_is_shown_only_when_lingering_is_off() {
        let f = Fixture::new();
        let line = "Sharing stops when you log out of this machine.";
        for (lingering, user, shown) in [
            (Some(false), "dana", true),
            (Some(true), "sam", false),
            (None, "kim", false),
        ] {
            let mut io = Io::new("");
            let code = f.run_with(&mut io, &["allow", user], lingering, &no_daemon());
            assert_eq!(code, 0);
            let shown = shown && !cfg!(windows);
            assert_eq!(io.out().contains(line), shown, "{lingering:?}");
        }
    }

    /// The daemon's report of `accounts` (the fixture's account number,
    /// its connections, its sessions), each named as this system's daemon
    /// names it: by uid, on Windows by security identifier. Root (0) is
    /// always the key `#0`, under which a daemon reports root, and on
    /// Windows an elevated administrator or SYSTEM.
    fn report(socket: ShareSocket, accounts: &[(u32, u16, &[&str])]) -> ShareState {
        let accounts = accounts
            .iter()
            .map(|(uid, connections, sessions)| ShareAccountById {
                id: if cfg!(windows) && *uid != 0 {
                    ShareAccountId::Sid(sid(*uid))
                } else {
                    ShareAccountId::Uid(*uid)
                },
                connections: *connections,
                attached: sessions
                    .iter()
                    .map(|s| ShareAttachment {
                        session: (*s).into(),
                        role: Role::ReadOnly,
                        pid: Some(4242),
                        since_ms: 7,
                    })
                    .collect(),
            })
            .collect();
        (socket, accounts, ListApplied::Unknown)
    }

    fn reporting(states: Vec<ShareState>) -> FakeConnect {
        let f = Fake::default();
        f.sharing.borrow_mut().extend(states);
        FakeConnect::new(f)
    }

    /// How many reports the scripted daemon of `c` was asked for.
    fn asked(c: &FakeConnect) -> usize {
        c.fake
            .log
            .borrow()
            .iter()
            .filter(|l| *l == "sharing_status")
            .count()
    }

    #[test]
    fn the_seam_reads_the_daemons_report() {
        // A daemon that does not know the request: nothing, and `ls` says
        // the daemon does not report.
        let f = Fake::default();
        let mut d: Box<dyn Daemon> = Box::new(f.clone());
        assert_eq!(sharing_status(&mut *d), None);
        assert_eq!(probe(&no_daemon()), Live::NotRunning);
        assert_eq!(probe(&FakeConnect::new(Fake::default())), Live::Silent);
        // A daemon that does: its report, mapped.
        let c = reporting(vec![report(
            ShareSocket::Listening {
                path: "/tmp/x/s".into(),
            },
            &[(1001, 2, &["build"]), (1002, 0, &[])],
        )]);
        let Live::Known(got) = probe(&c) else {
            panic!("a report");
        };
        assert_eq!(got.socket, SocketState::Listening("/tmp/x/s".into()));
        assert_eq!(got.connections, vec![(id(1001), 2), (id(1002), 0)]);
        assert_eq!(
            got.of(Some(&id(1001))),
            vec![Attachment {
                session: "build".into(),
                role: ShareRole::ReadOnly,
                pid: Some(4242),
                since_ms: 7,
            }]
        );
        assert!(got.of(Some(&id(1002))).is_empty());
        // A report is shown when there is one.
        let s = SharingStatus {
            socket: SocketState::Listening("/tmp/x/s".into()),
            attached: vec![(
                AccountId::Uid(1001),
                vec![Attachment {
                    session: "build".into(),
                    role: ShareRole::ReadOnly,
                    pid: Some(4242),
                    since_ms: 1,
                }],
            )],
            connections: vec![(AccountId::Uid(1001), 1)],
            applied: ListApplied::Unknown,
        };
        let rows = sharing::resolve_list(
            &[
                SharedAccount {
                    user: "dana".into(),
                    role: ShareRole::ReadOnly,
                    sessions: None,
                },
                SharedAccount {
                    user: "sam".into(),
                    role: ShareRole::ReadOnly,
                    sessions: None,
                },
            ],
            1000,
            &mut |u| Ok(Some(if u == "dana" { 1001 } else { 1002 })),
        );
        let mut out = Vec::new();
        table(&mut out, &rows, Some(&s), false);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "  dana   read-only    every session   attached: build\n\
             \x20 sam    read-only    every session   not attached\n"
        );
        // An entry for the highest authority, in the words of each system.
        let top = sharing::resolve_list(
            &[SharedAccount {
                user: "toor".into(),
                role: ShareRole::ReadOnly,
                sessions: None,
            }],
            1000,
            &mut |_| Ok(Some(0)),
        );
        for (windows, said) in [
            (false, "root can already read every session; not used"),
            (true, "SYSTEM can already reach every session; not used"),
        ] {
            let mut out = Vec::new();
            table(&mut out, &top, Some(&s), windows);
            let out = String::from_utf8(out).unwrap();
            assert!(out.ends_with(&format!("{said}\n")), "{out}");
        }
    }

    /// Broken, this shows who is attached or the state of the shared
    /// socket (on Windows the shared pipe) missing from `ls`, or named in
    /// the other system's words.
    #[test]
    fn ls_shows_who_is_attached_and_the_socket() {
        let what = if cfg!(windows) {
            "Shared pipe"
        } else {
            "Shared socket"
        };
        let f = Fixture::new();
        std::fs::write(
            f.local(),
            "[sharing]\naccounts = [\n  { user = \"dana\" },\n  { user = \"sam\" },\n]\n",
        )
        .unwrap();
        let c = reporting(vec![report(
            ShareSocket::Listening {
                path: "/tmp/x/s".into(),
            },
            &[(1001, 1, &["build"])],
        )]);
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["ls"], None, &c), 0);
        let out = io.out();
        assert!(
            out.contains("  dana   read-only    every session   attached: build\n"),
            "{out}"
        );
        assert!(
            out.contains("  sam    read-only    every session   not attached\n"),
            "{out}"
        );
        let said = format!("\n{what}: listening at /tmp/x/s\n");
        assert!(out.ends_with(&said), "{out}");
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["ls", "--json"], None, &c), 0);
        let v: serde_json::Value = serde_json::from_str(&io.out()).unwrap();
        assert_eq!(
            v["socket"],
            serde_json::json!({"state": "listening", "path": "/tmp/x/s", "reason": null})
        );
        assert_eq!(
            v["accounts"][0]["attached"],
            serde_json::json!([{"session": "build", "role": "read-only", "pid": 4242, "since_ms": 7}])
        );
        assert_eq!(v["accounts"][1]["attached"], serde_json::json!([]));
        // A socket that could not be made, and none at all.
        for (socket, line, state) in [
            (
                ShareSocket::Failed {
                    reason: "/tmp/x exists and is not ours".into(),
                },
                format!("{what}: not working: /tmp/x exists and is not ours\n"),
                "failed",
            ),
            (ShareSocket::Off, format!("{what}: off\n"), "off"),
        ] {
            let c = reporting(vec![report(socket, &[])]);
            let mut io = Io::new("");
            assert_eq!(f.run_with(&mut io, &["ls"], None, &c), 0);
            assert!(io.out().ends_with(&line), "{}", io.out());
            let mut io = Io::new("");
            assert_eq!(f.run_with(&mut io, &["ls", "--json"], None, &c), 0);
            let v: serde_json::Value = serde_json::from_str(&io.out()).unwrap();
            assert_eq!(v["socket"]["state"], state);
        }
    }

    /// Root, which no list holds, is shown while it is connected: where it
    /// is attached, or that it is attached nowhere; otherwise nothing.
    #[test]
    fn ls_shows_root_while_it_is_connected() {
        // Root's place is held on Windows by an elevated administrator or
        // SYSTEM, and `ls` says so in those words.
        let who = if cfg!(windows) {
            "An administrator or SYSTEM"
        } else {
            "root"
        };
        let f = Fixture::new();
        std::fs::write(
            f.local(),
            "[sharing]\naccounts = [\n  { user = \"dana\" },\n]\n",
        )
        .unwrap();
        let listening = || ShareSocket::Listening {
            path: "/tmp/x/s".into(),
        };
        let c = reporting(vec![report(
            listening(),
            &[(0, 2, &["build", "work"]), (1001, 0, &[])],
        )]);
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["ls"], None, &c), 0);
        let out = io.out();
        let said = format!("\n{who} is attached to: build, work.\n");
        assert!(out.contains(&said), "{out}");
        assert!(out.contains("  dana   read-only    every session   not attached\n"));
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["ls", "--json"], None, &c), 0);
        let v: serde_json::Value = serde_json::from_str(&io.out()).unwrap();
        assert_eq!(v["root"]["connections"], 2);
        assert_eq!(
            v["root"]["attached"][1],
            serde_json::json!({"session": "work", "role": "read-only", "pid": 4242, "since_ms": 7})
        );
        // Connected, attached to nothing; and no list at all.
        std::fs::remove_file(f.local()).unwrap();
        let c = reporting(vec![report(listening(), &[(0, 1, &[])])]);
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["ls"], None, &c), 0);
        let out = io.out();
        let said = format!(
            "No other account can attach to your sessions.\n{who} is connected and attached to no session.\n"
        );
        assert!(out.contains(&said), "{out}");
        // Not connected: nothing about root.
        let c = reporting(vec![report(listening(), &[(1001, 1, &["build"])])]);
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["ls"], None, &c), 0);
        assert!(!io.out().contains(&format!("{who} is")), "{}", io.out());
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["ls", "--json"], None, &c), 0);
        let v: serde_json::Value = serde_json::from_str(&io.out()).unwrap();
        assert_eq!(v["root"], serde_json::Value::Null);
        // Both systems' words, on every system.
        let s = SharingStatus {
            socket: SocketState::Off,
            attached: vec![(ROOT, Vec::new())],
            connections: vec![(ROOT, 1)],
            applied: ListApplied::Unknown,
        };
        assert_eq!(
            s.root_line(false).as_deref(),
            Some("root is connected and attached to no session.")
        );
        assert_eq!(
            s.root_line(true).as_deref(),
            Some("An administrator or SYSTEM is connected and attached to no session.")
        );
    }

    #[test]
    fn allow_says_when_the_shared_socket_is_not_working() {
        let f = Fixture::new();
        // Before the save the list is empty and there is no socket; after
        // it the daemon admits dana and could not make the socket.
        let failed = report(
            ShareSocket::Failed {
                reason: "/tmp/x exists and is not ours".into(),
            },
            &[(1001, 0, &[])],
        );
        let c = reporting(vec![report(ShareSocket::Off, &[]), failed]);
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["allow", "dana"], Some(true), &c), 0);
        assert!(
            io.out()
                .ends_with("Saved, but sharing is not working: /tmp/x exists and is not ours\n"),
            "{}",
            io.out()
        );
        // The entry is written all the same; the exit code stays 0.
        assert_eq!(Fixture::users(f.local()), ["dana:read-only"]);
        assert_eq!(asked(&c), 2, "one report before the save, one after");
        // A socket that works, or no daemon: no such line.
        let listening = || ShareSocket::Listening {
            path: "/tmp/x/s".into(),
        };
        let ok = reporting(vec![
            report(listening(), &[(1001, 0, &[])]),
            report(listening(), &[(1001, 0, &[]), (1002, 0, &[])]),
        ]);
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["allow", "sam"], Some(true), &ok), 0);
        assert!(!io.out().contains("not working"), "{}", io.out());
        let (_, out, _) = f.run(&["allow", "kim"]);
        assert!(!out.contains("not working"), "{out}");
    }

    #[test]
    fn deny_says_how_many_connections_the_daemon_closed() {
        let f = Fixture::new();
        std::fs::write(
            f.local(),
            "[sharing]\naccounts = [\n  { user = \"dana\" },\n  { user = \"sam\", sessions = [\"build\", \"deploy\"] },\n]\n",
        )
        .unwrap();
        let listening = || ShareSocket::Listening {
            path: "/tmp/x/s".into(),
        };
        // Before: two of dana's; the daemon closes them a moment later.
        let c = reporting(vec![
            report(listening(), &[(1001, 2, &["a", "b"])]),
            report(listening(), &[(1001, 2, &["a", "b"])]),
            report(listening(), &[]),
        ]);
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["deny", "dana"], None, &c), 0);
        assert_eq!(
            io.out(),
            "dana no longer has access. 2 connections closed.\n"
        );
        // One session of sam's: the connection attached to it goes.
        let c = reporting(vec![
            report(listening(), &[(1002, 2, &["build", "deploy"])]),
            report(listening(), &[(1002, 1, &["deploy"])]),
        ]);
        let mut io = Io::new("");
        assert_eq!(
            f.run_with(&mut io, &["deny", "sam", "-t", "build"], None, &c),
            0
        );
        assert!(
            io.out().starts_with(
                "sam can no longer attach to these sessions: build. 1 connection closed.\n"
            ),
            "{}",
            io.out()
        );
        // Without a daemon the count is left out.
        let (code, out, _) = f.run(&["deny", "sam"]);
        assert_eq!((code, out.as_str()), (0, "sam no longer has access.\n"));
    }

    /// The reason of a shared socket that could not be made, in the tests
    /// below.
    const SQUATTED: &str = "/tmp/x exists and is not a private folder of yours";

    fn squatted() -> ShareSocket {
        ShareSocket::Failed {
            reason: SQUATTED.into(),
        }
    }

    fn listening_socket() -> ShareSocket {
        ShareSocket::Listening {
            path: "/tmp/x/s".into(),
        }
    }

    /// Broken, `allow` would repeat a failure of the shared socket that
    /// the daemon had before the change, read from a report taken before
    /// the daemon had read the new file, although the change let it make
    /// the socket (a run showed this after the folder in the way was
    /// removed).
    #[test]
    fn allow_does_not_repeat_a_failure_its_change_cured() {
        let f = Fixture::new();
        std::fs::write(f.local(), "[sharing]\naccounts = [{ user = \"kim\" }]\n").unwrap();
        // A new entry: the daemon answers with the old state twice, then
        // admits dana and listens.
        let c = reporting(vec![
            report(squatted(), &[(1003, 0, &[])]),
            report(squatted(), &[(1003, 0, &[])]),
            report(listening_socket(), &[(1003, 0, &[]), (1001, 0, &[])]),
        ]);
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["allow", "dana"], Some(true), &c), 0);
        assert!(!io.out().contains("not working"), "{}", io.out());
        assert_eq!(asked(&c), 3, "it waited for the state after the change");
        // An entry already listed whose role changes: the daemon admits the
        // account before and after, so only the socket can tell.
        let c = reporting(vec![
            report(squatted(), &[(1003, 0, &[]), (1001, 0, &[])]),
            report(squatted(), &[(1003, 0, &[]), (1001, 0, &[])]),
            report(listening_socket(), &[(1003, 0, &[]), (1001, 0, &[])]),
        ]);
        let mut io = Io::new("");
        let args = ["allow", "dana", "--rw", "--yes"];
        assert_eq!(f.run_with(&mut io, &args, Some(true), &c), 0);
        assert!(!io.out().contains("not working"), "{}", io.out());
        assert_eq!(asked(&c), 3, "it waited for the state after the change");
        assert_eq!(
            Fixture::users(f.local()),
            ["kim:read-only", "dana:read-write"]
        );
    }

    /// Broken, `allow` would stay silent about a shared socket that still
    /// cannot be made after its change, would not say a new reason, or
    /// would say an old failure from the first report after the save,
    /// before the daemon had tried again.
    #[test]
    fn allow_reports_a_failure_that_stays_after_its_change() {
        let f = Fixture::new();
        std::fs::write(f.local(), "[sharing]\naccounts = [{ user = \"kim\" }]\n").unwrap();
        let said = format!("Saved, but sharing is not working: {SQUATTED}\n");
        // A new entry: once the daemon admits sam it has tried the socket
        // again, so the failure is the state after the change.
        let c = reporting(vec![
            report(squatted(), &[(1003, 0, &[])]),
            report(squatted(), &[(1003, 0, &[])]),
            report(squatted(), &[(1003, 0, &[]), (1002, 0, &[])]),
        ]);
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["allow", "sam"], Some(true), &c), 0);
        assert!(io.out().ends_with(&said), "{}", io.out());
        assert_eq!(asked(&c), 3);
        // The reason changes: the new one is said at once.
        let both: [(u32, u16, &[&str]); 2] = [(1003, 0, &[]), (1002, 0, &[])];
        let c = reporting(vec![
            report(squatted(), &both),
            report(
                ShareSocket::Failed {
                    reason: "no room".into(),
                },
                &both,
            ),
        ]);
        let mut io = Io::new("");
        let args = ["allow", "sam", "--rw", "--yes"];
        assert_eq!(f.run_with(&mut io, &args, Some(true), &c), 0);
        assert!(
            io.out()
                .ends_with("Saved, but sharing is not working: no room\n"),
            "{}",
            io.out()
        );
        assert_eq!(asked(&c), 2);
        // Nothing in the report changes: the failure is said once it has
        // lasted the whole wait, never from the first report after the
        // save.
        let c = reporting(vec![report(squatted(), &both)]);
        let started = std::time::Instant::now();
        let mut io = Io::new("");
        let args = ["allow", "kim", "--rw", "--yes"];
        assert_eq!(f.run_with(&mut io, &args, Some(true), &c), 0);
        assert!(io.out().ends_with(&said), "{}", io.out());
        assert!(started.elapsed() >= SETTLE, "said before the wait ended");
        assert!(asked(&c) > 2, "{}", asked(&c));
        assert_eq!(
            Fixture::users(f.local()),
            ["kim:read-write", "sam:read-write"]
        );
    }

    /// Broken, a change of an entry the daemon already admits while its
    /// shared socket listens would wait the whole settle time for a sign
    /// the report cannot give, or say that sharing is not working.
    #[test]
    fn an_entry_already_listed_whose_role_changes_answers_at_once() {
        let f = Fixture::new();
        std::fs::write(f.local(), "[sharing]\naccounts = [{ user = \"dana\" }]\n").unwrap();
        let state = report(listening_socket(), &[(1001, 1, &["build"])]);
        let c = reporting(vec![state]);
        let mut io = Io::new("");
        let args = ["allow", "dana", "--rw", "--yes"];
        assert_eq!(f.run_with(&mut io, &args, Some(true), &c), 0);
        let out = io.out();
        assert!(
            out.starts_with(
                "dana can now watch and type in every session of yours on this machine.\n"
            ),
            "{out}"
        );
        assert!(!out.contains("not working"), "{out}");
        assert_eq!(asked(&c), 2, "one report before the save, one after");
        assert_eq!(Fixture::users(f.local()), ["dana:read-write"]);
    }

    /// Broken, `allow` or `deny` without a daemon, or with a daemon that
    /// does not report sharing, would wait, fail, or say something about a
    /// socket or a count it cannot know.
    #[test]
    fn without_a_report_allow_and_deny_answer_as_before() {
        let b = crabitty_brand::BINARY_NAME;
        for c in [no_daemon(), FakeConnect::new(Fake::default())] {
            let f = Fixture::new();
            let started = std::time::Instant::now();
            let mut io = Io::new("");
            assert_eq!(f.run_with(&mut io, &["allow", "dana"], Some(true), &c), 0);
            assert_eq!(
                io.out(),
                format!(
                    "dana can now watch every session of yours on this machine.\n\
                     That includes earlier output still in the scrollback.\n\
                     dana attaches with: {b} attach --of alex\n"
                )
            );
            let mut io = Io::new("");
            assert_eq!(f.run_with(&mut io, &["deny", "dana"], Some(true), &c), 0);
            assert_eq!(io.out(), "dana no longer has access.\n");
            assert!(started.elapsed() < SETTLE, "it waited for a report");
            assert!(Fixture::users(f.local()).is_empty());
            assert!(
                c.hosts.borrow().iter().all(Option::is_none),
                "only the local daemon is asked"
            );
        }
    }

    /// Broken, `deny -t` would say "0 connections closed." from a report
    /// taken before the daemon had read the new file, when a connection of
    /// the account that the report shows no attachment of (a control
    /// attachment to a removed session) is closed a moment later; or it
    /// would wait when nothing of the account's can be closed.
    #[test]
    fn deny_counts_what_its_own_change_closed() {
        let f = Fixture::new();
        let list =
            "[sharing]\naccounts = [{ user = \"sam\", sessions = [\"build\", \"deploy\"] }]\n";
        std::fs::write(f.local(), list).unwrap();
        let c = reporting(vec![
            report(listening_socket(), &[(1002, 2, &["deploy"])]),
            report(listening_socket(), &[(1002, 2, &["deploy"])]),
            report(listening_socket(), &[(1002, 1, &["deploy"])]),
        ]);
        let mut io = Io::new("");
        let args = ["deny", "sam", "-t", "build"];
        assert_eq!(f.run_with(&mut io, &args, None, &c), 0);
        assert!(
            io.out().starts_with(
                "sam can no longer attach to these sessions: build. 1 connection closed.\n"
            ),
            "{}",
            io.out()
        );
        assert_eq!(asked(&c), 3, "it waited for the state after the change");
        // Its one connection is attached to a session that stays: nothing
        // can be closed, and that is known from the report before the save.
        std::fs::write(f.local(), list).unwrap();
        let state = report(listening_socket(), &[(1002, 1, &["deploy"])]);
        let c = reporting(vec![state]);
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &args, None, &c), 0);
        assert!(
            io.out().starts_with(
                "sam can no longer attach to these sessions: build. 0 connections closed.\n"
            ),
            "{}",
            io.out()
        );
        assert_eq!(asked(&c), 1);
    }

    /// `report` from a daemon that says it applied `list` last.
    fn report_applied(
        socket: ShareSocket,
        accounts: &[(u32, u16, &[&str])],
        list: &[SharedAccount],
    ) -> ShareState {
        let (socket, accounts, _) = report(socket, accounts);
        (
            socket,
            accounts,
            ListApplied::Digest(sharing::list_digest(list)),
        )
    }

    fn dana(role: ShareRole) -> SharedAccount {
        SharedAccount {
            user: "dana".into(),
            role,
            sessions: None,
        }
    }

    /// Broken, `allow --rw` on an account already listed would answer from
    /// the first report after the save, which the daemon gives before it
    /// has read the new file (the account was admitted and the socket
    /// listened before the change too), so the account's next connection
    /// would still be read-only: a run on macOS showed it. Fixed, the
    /// command answers once the daemon reports the list it wrote.
    #[test]
    fn allow_returns_once_the_daemon_has_applied_the_changed_role() {
        let f = Fixture::new();
        std::fs::write(f.local(), "[sharing]\naccounts = [{ user = \"dana\" }]\n").unwrap();
        let old = [dana(ShareRole::ReadOnly)];
        let new = [dana(ShareRole::ReadWrite)];
        let state = |list: &[SharedAccount]| {
            report_applied(listening_socket(), &[(1001, 1, &["build"])], list)
        };
        let c = reporting(vec![state(&old), state(&old), state(&old), state(&new)]);
        let mut io = Io::new("");
        let args = ["allow", "dana", "--rw", "--yes"];
        assert_eq!(f.run_with(&mut io, &args, Some(true), &c), 0);
        let out = io.out();
        assert!(
            out.starts_with(
                "dana can now watch and type in every session of yours on this machine.\n"
            ),
            "{out}"
        );
        assert!(!out.contains(NOT_APPLIED), "{out}");
        assert_eq!(asked(&c), 4, "it answered before the daemon had the list");
        assert_eq!(Fixture::users(f.local()), ["dana:read-write"]);
        // The same in the JSON form, which says that the list is applied.
        std::fs::write(f.local(), "[sharing]\naccounts = [{ user = \"dana\" }]\n").unwrap();
        let c = reporting(vec![state(&old), state(&new)]);
        let mut io = Io::new("");
        let args = ["allow", "dana", "--rw", "--yes", "--json"];
        assert_eq!(f.run_with(&mut io, &args, Some(true), &c), 0);
        let v: serde_json::Value = serde_json::from_str(&io.out()).unwrap();
        assert_eq!(v["applied"], true, "{v}");
        assert_eq!(asked(&c), 2);
    }

    /// Broken, `allow` would say nothing when the daemon has not applied
    /// its list within the wait (or would wait for ever), or would report
    /// the state of the shared socket from before the change as the state
    /// after it.
    #[test]
    fn allow_says_so_when_the_daemon_has_not_applied_the_list_in_time() {
        let f = Fixture::new();
        std::fs::write(f.local(), "[sharing]\naccounts = [{ user = \"dana\" }]\n").unwrap();
        let old = [dana(ShareRole::ReadOnly)];
        let c = reporting(vec![report_applied(squatted(), &[(1001, 0, &[])], &old)]);
        let started = std::time::Instant::now();
        let mut io = Io::new("");
        let args = ["allow", "dana", "--rw", "--yes"];
        assert_eq!(f.run_with(&mut io, &args, Some(true), &c), 0);
        assert!(started.elapsed() >= SETTLE, "it did not wait");
        assert!(started.elapsed() < SETTLE * 3, "it waited too long");
        let out = io.out();
        assert!(out.ends_with(&format!("{NOT_APPLIED}\n")), "{out}");
        assert!(!out.contains("not working"), "{out}");
        // The change is saved all the same.
        assert_eq!(Fixture::users(f.local()), ["dana:read-write"]);
        // In the JSON form.
        std::fs::write(f.local(), "[sharing]\naccounts = [{ user = \"dana\" }]\n").unwrap();
        let mut io = Io::new("");
        let args = ["allow", "dana", "--rw", "--yes", "--json"];
        assert_eq!(f.run_with(&mut io, &args, Some(true), &c), 0);
        let v: serde_json::Value = serde_json::from_str(&io.out()).unwrap();
        assert_eq!(v["applied"], false, "{v}");
    }

    /// Broken, `deny` (and `deny -t`) would answer before the daemon has
    /// applied the list it wrote, counting the connections from a report of
    /// the old list.
    #[test]
    fn deny_returns_once_the_daemon_has_applied_the_list() {
        let f = Fixture::new();
        let both = [
            dana(ShareRole::ReadOnly),
            SharedAccount {
                user: "sam".into(),
                role: ShareRole::ReadOnly,
                sessions: Some(vec!["build".into(), "deploy".into()]),
            },
        ];
        let text = "[sharing]\naccounts = [\n  { user = \"dana\" },\n  { user = \"sam\", sessions = [\"build\", \"deploy\"] },\n]\n";
        std::fs::write(f.local(), text).unwrap();
        let held = [(1001, 2, &["a", "b"][..])];
        let c = reporting(vec![
            report_applied(listening_socket(), &held, &both),
            report_applied(listening_socket(), &held, &both),
            report_applied(listening_socket(), &[], &both[1..]),
        ]);
        let mut io = Io::new("");
        assert_eq!(f.run_with(&mut io, &["deny", "dana"], None, &c), 0);
        assert_eq!(
            io.out(),
            "dana no longer has access. 2 connections closed.\n"
        );
        assert_eq!(asked(&c), 3, "it answered before the daemon had the list");
        // `-t`: the list with one session less.
        let left = [SharedAccount {
            user: "sam".into(),
            role: ShareRole::ReadOnly,
            sessions: Some(vec!["deploy".into()]),
        }];
        let c = reporting(vec![
            report_applied(listening_socket(), &[(1002, 1, &["deploy"])], &both[1..]),
            report_applied(listening_socket(), &[(1002, 1, &["deploy"])], &left),
        ]);
        let mut io = Io::new("");
        let args = ["deny", "sam", "-t", "build"];
        assert_eq!(f.run_with(&mut io, &args, None, &c), 0);
        assert!(
            io.out().starts_with(
                "sam can no longer attach to these sessions: build. 0 connections closed.\n"
            ),
            "{}",
            io.out()
        );
        assert!(!io.out().contains(NOT_APPLIED), "{}", io.out());
        assert_eq!(asked(&c), 2);
    }

    /// Windows' lookup, standing in, for an identifier that has the form
    /// of a person's account and is a group's.
    struct GroupIds;

    const GROUP_SID: &str = "S-1-5-21-9-513";
    /// A group's name.
    const GROUP_NAME: &str = "staff";

    impl AccountIds for GroupIds {
        fn resolve_id(&self, user: &str) -> std::io::Result<Option<AccountId>> {
            // A group given by its name: the system knows the name and
            // says it is no person's account.
            if user == GROUP_NAME {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "a group's name",
                ));
            }
            Ok(match user {
                "dana" => Some(AccountId::Sid("S-1-5-21-9-1002".into())),
                other => AccountId::parse(other),
            })
        }

        fn name_of_id(&self, _id: &AccountId) -> Option<String> {
            None
        }

        fn is_person(&self, id: &AccountId) -> Option<bool> {
            Some(*id != AccountId::Sid(GROUP_SID.into()))
        }
    }

    /// Broken, a group's security identifier (which has the form of a
    /// person's, `S-1-5-21-…`) would be let onto the list, and from there
    /// into the shared pipe's access list; or one already in the file would
    /// be shown as an account that counts.
    #[test]
    fn a_groups_identifier_is_refused_and_shown_as_not_used() {
        let f = Fixture::new();
        let ids = GroupIds;
        let go = |args: &[&str]| {
            let (op, json) = parse(&words(args)).expect("parses");
            let linger = |_: u32| -> Option<bool> { None };
            let env = Env {
                files: f.files.clone(),
                lookup: f.lookup.clone(),
                own_uid: None,
                os: "windows",
                lingering: &linger,
                windows: Some((&ids as &dyn AccountIds, AccountId::Sid(ME_SID.into()))),
            };
            let mut io = Io::new("");
            let c = no_daemon();
            let code = io.run(|con| run(&op, json, &env, &c, con));
            (code, io.out(), io.err())
        };
        let (code, out, err) = go(&["allow", GROUP_SID]);
        assert_eq!(code, 1, "{out}");
        let said = sharing::not_a_person_refused(GROUP_SID);
        assert!(err.contains(&said), "{err}");
        assert!(!f.local().exists(), "nothing is written");
        // The same for a group given by its name: not "no account named".
        let (code, out, err) = go(&["allow", GROUP_NAME]);
        assert_eq!(code, 1, "{out}");
        assert!(
            err.contains(&sharing::not_a_person_refused(GROUP_NAME)),
            "{err}"
        );
        assert!(!err.contains("no account named"), "{err}");
        assert!(!f.local().exists(), "nothing is written");
        // A list written by hand that holds them: the entries do not count.
        let list = format!(
            "[sharing]\naccounts = [{{ user = \"{GROUP_SID}\" }}, {{ user = \"dana\" }}, \
             {{ user = \"{GROUP_NAME}\" }}]\n"
        );
        std::fs::write(f.local(), list).unwrap();
        let (code, out, _) = go(&["ls"]);
        assert_eq!(code, 0);
        assert!(
            out.contains("not one person's account (a group or another kind); not used"),
            "{out}"
        );
        let (_, out, _) = go(&["ls", "--json"]);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["accounts"][0]["state"], "not-a-person");
        assert_eq!(v["accounts"][1]["state"], "active");
        assert_eq!(v["accounts"][2]["state"], "not-a-person");
        // A person's account is still let on.
        let (code, _, err) = go(&["deny", "dana"]);
        assert_eq!(code, 0, "{err}");
        let (code, _, err) = go(&["allow", "dana"]);
        assert_eq!(code, 0, "{err}");
    }
}
