//! `capture`: a pane's rows as text (`PaneCapture`, session-control 5.5).
//!
//! `--screen` (the default) is what a client shows now and needs the right
//! to read the screen; `--tail N`, `--rows FIRST:COUNT` and `--command ID`
//! read the scrollback and need the right to read history. `--rows` names
//! rows of the pane's present geometry: the command learns its epoch from
//! a one-row tail first.
//!
//! Without `--json` the rows are printed one per line, `--join` joining a
//! wrapped row with the next. They are terminal output: control
//! characters and invisible or direction-changing characters are printed
//! in a visible escaped form ([`super::control::safe_text`]), never as
//! they are, so the pane cannot drive the caller's terminal.
//!
//! `--json`: see `capture-schema.json`; the rows are listed in
//! `untrusted`. Against a background session service that has the
//! commands of programs that drive sessions, a `--json` capture reads with
//! `PaneCapture2` and always prints the pane's `modes`; `--styled` adds
//! each row's colours (`ansi`), `--history N` up to N rows above the
//! screen (`history`). The screen's keys are printed by `screen.rs`, the
//! one form the stream prints too; `cursor` keeps its `row` (the row's id,
//! as before) beside the screen's `screen_row`. Against an older service a
//! capture reads as before, and `--styled` or `--history` fails with exit 5
//! before anything new is sent.

use crabitty_core::launch::control::{CaptureArgs, CaptureSel};
use crabitty_core::launch::exit_code;
use crabitty_session_proto::automation::CaptureWhat2;
use crabitty_session_proto::control::{CaptureWhat, Rights, RowText};
use crabitty_session_proto::features;
use crabitty_session_proto::msg::ControlMsg;

use super::control::{self, CtlEnv, CtlError, Hooks};
use super::port::Connector;
use super::run::Console;

/// The JSON Schema of the `--json` answer.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("capture-schema.json");

pub(crate) fn run(
    a: &CaptureArgs,
    c: &dyn Connector,
    con: &mut Console<'_>,
    env: &CtlEnv<'_>,
) -> u8 {
    match go(a, c, con, env) {
        Ok(code) => code,
        Err(e) => control::fail(con, a.json, &e),
    }
}

/// The rows as lines for a person: escaped, and with `join` a wrapped
/// row runs on into the next.
pub(crate) fn lines(rows: &[RowText], join: bool) -> String {
    let mut out = String::new();
    for r in rows {
        out.push_str(&control::safe_text(&r.text, false));
        if !(join && r.wrapped) {
            out.push('\n');
        }
    }
    if join && rows.last().is_some_and(|r| r.wrapped) {
        out.push('\n');
    }
    out
}

/// The rows as JSON.
pub(crate) fn rows_json(rows: &[RowText]) -> serde_json::Value {
    serde_json::Value::Array(
        rows.iter()
            .map(|r| serde_json::json!({ "text": r.text, "wrapped": r.wrapped }))
            .collect(),
    )
}

fn go(
    a: &CaptureArgs,
    c: &dyn Connector,
    con: &mut Console<'_>,
    env: &CtlEnv<'_>,
) -> Result<u8, CtlError> {
    let token = control::token_value(a.token.as_ref(), env.keychain, con.stdin)?;
    let want = match a.what {
        // The rows above the screen are history.
        CaptureSel::Screen if a.history > 0 => Rights::READ_SCREEN | Rights::READ_HISTORY,
        CaptureSel::Screen => Rights::READ_SCREEN,
        CaptureSel::Tail(_) | CaptureSel::Rows { .. } | CaptureSel::Command(_) => {
            Rights::READ_HISTORY
        }
    };
    let mut att = control::open(
        c,
        &control::place(con, env),
        a.target.as_ref(),
        token,
        Rights(want),
        &control::label("capture"),
        features::AUTOMATION,
    )?;
    if a.styled || a.history > 0 {
        control::need_automation(att.features())?;
    }
    if a.json && att.features() & features::AUTOMATION != 0 {
        return capture2(a, &mut att, con, env);
    }
    let pane = att.pane;
    let mut hooks = Hooks {
        interrupt: Some(env.interrupt),
        ..Hooks::default()
    };
    let what = match a.what {
        CaptureSel::Screen => CaptureWhat::Screen,
        CaptureSel::Tail(rows) => CaptureWhat::Tail { rows },
        CaptureSel::Command(record) => CaptureWhat::Command { record },
        CaptureSel::Rows { first, count } => {
            // The epoch of the pane's present geometry.
            let epoch = match att.call(
                |call| ControlMsg::PaneCapture {
                    call,
                    pane,
                    what: CaptureWhat::Tail { rows: 1 },
                    max_rows: 1,
                    max_bytes: 0,
                },
                &mut hooks,
            )? {
                ControlMsg::PaneCaptured { epoch, .. } => epoch,
                _ => return Err(unexpected()),
            };
            CaptureWhat::Rows {
                epoch,
                first,
                count,
            }
        }
    };
    let answer = att.call(
        |call| ControlMsg::PaneCapture {
            call,
            pane,
            what,
            max_rows: 0,
            max_bytes: 0,
        },
        &mut hooks,
    )?;
    let Some(json) = captured_json(&answer) else {
        return Err(unexpected());
    };
    let ControlMsg::PaneCaptured {
        rows, truncated, ..
    } = answer
    else {
        return Err(unexpected());
    };
    if a.json {
        control::print_json(con.out, &json);
    } else {
        let _ = con.out.write_all(lines(&rows, a.join).as_bytes());
        let _ = con.out.flush();
        if truncated {
            let _ = writeln!(
                con.err,
                "{}: the answer was cut to fit the limit of one answer",
                crabitty_brand::BINARY_NAME
            );
        }
    }
    Ok(exit_code::SUCCESS)
}

/// `capture --json` with `PaneCapture2`: the rows with the pane's modes,
/// with colours and history when asked.
fn capture2(
    a: &CaptureArgs,
    att: &mut control::Attachment,
    con: &mut Console<'_>,
    env: &CtlEnv<'_>,
) -> Result<u8, CtlError> {
    let pane = att.pane;
    let mut hooks = Hooks {
        interrupt: Some(env.interrupt),
        ..Hooks::default()
    };
    let what = match a.what {
        CaptureSel::Screen if a.history > 0 => CaptureWhat2::ScreenWithHistory { rows: a.history },
        CaptureSel::Screen => CaptureWhat2::Screen,
        CaptureSel::Tail(rows) => CaptureWhat2::Tail { rows },
        CaptureSel::Command(record) => CaptureWhat2::Command { record },
        CaptureSel::Rows { first, count } => {
            // The epoch of the pane's present geometry.
            let epoch = match att.call(
                |call| ControlMsg::PaneCapture2 {
                    call,
                    pane,
                    what: CaptureWhat2::Tail { rows: 1 },
                    max_rows: 1,
                    max_bytes: 0,
                    styled: false,
                },
                &mut hooks,
            )? {
                ControlMsg::PaneCaptured2 { epoch, .. } => epoch,
                _ => return Err(unexpected()),
            };
            CaptureWhat2::Rows {
                epoch,
                first,
                count,
            }
        }
    };
    let answer = att.call(
        |call| ControlMsg::PaneCapture2 {
            call,
            pane,
            what,
            max_rows: 0,
            max_bytes: 0,
            styled: a.styled,
        },
        &mut hooks,
    )?;
    let Some(json) = captured2_json(&answer, a.history > 0) else {
        return Err(unexpected());
    };
    control::print_json(con.out, &json);
    Ok(exit_code::SUCCESS)
}

/// The `--json` answer of a `PaneCaptured2` (`history`: the caller asked
/// for it, so the key is there even when no row came); `None` for another
/// message. The keys of `capture --json` before, with the screen's keys of
/// `screen.rs` (`modes` always, `ansi` and `history` when asked).
pub(crate) fn captured2_json(m: &ControlMsg, history: bool) -> Option<serde_json::Value> {
    let ControlMsg::PaneCaptured2 {
        pane,
        instance,
        epoch,
        first,
        cursor_row,
        part,
        truncated,
        next,
        ..
    } = m
    else {
        return None;
    };
    let mut o = serde_json::Map::new();
    o.insert("v".into(), 1.into());
    o.insert("pane".into(), pane.0.into());
    o.insert("instance".into(), instance.0.into());
    o.insert("epoch".into(), (*epoch).into());
    o.insert("first_row".into(), (*first).into());
    o.insert("truncated".into(), (*truncated).into());
    o.insert("next".into(), control::cursor_json(next));
    o.extend(super::screen::part_fields(part, history));
    // `row` is the cursor row's id, as `capture --json` always printed it.
    if let Some(serde_json::Value::Object(c)) = o.get_mut("cursor") {
        c.insert("row".into(), (*cursor_row).into());
    }
    o.insert(
        "untrusted".into(),
        super::screen::UNTRUSTED
            .iter()
            .filter(|k| history || **k != "history")
            .map(|k| serde_json::Value::from(*k))
            .collect(),
    );
    Some(serde_json::Value::Object(o))
}

/// The `--json` answer of a `PaneCaptured`; `None` for another message.
pub(crate) fn captured_json(m: &ControlMsg) -> Option<serde_json::Value> {
    let ControlMsg::PaneCaptured {
        pane,
        instance,
        epoch,
        first,
        rows,
        cursor,
        size,
        alt_screen,
        truncated,
        next,
        ..
    } = m
    else {
        return None;
    };
    Some(serde_json::json!({
        "v": 1,
        "pane": pane.0,
        "instance": instance.0,
        "epoch": epoch,
        "first_row": first,
        "size": { "cols": size.0, "rows": size.1 },
        "cursor": { "row": cursor.0, "col": cursor.1 },
        "alt_screen": alt_screen,
        "truncated": truncated,
        "next": control::cursor_json(next),
        "rows": rows_json(rows),
        "untrusted": ["rows"],
    }))
}

pub(crate) fn unexpected() -> CtlError {
    CtlError::Failed("unexpected answer from the background session service".into())
}
