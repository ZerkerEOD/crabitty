//! The parsers pinned to the hand-written fixtures (remote-sessions spec
//! 17.3: "Parsers are pinned to fixture files"; `tests/fixtures/README.md`
//! says how they were written).

use std::path::{Path, PathBuf};

use crabitty_plugin_agents::hook::{self, Event};
use crabitty_plugin_agents::registry::Tail;
use crabitty_plugin_agents::schema::{Agent, Entry, Kind, Role};
use crabitty_plugin_agents::transcript::{Format, MAX_TEXT};

fn fixture(p: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(p)
}

fn tail_of(p: &str, format: Format) -> Tail {
    let bytes = std::fs::read(fixture(p)).unwrap();
    let mut t = Tail::new(p.into(), format);
    // In odd-sized appends, as a file grows.
    for chunk in bytes.chunks(97) {
        t.feed(chunk);
    }
    t
}

fn shape(e: &Entry) -> (Role, Kind, Option<&str>) {
    (e.role, e.kind, e.tool.as_deref())
}

#[test]
fn claude_session_file() {
    let t = tail_of("claude/session.jsonl", Format::Claude);
    let e: Vec<&Entry> = t.ring.since(0).collect();
    let shapes: Vec<_> = e.iter().map(|e| shape(e)).collect();
    assert_eq!(
        shapes,
        vec![
            (Role::System, Kind::Text, None),
            (Role::User, Kind::Text, None),
            (Role::Assistant, Kind::Thinking, None),
            (Role::Assistant, Kind::Text, None),
            (Role::Assistant, Kind::ToolCall, Some("Read")),
            (Role::Tool, Kind::ToolResult, None),
            (Role::Assistant, Kind::ToolCall, Some("Bash")),
            (Role::Tool, Kind::ToolResult, None),
            (Role::System, Kind::Text, None),
            (Role::Assistant, Kind::Text, None),
        ]
    );
    assert_eq!(e[0].text, "Summary: Fix Windows line endings in the parser");
    assert_eq!(e[4].text, "file_path: /home/user/parser/src/lines.rs");
    assert_eq!(e[6].text, "command: cargo test --workspace");
    assert!(e[7].text.starts_with("error: test result: FAILED"));
    assert_eq!(e[1].time_ms, Some(1_794_907_800_000));
    assert_eq!(e[2].time_ms, Some(1_794_907_802_500));
    assert_eq!((t.ring.unknown, t.ring.malformed), (1, 1));
    assert_eq!(
        t.offset,
        std::fs::metadata(fixture("claude/session.jsonl"))
            .unwrap()
            .len()
    );
}

#[test]
fn codex_rollout_file() {
    let t = tail_of("codex/rollout.jsonl", Format::Codex);
    let e: Vec<&Entry> = t.ring.since(0).collect();
    let shapes: Vec<_> = e.iter().map(|e| shape(e)).collect();
    assert_eq!(
        shapes,
        vec![
            (Role::User, Kind::Text, None),
            (Role::Assistant, Kind::Thinking, None),
            (Role::Assistant, Kind::ToolCall, Some("shell")),
            (Role::Tool, Kind::ToolResult, None),
            (Role::Assistant, Kind::Text, None),
        ]
    );
    assert_eq!(e[2].text, "command: git log -3 --stat");
    assert_eq!(
        e[4].text,
        "Three commits: carriage returns are now stripped."
    );
    // turn_context and two event_msg records.
    assert_eq!((t.ring.unknown, t.ring.malformed), (3, 0));
}

#[test]
fn hostile_transcripts_become_plain_capped_text() {
    let t = tail_of("claude/hostile.jsonl", Format::Claude);
    let e: Vec<&Entry> = t.ring.since(0).collect();
    for x in &e {
        assert!(
            !x.text
                .chars()
                .any(|c| (c.is_control() && c != '\n' && c != '\t')
                    || ('\u{202a}'..='\u{202e}').contains(&c)
                    || ('\u{2066}'..='\u{2069}').contains(&c)),
            "{:?}",
            x.text
        );
        assert!(x.text.len() <= MAX_TEXT);
    }
    assert_eq!(e[0].text, "]0;pwned[2J[31mred[0m text");
    // Markup stays literal text: nothing renders it.
    assert!(e[1].text.starts_with("<b>bold</b> **md**"));
    assert_eq!(e[2].tool.as_deref(), Some("Bash[2J rm"));
    assert!(e[2].text.contains("$(id)"), "kept as text, never run");
    assert!(e[3].text.len() <= MAX_TEXT && e[3].text.ends_with('\u{2026}'));
    assert_eq!(e[4].text, "nulbyte");
}

fn hook_fixture(name: &str) -> Vec<u8> {
    std::fs::read(fixture(&format!("hooks/{name}"))).unwrap()
}

#[test]
fn claude_hook_payloads() {
    let cases = [
        ("claude-session-start.json", Event::SessionStart),
        ("claude-user-prompt-submit.json", Event::UserPromptSubmit),
        ("claude-notification.json", Event::Notification),
        ("claude-permission-request.json", Event::PermissionRequest),
        ("claude-stop.json", Event::Stop),
        ("claude-session-end.json", Event::SessionEnd),
    ];
    for (file, ev) in cases {
        let e = hook::parse("claude", &["claude".into()], &hook_fixture(file)).unwrap();
        assert_eq!(e.agent, Agent::Claude);
        assert_eq!(e.event, ev, "{file}");
        assert_eq!(e.session_id, "5f2c1d7e-8a9b-4c3d-9e0f-1a2b3c4d5e6f");
        assert_eq!(e.cwd.as_deref(), Some("/home/user/parser"));
        assert!(e.transcript_path.as_deref().unwrap().ends_with(".jsonl"));
    }
    let p = hook::parse(
        "claude",
        &[],
        &hook_fixture("claude-permission-request.json"),
    )
    .unwrap();
    assert_eq!(p.tool.as_deref(), Some("Bash"));
    assert_eq!(
        p.input_summary.as_deref(),
        Some("command: cargo test --workspace")
    );
    let n = hook::parse("claude", &[], &hook_fixture("claude-notification.json")).unwrap();
    assert_eq!(
        n.message.as_deref(),
        Some("Claude needs your permission to use Bash")
    );
}

#[test]
fn codex_notify_payload() {
    let json = String::from_utf8(hook_fixture("codex-notify.json")).unwrap();
    let e = hook::parse("codex", &["codex".into(), json.trim().into()], b"").unwrap();
    assert_eq!((e.agent, e.event), (Agent::Codex, Event::TurnComplete));
    assert_eq!(e.session_id, "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b");
    assert_eq!(
        e.message.as_deref(),
        Some("Three commits: carriage returns are now stripped.")
    );
    assert!(hook::parse("nope", &[], b"{}").is_err());
}
