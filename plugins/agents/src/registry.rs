//! Agent sessions the plugin knows (remote-sessions spec 17.2), with their
//! transcripts (17.3).
//!
//! Sources, most trusted first: a **verified** hook call (the daemon placed
//! the caller below the named pane's shell) binds an agent session to its
//! pane; the **process scan** (every 5 s: the account's agent programs,
//! placed in a pane by their parents) ties each running
//! program to its transcript ([`crate::live`]), or shows it with a
//! placeholder ("transcript not known") when that cannot be told;
//! **files** (the agents' transcript folders, newest first) add recent
//! agents that no longer run, which can be resumed. An unverified hook
//! call updates status only and never binds a pane.

use std::collections::BTreeMap;

use crate::schema::{Agent, SessionView, State};
use crate::transcript::{Format, Lines, Ring};

/// Agent sessions kept at most (the least recently updated go first).
pub const MAX_SESSIONS: usize = 256;
/// The session id of a running program's row while its transcript is not
/// known: `pane-<pane>` in a pane, `pid-<pid>` outside.
pub fn is_placeholder(session_id: &str) -> bool {
    session_id.starts_with("pane-") || session_id.starts_with("pid-")
}
/// Bytes read from one transcript per poll at most.
pub const READ_CHUNK: usize = 4 << 20;
/// A transcript's history read on first sight at most (older bytes are
/// skipped to the next line).
pub const FIRST_READ: u64 = 8 << 20;

/// Where an agent session's pane came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bound {
    /// No pane: shown read-only.
    None,
    /// A verified hook call.
    Hook,
    /// The process scan.
    Scan,
}

/// A transcript being tailed.
#[derive(Clone, Debug)]
pub struct Tail {
    /// The file as passed to the broker.
    pub path: String,
    /// Its format.
    pub format: Format,
    /// Bytes consumed.
    pub offset: u64,
    /// Partial line.
    pub lines: Lines,
    /// Entries.
    pub ring: Ring,
    /// Last poll (ms).
    pub polled_ms: u64,
    /// The broker refused or the file is gone: not polled again until the
    /// path changes.
    pub failed: bool,
}

impl Tail {
    /// A new tail of `path`.
    pub fn new(path: String, format: Format) -> Self {
        Self {
            path,
            format,
            offset: 0,
            lines: Lines::default(),
            ring: Ring::default(),
            polled_ms: 0,
            failed: false,
        }
    }

    /// Feeds appended bytes; returns the first new entry's sequence number
    /// when entries were added, and the session id and working directory
    /// the records named.
    pub fn feed(&mut self, bytes: &[u8]) -> (Option<u64>, crate::transcript::Meta) {
        self.offset += bytes.len() as u64;
        let mut first = None;
        let mut meta = crate::transcript::Meta::default();
        for line in self.lines.push(bytes) {
            let (p, m) = self.format.parse(&line);
            if meta.session_id.is_none() {
                meta.session_id = m.session_id;
            }
            if meta.cwd.is_none() {
                meta.cwd = m.cwd;
            }
            if let Some(s) = self.ring.take(p) {
                first.get_or_insert(s);
            }
        }
        (first, meta)
    }

    /// Starts over (the file was replaced or truncated).
    pub fn reset(&mut self) {
        self.offset = 0;
        self.lines.reset();
        self.ring = Ring::default();
    }
}

/// One agent session.
#[derive(Clone, Debug)]
pub struct AgentSession {
    /// `<agent>:<session id>`.
    pub key: String,
    /// Which agent.
    pub agent: Agent,
    /// The program's name, when the agent is [`Agent::Other`] (a program
    /// of the `also_count` setting).
    pub program: Option<String>,
    /// The agent's session id.
    pub session_id: String,
    /// What it does.
    pub state: State,
    /// One line to show.
    pub title: String,
    /// Working directory.
    pub cwd: Option<String>,
    /// The daemon pane.
    pub pane: Option<u64>,
    /// The daemon session of the pane.
    pub session: Option<u64>,
    /// How the pane is known.
    pub bound: Bound,
    /// The transcript.
    pub tail: Option<Tail>,
    /// Scripted.
    pub demo: bool,
    /// Last change (ms): the transcript file's own time when it is known
    /// from the file, else the time of the hook call or the scan.
    pub updated_ms: u64,
    /// The running program outside the daemon's panes (its pid), when one
    /// runs it there.
    pub outside: Option<u32>,
    /// The process id of the running program, in a pane or outside.
    pub pid: Option<u32>,
    /// The daemon session's name of `session`.
    pub session_name: Option<String>,
    /// The tab of `pane`, from 1.
    pub tab: Option<u32>,
    /// A program whose transcript is not known runs in this folder.
    pub may_run: bool,
    /// A hook said the agent session ended at this time (ms): the scan
    /// does not tie a program to this transcript again unless it is
    /// written after.
    pub ended_ms: Option<u64>,
    /// The transcript's head was read for the row (session id, folder).
    pub peeked: bool,
    /// The last verified hook call from its pane (ms).
    pub hook_ms: Option<u64>,
}

/// The key of an agent session.
pub fn key(agent: Agent, session_id: &str) -> String {
    format!("{}:{session_id}", agent.name())
}

impl AgentSession {
    /// A new session seen now.
    pub fn new(agent: Agent, session_id: &str, now_ms: u64) -> Self {
        Self {
            key: key(agent, session_id),
            agent,
            program: None,
            session_id: session_id.to_owned(),
            state: State::Unknown,
            title: String::new(),
            cwd: None,
            pane: None,
            session: None,
            bound: Bound::None,
            tail: None,
            demo: false,
            updated_ms: now_ms,
            outside: None,
            pid: None,
            session_name: None,
            tab: None,
            may_run: false,
            ended_ms: None,
            peeked: false,
            hook_ms: None,
        }
    }

    /// Whether input and permissions are possible (a pane is known).
    pub fn read_only(&self) -> bool {
        self.pane.is_none() || self.demo
    }

    /// Whether a program runs this agent now (in a pane or outside).
    pub fn running(&self) -> bool {
        self.pane.is_some() || self.outside.is_some()
    }

    /// The program no longer runs: no pane, no pid (the state says it
    /// ended unless a hook already said more).
    pub fn stop(&mut self) {
        self.pane = None;
        self.session = None;
        self.bound = Bound::None;
        self.outside = None;
        self.pid = None;
        self.session_name = None;
        self.tab = None;
        if !self.demo {
            self.state = State::Ended;
        }
    }

    /// The title shown: the session's own, else the working directory's
    /// last component, else the agent's name.
    pub fn display_title(&self) -> String {
        if !self.title.is_empty() {
            return self.title.clone();
        }
        if let Some(c) = &self.cwd {
            let last = c.rsplit(['/', '\\']).find(|s| !s.is_empty()).unwrap_or(c);
            return crate::sanitize::line(last, 96);
        }
        self.program
            .clone()
            .unwrap_or_else(|| self.agent.title().to_owned())
    }

    /// The view clients get.
    pub fn view(&self, permissions: u32) -> SessionView {
        SessionView {
            key: self.key.clone(),
            agent: self.agent,
            agent_name: (!self.agent.in_schema_1()).then(|| {
                self.program
                    .clone()
                    .unwrap_or_else(|| self.agent.name().to_owned())
            }),
            session_id: self.session_id.clone(),
            state: self.state,
            title: self.display_title(),
            cwd: self.cwd.as_deref().map(|c| crate::sanitize::text(c, 4096)),
            pane: self.pane,
            session: self.session,
            in_pane: self.pane.is_some() && self.bound != Bound::None,
            read_only: self.read_only(),
            demo: self.demo,
            updated_ms: self.updated_ms,
            permissions,
            entries: self.tail.as_ref().map_or(0, |t| t.ring.next_seq()),
            running: self.running() || self.demo,
            outside: self.outside.is_some() && self.pane.is_none(),
            pid: self.pid.or(self.outside),
            session_name: self
                .session_name
                .as_deref()
                .map(|n| crate::sanitize::line(n, 64)),
            tab: self.tab,
            transcript: !is_placeholder(&self.session_id) && (self.tail.is_some() || self.demo),
            may_run: self.may_run && !self.running(),
        }
    }
}

/// The known agent sessions.
#[derive(Clone, Debug, Default)]
pub struct Registry {
    /// By key.
    pub sessions: BTreeMap<String, AgentSession>,
}

impl Registry {
    /// The session `key`, created (as `agent`/`session_id`) when missing.
    /// The least recently updated session is dropped beyond
    /// [`MAX_SESSIONS`] (never a running one while another is left).
    pub fn entry(&mut self, agent: Agent, session_id: &str, now_ms: u64) -> &mut AgentSession {
        let k = key(agent, session_id);
        if !self.sessions.contains_key(&k) {
            if self.sessions.len() >= MAX_SESSIONS {
                let victim = self
                    .sessions
                    .values()
                    .filter(|s| !s.running())
                    .min_by_key(|s| s.updated_ms)
                    .or_else(|| self.sessions.values().min_by_key(|s| s.updated_ms))
                    .map(|s| s.key.clone());
                if let Some(v) = victim {
                    self.sessions.remove(&v);
                }
            }
            self.sessions
                .insert(k.clone(), AgentSession::new(agent, session_id, now_ms));
        }
        self.sessions.get_mut(&k).expect("inserted")
    }

    /// The session bound to `pane`, if any.
    pub fn by_pane(&self, pane: u64) -> Option<&AgentSession> {
        self.sessions.values().find(|s| s.pane == Some(pane))
    }

    /// Binds `pane` to `key` (a pane runs one agent: any other session
    /// bound to it loses the binding and stops running; a placeholder of
    /// the scan for that pane is removed).
    pub fn bind(&mut self, key: &str, pane: u64, session: Option<u64>, how: Bound) {
        let placeholder = |s: &AgentSession| is_placeholder(&s.session_id);
        let others: Vec<String> = self
            .sessions
            .values()
            .filter(|s| s.key != key && s.pane == Some(pane))
            .map(|s| s.key.clone())
            .collect();
        for o in others {
            let drop_it = self.sessions.get(&o).is_some_and(placeholder);
            if drop_it {
                self.sessions.remove(&o);
            } else if let Some(s) = self.sessions.get_mut(&o) {
                s.stop();
            }
        }
        if let Some(s) = self.sessions.get_mut(key) {
            s.pane = Some(pane);
            s.outside = None;
            s.may_run = false;
            s.session = session.or(s.session);
            // A verified hook outranks the scan.
            if s.bound != Bound::Hook || how == Bound::Hook {
                s.bound = how;
            }
        }
    }

    /// Removes every placeholder row of the scan.
    pub fn drop_placeholders(&mut self) {
        self.sessions.retain(|_, s| !is_placeholder(&s.session_id));
    }

    /// Sessions, most recently updated first.
    pub fn ordered(&self) -> Vec<&AgentSession> {
        let mut v: Vec<&AgentSession> = self.sessions.values().collect();
        v.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.key.cmp(&b.key)));
        v
    }
}

/// The Claude Code project directory name for a working directory: every
/// character that is not an ASCII letter or digit becomes `-`.
/// **Unverified** (the naming as publicly observed; used only to pair a
/// pane found by the process scan with its newest transcript).
pub fn claude_project_dir(cwd: &str) -> String {
    cwd.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The session id in a Codex rollout's file name
/// (`rollout-<date>T<time>-<uuid>.jsonl`): the last five dash-separated
/// groups. **Unverified**, like the rest of the rollout layout.
pub fn codex_id_from_name(name: &str) -> Option<String> {
    let stem = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() < 5 {
        return None;
    }
    let id = parts[parts.len() - 5..].join("-");
    crate::sanitize::valid_session_id(&id).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_moves_a_pane_and_drops_placeholders() {
        let mut r = Registry::default();
        r.entry(Agent::Claude, "pane-7", 1);
        r.bind("claude:pane-7", 7, Some(1), Bound::Scan);
        r.entry(Agent::Claude, "real", 2);
        r.bind("claude:real", 7, Some(1), Bound::Hook);
        assert!(!r.sessions.contains_key("claude:pane-7"));
        assert_eq!(r.by_pane(7).unwrap().key, "claude:real");
        // A scan does not downgrade a hook binding.
        r.bind("claude:real", 7, None, Bound::Scan);
        assert_eq!(r.sessions["claude:real"].bound, Bound::Hook);
        r.entry(Agent::Codex, "other", 3);
        r.bind("codex:other", 7, None, Bound::Hook);
        assert_eq!(r.sessions["claude:real"].pane, None);
        assert!(r.sessions["claude:real"].read_only());
    }

    #[test]
    fn bounded_and_ordered() {
        let mut r = Registry::default();
        r.entry(Agent::Claude, "keep", 0).pane = Some(1);
        for i in 0..MAX_SESSIONS as u64 + 10 {
            r.entry(Agent::Claude, &format!("s{i}"), i + 1);
        }
        assert_eq!(r.sessions.len(), MAX_SESSIONS);
        assert!(r.sessions.contains_key("claude:keep"));
        let o = r.ordered();
        assert!(o[0].updated_ms >= o[1].updated_ms);
    }

    #[test]
    fn names() {
        assert_eq!(claude_project_dir("/home/u/my.proj"), "-home-u-my-proj");
        assert_eq!(
            codex_id_from_name(
                "rollout-2026-11-17T09-30-00-0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b.jsonl"
            )
            .as_deref(),
            Some("0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b")
        );
        assert_eq!(codex_id_from_name("x.jsonl"), None);
    }

    #[test]
    fn tail_feeds_and_counts() {
        let mut t = Tail::new("/x".into(), Format::Claude);
        let (first, meta) = t.feed(
            b"{\"type\":\"user\",\"message\":{\"content\":\"hi\"},\"sessionId\":\"s1\",\"cwd\":\"/w\"}\n{\"type\":\"bogus\"}\nnope\n{\"type\":\"user\"",
        );
        assert_eq!(first, Some(0));
        assert_eq!(meta.session_id.as_deref(), Some("s1"));
        assert_eq!((t.ring.unknown, t.ring.malformed), (1, 1));
        let (first, _) = t.feed(b",\"message\":{\"content\":\"again\"}}\n");
        assert_eq!(first, Some(1));
        assert_eq!(t.ring.len(), 2);
    }
}
