//! Hook calls (remote-sessions spec 16.3, 17.4): what an agent's hook
//! program sends through `<launcher> hook <plugin-id> <agent>` and what
//! the plugin answers.
//!
//! **Claude Code** (hook name `claude`): the event JSON on standard input.
//! Checked against the installed CLI (2.1.319, strings of its bundled
//! code; the documentation itself was not reachable offline): every event
//! carries `session_id`, `transcript_path`, `cwd`, `permission_mode` and
//! `hook_event_name`; `PermissionRequest` adds `tool_name`, `tool_input`
//! and `permission_suggestions`; `Notification` adds `message`, `title`
//! and `notification_type`; `UserPromptSubmit` adds `prompt`; `Stop` adds
//! `last_assistant_message`; `SessionEnd` adds `reason`; `SessionStart`
//! adds `source`. A `PermissionRequest` hook answers on standard output
//! with `{"hookSpecificOutput": {"hookEventName": "PermissionRequest",
//! "decision": {"behavior": "allow"}}}` or `"behavior": "deny"` with an
//! optional `message` (the CLI's own output schema); no output is no
//! decision.
//!
//! **Codex** (hook name `codex`): its `notify` program setting runs a
//! program with a JSON argument appended; the payload of the hook call is
//! that last argument (standard input as a fall-back).
//! **Unverified:** the argument convention (Codex documentation not
//! reachable offline); the installed `codex-cli` 0.163.0 names the
//! notification `agent-turn-complete` with the fields `thread-id`,
//! `turn-id`, `cwd`, `input-messages` and `last-assistant-message`.

use serde_json::Value;

use crate::sanitize;

/// Largest payload parsed (spec 16.3).
pub const MAX_PAYLOAD: usize = 1 << 20;

pub use crate::schema::Agent;

/// The hook events the plugin acts on (spec 17.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The agent session started (or resumed).
    SessionStart,
    /// The user submitted a prompt: the agent is working.
    UserPromptSubmit,
    /// The agent needs attention.
    Notification,
    /// The turn finished: the agent waits for input.
    Stop,
    /// The agent session ended.
    SessionEnd,
    /// The agent asks for permission to use a tool.
    PermissionRequest,
    /// Codex finished a turn.
    TurnComplete,
    /// Any other event (status only, ignored).
    Other(String),
}

/// A parsed hook call; every string sanitised and capped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookEvent {
    /// Which agent.
    pub agent: Agent,
    /// What happened.
    pub event: Event,
    /// The agent's session id (checked by [`sanitize::valid_session_id`]).
    pub session_id: String,
    /// The agent's transcript file, when it named a usable path.
    pub transcript_path: Option<String>,
    /// Working directory, when a usable path.
    pub cwd: Option<String>,
    /// Tool of a permission request (one line, at most 64 bytes).
    pub tool: Option<String>,
    /// What the tool would do (one line, at most 512 bytes).
    pub input_summary: Option<String>,
    /// A notification's text or the last assistant message (at most 1 KiB).
    pub message: Option<String>,
}

/// Why a payload was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookError {
    /// Over [`MAX_PAYLOAD`].
    TooLarge,
    /// Not a JSON object.
    NotJson,
    /// No event name.
    NoEvent,
    /// No usable session id.
    BadSession,
}

fn str_field<'a>(o: &'a serde_json::Map<String, Value>, k: &str) -> Option<&'a str> {
    o.get(k).and_then(Value::as_str)
}

fn path_field(o: &serde_json::Map<String, Value>, k: &str) -> Option<String> {
    str_field(o, k)
        .filter(|p| sanitize::valid_agent_path(p))
        .map(str::to_owned)
}

fn object(payload: &[u8]) -> Result<serde_json::Map<String, Value>, HookError> {
    if payload.len() > MAX_PAYLOAD {
        return Err(HookError::TooLarge);
    }
    match serde_json::from_slice::<Value>(payload) {
        Ok(Value::Object(o)) => Ok(o),
        _ => Err(HookError::NotJson),
    }
}

/// Parses a Claude Code hook payload.
pub fn parse_claude(payload: &[u8]) -> Result<HookEvent, HookError> {
    let o = object(payload)?;
    let name = str_field(&o, "hook_event_name").ok_or(HookError::NoEvent)?;
    let event = match name {
        "SessionStart" => Event::SessionStart,
        "UserPromptSubmit" => Event::UserPromptSubmit,
        "Notification" => Event::Notification,
        "Stop" => Event::Stop,
        "SessionEnd" => Event::SessionEnd,
        "PermissionRequest" => Event::PermissionRequest,
        other => Event::Other(sanitize::line(other, 64)),
    };
    let session_id = str_field(&o, "session_id")
        .filter(|s| sanitize::valid_session_id(s))
        .ok_or(HookError::BadSession)?
        .to_owned();
    let message = match &event {
        Event::Notification => str_field(&o, "message"),
        Event::Stop => str_field(&o, "last_assistant_message"),
        _ => None,
    }
    .map(|m| sanitize::line(m, 1024));
    Ok(HookEvent {
        agent: Agent::Claude,
        session_id,
        transcript_path: path_field(&o, "transcript_path"),
        cwd: path_field(&o, "cwd"),
        tool: (event == Event::PermissionRequest)
            .then(|| sanitize::line(str_field(&o, "tool_name").unwrap_or("tool"), 64)),
        input_summary: (event == Event::PermissionRequest).then(|| {
            crate::transcript::summarise_input(o.get("tool_input").unwrap_or(&Value::Null), 512)
        }),
        message,
        event,
    })
}

/// Parses a Codex `notify` call: the JSON is the last hook argument after
/// the agent's name, else standard input.
pub fn parse_codex(args: &[String], payload: &[u8]) -> Result<HookEvent, HookError> {
    let json = match args.last() {
        Some(a) if args.len() >= 2 && a.trim_start().starts_with('{') => a.as_bytes(),
        _ => payload,
    };
    let o = object(json)?;
    let ty = str_field(&o, "type").ok_or(HookError::NoEvent)?;
    let event = match ty {
        "agent-turn-complete" => Event::TurnComplete,
        other => Event::Other(sanitize::line(other, 64)),
    };
    let session_id = ["thread-id", "thread_id", "session-id", "session_id"]
        .iter()
        .find_map(|k| str_field(&o, k))
        .filter(|s| sanitize::valid_session_id(s))
        .ok_or(HookError::BadSession)?
        .to_owned();
    Ok(HookEvent {
        agent: Agent::Codex,
        session_id,
        transcript_path: None,
        cwd: path_field(&o, "cwd"),
        tool: None,
        input_summary: None,
        message: str_field(&o, "last-assistant-message").map(|m| sanitize::line(m, 1024)),
        event,
    })
}

/// Parses a call of hook `hook` (the manifest's hook names are the agents'
/// names).
pub fn parse(hook: &str, args: &[String], payload: &[u8]) -> Result<HookEvent, HookError> {
    match Agent::from_name(hook) {
        Some(Agent::Claude) => parse_claude(payload),
        Some(Agent::Codex) => parse_codex(args, payload),
        // The plugin installs no hook for the others (README).
        Some(Agent::Copilot | Agent::Opencode | Agent::Antigravity | Agent::Other) | None => {
            Err(HookError::NoEvent)
        }
    }
}

/// The reply that answers a Claude Code `PermissionRequest` (spec 17.4).
/// A deny carries a short reason the agent shows.
pub fn claude_decision(allow: bool) -> Vec<u8> {
    let decision = if allow {
        serde_json::json!({"behavior": "allow"})
    } else {
        serde_json::json!({
            "behavior": "deny",
            "message": "Denied from a watching client."
        })
    };
    serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PermissionRequest",
            "decision": decision,
        }
    })
    .to_string()
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_permission_request() {
        let p = br#"{"session_id":"s-1","transcript_path":"/h/.claude/projects/-w/s-1.jsonl","cwd":"/w","permission_mode":"default","hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{"command":"rm -rf build\u001b]0;x\u0007"},"permission_suggestions":[]}"#;
        let e = parse_claude(p).unwrap();
        assert_eq!(e.event, Event::PermissionRequest);
        assert_eq!(e.session_id, "s-1");
        assert_eq!(e.tool.as_deref(), Some("Bash"));
        assert_eq!(
            e.input_summary.as_deref(),
            Some("command: rm -rf build]0;x")
        );
        assert_eq!(e.cwd.as_deref(), Some("/w"));
        assert!(e.transcript_path.is_some());
    }

    #[test]
    fn claude_refusals_and_hostile_fields() {
        assert_eq!(parse_claude(b"[]"), Err(HookError::NotJson));
        assert_eq!(parse_claude(b"{}"), Err(HookError::NoEvent));
        assert_eq!(
            parse_claude(br#"{"hook_event_name":"Stop","session_id":"../x"}"#),
            Err(HookError::BadSession)
        );
        let e = parse_claude(
            br#"{"hook_event_name":"Stop","session_id":"a","transcript_path":"../../etc/passwd","cwd":"/a/../b"}"#,
        )
        .unwrap();
        assert_eq!((e.transcript_path, e.cwd), (None, None));
        let big = vec![b' '; MAX_PAYLOAD + 1];
        assert_eq!(parse_claude(&big), Err(HookError::TooLarge));
    }

    #[test]
    fn codex_notify_from_the_argument() {
        let json = r#"{"type":"agent-turn-complete","thread-id":"0199-x","turn-id":"1","cwd":"/w","input-messages":["hi"],"last-assistant-message":"done"}"#;
        let e = parse_codex(&["codex".into(), json.into()], b"").unwrap();
        assert_eq!(
            (e.agent, e.event.clone()),
            (Agent::Codex, Event::TurnComplete)
        );
        assert_eq!(e.message.as_deref(), Some("done"));
        // Standard input as a fall-back.
        let e = parse_codex(&["codex".into()], json.as_bytes()).unwrap();
        assert_eq!(e.session_id, "0199-x");
    }

    #[test]
    fn decision_shape() {
        let v: Value = serde_json::from_slice(&claude_decision(true)).unwrap();
        assert_eq!(
            v["hookSpecificOutput"]["hookEventName"],
            "PermissionRequest"
        );
        assert_eq!(v["hookSpecificOutput"]["decision"]["behavior"], "allow");
        let v: Value = serde_json::from_slice(&claude_decision(false)).unwrap();
        assert_eq!(v["hookSpecificOutput"]["decision"]["behavior"], "deny");
    }
}
