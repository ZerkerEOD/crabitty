//! `wait`: waits until something happens in a pane (`PaneWait`,
//! session-control 5.7). Needs the right to read the screen.
//!
//! The conditions, in this order: `--prompt` (the shell is at a prompt),
//! `--ended` (the next command record that closes), `--text STR` (text
//! that appears from now on, wrapped rows read whole), `--silence DUR` (no
//! output that long) and `--exit` (the pane's program ended); the first
//! one met ends the wait. The daemon waits at most 10 minutes per call; a
//! longer `--timeout` repeats the call with what is left. A command that
//! ends, or text that appears, in the moment between two calls is not
//! seen.
//!
//! Exit status 0 when one was met, 8 when none was in time. Prompts and
//! records rest on shell marks, which any output can print.
//!
//! `--json`: see `wait-schema.json`.

use crabitty_core::launch::control::WaitArgs;
use crabitty_core::launch::exit_code;
use std::sync::atomic::AtomicBool;

use crabitty_session_proto::control::{
    ReadCursor, Rights, TextScope, WAIT_TIMEOUT_MAX_MS, WaitFor, WaitResult,
};
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::msg::ControlMsg;

use super::control::{self, Caller, CtlEnv, CtlError, Hooks};
use super::port::Connector;
use super::run::Console;

/// The JSON Schema of the `--json` answer.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("wait-schema.json");

pub(crate) fn run(a: &WaitArgs, c: &dyn Connector, con: &mut Console<'_>, env: &CtlEnv<'_>) -> u8 {
    match go(a, c, con, env) {
        Ok(code) => code,
        Err(e) => control::fail(con, a.json, &e),
    }
}

/// The conditions with their JSON names, in the order of the flags.
fn conditions(a: &WaitArgs) -> Vec<(WaitFor, &'static str)> {
    let mut v = Vec::new();
    if a.prompt {
        v.push((WaitFor::Prompt, "prompt"));
    }
    if a.ended {
        v.push((WaitFor::CommandEnded { after: None }, "ended"));
    }
    if let Some(t) = &a.text {
        v.push((
            WaitFor::Text {
                text: t.clone(),
                scope: TextScope::New,
            },
            "text",
        ));
    }
    if let Some(ms) = a.silence_ms {
        v.push((WaitFor::Silence { ms }, "silence"));
    }
    if a.exit {
        v.push((WaitFor::Exit, "exit"));
    }
    v
}

/// One answer: what was met (its index), the result and the cursor.
pub(crate) type Waited = (Option<u8>, WaitResult, ReadCursor);

/// Waits on `att` in `pane` for `until` for `timeout_ms` in all, a call of
/// at most 10 minutes at a time; `interrupt` withdraws it.
pub(crate) fn wait_for(
    att: &mut impl Caller,
    pane: PaneId,
    until: &[WaitFor],
    timeout_ms: u64,
    interrupt: Option<&AtomicBool>,
) -> Result<Waited, CtlError> {
    let mut left = timeout_ms;
    loop {
        let step = left.min(u64::from(WAIT_TIMEOUT_MAX_MS));
        let until = until.to_vec();
        let mut hooks = Hooks {
            interrupt,
            ..Hooks::default()
        };
        let answer = att.call(
            |call| ControlMsg::PaneWait {
                call,
                pane,
                until,
                timeout_ms: u32::try_from(step).unwrap_or(WAIT_TIMEOUT_MAX_MS),
            },
            &mut hooks,
        )?;
        let ControlMsg::PaneWaited {
            met,
            result,
            cursor,
            ..
        } = answer
        else {
            return Err(super::capture::unexpected());
        };
        left -= step;
        if met.is_some() || left == 0 {
            return Ok((met, result, cursor));
        }
    }
}

/// The `--json` answer of a wait in `pane`: `names` are the conditions'
/// JSON names in the order they were given.
pub(crate) fn waited_json(pane: PaneId, names: &[&str], w: &Waited) -> serde_json::Value {
    let (met, result, cursor) = w;
    let name = met.and_then(|i| names.get(usize::from(i))).copied();
    let (record, row, quiet_ms, exit) = match result {
        WaitResult::CommandEnded(r) => (Some(r), None, None, None),
        WaitResult::Text { row } => (None, Some(*row), None, None),
        WaitResult::Silence { quiet_ms } => (None, None, Some(*quiet_ms), None),
        WaitResult::Exit { code } => (None, None, None, *code),
        WaitResult::Prompt | WaitResult::TimedOut => (None, None, None, None),
    };
    serde_json::json!({
        "v": 1,
        "pane": pane.0,
        "met": name,
        "timed_out": name.is_none(),
        "record": record.map(super::commands::record_json),
        "row": row,
        "quiet_ms": quiet_ms,
        "exit_code": exit,
        "next": control::cursor_json(cursor),
        "untrusted": ["record"],
    })
}

fn go(
    a: &WaitArgs,
    c: &dyn Connector,
    con: &mut Console<'_>,
    env: &CtlEnv<'_>,
) -> Result<u8, CtlError> {
    let token = control::token_value(a.token.as_ref(), env.keychain, con.stdin)?;
    let mut att = control::open(
        c,
        &control::place(con, env),
        a.target.as_ref(),
        token,
        Rights(Rights::READ_SCREEN),
        &control::label("wait"),
        0,
    )?;
    let conds = conditions(a);
    let until: Vec<WaitFor> = conds.iter().map(|(w, _)| w.clone()).collect();
    let pane = att.pane;
    let waited = wait_for(&mut att, pane, &until, a.timeout_ms, Some(env.interrupt))?;
    let names: Vec<&str> = conds.iter().map(|(_, n)| *n).collect();
    let (met, result, _) = &waited;
    let name = met.and_then(|i| names.get(usize::from(i))).copied();
    if a.json {
        control::print_json(con.out, &waited_json(pane, &names, &waited));
    } else if let Some(n) = name {
        let detail = match result {
            WaitResult::CommandEnded(r) => format!(" {}", super::commands::record_line(r)),
            WaitResult::Text { row } => format!(" at row {row}"),
            WaitResult::Silence { quiet_ms } => format!(" for {quiet_ms}ms"),
            WaitResult::Exit { code: Some(c) } => format!(" with status {c}"),
            _ => String::new(),
        };
        let _ = writeln!(con.out, "{n}{detail}");
        let _ = con.out.flush();
    } else {
        let _ = writeln!(
            con.err,
            "{}: nothing happened in time",
            crabitty_brand::BINARY_NAME
        );
    }
    Ok(if name.is_some() {
        exit_code::SUCCESS
    } else {
        exit_code::TIMED_OUT
    })
}
