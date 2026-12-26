//! The `runs` channel, schema 1: the kept record of agent runs, asked for
//! by the product's command line (`agents runs`). JSON messages, one per
//! channel message (at most 64 KiB), each an object with a `type`.
//!
//! Local and ssh peers only, never a read-only client (the manifest says
//! so and the service checks again). Opening it starts no file scan.
//!
//! Nothing here carries a command line's arguments or conversation text.
//! Every string that came from an agent's files or from a pane is
//! sanitised (plain text, no controls, capped) before it is sent.
//!
//! This file depends on `serde` and `serde_json` only, so the command line
//! compiles the same file.

use serde::{Deserialize, Serialize};

/// The channel's name in the manifest.
pub const CHANNEL: &str = "runs";
/// The schema version (`[[channel]] schema`).
pub const SCHEMA: u16 = 1;
/// Largest message either side sends.
pub const MAX_MESSAGE: usize = 64 << 10;
/// Most runs in one `runs` message; more come with `next`.
pub const MAX_RUNS: usize = 64;
/// Most session ids kept per run.
pub const MAX_SESSION_IDS: usize = 16;

/// How a run's start time is known, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartFrom {
    /// The shell's mark when the command started.
    Command,
    /// The agent's own start hook.
    Hook,
    /// The first record of the agent's session file.
    File,
    /// The first time the process list showed it.
    Seen,
}

/// Where a run stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// Running.
    Working,
    /// Running and waiting for the person.
    Waiting,
    /// Ended.
    Ended,
}

/// One run: one agent program from start to end.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    /// The run's id in the record (1 to 64 of `[A-Za-z0-9_-]`).
    pub id: String,
    /// The agent's name (`claude`, `codex`, `copilot`, `opencode`, `agy`,
    /// or a program of the `also_count` setting).
    pub agent: String,
    /// The name shown to people.
    pub title: String,
    /// The folder it was started in (absolute).
    pub cwd: String,
    /// Start, milliseconds since 1970.
    pub started_ms: u64,
    /// How the start is known.
    pub start_from: StartFrom,
    /// End, when ended.
    #[serde(default)]
    pub ended_ms: Option<u64>,
    /// False when the end was not seen (the record was closed after a
    /// restart): `ended_ms` is then the last time it was known to run.
    #[serde(default = "yes")]
    pub end_known: bool,
    /// Where it stands.
    pub state: RunState,
    /// The agent's own session ids, oldest first.
    #[serde(default)]
    pub session_ids: Vec<String>,
    /// The command line that resumes its newest session, when the agent
    /// has one (program name first, never a path).
    #[serde(default)]
    pub resume: Option<Vec<String>>,
    /// Whether it runs, or ran, in a pane of a session of this service.
    #[serde(default)]
    pub in_pane: bool,
    /// The last time anything of this run changed.
    pub changed_ms: u64,
}

fn yes() -> bool {
    true
}

/// An agent this plugin knows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    /// The name, as in [`Run::agent`].
    pub name: String,
    /// The name shown to people.
    pub title: String,
    /// The command line that starts it in a folder (program name first).
    pub start: Vec<String>,
}

/// Client to plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunsRequest {
    /// First message.
    Hello {
        /// The client's schema.
        schema: u16,
    },
    /// Runs, newest change first.
    Runs {
        /// Only runs whose folder is this folder or below it (whole
        /// components; absolute).
        #[serde(default)]
        under: Option<String>,
        /// Only runs changed at or after this time.
        #[serde(default)]
        since_ms: Option<u64>,
        /// The `next` of the previous answer, to go on.
        #[serde(default)]
        after: Option<String>,
        /// At most this many in all answers together (1 to 5000).
        limit: u16,
    },
    /// The agents known, with their start command lines.
    Agents,
}

/// Plugin to client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunsReply {
    /// Answer to `hello`.
    Hello {
        /// The plugin's schema.
        schema: u16,
        /// How many days the record keeps (0: it keeps none).
        keep_days: u32,
    },
    /// Answer to `runs`.
    Runs {
        /// The runs.
        runs: Vec<Run>,
        /// Present when there are more: send it back as `after`.
        #[serde(default)]
        next: Option<String>,
        /// The plugin's clock when it answered.
        as_of_ms: u64,
    },
    /// Answer to `agents`.
    Agents {
        /// The agents.
        agents: Vec<AgentInfo>,
    },
    /// A request that could not be answered.
    Result {
        /// The request's type.
        op: String,
        /// Always false here.
        ok: bool,
        /// One plain sentence.
        message: String,
    },
}

impl RunsRequest {
    /// Decodes a client message.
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

impl RunsReply {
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
