//! Codex rollouts (remote-sessions spec 17.2, 17.3):
//! `~/.codex/sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl`, one JSON record
//! per line, `{"timestamp", "type", "payload"}`.
//!
//! **Unverified** (see the README's list): written by hand from the format
//! as publicly described, not checked against a real rollout. What was
//! checked on this machine (strings of the installed `codex-cli` 0.163.0
//! binary, no session run): the record types `session_meta`,
//! `response_item`, `event_msg`, `turn_context`, `compacted`, and the
//! `rollout-` file prefix with a `.jsonl` suffix. The same binary also
//! carries compressed rollouts (`.jsonl.zst`) and a `migrate-rollouts`
//! command to a "paginated thread history", so newer sessions may not be
//! plain JSON-lines files at all; those are not read.
//!
//! Records used: `session_meta` (`payload.id`, `payload.cwd`: meta only);
//! `response_item` with `payload.type` = `message` (`role`, `content`
//! blocks with `text`), `function_call` (`name`, `arguments` as a JSON
//! string), `function_call_output` (`output` as a string or
//! `{content}`), `reasoning` (`summary` blocks with `text`). Other record
//! types are unknown; `event_msg` repeats what `response_item` says and is
//! ignored the same way.

use serde_json::Value;

use crate::transcript::{Draft, Kind, Meta, Parsed, Role, summarise_input};

fn texts(v: Option<&Value>) -> String {
    let Some(Value::Array(a)) = v else {
        return String::new();
    };
    a.iter()
        .take(256)
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

fn response_item(p: &serde_json::Map<String, Value>, time: Option<u64>) -> Parsed {
    match p.get("type").and_then(Value::as_str) {
        Some("message") => {
            let role = match p.get("role").and_then(Value::as_str) {
                Some("user") => Role::User,
                Some("assistant") => Role::Assistant,
                Some("system" | "developer") => Role::System,
                _ => return Parsed::Malformed,
            };
            let t = texts(p.get("content"));
            if t.trim().is_empty() {
                Parsed::Entries(Vec::new())
            } else {
                Parsed::Entries(vec![Draft::new(role, Kind::Text, &t, time)])
            }
        }
        Some("function_call" | "custom_tool_call" | "local_shell_call") => {
            let name = p.get("name").and_then(Value::as_str).unwrap_or("tool");
            // `arguments` is JSON in a string; `input` a raw string; a local
            // shell call names its command in `action`.
            let input = match (p.get("arguments"), p.get("input"), p.get("action")) {
                (Some(Value::String(s)), _, _) => {
                    serde_json::from_str::<Value>(s).unwrap_or_else(|_| Value::String(s.clone()))
                }
                (_, Some(v), _) | (_, _, Some(v)) => v.clone(),
                _ => Value::Null,
            };
            Parsed::Entries(vec![
                Draft::new(
                    Role::Assistant,
                    Kind::ToolCall,
                    &summarise_input(&input, 2048),
                    time,
                )
                .tool(name),
            ])
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            let out = match p.get("output") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Object(o)) => o
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                _ => String::new(),
            };
            Parsed::Entries(vec![Draft::new(Role::Tool, Kind::ToolResult, &out, time)])
        }
        Some("reasoning") => {
            let t = texts(p.get("summary"));
            if t.trim().is_empty() {
                Parsed::Entries(Vec::new())
            } else {
                Parsed::Entries(vec![Draft::new(Role::Assistant, Kind::Thinking, &t, time)])
            }
        }
        Some(_) => Parsed::Unknown,
        None => Parsed::Malformed,
    }
}

/// Parses one line of a Codex rollout.
pub fn parse_line(line: &[u8]) -> (Parsed, Meta) {
    let Ok(Value::Object(o)) = serde_json::from_slice::<Value>(line) else {
        return (Parsed::Malformed, Meta::default());
    };
    let time = o
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(crate::time::parse_rfc3339);
    let (Some(ty), Some(Value::Object(p))) =
        (o.get("type").and_then(Value::as_str), o.get("payload"))
    else {
        return (Parsed::Malformed, Meta::default());
    };
    match ty {
        "session_meta" => {
            let meta = Meta {
                time_ms: time,
                session_id: p
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| crate::sanitize::valid_session_id(s))
                    .map(str::to_owned),
                cwd: p
                    .get("cwd")
                    .and_then(Value::as_str)
                    .filter(|s| crate::sanitize::valid_agent_path(s))
                    .map(str::to_owned),
            };
            (Parsed::Entries(Vec::new()), meta)
        }
        "response_item" => (
            response_item(p, time),
            Meta {
                time_ms: time,
                ..Meta::default()
            },
        ),
        _ => (
            Parsed::Unknown,
            Meta {
                time_ms: time,
                ..Meta::default()
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(line: &str) -> Vec<Draft> {
        match parse_line(line.as_bytes()).0 {
            Parsed::Entries(e) => e,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn messages_calls_and_outputs() {
        let e = entries(
            r#"{"timestamp":"2026-11-17T09:30:00.5Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"add tests"}]}}"#,
        );
        assert_eq!(
            (e[0].role, e[0].kind, e[0].text.as_str()),
            (Role::User, Kind::Text, "add tests")
        );
        assert_eq!(e[0].time_ms.map(|t| t % 1000), Some(500));
        let e = entries(
            r#"{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"bash\",\"-lc\",\"ls\"]}","call_id":"c1"}}"#,
        );
        assert_eq!(e[0].tool.as_deref(), Some("shell"));
        assert_eq!(e[0].text, "command: bash -lc ls");
        let e = entries(
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"a\nb"}}"#,
        );
        assert_eq!((e[0].kind, e[0].text.as_str()), (Kind::ToolResult, "a\nb"));
        let e = entries(
            r#"{"type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"plan"}]}}"#,
        );
        assert_eq!(e[0].kind, Kind::Thinking);
    }

    #[test]
    fn meta_unknown_malformed() {
        let (p, m) = parse_line(
            br#"{"type":"session_meta","payload":{"id":"0199-aa","cwd":"/home/u/w","originator":"x"}}"#,
        );
        assert_eq!(p, Parsed::Entries(Vec::new()));
        assert_eq!(m.session_id.as_deref(), Some("0199-aa"));
        assert_eq!(m.time_ms, None);
        let (_, m) = parse_line(
            br#"{"timestamp":"2026-11-17T09:30:00Z","type":"session_meta","payload":{"id":"a"}}"#,
        );
        assert_eq!(m.time_ms, Some(1_794_907_800_000));
        assert_eq!(
            parse_line(br#"{"type":"event_msg","payload":{}}"#).0,
            Parsed::Unknown
        );
        assert_eq!(
            parse_line(br#"{"type":"response_item","payload":{"type":"web_search_call"}}"#).0,
            Parsed::Unknown
        );
        for bad in [
            &b""[..],
            b"{",
            br#"{"type":"response_item"}"#,
            br#"{"type":"response_item","payload":{"type":"message","role":"x"}}"#,
        ] {
            assert_eq!(parse_line(bad).0, Parsed::Malformed, "{bad:?}");
        }
    }
}
