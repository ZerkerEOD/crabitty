//! Claude Code session files (remote-sessions spec 17.2, 17.3):
//! `~/.claude/projects/<project dir>/<session id>.jsonl`, one JSON record per
//! line.
//!
//! **Unverified** (see the README's list): the record shapes below are
//! written by hand from the format as publicly described, not checked
//! against a real file (the owner's transcripts are private and were not
//! read). What was checked on this machine: the installed CLI (2.1.319)
//! names transcripts `<session id>.jsonl` under a `projects` directory of
//! its configuration directory, and its hook input carries
//! `transcript_path`. Everything about the records themselves is behind
//! this one parser, pinned to `tests/fixtures/claude/*.jsonl`.
//!
//! Records used: `type` = `user` or `assistant` with `message.content`
//! either a string or a list of blocks (`text`, `thinking`, `tool_use`
//! with `name` and `input`, `tool_result` with `content` as a string or
//! text blocks and `is_error`); `summary` (`summary`); `system`
//! (`content`). Every record may carry `timestamp` (RFC 3339),
//! `sessionId` and `cwd`. Other types are unknown and counted.

use serde_json::Value;

use crate::transcript::{Draft, Kind, Meta, Parsed, Role, summarise_input};

fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Array(a) => {
            let parts: Vec<&str> = a
                .iter()
                .filter_map(|b| match b.get("type").and_then(Value::as_str) {
                    Some("text") => b.get("text").and_then(Value::as_str),
                    _ => None,
                })
                .collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

fn blocks(role: Role, content: &Value, time: Option<u64>) -> Vec<Draft> {
    let mut out = Vec::new();
    match content {
        Value::String(s) => {
            if !s.trim().is_empty() {
                out.push(Draft::new(role, Kind::Text, s, time));
            }
        }
        Value::Array(list) => {
            for b in list.iter().take(256) {
                let ty = b.get("type").and_then(Value::as_str).unwrap_or("");
                match ty {
                    "text" => {
                        if let Some(t) = b.get("text").and_then(Value::as_str)
                            && !t.trim().is_empty()
                        {
                            out.push(Draft::new(role, Kind::Text, t, time));
                        }
                    }
                    "thinking" => {
                        if let Some(t) = b.get("thinking").and_then(Value::as_str)
                            && !t.trim().is_empty()
                        {
                            out.push(Draft::new(role, Kind::Thinking, t, time));
                        }
                    }
                    "tool_use" => {
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let input = b.get("input").cloned().unwrap_or(Value::Null);
                        out.push(
                            Draft::new(
                                Role::Assistant,
                                Kind::ToolCall,
                                &summarise_input(&input, 2048),
                                time,
                            )
                            .tool(name),
                        );
                    }
                    "tool_result" => {
                        let mut t = b.get("content").and_then(text_of).unwrap_or_default();
                        if b.get("is_error").and_then(Value::as_bool) == Some(true) {
                            t.insert_str(0, "error: ");
                        }
                        out.push(Draft::new(Role::Tool, Kind::ToolResult, &t, time));
                    }
                    // Images and other blocks: nothing to show as text.
                    _ => {}
                }
            }
        }
        _ => {}
    }
    out
}

/// Parses one line of a Claude Code session file.
pub fn parse_line(line: &[u8]) -> (Parsed, Meta) {
    let Ok(v) = serde_json::from_slice::<Value>(line) else {
        return (Parsed::Malformed, Meta::default());
    };
    let Value::Object(o) = &v else {
        return (Parsed::Malformed, Meta::default());
    };
    let time = o
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(crate::time::parse_rfc3339);
    let meta = Meta {
        time_ms: time,
        session_id: o
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|s| crate::sanitize::valid_session_id(s))
            .map(str::to_owned),
        cwd: o
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| crate::sanitize::valid_agent_path(s))
            .map(str::to_owned),
    };
    let Some(ty) = o.get("type").and_then(Value::as_str) else {
        return (Parsed::Malformed, meta);
    };
    let parsed = match ty {
        "user" | "assistant" => {
            let role = if ty == "user" {
                Role::User
            } else {
                Role::Assistant
            };
            match o.get("message").and_then(|m| m.get("content")) {
                Some(c) => Parsed::Entries(blocks(role, c, time)),
                None => Parsed::Malformed,
            }
        }
        "summary" => match o.get("summary").and_then(Value::as_str) {
            Some(s) => Parsed::Entries(vec![Draft::new(
                Role::System,
                Kind::Text,
                &format!("Summary: {s}"),
                time,
            )]),
            None => Parsed::Malformed,
        },
        "system" => match o.get("content").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => {
                Parsed::Entries(vec![Draft::new(Role::System, Kind::Text, s, time)])
            }
            _ => Parsed::Entries(Vec::new()),
        },
        _ => Parsed::Unknown,
    };
    (parsed, meta)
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
    fn user_assistant_and_tools() {
        let e = entries(
            r#"{"type":"user","message":{"role":"user","content":"fix the build"},"timestamp":"2026-11-17T09:30:00Z","sessionId":"abc-1","cwd":"/w"}"#,
        );
        assert_eq!(e.len(), 1);
        assert_eq!((e[0].role, e[0].kind), (Role::User, Kind::Text));
        assert_eq!(e[0].text, "fix the build");
        assert!(e[0].time_ms.is_some());
        let e = entries(
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"Running it."},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo build"}}]}}"#,
        );
        assert_eq!(e.len(), 3);
        assert_eq!(e[0].kind, Kind::Thinking);
        assert_eq!(e[2].kind, Kind::ToolCall);
        assert_eq!(e[2].tool.as_deref(), Some("Bash"));
        assert_eq!(e[2].text, "command: cargo build");
        let e = entries(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"ok"}],"is_error":true}]}}"#,
        );
        assert_eq!((e[0].role, e[0].kind), (Role::Tool, Kind::ToolResult));
        assert_eq!(e[0].text, "error: ok");
    }

    #[test]
    fn meta_is_validated() {
        let (_, m) = parse_line(
            br#"{"type":"user","message":{"content":"x"},"sessionId":"../../etc","cwd":"rel"}"#,
        );
        assert_eq!(m, Meta::default());
        let (_, m) = parse_line(br#"{"type":"zz","sessionId":"s_1","cwd":"/home/u/p"}"#);
        assert_eq!(m.session_id.as_deref(), Some("s_1"));
        assert_eq!(m.cwd.as_deref(), Some("/home/u/p"));
    }

    #[test]
    fn unknown_and_malformed() {
        assert_eq!(
            parse_line(br#"{"type":"file-history-snapshot"}"#).0,
            Parsed::Unknown
        );
        for bad in [&b"not json"[..], b"[1,2]", b"{}", br#"{"type":"user"}"#] {
            assert_eq!(parse_line(bad).0, Parsed::Malformed, "{bad:?}");
        }
    }
}
