//! `watch --json`: follows a pane and prints one JSON object per line
//! until the pane's program ends or the caller stops it (Ctrl+C). There is
//! no form for people: what it prints is for programs.
//!
//! - `--rows`: the pane's finished rows as they come (`PaneRead` with a
//!   wait of 30 s at a time, session-control 5.6), from `--from now`
//!   (default), `screen` or `oldest` (which needs the right to read
//!   history).
//! - `--events`: the session's events about this pane, the three `shell.`
//!   types included (`EventsSubscribe`; the right to read history too).
//! - Neither flag: both.
//!
//! Each line has `"v": 1` and `"kind"`: `rows`, `event`, `gap` or `end`
//! (`watch-schema.json`). Terminal text is listed by path in `untrusted`;
//! an event's own `untrusted` paths are given with `event.` in front.

use crabitty_core::launch::control::{WatchArgs, WatchFrom};
use crabitty_core::launch::exit_code;
use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::control::{
    Gap, READ_WAIT_MAX_MS, ReadCursor, ReadStart, Rights, RowText, WaitFor,
};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::msg::ControlMsg;

use super::control::{self, CtlEnv, CtlError, Hooks};
use super::port::Connector;
use super::run::Console;

/// The JSON Schema of one line.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("watch-schema.json");

pub(crate) fn run(a: &WatchArgs, c: &dyn Connector, con: &mut Console<'_>, env: &CtlEnv<'_>) -> u8 {
    match go(a, c, con, env) {
        Ok(code) => code,
        Err(e) => control::fail(con, true, &e),
    }
}

/// An event line for `pane`, when the notice is about it; and whether it
/// says the pane's program ended.
fn event_line(json: &str, pane: PaneId) -> Option<(serde_json::Value, bool)> {
    let e: serde_json::Value = serde_json::from_str(json).ok()?;
    if e.pointer("/pane/id").and_then(serde_json::Value::as_u64) != Some(pane.0) {
        return None;
    }
    let exited = e.get("type").and_then(serde_json::Value::as_str) == Some("pane.exited");
    let untrusted: Vec<serde_json::Value> = e
        .get("untrusted")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(|p| serde_json::Value::String(format!("event.{p}")))
        .collect();
    Some((
        serde_json::json!({ "v": 1, "kind": "event", "event": e, "untrusted": untrusted }),
        exited,
    ))
}

fn end_line(pane: PaneId, why: &str) -> serde_json::Value {
    serde_json::json!({ "v": 1, "kind": "end", "pane": pane.0, "why": why })
}

/// A gap's JSON name, and how many rows it skipped when that is known.
pub(crate) fn gap_name(g: Gap) -> (&'static str, Option<u64>) {
    match g {
        Gap::Evicted { skipped } => ("evicted", Some(skipped)),
        Gap::Resized => ("resized", None),
        Gap::Respawned => ("respawned", None),
        Gap::Reset => ("reset", None),
    }
}

fn gap_line(pane: PaneId, g: Gap) -> serde_json::Value {
    let (name, skipped) = gap_name(g);
    serde_json::json!({ "v": 1, "kind": "gap", "pane": pane.0, "gap": name, "skipped": skipped })
}

/// The `rows` line of a `PaneRows` answer about `pane`.
pub(crate) fn rows_line(
    pane: PaneId,
    rows: &[RowText],
    tail: Option<&str>,
    next: &ReadCursor,
    alt_screen: bool,
    exited: bool,
) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "kind": "rows",
        "pane": pane.0,
        "rows": super::capture::rows_json(rows),
        "tail": tail,
        "next": control::cursor_json(next),
        "alt_screen": alt_screen,
        "exited": exited,
        "untrusted": ["rows", "tail"],
    })
}

fn go(
    a: &WatchArgs,
    c: &dyn Connector,
    con: &mut Console<'_>,
    env: &CtlEnv<'_>,
) -> Result<u8, CtlError> {
    let token = control::token_value(a.token.as_ref(), env.keychain, con.stdin)?;
    let mut want = Rights::READ_SCREEN;
    if a.events || (a.rows && a.from == WatchFrom::Oldest) {
        want |= Rights::READ_HISTORY;
    }
    let mut att = control::open(
        c,
        &control::place(con, env),
        a.target.as_ref(),
        token,
        Rights(want),
        &control::label("watch"),
        if a.events { features::EVENTS } else { 0 },
    )?;
    let pane = att.pane;
    if a.events {
        att.request(
            ControlMsg::EventsSubscribe {
                filter: vec!["*".into(), "shell.*".into()],
            },
            |m| matches!(m, ControlMsg::Done),
        )?;
    }
    // Events are printed as they come, while a read waits.
    let out = std::cell::RefCell::new(&mut *con.out);
    let ended = std::cell::Cell::new(false);
    let print = |v: &serde_json::Value| control::print_json(&mut **out.borrow_mut(), v);
    let mut on_event = |m: ControlMsg| {
        if let ControlMsg::EventNotice { json } = m
            && let Some((line, exited)) = event_line(&json, pane)
        {
            print(&line);
            ended.set(ended.get() || exited);
        }
    };
    let start = match a.from {
        WatchFrom::Now => ReadStart::Now,
        WatchFrom::Screen => ReadStart::Screen,
        WatchFrom::Oldest => ReadStart::Oldest,
    };
    let mut cursor: Option<ReadCursor> = None;
    let mut last_tail: Option<String> = None;
    let why = loop {
        let r = {
            let mut hooks = Hooks {
                interrupt: Some(env.interrupt),
                slow: None,
                other: Some(&mut on_event),
            };
            if a.rows {
                let at = cursor;
                att.call(
                    |call| ControlMsg::PaneRead {
                        call,
                        pane,
                        cursor: at,
                        start,
                        max_rows: 0,
                        max_bytes: 0,
                        wait_ms: READ_WAIT_MAX_MS,
                    },
                    &mut hooks,
                )
            } else {
                att.call(
                    |call| ControlMsg::PaneWait {
                        call,
                        pane,
                        until: vec![WaitFor::Exit],
                        timeout_ms: crabitty_session_proto::control::WAIT_TIMEOUT_MAX_MS,
                    },
                    &mut hooks,
                )
            }
        };
        let answer = match r {
            Ok(m) => m,
            Err(
                CtlError::Cancelled
                | CtlError::Refused {
                    name: Refusal::Cancelled,
                    ..
                },
            ) => break "stopped",
            Err(CtlError::Refused {
                name: Refusal::PaneExited,
                ..
            }) => break "exited",
            Err(CtlError::Closed(_)) => break "closed",
            Err(e) => return Err(e),
        };
        match answer {
            ControlMsg::PaneRows {
                gap,
                rows,
                tail,
                cursor: next,
                alt_screen,
                exited,
                ..
            } => {
                if let Some(g) = gap {
                    print(&gap_line(pane, g));
                }
                if !rows.is_empty() || tail != last_tail {
                    print(&rows_line(
                        pane,
                        &rows,
                        tail.as_deref(),
                        &next,
                        alt_screen,
                        exited,
                    ));
                }
                last_tail = tail;
                cursor = Some(next);
                if exited {
                    break "exited";
                }
            }
            ControlMsg::PaneWaited { met: Some(_), .. } => break "exited",
            ControlMsg::PaneWaited { .. } => {}
            _ => return Err(super::capture::unexpected()),
        }
        // An event said the pane's program ended.
        if ended.get() {
            break "exited";
        }
    };
    print(&end_line(pane, why));
    Ok(match why {
        "closed" => exit_code::FAILURE,
        _ => exit_code::SUCCESS,
    })
}
