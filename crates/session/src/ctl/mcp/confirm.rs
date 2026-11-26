//! `--confirm`: before a write tool goes to the daemon, a question in the
//! MCP client, for a request of the stateless revision whose own `_meta`
//! says the client can show a form. The answer comes back on a new
//! `tools/call` with the same tool and arguments, the `requestState` of
//! the question and `inputResponses.confirm`. Only `accept` with `allow`
//! true goes on, and then the daemon's prompt follows as always: this
//! question is extra, never a reason to skip or shorten that prompt.

use serde_json::{Map, Value, json};

use super::state::{self, StateError, StateKey};
use super::tools::Call;

/// The key of the one question in `inputRequests` and `inputResponses`.
const KEY: &str = "confirm";
/// How many bytes of the text the question shows at most.
const SHOWN_MAX: usize = 512;

/// What to do with a write.
pub(crate) enum Decision {
    /// Ask: this `InputRequiredResult` (without `_meta`).
    Ask(Value),
    /// Refused here, nothing sent: this error (name, message).
    Refuse(&'static str, String),
    /// The person allowed it: on to the daemon.
    Go,
}

/// Where a write goes, in words.
fn place(call: &Call) -> String {
    match call.target() {
        Some(t) => format!("pane target {t}"),
        None => "the active pane of the default session".into(),
    }
}

/// `b` for a person: the approval prompt's rendering of bytes, the first
/// [`SHOWN_MAX`] bytes only, with a stated count when cut.
fn shown(b: &[u8]) -> String {
    let mut cut = b.len().min(SHOWN_MAX);
    if let Ok(s) = std::str::from_utf8(b) {
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
    }
    let mut out = crabitty_session_proto::control::shown_bytes(&b[..cut]);
    if cut < b.len() {
        out.push_str(&format!(
            " (cut: the first {cut} of {} bytes are shown)",
            b.len()
        ));
    }
    out
}

/// The question's text for a write.
pub(crate) fn question(call: &Call) -> String {
    let again = "Unless this server may already type into that pane without asking, a person at the session is asked again before anything is typed.";
    match call {
        Call::Send {
            text, paste, enter, ..
        } => {
            let mut b = text.as_bytes().to_vec();
            if *enter && !*paste {
                b.push(b'\r');
            }
            let how = match (*paste, *enter) {
                (true, true) => " as a paste, then press Enter",
                (true, false) => " as a paste",
                _ => "",
            };
            format!(
                "Type this into {}{how}? {} bytes: {}. {again}",
                place(call),
                b.len(),
                shown(&b)
            )
        }
        Call::Run { command, .. } => format!(
            "Run this command line in {}? {}. {again}",
            place(call),
            shown(command.as_bytes())
        ),
        _ => String::new(),
    }
}

fn ask(key: &StateKey, now_ms: u64, tool: &str, args: &Value, call: &Call) -> Decision {
    let Some(state) = state::issue(key, tool, args, now_ms) else {
        return Decision::Refuse("invalid", "the tool name is too long".into());
    };
    Decision::Ask(json!({
        "resultType": "input_required",
        "inputRequests": {
            KEY: {
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": question(call),
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            "allow": {
                                "type": "boolean",
                                "title": "Allow",
                                "description": "Allow this write. The session's own prompt still follows, unless this server may already type into that pane without asking.",
                                "default": false,
                            },
                        },
                        "required": ["allow"],
                    },
                },
            },
        },
        "requestState": state,
    }))
}

/// Decides on a write tool's call: `params` of the `tools/call`, `args` its
/// arguments (already read into `call`).
pub(crate) fn decide(
    key: &StateKey,
    now_ms: u64,
    tool: &str,
    args: &Value,
    call: &Call,
    params: &Map<String, Value>,
) -> Decision {
    let answers = params.get("inputResponses");
    let Some(st) = params.get("requestState") else {
        if answers.is_some() {
            return Decision::Refuse(
                "invalid",
                "the answer came without the requestState of its question; nothing was sent".into(),
            );
        }
        return ask(key, now_ms, tool, args, call);
    };
    let Value::String(st) = st else {
        return Decision::Refuse(
            "invalid",
            "requestState is not the text this server gave; nothing was sent".into(),
        );
    };
    if let Err(e) = state::check(key, st, tool, args, now_ms) {
        let why = match e {
            StateError::Encoding | StateError::Mac => {
                "requestState is not one this server gave, or it was changed"
            }
            StateError::Lapsed => "the question is older than two minutes; ask again",
            StateError::Tool => "requestState belongs to another tool",
            StateError::Arguments => "requestState belongs to other arguments",
        };
        return Decision::Refuse("invalid", format!("{why}; nothing was sent"));
    }
    let Some(answers) = answers else {
        return ask(key, now_ms, tool, args, call);
    };
    let Value::Object(answers) = answers else {
        return Decision::Refuse(
            "invalid",
            "inputResponses is not an object; nothing was sent".into(),
        );
    };
    let Some(answer) = answers.get(KEY) else {
        return ask(key, now_ms, tool, args, call);
    };
    let action = answer.get("action").and_then(Value::as_str);
    match action {
        Some("accept") => {
            let allow = answer
                .get("content")
                .and_then(|c| c.get("allow"))
                .and_then(Value::as_bool);
            if allow == Some(true) {
                Decision::Go
            } else {
                Decision::Refuse(
                    "denied",
                    "the person did not allow it in the MCP client; nothing was sent".into(),
                )
            }
        }
        Some("decline" | "cancel") => Decision::Refuse(
            "denied",
            "the person declined in the MCP client; nothing was sent".into(),
        ),
        _ => Decision::Refuse(
            "invalid",
            "the answer's action is not accept, decline or cancel; nothing was sent".into(),
        ),
    }
}
