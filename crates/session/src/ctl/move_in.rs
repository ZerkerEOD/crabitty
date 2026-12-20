//! The commands that move tabs and panes between the sessions of one
//! daemon: `join` (every tab of a session), `move-tab` (one tab),
//! `move-pane` (one pane, alias `join-pane`) and `detach-pane` (a pane
//! becomes a session of its own); and those that move a pane inside its
//! session: `move-pane --new-tab` (alias `break-pane`: a tab of its own),
//! `move-pane` with a target in the pane's own session (into that tab)
//! and `swap-pane` (it changes places with a neighbour). Nothing ends on
//! the way: the panes keep their programs, their ids and their
//! scrollback.
//!
//! The moves between sessions go to the session daemon on a management
//! connection as `MoveIn` with `MoveInto::Session` (and `BreakPane` for
//! `detach-pane`), feature `MOVE_IN`, each answered `MovedIn` with the
//! same call number; a pane that arrives as a tab of its own
//! (`MoveWhat::PaneAsTab`) needs `PANE_MOVES` as well. The moves inside a
//! session go as `ManageLayout` (`PaneToTab`, `JoinPane`, `SwapPane`),
//! features `AUTOMATION` and `PANE_MOVES`, answered `ManageDone`. A daemon
//! without the feature fails them with exit 5 and one sentence before
//! anything is sent. Who may move what is the daemon's to decide; its
//! refusal keeps its exit status (forbidden 7, no such session 3, an
//! invalid move 2, not supported 5).
//!
//! Targets are resolved here against the overview's tree of the live
//! sessions, as `kill` and `split` resolve theirs (`manage.rs`). A part
//! left out (`join` without `-t`, `-s :2`, `detach-pane` without `-t`) is
//! the session or pane this command runs in, never the most recently used
//! one: a move to a guessed session would be hard to notice.
//!
//! When the daemon answers that a move needs the person's word
//! (`NeedsConfirm`), its sentence is asked on the terminal and the same
//! move is sent again, confirmed; without a terminal it is refused unless
//! `-y` was given, which confirms from the start.
//!
//! `--json`: `move-schema.json` (`join`, `move-tab`, `move-pane`, inside a
//! session too), `detach-pane-schema.json` and `swap-pane-schema.json`; a
//! failure is the object of `error-schema.json` with the same exit status.

use std::time::{Duration, Instant};

use crabitty_core::launch::control::{TabSel, Target, needs_own_session};
use crabitty_core::launch::{
    DetachPaneArgs, JoinArgs, MovePaneArgs, MoveTabArgs, SessionCommand, SwapPaneArgs, exit_code,
};
use crabitty_session_proto::automation::{ManageOp, SplitAxis};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::Axis;
use crabitty_session_proto::move_in::{MoveInto, MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::{ControlMsg, ErrorCode};
use crabitty_session_proto::overview::TreeSession;
use crabitty_session_proto::text::{MESSAGE_MAX, sanitize};

use super::control::{self, CtlError};
use super::manage::{
    Fail, Named, Place, focused_of, not_found, pick_named, pick_session, pick_tab, report, shown,
    tree, unexpected,
};
use super::port::{Connector, Port};
use super::run::Console;

/// The JSON Schema of the `--json` answer of `join`, `move-tab` and
/// `move-pane`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const MOVE_SCHEMA: &str = include_str!("move-schema.json");
/// The JSON Schema of the `--json` answer of `detach-pane`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const DETACH_PANE_SCHEMA: &str = include_str!("detach-pane-schema.json");
/// The JSON Schema of the `--json` answer of `swap-pane`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SWAP_PANE_SCHEMA: &str = include_str!("swap-pane-schema.json");

/// How long an answer is waited for.
const ANSWER_WAIT: Duration = Duration::from_secs(60);

/// Runs `cmd` (one of the commands of this module); the exit status.
pub(crate) fn run(cmd: &SessionCommand, c: &dyn Connector, con: &mut Console<'_>) -> u8 {
    run_here(cmd, c, con, control::pane_from_env())
}

/// [`run`], with the pane this command runs in given (`<P>_PANE` of the
/// process; the tests give their own).
pub(super) fn run_here(
    cmd: &SessionCommand,
    c: &dyn Connector,
    con: &mut Console<'_>,
    here_pane: Option<u64>,
) -> u8 {
    let json = match cmd {
        SessionCommand::Join(a) => a.json,
        SessionCommand::MoveTab(a) => a.json,
        SessionCommand::MovePane(a) => a.json,
        SessionCommand::SwapPane(a) => a.json,
        SessionCommand::DetachPane(a) => a.json,
        _ => false,
    };
    let r = match cmd {
        SessionCommand::Join(a) => join(c, con, a),
        SessionCommand::MoveTab(a) => move_tab(c, con, a),
        SessionCommand::MovePane(a) => move_pane(c, con, a),
        SessionCommand::SwapPane(a) => swap_pane(c, con, a, here_pane),
        SessionCommand::DetachPane(a) => detach_pane(c, con, a, here_pane),
        _ => Err(Fail::Ctl(CtlError::Usage(
            "not a command that moves tabs or panes".into(),
        ))),
    };
    report(con, json, r)
}

/// The sentence for a daemon without moves (exit 5).
pub(crate) fn older(host: Option<&str>) -> String {
    let on = host.map_or_else(|| "this computer".to_owned(), |h| sanitize(h, 255));
    format!(
        "The daemon on {on} is older and cannot move tabs between sessions; restart it to update."
    )
}

/// The sentence for a daemon without pane moves (exit 5): it cannot make
/// a pane a tab, move it into another tab or swap it, inside a session or
/// into another one.
pub(crate) fn older_for_pane_moves(host: Option<&str>) -> String {
    let bin = crabitty_brand::BINARY_NAME;
    match host {
        None => format!(
            "The session daemon on this computer is older and cannot move panes into tabs or swap \
             them; run {bin} sessiond --upgrade to update it."
        ),
        Some(h) => format!(
            "The session daemon on {} is older and cannot move panes into tabs or swap them; run \
             {bin} sessiond --upgrade on that computer to update it.",
            sanitize(h, 255)
        ),
    }
}

/// Fails with exit 5 and [`older_for_pane_moves`]'s sentence when the
/// daemon behind `port` did not negotiate the pane moves (and, for the
/// requests of programs that drive sessions, `AUTOMATION`).
fn need_pane_moves(port: &dyn Port, host: Option<&str>, also: u64) -> Result<(), Fail> {
    let need = features::PANE_MOVES | also;
    if port.features() & need == need {
        return Ok(());
    }
    Err(Fail::Ctl(CtlError::Daemon {
        code: ErrorCode::Unsupported,
        message: older_for_pane_moves(host),
    }))
}

// ------------------------------------------------------------ connecting

/// A management connection to the daemon a move is for: this pane's own
/// daemon when the move leaves a part to the session this runs in
/// (`own`), else the user's or the host's. Fails with exit 5 and
/// [`older`]'s sentence before anything is sent when the daemon cannot
/// move between sessions and `between` asks for that (a move whose kind
/// is known only after the targets are resolved checks later).
fn connect(
    c: &dyn Connector,
    con: &Console<'_>,
    host: Option<&str>,
    own: bool,
    between: bool,
) -> Result<Place, Fail> {
    let inside = con.inside.as_ref().filter(|_| host.is_none() && own);
    let endpoint = inside.map(|i| i.socket.clone());
    let port = c.connect(host, endpoint.as_deref(), false)?;
    if between && port.features() & features::MOVE_IN == 0 {
        return Err(Fail::Ctl(CtlError::Daemon {
            code: ErrorCode::Unsupported,
            message: older(host),
        }));
    }
    // A session variable of another life of the daemon names nothing.
    let inside = con
        .inside
        .as_ref()
        .filter(|i| host.is_none() && i.epoch == port.daemon_epoch())
        .map(|i| SessionId(i.session));
    Ok(Place { port, inside })
}

/// The session this command runs in, among `sessions`; a usage error that
/// says to name it with `flag` when it runs in none of them.
fn here<'a>(
    sessions: &'a [TreeSession],
    inside: Option<SessionId>,
    cmd: &str,
    flag: &str,
) -> Result<&'a TreeSession, Fail> {
    inside
        .and_then(|i| sessions.iter().find(|s| s.info.id == i))
        .ok_or_else(|| {
            Fail::Ctl(CtlError::Usage(format!(
                "{cmd}: name it with {flag}: this command does not run in a session's pane"
            )))
        })
}

/// The session `t` is in and what it names there: a tab or pane id alone
/// in whichever session has it, a written session by its name, else the
/// session this command runs in.
fn resolve<'a>(
    sessions: &'a [TreeSession],
    t: &Target,
    inside: Option<SessionId>,
    cmd: &str,
    flag: &str,
) -> Result<(&'a TreeSession, Named), Fail> {
    let by_id = super::target::session_of_id(sessions, t)
        .transpose()
        .map_err(Fail::Ctl)?;
    let s = match (by_id, &t.session) {
        (Some(id), _) => pick_session(sessions, Some(format!("${}", id.0).as_str()), None)?,
        (None, Some(name)) => pick_session(sessions, Some(name.as_str()), None)?,
        (None, None) => here(sessions, inside, cmd, flag)?,
    };
    Ok((s, pick_named(s, t)?))
}

// ------------------------------------------------------------ asking

/// What a done move says.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Moved {
    session: SessionId,
    name: String,
    tabs: Vec<TabId>,
    panes: Vec<PaneId>,
    source_ended: bool,
}

/// Sends `m` (its call number is `call`) and waits for its `MovedIn`.
/// Other messages are not for it and are passed over; `Error` and `Bye`
/// end the wait with their failure.
fn exchange(port: &mut dyn Port, m: ControlMsg, call: u32) -> Result<MoveOutcome, Fail> {
    port.send(m)?;
    let deadline = Instant::now() + ANSWER_WAIT;
    loop {
        match port.next(deadline)? {
            None => return Err(Fail::TimedOut),
            Some(ControlMsg::MovedIn { call: c, outcome }) if c == call => return Ok(outcome),
            Some(ControlMsg::Error { code, message, .. }) => {
                return Err(Fail::Ctl(CtlError::Daemon { code, message }));
            }
            Some(ControlMsg::Bye { reason }) => return Err(Fail::Ctl(CtlError::Closed(reason))),
            Some(_) => {}
        }
    }
}

/// A refusal of the daemon, with its code's exit status.
fn refused(code: ErrorCode, text: &str) -> Fail {
    Fail::Ctl(CtlError::Daemon {
        code,
        message: sanitize(text, MESSAGE_MAX),
    })
}

/// Sends the move and carries it through the daemon's question: `-y`
/// confirms from the start; otherwise the question is asked on a terminal
/// (yes sends the move again, confirmed) and refused without one.
fn move_in(
    port: &mut dyn Port,
    con: &mut Console<'_>,
    into: MoveInto,
    what: MoveWhat,
    yes: bool,
) -> Result<Moved, Fail> {
    let mut confirmed = yes;
    let mut call = 1;
    loop {
        let m = ControlMsg::MoveIn {
            call,
            into,
            what,
            select: true,
            confirmed,
        };
        match exchange(port, m, call)? {
            MoveOutcome::Done {
                session,
                name,
                tabs,
                panes,
                source_ended,
            } => {
                return Ok(Moved {
                    session,
                    name,
                    tabs,
                    panes,
                    source_ended,
                });
            }
            MoveOutcome::Refused { code, text } => return Err(refused(code, &text)),
            // Asked again after the word was given: the daemon wants
            // something this command cannot give.
            MoveOutcome::NeedsConfirm(text) if confirmed => {
                return Err(Fail::Ctl(CtlError::Failed(sanitize(&text, MESSAGE_MAX))));
            }
            MoveOutcome::NeedsConfirm(text) => {
                let text = sanitize(&text, MESSAGE_MAX);
                if !con.interactive {
                    return Err(Fail::Ctl(CtlError::Failed(format!(
                        "{text} (refusing without confirmation: no terminal; pass -y)"
                    ))));
                }
                if !(con.ask)(&format!("{text} Go ahead? [y/N] ")) {
                    return Err(Fail::Ctl(CtlError::Failed("cancelled".into())));
                }
                confirmed = true;
                call += 1;
            }
        }
    }
}

/// Prints a done move: one JSON line with `--json`, else nothing (as
/// `new-tab` and `split` print nothing).
fn print_moved(con: &mut Console<'_>, json: bool, what: &str, m: &Moved) {
    if json {
        control::print_json(con.out, &move_json(what, m));
    }
}

fn move_json(what: &str, m: &Moved) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "moved": what,
        "session": { "id": m.session.0, "name": shown(&m.name) },
        "tabs": m.tabs.iter().map(|t| t.0).collect::<Vec<_>>(),
        "panes": m.panes.iter().map(|p| p.0).collect::<Vec<_>>(),
        "source_ended": m.source_ended,
    })
}

/// A move whose source is already in the target session.
fn same(cmd: &str, what: &str, s: &TreeSession) -> Fail {
    Fail::Ctl(CtlError::Usage(format!(
        "{cmd}: {what} is already in session {}",
        shown(&s.info.name)
    )))
}

// ------------------------------------------------------------ the commands

fn join(c: &dyn Connector, con: &mut Console<'_>, a: &JoinArgs) -> Result<u8, Fail> {
    let mut place = connect(c, con, a.host.as_deref(), a.target.is_none(), true)?;
    let sessions = tree(place.port.as_mut())?;
    let src = pick_session(&sessions, Some(a.source.as_str()), None)?;
    let dst = match &a.target {
        Some(t) => pick_session(&sessions, Some(t.as_str()), None)?,
        None => here(&sessions, place.inside, "join", "-t DST")?,
    };
    if src.info.id == dst.info.id {
        return Err(same("join", "SRC", dst));
    }
    let m = move_in(
        place.port.as_mut(),
        con,
        MoveInto::Session(dst.info.id),
        MoveWhat::Session(src.info.id),
        a.yes,
    )?;
    print_moved(con, a.json, "session", &m);
    Ok(exit_code::SUCCESS)
}

fn move_tab(c: &dyn Connector, con: &mut Console<'_>, a: &MoveTabArgs) -> Result<u8, Fail> {
    let mut place = connect(
        c,
        con,
        a.host.as_deref(),
        needs_own_session(&a.source),
        true,
    )?;
    let sessions = tree(place.port.as_mut())?;
    let (src, named) = resolve(
        &sessions,
        &a.source,
        place.inside,
        "move-tab",
        "-s SESSION:N",
    )?;
    let tab = match named {
        // A session alone: its active tab.
        Named::Session => pick_tab(src, None)?.tab,
        Named::Tab(t) => t,
        Named::Pane(_) => {
            return Err(Fail::Ctl(CtlError::Usage(
                "move-tab -s names a tab; move a pane with move-pane".into(),
            )));
        }
    };
    let dst = pick_session(&sessions, Some(a.target.as_str()), None)?;
    if src.info.id == dst.info.id {
        return Err(same("move-tab", "the tab", dst));
    }
    let m = move_in(
        place.port.as_mut(),
        con,
        MoveInto::Session(dst.info.id),
        MoveWhat::Tab {
            session: src.info.id,
            tab,
        },
        a.yes,
    )?;
    print_moved(con, a.json, "tab", &m);
    Ok(exit_code::SUCCESS)
}

fn move_pane(c: &dyn Connector, con: &mut Console<'_>, a: &MovePaneArgs) -> Result<u8, Fail> {
    let host = a.host.as_deref();
    let own = needs_own_session(&a.source) || a.target.as_ref().is_some_and(needs_own_session);
    // Inside a session or between two: known once the targets are
    // resolved, so the features are checked then; a daemon that can do
    // neither, and one that cannot make a tab of a pane, are told before
    // anything is sent.
    let mut place = connect(c, con, host, own, false)?;
    let f = place.port.features();
    if a.new_tab {
        need_pane_moves(place.port.as_ref(), host, 0)?;
    } else if f & (features::MOVE_IN | features::PANE_MOVES) == 0 {
        return Err(Fail::Ctl(CtlError::Daemon {
            code: ErrorCode::Unsupported,
            message: older(host),
        }));
    }
    let sessions = tree(place.port.as_mut())?;
    let (src, named) = resolve(
        &sessions,
        &a.source,
        place.inside,
        "move-pane",
        "-s SESSION:%ID",
    )?;
    let Named::Pane(pane) = named else {
        return Err(Fail::Ctl(CtlError::Usage(
            "move-pane -s names a pane: %ID, SESSION:%ID or SESSION:TAB.PANE".into(),
        )));
    };
    if a.new_tab {
        // The pane's own session, or the session -t names.
        let dst = match &a.target {
            None => src,
            Some(t) => resolve(&sessions, t, place.inside, "move-pane", "-t SESSION")?.0,
        };
        if dst.info.id == src.info.id {
            need_pane_moves(place.port.as_ref(), host, features::AUTOMATION)?;
            let m = manage_move(place.port.as_mut(), src, pane, ManageOp::PaneToTab { pane })?;
            print_moved(con, a.json, "pane", &m);
            return Ok(exit_code::SUCCESS);
        }
        need_pane_moves(place.port.as_ref(), host, features::MOVE_IN)?;
        let m = move_in(
            place.port.as_mut(),
            con,
            MoveInto::Session(dst.info.id),
            MoveWhat::PaneAsTab {
                session: src.info.id,
                pane,
            },
            a.yes,
        )?;
        print_moved(con, a.json, "pane", &m);
        return Ok(exit_code::SUCCESS);
    }
    let Some(target) = &a.target else {
        return Err(Fail::Ctl(CtlError::Usage(
            "move-pane needs -t DST (the session it goes to), or --new-tab".into(),
        )));
    };
    let (dst, beside) = resolve(&sessions, target, place.inside, "move-pane", "-t DST")?;
    if src.info.id == dst.info.id {
        // Into another tab of its own session: a pane or a tab must be
        // named, the session alone says nothing about where.
        let (tab, beside) = match beside {
            Named::Session => {
                return Err(Fail::Ctl(CtlError::Usage(format!(
                    "move-pane: -t names only session {}, which the pane is in already: name a \
                     pane of it (%ID or SESSION:TAB.PANE) or a tab of it (@ID or SESSION:N) to \
                     move the pane into that tab, or use --new-tab to make it a tab of its own",
                    shown(&dst.info.name)
                ))));
            }
            Named::Tab(t) => (t, None),
            Named::Pane(p) => {
                let tab = dst
                    .tabs
                    .iter()
                    .find(|t| t.panes.iter().any(|x| x.pane == p))
                    .map(|t| t.tab)
                    .ok_or_else(|| {
                        Fail::Ctl(CtlError::Usage(format!(
                            "move-pane: pane %{} is parked; name a pane that is shown in a tab, \
                             or the tab",
                            p.0
                        )))
                    })?;
                (tab, Some(p))
            }
        };
        need_pane_moves(place.port.as_ref(), host, features::AUTOMATION)?;
        let op = ManageOp::JoinPane {
            pane,
            tab,
            beside,
            axis: a.axis.map(|x| match x {
                Axis::Horizontal => SplitAxis::Beside,
                Axis::Vertical => SplitAxis::Below,
            }),
        };
        let m = manage_move(place.port.as_mut(), src, pane, op)?;
        print_moved(con, a.json, "pane", &m);
        return Ok(exit_code::SUCCESS);
    }
    if place.port.features() & features::MOVE_IN == 0 {
        return Err(Fail::Ctl(CtlError::Daemon {
            code: ErrorCode::Unsupported,
            message: older(host),
        }));
    }
    let beside = match beside {
        // A session alone: beside its focused pane, as the daemon picks it.
        Named::Session => None,
        Named::Tab(t) => Some(focused_of(dst, Some(TabSel::Id(t.0)))?),
        Named::Pane(p) => Some(p),
    };
    let m = move_in(
        place.port.as_mut(),
        con,
        MoveInto::Session(dst.info.id),
        MoveWhat::Pane {
            session: src.info.id,
            pane,
            beside,
            axis: a.axis,
        },
        a.yes,
    )?;
    print_moved(con, a.json, "pane", &m);
    Ok(exit_code::SUCCESS)
}

/// A pane move inside session `s` (`ManageLayout`), answered `ManageDone`
/// with the tab the pane is in afterwards; as a done move of `pane`.
fn manage_move(
    port: &mut dyn Port,
    s: &TreeSession,
    pane: PaneId,
    op: ManageOp,
) -> Result<Moved, Fail> {
    let reply = port.control(ControlMsg::ManageLayout {
        session: s.info.id,
        op,
    })?;
    let ControlMsg::ManageDone {
        session,
        tab,
        session_ended,
        ..
    } = reply
    else {
        return Err(unexpected());
    };
    Ok(Moved {
        session,
        name: s.info.name.clone(),
        tabs: tab.into_iter().collect(),
        panes: vec![pane],
        source_ended: session_ended,
    })
}

fn swap_pane(
    c: &dyn Connector,
    con: &mut Console<'_>,
    a: &SwapPaneArgs,
    here_pane: Option<u64>,
) -> Result<u8, Fail> {
    let host = a.host.as_deref();
    let own = a.pane.as_ref().is_none_or(needs_own_session);
    let mut place = connect(c, con, host, own, false)?;
    need_pane_moves(place.port.as_ref(), host, features::AUTOMATION)?;
    let sessions = tree(place.port.as_mut())?;
    let (s, pane) = match &a.pane {
        Some(t) => match resolve(&sessions, t, place.inside, "swap-pane", "-s SESSION:%ID")? {
            (s, Named::Pane(p)) => (s, p),
            _ => {
                return Err(Fail::Ctl(CtlError::Usage(
                    "swap-pane -s names a pane: %ID, SESSION:%ID or SESSION:TAB.PANE".into(),
                )));
            }
        },
        // The pane this runs in, when it is shown in this pane's session.
        None => {
            let s = here(&sessions, place.inside, "swap-pane", "-s %ID")?;
            let p = here_pane
                .map(PaneId)
                .filter(|p| {
                    s.tabs
                        .iter()
                        .flat_map(|t| t.panes.iter())
                        .any(|x| x.pane == *p)
                })
                .ok_or_else(|| {
                    not_found(format!(
                        "the pane this command runs in is not shown in session {}; name it with \
                         -s %ID",
                        shown(&s.info.name)
                    ))
                })?;
            (s, p)
        }
    };
    let reply = place.port.control(ControlMsg::ManageLayout {
        session: s.info.id,
        op: ManageOp::SwapPane { pane, dir: a.dir },
    })?;
    let ControlMsg::ManageDone {
        session,
        tab: Some(tab),
        ..
    } = reply
    else {
        return Err(unexpected());
    };
    if a.json {
        control::print_json(con.out, &swapped_json(session, tab, pane));
    }
    Ok(exit_code::SUCCESS)
}

fn swapped_json(session: SessionId, tab: TabId, pane: PaneId) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "session": session.0,
        "tab": tab.0,
        "pane": pane.0,
    })
}

fn detach_pane(
    c: &dyn Connector,
    con: &mut Console<'_>,
    a: &DetachPaneArgs,
    here_pane: Option<u64>,
) -> Result<u8, Fail> {
    let own = a.pane.as_ref().is_none_or(needs_own_session);
    let mut place = connect(c, con, a.host.as_deref(), own, true)?;
    let sessions = tree(place.port.as_mut())?;
    let pane = match &a.pane {
        Some(t) => match resolve(&sessions, t, place.inside, "detach-pane", "-t SESSION:%ID")? {
            (_, Named::Pane(p)) => p,
            _ => {
                return Err(Fail::Ctl(CtlError::Usage(
                    "detach-pane -t names a pane: %ID, SESSION:%ID or SESSION:TAB.PANE".into(),
                )));
            }
        },
        // The pane this runs in, when it is a pane of this pane's session.
        None => {
            let s = here(&sessions, place.inside, "detach-pane", "-t %ID")?;
            here_pane
                .map(PaneId)
                .filter(|p| {
                    s.tabs
                        .iter()
                        .flat_map(|t| t.panes.iter())
                        .chain(s.parked.iter())
                        .any(|x| x.pane == *p)
                })
                .ok_or_else(|| {
                    not_found(format!(
                        "the pane this command runs in is not in session {}; name it with -t %ID",
                        shown(&s.info.name)
                    ))
                })?
        }
    };
    let call = 1;
    let m = ControlMsg::BreakPane {
        call,
        pane,
        name: a.name.clone(),
        free_name: false,
    };
    let (session, name, tab) = match exchange(place.port.as_mut(), m, call)? {
        MoveOutcome::Done {
            session,
            name,
            tabs,
            ..
        } => (session, name, tabs.first().copied().ok_or_else(unexpected)?),
        MoveOutcome::Refused { code, text } => return Err(refused(code, &text)),
        // A break carries no word of the person's: the daemon's question
        // cannot be answered here.
        MoveOutcome::NeedsConfirm(text) => {
            return Err(Fail::Ctl(CtlError::Failed(sanitize(&text, MESSAGE_MAX))));
        }
    };
    if a.json {
        control::print_json(con.out, &detached_json(session, &name, tab, pane));
    } else {
        let _ = writeln!(con.out, "{}", shown(&name));
    }
    Ok(exit_code::SUCCESS)
}

fn detached_json(session: SessionId, name: &str, tab: TabId, pane: PaneId) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "session": { "id": session.0, "name": shown(name) },
        "tab": tab.0,
        "pane": pane.0,
    })
}

#[cfg(test)]
mod tests;
