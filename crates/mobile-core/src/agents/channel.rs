//! One agents channel: the reused model (`plugins/agents-ui`'s `Model`,
//! one remote on channel 0) behind a lock, the mapping of its state to the
//! records of 11.2, and the events of its changes.
//!
//! - Events are collected under the lock and delivered after it is
//!   released, in the order the messages arrived, so a shell may call back
//!   into the channel from a callback.
//! - `on_transcript` carries only the entries that are NEW since the last
//!   callback for that session, oldest first, never the whole transcript
//!   (`transcript()` returns everything held, at most the model's 2 000
//!   entries). New entries normally come after everything delivered so
//!   far, and the shell appends them. The one exception is the answer to
//!   `load_more`: its entries older than the oldest held arrive first, in
//!   one callback of their own, and go in FRONT of what the shell holds
//!   (they are exactly the entries before the previously oldest one); any
//!   newer entries of the same answer follow in a second callback that
//!   appends. A shell that does not track `load_more` may re-read
//!   `transcript()` after it. `more` says older entries exist on the
//!   daemon. A message that adds nothing makes no callback.
//! - `on_result` is called only for the ops this interface sends that the
//!   plugin answers: `op` is exactly `"decide"` or `"prompt"`; the
//!   plugin's other results are dropped.
//! - Transcript paging: `load_more` asks the plugin for entries from
//!   [`PAGE`] before the oldest held one; entries older than the oldest
//!   held are put in front (the model only appends), newer ones go through
//!   the model. A burst the plugin held back for size (`more` in its
//!   message) is asked for at once.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::ChannelPipe;
use super::lock;
use super::model::{self, Effect, Model};
use crate::api::{
    AgentGroup, AgentSession, AgentState, AgentsEvents, CoreError, PermissionOutcome,
    PermissionRequest, TranscriptEntry, TranscriptKind,
};
use crate::sanitize;
use crate::schema::{self, ClientMsg, Entry, Kind, Outcome, Role, ServerMsg, SessionView, State};

/// The model's channel number for this channel's one remote.
const CHAN: u64 = 0;
/// Entries asked for per `load_more`.
pub(crate) const PAGE: u64 = 200;
/// The refusal text of `decide` on a device that may not answer (the
/// plugin's own words, 18.3).
pub(crate) const NOT_ADMIN: &str = "answering needs an admin device";

/// Whether a `hello` said this peer may answer (18.3: `can_decide`, an
/// additive field: absent means false). Read from the raw message so this
/// works whether or not the compiled schema has the field yet.
fn hello_can_decide(bytes: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Hello {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        can_decide: bool,
    }
    serde_json::from_slice::<Hello>(bytes)
        .ok()
        .is_some_and(|h| h.kind == "hello" && h.can_decide)
}

/// Whether a `sessions` or `status` message tells whether its agents run:
/// the `running` field, added to schema 1 later, which a plugin that has
/// it always sends and an older plugin leaves out. `None`: the message
/// holds no session, so it says nothing either way. Read from the raw
/// message, as `can_decide` is: the compiled schema reads a missing field
/// as `false`.
fn tells_running(bytes: &[u8]) -> Option<bool> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let first = match v.get("type")?.as_str()? {
        "sessions" => v.get("sessions")?.as_array()?.first()?,
        "status" => v.get("session")?,
        _ => return None,
    };
    Some(first.get("running").is_some())
}

/// One `AgentsEvents` call, made after the lock is released.
enum Event {
    Sessions(Vec<AgentSession>),
    Transcript(String, Vec<TranscriptEntry>, bool),
    Permission(PermissionRequest),
    PermissionClosed(String, PermissionOutcome),
    Result(String, bool, String),
    Closed(String),
}

#[derive(Default)]
struct Inner {
    model: Model,
    /// The plugin's `hello` arrived.
    hello: bool,
    /// `hello.can_decide`.
    hello_can_decide: bool,
    /// Sessions the user follows.
    subscribed: BTreeSet<String>,
    /// Expiry of each held request (the model does not keep it).
    expires: BTreeMap<u64, u64>,
    /// The plugin tells whether its agents run: the list is grouped as
    /// the window's is (running first, then recent, each newest first).
    /// An older plugin's list stays one list in its own order.
    grouped: bool,
}

/// The shared part of a channel (the `AgentsChannel` and its feed).
pub(crate) struct Shared {
    pipe: Arc<dyn ChannelPipe>,
    events: Arc<dyn AgentsEvents>,
    /// The opener's admin flag: the effective role of the attachment or
    /// connection (the pairing's role, lowered to what the host's hello
    /// allows now, 7.3); an attachment's follows its reconnects.
    admin: AtomicBool,
    inner: Mutex<Inner>,
    closed: AtomicBool,
}

fn state(s: State) -> AgentState {
    match s {
        State::Unknown => AgentState::Unknown,
        State::Working => AgentState::Working,
        // Started: no prompt yet, so it waits for one.
        State::Started | State::Waiting => AgentState::Waiting,
        State::Attention | State::Permission => AgentState::Attention,
        State::Ended => AgentState::Ended,
    }
}

fn session(v: &SessionView, read_only: bool, grouped: bool) -> AgentSession {
    let group = match (grouped, v.running) {
        (false, _) => AgentGroup::All,
        (true, true) => AgentGroup::Running,
        (true, false) => AgentGroup::Recent,
    };
    let running = grouped && v.running;
    AgentSession {
        id: v.key.clone(),
        agent: v.agent.name().to_owned(),
        title: v.title.clone(),
        cwd: v.cwd.clone().unwrap_or_default(),
        state: state(v.state),
        read_only: v.read_only || read_only,
        updated_ms: v.updated_ms,
        group,
        // Where it runs means nothing for an agent that does not run.
        outside: running && v.outside,
        pid: v.pid.filter(|_| running && v.outside),
        session_name: v
            .session_name
            .clone()
            .filter(|n| running && !v.outside && !n.is_empty()),
        tab: v.tab.filter(|_| running && !v.outside),
    }
}

fn entry(e: &Entry) -> TranscriptEntry {
    let role = match e.role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
        Role::System => "system",
    };
    let kind = match e.kind {
        Kind::Text => TranscriptKind::Text,
        Kind::ToolCall => TranscriptKind::ToolCall,
        Kind::ToolResult => TranscriptKind::ToolResult,
        Kind::Thinking => TranscriptKind::Thinking,
    };
    let text = match (&e.kind, &e.tool) {
        (Kind::ToolCall, Some(t)) if !t.is_empty() => format!("{t}: {}", e.text),
        _ => e.text.clone(),
    };
    TranscriptEntry {
        role: role.to_owned(),
        kind,
        text,
        time_ms: e.time_ms.unwrap_or(0),
    }
}

fn outcome(o: Outcome) -> PermissionOutcome {
    match o {
        Outcome::Allow => PermissionOutcome::Allow,
        Outcome::Deny => PermissionOutcome::Deny,
        Outcome::Timeout => PermissionOutcome::Timeout,
        Outcome::NoWatcher => PermissionOutcome::NoWatcher,
        Outcome::Unverified => PermissionOutcome::Other,
    }
}

impl Inner {
    fn remote(&self) -> Option<&model::Remote> {
        self.model.remotes.get(&CHAN)
    }

    fn read_only(&self) -> bool {
        self.remote().is_none_or(|r| r.read_only)
    }

    fn can_decide(&self, admin: bool) -> bool {
        admin && self.hello && self.hello_can_decide && !self.read_only()
    }

    /// The list: grouped as the window's (`Model::listed`: running ones
    /// first, then the rest, each newest first) when the plugin tells
    /// whether agents run; else every session in the plugin's order.
    fn sessions(&self) -> Vec<AgentSession> {
        let ro = self.read_only();
        if self.grouped {
            return self
                .model
                .listed()
                .iter()
                .map(|l| session(&l.view, ro, true))
                .collect();
        }
        self.remote()
            .map(|r| r.sessions.iter().map(|v| session(v, ro, false)).collect())
            .unwrap_or_default()
    }

    /// The oldest entry held and whether older ones exist.
    fn front(&self, key: &str) -> Option<u64> {
        self.remote()?.transcripts.get(key)?.front().map(|e| e.seq)
    }

    fn transcript(&self, key: &str) -> Vec<TranscriptEntry> {
        self.remote()
            .and_then(|r| r.transcripts.get(key))
            .map(|t| t.iter().map(entry).collect())
            .unwrap_or_default()
    }

    /// The events for what a transcript message added: entries before
    /// `old_front` (a `load_more` page, put in front) and entries after
    /// `old_back` (appended), each in its own event, oldest first.
    fn transcript_events(
        &self,
        key: &str,
        old_front: Option<u64>,
        old_back: Option<u64>,
    ) -> Vec<Event> {
        let more = self.front(key).is_some_and(|s| s > 0);
        let Some(t) = self.remote().and_then(|r| r.transcripts.get(key)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(f) = old_front {
            let older: Vec<TranscriptEntry> =
                t.iter().take_while(|e| e.seq < f).map(entry).collect();
            if !older.is_empty() {
                out.push(Event::Transcript(key.to_owned(), older, more));
            }
        }
        let newer: Vec<TranscriptEntry> = t
            .iter()
            .filter(|e| old_back.is_none_or(|b| e.seq > b))
            .map(entry)
            .collect();
        if !newer.is_empty() {
            out.push(Event::Transcript(key.to_owned(), newer, more));
        }
        out
    }

    fn request(&self, id: u64, admin: bool) -> Option<PermissionRequest> {
        let p = self.remote()?.permissions.get(&id)?;
        Some(PermissionRequest {
            id: id.to_string(),
            agent_session: p.agent_session.clone(),
            tool: p.tool.clone(),
            input_summary: p.input_summary.clone(),
            expires_ms: self.expires.get(&id).copied().unwrap_or(0),
            can_answer: self.can_decide(admin),
        })
    }

    /// Puts entries older than the oldest held in front, sanitised as the
    /// model does; returns the entries left for the model.
    fn prepend_older(&mut self, key: &str, entries: Vec<Entry>) -> Vec<Entry> {
        let Some(front) = self.front(key) else {
            return entries;
        };
        let (older, rest): (Vec<Entry>, Vec<Entry>) =
            entries.into_iter().partition(|e| e.seq < front);
        if older.is_empty() {
            return rest;
        }
        let Some(t) = self
            .model
            .remotes
            .get_mut(&CHAN)
            .and_then(|r| r.transcripts.get_mut(key))
        else {
            return rest;
        };
        // Newest of the older ones first, each strictly before the front.
        for mut e in older.into_iter().rev() {
            if t.len() >= model::MAX_ENTRIES {
                break;
            }
            if t.front().is_some_and(|f| f.seq <= e.seq) {
                continue;
            }
            e.text = sanitize::text(&e.text, model::SHOW_TEXT);
            e.tool = e.tool.map(|x| sanitize::line(&x, 64));
            t.push_front(e);
        }
        rest
    }
}

impl Shared {
    /// A channel over `pipe`: sends `hello` and `list`.
    pub(crate) fn open(
        pipe: Arc<dyn ChannelPipe>,
        admin: bool,
        events: Arc<dyn AgentsEvents>,
    ) -> Result<Arc<Self>, CoreError> {
        let mut inner = Inner::default();
        inner.model.connect(CHAN, 0);
        let s = Arc::new(Self {
            pipe,
            events,
            admin: AtomicBool::new(admin),
            inner: Mutex::new(inner),
            closed: AtomicBool::new(false),
        });
        s.pipe.send(
            ClientMsg::Hello {
                // The phone knows the agents of the first schema only: a
                // later one would send it rows it has no names for.
                schema: schema::SCHEMA_FIRST,
            }
            .encode(),
        )?;
        s.pipe.send(ClientMsg::List.encode())?;
        Ok(s)
    }

    fn admin(&self) -> bool {
        self.admin.load(Ordering::SeqCst)
    }

    /// The opener's role changed (a host lowered or raised it, 7.3):
    /// `decide` and `can_answer` follow at once.
    pub(crate) fn set_admin(&self, admin: bool) {
        self.admin.store(admin, Ordering::SeqCst);
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn send(&self, m: &ClientMsg) -> Result<(), CoreError> {
        if self.is_closed() {
            return Err(CoreError::Unreachable {
                detail: "the agents channel is closed".into(),
            });
        }
        self.pipe.send(m.encode())
    }

    fn deliver(&self, out: Vec<Event>) {
        for e in out {
            match e {
                Event::Sessions(s) => self.events.on_sessions(s),
                Event::Transcript(k, t, more) => self.events.on_transcript(k, t, more),
                Event::Permission(p) => self.events.on_permission(p),
                Event::PermissionClosed(id, o) => self.events.on_permission_closed(id, o),
                Event::Result(op, ok, m) => self.events.on_result(op, ok, m),
                Event::Closed(r) => self.events.on_closed(r),
            }
        }
    }

    /// One message from the plugin.
    pub(crate) fn receive(&self, bytes: &[u8]) {
        if self.is_closed() {
            return;
        }
        let Some(m) = ServerMsg::decode(bytes) else {
            return; // junk, oversized or unknown: ignored, as the GUI does
        };
        let mut out = Vec::new();
        let mut follow_up = None;
        {
            let mut g = lock(&self.inner);
            match m {
                ServerMsg::Hello { .. } => {
                    g.hello = true;
                    g.hello_can_decide = hello_can_decide(bytes);
                    g.model.apply(CHAN, m);
                    // can_answer may have changed for held requests.
                    out.push(Event::Sessions(g.sessions()));
                }
                ServerMsg::Sessions { .. } | ServerMsg::Status { .. } => {
                    if let Some(tells) = tells_running(bytes) {
                        g.grouped = tells;
                    }
                    g.model.apply(CHAN, m);
                    out.push(Event::Sessions(g.sessions()));
                }
                ServerMsg::Transcript {
                    agent_session,
                    from,
                    entries,
                    more,
                } => {
                    if !g.subscribed.contains(&agent_session) {
                        return;
                    }
                    let last_sent = entries.last().map(|e| e.seq);
                    let old_front = g.front(&agent_session);
                    let old_back = g
                        .remote()
                        .and_then(|r| r.transcripts.get(&agent_session))
                        .and_then(|t| t.back())
                        .map(|e| e.seq);
                    let rest = g.prepend_older(&agent_session, entries);
                    g.model.apply(
                        CHAN,
                        ServerMsg::Transcript {
                            agent_session: agent_session.clone(),
                            from,
                            entries: rest,
                            more,
                        },
                    );
                    if more && let Some(l) = last_sent {
                        // Held back for size: ask for the rest at once.
                        follow_up = Some(ClientMsg::Subscribe {
                            agent_session: agent_session.clone(),
                            from: Some(l.saturating_add(1)),
                        });
                    }
                    out.extend(g.transcript_events(&agent_session, old_front, old_back));
                }
                ServerMsg::Permission { expires_ms, .. } => {
                    let effects = g.model.apply(CHAN, m);
                    for e in effects {
                        if let Effect::Ask { id, .. } = e {
                            g.expires.insert(id, expires_ms);
                            if let Some(p) = g.request(id, self.admin()) {
                                out.push(Event::Permission(p));
                            }
                        }
                    }
                }
                ServerMsg::PermissionClosed { .. } => {
                    for e in g.model.apply(CHAN, m) {
                        if let Effect::Closed { id, outcome: o, .. } = e {
                            g.expires.remove(&id);
                            out.push(Event::PermissionClosed(id.to_string(), outcome(o)));
                        }
                    }
                }
                ServerMsg::Result { op, ok, message } => {
                    if let Some(op) = ["decide", "prompt"].into_iter().find(|o| *o == op) {
                        out.push(Event::Result(
                            op.to_owned(),
                            ok,
                            sanitize::line(&message, 256),
                        ));
                    }
                }
                // The hook installation is a desktop task.
                ServerMsg::InstallDiff { .. } => {}
            }
        }
        if let Some(f) = follow_up {
            let _ = self.send(&f);
        }
        self.deliver(out);
    }

    /// The peer or the link ended the channel.
    pub(crate) fn closed_by_peer(&self, reason: &str) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let out = self.drain(reason);
        self.deliver(out);
    }

    /// Closes the channel from this side (idempotent).
    pub(crate) fn shut(&self, reason: &str) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.pipe.close();
        let out = self.drain(reason);
        self.deliver(out);
    }

    /// Held requests end with the channel (no watcher any more).
    fn drain(&self, reason: &str) -> Vec<Event> {
        let mut g = lock(&self.inner);
        let mut out: Vec<Event> = g
            .model
            .disconnect(CHAN)
            .into_iter()
            .filter_map(|e| match e {
                Effect::Closed { id, outcome: o, .. } => {
                    Some(Event::PermissionClosed(id.to_string(), outcome(o)))
                }
                _ => None,
            })
            .collect();
        g.expires.clear();
        out.push(Event::Closed(sanitize::line(reason, 256)));
        out
    }

    pub(crate) fn sessions(&self) -> Vec<AgentSession> {
        lock(&self.inner).sessions()
    }

    pub(crate) fn can_decide(&self) -> bool {
        lock(&self.inner).can_decide(self.admin())
    }

    pub(crate) fn subscribe(&self, key: String) {
        let key = sanitize::line(&key, 160);
        if key.is_empty() {
            return;
        }
        lock(&self.inner).subscribed.insert(key.clone());
        let _ = self.send(&ClientMsg::Subscribe {
            agent_session: key,
            from: None,
        });
    }

    pub(crate) fn unsubscribe(&self, key: &str) {
        {
            let mut g = lock(&self.inner);
            if !g.subscribed.remove(key) {
                return;
            }
            if let Some(r) = g.model.remotes.get_mut(&CHAN) {
                r.transcripts.remove(key);
            }
        }
        let _ = self.send(&ClientMsg::Unsubscribe {
            agent_session: key.to_owned(),
        });
    }

    pub(crate) fn transcript(&self, key: &str) -> Vec<TranscriptEntry> {
        lock(&self.inner).transcript(key)
    }

    pub(crate) fn load_more(&self, key: &str) {
        let from = {
            let g = lock(&self.inner);
            if !g.subscribed.contains(key) {
                return;
            }
            match g.front(key) {
                Some(f) if f > 0 => f.saturating_sub(PAGE),
                _ => return,
            }
        };
        let _ = self.send(&ClientMsg::Subscribe {
            agent_session: key.to_owned(),
            from: Some(from),
        });
    }

    pub(crate) fn pending(&self) -> Vec<PermissionRequest> {
        let g = lock(&self.inner);
        g.remote()
            .map(|r| r.permissions.keys().copied().collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| g.request(id, self.admin()))
            .collect()
    }

    /// Answers a held request. Refused here, with nothing sent, unless this
    /// device may answer (9); the plugin's `result` arrives as `on_result`.
    pub(crate) fn decide(&self, id: &str, allow: bool) -> Result<(), CoreError> {
        let msg = {
            let mut g = lock(&self.inner);
            if !g.can_decide(self.admin()) {
                return Err(CoreError::Refused {
                    detail: NOT_ADMIN.into(),
                });
            }
            let id: u64 = id.parse().map_err(|_| CoreError::Invalid {
                detail: "no such permission request".into(),
            })?;
            g.model.decide(CHAN, id, allow).ok_or(CoreError::Invalid {
                detail: "no such permission request".into(),
            })?
        };
        if self.is_closed() {
            return Err(CoreError::Unreachable {
                detail: "the agents channel is closed".into(),
            });
        }
        self.pipe.send(msg)
    }

    /// Types `text` into the agent's pane (read-write peers, 9).
    pub(crate) fn prompt(&self, key: String, text: &str) -> Result<(), CoreError> {
        let msg = {
            let mut g = lock(&self.inner);
            if g.read_only() {
                return Err(CoreError::ReadOnly);
            }
            let known = g
                .remote()
                .is_some_and(|r| r.sessions.iter().any(|s| s.key == key));
            if !known {
                return Err(CoreError::Invalid {
                    detail: "no such agent session".into(),
                });
            }
            g.model.shown = Some((CHAN, key));
            let m = g.model.prompt(text);
            g.model.shown = None;
            match m {
                Some((_, b)) => b,
                None => {
                    return Err(if text.trim().is_empty() {
                        CoreError::Invalid {
                            detail: "the prompt is empty".into(),
                        }
                    } else {
                        CoreError::ReadOnly
                    });
                }
            }
        };
        if self.is_closed() {
            return Err(CoreError::Unreachable {
                detail: "the agents channel is closed".into(),
            });
        }
        self.pipe.send(msg)
    }
}
