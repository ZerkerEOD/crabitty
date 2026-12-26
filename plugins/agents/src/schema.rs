//! The `agents` channel, schema 2 (remote-sessions spec 17.7; ADR 0121, 0167):
//! JSON messages, one per channel message (at most 64 KiB), each an object
//! with a `type`. The GUI plugin (`plugins/agents-ui`) compiles this same
//! file, so both sides agree by construction; mobile clients (Phase 7)
//! implement it from this file.
//!
//! Client to plugin: `hello`, `list`, `subscribe{agent_session, from}`,
//! `unsubscribe{agent_session}`, `decide{id, allow}`, `prompt{agent_session,
//! text}`, `spawn{agent, session, cwd}`, `install_preview{agent, remove}`,
//! `install_apply{agent, remove, token}`, `demo{on}`. The plugin acts on
//! `decide`, `prompt`, `spawn`, `install_apply` and `demo` only from a
//! read-write client; the host drops everything a read-only client sends
//! on an `observe` channel before the plugin sees it, and the plugin checks
//! the role again.
//!
//! Plugin to client: `hello{schema, read_only, demo}`, `sessions{sessions}`,
//! `status{session}`, `transcript{agent_session, from, entries, more}`,
//! `permission{id, agent_session, tool, input_summary, expires_ms}`,
//! `permission_closed{id, outcome}`, `install_diff{...}`,
//! `result{op, ok, message}`.
//!
//! Every string the plugin sends that came from an agent is sanitised
//! (plain text, no controls, capped): receivers show it as text and never
//! interpret it as markup.
//!
//! **Schemas.** Schema 1 knows two agents, [`Agent::Claude`] and
//! [`Agent::Codex`]; a client built for it cannot decode a row of another
//! one and would drop the whole list. So a channel is schema 1 until its
//! client says `hello{schema: 2}`, and until then rows of other agents are
//! left out ([`Agent::in_schema_1`]). From schema 2 on an agent a client
//! does not know reads as [`Agent::Other`], and `agent_name` keeps its
//! name, so a later agent needs no new schema.
//!
//! This file depends on `serde` and `serde_json` only.

use serde::{Deserialize, Serialize};

/// The schema version (`[[channel]] schema`).
pub const SCHEMA: u16 = 2;
/// The schema of a client that has not said another one.
pub const SCHEMA_FIRST: u16 = 1;
/// Largest message either side sends (the channel's cap, spec 6.12).
pub const MAX_MESSAGE: usize = 64 << 10;
/// Most sessions in one `sessions` message.
pub const MAX_SESSIONS: usize = 256;
/// Longest prompt a client may send.
pub const MAX_PROMPT: usize = 16 << 10;

/// Which agent program.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Agent {
    /// Claude Code.
    #[default]
    Claude,
    /// Codex CLI.
    Codex,
    /// GitHub Copilot CLI.
    Copilot,
    /// opencode.
    Opencode,
    /// Google Antigravity's terminal command, `agy`.
    #[serde(rename = "agy")]
    Antigravity,
    /// An agent this build does not know by name: one a newer peer sent,
    /// or a program of the `also_count` setting.
    /// [`SessionView::agent_name`] says which.
    #[serde(other)]
    Other,
}

impl Agent {
    /// Every agent known by name.
    pub const KNOWN: [Self; 5] = [
        Self::Claude,
        Self::Codex,
        Self::Copilot,
        Self::Opencode,
        Self::Antigravity,
    ];

    /// Whether a client of schema 1 can decode it.
    pub fn in_schema_1(self) -> bool {
        matches!(self, Self::Claude | Self::Codex)
    }

    /// The hook name and the program's basename ([`Self::Other`] has
    /// neither: `other` only fills the place).
    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Copilot => "copilot",
            Self::Opencode => "opencode",
            Self::Antigravity => "agy",
            Self::Other => "other",
        }
    }

    /// From a hook or program name. A program name may carry the
    /// endings Windows gives programs and command scripts (`claude.exe`,
    /// `codex.cmd`, `claude.bat`), in any case.
    pub fn from_name(s: &str) -> Option<Self> {
        let lower = s.to_ascii_lowercase();
        let base = [".exe", ".cmd", ".bat"]
            .iter()
            .find_map(|e| lower.strip_suffix(e))
            .unwrap_or(&lower);
        Self::KNOWN.into_iter().find(|a| a.name() == base)
    }

    /// The name shown to people.
    pub fn title(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Copilot => "Copilot CLI",
            Self::Opencode => "opencode",
            Self::Antigravity => "Antigravity",
            Self::Other => "Agent",
        }
    }
}

/// Who produced a transcript entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The person at the keyboard (or a prompt the agent was given).
    User,
    /// The agent's model.
    Assistant,
    /// A tool's result.
    Tool,
    /// The agent program itself (summaries, notices).
    System,
}

/// What a transcript entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Prose.
    Text,
    /// The agent called a tool (`text` summarises the input).
    ToolCall,
    /// A tool's output.
    ToolResult,
    /// The model's reasoning, as far as the file contains it.
    Thinking,
}

/// A transcript entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Position in the agent session's transcript (0 first).
    pub seq: u64,
    /// Who.
    pub role: Role,
    /// What.
    pub kind: Kind,
    /// Plain text (never markup).
    pub text: String,
    /// Tool name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Milliseconds since the epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_ms: Option<u64>,
}

/// How a permission request ended (`/permission-decided`'s `outcome`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// A read-write client allowed it.
    Allow,
    /// A read-write client denied it.
    Deny,
    /// Nobody answered in time: no decision.
    Timeout,
    /// No read-write client watched (at the request or later): no decision.
    NoWatcher,
    /// The call came from a process the daemon could not place in the
    /// pane: never held, no decision.
    Unverified,
}

impl Outcome {
    /// The event and log name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Timeout => "timeout",
            Self::NoWatcher => "no-watcher",
            Self::Unverified => "unverified",
        }
    }
}

/// What an agent session is doing (spec 17.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Seen (file or process), nothing reported yet.
    #[default]
    Unknown,
    /// Started; no prompt yet.
    Started,
    /// Working on a prompt.
    Working,
    /// Turn finished: waiting for input.
    Waiting,
    /// Needs attention (a notification).
    Attention,
    /// A permission request is held for a watching client.
    Permission,
    /// The agent session ended.
    Ended,
}

impl State {
    /// A short label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "seen",
            Self::Started => "started",
            Self::Working => "working",
            Self::Waiting => "waiting for input",
            Self::Attention => "needs attention",
            Self::Permission => "asks permission",
            Self::Ended => "ended",
        }
    }
}

/// One agent session as clients see it.
///
/// The fields after `entries` were added later in schema 1: an older
/// plugin leaves them out (they read as `false` and `none`), an older
/// client ignores them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionView {
    /// Stable key (`<agent>:<session id>`).
    pub key: String,
    /// Which agent.
    pub agent: Agent,
    /// The agent's name (its program), sent for every agent that schema 1
    /// does not have: it tells what an [`Agent::Other`] is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// The agent's session id.
    pub session_id: String,
    /// State.
    pub state: State,
    /// One line to show (sanitised).
    pub title: String,
    /// Working directory (sanitised), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The daemon pane it runs in, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<u64>,
    /// The daemon session of that pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<u64>,
    /// The pane came from a verified hook call or the process scan.
    pub in_pane: bool,
    /// Shown only: no input, no permissions (not in a daemon pane).
    pub read_only: bool,
    /// Scripted demo data.
    #[serde(default)]
    pub demo: bool,
    /// Last change (ms since the epoch).
    pub updated_ms: u64,
    /// Held permission requests.
    pub permissions: u32,
    /// Transcript entries known.
    pub entries: u64,
    /// A program runs this agent now: in a session pane (`pane` is set)
    /// or outside the daemon's panes (`outside`). Clients list running
    /// agents first and never resume one.
    #[serde(default)]
    pub running: bool,
    /// Running in a program the daemon's panes do not hold (another
    /// terminal, tmux outside the daemon): shown with its `pid`,
    /// transcript read-only, never resumed while it runs.
    #[serde(default)]
    pub outside: bool,
    /// The process id of the running agent, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The name of the daemon session of `session` (sanitised).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    /// The tab of `pane` in its session, counted from 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<u32>,
    /// The transcript is known (false for a running program whose
    /// transcript could not be told apart from another's).
    #[serde(default)]
    pub transcript: bool,
    /// Not running, but an agent whose transcript is not known runs in
    /// the same folder: this may be that agent's transcript, so it is not
    /// resumed.
    #[serde(default)]
    pub may_run: bool,
}

/// A message from a client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// The client's schema. Ask for the list after it: what was sent
    /// before was made for schema 1.
    Hello {
        /// Its schema version.
        schema: u16,
    },
    /// Asks for `sessions`.
    List,
    /// Watch an agent session: `transcript` from `from` (default: the last
    /// entries), `status` and held `permission`s; then updates as they
    /// happen. A watcher that may decide (`hello.can_decide`) makes
    /// permission requests wait.
    Subscribe {
        /// The session's key.
        agent_session: String,
        /// First entry wanted.
        #[serde(default)]
        from: Option<u64>,
    },
    /// Stop watching.
    Unsubscribe {
        /// The session's key.
        agent_session: String,
    },
    /// Answer a permission request (read-write admin peers only:
    /// `hello.can_decide`; from a read-write client that is not an admin it
    /// is refused with `result{op: "decide", ok: false}` and changes
    /// nothing).
    Decide {
        /// The request.
        id: u64,
        /// Allow (true) or deny.
        allow: bool,
    },
    /// Type a prompt into the agent's pane (read-write only).
    Prompt {
        /// The session's key.
        agent_session: String,
        /// The text (at most 16 KiB; sent as typed text then Enter).
        text: String,
    },
    /// Start an agent in a daemon session (read-write only).
    Spawn {
        /// Which.
        agent: Agent,
        /// The daemon session.
        session: u64,
        /// Working directory (must lie within the `workspaces` setting).
        cwd: String,
    },
    /// Show what installing (or removing) the agent's hooks would change.
    InstallPreview {
        /// Which agent's settings.
        agent: Agent,
        /// Removal instead of installation.
        #[serde(default)]
        remove: bool,
    },
    /// Write the change previewed under `token` (read-write only).
    InstallApply {
        /// Which agent's settings.
        agent: Agent,
        /// Removal instead of installation.
        #[serde(default)]
        remove: bool,
        /// From `install_diff`: the change is written only if the file is
        /// still what the preview was made from.
        token: String,
    },
    /// Demo mode on or off (read-write only).
    Demo {
        /// On.
        on: bool,
    },
}

/// A message from the plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    /// Sent first on every channel (again if the plugin learns the
    /// client's admin flag after it greeted it).
    Hello {
        /// [`SCHEMA`].
        schema: u16,
        /// This client's messages are dropped (read-only role).
        read_only: bool,
        /// Demo mode is on.
        demo: bool,
        /// This client may answer permission requests: it is read-write
        /// and an admin peer of the daemon (mobile spec 9, 18.3). Additive
        /// in schema 1: absent (an older plugin) reads as false, and an
        /// older client ignores it.
        #[serde(default)]
        can_decide: bool,
    },
    /// Every agent session (at most [`MAX_SESSIONS`], most recent first).
    Sessions {
        /// The sessions.
        sessions: Vec<SessionView>,
    },
    /// One agent session changed.
    Status {
        /// Its new view.
        session: SessionView,
    },
    /// Transcript entries.
    Transcript {
        /// The session's key.
        agent_session: String,
        /// Sequence number of the first entry.
        from: u64,
        /// Entries, oldest first.
        entries: Vec<Entry>,
        /// More were held back for size; ask with `subscribe{from}`.
        more: bool,
    },
    /// A held permission request.
    Permission {
        /// Answer with `decide{id}`.
        id: u64,
        /// The session's key.
        agent_session: String,
        /// Tool (sanitised).
        tool: String,
        /// What it would do (sanitised).
        input_summary: String,
        /// When it ends without an answer (ms since the epoch).
        expires_ms: u64,
    },
    /// A permission request ended.
    PermissionClosed {
        /// The request.
        id: u64,
        /// How.
        outcome: Outcome,
    },
    /// What installing or removing the hooks changes.
    InstallDiff {
        /// Which agent.
        agent: Agent,
        /// Removal.
        remove: bool,
        /// The file (as the user knows it, `~/...`).
        path: String,
        /// A unified diff (plain text); empty when nothing changes.
        diff: String,
        /// Pass back in `install_apply`; empty when nothing can be applied.
        token: String,
        /// Something to tell the user (why it cannot be applied, what the
        /// hook timeout is).
        note: String,
    },
    /// The outcome of a request.
    Result {
        /// The request's type.
        op: String,
        /// Done.
        ok: bool,
        /// Why not, or what happened (plain text).
        message: String,
    },
}

impl ClientMsg {
    /// Decodes a client message (`None` for anything else, including more
    /// than [`MAX_MESSAGE`] bytes).
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_MESSAGE {
            return None;
        }
        serde_json::from_slice(bytes).ok()
    }

    /// The encoded message.
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// Whether only a read-write client may send it.
    pub fn needs_write(&self) -> bool {
        matches!(
            self,
            Self::Decide { .. }
                | Self::Prompt { .. }
                | Self::Spawn { .. }
                | Self::InstallApply { .. }
                | Self::Demo { .. }
        )
    }
}

impl ServerMsg {
    /// Decodes a plugin message.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_MESSAGE {
            return None;
        }
        serde_json::from_slice(bytes).ok()
    }

    /// The encoded message.
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, one row of an agent this build does not know would make the
    /// whole list unreadable, or its name would be lost.
    #[test]
    fn an_agent_of_a_newer_peer_does_not_empty_the_list() {
        let m = ServerMsg::decode(
            br#"{"type":"sessions","sessions":[
                {"key":"claude:a","agent":"claude","session_id":"a","state":"working","title":"t","in_pane":false,"read_only":true,"updated_ms":1,"permissions":0,"entries":0},
                {"key":"newone:b","agent":"newone","agent_name":"newone","session_id":"b","state":"working","title":"t","in_pane":false,"read_only":true,"updated_ms":1,"permissions":0,"entries":0}]}"#,
        );
        let Some(ServerMsg::Sessions { sessions }) = m else {
            panic!("the list decodes")
        };
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].agent, Agent::Claude);
        assert_eq!(sessions[1].agent, Agent::Other);
        assert_eq!(sessions[1].agent_name.as_deref(), Some("newone"));
    }

    /// Broken, an agent's name on the channel would not be its program's
    /// name, or a program would not be found under its own name.
    #[test]
    fn names_are_the_same_everywhere() {
        for a in Agent::KNOWN {
            assert_eq!(serde_json::to_value(a).unwrap(), a.name());
            assert_eq!(Agent::from_name(a.name()), Some(a));
            assert_eq!(Agent::from_name(&format!("{}.exe", a.name())), Some(a));
        }
        assert_eq!(serde_json::to_value(Agent::Other).unwrap(), "other");
        assert_eq!(Agent::from_name("other"), None, "no program");
    }
}
