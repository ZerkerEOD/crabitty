//! Copilot CLI session files (`~/.copilot/session-state/<session
//! id>/events.jsonl`), one JSON record per line, of which only the head is
//! read: which session, which folder, when it began. Nothing of the
//! conversation is read, so there is no transcript for a client.
//!
//! **Unverified** (see the README's list): the record shapes come from the
//! types GitHub publishes in its Copilot SDK (MIT, read 2026-12-26); no
//! real file was seen. The reader takes what it finds: a head without a
//! `session.start` record is not understood, which the service counts and
//! goes on.
//!
//! Records used: `session.start` (`data.sessionId`, `data.startTime` as an
//! RFC 3339 time, `data.context.cwd`), `session.resume`
//! (`data.context.cwd`) and `session.context_changed` (`data.cwd`): the
//! last folder named is the session's.

use serde_json::Value;

use crate::sanitize;
use crate::transcript::{Lines, Meta};

/// The folder that holds one folder per session.
pub const SESSIONS: &str = "~/.copilot/session-state";
/// The file of a session's folder that is read.
pub const EVENTS: &str = "events.jsonl";

fn folder(v: Option<&Value>) -> Option<String> {
    v?.get("cwd")
        .and_then(Value::as_str)
        .filter(|c| sanitize::valid_agent_path(c))
        .map(str::to_owned)
}

/// What the head of a session's file says; `None` when no record that
/// starts a session is in it.
pub fn read_head(bytes: &[u8]) -> Option<Meta> {
    let mut meta: Option<Meta> = None;
    for line in Lines::default().push(bytes) {
        let Ok(Value::Object(o)) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let (Some(ty), Some(data)) = (
            o.get("type").and_then(Value::as_str),
            o.get("data").filter(|d| d.is_object()),
        ) else {
            continue;
        };
        match ty {
            "session.start" if meta.is_none() => {
                meta = Some(Meta {
                    session_id: data
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .filter(|s| sanitize::valid_session_id(s))
                        .map(str::to_owned),
                    cwd: folder(data.get("context")),
                    time_ms: data
                        .get("startTime")
                        .and_then(Value::as_str)
                        .and_then(crate::time::parse_rfc3339),
                });
            }
            "session.resume" | "session.context_changed" => {
                let at = if ty == "session.resume" {
                    folder(data.get("context"))
                } else {
                    folder(Some(data))
                };
                if let (Some(m), Some(c)) = (&mut meta, at) {
                    m.cwd = Some(c);
                }
            }
            _ => {}
        }
    }
    meta
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, a Copilot session would have no folder, the folder it was
    /// started in instead of the one it moved to, or no start time.
    #[test]
    fn the_head_names_the_session_its_folder_and_its_start() {
        let m = read_head(include_bytes!("../tests/fixtures/copilot/events.jsonl"))
            .expect("understood");
        assert_eq!(
            m.session_id.as_deref(),
            Some("3f0d8c52-7a41-4e0b-9c1e-5d2b7a9e6f10")
        );
        assert_eq!(m.cwd.as_deref(), Some("/home/user/parser/docs"));
        assert_eq!(m.time_ms, Some(1_794_907_800_000));
    }

    /// Broken, a hostile or foreign file would give an id with a path in
    /// it, a relative folder, or be taken for a session.
    #[test]
    fn hostile_heads_give_nothing_usable() {
        let m = read_head(include_bytes!("../tests/fixtures/copilot/hostile.jsonl"))
            .expect("it does start a session");
        assert_eq!(m, Meta::default());
        for bad in [
            &b""[..],
            b"not json\n",
            b"[]\n",
            b"{\"type\":\"session.start\"}\n",
            b"{\"type\":\"session.start\",\"data\":\"x\"}\n",
            b"{\"type\":\"session.context_changed\",\"data\":{\"cwd\":\"/w\"}}\n",
            // A record that is cut off (the head ends in it).
            b"{\"type\":\"session.start\",\"data\":{\"sessionId\":\"a\"}}",
        ] {
            assert_eq!(read_head(bad), None, "{:?}", String::from_utf8_lossy(bad));
        }
    }
}
