//! The commands that change sessions for a program that drives them:
//! `kill` of a pane or a tab (and of a session with `--json` or
//! `--grace`), `forget` (and `kill --dormant`), `new-tab`, `split`, and the
//! answer of `new -d` with `--json`, `--size` or `--on-exit`. They go to
//! the session daemon as `ManageLayout`, `ForgetDormant` and
//! `NewSession2` (feature `AUTOMATION`) on a management connection; a
//! service without the feature fails them with exit 5 before anything is
//! sent (`control::need_automation`). `kill --all` ends every live session
//! with `KillSession`, which every service has, and leaves the service
//! running. The moves between sessions (`move_in.rs`) share the helpers
//! here.
//!
//! Targets are resolved here, against the overview's tree of the live
//! sessions (`TreeRequest`, one request, no control attachment): a session
//! by `NAME`, `=NAME` or `$ID`; a tab and a pane by position or by id as
//! `send` names them (`ls --json --panes` shows the same positions). A pane
//! id (`%ID`) or a tab id (`@ID`) without a session is looked for in every
//! session, since ids are the service's own. Without a session the default
//! is the session this command runs in, else the most recently used one.
//!
//! `kill` and `forget` ask before they act unless `-y` is given, exactly as
//! a plain `kill` does; without a terminal they refuse.
//!
//! `--json`: `kill-schema.json`, `forget-schema.json`, `new-schema.json`,
//! `new-tab-schema.json`, `split-schema.json`, `kill-all-schema.json`; a
//! failure is the object of `error-schema.json` with the same exit status.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use crabitty_core::launch::control::{PaneSel, TabSel, Target};
use crabitty_core::launch::{NewSession, NewTabArgs, SessionCommand, SplitArgs, exit_code};
use crabitty_session_client::ClientError;
use crabitty_session_proto::automation::{ManageOp, SplitAxis};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{Area, ControlMsg, ErrorCode, SessionInfo, SessionTarget};
use crabitty_session_proto::overview::{TreeSession, TreeTab};
use crabitty_session_proto::text::{MESSAGE_MAX, sanitize};

use super::control::{self, CtlError};
use super::port::{Connector, Port};
use super::run::Console;

/// The JSON Schemas of the `--json` answers.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const KILL_SCHEMA: &str = include_str!("kill-schema.json");
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const FORGET_SCHEMA: &str = include_str!("forget-schema.json");
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const NEW_SCHEMA: &str = include_str!("new-schema.json");
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const NEW_TAB_SCHEMA: &str = include_str!("new-tab-schema.json");
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SPLIT_SCHEMA: &str = include_str!("split-schema.json");
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const KILL_ALL_SCHEMA: &str = include_str!("kill-all-schema.json");

/// How much longer than its grace a close is waited for: the hang-up, the
/// end of what is left and the answer.
const GRACE_MARGIN: Duration = Duration::from_secs(30);
/// The shortest wait for any answer (the request timer of every command).
const REQUEST_WAIT: Duration = Duration::from_secs(60);

/// What failed, for [`run`] (and the moves of `move_in.rs`).
pub(super) enum Fail {
    /// Reported as `--json` or on standard error, with its exit status.
    Ctl(CtlError),
    /// The service did not answer in time (exit 8).
    TimedOut,
}

impl From<CtlError> for Fail {
    fn from(e: CtlError) -> Self {
        Self::Ctl(e)
    }
}

impl From<ClientError> for Fail {
    fn from(e: ClientError) -> Self {
        match e {
            ClientError::Timeout => Self::TimedOut,
            // The service's refusal keeps its own exit status: forbidden
            // is 7, no such pane 3, an older service 5, a usage error 2.
            ClientError::Daemon { code, message } => Self::Ctl(CtlError::Daemon { code, message }),
            e => Self::Ctl(CtlError::Client(e)),
        }
    }
}

/// Runs `cmd` (one of the commands of this module); the exit status.
pub(crate) fn run(cmd: &SessionCommand, c: &dyn Connector, con: &mut Console<'_>) -> u8 {
    let json = match cmd {
        SessionCommand::Kill { json, .. }
        | SessionCommand::Forget { json, .. }
        | SessionCommand::KillAll { json, .. } => *json,
        SessionCommand::NewTab(a) => a.json,
        SessionCommand::Split(a) => a.json,
        SessionCommand::New(n) => n.json,
        _ => false,
    };
    let r = match cmd {
        SessionCommand::Kill {
            target,
            host,
            yes,
            json,
            grace_ms,
        } => kill(
            c,
            con,
            target,
            host.as_deref(),
            *yes,
            *json,
            grace_ms.unwrap_or(0),
        ),
        SessionCommand::Forget { target, yes, json } => forget(c, con, target, *yes, *json),
        SessionCommand::KillAll { host, yes, json } => {
            kill_all(c, con, host.as_deref(), *yes, *json)
        }
        SessionCommand::NewTab(a) => new_tab(c, con, a),
        SessionCommand::Split(a) => split(c, con, a),
        SessionCommand::New(n) => new_session(c, con, n),
        _ => Err(Fail::Ctl(CtlError::Usage(
            "not a command that changes sessions".into(),
        ))),
    };
    report(con, json, r)
}

/// The exit status of `r`, with a failure reported as `--json` or on
/// standard error.
pub(super) fn report(con: &mut Console<'_>, json: bool, r: Result<u8, Fail>) -> u8 {
    match r {
        Ok(code) => code,
        Err(Fail::Ctl(e)) => control::fail(con, json, &e),
        Err(Fail::TimedOut) => {
            let message = "the session daemon did not answer in time";
            if json {
                control::print_json(
                    con.out,
                    &serde_json::json!({
                        "v": 1,
                        "error": { "name": "timeout", "message": message },
                    }),
                );
            } else {
                let _ = writeln!(con.err, "{}: {message}", crabitty_brand::BINARY_NAME);
            }
            exit_code::TIMED_OUT
        }
    }
}

/// A confirmation unless `yes`, as a plain `kill` asks it: refused without
/// a terminal.
pub(super) fn confirm(con: &mut Console<'_>, yes: bool, question: &str) -> Result<(), Fail> {
    if yes {
        return Ok(());
    }
    if !con.interactive {
        return Err(Fail::Ctl(CtlError::Failed(
            "refusing without confirmation (no terminal); pass -y".into(),
        )));
    }
    if (con.ask)(question) {
        Ok(())
    } else {
        Err(Fail::Ctl(CtlError::Failed("cancelled".into())))
    }
}

pub(super) fn shown(name: &str) -> String {
    sanitize(name, 69)
}

// ------------------------------------------------------------ connecting

/// A management connection to the service a command is for, and the
/// session this process runs in when that service is its own.
pub(super) struct Place {
    pub(super) port: Box<dyn Port>,
    pub(super) inside: Option<SessionId>,
}

/// Connects for a command whose target names `session` (`None`: the
/// default session, which is this process's own when it runs in one, on
/// that session's service). Fails with exit 5 before anything is sent when
/// the service does not drive sessions for programs.
fn connect(
    c: &dyn Connector,
    con: &Console<'_>,
    host: Option<&str>,
    default_session: bool,
    autostart: bool,
) -> Result<Place, Fail> {
    let inside = con
        .inside
        .as_ref()
        .filter(|_| host.is_none() && default_session);
    let endpoint: Option<PathBuf> = inside.map(|i| i.socket.clone());
    let port = c.connect(host, endpoint.as_deref(), autostart)?;
    control::need_automation(port.features())?;
    // A session variable of another life of the service names nothing.
    let inside = inside
        .filter(|i| i.epoch == port.daemon_epoch())
        .map(|i| SessionId(i.session));
    Ok(Place { port, inside })
}

/// The live sessions with their tabs and panes.
pub(super) fn tree(port: &mut dyn Port) -> Result<Vec<TreeSession>, Fail> {
    match port.control(ControlMsg::TreeRequest { dormant: false })? {
        ControlMsg::SessionTree { sessions, .. } => Ok(sessions),
        _ => Err(unexpected()),
    }
}

pub(super) fn unexpected() -> Fail {
    Fail::Ctl(CtlError::Failed(
        "unexpected answer from the session daemon".into(),
    ))
}

pub(super) fn not_found(m: String) -> Fail {
    Fail::Ctl(CtlError::NotFound(sanitize(&m, MESSAGE_MAX)))
}

/// The session `text` names (`NAME`, `=NAME`, `$ID`), else this process's
/// own, else the most recently used.
pub(super) fn pick_session<'a>(
    sessions: &'a [TreeSession],
    text: Option<&str>,
    inside: Option<SessionId>,
) -> Result<&'a TreeSession, Fail> {
    let id = match (text, inside) {
        (None, Some(i)) if sessions.iter().any(|s| s.info.id == i) => i,
        (text, _) => {
            let infos: Vec<SessionInfo> = sessions.iter().map(|s| s.info.clone()).collect();
            crabitty_core::launch::resolve_target(text, &infos, false).map_err(|e| {
                not_found(match text {
                    None => "there is no session".into(),
                    Some(_) => e.to_string(),
                })
            })?
        }
    };
    sessions
        .iter()
        .find(|s| s.info.id == id)
        .ok_or_else(|| not_found("there is no session".into()))
}

/// What a `kill` target names in a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Named {
    Session,
    Tab(TabId),
    Pane(PaneId),
}

/// The tab `sel` names in `s` (`None`: the active tab).
pub(super) fn pick_tab(s: &TreeSession, sel: Option<TabSel>) -> Result<&TreeTab, Fail> {
    let name = shown(&s.info.name);
    let found = match sel {
        None => s.tabs.iter().find(|t| t.active),
        Some(TabSel::Position(n)) => usize::try_from(n)
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| s.tabs.get(i)),
        Some(TabSel::Id(id)) => s.tabs.iter().find(|t| t.tab.0 == id),
    };
    found.ok_or_else(|| {
        not_found(match sel {
            None => format!("no active tab in session {name}"),
            Some(TabSel::Position(n)) => format!("no tab {n} in session {name}"),
            Some(TabSel::Id(id)) => format!("no tab @{id} in session {name}"),
        })
    })
}

/// What `t` names in `s`: the session, a tab, or a pane (a pane by id may
/// be a parked one).
pub(super) fn pick_named(s: &TreeSession, t: &Target) -> Result<Named, Fail> {
    let name = shown(&s.info.name);
    match (t.tab, t.pane) {
        (None, None) => Ok(Named::Session),
        (Some(sel), None) => pick_tab(s, Some(sel)).map(|x| Named::Tab(x.tab)),
        (None, Some(PaneSel::Id(id))) => s
            .tabs
            .iter()
            .flat_map(|x| x.panes.iter())
            .chain(s.parked.iter())
            .find(|p| p.pane.0 == id)
            .map(|p| Named::Pane(p.pane))
            .ok_or_else(|| not_found(format!("no pane %{id} in session {name}"))),
        (tab, Some(sel)) => {
            let tab = pick_tab(s, tab)?;
            let found = match sel {
                PaneSel::Position(n) => usize::try_from(n)
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|i| tab.panes.get(i)),
                PaneSel::Id(id) => tab.panes.iter().find(|p| p.pane.0 == id),
            };
            found.map(|p| Named::Pane(p.pane)).ok_or_else(|| {
                not_found(match sel {
                    PaneSel::Position(n) => format!("no pane {n} in that tab of session {name}"),
                    PaneSel::Id(id) => format!("no pane %{id} in that tab of session {name}"),
                })
            })
        }
    }
}

/// The focused pane of the tab `sel` names (`None`: the active tab).
pub(super) fn focused_of(s: &TreeSession, sel: Option<TabSel>) -> Result<PaneId, Fail> {
    let tab = pick_tab(s, sel)?;
    tab.panes
        .iter()
        .find(|p| p.focused)
        .or_else(|| tab.panes.first())
        .map(|p| p.pane)
        .ok_or_else(|| not_found(format!("no pane in session {}", shown(&s.info.name))))
}

// ------------------------------------------------------------ kill

fn kill(
    c: &dyn Connector,
    con: &mut Console<'_>,
    target: &Target,
    host: Option<&str>,
    yes: bool,
    json: bool,
    grace_ms: u32,
) -> Result<u8, Fail> {
    let mut place = connect(c, con, host, target.session.is_none(), false)?;
    let sessions = tree(place.port.as_mut())?;
    let by_id = super::target::session_of_id(&sessions, target)
        .transpose()
        .map_err(Fail::Ctl)?;
    let s = match by_id {
        Some(id) => pick_session(&sessions, Some(format!("${}", id.0).as_str()), None)?,
        None => pick_session(&sessions, target.session.as_deref(), place.inside)?,
    };
    let named = pick_named(s, target)?;
    let name = shown(&s.info.name);
    let question = match named {
        Named::Session => format!(
            "kill session {name} ({} panes, {} clients)? [y/N] ",
            s.info.panes, s.info.clients
        ),
        Named::Tab(t) => {
            let n = s
                .tabs
                .iter()
                .find(|x| x.tab == t)
                .map_or(0, |x| x.panes.len());
            format!("close tab @{} of session {name} ({n} panes)? [y/N] ", t.0)
        }
        Named::Pane(p) => format!("close pane %{} of session {name}? [y/N] ", p.0),
    };
    confirm(con, yes, &question)?;
    let session = s.info.id;
    let op = match named {
        Named::Session => ManageOp::CloseSession { grace_ms },
        Named::Tab(tab) => ManageOp::CloseTab { tab, grace_ms },
        Named::Pane(pane) => ManageOp::ClosePane { pane, grace_ms },
    };
    let wait = REQUEST_WAIT.max(Duration::from_millis(u64::from(grace_ms)) + GRACE_MARGIN);
    let reply = place
        .port
        .control_within(ControlMsg::ManageLayout { session, op }, wait)?;
    let ControlMsg::ManageDone {
        session,
        tab,
        pane,
        session_ended,
    } = reply
    else {
        return Err(unexpected());
    };
    if json {
        control::print_json(
            con.out,
            &kill_json(named, session, tab, pane, session_ended),
        );
    }
    Ok(exit_code::SUCCESS)
}

fn kill_json(
    named: Named,
    session: SessionId,
    tab: Option<TabId>,
    pane: Option<PaneId>,
    session_ended: bool,
) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "closed": match named {
            Named::Session => "session",
            Named::Tab(_) => "tab",
            Named::Pane(_) => "pane",
        },
        "session": session.0,
        "tab": tab.map(|t| t.0),
        "pane": pane.map(|p| p.0),
        "session_ended": session_ended,
    })
}

// ------------------------------------------------------------ kill --all

/// What a person reads about one session before `kill --all` ends it:
/// what runs in it and who is attached.
fn session_line(s: &SessionInfo, tree: Option<&TreeSession>) -> String {
    let runs = if s.tmux {
        "a tmux session (tmux keeps it; only this view of it ends)".to_owned()
    } else if let Some(t) = tree {
        let mut programs: Vec<String> = Vec::new();
        for p in t
            .tabs
            .iter()
            .flat_map(|x| x.panes.iter())
            .chain(t.parked.iter())
            .filter(|p| p.running == Some(true) && !p.program.is_empty())
        {
            let name = sanitize(&p.program, 64);
            if !name.is_empty() && !programs.contains(&name) {
                programs.push(name);
            }
        }
        match programs.len() {
            0 => "nothing runs but shells".to_owned(),
            1..=4 => format!("runs {}", programs.join(", ")),
            n => format!("runs {} and {} more", programs[..3].join(", "), n - 3),
        }
    } else if s.running {
        "a program runs in it".to_owned()
    } else {
        "nothing runs but shells".to_owned()
    };
    let who = match s.clients {
        0 => "detached".to_owned(),
        1 => "1 client attached".to_owned(),
        n => format!("{n} clients attached"),
    };
    format!("{runs}; {who}")
}

/// `kill --all`: every live session of the service, listed with what runs
/// in it and who is attached, one question, then `KillSession` for each by
/// id. The service keeps running. The session this command runs in, when
/// it is one of them, ends last: its end takes this command's terminal
/// away. A session that ended in the meantime is said so; any other
/// refusal stops the command with its exit status.
fn kill_all(
    c: &dyn Connector,
    con: &mut Console<'_>,
    host: Option<&str>,
    yes: bool,
    json: bool,
) -> Result<u8, Fail> {
    let mut port = c.connect(host, None, false)?;
    let mut sessions: Vec<SessionInfo> = port
        .list(false)?
        .into_iter()
        .filter(|s| !s.dormant)
        .collect();
    if sessions.is_empty() {
        if json {
            control::print_json(con.out, &kill_all_json(&[], &[]));
        } else {
            let _ = writeln!(con.out, "no session is running; nothing was ended");
        }
        return Ok(exit_code::SUCCESS);
    }
    // What runs in each: the overview's tree, when the service has it.
    let tree = if port.features() & features::OVERVIEW != 0 {
        tree(port.as_mut()).ok()
    } else {
        None
    };
    let own = con
        .inside
        .as_ref()
        .filter(|i| host.is_none() && i.epoch == port.daemon_epoch())
        .map(|i| SessionId(i.session));
    sessions.sort_by(|a, b| a.name.cmp(&b.name));
    if let Some(i) = sessions.iter().position(|s| Some(s.id) == own) {
        let last = sessions.remove(i);
        sessions.push(last);
    }
    let width = sessions
        .iter()
        .map(|s| shown(&s.name).chars().count())
        .max()
        .unwrap_or(0);
    let mut list = String::from("these sessions will end:\n");
    for s in &sessions {
        let t = tree
            .as_ref()
            .and_then(|t| t.iter().find(|x| x.info.id == s.id));
        let mark = if Some(s.id) == own {
            " (this command runs in it)"
        } else {
            ""
        };
        list.push_str(&format!(
            "  {:<width$}  {}{mark}\n",
            shown(&s.name),
            session_line(s, t)
        ));
    }
    // With --json the list is for the person only: standard output holds
    // the one JSON line.
    if json {
        let _ = con.err.write_all(list.as_bytes());
    } else {
        let _ = con.out.write_all(list.as_bytes());
    }
    let question = match sessions.len() {
        1 => "End this session? [y/N] ".to_owned(),
        n => format!("End all {n} sessions? [y/N] "),
    };
    confirm(con, yes, &question)?;
    let (mut ended, mut gone) = (Vec::new(), Vec::new());
    for s in &sessions {
        let reply = port.control(ControlMsg::KillSession {
            target: SessionTarget::Id(s.id),
        });
        let name = shown(&s.name);
        match reply {
            Ok(ControlMsg::Done) => {
                if !json {
                    let _ = writeln!(con.out, "ended {name}");
                }
                ended.push((s.id, name));
            }
            Ok(ControlMsg::Error {
                code: ErrorCode::NotFound,
                ..
            })
            | Err(ClientError::Daemon {
                code: ErrorCode::NotFound,
                ..
            }) => {
                if !json {
                    let _ = writeln!(con.out, "{name} had ended already");
                }
                gone.push((s.id, name));
            }
            Ok(ControlMsg::Error { code, message, .. }) => {
                return Err(Fail::Ctl(CtlError::Daemon { code, message }));
            }
            Ok(_) => return Err(unexpected()),
            Err(e) => return Err(e.into()),
        }
    }
    if json {
        control::print_json(con.out, &kill_all_json(&ended, &gone));
    }
    Ok(exit_code::SUCCESS)
}

fn kill_all_json(ended: &[(SessionId, String)], gone: &[(SessionId, String)]) -> serde_json::Value {
    let list = |v: &[(SessionId, String)]| {
        v.iter()
            .map(|(id, name)| serde_json::json!({ "id": id.0, "name": name }))
            .collect::<Vec<_>>()
    };
    serde_json::json!({
        "v": 1,
        "ended": list(ended),
        "already_ended": list(gone),
    })
}

// ------------------------------------------------------------ forget

fn forget(
    c: &dyn Connector,
    con: &mut Console<'_>,
    target: &str,
    yes: bool,
    json: bool,
) -> Result<u8, Fail> {
    // Dormant sessions outlive the service, which is started for them.
    let mut port = c.connect(None, None, true)?;
    control::need_automation(port.features())?;
    // Only dormant sessions take part: a live one of the same name is no
    // match.
    let dormant: Vec<SessionInfo> = port.list(true)?.into_iter().filter(|s| s.dormant).collect();
    let id = crabitty_core::launch::resolve_target(Some(target), &dormant, true).map_err(|e| {
        not_found(match e {
            crabitty_core::launch::TargetError::NotFound(_) => {
                format!("no dormant session {}", shown(target))
            }
            e => e.to_string(),
        })
    })?;
    let name = dormant
        .iter()
        .find(|s| s.id == id)
        .map(|s| shown(&s.name))
        .unwrap_or_default();
    confirm(
        con,
        yes,
        &format!("forget dormant session {name} for good? [y/N] "),
    )?;
    let reply = port.control(ControlMsg::ForgetDormant {
        target: SessionTarget::Id(id),
    })?;
    let ControlMsg::ForgetDone { session, name } = reply else {
        return Err(unexpected());
    };
    if json {
        control::print_json(con.out, &forget_json(session, &name));
    }
    Ok(exit_code::SUCCESS)
}

fn forget_json(session: SessionId, name: &str) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "forgot": { "id": session.0, "name": shown(name) },
    })
}

// ------------------------------------------------------------ new

/// What a new pane runs: `-c DIR` (made absolute against this process's
/// folder for the local service) and the program after `--`.
fn launch_of(
    con: &Console<'_>,
    cwd: Option<&PathBuf>,
    command: &[OsString],
    local: bool,
    profile: Option<String>,
) -> Result<Launch, Fail> {
    let cwd = match cwd {
        Some(d) if local && d.is_relative() => Some(
            con.cwd
                .as_deref()
                .map_or_else(|| d.clone(), |base| base.join(d)),
        ),
        other => other.cloned(),
    };
    let cwd = match cwd {
        None => None,
        Some(d) => Some(
            d.into_os_string()
                .into_string()
                .map_err(|_| Fail::Ctl(CtlError::Usage("-c: the folder is not UTF-8".into())))?,
        ),
    };
    let argv = (!command.is_empty()).then(|| {
        // The launcher checked that every word is UTF-8.
        command
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    });
    Ok(Launch { profile, cwd, argv })
}

/// `new -d` with `--json`, `--size` or `--on-exit`.
fn new_session(c: &dyn Connector, con: &mut Console<'_>, n: &NewSession) -> Result<u8, Fail> {
    let launch = launch_of(
        con,
        n.cwd.as_ref(),
        &n.command,
        n.host.is_none(),
        n.profile.clone(),
    )?;
    let mut port = c.connect(n.host.as_deref(), None, true)?;
    control::need_automation(port.features())?;
    let reply = port.control(ControlMsg::NewSession2 {
        name: n.name.clone(),
        launch,
        size: n.size.map(|(cols, rows)| Area { cols, rows }),
        on_exit: n.on_exit,
    })?;
    let ControlMsg::Created2 {
        session,
        name,
        tab,
        pane,
    } = reply
    else {
        return Err(unexpected());
    };
    if n.json {
        control::print_json(con.out, &new_json(session, &name, tab, pane));
    }
    Ok(exit_code::SUCCESS)
}

fn new_json(session: SessionId, name: &str, tab: TabId, pane: PaneId) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "session": { "id": session.0, "name": shown(name) },
        "tab": tab.0,
        "pane": pane.0,
    })
}

// ------------------------------------------------------------ new-tab, split

fn made_json(session: SessionId, tab: TabId, pane: PaneId) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "session": session.0,
        "tab": tab.0,
        "pane": pane.0,
    })
}

/// Sends a layout change and prints what it made.
fn made(
    con: &mut Console<'_>,
    port: &mut dyn Port,
    session: SessionId,
    op: ManageOp,
    json: bool,
) -> Result<u8, Fail> {
    let reply = port.control(ControlMsg::ManageLayout { session, op })?;
    let ControlMsg::ManageDone {
        session,
        tab: Some(tab),
        pane: Some(pane),
        ..
    } = reply
    else {
        return Err(unexpected());
    };
    if json {
        control::print_json(con.out, &made_json(session, tab, pane));
    }
    Ok(exit_code::SUCCESS)
}

fn new_tab(c: &dyn Connector, con: &mut Console<'_>, a: &NewTabArgs) -> Result<u8, Fail> {
    let launch = launch_of(con, a.cwd.as_ref(), &a.command, true, None)?;
    let mut place = connect(c, con, None, a.target.is_none(), false)?;
    let sessions = tree(place.port.as_mut())?;
    let session = pick_session(&sessions, a.target.as_deref(), place.inside)?
        .info
        .id;
    let op = ManageOp::NewTab {
        launch,
        title: a.title.clone(),
        select: !a.detached,
    };
    made(con, place.port.as_mut(), session, op, a.json)
}

fn split(c: &dyn Connector, con: &mut Console<'_>, a: &SplitArgs) -> Result<u8, Fail> {
    let launch = launch_of(con, a.cwd.as_ref(), &a.command, true, None)?;
    let default = a.target.as_ref().is_none_or(|t| t.session.is_none());
    let mut place = connect(c, con, None, default, false)?;
    let sessions = tree(place.port.as_mut())?;
    // Without a target: the pane this runs in, on its own service.
    let here = place
        .inside
        .and(control::pane_from_env())
        .map(PaneId)
        .filter(|_| a.target.is_none());
    let (session, pane) = match (&a.target, here) {
        (None, Some(p)) => {
            let s = sessions
                .iter()
                .find(|s| {
                    s.tabs
                        .iter()
                        .flat_map(|t| t.panes.iter())
                        .any(|x| x.pane == p)
                })
                .ok_or_else(|| not_found(format!("no pane %{} to split", p.0)))?;
            (s.info.id, p)
        }
        (None, None) => {
            let s = pick_session(&sessions, None, place.inside)?;
            (s.info.id, focused_of(s, None)?)
        }
        (Some(t), _) => {
            let by_id = super::target::session_of_id(&sessions, t)
                .transpose()
                .map_err(Fail::Ctl)?;
            let s = match by_id {
                Some(id) => pick_session(&sessions, Some(format!("${}", id.0).as_str()), None)?,
                None => pick_session(&sessions, t.session.as_deref(), place.inside)?,
            };
            let pane = match pick_named(s, t)? {
                Named::Pane(p) => p,
                Named::Session => focused_of(s, None)?,
                Named::Tab(tab) => focused_of(s, Some(TabSel::Id(tab.0)))?,
            };
            (s.info.id, pane)
        }
    };
    let op = ManageOp::Split {
        pane,
        axis: if a.beside {
            SplitAxis::Beside
        } else {
            SplitAxis::Below
        },
        launch,
        select: !a.detached,
    };
    made(con, place.port.as_mut(), session, op, a.json)
}

#[cfg(test)]
mod tests;
