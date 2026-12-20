//! The control commands themselves (spec 8.1), against a [`Connector`]
//! and a [`Console`], so tests script both.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crabitty_core::env::SessionEnv;
use crabitty_core::launch::{
    DetachScope, NewSession, SessionCommand, SessiondOp, TargetError, exit_code, resolve_target,
};
use crabitty_session_client::ClientError;
use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{ControlMsg, ErrorCode, SessionInfo, SessionTarget};
use crabitty_session_proto::text::{MESSAGE_MAX, sanitize};

use super::gui::{Gui, named_window};
use super::ls;
use super::port::{Connector, Port, exit_for, message_for};

/// Largest secret value read from standard input (spec 6.4: `SecretSet`
/// values are at most 64 KiB).
pub(crate) const MAX_SECRET_BYTES: usize = 64 * 1024;

/// The process's side of a command: output, questions, input.
pub(crate) struct Console<'a> {
    /// Standard output.
    pub out: &'a mut dyn Write,
    /// Standard error.
    pub err: &'a mut dyn Write,
    /// Standard input is a terminal (questions can be asked).
    pub interactive: bool,
    /// Asks a yes/no question on the terminal; `true` for yes.
    pub ask: &'a mut dyn FnMut(&str) -> bool,
    /// Standard input (secrets).
    pub stdin: &'a mut dyn Read,
    /// Wall clock, milliseconds since the Unix epoch.
    pub now_ms: u64,
    /// `<P>_SESSION` of this process, parsed (inside a session pane).
    pub inside: Option<SessionEnv>,
    /// The current directory (to make a local `-c DIR` absolute).
    pub cwd: Option<PathBuf>,
}

impl Console<'_> {
    fn fail(&mut self, code: u8, msg: &str) -> u8 {
        let _ = writeln!(self.err, "{}: {msg}", crabitty_brand::BINARY_NAME);
        code
    }

    fn client(&mut self, e: &ClientError) -> u8 {
        let code = exit_for(e);
        let msg = message_for(e);
        self.fail(code, &msg)
    }

    /// A confirmation unless `yes`: refused without a terminal.
    fn confirm(&mut self, yes: bool, question: &str) -> Result<(), u8> {
        if yes {
            return Ok(());
        }
        if !self.interactive {
            return Err(self.fail(
                exit_code::FAILURE,
                "refusing without confirmation (no terminal); pass -y",
            ));
        }
        if (self.ask)(question) {
            Ok(())
        } else {
            Err(self.fail(exit_code::FAILURE, "cancelled"))
        }
    }
}

/// Runs a control command; returns the exit status (spec 8.4).
pub(crate) fn run(cmd: &SessionCommand, c: &dyn Connector, con: &mut Console<'_>) -> u8 {
    finish(run_inner(cmd, c, con), con)
}

fn finish(r: Result<u8, Fail>, con: &mut Console<'_>) -> u8 {
    match r {
        Ok(code) => code,
        Err(Fail::Client(e)) => con.client(&e),
        Err(Fail::Code(code)) => code,
    }
}

/// `hook-env` with `TMUX_PANE` given (tests).
#[cfg(test)]
pub(crate) fn run_hook_env(c: &dyn Connector, con: &mut Console<'_>, tmux: Option<u32>) -> u8 {
    let r = hook_env(c, con, tmux);
    finish(r, con)
}

enum Fail {
    Client(ClientError),
    /// The message was printed.
    Code(u8),
}

impl From<ClientError> for Fail {
    fn from(e: ClientError) -> Self {
        Self::Client(e)
    }
}

/// `Done`, else the reply as an error.
fn expect_done(reply: ControlMsg) -> Result<(), Fail> {
    match reply {
        ControlMsg::Done => Ok(()),
        other => Err(unexpected(other)),
    }
}

/// An `Error` reply as a daemon error, anything else as a protocol
/// surprise.
fn unexpected(reply: ControlMsg) -> Fail {
    match reply {
        ControlMsg::Error { code, message, .. } => {
            Fail::Client(ClientError::Daemon { code, message })
        }
        _ => Fail::Client(ClientError::Daemon {
            code: ErrorCode::Protocol,
            message: "unexpected answer from the session daemon".into(),
        }),
    }
}

/// Resolves `target` against the daemon's list (spec 8.2).
fn resolve(
    port: &mut dyn Port,
    target: &str,
    dormant: bool,
    con: &mut Console<'_>,
) -> Result<SessionInfo, Fail> {
    let list = port.list(dormant)?;
    match resolve_target(Some(target), &list, dormant) {
        Ok(id) => Ok(list
            .into_iter()
            .find(|s| s.id == id)
            .expect("resolved from this list")),
        Err(e @ (TargetError::NotFound(_) | TargetError::Ambiguous(_))) => {
            Err(Fail::Code(con.fail(exit_code::NO_SESSION, &e.to_string())))
        }
    }
}

fn shown(name: &str) -> String {
    sanitize(name, 69)
}

/// What `ls --users` says to anyone but root.
pub(crate) const USERS_NOT_ROOT: &str = "ls: --users lists every account's sessions and works \
     only as root; for the sessions another account shares with you, use ls --of ACCOUNT";

/// What `ls --users` says on Windows to anyone who is not an elevated
/// administrator or SYSTEM.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const USERS_NOT_ELEVATED: &str = "ls: --users lists every account's sessions and works \
     only from an elevated prompt (Run as administrator); for the sessions another account shares \
     with you, use ls --of ACCOUNT";

/// Why `ls --users` is refused on `os` (a `std::env::consts::OS` value)
/// for anyone, root included, or `None` on Linux and macOS, the systems
/// where root reaches the other accounts' services, and on Windows, where
/// an elevated administrator and SYSTEM do.
pub(crate) fn users_refusal(os: &str) -> Option<String> {
    let name = match os {
        "linux" | "macos" | "windows" => return None,
        other => other,
    };
    Some(format!(
        "ls: --users is not available on {name} yet: listing every account's sessions works only on Linux, macOS and Windows"
    ))
}

/// `ls --users`: root's own live sessions (its own service, never
/// started) under `root`, then each account `others` found (uid and what
/// its service said), named by `name_of` from the uid alone, else `#UID`.
/// Refused unless `as_root`.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn ls_users(
    c: &dyn Connector,
    json: bool,
    now_ms: u64,
    as_root: bool,
    others: &dyn Fn() -> Vec<(u32, ls::UserState)>,
    name_of: &dyn Fn(u32) -> Option<String>,
) -> Result<String, String> {
    if !as_root {
        return Err(USERS_NOT_ROOT.into());
    }
    let mut users = Vec::new();
    if let Ok(mut list) = c.connect(None, None, false).and_then(|mut p| p.list(false)) {
        list.sort_by(|a, b| a.name.cmp(&b.name));
        users.push(ls::UserSessions {
            user: crabitty_session_transport::ROOT_ACCOUNT.to_owned(),
            uid: 0,
            sid: None,
            elevated: false,
            state: ls::UserState::Answered(list),
        });
    }
    for (uid, mut state) in others() {
        if uid == 0 {
            continue;
        }
        if let ls::UserState::Answered(list) = &mut state {
            list.sort_by(|a, b| a.name.cmp(&b.name));
        }
        let user = name_of(uid)
            .map(|n| sanitize(&n, crabitty_config::sharing::MAX_ACCOUNT_NAME_BYTES))
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| format!("#{uid}"));
        users.push(ls::UserSessions {
            user,
            uid,
            sid: None,
            elevated: false,
            state,
        });
    }
    Ok(if json {
        ls::users_json(&users)
    } else {
        ls::users_table(&users, now_ms)
    })
}

/// Every other account of this machine whose service root found, and what
/// it said (Linux and macOS).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn other_accounts() -> Vec<(u32, ls::UserState)> {
    use crabitty_session_client::root::{self, Listed};
    let mut out = Vec::new();
    for (uid, paths) in root::survey() {
        let reach = |u: u32| {
            root::reach_with(
                u,
                &paths,
                &crabitty_session_transport::share::connect_account,
            )
        };
        let hello = crabitty_session_client::HelloOptions::new(
            crabitty_session_proto::msg::ClientKind::Ctl,
            env!("CARGO_PKG_VERSION"),
        );
        let state = match root::list_with(uid, &reach, hello) {
            Listed::Sessions(l) => ls::UserState::Answered(l),
            Listed::Older => ls::UserState::Older,
            Listed::Failed => ls::UserState::Failed,
            Listed::Absent => continue,
        };
        out.push((uid, state));
    }
    out
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn other_accounts() -> Vec<(u32, ls::UserState)> {
    Vec::new()
}

/// `ls --users` on Windows, for an elevated administrator or SYSTEM: the
/// sessions of its own daemon (the elevated window's, named
/// `name (administrator)`; SYSTEM runs none), then every daemon whose pipe
/// passed the checks of `crabitty_session_client::root_windows` (the
/// pipe's owner is the SID in its name): an account's ordinary daemon named
/// from that SID alone, else by the SID, and another administrator's
/// elevated daemon named the same with ` (administrator)` after it.
#[cfg(windows)]
fn users_windows(c: &dyn Connector, json: bool, now_ms: u64) -> Result<String, String> {
    use crabitty_config::sharing::{AccountId, AccountIds as _, SYSTEM_SID};
    use crabitty_session_client::root_windows::{self, Listed};
    if !root_windows::as_root() {
        return Err(USERS_NOT_ELEVATED.into());
    }
    let ids = crabitty_session_transport::share::WindowsAccounts;
    let name_of = |sid: &str| {
        ids.name_of_id(&AccountId::Sid(sid.to_owned()))
            .map(|n| sanitize(&n, crabitty_config::sharing::MAX_QUALIFIED_NAME_BYTES))
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| sid.to_owned())
    };
    let mut users = Vec::new();
    let mut own: Option<String> = None;
    if let Ok(me) = crabitty_session_transport::share::own_token()
        && let Ok(mut list) = c.connect(None, None, false).and_then(|mut p| p.list(false))
    {
        list.sort_by(|a, b| a.name.cmp(&b.name));
        let is_system = me.sid == SYSTEM_SID;
        let user = if is_system {
            "SYSTEM".to_owned()
        } else {
            format!("{} (administrator)", name_of(&me.sid))
        };
        own = Some(me.sid.clone());
        users.push(ls::UserSessions {
            user,
            uid: 0,
            sid: Some(me.sid),
            elevated: !is_system,
            state: ls::UserState::Answered(list),
        });
    }
    for daemon in root_windows::survey() {
        // This window's own elevated daemon is listed above.
        if daemon.elevated && own.as_deref() == Some(daemon.sid.as_str()) {
            continue;
        }
        let hello = crabitty_session_client::HelloOptions::new(
            crabitty_session_proto::msg::ClientKind::Ctl,
            env!("CARGO_PKG_VERSION"),
        );
        let reach: &root_windows::ReachSid<'_> = if daemon.elevated {
            &root_windows::reach_elevated
        } else {
            &root_windows::reach
        };
        let sid = daemon.sid;
        let mut state = match root_windows::list_with(&sid, reach, hello) {
            Listed::Sessions(l) => ls::UserState::Answered(l),
            Listed::Older => ls::UserState::Older,
            Listed::Failed => ls::UserState::Failed,
            Listed::Absent => continue,
        };
        if let ls::UserState::Answered(list) = &mut state {
            list.sort_by(|a, b| a.name.cmp(&b.name));
        }
        let user = if daemon.elevated {
            format!("{} (administrator)", name_of(&sid))
        } else {
            name_of(&sid)
        };
        users.push(ls::UserSessions {
            user,
            uid: 0,
            sid: Some(sid),
            elevated: daemon.elevated,
            state,
        });
    }
    Ok(if json {
        ls::users_json(&users)
    } else {
        ls::users_table(&users, now_ms)
    })
}

fn run_inner(cmd: &SessionCommand, c: &dyn Connector, con: &mut Console<'_>) -> Result<u8, Fail> {
    match cmd {
        SessionCommand::Ls {
            users: true, json, ..
        } => {
            if let Some(m) = users_refusal(std::env::consts::OS) {
                return Err(Fail::Code(con.fail(exit_code::FAILURE, &m)));
            }
            #[cfg(windows)]
            let text = users_windows(c, *json, con.now_ms);
            #[cfg(not(windows))]
            let text = {
                let lookup = crabitty_config::sharing::Lookup::system();
                ls_users(
                    c,
                    *json,
                    con.now_ms,
                    crabitty_config::sharing::own_euid() == Some(0),
                    &other_accounts,
                    &|uid| lookup.name_of(uid),
                )
            };
            let text = text.map_err(|m| Fail::Code(con.fail(exit_code::FAILURE, &m)))?;
            let _ = con.out.write_all(text.as_bytes());
            Ok(exit_code::SUCCESS)
        }
        SessionCommand::Ls {
            of: Some(owner),
            json,
            ..
        } => {
            // Another account's sessions, through its shared socket: the
            // ones it shares with this account, and no windows.
            let hello = crabitty_session_client::HelloOptions::new(
                crabitty_session_proto::msg::ClientKind::Ctl,
                env!("CARGO_PKG_VERSION"),
            );
            let mut conn = match crate::guest::connect(
                owner,
                &crabitty_session_transport::share::base(),
                &crabitty_config::sharing::Lookup::system(),
                hello,
            ) {
                Ok(c) => c,
                Err((code, m)) => return Err(Fail::Code(con.fail(code, &m))),
            };
            let mut list = conn.list(false)?;
            list.sort_by(|a, b| a.name.cmp(&b.name));
            let text = if *json {
                ls::json(&list, &[])
            } else {
                ls::table(&list, &[], con.now_ms)
            };
            let _ = con.out.write_all(text.as_bytes());
            Ok(exit_code::SUCCESS)
        }
        SessionCommand::Ls {
            host,
            json,
            all,
            panes,
            ..
        } => {
            // The open windows of this desktop that are not sessions yet,
            // for the local list only. No instance, or one that does not
            // answer the question, is no window.
            let mut windows = match host {
                None => c.gui().windows().unwrap_or_default(),
                Some(_) => Vec::new(),
            };
            windows.sort_by(|a, b| a.name.cmp(&b.name));
            // The connection stays open: `--panes` asks it for the tree.
            let mut port = None;
            let listed = c.connect(host.as_deref(), None, false).and_then(|mut p| {
                let l = p.list(*all);
                port = Some(p);
                l
            });
            // Without the session service the windows are listed all the
            // same; the message and the exit status still say that it is
            // not running.
            let (mut list, down) = match listed {
                Ok(list) => (list, None),
                Err(e) if !windows.is_empty() && exit_for(&e) == exit_code::NOT_RUNNING => {
                    (Vec::new(), Some(e))
                }
                Err(e) => return Err(e.into()),
            };
            list.sort_by(|a, b| a.name.cmp(&b.name));
            let text = if let (true, true, None, Some(p)) = (*json, *panes, &down, port.as_mut()) {
                let made = if p.features() & crabitty_session_proto::features::AUTOMATION != 0 {
                    ls::tree_facts(p.as_mut()).map(|f| ls::json_facts(&list, &windows, &f))
                } else {
                    // An older service has no tree with the panes' facts.
                    // `ls --panes` worked against it before, so it still
                    // does, the old way (one control attachment per
                    // session), and says that the service lacks the facts:
                    // the one place where a command falls back instead of
                    // failing with exit 5.
                    ls_panes(c, &list).map(|f| ls::json_older(&list, &windows, &f))
                };
                made.map_err(|e| Fail::Code(con.fail(e.exit(), &e.message())))?
            } else if *json {
                ls::json(&list, &windows)
            } else {
                ls::table(&list, &windows, con.now_ms)
            };
            let _ = con.out.write_all(text.as_bytes());
            match down {
                Some(e) => Err(e.into()),
                None => Ok(exit_code::SUCCESS),
            }
        }
        // A whole session by name, without `--json` and `--grace`: as before.
        SessionCommand::Kill {
            target:
                crabitty_core::launch::control::Target {
                    session: Some(target),
                    tab: None,
                    pane: None,
                },
            host,
            yes,
            json: false,
            grace_ms: None,
        } => {
            let mut p = c.connect(host.as_deref(), None, false)?;
            let s = resolve(p.as_mut(), target, false, con)?;
            let q = format!(
                "kill session {} ({} panes, {} clients)? [y/N] ",
                shown(&s.name),
                s.panes,
                s.clients
            );
            con.confirm(*yes, &q).map_err(Fail::Code)?;
            expect_done(p.control(ControlMsg::KillSession {
                target: SessionTarget::Id(s.id),
            })?)?;
            Ok(exit_code::SUCCESS)
        }
        // A pane, a tab, `--json`, `--grace`; forgetting a dormant session;
        // a new tab; a split (`manage.rs`).
        SessionCommand::Kill { .. }
        | SessionCommand::Forget { .. }
        | SessionCommand::KillAll { .. }
        | SessionCommand::NewTab(_)
        | SessionCommand::Split(_) => Ok(super::manage::run(cmd, c, con)),
        // Moves between sessions of one daemon, and of panes inside one
        // session (`move_in.rs`).
        SessionCommand::Join(_)
        | SessionCommand::MoveTab(_)
        | SessionCommand::MovePane(_)
        | SessionCommand::SwapPane(_)
        | SessionCommand::DetachPane(_) => Ok(super::move_in::run(cmd, c, con)),
        SessionCommand::Stream(a) => Ok(super::stream::run(a, c, con)),
        // Answered from the table, without connecting.
        SessionCommand::Features { json } => Ok(super::features::run(*json, con)),
        SessionCommand::KillIdle { host, yes } => kill_idle(c, host.as_deref(), *yes, con),
        SessionCommand::KillServer { host, yes } => kill_server(c, host.as_deref(), *yes, con),
        SessionCommand::Sessiond(SessiondOp::Stop { yes }) => kill_server(c, None, *yes, con),
        SessionCommand::Rename { target, name } => {
            let mut p = c.connect(None, None, false)?;
            let s = resolve(p.as_mut(), target, false, con)?;
            expect_done(p.control(ControlMsg::RenameSession {
                target: SessionTarget::Id(s.id),
                name: name.clone(),
            })?)?;
            Ok(exit_code::SUCCESS)
        }
        SessionCommand::Promote {
            close, all: true, ..
        } => promote_all(c, *close, con),
        SessionCommand::Promote {
            target,
            name,
            close,
            all: false,
        } => promote(c, target.as_deref(), name.as_deref(), *close, con),
        SessionCommand::Detach(scope) => detach(c, scope, con),
        SessionCommand::Resurrect { target } => {
            // Dormant sessions outlive the daemon (spec 5.10): start it.
            let mut p = c.connect(None, None, true)?;
            let s = resolve(p.as_mut(), target, true, con)?;
            if !s.dormant {
                return Err(Fail::Code(con.fail(
                    exit_code::FAILURE,
                    &format!("session {} is running, not dormant", shown(&s.name)),
                )));
            }
            // The daemon names the revived session (`Created`, spec 6.4).
            match p.control(ControlMsg::Resurrect {
                target: SessionTarget::Id(s.id),
            })? {
                ControlMsg::Created { .. } => Ok(exit_code::SUCCESS),
                other => Err(unexpected(other)),
            }
        }
        SessionCommand::ResizePolicy {
            target,
            policy,
            host,
        } => {
            let mut p = c.connect(host.as_deref(), None, false)?;
            let s = resolve(p.as_mut(), target, false, con)?;
            expect_done(p.control(ControlMsg::SetSizePolicy {
                target: SessionTarget::Id(s.id),
                policy: *policy,
            })?)?;
            Ok(exit_code::SUCCESS)
        }
        // The answer of a new session, its size and what its panes do at
        // their end (`manage.rs`).
        SessionCommand::New(n)
            if n.detached && (n.json || n.size.is_some() || n.on_exit.is_some()) =>
        {
            Ok(super::manage::run(cmd, c, con))
        }
        SessionCommand::New(n) if n.detached => new_detached(c, n, con),
        SessionCommand::Sessiond(SessiondOp::Status) => status(c, con),
        SessionCommand::Sessiond(SessiondOp::Start { json }) => {
            Ok(super::start::run(c, con, *json))
        }
        SessionCommand::Sessiond(SessiondOp::AtLogin(op)) => Ok(super::at_login::run(*op, con)),
        SessionCommand::Sessiond(SessiondOp::VerifyLog) => verify_log(c, con),
        // Live upgrade (spec 4.4, WP-UPGRADE): the running daemon hands
        // over to its installed executable and still serves on failure.
        // Through the connector's endpoint, so tests (`Fake`) never reach a
        // real daemon.
        SessionCommand::Sessiond(SessiondOp::Upgrade) => {
            let Some(path) = c.local_endpoint() else {
                return Err(Fail::Code(con.fail(
                    exit_code::NOT_RUNNING,
                    "cannot find the session daemon's endpoint",
                )));
            };
            let e = crabitty_session_transport::Endpoint { path };
            match crabitty_sessiond::upgrade::request_upgrade(&e) {
                Ok(m) => {
                    let _ = writeln!(con.out, "{m}");
                    Ok(exit_code::SUCCESS)
                }
                Err(m) => Err(Fail::Code(con.fail(exit_code::FAILURE, &m))),
            }
        }
        SessionCommand::TmuxAdopt { session } => {
            let mut p = c.connect(None, None, true)?;
            expect_done(p.control(ControlMsg::TmuxAdopt {
                target: session.clone(),
            })?)?;
            Ok(exit_code::SUCCESS)
        }
        SessionCommand::EventsTail { json, host, types } => {
            let mut p = c.connect(host.as_deref(), None, false)?;
            let filter = if types.is_empty() {
                vec!["*".to_owned()]
            } else {
                types.clone()
            };
            p.subscribe_events(filter)?;
            while let Some(e) = p.next_event()? {
                // One event per line; text a program controls is already
                // sanitised by the daemon (12.1), and again here.
                let line = sanitize(&e, 64 * 1024);
                let _ = if *json {
                    writeln!(con.out, "{line}")
                } else {
                    writeln!(con.out, "{}", human_event(&line))
                };
                let _ = con.out.flush();
            }
            Ok(exit_code::SUCCESS)
        }
        SessionCommand::NotifyTest { channel, host } => {
            let mut p = c.connect(host.as_deref(), None, false)?;
            expect_done(p.control(ControlMsg::NotifyTest {
                channel: channel.clone(),
            })?)?;
            let _ = writeln!(con.out, "sent a test notification through {channel}");
            Ok(exit_code::SUCCESS)
        }
        SessionCommand::NotifySecret { set, name, host } => {
            let msg = if *set {
                let value = read_secret(con).map_err(Fail::Code)?;
                ControlMsg::SecretSet {
                    name: name.clone(),
                    value,
                }
            } else {
                ControlMsg::SecretDelete { name: name.clone() }
            };
            let mut p = c.connect(host.as_deref(), None, true)?;
            expect_done(p.control(msg)?)?;
            Ok(exit_code::SUCCESS)
        }
        SessionCommand::HookEnv => {
            let tmux = std::env::var("TMUX_PANE")
                .ok()
                .and_then(|v| crabitty_sessiond::tmux::adopt::tmux_pane_from_env(&v));
            hook_env(c, con, tmux)
        }
        SessionCommand::Attach(_) | SessionCommand::New(_) | SessionCommand::TmuxAttach { .. } => {
            Err(Fail::Code(con.fail(
                exit_code::USAGE,
                "this command runs in the in-terminal client, not as a control command",
            )))
        }
        // Dispatched before `run` (their own modules).
        SessionCommand::Relay(_)
        | SessionCommand::Hook(_)
        | SessionCommand::Control(_)
        | SessionCommand::Sessiond(SessiondOp::Stdio) => Err(Fail::Code(exit_code::USAGE)),
    }
}

/// `ls --json --panes`: each live session's panes by the positions a
/// control target names them by, through a control attachment of its own
/// that asks only for the right to read the screen and reads nothing. A
/// session that cannot be opened (a tmux session, one that ended a moment
/// ago) has no list.
fn ls_panes(
    c: &dyn Connector,
    list: &[SessionInfo],
) -> Result<std::collections::HashMap<u64, Vec<super::control::PanePos>>, super::control::CtlError>
{
    use crabitty_session_proto::control::Rights;
    Ok(ls_layouts(
        c,
        list,
        None,
        Rights(Rights::READ_SCREEN),
        &super::control::label("ls"),
    )?
    .into_iter()
    .map(|(id, layout)| (id, super::control::walk(&layout)))
    .collect())
}

/// The layout of every live session of `list`, each read through a
/// control attachment of its own that opens with `token` and `want` and is
/// closed at once. A session that does not open (it ended, the token does
/// not cover it) is left out; a daemon that cannot be reached or lacks the
/// control calls fails the whole list.
pub(crate) fn ls_layouts(
    c: &dyn Connector,
    list: &[SessionInfo],
    token: Option<&crabitty_session_proto::token::TokenValue>,
    want: crabitty_session_proto::control::Rights,
    label: &str,
) -> Result<
    std::collections::HashMap<u64, crabitty_session_proto::layout::LayoutDoc>,
    super::control::CtlError,
> {
    use crabitty_core::launch::control::Target;
    let mut out = std::collections::HashMap::new();
    let place = super::control::Place {
        inside: None,
        pane: None,
    };
    for s in list.iter().filter(|s| !s.dormant) {
        let t = Target {
            session: Some(s.name.clone()),
            tab: None,
            pane: None,
        };
        match super::control::open(c, &place, Some(&t), token.cloned(), want, label, 0) {
            Ok(att) if att.session == s.id => {
                out.insert(s.id.0, att.layout);
            }
            Ok(_) => {}
            Err(e @ (super::control::CtlError::Version | super::control::CtlError::Client(_))) => {
                return Err(e);
            }
            Err(_) => {}
        }
    }
    Ok(out)
}

/// `hook-env` (spec 17.6): inside a pane of a tmux session the local
/// daemon adopted, prints shell assignments of `<P>_SESSION` and
/// `<P>_PANE` naming the daemon pane that shows it. `tmux`: this
/// process's `TMUX_PANE`, parsed.
fn hook_env(c: &dyn Connector, con: &mut Console<'_>, tmux: Option<u32>) -> Result<u8, Fail> {
    let Some(tmux) = tmux else {
        return Err(Fail::Code(con.fail(
            exit_code::FAILURE,
            "hook-env runs inside a tmux pane (TMUX_PANE is not set or not a pane id)",
        )));
    };
    let Some(socket) = c.local_endpoint() else {
        return Err(Fail::Code(con.fail(
            exit_code::FAILURE,
            "cannot find the session daemon's endpoint",
        )));
    };
    let mut p = c.connect(None, None, false)?;
    let reply = p.control(ControlMsg::TmuxPane { pane: tmux })?;
    let ControlMsg::TmuxPaneIs {
        session: Some(session),
        pane: Some(pane),
    } = reply
    else {
        if matches!(reply, ControlMsg::TmuxPaneIs { .. }) {
            return Err(Fail::Code(con.fail(
                exit_code::FAILURE,
                "this tmux pane is not in a tmux session the session daemon adopted",
            )));
        }
        return Err(unexpected(reply));
    };
    let env = SessionEnv {
        socket,
        session: session.0,
        epoch: p.daemon_epoch(),
    };
    let _ = write!(
        con.out,
        "{}",
        crabitty_sessiond::tmux::adopt::hook_env_lines(&env, pane)
    );
    Ok(exit_code::SUCCESS)
}

fn kill_server(
    c: &dyn Connector,
    host: Option<&str>,
    yes: bool,
    con: &mut Console<'_>,
) -> Result<u8, Fail> {
    let mut p = c.connect(host, None, false)?;
    let sessions = p.list(false)?;
    let q = format!(
        "end all {} sessions and stop the session daemon? [y/N] ",
        sessions.len()
    );
    con.confirm(yes, &q).map_err(Fail::Code)?;
    // On this computer the command is done when the daemon's process has
    // ended, not when it has answered: it ends its sessions and gives up
    // its endpoint after the answer, and a start right after the command
    // would meet it still there. The process is watched from before the
    // request, so that the watch is on this daemon and no later one.
    if host.is_none() {
        p.watch_daemon();
    }
    match p.control(ControlMsg::KillServer { confirm: true }) {
        Ok(reply) => expect_done(reply)?,
        // The service answers and stops at once. On this computer, when it
        // has closed the connection before its answer was read, it has
        // stopped all the same: that is what was asked. Over SSH a lost
        // connection looks the same and says nothing about the service, so
        // there the failure stands.
        Err(ClientError::Transport(crabitty_session_transport::TransportError::Io(e)))
            if host.is_none() && stopped_before_answering(&e) => {}
        Err(e) => return Err(e.into()),
    }
    if p.daemon_ended(STOP_WAIT) == Some(false) {
        let which = p
            .daemon_pid()
            .map_or_else(String::new, |pid| format!(" (process {pid})"));
        return Err(Fail::Code(con.fail(
            exit_code::FAILURE,
            &format!(
                "the session daemon was told to stop, but it is still running after {} \
                 seconds{which}",
                STOP_WAIT.as_secs()
            ),
        )));
    }
    Ok(exit_code::SUCCESS)
}

/// How long `kill-server` and `sessiond --stop` wait for the daemon's
/// process to end after it answered. The daemon ends its sessions' programs
/// and its services first; it needs a few seconds at most.
const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Whether `e` is what a request sees when the other end went away while
/// it waited for the answer.
fn stopped_before_answering(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::BrokenPipe
    )
}

/// Whether `kill --idle` offers to end a session: live, not a tmux
/// mirror, no client, no running program (as the list says; the daemon
/// checks again when it ends one).
fn idle_detached(s: &SessionInfo) -> bool {
    !s.dormant && !s.tmux && s.clients == 0 && !s.running
}

/// `kill --idle` (remote-sessions spec 27.4): the sessions with no client
/// and no running program, one question, then `KillIdleSession` for each
/// by id. The daemon keeps a session that is no longer idle and says why;
/// that is no failure of the command.
fn kill_idle(
    c: &dyn Connector,
    host: Option<&str>,
    yes: bool,
    con: &mut Console<'_>,
) -> Result<u8, Fail> {
    let mut p = c.connect(host, None, false)?;
    let mut idle: Vec<SessionInfo> = p.list(false)?.into_iter().filter(idle_detached).collect();
    idle.sort_by(|a, b| a.name.cmp(&b.name));
    if idle.is_empty() {
        let _ = writeln!(
            con.out,
            "no session is idle and detached; nothing was ended"
        );
        return Ok(exit_code::SUCCESS);
    }
    let _ = writeln!(con.out, "sessions with no client and no running program:");
    let width = idle
        .iter()
        .map(|s| shown(&s.name).chars().count())
        .max()
        .unwrap_or(0);
    for s in &idle {
        let since = s
            .last_active_ms
            .and_then(|t| ls::span(con.now_ms, t))
            .map_or_else(|| "idle time unknown".to_owned(), |t| format!("idle {t}"));
        let _ = writeln!(con.out, "  {:<width$}  {since}", shown(&s.name));
    }
    let q = match idle.len() {
        1 => "end this session? [y/N] ".to_owned(),
        n => format!("end these {n} sessions? [y/N] "),
    };
    con.confirm(yes, &q).map_err(Fail::Code)?;
    for s in &idle {
        let reply = p.control(ControlMsg::KillIdleSession {
            target: SessionTarget::Id(s.id),
        });
        let name = shown(&s.name);
        match reply {
            Ok(ControlMsg::Done) => {
                let _ = writeln!(con.out, "ended {name}");
            }
            Ok(ControlMsg::Error {
                code: ErrorCode::Invalid,
                message,
                ..
            })
            | Err(ClientError::Daemon {
                code: ErrorCode::Invalid,
                message,
            }) => {
                let _ = writeln!(con.out, "kept {name}: {}", sanitize(&message, MESSAGE_MAX));
            }
            Ok(ControlMsg::Error {
                code: ErrorCode::NotFound,
                ..
            })
            | Err(ClientError::Daemon {
                code: ErrorCode::NotFound,
                ..
            }) => {
                let _ = writeln!(con.out, "skipped {name}: it has ended already");
            }
            Ok(other) => return Err(unexpected(other)),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(exit_code::SUCCESS)
}

/// The session this process runs in, as the local daemon behind `port`
/// (at `daemon`) works it out from the process's ancestry (`WhereAmI`):
/// for a shell without the session variable, which a shell that a window
/// handed over is. `None` when the daemon found no pane, cannot be asked
/// (it did not negotiate the feature) or the request failed: the caller
/// then does what it does outside a session pane. A hint against
/// confusion, as the variable is; never a permission.
pub(crate) fn ask_inside(port: &mut dyn Port, daemon: &Path) -> Option<SessionEnv> {
    match port.control(ControlMsg::WhereAmI) {
        Ok(ControlMsg::Here { session, .. }) => Some(SessionEnv {
            socket: daemon.to_path_buf(),
            session: session.0,
            epoch: port.daemon_epoch(),
        }),
        _ => None,
    }
}

/// `detach` without `-s` where the session variable is not set: the local
/// daemon's connection and the session it places this process in.
fn asked_session(c: &dyn Connector) -> Option<(Box<dyn Port>, u64)> {
    let daemon = c.local_endpoint()?;
    let mut p = c.connect(None, None, false).ok()?;
    let inside = ask_inside(p.as_mut(), &daemon)?;
    Some((p, inside.session))
}

/// `promote`: an open window that is not a session yet becomes one; the
/// session's name on standard output. Without `-t` the window instance
/// finds the window this command runs in (`gui.rs`).
fn promote(
    c: &dyn Connector,
    target: Option<&str>,
    name: Option<&str>,
    close: bool,
    con: &mut Console<'_>,
) -> Result<u8, Fail> {
    let gui = c.gui();
    let window = match target {
        Some(t) => {
            let open = gui.windows().unwrap_or_default();
            match named_window(&open, t) {
                Ok(Some(w)) => Some(w),
                // The instance says why: the window is a session already,
                // or there is none of that name.
                Ok(None) => Some(t.to_owned()),
                Err(many) => return Err(Fail::Code(con.fail(exit_code::FAILURE, &many))),
            }
        }
        None => {
            // A pane of a session is in no window's own programs: the
            // variable says so, or the session service does for a shell
            // that a window handed over.
            if con.inside.is_some() || asked_session(c).is_some() {
                return Err(Fail::Code(con.fail(
                    exit_code::FAILURE,
                    "this pane already belongs to a session; name an open window with -t",
                )));
            }
            None
        }
    };
    let ask = crabitty_ipc::PromoteWindow {
        window,
        keep_open: !close,
        name: name.map(str::to_owned),
        // Nothing is attached here, so nothing can show itself.
        nested: true,
    };
    match gui.promote(&ask) {
        Ok(session) => {
            let _ = writeln!(con.out, "{}", shown(&session));
            Ok(exit_code::SUCCESS)
        }
        Err(why) => Err(Fail::Code(con.fail(exit_code::FAILURE, &why))),
    }
}

/// `promote --all`: every open window of the instance that is not a session
/// yet becomes one, one request after the other, each under its own name.
/// Each session's name goes to standard output as it is made; a window
/// that could not be promoted is named on standard error, and the others
/// still go. Programs already running in a window keep the environment
/// they started with. No window to promote is not a failure.
fn promote_all(c: &dyn Connector, close: bool, con: &mut Console<'_>) -> Result<u8, Fail> {
    let gui = c.gui();
    let Some(open) = gui.windows() else {
        return Err(Fail::Code(con.fail(
            exit_code::FAILURE,
            &format!(
                "no running {} instance answered, so no window was promoted",
                crabitty_brand::PRODUCT_NAME
            ),
        )));
    };
    let mut failed = false;
    for w in open {
        let ask = crabitty_ipc::PromoteWindow {
            window: Some(w.name.clone()),
            keep_open: !close,
            name: None,
            // The window this command runs in is one of them.
            nested: true,
        };
        match gui.promote(&ask) {
            Ok(session) => {
                let _ = writeln!(con.out, "{}", shown(&session));
            }
            Err(why) => {
                failed = true;
                let _ = con.fail(
                    exit_code::FAILURE,
                    &format!("window {}: {why}", shown(&w.name)),
                );
            }
        }
    }
    if failed {
        Err(Fail::Code(exit_code::FAILURE))
    } else {
        Ok(exit_code::SUCCESS)
    }
}

/// `attach -t NAME` on this host where no session matches `NAME` and an
/// open window that is not a session yet does: the window is handed over
/// and stays open, and the attach goes on with the session's name
/// (`Ok(Some)`). `Ok(None)`: nothing to hand over, the attach goes on as
/// it would have. `Err` carries the exit status and the message. From
/// inside the window itself the instance refuses unless `--nested`.
pub(crate) fn attach_window(
    cmd: &SessionCommand,
    port: &mut dyn Port,
    gui: &dyn Gui,
) -> Result<Option<String>, (u8, String)> {
    let SessionCommand::Attach(a) = cmd else {
        return Ok(None);
    };
    let Some(t) = a.target.as_deref() else {
        return Ok(None);
    };
    if a.host.is_some() || a.paired.is_some() || !crabitty_ipc::window_name_is_valid(t) {
        return Ok(None);
    }
    // A list that cannot be had fails the attach itself, with its reason.
    let Ok(list) = port.list(false) else {
        return Ok(None);
    };
    if !matches!(
        resolve_target(Some(t), &list, false),
        Err(TargetError::NotFound(_))
    ) {
        return Ok(None);
    }
    let Some(open) = gui.windows() else {
        return Ok(None);
    };
    let window = match named_window(&open, t) {
        Ok(Some(w)) => w,
        Ok(None) => return Ok(None),
        Err(many) => return Err((exit_code::NO_SESSION, many)),
    };
    let ask = crabitty_ipc::PromoteWindow {
        window: Some(window),
        keep_open: true,
        name: None,
        nested: a.nested,
    };
    gui.promote(&ask)
        .map(Some)
        .map_err(|why| (exit_code::FAILURE, why))
}

fn detach(c: &dyn Connector, scope: &DetachScope, con: &mut Console<'_>) -> Result<u8, Fail> {
    match scope {
        DetachScope::Current => {
            let (mut p, session) = match con.inside.clone() {
                // The daemon this pane belongs to (spec 5.11).
                Some(inside) => (
                    c.connect(None, Some(&inside.socket), false)?,
                    inside.session,
                ),
                None => match asked_session(c) {
                    Some(found) => found,
                    None => {
                        return Err(Fail::Code(con.fail(
                            exit_code::USAGE,
                            "detach without -s works inside a session pane only",
                        )));
                    }
                },
            };
            expect_done(p.control(ControlMsg::DetachClients {
                target: SessionTarget::Id(SessionId(session)),
                all_but_me: false,
            })?)?;
            Ok(exit_code::SUCCESS)
        }
        DetachScope::Session(name) => {
            let mut p = c.connect(None, None, false)?;
            let s = resolve(p.as_mut(), name, false, con)?;
            expect_done(p.control(ControlMsg::DetachClients {
                target: SessionTarget::Id(s.id),
                all_but_me: false,
            })?)?;
            Ok(exit_code::SUCCESS)
        }
    }
}

fn new_detached(c: &dyn Connector, n: &NewSession, con: &mut Console<'_>) -> Result<u8, Fail> {
    let cwd = match &n.cwd {
        // The local daemon resolves the path in its own directory: make it
        // ours. A remote host's path stays as written.
        Some(d) if n.host.is_none() && d.is_relative() => Some(
            con.cwd
                .as_deref()
                .map_or_else(|| d.clone(), |base| base.join(d)),
        ),
        other => other.clone(),
    };
    let cwd = match cwd {
        None => None,
        Some(d) => Some(d.into_os_string().into_string().map_err(|_| {
            Fail::Code(con.fail(exit_code::USAGE, "-c: the directory is not UTF-8"))
        })?),
    };
    let argv = if n.command.is_empty() {
        None
    } else {
        // The launcher checked that every word is UTF-8.
        Some(
            n.command
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
        )
    };
    let mut p = c.connect(n.host.as_deref(), None, true)?;
    match p.control(ControlMsg::NewSession {
        name: n.name.clone(),
        launch: Launch {
            profile: n.profile.clone(),
            cwd,
            argv,
        },
        size: None,
        attach: None,
    })? {
        ControlMsg::Created { .. } => Ok(exit_code::SUCCESS),
        ControlMsg::Error {
            code: ErrorCode::Exists,
            message,
            ..
        } => Err(Fail::Code(con.fail(
            exit_code::FAILURE,
            &format!("duplicate session: {}", sanitize(&message, MESSAGE_MAX)),
        ))),
        other => Err(unexpected(other)),
    }
}

/// `sessiond --verify-log`: the running daemon's verdict on its access
/// log; with no daemon running, the verdict on the log's files read here
/// ([`Connector::verify_log_offline`]). Checking a log never starts a
/// daemon.
fn verify_log(c: &dyn Connector, con: &mut Console<'_>) -> Result<u8, Fail> {
    let v = match c.connect(None, None, false) {
        Ok(mut p) => match p.control(ControlMsg::VerifyLog)? {
            ControlMsg::LogVerdict(v) => v,
            other => return Err(unexpected(other)),
        },
        Err(e) if exit_for(&e) == exit_code::NOT_RUNNING => match c.verify_log_offline() {
            Some(v) => v,
            None => {
                return Err(Fail::Code(con.fail(
                    exit_code::NOT_RUNNING,
                    "the session daemon is not running and its access log cannot be found \
                     without it, so nothing was checked (no daemon was started)",
                )));
            }
        },
        Err(e) => return Err(e.into()),
    };
    let _ = writeln!(
        con.out,
        "{}: {} records, {} checkpoints ({} signed){}",
        if v.ok { "ok" } else { "BROKEN" },
        v.records,
        v.checkpoints,
        v.signed_checkpoints,
        v.first_bad
            .map(|r| format!(", first bad record {r}"))
            .unwrap_or_default()
    );
    if !v.message.is_empty() {
        let _ = writeln!(con.out, "{}", sanitize(&v.message, MESSAGE_MAX));
    }
    Ok(if v.ok {
        exit_code::SUCCESS
    } else {
        exit_code::FAILURE
    })
}

/// `sessiond --status` (spec 4.2 item 2): running or not, the sessions,
/// and whether logind would end an on-demand daemon at logout.
fn status(c: &dyn Connector, con: &mut Console<'_>) -> Result<u8, Fail> {
    let endpoint = c
        .local_endpoint()
        .map_or_else(|| "(unknown)".into(), |p| p.display().to_string());
    let code = match c.connect(None, None, false) {
        Ok(mut p) => {
            let list = p.list(true)?;
            let live = list.iter().filter(|s| !s.dormant).count();
            let clients: u32 = list.iter().map(|s| s.clients).sum();
            let _ = writeln!(
                con.out,
                "running at {endpoint}: {live} sessions ({} dormant), {clients} clients",
                list.len() - live
            );
            exit_code::SUCCESS
        }
        Err(ClientError::Transport(crabitty_session_transport::TransportError::NotRunning)) => {
            let _ = writeln!(con.out, "not running ({endpoint})");
            exit_code::NOT_RUNNING
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(note) = logind_note(&LogindFacts::read()) {
        let _ = writeln!(con.out, "{note}");
    }
    Ok(code)
}

/// What decides whether logind ends an on-demand daemon at logout.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LogindFacts {
    /// The effective `KillUserProcesses=` of `logind.conf` and its drop-ins
    /// (`None`: not set, the build default `no`).
    pub kill_user_processes: Option<bool>,
    /// `/var/lib/systemd/linger/<user>` exists.
    pub linger: bool,
    /// The user unit is installed (one of
    /// `crabitty_session_transport::user_unit_dirs`).
    pub unit_installed: bool,
}

impl LogindFacts {
    /// Reads the files (Linux; elsewhere nothing applies). Never changes
    /// anything.
    fn read() -> Self {
        if !cfg!(target_os = "linux") {
            return Self::default();
        }
        let mut texts = Vec::new();
        if let Ok(t) = std::fs::read_to_string("/etc/systemd/logind.conf") {
            texts.push(t);
        }
        for dir in [
            "/usr/lib/systemd/logind.conf.d",
            "/etc/systemd/logind.conf.d",
        ] {
            let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "conf"))
                .collect();
            files.sort();
            texts.extend(files.iter().filter_map(|f| std::fs::read_to_string(f).ok()));
        }
        let user = std::env::var("USER").ok().filter(|u| !u.contains('/'));
        let linger = user.is_some_and(|u| Path::new("/var/lib/systemd/linger").join(u).exists());
        // The same directories autostart looks in.
        let unit_installed =
            crabitty_session_transport::user_unit_installed(&|k| std::env::var_os(k), &|p| {
                p.exists()
            });
        Self {
            kill_user_processes: kill_user_processes(texts.iter().map(String::as_str)),
            linger,
            unit_installed,
        }
    }
}

/// The last `KillUserProcesses=` in `[Login]` sections, in file order.
pub(crate) fn kill_user_processes<'a>(files: impl Iterator<Item = &'a str>) -> Option<bool> {
    let mut value = None;
    for text in files {
        let mut in_login = false;
        for line in text.lines() {
            let l = line.trim();
            if l.starts_with('[') {
                in_login = l == "[Login]";
            } else if in_login && let Some(v) = l.strip_prefix("KillUserProcesses=") {
                value = match v.trim().to_ascii_lowercase().as_str() {
                    "yes" | "true" | "on" | "1" => Some(true),
                    "no" | "false" | "off" | "0" => Some(false),
                    _ => value,
                };
            }
        }
    }
    value
}

/// The advice of spec 4.2 item 2, when it applies.
pub(crate) fn logind_note(f: &LogindFacts) -> Option<String> {
    if f.kill_user_processes != Some(true) || f.linger {
        return None;
    }
    let unit = crabitty_brand::SESSIOND_UNIT_NAME;
    Some(if f.unit_installed {
        format!(
            "note: logind ends your processes at logout (KillUserProcesses=yes); \
             sessions survive it when the session daemon runs as the user unit {unit} with \
             lingering on: loginctl enable-linger"
        )
    } else {
        format!(
            "note: logind ends your processes at logout (KillUserProcesses=yes), \
             which would end an on-demand session daemon and its sessions; install the user \
             unit {unit} and run loginctl enable-linger"
        )
    })
}

/// Reads a secret value from standard input (spec 18.3: never from the
/// command line): at most 64 KiB, one trailing newline removed. A terminal
/// is refused, because this command cannot turn its echo off.
fn read_secret(con: &mut Console<'_>) -> Result<Vec<u8>, u8> {
    if con.interactive {
        return Err(con.fail(
            exit_code::FAILURE,
            "the secret is read from standard input, which is a terminal here; \
             pipe it in instead (for example from a password manager)",
        ));
    }
    let mut value = Vec::new();
    let read = con
        .stdin
        .take(MAX_SECRET_BYTES as u64 + 1)
        .read_to_end(&mut value);
    if read.is_err() {
        return Err(con.fail(exit_code::FAILURE, "cannot read standard input"));
    }
    if value.len() > MAX_SECRET_BYTES {
        return Err(con.fail(exit_code::FAILURE, "the secret is over 64 KiB"));
    }
    if value.ends_with(b"\n") {
        value.pop();
        if value.ends_with(b"\r") {
            value.pop();
        }
    }
    if value.is_empty() {
        return Err(con.fail(exit_code::FAILURE, "the secret is empty"));
    }
    Ok(value)
}

/// One event for people: `time type` and the session and pane names when
/// the envelope has them, found by key; the whole line when it is not the
/// expected shape.
pub(crate) fn human_event(json: &str) -> String {
    let field = |key: &str| -> Option<&str> {
        let k = format!("\"{key}\":\"");
        let start = json.find(&k)? + k.len();
        let rest = &json[start..];
        let end = rest.find('"')?;
        Some(&rest[..end])
    };
    match (field("time"), field("type")) {
        (Some(t), Some(ty)) => {
            let mut s = format!("{t} {ty}");
            if let Some(n) = json.find("\"session\":{").and_then(|i| {
                let rest = &json[i..];
                let k = "\"name\":\"";
                let s = rest.find(k)? + k.len();
                let e = rest[s..].find('"')?;
                Some(rest[s..s + e].to_owned())
            }) {
                s.push_str(&format!(" session={n}"));
            }
            s
        }
        _ => json.to_owned(),
    }
}

/// The nesting check before an attach (spec 8.3), for the in-terminal
/// client (WP-TUIC's `client.rs`): resolves `cmd`'s target on `port` and
/// applies [`crabitty_core::launch::nesting_check`], with the session
/// variable or, without one, with what the local daemon answers
/// ([`ask_inside`]). `Err` carries the
/// exit status after the message was printed; a warning is printed and
/// `Ok` returned.
pub(crate) fn attach_nesting(
    cmd: &SessionCommand,
    port: &mut dyn Port,
    daemon: Option<&Path>,
    con: &mut Console<'_>,
) -> Result<Option<SessionId>, u8> {
    use crabitty_core::launch::Nesting;
    let target = match cmd {
        SessionCommand::Attach(a) => {
            let list = port.list(false).map_err(|e| con.client(&e))?;
            match resolve_target(a.target.as_deref(), &list, false) {
                Ok(id) => Some(id),
                Err(e) => return Err(con.fail(exit_code::NO_SESSION, &e.to_string())),
            }
        }
        _ => None,
    };
    // Without the session variable the local daemon is asked: a shell a
    // window handed over runs in a session pane and has no variable. With
    // `--nested` the answer would change nothing.
    let asked = match daemon {
        Some(d) if con.inside.is_none() && !cmd.nested_allowed() => ask_inside(port, d),
        _ => None,
    };
    let inside = con.inside.as_ref().or(asked.as_ref());
    match crabitty_core::launch::nesting_check(cmd, inside, daemon, target) {
        Nesting::Ok => Ok(target),
        Nesting::Warn(w) => {
            let _ = writeln!(con.err, "{}: warning: {w}", crabitty_brand::BINARY_NAME);
            Ok(target)
        }
        Nesting::Refuse(m) => Err(con.fail(exit_code::FAILURE, &m)),
    }
}

#[cfg(test)]
mod verify_log_tests {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};

    use crabitty_core::launch::{SessionCommand, SessiondOp, exit_code};
    use crabitty_session_client::ClientError;
    use crabitty_session_proto::msg::LogVerdict;
    use crabitty_session_transport::{Started, TransportError};

    use super::{Console, run};
    use crate::ctl::port::{Connector, Port};

    /// No daemon runs: every connection fails as not running. Records each
    /// connection's autostart flag and every start, and answers the
    /// offline check with `offline`.
    struct NoDaemon {
        calls: RefCell<Vec<&'static str>>,
        offline: Option<LogVerdict>,
    }

    impl NoDaemon {
        fn new(offline: Option<LogVerdict>) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                offline,
            }
        }
    }

    impl Connector for NoDaemon {
        fn connect(
            &self,
            _: Option<&str>,
            _: Option<&Path>,
            autostart: bool,
        ) -> Result<Box<dyn Port>, ClientError> {
            let call = if autostart {
                "connect, starting a daemon"
            } else {
                "connect"
            };
            self.calls.borrow_mut().push(call);
            Err(ClientError::Transport(TransportError::NotRunning))
        }

        fn local_endpoint(&self) -> Option<PathBuf> {
            None
        }

        fn start(&self) -> Result<Started, ClientError> {
            self.calls.borrow_mut().push("start");
            Err(ClientError::Unsupported("no daemon in this test"))
        }

        fn verify_log_offline(&self) -> Option<LogVerdict> {
            self.calls.borrow_mut().push("offline");
            self.offline.clone()
        }
    }

    /// `sessiond --verify-log` against `c`: the exit status, standard
    /// output and standard error.
    fn verify(c: &NoDaemon) -> (u8, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = {
            let mut ask = |_: &str| false;
            let mut stdin = std::io::empty();
            let mut con = Console {
                out: &mut out,
                err: &mut err,
                interactive: false,
                ask: &mut ask,
                stdin: &mut stdin,
                now_ms: 0,
                inside: None,
                cwd: None,
            };
            run(
                &SessionCommand::Sessiond(SessiondOp::VerifyLog),
                c,
                &mut con,
            )
        };
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    fn verdict(ok: bool) -> LogVerdict {
        LogVerdict {
            ok,
            records: 4,
            checkpoints: 1,
            signed_checkpoints: 1,
            first_bad: (!ok).then_some(2),
            message: "read from the log's files, because the session daemon is not running".into(),
        }
    }

    /// Broken, checking the log with no daemon running would start one
    /// (the connection asks for a start, or a start is made), or would not
    /// say in one sentence why nothing was checked.
    #[test]
    fn with_no_daemon_and_no_log_to_read_nothing_is_started() {
        let c = NoDaemon::new(None);
        let (code, out, err) = verify(&c);
        assert_eq!(*c.calls.borrow(), ["connect", "offline"]);
        assert_eq!(code, exit_code::NOT_RUNNING);
        assert!(out.is_empty(), "{out}");
        assert!(
            err.contains("the session daemon is not running")
                && err.contains("no daemon was started"),
            "{err}"
        );
    }

    /// Broken, the log would not be checked without a daemon (or a daemon
    /// would be started for it), or a broken log would not fail the
    /// command.
    #[test]
    fn with_no_daemon_the_log_is_checked_from_its_files() {
        let c = NoDaemon::new(Some(verdict(true)));
        let (code, out, _) = verify(&c);
        assert_eq!(*c.calls.borrow(), ["connect", "offline"]);
        assert_eq!(code, exit_code::SUCCESS);
        assert!(
            out.starts_with("ok: 4 records, 1 checkpoints (1 signed)\n"),
            "{out}"
        );
        assert!(out.contains("the session daemon is not running"), "{out}");

        let c = NoDaemon::new(Some(verdict(false)));
        let (code, out, _) = verify(&c);
        assert_eq!(*c.calls.borrow(), ["connect", "offline"]);
        assert_eq!(code, exit_code::FAILURE);
        assert!(out.contains("first bad record 2"), "{out}");
    }
}
