//! Demo mode: scripted agent sessions, transcripts and one permission
//! request, for trying the interface without an agent (the `demo` setting
//! or a read-write client's `demo{on}`). Demo sessions have no pane: no
//! prompt or permission answer ever reaches a program; answering the demo
//! permission request only closes it.

use crate::registry::{AgentSession, Registry, Tail};
use crate::schema::{Agent, Kind, Role, State};
use crate::transcript::{Draft, Format};

/// The demo sessions' ids.
pub const IDS: [(Agent, &str); 2] = [(Agent::Claude, "demo-claude"), (Agent::Codex, "demo-codex")];

/// The demo permission request: (session key, tool, what it would do).
pub fn permission() -> (String, String, String) {
    (
        crate::registry::key(Agent::Claude, IDS[0].1),
        "Bash".into(),
        "command: cargo test --workspace".into(),
    )
}

fn script(agent: Agent) -> Vec<Draft> {
    let d = |role, kind, text: &str| Draft::new(role, kind, text, None);
    match agent {
        Agent::Claude => vec![
            d(
                Role::User,
                Kind::Text,
                "The parser tests fail on Windows line endings. Fix them.",
            ),
            d(
                Role::Assistant,
                Kind::Thinking,
                "Look at how lines are split first.",
            ),
            d(
                Role::Assistant,
                Kind::Text,
                "I'll read the line splitter and its tests.",
            ),
            d(Role::Assistant, Kind::ToolCall, "file_path: src/lines.rs").tool("Read"),
            d(
                Role::Tool,
                Kind::ToolResult,
                "pub fn split(s: &str) -> Vec<&str> {\n    s.split('\\n').collect()\n}",
            ),
            d(
                Role::Assistant,
                Kind::Text,
                "A trailing carriage return stays on every line. I'll strip it and add a test.",
            ),
            d(Role::Assistant, Kind::ToolCall, "file_path: src/lines.rs").tool("Edit"),
            d(
                Role::Assistant,
                Kind::Text,
                "Now I'd like to run the whole test suite.",
            ),
        ],
        Agent::Codex => vec![
            d(
                Role::User,
                Kind::Text,
                "Summarise what changed in the last three commits.",
            ),
            d(
                Role::Assistant,
                Kind::ToolCall,
                "command: git log -3 --stat",
            )
            .tool("shell"),
            d(
                Role::Tool,
                Kind::ToolResult,
                " src/lines.rs | 4 +++-\n tests/lines.rs | 12 ++++++++++++",
            ),
            d(
                Role::Assistant,
                Kind::Text,
                "Three commits: the line splitter now strips carriage returns, with a new test file.",
            ),
        ],
        // No scripted session: `IDS` has the two agents whose transcripts
        // the plugin reads.
        Agent::Copilot | Agent::Opencode | Agent::Antigravity | Agent::Other => Vec::new(),
    }
}

/// Adds the demo sessions.
pub fn populate(reg: &mut Registry, now_ms: u64) {
    for (agent, id) in IDS {
        let s: &mut AgentSession = reg.entry(agent, id, now_ms);
        s.demo = true;
        s.cwd = Some("/home/demo/parser".into());
        s.title = format!("{} demo", agent.title());
        s.state = match agent {
            Agent::Claude => State::Permission,
            Agent::Codex => State::Waiting,
            Agent::Copilot | Agent::Opencode | Agent::Antigravity | Agent::Other => State::Working,
        };
        let mut t = Tail::new(String::new(), Format::Claude);
        t.failed = true; // nothing to poll
        t.ring.push(script(agent));
        s.tail = Some(t);
        s.updated_ms = now_ms;
    }
}

/// Removes the demo sessions; returns their keys.
pub fn clear(reg: &mut Registry) -> Vec<String> {
    let keys: Vec<String> = reg
        .sessions
        .values()
        .filter(|s| s.demo)
        .map(|s| s.key.clone())
        .collect();
    for k in &keys {
        reg.sessions.remove(k);
    }
    keys
}
