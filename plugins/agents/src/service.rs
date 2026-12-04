//! The plugin's behaviour (remote-sessions spec 17): hook calls, the
//! `agents` channel, discovery and transcript polling on one timer, the
//! permission broker, hook installation. Host calls go through
//! [`Host`]; [`Service::handle`] dispatches the service RPC's calls.
//!
//! The process is single-threaded: the host serialises its calls, so a
//! held permission request is a `pending` hook reply that a later call
//! (`on-channel` with a decision, or `on-timer` at the deadline) finishes.

use std::collections::{BTreeMap, BTreeSet};

use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::remote::{self as rr, ClientRole};
use crabitty_plugin_rpc::value::Value;

use crate::broker::{Admit, Answered, Broker, Outcome};
use crate::hook::{self, Event};
use crate::host::{FsError, Host, Level};
use crate::install;
use crate::registry::{self, Bound, Registry, Tail};
use crate::sanitize;
use crate::schema::{
    Agent, ClientMsg, Entry, MAX_MESSAGE, MAX_PROMPT, SCHEMA, ServerMsg, SessionView, State,
};
use crate::transcript::Format;

/// The timer's period (spec 17.3: transcripts of watched sessions every
/// 500 ms).
pub const TICK_MS: u32 = 500;
/// Unwatched transcripts are polled this often (spec 17.3).
pub const IDLE_POLL_MS: u64 = 5_000;
/// The process scan's period (spec 17.2).
pub const SCAN_MS: u64 = 5_000;
/// The file scan's period while a client is connected (our choice).
pub const FILES_MS: u64 = 60_000;
/// Files modified longer ago than this are not listed (our choice).
pub const RECENT_MS: u64 = 24 * 3600 * 1000;
/// Sessions found through files at most (our choice).
pub const MAX_FILE_SESSIONS: usize = 32;
/// Entries sent when a client subscribes without `from`.
pub const SUBSCRIBE_TAIL: usize = 200;
/// Entry text sent over the channel at most (the ring keeps 64 KiB).
pub const SEND_TEXT: usize = 24 << 10;
/// Transcript messages sent per request at most (the channel's credit is
/// 256 KiB; the client asks again with `from`).
pub const MAX_BURST: usize = 3;
/// `fs.stat` calls per file scan at most.
const MAX_STATS: usize = 512;
/// Permission ids of the demo request start here (never a broker id).
const DEMO_PERMISSION: u64 = 1 << 40;

/// The plugin's settings (manifest `[[settings]]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Seconds a permission request waits (1 to 600).
    pub permission_timeout_s: u64,
    /// Absolute directory globs agents may be started in.
    pub workspaces: Vec<String>,
    /// The launcher the installed hooks run.
    pub launcher: String,
    /// Demo mode at start.
    pub demo: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            permission_timeout_s: 120,
            workspaces: Vec::new(),
            launcher: crabitty_brand::BINARY_NAME.to_owned(),
            demo: false,
        }
    }
}

impl Settings {
    /// From `settings.get-all` (values as TOML text; anything unusable
    /// keeps the default).
    pub fn parse(values: &[(String, String)]) -> Self {
        let mut s = Self::default();
        for (k, v) in values {
            let Ok(t) = toml::from_str::<toml::Table>(&format!("v = {v}")) else {
                continue;
            };
            let Some(v) = t.get("v") else { continue };
            match (k.as_str(), v) {
                ("permission_timeout", toml::Value::Integer(n)) if (1..=600).contains(n) => {
                    s.permission_timeout_s = *n as u64;
                }
                ("workspaces", toml::Value::Array(a)) => {
                    s.workspaces = a
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .filter(|g| g.starts_with('/') && !g.split('/').any(|c| c == ".."))
                        .take(64)
                        .map(str::to_owned)
                        .collect();
                }
                ("launcher", toml::Value::String(l)) if !l.is_empty() => s.launcher = l.clone(),
                ("demo", toml::Value::Boolean(b)) => s.demo = *b,
                _ => {}
            }
        }
        s
    }
}

/// Whether `dir` lies within (or is) a directory matching `glob`
/// (absolute; `*` matches within one component).
pub fn within(glob: &str, dir: &str) -> bool {
    let g: Vec<&str> = glob.split('/').filter(|c| !c.is_empty()).collect();
    let d: Vec<&str> = dir.split('/').filter(|c| !c.is_empty()).collect();
    if !glob.starts_with('/') || !dir.starts_with('/') || d.len() < g.len() {
        return false;
    }
    if d.iter().any(|c| *c == "." || *c == "..") {
        return false;
    }
    g.iter().zip(&d).all(|(g, d)| wildcard(g, d))
}

fn wildcard(p: &str, s: &str) -> bool {
    let (p, s) = (p.as_bytes(), s.as_bytes());
    let (mut pi, mut si, mut star, mut mark) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && p[pi] != b'*' && p[pi] == s[si] {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// A connected client (one channel).
#[derive(Clone, Debug)]
struct Client {
    read_write: bool,
    /// An admin peer of the daemon (`channels2-guest.on-channel-peer`;
    /// false when the host never said).
    admin: bool,
    watching: BTreeSet<String>,
}

impl Client {
    /// May answer permission requests, and so holds them while it watches
    /// (mobile spec 9: read-write and admin; approving a tool call runs a
    /// command as the user, which is administering the host).
    fn can_decide(&self) -> bool {
        self.read_write && self.admin
    }
}

/// Admin flags told for channels whose `opened` has not arrived yet, kept
/// at most (the host opens at most this many channels per plugin).
const MAX_PEERS_AHEAD: usize = 64;

/// What a client that is not an admin peer is told when it answers.
pub const DECIDE_NEEDS_ADMIN: &str = "answering needs an admin device";

/// The plugin.
#[derive(Debug)]
pub struct Service {
    plugin_id: String,
    reg: Registry,
    broker: Broker,
    clients: BTreeMap<u64, Client>,
    /// `on-channel-peer` for channels not opened yet (bounded).
    peers_ahead: BTreeMap<u64, bool>,
    settings: Settings,
    timer: Option<u64>,
    last_scan_ms: u64,
    last_files_ms: Option<u64>,
    demo: bool,
    demo_perm: Option<u64>,
    active: bool,
    /// Messages for channels opened in the current call, sent at the next.
    fresh: std::cell::RefCell<BTreeMap<u64, Vec<Vec<u8>>>>,
}

fn now(h: &mut dyn Host) -> u64 {
    h.now_ms()
}

fn clip_json(s: &str) -> String {
    sanitize::line(s, 256)
}

impl Service {
    /// A new plugin (`plugin_id` is the manifest's id, used in the hook
    /// command).
    pub fn new(plugin_id: &str) -> Self {
        Self {
            plugin_id: plugin_id.to_owned(),
            reg: Registry::default(),
            broker: Broker::default(),
            clients: BTreeMap::new(),
            peers_ahead: BTreeMap::new(),
            settings: Settings::default(),
            timer: None,
            last_scan_ms: 0,
            last_files_ms: None,
            demo: false,
            demo_perm: None,
            active: false,
            fresh: std::cell::RefCell::new(BTreeMap::new()),
        }
    }

    /// The registry (tests).
    pub fn registry(&self) -> &Registry {
        &self.reg
    }

    /// The broker (tests).
    pub fn broker(&self) -> &Broker {
        &self.broker
    }

    /// The settings in force.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    // ---------------------------------------------------------- lifecycle

    /// `guest.activate`.
    pub fn activate(&mut self, h: &mut dyn Host) -> Result<(), String> {
        if self.active {
            return Ok(());
        }
        self.active = true;
        self.settings = Settings::parse(&h.settings());
        self.timer = h.timer(TICK_MS);
        if self.timer.is_none() {
            h.log(
                Level::Warn,
                "no timer: transcripts and the process scan update only on hook calls",
            );
        }
        if self.settings.demo {
            self.set_demo(h, true);
        }
        h.log(
            Level::Info,
            &format!(
                "active; permission requests wait {} s",
                self.settings.permission_timeout_s
            ),
        );
        Ok(())
    }

    /// `guest.deactivate`: every held request ends with no decision.
    pub fn deactivate(&mut self, h: &mut dyn Host) {
        for r in self.broker.release_all() {
            h.hook_release(r.pending.call_id);
            self.decided(h, &r.pending.agent_session, r.id, r.outcome);
        }
        self.active = false;
    }

    // ---------------------------------------------------------- hooks

    /// Watchers of `key` that may decide: only they hold a request (Phase
    /// 5 spec 17.4's "read-write client watches", made "admin client
    /// watches" by mobile spec 9).
    fn deciders(&self, key: &str) -> usize {
        self.clients
            .values()
            .filter(|c| c.can_decide() && c.watching.contains(key))
            .count()
    }

    fn session_of_pane(h: &mut dyn Host, pane: u64) -> Option<u64> {
        h.sessions()
            .into_iter()
            .find(|s| s.panes.contains(&pane))
            .map(|s| s.id)
    }

    /// `hooks-guest.on-hook`.
    pub fn on_hook(&mut self, h: &mut dyn Host, call: rr::HookCall) -> rr::HookReply {
        self.flush(h);
        if !self.active {
            let _ = self.activate(h);
        }
        let e = match hook::parse(&call.hook, &call.args, &call.payload) {
            Ok(e) => e,
            Err(why) => {
                h.log(
                    Level::Debug,
                    &format!("hook {}: ignored ({why:?})", sanitize::line(&call.hook, 32)),
                );
                return rr::HookReply::None;
            }
        };
        let t = now(h);
        let key = registry::key(e.agent, &e.session_id);
        let pane_session = match (call.verified, call.pane) {
            (true, Some(p)) => Some((p, Self::session_of_pane(h, p))),
            _ => None,
        };
        {
            let s = self.reg.entry(e.agent, &e.session_id, t);
            s.updated_ms = t;
            if e.cwd.is_some() {
                s.cwd.clone_from(&e.cwd);
            }
            if let Some(p) = &e.transcript_path
                && s.tail.as_ref().is_none_or(|tl| &tl.path != p)
            {
                s.tail = Some(Tail::new(p.clone(), Format::Claude));
            }
            s.state = match e.event {
                Event::SessionStart => State::Started,
                Event::UserPromptSubmit => State::Working,
                Event::Notification => State::Attention,
                Event::Stop | Event::TurnComplete => State::Waiting,
                Event::SessionEnd => State::Ended,
                Event::PermissionRequest => s.state,
                Event::Other(_) => s.state,
            };
        }
        if let Some((pane, session)) = pane_session {
            if e.event == Event::SessionEnd {
                if let Some(s) = self.reg.sessions.get_mut(&key) {
                    s.pane = None;
                    s.session = None;
                    s.bound = Bound::None;
                }
            } else {
                self.reg.bind(&key, pane, session, Bound::Hook);
            }
        }
        let title = self.reg.sessions[&key].display_title();
        let base = serde_json::json!({
            "agent": e.agent.name(),
            "session_id": e.session_id,
            "title": clip_json(&title),
        });
        match e.event {
            Event::Notification => {
                let mut d = base.clone();
                d["message"] = e
                    .message
                    .as_deref()
                    .map(clip_json)
                    .unwrap_or_default()
                    .into();
                h.emit("waiting", &d.to_string());
            }
            Event::Stop | Event::TurnComplete => h.emit("finished", &base.to_string()),
            _ => {}
        }
        let mut reply = rr::HookReply::None;
        if e.event == Event::PermissionRequest {
            let tool = e.tool.clone().unwrap_or_default();
            let summary = e.input_summary.clone().unwrap_or_default();
            let mut d = base.clone();
            d["tool"] = clip_json(&tool).into();
            h.emit("permission", &d.to_string());
            let admit = self.broker.request(
                t,
                call.call_id,
                call.verified && call.pane.is_some(),
                self.deciders(&key),
                &key,
                &tool,
                &summary,
                self.settings.permission_timeout_s * 1000,
            );
            match admit {
                Admit::Hold(id) => {
                    if let Some(s) = self.reg.sessions.get_mut(&key) {
                        s.state = State::Permission;
                    }
                    h.log(
                        Level::Info,
                        &format!(
                            "permission {id}: {key} asks for {tool}; held for watching clients"
                        ),
                    );
                    let msg = ServerMsg::Permission {
                        id,
                        agent_session: key.clone(),
                        tool,
                        input_summary: summary,
                        expires_ms: t + self.settings.permission_timeout_s * 1000,
                    };
                    self.to_watchers(h, &key, &msg);
                    reply = rr::HookReply::Pending;
                }
                Admit::NoDecision(outcome) => {
                    h.log(
                        Level::Info,
                        &format!(
                            "permission for {key} ({tool}): no decision ({})",
                            outcome.name()
                        ),
                    );
                    let mut d = base;
                    d["outcome"] = outcome.name().into();
                    h.emit("permission-decided", &d.to_string());
                }
            }
        }
        self.status_changed(h, &key);
        // A tail named by this call is read at once, so a watcher sees the
        // entries the hook announced.
        self.poll_one(h, &key, t);
        reply
    }

    /// A request ended: tell watchers, raise the event, fix the state.
    fn decided(&mut self, h: &mut dyn Host, key: &str, id: u64, outcome: Outcome) {
        h.log(Level::Info, &format!("permission {id}: {}", outcome.name()));
        let (agent, sid) = key.split_once(':').unwrap_or(("", key));
        let d = serde_json::json!({"agent": agent, "session_id": sid, "outcome": outcome.name()});
        h.emit("permission-decided", &d.to_string());
        self.to_watchers(h, key, &ServerMsg::PermissionClosed { id, outcome });
        if self.broker.count_for(key) == 0
            && let Some(s) = self.reg.sessions.get_mut(key)
            && s.state == State::Permission
        {
            s.state = State::Working;
        }
        self.status_changed(h, key);
    }

    // ---------------------------------------------------------- channel

    fn send(&self, h: &mut dyn Host, chan: u64, m: &ServerMsg) {
        let b = m.encode();
        if b.len() > MAX_MESSAGE {
            return;
        }
        if let Some(q) = self.fresh.borrow_mut().get_mut(&chan) {
            if q.len() < 64 {
                q.push(b);
            }
            return;
        }
        let _ = h.send(chan, b);
    }

    /// Sends what was queued for channels opened during an earlier call:
    /// the host accepts `channels.send` on a channel only after the
    /// plugin's `opened` handler returned.
    fn flush(&self, h: &mut dyn Host) {
        let queued = std::mem::take(&mut *self.fresh.borrow_mut());
        for (chan, msgs) in queued {
            if self.clients.contains_key(&chan) {
                for b in msgs {
                    let _ = h.send(chan, b);
                }
            }
        }
    }

    fn to_watchers(&self, h: &mut dyn Host, key: &str, m: &ServerMsg) {
        let chans: Vec<u64> = self
            .clients
            .iter()
            .filter(|(_, c)| c.watching.contains(key))
            .map(|(k, _)| *k)
            .collect();
        for c in chans {
            self.send(h, c, m);
        }
    }

    fn view(&self, key: &str) -> Option<SessionView> {
        let s = self.reg.sessions.get(key)?;
        let mut perms = self.broker.count_for(key) as u32;
        if s.demo && self.demo_perm.is_some() && key == crate::demo::permission().0 {
            perms += 1;
        }
        Some(s.view(perms))
    }

    fn status_changed(&self, h: &mut dyn Host, key: &str) {
        let Some(v) = self.view(key) else { return };
        let m = ServerMsg::Status { session: v };
        let chans: Vec<u64> = self.clients.keys().copied().collect();
        for c in chans {
            self.send(h, c, &m);
        }
    }

    fn sessions_msg(&self) -> ServerMsg {
        let mut sessions = Vec::new();
        let mut size = 64;
        for s in self
            .reg
            .ordered()
            .into_iter()
            .take(crate::schema::MAX_SESSIONS)
        {
            let Some(v) = self.view(&s.key) else { continue };
            let n = serde_json::to_vec(&v).map_or(0, |b| b.len()) + 1;
            if size + n > MAX_MESSAGE - 1024 {
                break;
            }
            size += n;
            sessions.push(v);
        }
        ServerMsg::Sessions { sessions }
    }

    fn broadcast_sessions(&self, h: &mut dyn Host) {
        let m = self.sessions_msg();
        let chans: Vec<u64> = self.clients.keys().copied().collect();
        for c in chans {
            self.send(h, c, &m);
        }
    }

    /// Sends transcript entries of `key` from `from` to one channel, in
    /// messages under the size cap, at most [`MAX_BURST`] of them.
    fn send_transcript(&self, h: &mut dyn Host, chan: u64, key: &str, from: u64) {
        let Some(tail) = self.reg.sessions.get(key).and_then(|s| s.tail.as_ref()) else {
            return;
        };
        let all: Vec<&Entry> = tail.ring.since(from).collect();
        let mut i = 0;
        for _ in 0..MAX_BURST {
            if i >= all.len() {
                return;
            }
            let start = all[i].seq;
            let mut entries = Vec::new();
            let mut size = 256 + key.len();
            while i < all.len() {
                let mut e = all[i].clone();
                if e.text.len() > SEND_TEXT {
                    e.text = sanitize::text(&e.text, SEND_TEXT);
                }
                let n = serde_json::to_vec(&e).map_or(0, |b| b.len()) + 1;
                if !entries.is_empty() && size + n > MAX_MESSAGE - 512 {
                    break;
                }
                size += n;
                entries.push(e);
                i += 1;
            }
            let more = i < all.len();
            self.send(
                h,
                chan,
                &ServerMsg::Transcript {
                    agent_session: key.to_owned(),
                    from: start,
                    entries,
                    more,
                },
            );
        }
    }

    fn result(&self, h: &mut dyn Host, chan: u64, op: &str, ok: bool, message: impl Into<String>) {
        self.send(
            h,
            chan,
            &ServerMsg::Result {
                op: op.into(),
                ok,
                message: message.into(),
            },
        );
    }

    /// `channels-guest.on-channel`.
    pub fn on_channel(&mut self, h: &mut dyn Host, ev: rr::ChannelEvent) {
        self.flush(h);
        if !self.active {
            let _ = self.activate(h);
        }
        match ev {
            rr::ChannelEvent::Opened(o) => {
                if o.name != "agents" {
                    h.close(o.chan);
                    return;
                }
                let read_write = o.role == ClientRole::ReadWrite;
                // The host tells the admin flag before `opened`; a host
                // that does not (older) leaves every client not admin.
                let admin = self.peers_ahead.remove(&o.chan).unwrap_or(false);
                self.fresh.borrow_mut().insert(o.chan, Vec::new());
                let client = Client {
                    read_write,
                    admin,
                    watching: BTreeSet::new(),
                };
                let hello = self.hello(&client);
                self.clients.insert(o.chan, client);
                self.send(h, o.chan, &hello);
                // A new client sees files at once.
                self.last_files_ms = None;
                let t = now(h);
                self.scan_files(h, t);
                let m = self.sessions_msg();
                self.send(h, o.chan, &m);
            }
            rr::ChannelEvent::Data(chan, bytes) => self.on_data(h, chan, &bytes),
            rr::ChannelEvent::Closed(chan, _) => {
                self.peers_ahead.remove(&chan);
                if let Some(c) = self.clients.remove(&chan) {
                    for key in c.watching {
                        self.watchers_changed(h, &key);
                    }
                }
            }
        }
    }

    fn hello(&self, c: &Client) -> ServerMsg {
        ServerMsg::Hello {
            schema: SCHEMA,
            read_only: !c.read_write,
            demo: self.demo,
            can_decide: c.can_decide(),
        }
    }

    /// `channels2-guest.on-channel-peer` (mobile spec 18.3): whether the
    /// client of a channel is an admin peer of the daemon. The host calls
    /// it before the channel's `opened`; the flag is kept until then (at
    /// most [`MAX_PEERS_AHEAD`] channels). Should it arrive for a channel
    /// already open, the client's flag changes, it is greeted again with
    /// the new `can_decide`, and requests only it held end.
    pub fn on_channel_peer(&mut self, h: &mut dyn Host, peer: rr::ChannelPeer) {
        self.flush(h);
        if let Some(c) = self.clients.get_mut(&peer.chan) {
            if c.admin == peer.admin {
                return;
            }
            c.admin = peer.admin;
            let c = c.clone();
            let hello = self.hello(&c);
            self.send(h, peer.chan, &hello);
            if !peer.admin {
                for key in c.watching {
                    self.watchers_changed(h, &key);
                }
            }
            return;
        }
        if self.peers_ahead.len() >= MAX_PEERS_AHEAD && !self.peers_ahead.contains_key(&peer.chan) {
            // Channel ids grow: the oldest flag is the least likely to
            // still see its `opened`.
            self.peers_ahead.pop_first();
        }
        self.peers_ahead.insert(peer.chan, peer.admin);
    }

    fn watchers_changed(&mut self, h: &mut dyn Host, key: &str) {
        let n = self.deciders(key);
        for r in self.broker.watchers_changed(key, n) {
            h.hook_release(r.pending.call_id);
            self.decided(h, key, r.id, r.outcome);
        }
    }

    fn on_data(&mut self, h: &mut dyn Host, chan: u64, bytes: &[u8]) {
        let Some(client) = self.clients.get(&chan).cloned() else {
            return;
        };
        let Some(msg) = ClientMsg::decode(bytes) else {
            self.result(h, chan, "decode", false, "not a message of schema 1");
            return;
        };
        if msg.needs_write() && !client.read_write {
            // The host drops a read-only client's messages on an `observe`
            // channel; this is the second check (spec 17.4: read-only
            // answers are dropped).
            h.log(Level::Info, "a read-only client's request was dropped");
            return;
        }
        match msg {
            ClientMsg::Hello { .. } => {}
            ClientMsg::List => {
                let m = self.sessions_msg();
                self.send(h, chan, &m);
            }
            ClientMsg::Subscribe {
                agent_session,
                from,
            } => {
                if !self.reg.sessions.contains_key(&agent_session) {
                    self.result(h, chan, "subscribe", false, "no such agent session");
                    return;
                }
                if let Some(c) = self.clients.get_mut(&chan) {
                    if c.watching.len() >= 64 && !c.watching.contains(&agent_session) {
                        self.result(h, chan, "subscribe", false, "watching 64 sessions already");
                        return;
                    }
                    c.watching.insert(agent_session.clone());
                }
                let t = now(h);
                self.poll_one(h, &agent_session, t);
                if let Some(v) = self.view(&agent_session) {
                    self.send(h, chan, &ServerMsg::Status { session: v });
                }
                let start = from.unwrap_or_else(|| {
                    self.reg.sessions[&agent_session]
                        .tail
                        .as_ref()
                        .map_or(0, |t| t.ring.tail_start(SUBSCRIBE_TAIL))
                });
                self.send_transcript(h, chan, &agent_session, start);
                let held: Vec<ServerMsg> = self
                    .broker
                    .pending()
                    .filter(|(_, p)| p.agent_session == agent_session)
                    .map(|(id, p)| ServerMsg::Permission {
                        id,
                        agent_session: agent_session.clone(),
                        tool: p.tool.clone(),
                        input_summary: p.input_summary.clone(),
                        expires_ms: p.deadline_ms,
                    })
                    .collect();
                for m in held {
                    self.send(h, chan, &m);
                }
                if let Some(id) = self.demo_perm {
                    let (k, tool, input_summary) = crate::demo::permission();
                    if k == agent_session {
                        self.send(
                            h,
                            chan,
                            &ServerMsg::Permission {
                                id,
                                agent_session: k,
                                tool,
                                input_summary,
                                expires_ms: t + 3_600_000,
                            },
                        );
                    }
                }
            }
            ClientMsg::Unsubscribe { agent_session } => {
                if let Some(c) = self.clients.get_mut(&chan) {
                    c.watching.remove(&agent_session);
                }
                self.watchers_changed(h, &agent_session);
            }
            ClientMsg::Decide { id, allow } => self.decide(h, chan, id, allow, &client),
            ClientMsg::Prompt {
                agent_session,
                text,
            } => self.prompt(h, chan, &agent_session, &text),
            ClientMsg::Spawn {
                agent,
                session,
                cwd,
            } => self.spawn(h, chan, agent, session, &cwd),
            ClientMsg::InstallPreview { agent, remove } => self.preview(h, chan, agent, remove),
            ClientMsg::InstallApply {
                agent,
                remove,
                token,
            } => self.apply(h, chan, agent, remove, &token),
            ClientMsg::Demo { on } => {
                self.set_demo(h, on);
                self.result(
                    h,
                    chan,
                    "demo",
                    true,
                    if on { "demo on" } else { "demo off" },
                );
            }
        }
    }

    fn decide(&mut self, h: &mut dyn Host, chan: u64, id: u64, allow: bool, client: &Client) {
        if !client.can_decide() {
            // Mobile spec 9, 18.3: refused before anything is looked up,
            // so the answer neither decides nor ends nor reveals a request.
            h.log(
                Level::Info,
                &format!(
                    "permission {id}: an answer from a client that is not an admin was refused"
                ),
            );
            self.result(h, chan, "decide", false, DECIDE_NEEDS_ADMIN);
            return;
        }
        let read_write = client.read_write;
        if Some(id) == self.demo_perm {
            self.demo_perm = None;
            let (key, ..) = crate::demo::permission();
            let outcome = if allow { Outcome::Allow } else { Outcome::Deny };
            self.to_watchers(h, &key, &ServerMsg::PermissionClosed { id, outcome });
            if let Some(s) = self.reg.sessions.get_mut(&key) {
                s.state = State::Working;
            }
            self.status_changed(h, &key);
            self.result(
                h,
                chan,
                "decide",
                true,
                "demo: nothing was sent to an agent",
            );
            return;
        }
        match self.broker.answer(id, read_write, allow) {
            Answered::Decided(r) => {
                let delivered = h.hook_reply(r.call_id, hook::claude_decision(allow));
                if !delivered {
                    h.log(
                        Level::Warn,
                        &format!("permission {id}: the answer came after the hook had ended"),
                    );
                }
                self.decided(h, &r.pending.agent_session, id, r.outcome);
                self.result(
                    h,
                    chan,
                    "decide",
                    delivered,
                    if delivered {
                        "answered"
                    } else {
                        "the request had already ended"
                    },
                );
            }
            Answered::ReadOnly => h.log(
                Level::Info,
                &format!("permission {id}: a read-only answer was dropped"),
            ),
            Answered::Unknown => self.result(
                h,
                chan,
                "decide",
                false,
                "no such request (answered or ended)",
            ),
        }
    }

    fn prompt(&mut self, h: &mut dyn Host, chan: u64, key: &str, text: &str) {
        let Some(s) = self.reg.sessions.get(key) else {
            self.result(h, chan, "prompt", false, "no such agent session");
            return;
        };
        let Some(pane) = s.pane.filter(|_| !s.read_only()) else {
            self.result(
                h,
                chan,
                "prompt",
                false,
                "this agent session does not run in a session pane",
            );
            return;
        };
        // Typed text, literally, then Enter (spec 17.5); controls are
        // removed so a prompt cannot carry key sequences, newlines become
        // spaces (a newline would submit early).
        let line = sanitize::line(text, MAX_PROMPT);
        if line.is_empty() {
            self.result(h, chan, "prompt", false, "empty prompt");
            return;
        }
        match h.send_text(pane, &format!("{line}\r")) {
            Ok(()) => self.result(h, chan, "prompt", true, "sent"),
            Err(e) => self.result(h, chan, "prompt", false, sanitize::line(&e, 256)),
        }
    }

    fn spawn(&mut self, h: &mut dyn Host, chan: u64, agent: Agent, session: u64, cwd: &str) {
        if !sanitize::valid_agent_path(cwd) || !cwd.starts_with('/') {
            self.result(
                h,
                chan,
                "spawn",
                false,
                "the directory must be an absolute path",
            );
            return;
        }
        if !self.settings.workspaces.iter().any(|g| within(g, cwd)) {
            self.result(
                h,
                chan,
                "spawn",
                false,
                "the directory is not within the plugin's `workspaces` setting",
            );
            return;
        }
        match h.open_in_session(session, vec![agent.name().to_owned()], Some(cwd.to_owned())) {
            Ok(pane) => {
                h.log(
                    Level::Info,
                    &format!("started {} in pane {pane}", agent.name()),
                );
                self.result(h, chan, "spawn", true, format!("started in pane {pane}"));
            }
            Err(e) => self.result(h, chan, "spawn", false, sanitize::line(&e, 256)),
        }
    }

    fn plan(
        &mut self,
        h: &mut dyn Host,
        agent: Agent,
        remove: bool,
    ) -> Result<(Option<Vec<u8>>, install::Plan), String> {
        let path = install::settings_path(agent);
        let current = match h.read_all(path, crate::json::MAX_INPUT) {
            Ok(c) => c,
            Err(FsError::NotFound) => None,
            Err(FsError::Denied) => return Err(format!("{path} is not granted to the plugin")),
            Err(FsError::Other(m)) => return Err(format!("{path}: {}", sanitize::line(&m, 200))),
        };
        let plan = match agent {
            Agent::Claude => install::plan_claude(
                current.as_deref(),
                &self.settings.launcher,
                &self.plugin_id,
                self.settings.permission_timeout_s,
                remove,
            ),
            Agent::Codex => install::plan_codex(
                current.as_deref(),
                &self.settings.launcher,
                &self.plugin_id,
                remove,
            ),
        };
        Ok((current, plan))
    }

    fn preview(&mut self, h: &mut dyn Host, chan: u64, agent: Agent, remove: bool) {
        let path = install::settings_path(agent).to_owned();
        match self.plan(h, agent, remove) {
            Ok((current, plan)) => {
                let token = if plan.new.is_some() {
                    install::token_of(current.as_deref())
                } else {
                    String::new()
                };
                let mut diff = plan.diff;
                if diff.len() > MAX_MESSAGE - 4096 {
                    diff = sanitize::text(&diff, MAX_MESSAGE - 4096);
                }
                self.send(
                    h,
                    chan,
                    &ServerMsg::InstallDiff {
                        agent,
                        remove,
                        path,
                        diff,
                        token,
                        note: plan.note,
                    },
                );
            }
            Err(e) => self.result(h, chan, "install_preview", false, e),
        }
    }

    fn apply(&mut self, h: &mut dyn Host, chan: u64, agent: Agent, remove: bool, token: &str) {
        let op = "install_apply";
        let (current, plan) = match self.plan(h, agent, remove) {
            Ok(x) => x,
            Err(e) => return self.result(h, chan, op, false, e),
        };
        if token.is_empty() || install::token_of(current.as_deref()) != token {
            return self.result(
                h,
                chan,
                op,
                false,
                "the file changed since the preview; preview again",
            );
        }
        let Some(new) = plan.new else {
            return self.result(h, chan, op, false, plan.note);
        };
        let path = install::settings_path(agent);
        match h.replace_if(path, &new, &install::expected_of(token)) {
            Ok(true) => {
                h.log(
                    Level::Info,
                    &format!(
                        "{} {path} after the user confirmed the diff",
                        if remove {
                            "removed the hooks from"
                        } else {
                            "installed the hooks in"
                        }
                    ),
                );
                self.result(h, chan, op, true, format!("{path} written"));
            }
            Ok(false) => self.result(
                h,
                chan,
                op,
                false,
                "the file changed since the preview; preview again",
            ),
            Err(e) => self.result(h, chan, op, false, sanitize::line(&e, 256)),
        }
    }

    fn set_demo(&mut self, h: &mut dyn Host, on: bool) {
        self.demo = on;
        if on {
            let t = now(h);
            crate::demo::populate(&mut self.reg, t);
            self.demo_perm = Some(DEMO_PERMISSION + t % 1000);
        } else {
            crate::demo::clear(&mut self.reg);
            for c in self.clients.values_mut() {
                c.watching.retain(|k| {
                    !crate::demo::IDS
                        .iter()
                        .any(|(a, id)| registry::key(*a, id) == *k)
                });
            }
            self.demo_perm = None;
        }
        self.broadcast_sessions(h);
    }

    // ---------------------------------------------------------- timer

    /// `guest.on-timer`.
    pub fn on_timer(&mut self, h: &mut dyn Host) {
        self.flush(h);
        let t = now(h);
        for r in self.broker.expire(t) {
            h.hook_release(r.pending.call_id);
            self.decided(h, &r.pending.agent_session, r.id, r.outcome);
        }
        if t.saturating_sub(self.last_scan_ms) >= SCAN_MS {
            self.last_scan_ms = t;
            self.scan_panes(h, t);
        }
        if !self.clients.is_empty() {
            self.scan_files(h, t);
        }
        let keys: Vec<String> = self.reg.sessions.keys().cloned().collect();
        for k in keys {
            self.poll_one(h, &k, t);
        }
    }

    fn watched(&self, key: &str) -> bool {
        self.clients.values().any(|c| c.watching.contains(key))
    }

    /// Reads what was appended to one session's transcript, when due.
    fn poll_one(&mut self, h: &mut dyn Host, key: &str, t: u64) {
        let watched = self.watched(key);
        let Some(s) = self.reg.sessions.get_mut(key) else {
            return;
        };
        let agent = s.agent;
        let Some(tail) = s.tail.as_mut() else { return };
        if tail.failed || tail.path.is_empty() {
            return;
        }
        let every = if watched {
            u64::from(TICK_MS)
        } else {
            IDLE_POLL_MS
        };
        if tail.polled_ms != 0 && t.saturating_sub(tail.polled_ms) < every.saturating_sub(50) {
            return;
        }
        tail.polled_ms = t;
        tail.format = match agent {
            Agent::Claude => Format::Claude,
            Agent::Codex => Format::Codex,
        };
        let path = tail.path.clone();
        let mut first = None;
        let mut meta = crate::transcript::Meta::default();
        // A first read of a long transcript starts near its end.
        if tail.offset == 0
            && let Ok((size, _, _)) = h.stat(&path)
            && size > registry::FIRST_READ
        {
            tail.offset = size - registry::FIRST_READ;
            tail.lines.reset();
            // The partial first line is dropped by skipping to a newline.
            let (b, _) = h.read_from(&path, tail.offset, 1 << 20).unwrap_or_default();
            if let Some(nl) = b.iter().position(|x| *x == b'\n') {
                tail.offset += nl as u64 + 1;
            }
        }
        for _ in 0..4 {
            match h.read_from(&path, tail.offset, registry::READ_CHUNK) {
                Ok((bytes, size)) => {
                    if size < tail.offset {
                        tail.reset();
                        continue;
                    }
                    if bytes.is_empty() {
                        break;
                    }
                    let n = bytes.len();
                    let (f, m) = tail.feed(&bytes);
                    if first.is_none() {
                        first = f;
                    }
                    if meta.cwd.is_none() {
                        meta.cwd = m.cwd;
                    }
                    if n < registry::READ_CHUNK {
                        break;
                    }
                }
                Err(e) => {
                    tail.failed = true;
                    h.forget(&path);
                    h.log(
                        Level::Info,
                        &format!(
                            "transcript of {key} not readable: {}",
                            match e {
                                FsError::NotFound => "gone".to_owned(),
                                FsError::Denied => "not granted".to_owned(),
                                FsError::Other(m) => sanitize::line(&m, 128),
                            }
                        ),
                    );
                    break;
                }
            }
        }
        if s.cwd.is_none() {
            s.cwd = meta.cwd;
        }
        if let Some(from) = first {
            s.updated_ms = s.updated_ms.max(t);
            let chans: Vec<u64> = self
                .clients
                .iter()
                .filter(|(_, c)| c.watching.contains(key))
                .map(|(k, _)| *k)
                .collect();
            for c in chans {
                self.send_transcript(h, c, key, from);
            }
            self.status_changed(h, key);
        }
    }

    /// The process scan (spec 17.2 item 2).
    fn scan_panes(&mut self, h: &mut dyn Host, t: u64) {
        let panes = h.panes();
        let sessions = h.sessions();
        let session_of = |p: u64| sessions.iter().find(|s| s.panes.contains(&p)).map(|s| s.id);
        let mut running: BTreeMap<u64, Agent> = BTreeMap::new();
        for p in &panes {
            if let Some(a) = p.foreground.as_deref().and_then(Agent::from_name) {
                running.insert(p.id, a);
            }
        }
        // Bindings whose pane no longer runs that agent end (placeholders
        // go).
        let stale: Vec<String> = self
            .reg
            .sessions
            .values()
            .filter(|s| match s.pane {
                Some(p) => {
                    !panes.iter().any(|x| x.id == p)
                        || (s.bound == Bound::Scan && running.get(&p) != Some(&s.agent))
                }
                None => false,
            })
            .map(|s| s.key.clone())
            .collect();
        let mut changed = false;
        for k in stale {
            changed = true;
            if k.split_once(':')
                .is_some_and(|(_, id)| id.starts_with("pane-"))
            {
                self.reg.sessions.remove(&k);
            } else if let Some(s) = self.reg.sessions.get_mut(&k) {
                s.pane = None;
                s.session = None;
                s.bound = Bound::None;
            }
        }
        for (pane, agent) in running {
            if self.reg.by_pane(pane).is_some_and(|s| s.agent == agent) {
                continue;
            }
            let info = panes.iter().find(|p| p.id == pane);
            let cwd = info
                .and_then(|p| p.cwd.clone())
                .filter(|c| sanitize::valid_agent_path(c));
            let found = match (agent, &cwd) {
                (Agent::Claude, Some(c)) => self.newest_claude(h, &registry::claude_project_dir(c)),
                _ => None,
            };
            let (id, path) = match found {
                Some((id, path)) => (id, Some(path)),
                None => (format!("pane-{pane}"), None),
            };
            let s = self.reg.entry(agent, &id, t);
            if s.cwd.is_none() {
                s.cwd = cwd;
            }
            if let Some(p) = path
                && s.tail.is_none()
            {
                s.tail = Some(Tail::new(p, Format::Claude));
            }
            if s.state == State::Unknown || s.state == State::Ended {
                s.state = State::Started;
            }
            s.updated_ms = t;
            let key = s.key.clone();
            self.reg.bind(&key, pane, session_of(pane), Bound::Scan);
            changed = true;
        }
        if changed {
            self.broadcast_sessions(h);
        }
    }

    /// The newest transcript of a Claude Code project directory.
    fn newest_claude(&mut self, h: &mut dyn Host, dir: &str) -> Option<(String, String)> {
        if dir.is_empty() || dir.len() > 255 {
            return None;
        }
        let base = format!("~/.claude/projects/{dir}");
        let names = h.list_dir(&base).ok()?;
        let mut best: Option<(u64, String, String)> = None;
        for n in names.iter().rev().take(64) {
            let Some(id) = n
                .strip_suffix(".jsonl")
                .filter(|i| sanitize::valid_session_id(i))
            else {
                continue;
            };
            let p = format!("{base}/{n}");
            if let Ok((_, mtime, false)) = h.stat(&p)
                && best.as_ref().is_none_or(|b| mtime > b.0)
            {
                best = Some((mtime, id.to_owned(), p));
            }
        }
        best.map(|(_, id, p)| (id, p))
    }

    /// The file scan (spec 17.2 item 3): recent transcripts, shown
    /// read-only unless a pane is bound later.
    fn scan_files(&mut self, h: &mut dyn Host, t: u64) {
        if self
            .last_files_ms
            .is_some_and(|l| t.saturating_sub(l) < FILES_MS)
        {
            return;
        }
        self.last_files_ms = Some(t);
        let mut found: Vec<(u64, Agent, String, String)> = Vec::new();
        let mut stats = 0;
        let safe = |n: &str| {
            !n.is_empty()
                && n.len() <= 255
                && !n.starts_with('.')
                && !n.contains(['/', '\\'])
                && !n
                    .chars()
                    .any(|c| sanitize::is_hidden(c) || c == '\n' || c == '\t')
        };
        // Claude Code: every project directory, its .jsonl files.
        if let Ok(dirs) = h.list_dir("~/.claude/projects") {
            for d in dirs.iter().filter(|d| safe(d)).take(256) {
                let base = format!("~/.claude/projects/{d}");
                let Ok(names) = h.list_dir(&base) else {
                    continue;
                };
                for n in names.iter().filter(|n| safe(n)).rev().take(64) {
                    let Some(id) = n
                        .strip_suffix(".jsonl")
                        .filter(|i| sanitize::valid_session_id(i))
                    else {
                        continue;
                    };
                    if stats >= MAX_STATS {
                        break;
                    }
                    stats += 1;
                    let p = format!("{base}/{n}");
                    if let Ok((_, mtime, false)) = h.stat(&p)
                        && t.saturating_sub(mtime) <= RECENT_MS
                    {
                        found.push((mtime, Agent::Claude, id.to_owned(), p));
                    }
                }
            }
        }
        // Codex: the newest year, month and the two newest days.
        let newest = |h: &mut dyn Host, base: &str, n: usize| -> Vec<String> {
            h.list_dir(base)
                .map(|v| {
                    v.into_iter()
                        .filter(|x| safe(x) && x.bytes().all(|b| b.is_ascii_digit()))
                        .rev()
                        .take(n)
                        .map(|x| format!("{base}/{x}"))
                        .collect()
                })
                .unwrap_or_default()
        };
        for y in newest(h, "~/.codex/sessions", 1) {
            for m in newest(h, &y, 1) {
                for d in newest(h, &m, 2) {
                    let Ok(names) = h.list_dir(&d) else { continue };
                    for n in names.iter().filter(|n| safe(n)).rev().take(64) {
                        let Some(id) = registry::codex_id_from_name(n) else {
                            continue;
                        };
                        if stats >= MAX_STATS {
                            break;
                        }
                        stats += 1;
                        let p = format!("{d}/{n}");
                        if let Ok((_, mtime, false)) = h.stat(&p)
                            && t.saturating_sub(mtime) <= RECENT_MS
                        {
                            found.push((mtime, Agent::Codex, id, p));
                        }
                    }
                }
            }
        }
        found.sort_by_key(|a| std::cmp::Reverse(a.0));
        let mut changed = false;
        for (mtime, agent, id, path) in found.into_iter().take(MAX_FILE_SESSIONS) {
            let new = !self.reg.sessions.contains_key(&registry::key(agent, &id));
            let s = self.reg.entry(agent, &id, mtime);
            if s.tail.is_none() {
                s.tail = Some(Tail::new(
                    path,
                    match agent {
                        Agent::Claude => Format::Claude,
                        Agent::Codex => Format::Codex,
                    },
                ));
            }
            if new {
                s.updated_ms = mtime;
                changed = true;
            }
        }
        if changed {
            self.broadcast_sessions(h);
        }
    }

    // ---------------------------------------------------------- RPC

    /// Answers one host call of the plugin's exports.
    pub fn handle(&mut self, h: &mut dyn Host, name: &str, args: &[u8]) -> Response {
        use crabitty_plugin_rpc::remote::names as n;
        let ok_unit = || Response::Returned(Vec::new());
        match name {
            "guest.activate" => Response::Returned(self.activate(h).to_bytes()),
            "guest.deactivate" => {
                self.deactivate(h);
                ok_unit()
            }
            "guest.on-timer" => {
                self.on_timer(h);
                ok_unit()
            }
            "guest.on-events" | "guest.on-ui" => ok_unit(),
            "guest.run-action" => Response::Returned(
                Result::<(), String>::Err(
                    "this plugin has no actions in the background session service".into(),
                )
                .to_bytes(),
            ),
            "guest.save-state" => {
                Response::Returned(None::<crabitty_plugin_rpc::value::Bytes>.to_bytes())
            }
            n::ON_HOOK => match rr::OnHookArgs::from_bytes(args) {
                Ok((call,)) => Response::Returned(self.on_hook(h, call).to_bytes()),
                Err(e) => Response::Failed(e.to_string()),
            },
            n::ON_CHANNEL => match rr::OnChannelArgs::from_bytes(args) {
                Ok((ev,)) => {
                    self.on_channel(h, ev);
                    ok_unit()
                }
                Err(e) => Response::Failed(e.to_string()),
            },
            n::ON_CHANNEL_PEER => match rr::OnChannelPeerArgs::from_bytes(args) {
                Ok((peer,)) => {
                    self.on_channel_peer(h, peer);
                    ok_unit()
                }
                Err(e) => Response::Failed(e.to_string()),
            },
            // Not provided: the host treats `failed` as "not exported".
            other => Response::Failed(format!("unknown function {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_parse() {
        let s = Settings::parse(&[
            ("permission_timeout".into(), "300".into()),
            (
                "workspaces".into(),
                "[\"/w/*\", \"relative\", \"/a/../b\"]".into(),
            ),
            ("launcher".into(), "\"/opt/l\"".into()),
            ("demo".into(), "true".into()),
        ]);
        assert_eq!(s.permission_timeout_s, 300);
        assert_eq!(s.workspaces, vec!["/w/*".to_owned()]);
        assert_eq!(s.launcher, "/opt/l");
        assert!(s.demo);
        let s = Settings::parse(&[("permission_timeout".into(), "9999".into())]);
        assert_eq!(s.permission_timeout_s, 120);
        assert_eq!(Settings::parse(&[]).launcher, crabitty_brand::BINARY_NAME);
    }

    /// `~` is not expanded (the sandboxed plugin does not know the home
    /// directory's path, and guessing it from a client's `cwd` would let
    /// the client choose it): `~`, `~/x` and `~user/x` globs are dropped,
    /// so they allow nothing, and the manifest says so.
    #[test]
    fn tilde_globs_allow_nothing() {
        let s = Settings::parse(&[(
            "workspaces".into(),
            "[\"~\", \"~/work\", \"~root/x\", \"/srv/*\"]".into(),
        )]);
        assert_eq!(s.workspaces, vec!["/srv/*".to_owned()]);
        assert!(!within("~/work", "/home/u/work"));
        let manifest: toml::Table =
            toml::from_str(include_str!("../plugin.toml")).expect("manifest parses");
        let ws = manifest["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["key"].as_str() == Some("workspaces"))
            .expect("the workspaces setting");
        let text = ws["description"].as_str().unwrap();
        assert!(text.contains("`~` is not expanded"), "{text}");
    }

    #[test]
    fn workspaces() {
        assert!(within("/home/u/work", "/home/u/work"));
        assert!(within("/home/u/work", "/home/u/work/a/b"));
        assert!(within("/home/*/work", "/home/u/work/x"));
        assert!(!within("/home/u/work", "/home/u/workshop"));
        assert!(!within("/home/u/work", "/home/u"));
        assert!(!within("/home/u/work", "/home/u/work/../../etc"));
        assert!(!within("relative", "/x"));
    }
}
