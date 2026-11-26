//! `run`: types one command line at a pane's prompt, waits for it to end
//! and prints its output (`PaneRun`, session-control 5.8). The file is
//! `exec.rs` because `run.rs` is the runner of every control command.
//!
//! The daemon types only at a prompt it can confirm and refuses otherwise
//! (`not_at_prompt`, `line_not_empty`, `alt_screen`, `no_integration`,
//! `busy`): nothing is typed then. The attachment asks for the right to
//! write (either kind) and, unless `--no-output`, the right to read the
//! screen for the output. Without a token that writes a person allows the
//! line; this command says so on standard error while it waits, and
//! Ctrl+C withdraws it while it still waits.
//!
//! The daemon waits at most 10 minutes. A longer `--timeout` goes on with
//! `PaneWait` for the record's end and then reads its output with
//! `PaneCapture`, which needs the right to read history too (asked for
//! only then).
//!
//! **Exit status.** When the command ended, its own status, cut to 0 to
//! 255 (a status outside that range is 255): `run -t s false` exits 1.
//! `--no-pass` exits 0 whenever the command ended. A command that did not
//! end in time keeps running and `run` exits 8; one whose record closed
//! without a status (another prompt came first, or the pane's program
//! ended) exits 1. Refusals exit as session-control 9.4 says. The status
//! rests on shell marks unless `confirmed` is true: the message on
//! standard error and `--json` say which.
//!
//! The output is terminal text: escaped for a person
//! ([`super::control::safe_text`]); in `--json` it is listed in
//! `untrusted` with the exit code and the end, which marks claim.

use crabitty_core::launch::control::{RunArgs, RunOutput};
use crabitty_core::launch::exit_code;
use crabitty_session_proto::command::CommandState;
use crabitty_session_proto::control::{
    Approval, CaptureWhat, OutputPartial, RUN_OUTPUT_DEFAULT, RUN_TIMEOUT_MAX_MS, Rights, RowText,
    WaitFor, WaitResult,
};
use crabitty_session_proto::msg::ControlMsg;

use std::sync::atomic::AtomicBool;

use crabitty_session_proto::ids::PaneId;

use super::control::{self, Caller, CtlEnv, CtlError, Hooks};
use super::port::Connector;
use super::run::Console;

/// The JSON Schema of the `--json` answer.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("run-schema.json");

pub(crate) fn run(a: &RunArgs, c: &dyn Connector, con: &mut Console<'_>, env: &CtlEnv<'_>) -> u8 {
    match go(a, c, con, env) {
        Ok(code) => code,
        Err(e) => control::fail(con, a.json, &e),
    }
}

/// What `PaneRan` said, after a long wait completed it.
pub(crate) struct Ran {
    pub(crate) record: u64,
    pub(crate) finished: bool,
    pub(crate) still_running: bool,
    pub(crate) end: Option<CommandState>,
    pub(crate) exit_code: Option<i32>,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) confirmed: bool,
    pub(crate) matched: bool,
    pub(crate) output: String,
    pub(crate) output_truncated: bool,
    pub(crate) output_partial: Option<OutputPartial>,
    pub(crate) approval: Approval,
}

fn partial_name(p: OutputPartial) -> &'static str {
    match p {
        OutputPartial::AltScreen => "alt_screen",
        OutputPartial::Evicted => "evicted",
        OutputPartial::Erased => "erased",
        OutputPartial::Untracked => "untracked",
    }
}

/// The output bytes asked for: `max_output` of `PaneRun`, and the cap the
/// command keeps itself to after a long wait.
fn output_cap(o: RunOutput) -> (u32, usize) {
    match o {
        RunOutput::Default => (u32::MAX, RUN_OUTPUT_DEFAULT),
        RunOutput::Bytes(n) => (n, n as usize),
        RunOutput::None => (0, 0),
    }
}

/// Rows joined as `PaneRan.output` is: a line feed between rows, none
/// after a wrapped row; the end kept when over `cap` bytes.
fn joined(rows: &[RowText], cap: usize) -> (String, bool) {
    let mut s = String::new();
    for (i, r) in rows.iter().enumerate() {
        s.push_str(&r.text);
        if !r.wrapped && i + 1 < rows.len() {
            s.push('\n');
        }
    }
    if s.len() <= cap {
        return (s, false);
    }
    let mut cut = s.len() - cap;
    while !s.is_char_boundary(cut) {
        cut += 1;
    }
    (s[cut..].to_owned(), true)
}

/// One `PaneRun` on `att`: types `command` at `pane`'s prompt and waits up
/// to `timeout_ms` (at most the daemon's 10 minutes) for its end;
/// `interrupt` withdraws it while it still waits for a person.
pub(crate) fn run_once(
    att: &mut impl Caller,
    pane: PaneId,
    command: String,
    timeout_ms: u32,
    max_output: u32,
    interrupt: Option<&AtomicBool>,
) -> Result<Ran, CtlError> {
    let mut hooks = Hooks {
        interrupt,
        slow: None,
        other: None,
    };
    let answer = att.call(
        |call| ControlMsg::PaneRun {
            call,
            pane,
            command,
            timeout_ms,
            max_output,
        },
        &mut hooks,
    )?;
    let ControlMsg::PaneRan {
        record,
        finished,
        still_running,
        end,
        exit_code,
        duration_ms,
        confirmed,
        matched,
        output,
        output_truncated,
        output_partial,
        approval,
        ..
    } = answer
    else {
        return Err(super::capture::unexpected());
    };
    Ok(Ran {
        record,
        finished,
        still_running,
        end,
        exit_code,
        duration_ms,
        confirmed,
        matched,
        output,
        output_truncated,
        output_partial,
        approval,
    })
}

/// The `--json` answer of a run in `pane`.
pub(crate) fn ran_json(pane: PaneId, ran: &Ran) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "pane": pane.0,
        "record": ran.record,
        "finished": ran.finished,
        "still_running": ran.still_running,
        "end": ran.end.map(super::commands::state_name),
        "exit_code": ran.exit_code,
        "duration_ms": ran.duration_ms,
        "confirmed": ran.confirmed,
        "matched": ran.matched,
        "output": ran.output,
        "output_truncated": ran.output_truncated,
        "output_partial": ran.output_partial.map(partial_name),
        "approval": ran.approval.name(),
        "untrusted": ["output", "exit_code", "end"],
    })
}

fn go(
    a: &RunArgs,
    c: &dyn Connector,
    con: &mut Console<'_>,
    env: &CtlEnv<'_>,
) -> Result<u8, CtlError> {
    let token = control::token_value(a.token.as_ref(), env.keychain, con.stdin)?;
    let (max_output, cap) = output_cap(a.output);
    let long = a.timeout_ms > u64::from(RUN_TIMEOUT_MAX_MS);
    let mut want = Rights::WRITE | Rights::WRITE_ASK;
    if cap > 0 {
        want |= Rights::READ_SCREEN;
        if long {
            want |= Rights::READ_HISTORY;
        }
    }
    let mut att = control::open(
        c,
        &control::place(con, env),
        a.target.as_ref(),
        token,
        Rights(want),
        &control::label("run"),
        0,
    )?;
    let pane = att.pane;
    let asks = !att.rights.has(Rights::WRITE);
    let step = u32::try_from(a.timeout_ms.min(u64::from(RUN_TIMEOUT_MAX_MS)))
        .unwrap_or(RUN_TIMEOUT_MAX_MS);
    let command = a.command.clone();
    if asks {
        let _ = writeln!(
            con.err,
            "{}: {}",
            crabitty_brand::BINARY_NAME,
            super::send::WAITING
        );
    }
    let mut ran = run_once(
        &mut att,
        pane,
        command,
        step,
        max_output,
        Some(env.interrupt),
    )?;
    if ran.still_running && long {
        // The daemon's 10 minutes are up: wait for the end with what is
        // left, then read the output.
        let left = a.timeout_ms - u64::from(step);
        let until = [WaitFor::CommandEnded {
            after: Some(ran.record.saturating_sub(1)),
        }];
        let (met, result, _) =
            super::wait::wait_for(&mut att, pane, &until, left, Some(env.interrupt))?;
        if let (Some(_), WaitResult::CommandEnded(rec)) = (met, result)
            && rec.id == ran.record
        {
            ran.still_running = false;
            ran.end = Some(rec.state);
            ran.finished = rec.state == CommandState::Finished;
            ran.exit_code = rec.exit_code;
            ran.duration_ms = rec.duration_ms;
            ran.output_partial = if rec.alt_screen {
                Some(OutputPartial::AltScreen)
            } else {
                None
            };
            if cap > 0 && att.rights.has(Rights::READ_HISTORY) {
                let mut hooks = Hooks {
                    interrupt: Some(env.interrupt),
                    ..Hooks::default()
                };
                match att.call(
                    |call| ControlMsg::PaneCapture {
                        call,
                        pane,
                        what: CaptureWhat::Command { record: rec.id },
                        max_rows: 0,
                        max_bytes: 0,
                    },
                    &mut hooks,
                ) {
                    Ok(ControlMsg::PaneCaptured {
                        rows, truncated, ..
                    }) => {
                        let (text, cut) = joined(&rows, cap);
                        ran.output = text;
                        ran.output_truncated = cut || truncated;
                    }
                    Ok(_) => return Err(super::capture::unexpected()),
                    // The output is gone; the end is known all the same.
                    Err(CtlError::Refused { .. }) => {
                        ran.output_partial = Some(OutputPartial::Evicted);
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }
    let status = if ran.finished {
        if a.no_pass {
            exit_code::SUCCESS
        } else {
            ran.exit_code
                .map_or(exit_code::FAILURE, |c| u8::try_from(c).unwrap_or(255))
        }
    } else if ran.still_running {
        exit_code::TIMED_OUT
    } else {
        exit_code::FAILURE
    };
    if a.json {
        control::print_json(con.out, &ran_json(pane, &ran));
        return Ok(status);
    }
    if !ran.output.is_empty() {
        let mut text = control::safe_text(&ran.output, true);
        if !text.ends_with('\n') {
            text.push('\n');
        }
        let _ = con.out.write_all(text.as_bytes());
        let _ = con.out.flush();
    }
    let b = crabitty_brand::BINARY_NAME;
    if ran.still_running {
        let _ = writeln!(
            con.err,
            "{b}: the command did not end in time and keeps running (record {})",
            ran.record
        );
    } else if !ran.finished {
        let why = match ran.end {
            Some(CommandState::PaneExited) => "the pane's program ended first",
            _ => "the shell showed a new prompt without reporting an end",
        };
        let _ = writeln!(con.err, "{b}: the command has no exit status: {why}");
    } else if !ran.confirmed && ran.exit_code != Some(0) {
        let _ = writeln!(
            con.err,
            "{b}: exit status {} (as the pane's output reported it; not confirmed)",
            ran.exit_code
                .map_or_else(|| "unknown".into(), |c| c.to_string())
        );
    }
    if ran.output_truncated {
        let _ = writeln!(con.err, "{b}: the output was cut; its end is shown");
    }
    if !ran.matched {
        let _ = writeln!(
            con.err,
            "{b}: the command line the shell showed differs from the one sent"
        );
    }
    Ok(status)
}
