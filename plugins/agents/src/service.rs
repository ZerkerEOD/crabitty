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
use crate::live::{self, Candidate, Claim, Running, StartUnit};
use crate::registry::{self, Bound, Registry, Tail};
use crate::sanitize;
use crate::schema::{
    Agent, ClientMsg, Entry, MAX_MESSAGE, MAX_PROMPT, SCHEMA, ServerMsg, SessionView, State,
};
use crate::transcript::Format;

/// The timer's period (spec 17.3: transcripts of watched sessions every
/// 500 ms).
pub const TICK_MS: u32 = 500;
/// Unwatched transcripts are polled this often (spec 17.3). Only a
/// watched transcript is read at all; the constant stays for watchers
/// whose tick was missed.
pub const IDLE_POLL_MS: u64 = 5_000;
/// The process scan's period (spec 17.2).
pub const SCAN_MS: u64 = 5_000;
/// How long a program outside the panes must have run before it counts as
/// an agent, and how soon the scan looks again after it met a younger one.
/// A helper another tool starts for an instant (an agent's own command
/// line asked for a list every few seconds) is not an agent; counted, it
/// would make the number of agents come and go.
pub const CONFIRM_MS: u64 = 2_000;
/// The file scan's period while a client is connected or an agent runs
/// (our choice); a new agent program starts one at once.
pub const FILES_MS: u64 = 60_000;
/// Project folders of Claude Code looked at per file scan at most, the
/// most recently changed first.
pub const MAX_FOLDERS: usize = 512;
/// Transcripts looked at per folder at most, newest first.
pub const PER_FOLDER: usize = 32;
/// Codex day folders looked at per file scan at most, newest first.
pub const CODEX_DAYS: usize = 31;
/// Transcript heads read per scan at most (each at most [`PEEK_BYTES`]).
pub const MAX_PEEKS: usize = 64;
/// Bytes of a transcript's head read to learn its session id and folder.
pub const PEEK_BYTES: usize = 64 << 10;
/// Files remembered by the index at most.
pub const MAX_FILES: usize = 4096;
/// A pane a verified hook call came from this recently stays the agent's
/// even when the process list does not show the agent there (the list
/// was taken a moment before the program started, or the hook came from
/// a helper of the agent's): hooks are the exact source.
pub const HOOK_GRACE_MS: u64 = 10_000;
/// Entries sent when a client subscribes without `from`.
pub const SUBSCRIBE_TAIL: usize = 200;
/// Entry text sent over the channel at most (the ring keeps 64 KiB).
pub const SEND_TEXT: usize = 24 << 10;
/// Transcript messages sent per request at most (the channel's credit is
/// 256 KiB; the client asks again with `from`).
pub const MAX_BURST: usize = 3;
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
    /// Agents that no longer run are listed while their transcript
    /// changed within this many hours (0: none are listed).
    pub recent_hours: u64,
    /// Agents that no longer run are listed at most this many.
    pub recent_max: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            permission_timeout_s: 120,
            workspaces: Vec::new(),
            launcher: crabitty_brand::BINARY_NAME.to_owned(),
            demo: false,
            recent_hours: 24,
            recent_max: 20,
        }
    }
}

impl Settings {
    /// The oldest transcript time listed as recent (`None`: the group is
    /// off).
    pub fn recent_cutoff(&self, now_ms: u64) -> Option<u64> {
        (self.recent_hours > 0).then(|| now_ms.saturating_sub(self.recent_hours * 3_600_000))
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
                        .filter(|g| {
                            absolute(g).is_some() && !g.split(['/', '\\']).any(|c| c == "..")
                        })
                        .take(64)
                        .map(str::to_owned)
                        .collect();
                }
                ("launcher", toml::Value::String(l)) if !l.is_empty() => s.launcher = l.clone(),
                ("demo", toml::Value::Boolean(b)) => s.demo = *b,
                ("recent_hours", toml::Value::Integer(n)) if (0..=8760).contains(n) => {
                    s.recent_hours = *n as u64;
                }
                ("recent_max", toml::Value::Integer(n)) if (1..=200).contains(n) => {
                    s.recent_max = *n as usize;
                }
                _ => {}
            }
        }
        s
    }
}

/// How a path is absolute: from `/` (Linux, macOS) or from a drive
/// (`C:\` or `C:/`, Windows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Root {
    /// `/...`.
    Slash,
    /// `X:\...` or `X:/...`.
    Drive,
}

/// Whether `p` is absolute, and how.
pub fn absolute(p: &str) -> Option<Root> {
    let b = p.as_bytes();
    if p.starts_with('/') {
        Some(Root::Slash)
    } else if b.len() > 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && matches!(b[2], b'/' | b'\\')
    {
        Some(Root::Drive)
    } else {
        None
    }
}

/// Whether `dir` lies within (or is) a folder matching `glob` (absolute;
/// `*` matches within one component). Drive paths compare without regard
/// to case and to `/` against `\`.
pub fn within(glob: &str, dir: &str) -> bool {
    let (Some(gr), Some(dr)) = (absolute(glob), absolute(dir)) else {
        return false;
    };
    if gr != dr {
        return false;
    }
    let fold = |c: &str| {
        if gr == Root::Drive {
            c.to_lowercase()
        } else {
            c.to_owned()
        }
    };
    let g: Vec<String> = glob
        .split(['/', '\\'])
        .filter(|c| !c.is_empty())
        .map(fold)
        .collect();
    let d: Vec<String> = dir
        .split(['/', '\\'])
        .filter(|c| !c.is_empty())
        .map(fold)
        .collect();
    if d.len() < g.len() || d.iter().any(|c| c == "." || c == "..") {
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
    /// Transcript files found, by path.
    files: BTreeMap<String, FileRec>,
    /// Running programs: identity to (start time, first seen in ms).
    seen: BTreeMap<u64, (u64, u64)>,
    /// Programs outside the panes that were too young to count at the
    /// last scan ([`CONFIRM_MS`]).
    young: BTreeSet<u64>,
    /// The transcript each program had at the last scan (identity, start
    /// time): two agents never swap.
    ties: BTreeMap<u64, (u64, String)>,
    /// The program's pid of each pane (a pane's program never changes).
    pane_pids: BTreeMap<u64, u32>,
    /// The running programs of the last scan (their lower start bounds,
    /// by agent and folder), for the file scan's cut-off.
    running: Vec<(Running, u64)>,
    /// Programs whose transcript is not known: agent, folder (none: not
    /// known) and the earliest they can have started (ms).
    unknown: Vec<(Agent, Option<String>, u64)>,
    /// The unit of the host's start times.
    start_unit: StartUnit,
    /// The host gave no process list (logged once).
    no_procs_logged: bool,
}

/// A transcript file the plugin found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRec {
    /// Which agent wrote it.
    pub agent: Agent,
    /// The session id (from its name, else its records).
    pub id: Option<String>,
    /// The folder its records name.
    pub cwd: Option<String>,
    /// Last write (ms).
    pub mtime: u64,
    /// Size when its head was read (0: not read yet).
    pub peeked_size: u64,
}

/// What one scan found running for one registry key.
#[derive(Clone, Debug)]
struct Run {
    agent: Agent,
    pane: Option<u64>,
    pid: Option<u32>,
    cwd: Option<String>,
    path: Option<String>,
    file_ms: Option<u64>,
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
            files: BTreeMap::new(),
            seen: BTreeMap::new(),
            young: BTreeSet::new(),
            ties: BTreeMap::new(),
            pane_pids: BTreeMap::new(),
            running: Vec::new(),
            unknown: Vec::new(),
            start_unit: StartUnit::HERE,
            no_procs_logged: false,
        }
    }

    /// Reads start times as `unit` (tests of another system's rules).
    pub fn set_start_unit(&mut self, unit: StartUnit) {
        self.start_unit = unit;
    }

    /// The transcript files found (tests).
    pub fn files(&self) -> &BTreeMap<String, FileRec> {
        &self.files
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
            if e.event == Event::SessionEnd {
                // The agent session ended (its program may go on with a
                // new one): not running, and the scan does not tie a
                // program to this transcript again unless it is written
                // after.
                s.ended_ms = Some(t);
                s.stop();
            } else {
                s.ended_ms = None;
            }
        }
        if let Some((pane, session)) = pane_session
            && e.event != Event::SessionEnd
        {
            self.reg.bind(&key, pane, session, Bound::Hook);
            if let Some(s) = self.reg.sessions.get_mut(&key) {
                s.hook_ms = Some(t);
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
        if !self.listed().iter().any(|s| s.key == key) {
            return;
        }
        let Some(v) = self.view(key) else { return };
        let m = ServerMsg::Status { session: v };
        let chans: Vec<u64> = self.clients.keys().copied().collect();
        for c in chans {
            self.send(h, c, &m);
        }
    }

    /// The agents listed: every running one (and the demo's), then those
    /// that no longer run, newest first, within the recent setting's hours
    /// and count.
    fn listed(&self) -> Vec<&registry::AgentSession> {
        let ordered = self.reg.ordered();
        let (mut out, rest): (Vec<_>, Vec<_>) =
            ordered.into_iter().partition(|s| s.running() || s.demo);
        let recent = if self.settings.recent_hours == 0 {
            0
        } else {
            self.settings.recent_max
        };
        out.extend(
            rest.into_iter()
                .filter(|s| !registry::is_placeholder(&s.session_id))
                .take(recent),
        );
        out
    }

    fn sessions_msg(&self) -> ServerMsg {
        let mut sessions = Vec::new();
        let mut size = 64;
        for s in self.listed().into_iter().take(crate::schema::MAX_SESSIONS) {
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
                // What this read finds reaches this channel with the
                // transcript sent below, not a second time from the read.
                self.poll_one_but(h, &agent_session, t, Some(chan));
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

    /// A start asked over the channel. The person's own window never
    /// asks this: it opens the agent itself (`terminal.open`, the GUI
    /// part), so a start reaches here only from a client watching the
    /// daemon from elsewhere (a phone, another computer), and the
    /// `workspaces` setting is its rule: an empty list refuses every one.
    fn spawn(&mut self, h: &mut dyn Host, chan: u64, agent: Agent, session: u64, cwd: &str) {
        if !sanitize::valid_agent_path(cwd) || absolute(cwd).is_none() {
            self.result(
                h,
                chan,
                "spawn",
                false,
                "The folder must be an absolute path.",
            );
            return;
        }
        if !self.settings.workspaces.iter().any(|g| within(g, cwd)) {
            self.result(
                h,
                chan,
                "spawn",
                false,
                "The folder is not within the plugin's workspaces setting, so an agent cannot be started there from another device.",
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
            self.scan_live(h, t);
        }
        if !self.clients.is_empty() || !self.running.is_empty() {
            self.scan_files(h, t);
        }
        // Only a watched transcript is read (an agent nobody watches
        // shows its row from the file's head and time).
        let keys: Vec<String> = self
            .reg
            .sessions
            .keys()
            .filter(|k| self.watched(k))
            .cloned()
            .collect();
        for k in keys {
            self.poll_one(h, &k, t);
        }
    }

    fn watched(&self, key: &str) -> bool {
        self.clients.values().any(|c| c.watching.contains(key))
    }

    /// Reads what was appended to one session's transcript, when due and
    /// only while a client watches it.
    fn poll_one(&mut self, h: &mut dyn Host, key: &str, t: u64) {
        self.poll_one_but(h, key, t, None);
    }

    /// [`poll_one`](Self::poll_one), without sending what was read to the
    /// channel `skip`: a channel that subscribes right now gets the
    /// transcript's end from its subscription, once.
    fn poll_one_but(&mut self, h: &mut dyn Host, key: &str, t: u64, skip: Option<u64>) {
        let watched = self.watched(key);
        if !watched {
            return;
        }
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
            // `updated_ms` stays the file's own time (the file scan and
            // the hooks set it): reading a transcript is not a change.
            let chans: Vec<u64> = self
                .clients
                .iter()
                .filter(|(k, c)| c.watching.contains(key) && Some(**k) != skip)
                .map(|(k, _)| *k)
                .collect();
            for c in chans {
                self.send_transcript(h, c, key, from);
            }
            self.status_changed(h, key);
        }
    }

    // ---------------------------------------------------------- scans

    /// The running agent programs: the host's process list placed in
    /// panes by their parents, or (a host without the list) the panes'
    /// foreground programs. The flag says whether pids and start times are
    /// real.
    fn running_now(&mut self, h: &mut dyn Host, panes: &[rr::PaneInfo]) -> (Vec<Running>, bool) {
        match h.processes() {
            Ok(list) => {
                self.pane_pids
                    .retain(|p, _| panes.iter().any(|x| x.id == *p));
                for p in panes {
                    if !self.pane_pids.contains_key(&p.id)
                        && let Some(pid) = h.pane_pid(p.id)
                    {
                        self.pane_pids.insert(p.id, pid);
                    }
                }
                let mut r = live::agents_of(&list);
                let pairs: Vec<(u64, u32)> = self.pane_pids.iter().map(|(a, b)| (*a, *b)).collect();
                live::place(&mut r, &pairs);
                (r, true)
            }
            Err(why) => {
                if !self.no_procs_logged {
                    self.no_procs_logged = true;
                    h.log(
                        Level::Info,
                        &format!(
                            "no process list ({}): agents are found by the panes' foreground programs only",
                            sanitize::line(&why, 160)
                        ),
                    );
                }
                let r = panes
                    .iter()
                    .filter_map(|p| {
                        let agent = p.foreground.as_deref().and_then(Agent::from_name)?;
                        Some(Running {
                            agent,
                            pid: 0,
                            started: 0,
                            cwd: p.cwd.clone().filter(|c| sanitize::valid_agent_path(c)),
                            ancestors: Vec::new(),
                            pane: Some(p.id),
                        })
                    })
                    .collect();
                (r, false)
            }
        }
    }

    /// A transcript must have been written at or after this to be a
    /// running program's (ms): its start where the system tells it as a
    /// time, else when the plugin first saw it (later than its start, so
    /// an older transcript is never taken). Without a process list
    /// nothing is known: 0.
    fn bound(&self, r: &Running, ident: u64, exact: bool) -> u64 {
        if !exact {
            return 0;
        }
        match self.start_unit.epoch_ms(r.started) {
            Some(ms) => ms.saturating_sub(live::START_SLACK_MS),
            None => self.seen.get(&ident).map_or(u64::MAX, |(_, first)| *first),
        }
    }

    /// How long a program has run at `t` (ms): since its start where the
    /// system tells it as a time, else since the plugin first saw it.
    fn age_ms(&self, r: &Running, ident: u64, t: u64) -> u64 {
        let since = match self.start_unit.epoch_ms(r.started) {
            Some(ms) => ms,
            None => self.seen.get(&ident).map_or(t, |(_, first)| *first),
        };
        t.saturating_sub(since)
    }

    /// The earliest a program can have started (ms): its start where the
    /// system tells it as a time, else 0.
    fn earliest(&self, r: &Running, exact: bool) -> u64 {
        if !exact {
            return 0;
        }
        self.start_unit
            .epoch_ms(r.started)
            .map_or(0, |ms| ms.saturating_sub(live::START_SLACK_MS))
    }

    fn listed_views(&self) -> Vec<SessionView> {
        self.listed()
            .iter()
            .filter_map(|s| self.view(&s.key))
            .collect()
    }

    /// The process scan (spec 17.2 item 2): which agents run, where, and
    /// with which transcript.
    fn scan_live(&mut self, h: &mut dyn Host, t: u64) {
        let before = self.listed_views();
        let panes = h.panes();
        let sessions = h.sessions();
        // The session, its name and the tab (from 1) of each pane.
        let mut place: BTreeMap<u64, (u64, String, u32)> = BTreeMap::new();
        for s in &sessions {
            let mut tabs: Vec<u64> = Vec::new();
            for p in &s.panes {
                let Some(info) = panes.iter().find(|x| x.id == *p) else {
                    continue;
                };
                if !tabs.contains(&info.tab) {
                    tabs.push(info.tab);
                }
                let n = tabs
                    .iter()
                    .position(|x| *x == info.tab)
                    .map_or(1, |i| i + 1);
                place.insert(
                    *p,
                    (s.id, s.name.clone(), u32::try_from(n).unwrap_or(u32::MAX)),
                );
            }
        }
        let (running, exact) = self.running_now(h, &panes);
        let idents: Vec<u64> = running.iter().map(|r| ident(r, exact)).collect();
        // When each program was first seen.
        self.seen.retain(|k, (st, _)| {
            running
                .iter()
                .zip(&idents)
                .any(|(r, i)| i == k && r.started == *st)
        });
        let mut fresh = false;
        for (r, i) in running.iter().zip(&idents) {
            if !self.seen.contains_key(i) {
                self.seen.insert(*i, (r.started, t));
                fresh = true;
            }
        }
        // A program outside the panes counts once it has run for a
        // moment ([`CONFIRM_MS`]); one in a pane counts at once. Until
        // then it is left out, and the next look comes soon.
        let mut young = BTreeSet::new();
        let (running, idents): (Vec<Running>, Vec<u64>) = running
            .into_iter()
            .zip(idents)
            .filter(|(r, i)| {
                let counts = r.pane.is_some() || !exact || self.age_ms(r, *i, t) >= CONFIRM_MS;
                if !counts {
                    young.insert(*i);
                }
                counts
            })
            .unzip();
        // One that counts from this scan on is new to the list.
        fresh |= idents.iter().any(|i| self.young.contains(i));
        if !young.is_empty() {
            self.last_scan_ms = t.saturating_sub(SCAN_MS.saturating_sub(CONFIRM_MS));
        }
        self.young = young;
        if fresh {
            // A new program: its transcript is looked for at once.
            self.last_files_ms = None;
        }
        let mut runs: BTreeMap<String, Run> = BTreeMap::new();
        let mut claimed = vec![false; running.len()];
        // 1. Hooks win: a pane a verified hook bound keeps its agent while
        // that agent's program runs in it.
        let hooked: Vec<(String, Agent, u64, bool)> = self
            .reg
            .sessions
            .values()
            .filter(|s| s.bound == Bound::Hook && !s.demo)
            .filter_map(|s| {
                let recent = s
                    .hook_ms
                    .is_some_and(|h| t.saturating_sub(h) < HOOK_GRACE_MS);
                Some((s.key.clone(), s.agent, s.pane?, recent))
            })
            .collect();
        for (key, agent, pane, recent) in hooked {
            let found = running
                .iter()
                .enumerate()
                .position(|(i, r)| !claimed[i] && r.agent == agent && r.pane == Some(pane));
            if found.is_none() && recent {
                runs.insert(
                    key,
                    Run {
                        agent,
                        pane: Some(pane),
                        pid: None,
                        cwd: None,
                        path: None,
                        file_ms: None,
                    },
                );
                continue;
            }
            if let Some(i) = found {
                claimed[i] = true;
                let r = &running[i];
                runs.insert(
                    key,
                    Run {
                        agent,
                        pane: Some(pane),
                        pid: exact.then_some(r.pid),
                        cwd: r.cwd.clone(),
                        path: None,
                        file_ms: None,
                    },
                );
            }
        }
        // 2. The project folder of each Claude Code program is looked at
        // now (one listing): a new conversation is found within a scan.
        // (The folder's name is only where to look: the transcript's own
        // `cwd` decides.)
        let mut peeks = 0;
        for (i, r) in running.iter().enumerate() {
            if claimed[i] || r.agent != Agent::Claude {
                continue;
            }
            let Some(cwd) = &r.cwd else { continue };
            let dir = registry::claude_project_dir(&live::clean_folder(cwd));
            if dir.is_empty() || dir.len() > 255 {
                continue;
            }
            let from = self.bound(r, idents[i], exact).min(t);
            self.index_folder(
                h,
                Agent::Claude,
                &format!("~/.claude/projects/{dir}"),
                from,
                &mut peeks,
            );
        }
        // A Codex program without its rollout yet: the two newest day
        // folders now (the file scan looks further back once a minute).
        let codex_from = running
            .iter()
            .enumerate()
            .filter(|(i, r)| {
                !claimed[*i]
                    && r.agent == Agent::Codex
                    && !self
                        .ties
                        .get(&idents[*i])
                        .is_some_and(|(st, _)| *st == r.started)
            })
            .map(|(i, r)| self.bound(r, idents[i], exact).min(t))
            .min();
        if let Some(from) = codex_from {
            for day in codex_days(h).into_iter().take(2) {
                self.index_folder(h, Agent::Codex, &day, from, &mut peeks);
            }
        }
        // 3. The transcripts whose folder is known.
        let cands = self.candidates(&runs);
        // 4. Each agent and folder: its programs and its transcripts.
        let mut groups: BTreeMap<(Agent, String), Vec<usize>> = BTreeMap::new();
        for (i, r) in running.iter().enumerate() {
            if claimed[i] {
                continue;
            }
            if let Some(c) = &r.cwd {
                groups
                    .entry((r.agent, live::folder_key(c)))
                    .or_default()
                    .push(i);
            }
        }
        let mut pairs: BTreeMap<u64, String> = BTreeMap::new();
        for ((agent, folder), members) in &groups {
            let claims: Vec<Claim> = members
                .iter()
                .map(|i| {
                    let r = &running[*i];
                    Claim {
                        id: idents[*i],
                        bound_ms: self.bound(r, idents[*i], exact),
                        sticky: self
                            .ties
                            .get(&idents[*i])
                            .filter(|(st, _)| *st == r.started)
                            .map(|(_, k)| k.clone()),
                    }
                })
                .collect();
            let group: Vec<Candidate> = cands
                .iter()
                .filter(|c| c.agent == *agent && live::folder_key(&c.cwd) == *folder)
                .map(|c| Candidate {
                    key: c.key.clone(),
                    mtime: c.mtime,
                })
                .collect();
            pairs.extend(live::pair(&claims, &group));
        }
        // 5. Each program's row: its transcript's, else a placeholder
        // ("transcript not known").
        let mut ties = BTreeMap::new();
        let mut unknown: Vec<(Agent, Option<String>, u64)> = Vec::new();
        for (i, r) in running.iter().enumerate() {
            if claimed[i] {
                continue;
            }
            let id = idents[i];
            let (key, path, file_ms) = match pairs.get(&id) {
                Some(k) => {
                    ties.insert(id, (r.started, k.clone()));
                    let c = cands.iter().find(|c| &c.key == k);
                    (
                        k.clone(),
                        c.and_then(|c| c.path.clone()),
                        c.map(|c| c.mtime),
                    )
                }
                None => {
                    unknown.push((
                        r.agent,
                        r.cwd.as_deref().map(live::folder_key),
                        self.earliest(r, exact),
                    ));
                    let id = match r.pane {
                        Some(p) => format!("pane-{p}"),
                        None => format!("pid-{}", r.pid),
                    };
                    (registry::key(r.agent, &id), None, None)
                }
            };
            runs.insert(
                key,
                Run {
                    agent: r.agent,
                    pane: r.pane,
                    pid: exact.then_some(r.pid),
                    cwd: r.cwd.clone(),
                    path,
                    file_ms,
                },
            );
        }
        self.ties = ties;
        self.running = running
            .iter()
            .zip(&idents)
            .map(|(r, i)| (r.clone(), self.bound(r, *i, exact)))
            .collect();
        // 6. What no longer runs stops at once; placeholders go.
        let stale: Vec<String> = self
            .reg
            .sessions
            .values()
            .filter(|s| !s.demo && s.running() && !runs.contains_key(&s.key))
            .map(|s| s.key.clone())
            .collect();
        for k in stale {
            if let Some(s) = self.reg.sessions.get_mut(&k) {
                s.stop();
            }
        }
        self.reg
            .sessions
            .retain(|k, s| !registry::is_placeholder(&s.session_id) || runs.contains_key(k));
        for (key, run) in runs {
            let id = key.split_once(':').map_or(key.as_str(), |x| x.1).to_owned();
            let s = self.reg.entry(run.agent, &id, run.file_ms.unwrap_or(t));
            if s.tail.is_none()
                && let Some(p) = run.path
            {
                s.tail = Some(Tail::new(p, format_of(run.agent)));
            }
            if s.cwd.is_none() {
                s.cwd = run.cwd.as_deref().map(live::clean_folder);
            }
            if let Some(ms) = run.file_ms {
                s.updated_ms = s.updated_ms.max(ms);
            }
            if matches!(s.state, State::Unknown | State::Ended) {
                s.state = State::Started;
            }
            s.pid = run.pid;
            s.may_run = false;
            match run.pane {
                Some(p) => {
                    s.pane = Some(p);
                    s.outside = None;
                    if s.bound != Bound::Hook {
                        s.bound = Bound::Scan;
                    }
                    let pl = place.get(&p);
                    s.session = pl.map(|x| x.0).or(s.session);
                    s.session_name = pl.map(|x| x.1.clone());
                    s.tab = pl.map(|x| x.2);
                }
                None => {
                    s.pane = None;
                    s.session = None;
                    s.bound = Bound::None;
                    s.outside = Some(run.pid.unwrap_or(0));
                    s.session_name = None;
                    s.tab = None;
                }
            }
        }
        self.unknown = unknown;
        self.mirror_files(t);
        self.expire(t);
        if self.listed_views() != before {
            self.broadcast_sessions(h);
        }
    }

    /// Transcripts with a known folder that a program may own: the files
    /// found and the rows that hooks named, without those a hook already
    /// placed and those a hook ended (unless written since).
    fn candidates(&self, claimed: &BTreeMap<String, Run>) -> Vec<Cand> {
        let mut out: Vec<Cand> = Vec::new();
        let mut push = |c: Cand| {
            if !out.iter().any(|o| o.key == c.key) {
                out.push(c);
            }
        };
        for (path, f) in &self.files {
            let (Some(id), Some(cwd)) = (&f.id, &f.cwd) else {
                continue;
            };
            push(Cand {
                agent: f.agent,
                key: registry::key(f.agent, id),
                cwd: cwd.clone(),
                mtime: f.mtime,
                path: Some(path.clone()),
            });
        }
        for s in self.reg.sessions.values() {
            if s.demo || registry::is_placeholder(&s.session_id) {
                continue;
            }
            let Some(cwd) = &s.cwd else { continue };
            push(Cand {
                agent: s.agent,
                key: s.key.clone(),
                cwd: cwd.clone(),
                mtime: s.updated_ms,
                path: s.tail.as_ref().map(|t| t.path.clone()),
            });
        }
        out.retain(|c| {
            !claimed.contains_key(&c.key)
                && !self.reg.sessions.get(&c.key).is_some_and(|s| {
                    (s.bound == Bound::Hook && s.pane.is_some())
                        || s.ended_ms.is_some_and(|e| c.mtime <= e)
                })
        });
        out
    }

    /// A row that no longer runs may still be the transcript of a program
    /// whose transcript is not known (same agent and folder, written after
    /// that program can have started; a program whose folder is not known
    /// may be in any folder): it is marked, and never resumed.
    fn mark_may_run(&mut self) {
        let unknown = &self.unknown;
        for s in self.reg.sessions.values_mut() {
            if s.running() || s.demo {
                s.may_run = false;
                continue;
            }
            s.may_run = unknown.iter().any(|(a, f, earliest)| {
                *a == s.agent
                    && s.updated_ms >= *earliest
                    && match f {
                        Some(f) => s.cwd.as_deref().is_some_and(|c| live::folder_key(c) == *f),
                        None => true,
                    }
            });
        }
    }

    /// Recent transcripts become rows (they can be resumed unless marked
    /// by [`Self::mark_may_run`]).
    fn mirror_files(&mut self, t: u64) {
        self.mirror_recent(t);
        self.mark_may_run();
    }

    fn mirror_recent(&mut self, t: u64) {
        let Some(cut) = self.settings.recent_cutoff(t) else {
            return;
        };
        let mut recs: Vec<(String, FileRec)> = self
            .files
            .iter()
            .filter(|(_, f)| f.mtime >= cut && f.id.is_some())
            .map(|(p, f)| (p.clone(), f.clone()))
            .collect();
        recs.sort_by_key(|(_, f)| std::cmp::Reverse(f.mtime));
        for (path, f) in recs.into_iter().take(self.settings.recent_max + 32) {
            let Some(id) = f.id.clone() else { continue };
            let s = self.reg.entry(f.agent, &id, f.mtime);
            if s.tail.is_none() {
                s.tail = Some(Tail::new(path, format_of(f.agent)));
            }
            if s.cwd.is_none() {
                s.cwd.clone_from(&f.cwd);
            }
            s.updated_ms = s.updated_ms.max(f.mtime);
            s.peeked = true;
        }
    }

    /// Rows that no longer run and whose transcript is older than the
    /// recent cut-off leave the list (one being watched stays until it is
    /// let go); the file index forgets what no scan needs.
    fn expire(&mut self, t: u64) {
        let cut = self.settings.recent_cutoff(t);
        let watched: BTreeSet<String> = self
            .clients
            .values()
            .flat_map(|c| c.watching.iter().cloned())
            .collect();
        self.reg.sessions.retain(|k, s| {
            s.demo || s.running() || watched.contains(k) || cut.is_some_and(|c| s.updated_ms >= c)
        });
        let keep = self
            .running
            .iter()
            .map(|(_, b)| *b)
            .chain(cut)
            .min()
            .unwrap_or(t);
        self.files.retain(|_, f| f.mtime >= keep);
        while self.files.len() > MAX_FILES {
            let oldest = self
                .files
                .iter()
                .min_by_key(|(_, f)| f.mtime)
                .map(|(p, _)| p.clone());
            match oldest {
                Some(p) => {
                    self.files.remove(&p);
                }
                None => break,
            }
        }
    }

    /// The newest transcripts of one folder (newest first, at most
    /// [`PER_FOLDER`], none older than `from`); a new one's head is read
    /// for its folder (at most [`MAX_PEEKS`] per scan).
    fn index_folder(
        &mut self,
        h: &mut dyn Host,
        agent: Agent,
        base: &str,
        from: u64,
        peeks: &mut usize,
    ) {
        let Ok(entries) = h.list_dir_timed(base) else {
            return;
        };
        for e in entries
            .iter()
            .filter(|e| !e.is_folder && safe_name(&e.name))
            .take_while(|e| e.modified_ms >= from)
            .take(PER_FOLDER)
        {
            let id = match agent {
                Agent::Claude => e
                    .name
                    .strip_suffix(".jsonl")
                    .filter(|i| sanitize::valid_session_id(i))
                    .map(str::to_owned),
                Agent::Codex => registry::codex_id_from_name(&e.name),
            };
            let Some(id) = id else { continue };
            let path = format!("{base}/{}", e.name);
            let rec = self.files.entry(path.clone()).or_insert(FileRec {
                agent,
                id: Some(id),
                cwd: None,
                mtime: e.modified_ms,
                peeked_size: 0,
            });
            rec.mtime = e.modified_ms;
            if rec.cwd.is_none() && e.size > rec.peeked_size && *peeks < MAX_PEEKS {
                *peeks += 1;
                let meta = peek(h, &path, agent);
                if let Some(rec) = self.files.get_mut(&path) {
                    rec.peeked_size = e.size.max(1);
                    rec.cwd = meta.cwd;
                }
            }
        }
    }

    /// The file scan (spec 17.2 item 3): transcripts newest first in every
    /// Claude Code project folder and in Codex's newest day folders, back
    /// to the recent cut-off or the oldest running program's start,
    /// whichever is older. Nothing is looked for when neither applies.
    fn scan_files(&mut self, h: &mut dyn Host, t: u64) {
        if self
            .last_files_ms
            .is_some_and(|l| t.saturating_sub(l) < FILES_MS)
        {
            return;
        }
        self.last_files_ms = Some(t);
        let before = self.listed_views();
        let recent = self.settings.recent_cutoff(t);
        let from = self.running.iter().map(|(_, b)| *b).chain(recent).min();
        let Some(from) = from else { return };
        let mut peeks = 0;
        if let Ok(dirs) = h.list_dir_timed("~/.claude/projects") {
            let dirs: Vec<String> = dirs
                .into_iter()
                .filter(|d| d.is_folder && safe_name(&d.name))
                .take(MAX_FOLDERS)
                .map(|d| d.name)
                .collect();
            for d in dirs {
                self.index_folder(
                    h,
                    Agent::Claude,
                    &format!("~/.claude/projects/{d}"),
                    from,
                    &mut peeks,
                );
            }
        }
        for day in codex_days(h) {
            self.index_folder(h, Agent::Codex, &day, from, &mut peeks);
        }
        self.mirror_files(t);
        self.expire(t);
        if self.listed_views() != before {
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
                    "this plugin has no actions in the session daemon".into(),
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

/// A transcript a running program may own.
#[derive(Clone, Debug)]
struct Cand {
    agent: Agent,
    key: String,
    cwd: String,
    mtime: u64,
    path: Option<String>,
}

/// A program's identity in a scan: its pid, or (without a process list)
/// its pane's id above every pid.
fn ident(r: &Running, exact: bool) -> u64 {
    if exact {
        u64::from(r.pid)
    } else {
        (1 << 40) | r.pane.unwrap_or(0)
    }
}

fn format_of(agent: Agent) -> Format {
    match agent {
        Agent::Claude => Format::Claude,
        Agent::Codex => Format::Codex,
    }
}

/// A folder or file name the scan follows: no path, no hidden or control
/// characters, not hidden.
fn safe_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 255
        && !n.starts_with('.')
        && !n.contains(['/', '\\'])
        && !n
            .chars()
            .any(|c| sanitize::is_hidden(c) || c == '\n' || c == '\t')
}

/// The numbered sub-folders of `base` (years, months, days), highest
/// first.
fn numbered(h: &mut dyn Host, base: &str) -> Vec<String> {
    let Ok(v) = h.list_dir_timed(base) else {
        return Vec::new();
    };
    let mut names: Vec<String> = v
        .into_iter()
        .filter(|e| {
            e.is_folder
                && !e.name.is_empty()
                && e.name.len() <= 4
                && e.name.bytes().all(|b| b.is_ascii_digit())
        })
        .map(|e| e.name)
        .collect();
    names.sort_by(|a, b| b.cmp(a));
    names.into_iter().map(|n| format!("{base}/{n}")).collect()
}

/// Codex's newest day folders (`~/.codex/sessions/YYYY/MM/DD`), at most
/// [`CODEX_DAYS`].
fn codex_days(h: &mut dyn Host) -> Vec<String> {
    let mut out = Vec::new();
    for y in numbered(h, "~/.codex/sessions").into_iter().take(3) {
        for m in numbered(h, &y) {
            for d in numbered(h, &m) {
                out.push(d);
                if out.len() >= CODEX_DAYS {
                    return out;
                }
            }
        }
    }
    out
}

/// What a transcript's head says (session id, folder): one read of at
/// most [`PEEK_BYTES`], the file let go at once.
fn peek(h: &mut dyn Host, path: &str, agent: Agent) -> crate::transcript::Meta {
    let mut meta = crate::transcript::Meta::default();
    let read = h.read_from(path, 0, PEEK_BYTES);
    h.forget(path);
    let Ok((bytes, _)) = read else {
        return meta;
    };
    let mut lines = crate::transcript::Lines::default();
    for l in lines.push(&bytes) {
        let (_, m) = format_of(agent).parse(&l);
        if meta.session_id.is_none() {
            meta.session_id = m.session_id;
        }
        if meta.cwd.is_none() {
            meta.cwd = m.cwd;
        }
        if meta.cwd.is_some() && meta.session_id.is_some() {
            break;
        }
    }
    meta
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

    /// Broken, the recent group's settings would be ignored, or a value
    /// out of range taken.
    #[test]
    fn recent_settings() {
        let s = Settings::parse(&[
            ("recent_hours".into(), "0".into()),
            ("recent_max".into(), "5".into()),
        ]);
        assert_eq!((s.recent_hours, s.recent_max), (0, 5));
        assert_eq!(s.recent_cutoff(10_000_000), None);
        let s = Settings::parse(&[
            ("recent_hours".into(), "-1".into()),
            ("recent_max".into(), "0".into()),
        ]);
        assert_eq!((s.recent_hours, s.recent_max), (24, 20));
        assert_eq!(s.recent_cutoff(100 * 3_600_000), Some(76 * 3_600_000));
    }

    /// Broken, a Windows folder could never be a workspace (or would match
    /// one on another drive, or only in the same case).
    #[test]
    fn drive_paths_are_absolute() {
        let s = Settings::parse(&[(
            "workspaces".into(),
            r#"['C:\Users\u\work', 'D:/x/..', 'C:relative']"#.into(),
        )]);
        assert_eq!(s.workspaces, vec![r"C:\Users\u\work".to_owned()]);
        assert!(within(r"C:\Users\u\work", r"c:\users\U\work\proj"));
        assert!(within(r"C:\Users\*\work", "C:/Users/u/work"));
        assert!(!within(r"C:\Users\u\work", r"D:\Users\u\work"));
        assert!(!within(r"C:\w", "/w"));
        assert!(!within("/w", r"C:\w"));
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
