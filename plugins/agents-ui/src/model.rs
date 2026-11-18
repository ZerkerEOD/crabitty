//! What the GUI shows (remote-sessions spec 17.1): agent sessions of every
//! connected daemon, their transcripts, held permission requests and the
//! hook installation's diff, as plain data built from the `agents`
//! channel's messages. No host calls here, so all of it is tested
//! natively.
//!
//! Everything a daemon sends is untrusted (another host's plugin wrote
//! it): messages are size-checked by the schema, every string shown is
//! sanitised again here, and every collection is capped.

use std::collections::{BTreeMap, VecDeque};

use crate::sanitize;
use crate::schema::{Agent, ClientMsg, Entry, Kind, Outcome, Role, ServerMsg, SessionView, State};

/// Entries kept per transcript.
pub const MAX_ENTRIES: usize = 2000;
/// Transcripts kept per daemon.
pub const MAX_TRANSCRIPTS: usize = 16;
/// Held permission requests remembered per daemon.
pub const MAX_PERMISSIONS: usize = 64;
/// Text shown per entry in the transcript panel.
pub const SHOW_TEXT: usize = 4096;

/// A held permission request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permission {
    /// Its id on the daemon.
    pub id: u64,
    /// The agent session.
    pub agent_session: String,
    /// Tool.
    pub tool: String,
    /// What it would do.
    pub input_summary: String,
    /// The user was asked.
    pub asked: bool,
}

/// The hook installation's preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diff {
    /// Which agent.
    pub agent: Agent,
    /// Removal.
    pub remove: bool,
    /// The file.
    pub path: String,
    /// The diff text.
    pub diff: String,
    /// Pass back to apply ("" when nothing can be applied).
    pub token: String,
    /// What to tell the user.
    pub note: String,
}

/// One connected daemon (one channel).
#[derive(Clone, Debug, Default)]
pub struct Remote {
    /// The daemon session the channel was opened in.
    pub session: u64,
    /// The channel is read-only for us (our client is read-only).
    pub read_only: bool,
    /// The daemon's plugin is in demo mode.
    pub demo: bool,
    /// Agent sessions, most recent first.
    pub sessions: Vec<SessionView>,
    /// Transcripts by agent session.
    pub transcripts: BTreeMap<String, VecDeque<Entry>>,
    /// Held requests.
    pub permissions: BTreeMap<u64, Permission>,
    /// The last preview.
    pub diff: Option<Diff>,
}

/// What a message means for the GUI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Views changed (status, list; the transcript panel if it shows one).
    Changed,
    /// Ask the user about a held request.
    Ask {
        /// Channel.
        chan: u64,
        /// Request id.
        id: u64,
    },
    /// A request ended (close its prompt).
    Closed {
        /// Channel.
        chan: u64,
        /// Request id.
        id: u64,
        /// How.
        outcome: Outcome,
    },
    /// A hook installation preview arrived.
    Diff {
        /// Channel.
        chan: u64,
    },
    /// Something to tell the user.
    Notice(String),
}

/// The view model.
#[derive(Clone, Debug, Default)]
pub struct Model {
    /// Daemons by channel.
    pub remotes: BTreeMap<u64, Remote>,
    /// The transcript shown: (channel, agent session).
    pub shown: Option<(u64, String)>,
}

/// A row of the list panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowView {
    /// `<chan>/<agent session>`.
    pub id: String,
    /// Title.
    pub title: String,
    /// Detail line.
    pub detail: String,
    /// Group heading (the daemon session).
    pub group: String,
    /// Badges.
    pub badges: Vec<String>,
    /// Needs attention.
    pub attention: bool,
}

fn clean_view(mut v: SessionView) -> SessionView {
    v.key = sanitize::line(&v.key, 160);
    v.session_id = sanitize::line(&v.session_id, 128);
    v.title = sanitize::line(&v.title, 96);
    v.cwd = v.cwd.map(|c| sanitize::line(&c, 256));
    v
}

fn waiting(s: &SessionView) -> bool {
    s.permissions > 0
        || matches!(
            s.state,
            State::Waiting | State::Attention | State::Permission
        )
}

/// `HH:MM:SS` (UTC) of a time in ms.
pub fn clock(ms: u64) -> String {
    let s = (ms / 1000) % 86_400;
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

impl Model {
    /// A channel to a daemon session opened.
    pub fn connect(&mut self, chan: u64, session: u64) {
        self.remotes.insert(
            chan,
            Remote {
                session,
                ..Remote::default()
            },
        );
    }

    /// A channel closed.
    pub fn disconnect(&mut self, chan: u64) -> Vec<Effect> {
        let mut out = vec![Effect::Changed];
        if let Some(r) = self.remotes.remove(&chan) {
            out.extend(r.permissions.keys().map(|id| Effect::Closed {
                chan,
                id: *id,
                outcome: Outcome::NoWatcher,
            }));
        }
        if self.shown.as_ref().is_some_and(|(c, _)| *c == chan) {
            self.shown = None;
        }
        out
    }

    /// A message from the daemon's plugin.
    pub fn receive(&mut self, chan: u64, bytes: &[u8]) -> Vec<Effect> {
        let Some(m) = ServerMsg::decode(bytes) else {
            return Vec::new();
        };
        self.apply(chan, m)
    }

    /// Applies a decoded message.
    pub fn apply(&mut self, chan: u64, m: ServerMsg) -> Vec<Effect> {
        let Some(r) = self.remotes.get_mut(&chan) else {
            return Vec::new();
        };
        match m {
            ServerMsg::Hello {
                read_only, demo, ..
            } => {
                r.read_only = read_only;
                r.demo = demo;
                vec![Effect::Changed]
            }
            ServerMsg::Sessions { sessions } => {
                r.sessions = sessions
                    .into_iter()
                    .take(crate::schema::MAX_SESSIONS)
                    .map(clean_view)
                    .collect();
                let keys: Vec<String> = r.sessions.iter().map(|s| s.key.clone()).collect();
                r.transcripts.retain(|k, _| keys.contains(k));
                vec![Effect::Changed]
            }
            ServerMsg::Status { session } => {
                let v = clean_view(session);
                if let Some(s) = r.sessions.iter_mut().find(|s| s.key == v.key) {
                    *s = v;
                } else if r.sessions.len() < crate::schema::MAX_SESSIONS {
                    r.sessions.insert(0, v);
                }
                r.sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_ms));
                vec![Effect::Changed]
            }
            ServerMsg::Transcript {
                agent_session,
                entries,
                ..
            } => {
                if !r.transcripts.contains_key(&agent_session)
                    && r.transcripts.len() >= MAX_TRANSCRIPTS
                {
                    return Vec::new();
                }
                let t = r.transcripts.entry(agent_session).or_default();
                for mut e in entries {
                    if t.back().is_some_and(|l| l.seq >= e.seq) {
                        continue; // already held (a resend)
                    }
                    e.text = sanitize::text(&e.text, SHOW_TEXT);
                    e.tool = e.tool.map(|x| sanitize::line(&x, 64));
                    if t.len() == MAX_ENTRIES {
                        t.pop_front();
                    }
                    t.push_back(e);
                }
                vec![Effect::Changed]
            }
            ServerMsg::Permission {
                id,
                agent_session,
                tool,
                input_summary,
                ..
            } => {
                if r.read_only
                    || r.permissions.contains_key(&id)
                    || r.permissions.len() >= MAX_PERMISSIONS
                {
                    return vec![Effect::Changed];
                }
                r.permissions.insert(
                    id,
                    Permission {
                        id,
                        agent_session: sanitize::line(&agent_session, 160),
                        tool: sanitize::line(&tool, 64),
                        input_summary: sanitize::line(&input_summary, 512),
                        asked: false,
                    },
                );
                vec![Effect::Changed, Effect::Ask { chan, id }]
            }
            ServerMsg::PermissionClosed { id, outcome } => {
                if r.permissions.remove(&id).is_some() {
                    vec![Effect::Changed, Effect::Closed { chan, id, outcome }]
                } else {
                    Vec::new()
                }
            }
            ServerMsg::InstallDiff {
                agent,
                remove,
                path,
                diff,
                token,
                note,
            } => {
                r.diff = Some(Diff {
                    agent,
                    remove,
                    path: sanitize::line(&path, 256),
                    diff: sanitize::text(&diff, crate::schema::MAX_MESSAGE),
                    token: sanitize::line(&token, 80),
                    note: sanitize::line(&note, 1024),
                });
                vec![Effect::Diff { chan }]
            }
            ServerMsg::Result { op, ok, message } => {
                if ok && matches!(op.as_str(), "decide" | "demo") {
                    return Vec::new();
                }
                vec![Effect::Notice(sanitize::line(
                    &format!("{}{}", if ok { "" } else { "Not done: " }, message),
                    256,
                ))]
            }
        }
    }

    /// The status segment: `None` without agent sessions; the flag asks for
    /// the warning tone.
    pub fn status(&self) -> Option<(String, bool)> {
        let all: Vec<&SessionView> = self
            .remotes
            .values()
            .flat_map(|r| r.sessions.iter())
            .filter(|s| s.state != State::Ended)
            .collect();
        if all.is_empty() {
            return None;
        }
        let w = all.iter().filter(|s| waiting(s)).count();
        Some(if w > 0 {
            (
                format!("{w} agent{} waiting", if w == 1 { "" } else { "s" }),
                true,
            )
        } else {
            (
                format!(
                    "{} agent{}",
                    all.len(),
                    if all.len() == 1 { "" } else { "s" }
                ),
                false,
            )
        })
    }

    /// The list panel's rows.
    pub fn rows(&self) -> Vec<RowView> {
        let mut out = Vec::new();
        for (chan, r) in &self.remotes {
            for s in &r.sessions {
                let mut badges = vec![s.agent.name().to_owned()];
                if s.permissions > 0 {
                    badges.push("permission".into());
                }
                if s.read_only {
                    badges.push("read-only".into());
                }
                if s.demo {
                    badges.push("demo".into());
                }
                let mut detail = s.state.label().to_owned();
                if let Some(c) = &s.cwd {
                    detail.push_str(" \u{b7} ");
                    detail.push_str(c);
                }
                out.push(RowView {
                    id: format!("{chan}/{}", s.key),
                    title: s.title.clone(),
                    detail,
                    group: format!("Session {}", r.session),
                    badges,
                    attention: waiting(s),
                });
            }
        }
        out
    }

    /// Splits a row id.
    pub fn parse_row(id: &str) -> Option<(u64, String)> {
        let (c, k) = id.split_once('/')?;
        Some((c.parse().ok()?, k.to_owned()))
    }

    /// The session view of a row.
    pub fn session(&self, chan: u64, key: &str) -> Option<&SessionView> {
        self.remotes
            .get(&chan)?
            .sessions
            .iter()
            .find(|s| s.key == key)
    }

    /// The transcript panel's title and text.
    pub fn transcript(&self, chan: u64, key: &str) -> (String, String) {
        let title = self.session(chan, key).map_or_else(
            || "Agent".to_owned(),
            |s| format!("{}: {}", s.agent.title(), s.title),
        );
        let Some(t) = self.remotes.get(&chan).and_then(|r| r.transcripts.get(key)) else {
            return (title, "No transcript yet.".into());
        };
        let mut text = String::new();
        for e in t {
            let who = match (e.role, e.kind) {
                (_, Kind::ToolCall) => format!("tool call {}", e.tool.as_deref().unwrap_or("")),
                (_, Kind::ToolResult) => "tool result".into(),
                (_, Kind::Thinking) => "thinking".into(),
                (Role::User, _) => "you".into(),
                (Role::Assistant, _) => "agent".into(),
                (Role::Tool, _) => "tool".into(),
                (Role::System, _) => "note".into(),
            };
            let time = e.time_ms.map(clock).unwrap_or_default();
            text.push_str(&format!("{time:>8}  {who}\n"));
            for l in e.text.lines() {
                text.push_str("    ");
                text.push_str(l);
                text.push('\n');
            }
            text.push('\n');
        }
        (title, text)
    }

    /// The confirm dialog of a held request: (title, detail).
    pub fn permission_prompt(&self, chan: u64, id: u64) -> Option<(String, String)> {
        let r = self.remotes.get(&chan)?;
        let p = r.permissions.get(&id)?;
        let who = r
            .sessions
            .iter()
            .find(|s| s.key == p.agent_session)
            .map_or_else(
                || "An agent".to_owned(),
                |s| format!("{} ({})", s.agent.title(), s.title),
            );
        Some((
            sanitize::line(&format!("{who} asks to use {}", p.tool), 120),
            sanitize::text(
                &format!(
                    "{}\n\nAllow sends the answer to the agent. Deny refuses it. Closing this asks the agent to fall back to its own prompt when the request times out.",
                    p.input_summary
                ),
                1024,
            ),
        ))
    }

    /// The message that answers a request.
    pub fn decide(&mut self, chan: u64, id: u64, allow: bool) -> Option<Vec<u8>> {
        let r = self.remotes.get_mut(&chan)?;
        if r.read_only {
            return None;
        }
        r.permissions.get(&id)?;
        Some(ClientMsg::Decide { id, allow }.encode())
    }

    /// The agent session a new prompt goes to: the shown one.
    pub fn prompt(&self, text: &str) -> Option<(u64, Vec<u8>)> {
        let (chan, key) = self.shown.clone()?;
        let s = self.session(chan, &key)?;
        if s.read_only || self.remotes.get(&chan)?.read_only {
            return None;
        }
        let text = sanitize::line(text, crate::schema::MAX_PROMPT);
        if text.is_empty() {
            return None;
        }
        Some((
            chan,
            ClientMsg::Prompt {
                agent_session: key,
                text,
            }
            .encode(),
        ))
    }

    /// The channel of a daemon session.
    pub fn chan_of(&self, session: u64) -> Option<u64> {
        self.remotes
            .iter()
            .find(|(_, r)| r.session == session)
            .map(|(c, _)| *c)
    }

    /// Scripted messages for trying the interface without a daemon (the
    /// "Agents: Demo" action): a pseudo channel 0.
    pub fn demo(&mut self, now_ms: u64) -> Vec<Effect> {
        self.connect(0, 0);
        let view = |key: &str, agent, state, title: &str, perms| SessionView {
            key: key.into(),
            agent,
            session_id: key.split_once(':').map_or(key, |x| x.1).into(),
            state,
            title: title.into(),
            cwd: Some("/home/demo/parser".into()),
            pane: None,
            session: Some(0),
            in_pane: false,
            read_only: false,
            demo: true,
            updated_ms: now_ms,
            permissions: perms,
            entries: 3,
        };
        let e = |seq, role, kind, text: &str, tool: Option<&str>| Entry {
            seq,
            role,
            kind,
            text: text.into(),
            tool: tool.map(Into::into),
            time_ms: Some(now_ms),
        };
        let msgs = vec![
            ServerMsg::Hello {
                schema: crate::schema::SCHEMA,
                read_only: false,
                demo: true,
                can_decide: true,
            },
            ServerMsg::Sessions {
                sessions: vec![
                    view(
                        "claude:demo-claude",
                        Agent::Claude,
                        State::Permission,
                        "Claude Code demo",
                        1,
                    ),
                    view(
                        "codex:demo-codex",
                        Agent::Codex,
                        State::Working,
                        "Codex demo",
                        0,
                    ),
                ],
            },
            ServerMsg::Transcript {
                agent_session: "claude:demo-claude".into(),
                from: 0,
                entries: vec![
                    e(
                        0,
                        Role::User,
                        Kind::Text,
                        "The parser tests fail on Windows line endings. Fix them.",
                        None,
                    ),
                    e(
                        1,
                        Role::Assistant,
                        Kind::ToolCall,
                        "file_path: src/lines.rs",
                        Some("Read"),
                    ),
                    e(
                        2,
                        Role::Assistant,
                        Kind::Text,
                        "Now I'd like to run the whole test suite.",
                        None,
                    ),
                ],
                more: false,
            },
            ServerMsg::Permission {
                id: 1,
                agent_session: "claude:demo-claude".into(),
                tool: "Bash".into(),
                input_summary: "command: cargo test --workspace".into(),
                expires_ms: now_ms + 120_000,
            },
        ];
        let mut out = Vec::new();
        for m in msgs {
            out.extend(self.apply(0, m));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sv(key: &str, state: State, perms: u32) -> SessionView {
        SessionView {
            key: key.into(),
            agent: Agent::Claude,
            session_id: "s".into(),
            state,
            title: "proj".into(),
            cwd: Some("/w".into()),
            pane: Some(1),
            session: Some(1),
            in_pane: true,
            read_only: false,
            demo: false,
            updated_ms: 1,
            permissions: perms,
            entries: 0,
        }
    }

    #[test]
    fn status_counts_waiting_agents() {
        let mut m = Model::default();
        assert_eq!(m.status(), None);
        m.connect(5, 1);
        m.apply(
            5,
            ServerMsg::Sessions {
                sessions: vec![sv("claude:a", State::Working, 0)],
            },
        );
        assert_eq!(m.status(), Some(("1 agent".into(), false)));
        m.apply(
            5,
            ServerMsg::Status {
                session: sv("claude:b", State::Waiting, 0),
            },
        );
        m.apply(
            5,
            ServerMsg::Status {
                session: sv("claude:a", State::Working, 1),
            },
        );
        assert_eq!(m.status(), Some(("2 agents waiting".into(), true)));
        assert_eq!(m.rows().len(), 2);
    }

    #[test]
    fn hostile_daemon_text_is_cleaned_and_capped() {
        let mut m = Model::default();
        m.connect(1, 1);
        let mut v = sv("claude:a", State::Working, 0);
        v.title = "\u{1b}]0;x\u{7}title\u{202e}".into();
        m.apply(1, ServerMsg::Status { session: v });
        assert_eq!(m.rows()[0].title, "]0;xtitle");
        m.apply(
            1,
            ServerMsg::Transcript {
                agent_session: "claude:a".into(),
                from: 0,
                entries: vec![Entry {
                    seq: 0,
                    role: Role::Assistant,
                    kind: Kind::Text,
                    text: format!("\u{1b}[2J{}", "x".repeat(10_000)),
                    tool: None,
                    time_ms: None,
                }],
                more: false,
            },
        );
        let (_, text) = m.transcript(1, "claude:a");
        assert!(!text.contains('\u{1b}'));
        assert!(text.len() < SHOW_TEXT + 100);
        // Junk and unknown channels are ignored.
        assert!(m.receive(1, b"{\"type\":\"nope\"}").is_empty());
        let r = ServerMsg::Result {
            op: "x".into(),
            ok: false,
            message: "y".into(),
        };
        assert!(m.apply(9, r).is_empty());
    }

    #[test]
    fn permissions_ask_once_and_close() {
        let mut m = Model::default();
        m.connect(1, 1);
        m.apply(
            1,
            ServerMsg::Sessions {
                sessions: vec![sv("claude:a", State::Permission, 1)],
            },
        );
        let p = ServerMsg::Permission {
            id: 4,
            agent_session: "claude:a".into(),
            tool: "Bash".into(),
            input_summary: "command: rm -rf build".into(),
            expires_ms: 0,
        };
        assert!(
            m.apply(1, p.clone())
                .contains(&Effect::Ask { chan: 1, id: 4 })
        );
        assert!(
            !m.apply(1, p).contains(&Effect::Ask { chan: 1, id: 4 }),
            "once"
        );
        let (title, detail) = m.permission_prompt(1, 4).unwrap();
        assert_eq!(title, "Claude Code (proj) asks to use Bash");
        assert!(detail.starts_with("command: rm -rf build"));
        let d = ClientMsg::decode(&m.decide(1, 4, true).unwrap()).unwrap();
        assert_eq!(d, ClientMsg::Decide { id: 4, allow: true });
        let e = m.apply(
            1,
            ServerMsg::PermissionClosed {
                id: 4,
                outcome: Outcome::Timeout,
            },
        );
        assert!(e.contains(&Effect::Closed {
            chan: 1,
            id: 4,
            outcome: Outcome::Timeout
        }));
        assert_eq!(m.decide(1, 4, true), None);
    }

    #[test]
    fn a_read_only_connection_is_never_asked() {
        let mut m = Model::default();
        m.connect(1, 1);
        m.apply(
            1,
            ServerMsg::Hello {
                schema: 1,
                read_only: true,
                demo: false,
                can_decide: false,
            },
        );
        let e = m.apply(
            1,
            ServerMsg::Permission {
                id: 1,
                agent_session: "claude:a".into(),
                tool: "Bash".into(),
                input_summary: String::new(),
                expires_ms: 0,
            },
        );
        assert!(!e.iter().any(|x| matches!(x, Effect::Ask { .. })));
        m.shown = Some((1, "claude:a".into()));
        assert_eq!(m.prompt("hi"), None);
    }

    #[test]
    fn transcripts_dedupe_and_render() {
        let mut m = Model::default();
        m.connect(1, 1);
        m.apply(
            1,
            ServerMsg::Sessions {
                sessions: vec![sv("claude:a", State::Working, 0)],
            },
        );
        let e = |seq| Entry {
            seq,
            role: Role::User,
            kind: Kind::Text,
            text: format!("line {seq}\nsecond"),
            tool: None,
            time_ms: Some(3_723_000),
        };
        for _ in 0..2 {
            m.apply(
                1,
                ServerMsg::Transcript {
                    agent_session: "claude:a".into(),
                    from: 0,
                    entries: vec![e(0), e(1)],
                    more: false,
                },
            );
        }
        let (title, text) = m.transcript(1, "claude:a");
        assert_eq!(title, "Claude Code: proj");
        assert_eq!(text.matches("line ").count(), 2);
        assert!(text.starts_with("01:02:03  you\n    line 0\n    second\n"));
        m.shown = Some((1, "claude:a".into()));
        let (chan, b) = m.prompt("run\u{1b} it").unwrap();
        assert_eq!(chan, 1);
        assert_eq!(
            ClientMsg::decode(&b),
            Some(ClientMsg::Prompt {
                agent_session: "claude:a".into(),
                text: "run it".into()
            })
        );
    }

    #[test]
    fn demo_feeds_the_same_views() {
        let mut m = Model::default();
        let e = m.demo(0);
        assert!(e.contains(&Effect::Ask { chan: 0, id: 1 }));
        assert_eq!(m.status(), Some(("1 agent waiting".into(), true)));
        assert!(
            m.transcript(0, "claude:demo-claude")
                .1
                .contains("whole test suite")
        );
        assert_eq!(
            Model::parse_row(&m.rows()[0].id),
            Some((0, "claude:demo-claude".into()))
        );
    }
}
