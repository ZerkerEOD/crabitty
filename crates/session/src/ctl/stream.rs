//! `stream --json -t TARGET [-t TARGET...] [--styled] [--history N]
//! [--interval MS]`: the screens of panes as they change, one JSON line
//! each (`stream-schema.json`), through the service's screen stream
//! (`ScreenWatch`, feature `AUTOMATION`), until every pane is gone or the
//! command is ended. A service without the feature fails it with exit 5
//! before anything is sent (`control::need_automation`).
//!
//! One process and one connection, whatever the number of panes. The
//! targets are `send`'s and may name panes of several sessions; they are
//! resolved in one tree of the sessions (`TreeRequest`), by the walk of
//! `target.rs`, and a target that names no pane ends the command with exit
//! 3 before anything is watched.
//!
//! Each frame is acknowledged once its line was written: a reader that
//! stops reading holds the acknowledgements back, and the service then
//! sends the newest screen when it can, never the ones in between.
//!
//! Lines: `{"v":1,"kind":"screen",...}` (the keys of a screen as `capture
//! --json` prints them, `screen.rs`), `{"v":1,"kind":"exited",...}` when a
//! pane's program ended, and `{"v":1,"kind":"gone","reason":...}` when no
//! more comes of a pane. The command ends with status 0 once every pane is
//! gone or on Ctrl+C; when the service goes away or refuses, with the
//! usual status and the error object.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crabitty_core::launch::StreamArgs;
use crabitty_core::launch::control::{PaneSel, TabSel, Target};
use crabitty_core::launch::exit_code;
use crabitty_session_proto::automation::{ScreenEnd, WatchTarget};
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_proto::overview::TreeSession;
use crabitty_session_proto::text::{MESSAGE_MAX, sanitize};

use super::control::{self, CtlError};
use super::port::{Connector, Port};
use super::run::Console;
use super::screen;
use super::target::{SessionSel, resolve_session};

/// The JSON Schema of each line.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("stream-schema.json");

/// The one watch this command makes.
const WATCH: u32 = 1;

/// Ctrl+C sets it; registered once in a process.
fn interrupt_flag() -> &'static std::sync::Arc<AtomicBool> {
    static FLAG: std::sync::OnceLock<std::sync::Arc<AtomicBool>> = std::sync::OnceLock::new();
    FLAG.get_or_init(|| {
        let f = std::sync::Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        {
            use signal_hook::consts::signal::SIGINT;
            // A second Ctrl+C ends the process as usual.
            let _ = signal_hook::flag::register_conditional_default(SIGINT, f.clone());
            let _ = signal_hook::flag::register(SIGINT, f.clone());
        }
        f
    })
}

/// Runs `stream`; the exit status.
pub(crate) fn run(a: &StreamArgs, c: &dyn Connector, con: &mut Console<'_>) -> u8 {
    go(a, c, con, interrupt_flag())
}

/// `stream` until every pane is gone, `stop` is set, or a failure; the
/// exit status.
pub(crate) fn go(
    a: &StreamArgs,
    c: &dyn Connector,
    con: &mut Console<'_>,
    stop: &AtomicBool,
) -> u8 {
    match stream(a, c, con, stop) {
        Ok(code) => code,
        Err(e) => control::fail(con, true, &e),
    }
}

/// The pane `t` names in the sessions of `tree`. `inside`: the session and
/// pane this process runs in, which a target without a session names.
fn resolve(
    tree: &[TreeSession],
    t: &Target,
    inside: Option<(SessionId, Option<PaneId>)>,
) -> Result<(SessionId, PaneId), CtlError> {
    let infos: Vec<_> = tree.iter().map(|s| s.info.clone()).collect();
    // An id alone names its pane or tab in whichever session has it.
    let by_id = super::target::session_of_id(tree, t).transpose()?;
    let sid = match (by_id, &t.session, inside) {
        (Some(sid), _, _) => sid,
        (None, None, Some((sid, _))) => sid,
        (None, session, _) => {
            let sel = session.as_ref().map(|text| {
                SessionSel::parse(text).unwrap_or_else(|| SessionSel::Prefix(text.clone()))
            });
            resolve_session(sel.as_ref(), &infos, false).map_err(|e| {
                CtlError::NotFound(match session {
                    None => "there is no session".into(),
                    Some(_) => sanitize(&e.to_string(), MESSAGE_MAX),
                })
            })?
        }
    };
    let s = tree
        .iter()
        .find(|s| s.info.id == sid)
        .ok_or_else(|| CtlError::NotFound("that session is gone".into()))?;
    let name = sanitize(&s.info.name, 69);
    let gone = |what: String| CtlError::NotFound(format!("no {what} in session {name}"));
    // The pane this process runs in, for a target that names no session,
    // tab or pane.
    if t.session.is_none()
        && t.tab.is_none()
        && t.pane.is_none()
        && let Some((_, Some(p))) = inside
    {
        let all = s
            .tabs
            .iter()
            .flat_map(|t| &t.panes)
            .chain(&s.parked)
            .any(|x| x.pane == p);
        return if all {
            Ok((sid, p))
        } else {
            Err(gone(format!("pane %{}", p.0)))
        };
    }
    // A pane id alone names any pane of the session, a parked one too.
    if let (None, Some(PaneSel::Id(id))) = (t.tab, t.pane) {
        let all = s
            .tabs
            .iter()
            .flat_map(|t| &t.panes)
            .chain(&s.parked)
            .any(|x| x.pane.0 == id);
        return if all {
            Ok((sid, PaneId(id)))
        } else {
            Err(gone(format!("pane %{id}")))
        };
    }
    let tab = match t.tab {
        None => s
            .tabs
            .iter()
            .find(|x| x.active)
            .ok_or_else(|| gone("active tab".into()))?,
        Some(TabSel::Position(n)) => s
            .tabs
            .get(usize::try_from(n).unwrap_or(usize::MAX).saturating_sub(1))
            .ok_or_else(|| gone(format!("tab {n}")))?,
        Some(TabSel::Id(id)) => s
            .tabs
            .iter()
            .find(|x| x.tab.0 == id)
            .ok_or_else(|| gone(format!("tab @{id}")))?,
    };
    // The tree lists a tab's panes in the order of `target::walk`.
    let pane = match t.pane {
        None => tab.panes.iter().find(|p| p.focused).map(|p| p.pane),
        Some(PaneSel::Position(n)) => usize::try_from(n)
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| tab.panes.get(i))
            .map(|p| p.pane),
        Some(PaneSel::Id(id)) => tab.panes.iter().find(|p| p.pane.0 == id).map(|p| p.pane),
    };
    let what = match t.pane {
        None => "focused pane in that tab".to_owned(),
        Some(PaneSel::Position(n)) => format!("pane {n} in that tab"),
        Some(PaneSel::Id(id)) => format!("pane %{id} in that tab"),
    };
    pane.map(|p| (sid, p)).ok_or_else(|| gone(what))
}

/// The line of a frame.
fn screen_line(
    session: SessionId,
    pane: PaneId,
    seq: u64,
    part: &crabitty_session_proto::automation::ScreenPart,
    history: bool,
) -> serde_json::Value {
    let mut o = serde_json::Map::new();
    o.insert("v".into(), 1.into());
    o.insert("kind".into(), "screen".into());
    o.insert("session".into(), session.0.into());
    o.insert("pane".into(), pane.0.into());
    o.insert("seq".into(), seq.into());
    o.extend(screen::part_fields(part, history));
    o.insert("untrusted".into(), serde_json::json!(screen::UNTRUSTED));
    serde_json::Value::Object(o)
}

/// The line of a pane's end: `exited` for its program's end, `gone` for
/// the rest.
fn end_line(session: SessionId, pane: PaneId, why: &ScreenEnd) -> serde_json::Value {
    let reason = match why {
        ScreenEnd::Exited { exit } => {
            return serde_json::json!({
                "v": 1,
                "kind": "exited",
                "session": session.0,
                "pane": pane.0,
                "exit_code": exit.and_then(|e| e.code),
                "exit_signal": exit.and_then(|e| e.signal),
                "untrusted": [],
            });
        }
        ScreenEnd::Closed => "closed",
        ScreenEnd::SessionEnded => "session_ended",
        ScreenEnd::Forbidden => "unreadable",
    };
    serde_json::json!({
        "v": 1,
        "kind": "gone",
        "session": session.0,
        "pane": pane.0,
        "reason": reason,
        "untrusted": [],
    })
}

fn stream(
    a: &StreamArgs,
    c: &dyn Connector,
    con: &mut Console<'_>,
    stop: &AtomicBool,
) -> Result<u8, CtlError> {
    // A target without a session names the one this process runs in, on
    // its service.
    let default = a.targets.iter().any(|t| t.session.is_none());
    let inside = con.inside.clone().filter(|_| default);
    let endpoint = inside.as_ref().map(|i| i.socket.clone());
    let mut port = c.connect(None, endpoint.as_deref(), false)?;
    control::need_automation(port.features())?;
    let inside = inside.filter(|i| i.epoch == port.daemon_epoch()).map(|i| {
        let pane = control::pane_from_env().map(PaneId);
        (SessionId(i.session), pane)
    });
    let tree = match port.control(ControlMsg::TreeRequest { dormant: false })? {
        ControlMsg::SessionTree { sessions, .. } => sessions,
        ControlMsg::Error { code, message, .. } => {
            return Err(CtlError::Daemon { code, message });
        }
        _ => return Err(super::capture::unexpected()),
    };
    // Every target first: none is watched while one names nothing.
    let mut panes: Vec<WatchTarget> = Vec::new();
    for t in &a.targets {
        let (session, pane) = resolve(&tree, t, inside)?;
        if !panes.iter().any(|w| w.pane == pane) {
            panes.push(WatchTarget { session, pane });
        }
    }
    port.send(ControlMsg::ScreenWatch {
        watch: WATCH,
        panes: panes.clone(),
        styled: a.styled,
        history: a.history,
        interval_ms: a.interval_ms.unwrap_or(0),
    })?;
    follow(port.as_mut(), &panes, a.history > 0, con, stop)
}

/// Writes one line; `false` when standard output is gone.
fn print(out: &mut dyn std::io::Write, v: &serde_json::Value) -> bool {
    writeln!(out, "{}", control::json_text(v)).is_ok() && out.flush().is_ok()
}

/// Prints the stream of `panes` until each is gone or `stop` is set.
fn follow(
    port: &mut dyn Port,
    panes: &[WatchTarget],
    history: bool,
    con: &mut Console<'_>,
    stop: &AtomicBool,
) -> Result<u8, CtlError> {
    // The panes still followed, and whether their first frame came.
    let mut open: BTreeMap<PaneId, bool> = panes.iter().map(|w| (w.pane, false)).collect();
    let mut last_sent = Instant::now();
    let mut nonce = 0u64;
    while !open.is_empty() {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if last_sent.elapsed() >= control::PING_AFTER {
            nonce = nonce.wrapping_add(1);
            port.send(ControlMsg::Ping { nonce })?;
            last_sent = Instant::now();
        }
        let m = match port.next(Instant::now() + control::POLL) {
            Ok(Some(m)) => m,
            Ok(None) => continue,
            Err(e) => return Err(e.into()),
        };
        match m {
            ControlMsg::ScreenFrame {
                watch: WATCH,
                session,
                pane,
                seq,
                part,
                ..
            } => {
                let Some(first) = open.get_mut(&pane) else {
                    continue;
                };
                let with_history = history && !*first;
                *first = true;
                if !print(
                    con.out,
                    &screen_line(session, pane, seq, &part, with_history),
                ) {
                    // Nobody reads any more.
                    return Ok(exit_code::FAILURE);
                }
                // Written: the service may send the next one.
                port.send(ControlMsg::ScreenAck {
                    watch: WATCH,
                    pane,
                    seq,
                })?;
                last_sent = Instant::now();
            }
            ControlMsg::ScreenGone {
                watch: WATCH,
                session,
                pane,
                reason,
            } => {
                if !open.contains_key(&pane) {
                    continue;
                }
                if !print(con.out, &end_line(session, pane, &reason)) {
                    return Ok(exit_code::FAILURE);
                }
                // An exited pane may still be closed later; it is followed
                // until then (a held pane sends nothing more).
                if !matches!(reason, ScreenEnd::Exited { .. }) {
                    open.remove(&pane);
                }
            }
            ControlMsg::Error { code, message, .. } => {
                return Err(CtlError::Daemon { code, message });
            }
            ControlMsg::Bye { reason } => return Err(CtlError::Closed(reason)),
            _ => {}
        }
    }
    Ok(exit_code::SUCCESS)
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
