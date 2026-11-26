//! `commands`: a pane's command records, oldest first (`CommandsRequest`,
//! session-control 2.10). Needs the right to read history.
//!
//! Every field of a record is what the pane's output claimed (shell
//! marks): a program can print a record that never ran. The command line
//! and the folder are terminal text: escaped for a person
//! ([`super::control::safe_text`]) and listed in `untrusted` in JSON.
//!
//! `--json`: see `commands-schema.json`.

use crabitty_core::launch::control::CommandsArgs;
use crabitty_core::launch::exit_code;
use crabitty_session_proto::command::{CommandRec, CommandRows, CommandState, MarkLevel, RowsLost};
use crabitty_session_proto::control::Rights;
use crabitty_session_proto::msg::ControlMsg;

use super::control::{self, CtlEnv, CtlError, Hooks};
use super::port::Connector;
use super::run::Console;

/// The JSON Schema of the `--json` answer.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("commands-schema.json");

pub(crate) fn run(
    a: &CommandsArgs,
    c: &dyn Connector,
    con: &mut Console<'_>,
    env: &CtlEnv<'_>,
) -> u8 {
    match go(a, c, con, env) {
        Ok(code) => code,
        Err(e) => control::fail(con, a.json, &e),
    }
}

/// A record's state by its JSON name.
pub(crate) fn state_name(s: CommandState) -> &'static str {
    match s {
        CommandState::Running => "running",
        CommandState::Finished => "finished",
        CommandState::Superseded => "superseded",
        CommandState::PaneExited => "pane_exited",
    }
}

fn marks_name(m: MarkLevel) -> &'static str {
    match m {
        MarkLevel::None => "none",
        MarkLevel::Prompt => "prompt",
        MarkLevel::Full => "full",
    }
}

/// One record as JSON (`rows` is `{"lost": "evicted"}` when lost).
pub(crate) fn record_json(r: &CommandRec) -> serde_json::Value {
    let rows = match r.rows {
        CommandRows::Known {
            epoch,
            first,
            end,
            clipped,
        } => serde_json::json!({ "epoch": epoch, "first": first, "end": end, "clipped": clipped }),
        CommandRows::Lost(why) => serde_json::json!({
            "lost": match why {
                RowsLost::Evicted => "evicted",
                RowsLost::Erased => "erased",
                RowsLost::Untracked => "untracked",
            }
        }),
    };
    serde_json::json!({
        "id": r.id,
        "instance": r.instance.0,
        "state": state_name(r.state),
        "command": r.command,
        "cwd": r.cwd,
        "exit_code": r.exit_code,
        "started_ms": r.started_ms,
        "ended_ms": r.ended_ms,
        "duration_ms": r.duration_ms,
        "alt_screen": r.alt_screen,
        "rows": rows,
    })
}

/// One record as a line for a person: id, state, exit code, duration,
/// command line (escaped).
pub(crate) fn record_line(r: &CommandRec) -> String {
    let exit = r
        .exit_code
        .map_or_else(|| "-".to_owned(), |c| c.to_string());
    let took = r
        .duration_ms
        .map_or_else(|| "-".to_owned(), |d| format!("{d}ms"));
    let cmd = r
        .command
        .as_deref()
        .map_or_else(String::new, |c| control::safe_text(c, false));
    format!(
        "{:<8} {:<11} {:>5} {:>9}  {cmd}",
        r.id,
        state_name(r.state),
        exit,
        took
    )
}

/// The `--json` answer of a `CommandsReply`; `None` for another message.
pub(crate) fn commands_json(m: &ControlMsg) -> Option<serde_json::Value> {
    let ControlMsg::CommandsReply {
        pane,
        instance,
        marks,
        at_prompt,
        running,
        oldest,
        newest,
        records,
        ..
    } = m
    else {
        return None;
    };
    Some(serde_json::json!({
        "v": 1,
        "pane": pane.0,
        "instance": instance.0,
        "marks": marks_name(*marks),
        "at_prompt": at_prompt,
        "running": running,
        "oldest": oldest,
        "newest": newest,
        "records": records.iter().map(record_json).collect::<Vec<_>>(),
        "untrusted": ["records"],
    }))
}

fn go(
    a: &CommandsArgs,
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
        Rights(Rights::READ_HISTORY),
        &control::label("commands"),
        0,
    )?;
    let pane = att.pane;
    let mut hooks = Hooks {
        interrupt: Some(env.interrupt),
        ..Hooks::default()
    };
    let (after, max) = (a.after, a.max);
    let answer = att.call(
        |call| ControlMsg::CommandsRequest {
            call,
            pane,
            after,
            max,
        },
        &mut hooks,
    )?;
    let Some(json) = commands_json(&answer) else {
        return Err(super::capture::unexpected());
    };
    let ControlMsg::CommandsReply { records, .. } = answer else {
        return Err(super::capture::unexpected());
    };
    if a.json {
        control::print_json(con.out, &json);
    } else {
        for r in &records {
            let _ = writeln!(con.out, "{}", record_line(r));
        }
        let _ = con.out.flush();
    }
    Ok(exit_code::SUCCESS)
}
