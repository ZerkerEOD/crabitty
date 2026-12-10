//! The host thread's part of API 1.1 (remote-sessions spec 6.12, 14, 16):
//! hook routing with per-hook deadlines, channel routing with roles, bus
//! fan-out and `onEvent:<pattern>`/`onSession` activation, recording
//! switched on by plugins, `command-started`, the capability summary and
//! notification channel kinds.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::layout::PaneId;
use crabitty_core::plugins::{
    BusEvent, ChannelEnd, ChannelOpen, CommandStart, HookReplier, HookRequest, NotifyDelivery,
    NotifyFailure, NotifyKinds, RecordSink, RemoteRequest,
};
use crabitty_plugin_api::Manifest;
use crabitty_plugin_api::manifest::{ActivationEvent, ChannelReadOnly, MAX_HOOK_TIMEOUT_S};
use crabitty_plugin_rpc::capture as rc;
use crabitty_plugin_rpc::remote as rr;

use super::{HostLoop, HostMsg, SlotState};
use crate::bindings::plugin::crabitty::plugin::events::{self as ev, Kinds};
use crate::bindings::plugin::crabitty::plugin::types::Error;
use crate::ctx::INDICATOR;
use crate::env::{HostEnv, PluginShared, lock};
use crate::events::bit;
use crate::remote::{
    ChanState, MAX_CHANNEL_MESSAGE, MAX_COMMAND_LINE, MAX_ENVELOPE, MAX_HOOK_BYTES,
    MAX_PENDING_HOOKS, MAX_PLUGIN_CHANNELS, MAX_RECORDED_CHUNK, PendingHook, SUMMARY_INTERVAL,
};
use crate::worker::{Call, Reply};

/// The manifests of the usable plugins, published by the host thread for
/// checks made on other threads (channel opens, notification kinds).
///
/// Until the host thread has read its index and published once, nothing
/// here is known: a lazily started host must not refuse its first caller
/// ([`Published::is_ready`], [`Published::wait_ready`]).
#[derive(Debug, Default)]
pub struct Published {
    manifests: Mutex<Arc<HashMap<String, Arc<Manifest>>>>,
    ready: Mutex<bool>,
    ready_cv: std::sync::Condvar,
}

/// Whether a served channel admits a client of `peer`'s kind (its
/// `peers`; without the key every kind, as before). An account the owner
/// shares sessions with is never one of the listed kinds.
pub(crate) fn peer_admitted(
    decl: &crabitty_plugin_api::manifest::ChannelDecl,
    peer: crabitty_core::plugins::ChannelPeer,
) -> bool {
    use crabitty_core::plugins::ChannelPeer;
    use crabitty_plugin_api::manifest::ChannelPeerKind;
    match peer {
        ChannelPeer::Local => decl.admits(ChannelPeerKind::Local),
        ChannelPeer::Ssh => decl.admits(ChannelPeerKind::Ssh),
        ChannelPeer::Device => decl.admits(ChannelPeerKind::Device),
        ChannelPeer::Shared => decl.peers.is_none(),
    }
}

/// How long a caller waits for a lazily started host's first publication.
pub const FIRST_PUBLICATION: Duration = Duration::from_secs(10);

/// Longest log line of a channel to a host that failed (characters).
const MAX_FAILURE_LINE: usize = 512;

impl Published {
    /// The manifest of a usable plugin.
    pub fn manifest(&self, id: &str) -> Option<Arc<Manifest>> {
        lock(&self.manifests).get(id).cloned()
    }

    /// Whether the host thread has published at least once.
    pub fn is_ready(&self) -> bool {
        *lock(&self.ready)
    }

    /// Waits up to `timeout` for the first publication; whether it came.
    pub fn wait_ready(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut ready = lock(&self.ready);
        while !*ready {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            ready = self
                .ready_cv
                .wait_timeout(ready, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        true
    }

    /// Replaces the manifests and marks the publication made.
    fn set(&self, m: HashMap<String, Arc<Manifest>>) {
        *lock(&self.manifests) = Arc::new(m);
        *lock(&self.ready) = true;
        self.ready_cv.notify_all();
    }

    /// Every declared notification channel kind: (kind, plugin).
    pub fn kinds(&self) -> Vec<(String, String)> {
        let m = lock(&self.manifests).clone();
        let mut out: Vec<(String, String)> = m
            .values()
            .flat_map(|man| {
                man.channel_kinds
                    .iter()
                    .map(|k| (k.id.clone(), man.id.to_string()))
            })
            .collect();
        out.sort();
        out
    }
}

struct Recording {
    plugins: BTreeSet<String>,
    mux: Arc<RecordMux>,
}

/// The API 1.1 state of the host thread.
pub struct LoopRemote {
    published: Arc<Published>,
    /// Channel → owning plugin (daemon channels and channels GUI plugins
    /// opened).
    chan_owner: HashMap<u64, String>,
    hook_deadlines: BTreeMap<(Instant, u64), String>,
    recordings: HashMap<u64, Recording>,
    /// Panes whose recording stopped during a teardown (their
    /// `recording-changed` is sent after it).
    stopped: Vec<u64>,
    next_summary: Instant,
    /// Capture of command output (API 1.3; `crate::capture`).
    pub(crate) capture: crate::capture::Pump,
    /// What the terminal knows about the connection of ssh panes (API
    /// 1.6), until each closes.
    pub(crate) vias: crate::calls_1_6::Vias,
}

impl LoopRemote {
    /// Empty.
    pub fn new(published: Arc<Published>) -> Self {
        Self {
            published,
            chan_owner: HashMap::new(),
            hook_deadlines: BTreeMap::new(),
            recordings: HashMap::new(),
            stopped: Vec::new(),
            next_summary: Instant::now() + SUMMARY_INTERVAL,
            capture: crate::capture::Pump::new(),
            vias: crate::calls_1_6::Vias::default(),
        }
    }

    /// An instance stopped: its pending hooks answer "no decision", its
    /// channels close with `plugin-gone`, its recordings end.
    pub(super) fn teardown_instance(&mut self, env: &HostEnv, id: &str, sh: &PluginShared) {
        for chan in sh.ext.close_all() {
            self.chan_owner.remove(&chan);
            env.push_remote(RemoteRequest::ChannelClosed {
                chan,
                reason: ChannelEnd::PluginGone,
            });
        }
        lock(&sh.ext.bus).clear();
        lock(&sh.ext.bus_patterns).clear();
        lock(&sh.ext.t2_events).clear();
        *lock(&sh.ext.t2) = Default::default();
        self.capture.forget(id);
        let mut ended = Vec::new();
        for (pane, r) in &mut self.recordings {
            if r.plugins.remove(id) && r.plugins.is_empty() {
                ended.push(*pane);
            }
        }
        for pane in ended {
            self.recordings.remove(&pane);
            env.panes.record_output(PaneId(pane), None);
            self.stopped.push(pane);
        }
    }
}

/// Raw output of a pane plugins record, fanned out to the plugins
/// subscribed to `recording` (offsets in monotonic milliseconds since the
/// recording started) and `recording-resized`.
pub struct RecordMux {
    pane: u64,
    started: Instant,
    subs: Mutex<Vec<Arc<PluginShared>>>,
    tx: Mutex<Sender<HostMsg>>,
    total: AtomicU64,
}

impl RecordMux {
    fn offset_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
}

impl RecordSink for RecordMux {
    fn bytes(&self, pane: PaneId, _offset: u64, data: &[u8]) {
        if pane.0 != self.pane {
            return;
        }
        self.total.fetch_add(data.len() as u64, Ordering::Relaxed);
        let offset_ms = self.offset_ms();
        let kind = bit(Kinds::RECORDING);
        let subs = lock(&self.subs).clone();
        for s in subs {
            if !lock(&s.subscription).wants(kind, Some(pane.0)) {
                continue;
            }
            for chunk in data.chunks(MAX_RECORDED_CHUNK) {
                s.push_event(
                    ev::Event::Recorded(ev::RecordedOutput {
                        pane: pane.0,
                        offset_ms,
                        data: chunk.to_vec(),
                    }),
                    kind,
                );
            }
        }
    }

    fn ended(&self, pane: PaneId, _total: u64) {
        let _ = lock(&self.tx).send(HostMsg::RecordingEnded { pane: pane.0 });
    }

    fn resized(&self, pane: PaneId, rows: u16, cols: u16) {
        let offset_ms = self.offset_ms();
        let subs = lock(&self.subs).clone();
        for s in subs {
            if lock(&s.ext.t2).wants(rr::Kinds2::RECORDING_RESIZED, Some(pane.0)) {
                s.ext.push_t2(
                    rr::TerminalEvent::RecordingResized(rr::RecordingResize {
                        pane: pane.0,
                        offset_ms,
                        rows,
                        cols,
                    }),
                    rr::Kinds2::RECORDING_RESIZED,
                );
                s.nudge();
            }
        }
    }
}

/// Notification channel kinds of this host, callable from the delivery
/// workers' threads (`NotifyKinds`).
pub struct HostNotify {
    tx: Mutex<Sender<HostMsg>>,
    published: Arc<Published>,
}

impl HostNotify {
    /// A handle sending to the host thread.
    pub fn new(tx: Sender<HostMsg>, published: Arc<Published>) -> Self {
        Self {
            tx: Mutex::new(tx),
            published,
        }
    }
}

/// How long a notification caller waits beyond the plugin's deadline
/// (activation, queueing).
const NOTIFY_SLACK: Duration = Duration::from_secs(5);

impl NotifyKinds for HostNotify {
    fn kinds(&self) -> Vec<(String, String)> {
        // A lazily started host: its first answer waits for the index.
        self.published.wait_ready(FIRST_PUBLICATION);
        self.published.kinds()
    }

    fn validate(&self, kind: &str, options_json: &str) -> Result<(), String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let msg = HostMsg::Notify {
            kind: kind.to_owned(),
            call: Call::NotifyValidate {
                kind: kind.to_owned(),
                options: options_json.to_owned(),
                reply: Reply::new(tx),
            },
        };
        if lock(&self.tx).send(msg).is_err() {
            return Err("the plugin host stopped".into());
        }
        rx.recv_timeout(crabitty_core::plugins::NOTIFY_DEADLINE + NOTIFY_SLACK)
            .unwrap_or_else(|_| Err("the plugin did not answer in time".into()))
    }

    fn deliver(&self, d: NotifyDelivery) -> Result<Option<String>, NotifyFailure> {
        let (tx, rx) = std::sync::mpsc::channel();
        let kind = d.kind.clone();
        let msg = HostMsg::Notify {
            kind: kind.clone(),
            call: Call::NotifyDeliver {
                delivery: rr::Delivery {
                    event_id: d.event_id,
                    channel: d.channel,
                    kind: d.kind,
                    options_json: d.options_json,
                    secret: d.secret,
                    text: d.text,
                    envelope_json: d.envelope_json,
                    attempt: d.attempt,
                },
                net: Box::new(crate::net::CallNet {
                    allow_private: d.allow_private_host,
                    grant: d.endpoint_grant,
                }),
                reply: Reply::new(tx),
            },
        };
        if lock(&self.tx).send(msg).is_err() {
            return Err(NotifyFailure {
                retryable: true,
                message: "the plugin host stopped".into(),
            });
        }
        match rx.recv_timeout(crabitty_core::plugins::NOTIFY_DEADLINE + NOTIFY_SLACK) {
            Ok(Ok(d)) => Ok(d.receipt),
            Ok(Err(e)) => Err(NotifyFailure {
                retryable: e.retryable,
                message: e.message,
            }),
            Err(_) => Err(NotifyFailure {
                retryable: true,
                message: "the plugin did not answer in time".into(),
            }),
        }
    }
}

fn clip_line(s: &str, max: usize) -> String {
    crabitty_core::plugins::clip_to(s, max)
}

fn ms(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A capture event of the core on the wire of `capture-guest`, with its
/// pane: the run from the host, the command line and folder cut to
/// 4 KiB; an `end`'s byte count is the pump's to fill (0 here); byte
/// events as `crate::capture::event_of` makes them.
pub(crate) fn capture_of(
    e: &crabitty_core::plugins::CaptureEvent,
    run: &str,
) -> (u64, rc::CaptureEvent) {
    use crabitty_core::events::EndState;
    use crabitty_core::plugins::CaptureEvent as C;
    match e {
        C::Begin(c) => {
            let f = &c.facts;
            (
                c.pane.0,
                rc::CaptureEvent::Begin(Box::new(rc::CommandBegin {
                    capture: f.capture,
                    run: run.to_owned(),
                    pane: c.pane.0,
                    tab: c.tab.0,
                    window: c.window.0,
                    cmd: f.cmd,
                    session: f.session,
                    session_name: f.session_name.clone(),
                    window_title: f.window_title.clone(),
                    tab_title: f.tab_title.clone(),
                    command: c
                        .command_line
                        .as_deref()
                        .map(|l| clip_line(l, MAX_COMMAND_LINE)),
                    cwd: c.cwd.as_deref().map(|d| clip_line(d, MAX_COMMAND_LINE)),
                    host: f.host.clone(),
                    profile: f.profile.clone(),
                    user: f.user.clone(),
                    started: ms(c.started_at),
                    cols: f.cols,
                    rows: f.rows,
                })),
            )
        }
        C::Elevated(x) => (
            x.pane.0,
            rc::CaptureEvent::Elevated(rc::Elevation {
                capture: x.capture,
                pane: x.pane.0,
                how: x.how.clone(),
                by: x.by.clone(),
            }),
        ),
        C::End(r) => (
            r.pane.0,
            rc::CaptureEvent::End(rc::CommandEnd {
                capture: r.facts.capture,
                pane: r.pane.0,
                state: match r.outcome.state {
                    EndState::Finished => rc::EndState::Finished,
                    EndState::Superseded => rc::EndState::Superseded,
                    EndState::PaneExited => rc::EndState::PaneExited,
                },
                exit: r.exit_code,
                finished: ms(r.finished_at),
                total_bytes: 0,
                typed_by: r.outcome.typed_by.clone(),
            }),
        ),
        other => crate::capture::event_of(other, run).unwrap_or((
            0,
            rc::CaptureEvent::Lost(rc::LostOutput {
                pane: 0,
                capture: None,
                bytes: 0,
            }),
        )),
    }
}

impl HostLoop {
    /// Publishes the usable plugins' manifests.
    pub(super) fn publish_manifests(&mut self) {
        let m: HashMap<String, Arc<Manifest>> = self
            .slots
            .iter()
            .filter(|s| s.usable())
            .map(|s| (s.id().to_owned(), s.manifest.clone()))
            .collect();
        self.remote.published.set(m);
    }

    /// Activates an idle plugin for an API 1.1 event; `true` when an
    /// instance exists afterwards (activating or active).
    fn ensure_instance(&mut self, i: usize, reason: &str) -> bool {
        if self.slots[i].state == SlotState::Idle {
            let id = self.slots[i].id().to_owned();
            self.activate(&id, reason.to_owned(), None);
        }
        let s = &self.slots[i];
        s.shared.is_some() && matches!(s.state, SlotState::Activating | SlotState::Active)
    }

    // ------------------------------------------------ hooks

    /// Routes a hook call (spec 16.3). Every refusal answers "no decision"
    /// at once (fail open).
    pub(super) fn hook(&mut self, call: HookRequest, reply: HookReplier) {
        if !self.env.mode.is_headless() {
            return reply.send(None);
        }
        let Some(i) = self.slot_idx(&call.plugin) else {
            return reply.send(None);
        };
        let (timeout, hook) = {
            let s = &self.slots[i];
            let Some(decl) = s.manifest.hook(&call.hook) else {
                s.log
                    .host("a program called a hook the manifest does not declare");
                return reply.send(None);
            };
            if !s.usable() || s.lifecycle.suspended {
                return reply.send(None);
            }
            if call.payload.len() > MAX_HOOK_BYTES
                || call.args.len() > 16
                || call.args.iter().any(|a| a.len() > 4096)
            {
                return reply.send(None);
            }
            let queued = s
                .pending
                .iter()
                .filter(|c| matches!(c, Call::Hook(_)))
                .count();
            let waiting = s.shared.as_ref().map_or(0, |sh| lock(&sh.ext.hooks).len());
            if queued.max(waiting) >= MAX_PENDING_HOOKS {
                s.log
                    .host("hook call refused: 16 calls are waiting already");
                return reply.send(None);
            }
            (
                Duration::from_secs(u64::from(decl.timeout_s.clamp(1, MAX_HOOK_TIMEOUT_S))),
                decl.name.clone(),
            )
        };
        let reason = format!("onHook:{hook}");
        if !self.ensure_instance(i, &reason) {
            return reply.send(None);
        }
        let id = self.slots[i].id().to_owned();
        let sh = self.slots[i].shared.clone().expect("instance");
        let call_id = self.env.next_id();
        let deadline = Instant::now() + timeout;
        // Registered before the call is sent, so an answer can find it.
        lock(&sh.ext.hooks).insert(call_id, PendingHook { reply, deadline });
        self.remote
            .hook_deadlines
            .insert((deadline, call_id), id.clone());
        self.call(
            &id,
            Call::Hook(rr::HookCall {
                call_id,
                hook,
                args: call.args,
                payload: call.payload,
                pane: call.pane.map(|p| p.0),
                verified: call.verified,
            }),
            Some(reason),
        );
    }

    fn expire_hooks(&mut self, now: Instant) {
        while let Some((&(at, call_id), _)) = self.remote.hook_deadlines.iter().next() {
            if at > now {
                break;
            }
            let plugin = self
                .remote
                .hook_deadlines
                .remove(&(at, call_id))
                .unwrap_or_default();
            if let Some(i) = self.slot_idx(&plugin)
                && let Some(sh) = &self.slots[i].shared
                && let Some(h) = lock(&sh.ext.hooks).remove(&call_id)
            {
                h.reply.send(None);
            }
        }
    }

    // ------------------------------------------------ channels

    fn chan_owner_gui(&self, chan: u64) -> Option<String> {
        self.slots.iter().find_map(|s| {
            let sh = s.shared.as_ref()?;
            lock(&sh.ext.channels)
                .get(&chan)
                .filter(|c| c.opened_here)
                .map(|_| s.id().to_owned())
        })
    }

    /// A client opened a channel (daemon), or the daemon accepted one a GUI
    /// plugin opened (GUI).
    pub(super) fn channel_opened(&mut self, o: ChannelOpen) {
        let role = if o.read_only {
            rr::ClientRole::ReadOnly
        } else {
            rr::ClientRole::ReadWrite
        };
        if !self.env.mode.is_headless() {
            if let Some(owner) = self.chan_owner_gui(o.chan) {
                self.remote.chan_owner.insert(o.chan, owner.clone());
                self.call(
                    &owner,
                    Call::Channel(rr::ChannelEvent::Opened(rr::ChannelOpened {
                        chan: o.chan,
                        client: o.client,
                        role,
                        name: o.name,
                    })),
                    None,
                );
            }
            return;
        }
        let refuse = |env: &HostEnv| {
            env.push_remote(RemoteRequest::ChannelClosed {
                chan: o.chan,
                reason: ChannelEnd::Refused,
            });
        };
        // Nobody to answer (switched off, suspended, could not start):
        // told apart from a rule's refusal, so the other side can say
        // "switched off" and not "not allowed".
        let not_running = |env: &HostEnv| {
            env.push_remote(RemoteRequest::ChannelClosed {
                chan: o.chan,
                reason: ChannelEnd::NotRunning,
            });
        };
        let Some(i) = self.slot_idx(&o.plugin) else {
            return refuse(&self.env);
        };
        {
            let s = &self.slots[i];
            let Some(decl) = s.manifest.served_channel(&o.name) else {
                return refuse(&self.env);
            };
            // The rules first: a client that may not open the channel is
            // not told whether the plugin runs.
            if (o.read_only && decl.readonly != ChannelReadOnly::Observe)
                || !peer_admitted(decl, o.peer)
                || self.remote.chan_owner.contains_key(&o.chan)
            {
                return refuse(&self.env);
            }
            if !s.usable() || s.lifecycle.suspended {
                return not_running(&self.env);
            }
            let open = s
                .shared
                .as_ref()
                .map_or(0, |sh| lock(&sh.ext.channels).len());
            if open >= MAX_PLUGIN_CHANNELS {
                return refuse(&self.env);
            }
        }
        let reason = format!("onChannel:{}", o.name);
        if !self.ensure_instance(i, &reason) {
            return not_running(&self.env);
        }
        let id = self.slots[i].id().to_owned();
        let sh = self.slots[i].shared.clone().expect("instance");
        lock(&sh.ext.channels).insert(
            o.chan,
            ChanState {
                name: o.name.clone(),
                client: o.client,
                read_only: o.read_only,
                admin: o.admin,
                opened_here: false,
                open: false,
            },
        );
        self.remote.chan_owner.insert(o.chan, id.clone());
        self.call(
            &id,
            Call::Channel(rr::ChannelEvent::Opened(rr::ChannelOpened {
                chan: o.chan,
                client: o.client,
                role,
                name: o.name,
            })),
            Some(reason),
        );
    }

    /// A message from a channel's client: never delivered for a read-only
    /// client (dropped and counted in the plugin's log).
    pub(super) fn channel_data(&mut self, chan: u64, bytes: Vec<u8>) {
        let owner = self
            .remote
            .chan_owner
            .get(&chan)
            .cloned()
            .or_else(|| self.chan_owner_gui(chan));
        let Some(owner) = owner else { return };
        let Some(i) = self.slot_idx(&owner) else {
            return;
        };
        let Some(sh) = self.slots[i].shared.clone() else {
            return;
        };
        let state = lock(&sh.ext.channels).get(&chan).cloned();
        match state {
            Some(c) if c.read_only => {
                sh.log
                    .host("a read-only client's channel message was dropped");
            }
            Some(_) if bytes.len() > MAX_CHANNEL_MESSAGE => {
                sh.log.host("a channel message over 64 KiB was dropped");
            }
            Some(_) => self.call(
                &owner,
                Call::Channel(rr::ChannelEvent::Data(chan, bytes)),
                None,
            ),
            None => {}
        }
    }

    /// The client side closed a channel (`reason`: `Normal`, or
    /// `Detached` when the client detached or was lost).
    pub(super) fn channel_closed(&mut self, chan: u64, reason: ChannelEnd) {
        let owner = self
            .remote
            .chan_owner
            .remove(&chan)
            .or_else(|| self.chan_owner_gui(chan));
        let Some(owner) = owner else { return };
        let Some(i) = self.slot_idx(&owner) else {
            return;
        };
        let Some(sh) = self.slots[i].shared.clone() else {
            return;
        };
        let removed = lock(&sh.ext.channels).remove(&chan);
        // An open channel closed; one this plugin opened that never opened
        // was refused (the plugin is waiting for its answer).
        let reason = match removed {
            Some(c) if c.open => Some(match reason {
                ChannelEnd::Detached => rr::CloseReason::Detached,
                ChannelEnd::Limit => rr::CloseReason::Limit,
                ChannelEnd::PluginGone => rr::CloseReason::PluginGone,
                ChannelEnd::Refused | ChannelEnd::NotRunning => rr::CloseReason::Refused,
                ChannelEnd::Normal => rr::CloseReason::Normal,
            }),
            Some(c) if c.opened_here => Some(rr::CloseReason::Refused),
            _ => None,
        };
        if let Some(reason) = reason {
            self.call(
                &owner,
                Call::Channel(rr::ChannelEvent::Closed(chan, reason)),
                None,
            );
        }
    }

    /// A channel to a host ended with why (remote-sessions spec 29.3): the
    /// sentence goes to the opener's log and is kept for its
    /// `channels3.close-detail`, then the channel closes as
    /// [`channel_closed`](Self::channel_closed) closes it.
    pub(super) fn channel_failed(
        &mut self,
        chan: u64,
        reason: ChannelEnd,
        why: &str,
        kind: Option<crabitty_core::plugins::ReachKind>,
    ) {
        let owner = self
            .remote
            .chan_owner
            .get(&chan)
            .cloned()
            .or_else(|| self.chan_owner_gui(chan));
        if let Some(i) = owner.and_then(|o| self.slot_idx(&o)) {
            let s = &self.slots[i];
            let name = s
                .shared
                .as_ref()
                .and_then(|sh| lock(&sh.ext.channels).get(&chan).map(|c| c.name.clone()))
                .unwrap_or_default();
            if !why.trim().is_empty() {
                s.log.host(&crate::sanitize::line(
                    &format!("channel {name}: {why}"),
                    MAX_FAILURE_LINE,
                ));
            }
            // Kept before `closed` is queued, so the plugin finds them.
            if let Some(sh) = &s.shared {
                if !why.trim().is_empty() {
                    sh.ext.keep_close_detail(chan, why);
                }
                if let Some(kind) = kind {
                    sh.ext.ext6.keep_close_kind(chan, kind);
                }
            }
        }
        self.channel_closed(chan, reason);
    }

    /// `channels3.open-host` of the current instance of `plugin` (GUI
    /// side; the caller checked the generation): queued for the process
    /// unless the plugin closed the channel meanwhile (remote-sessions spec
    /// 29.1).
    pub(super) fn open_host(
        &mut self,
        plugin: &str,
        chan: u64,
        host: Option<String>,
        serving: String,
        name: String,
        quiet: Option<u32>,
    ) {
        let open = self
            .slot_idx(plugin)
            .and_then(|i| self.slots[i].shared.as_ref())
            .is_some_and(|sh| lock(&sh.ext.channels).contains_key(&chan));
        if open {
            self.env.push_remote(RemoteRequest::OpenHostChannel {
                chan,
                opener: plugin.to_owned(),
                host,
                plugin: serving,
                name,
                quiet,
            });
        }
    }

    // ------------------------------------------------ bus events

    /// Bus events: `onEvent:<pattern>` activation, then fan-out to
    /// `events2` subscriptions.
    ///
    /// A quiet event (`shell.*`, one for every prompt and command of a
    /// pane) starts no plugin, and reaches only a plugin that holds
    /// `terminal.commands` and subscribed with a pattern that names the
    /// type: `*` does not.
    pub(super) fn bus(&mut self, events: Vec<BusEvent>) {
        use crabitty_plugin_api::bus;
        for e in &events {
            if bus::quiet(&e.event_type) {
                continue;
            }
            let ids: Vec<(String, String)> = self
                .slots
                .iter()
                .filter(|s| s.usable() && s.state == SlotState::Idle && !s.lifecycle.suspended)
                .filter_map(|s| {
                    s.manifest.activation.iter().find_map(|a| match a {
                        ActivationEvent::BusEvent(p)
                            if bus::matches(p, &e.event_type) && s.grants.admits_events(p) =>
                        {
                            Some((s.id().to_owned(), p.clone()))
                        }
                        _ => None,
                    })
                })
                .collect();
            for (id, p) in ids {
                self.activate(&id, format!("onEvent:{p}"), None);
            }
        }
        for s in &self.slots {
            let Some(sh) = &s.shared else { continue };
            if sh.ext.no_bus_export.load(Ordering::Acquire) {
                continue;
            }
            let patterns = lock(&sh.ext.bus_patterns).clone();
            if patterns.is_empty() {
                continue;
            }
            let commands = s
                .grants
                .holds(|c| matches!(c, crabitty_plugin_api::Capability::TerminalCommands));
            let mut any = false;
            for e in &events {
                let wanted = if bus::quiet(&e.event_type) {
                    commands && patterns.iter().any(|p| bus::names_quiet(p, &e.event_type))
                } else {
                    patterns.iter().any(|p| bus::matches(p, &e.event_type))
                };
                if e.envelope_json.len() > MAX_ENVELOPE || !wanted {
                    continue;
                }
                let size = 96 + e.envelope_json.len();
                lock(&sh.ext.bus).push(
                    rr::BusEvent {
                        id: e.id.clone(),
                        event_type: e.event_type.clone(),
                        time: e.time_ms,
                        origin: e.origin.clone(),
                        envelope_json: e.envelope_json.clone(),
                    },
                    size,
                );
                any = true;
            }
            if any {
                sh.nudge();
            }
        }
    }

    /// A session was created or attached: `onSession` activation.
    pub(super) fn session_activity(&mut self, _session: u64) {
        if !self.env.mode.is_headless() {
            return;
        }
        let ids: Vec<String> = self
            .slots
            .iter()
            .filter(|s| {
                s.usable()
                    && s.state == SlotState::Idle
                    && !s.lifecycle.suspended
                    && s.manifest.activation.contains(&ActivationEvent::Session)
            })
            .map(|s| s.id().to_owned())
            .collect();
        for id in ids {
            self.activate(&id, "onSession".into(), None);
        }
    }

    // ------------------------------------------------ terminal2

    /// `command-started` to the plugins subscribed to it.
    pub(super) fn command_started(&mut self, c: CommandStart) {
        let started = c
            .started_at
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        for s in &self.slots {
            let Some(sh) = &s.shared else { continue };
            if !lock(&sh.ext.t2).wants(rr::Kinds2::COMMAND_STARTED, Some(c.pane.0)) {
                continue;
            }
            sh.ext.push_t2(
                rr::TerminalEvent::CommandStarted(rr::CommandStart {
                    pane: c.pane.0,
                    tab: c.tab.0,
                    window: c.window.0,
                    command_line: c
                        .command_line
                        .as_deref()
                        .map(|l| clip_line(l, MAX_COMMAND_LINE)),
                    cwd: c.cwd.as_deref().map(|d| clip_line(d, MAX_COMMAND_LINE)),
                    started,
                }),
                rr::Kinds2::COMMAND_STARTED,
            );
            sh.nudge();
        }
    }

    // ------------------------------------------------ capture (API 1.3)

    /// The capture events the command log held (`begin`, `elevated`,
    /// `end`), to each current instance that holds `terminal.commands`,
    /// listens to `commands` for the pane and has the `capture-guest`
    /// export; what the log dropped is a `commands` loss for them.
    pub(super) fn deliver_capture(&mut self, drain: crabitty_core::events::CaptureDrain) {
        if drain.events.is_empty() && drain.lost == 0 && drain.flood == 0 && drain.held_lost == 0
        {
            return;
        }
        let run = crabitty_core::instance::run_text(self.env.run);
        let events: Vec<(u64, rc::CaptureEvent)> =
            drain.events.iter().map(|e| capture_of(e, &run)).collect();
        let cmd = bit(Kinds::COMMANDS);
        for s in &self.slots {
            let Some(sh) = &s.shared else { continue };
            // An instance being replaced gets nothing more.
            if sh.generation != s.generation {
                continue;
            }
            let granted = matches!(
                sh.grants
                    .check(&crabitty_plugin_api::Capability::TerminalCommands),
                crate::caps::Check::Granted
            );
            let sub = lock(&sh.subscription).clone();
            if !granted || sub.kinds & cmd == 0 {
                continue;
            }
            if drain.lost > 0 {
                if sh.ext.detailed_loss() {
                    sh.ext.push_loss(cmd, drain.lost, rr::LossReason::QueueFull);
                } else {
                    lock(&sh.events).add_lost(drain.lost, cmd);
                }
            }
            // What the log could not keep while it was held for a starting
            // instance: for that instance, events from before it ran; for
            // one that was running, a limit of the host.
            if drain.held_lost > 0 {
                let reason = if self
                    .held_for
                    .iter()
                    .any(|(p, g)| p == s.id() && *g == sh.generation)
                {
                    rr::LossReason::PluginInactive
                } else {
                    rr::LossReason::HostLimit
                };
                if sh.ext.detailed_loss() {
                    sh.ext.push_loss(cmd, drain.held_lost, reason);
                } else {
                    lock(&sh.events).add_lost(drain.held_lost, cmd);
                }
            }
            // A flood of marks from a connected pane: the starts not
            // followed, one gap (the host's own limit).
            if drain.flood > 0 {
                if sh.ext.detailed_loss() {
                    sh.ext
                        .push_loss(cmd, drain.flood, rr::LossReason::HostLimit);
                } else {
                    lock(&sh.events).add_lost(drain.flood, cmd);
                }
            }
            // While capture is on the pump gives them, in order with the
            // bytes.
            if !self.remote.capture.is_on() {
                for (pane, e) in &events {
                    if sub.wants(cmd, Some(*pane)) {
                        sh.ext.push_capture(e.clone());
                    }
                }
            }
            sh.nudge();
        }
        if self.remote.capture.is_on() {
            for (pane, e) in events {
                self.remote.capture.hold(pane, e);
            }
            self.pump_capture(Instant::now());
        }
    }

    /// `capture.set-capture` of `plugin`'s current instance `generation`
    /// (on the host thread): its ask counts until it withdraws it or the
    /// instance stops; the command log stays attached while anyone asks.
    pub(super) fn set_capture(
        &mut self,
        plugin: &str,
        generation: u64,
        on: bool,
        options: crabitty_core::capture::CaptureOptions,
    ) {
        let was = self.remote.capture.is_on();
        let asked = self.remote.capture.asked(plugin, generation);
        self.remote.capture.ask(plugin, generation, on, options);
        if was != self.remote.capture.is_on() {
            self.update_subscriptions();
        }
        // This instance says what it wants captured: what is known about
        // the ssh panes open now (API 1.6). Also when it wants no output:
        // its command records are labelled with the connection all the
        // same. While it keeps asking, nothing is sent again.
        if !asked {
            self.vias_to(plugin);
        }
        self.pump_capture(Instant::now());
    }

    /// One pass of the capture pump (`crate::capture`).
    pub(super) fn pump_capture(&mut self, now: Instant) {
        if self.remote.capture.wake().is_none() {
            return;
        }
        let capture = crabitty_plugin_api::Capability::TerminalCapture;
        let commands = crabitty_plugin_api::Capability::TerminalCommands;
        let granted = |sh: &PluginShared, c: &crabitty_plugin_api::Capability| {
            matches!(sh.grants.check(c), crate::caps::Check::Granted)
        };
        let targets: Vec<crate::capture::Target> = self
            .slots
            .iter()
            .filter_map(|s| {
                let sh = s.shared.clone()?;
                // An instance being replaced gets nothing more.
                (sh.generation == s.generation).then_some(sh)
            })
            .map(|sh| crate::capture::Target {
                bytes: granted(&sh, &capture) && self.remote.capture.asked(&sh.id, sh.generation),
                commands: granted(&sh, &commands),
                shared: sh,
            })
            .collect();
        let current: Vec<(String, u64)> = targets
            .iter()
            .filter(|t| granted(&t.shared, &capture))
            .map(|t| (t.shared.id.clone(), t.shared.generation))
            .collect();
        let was = self.remote.capture.is_on();
        let run = crabitty_core::instance::run_text(self.env.run);
        let log = self.commands.clone();
        self.remote.capture.run(
            now,
            self.env.panes.as_ref(),
            &self.env.tx,
            &targets,
            &|p, g| current.iter().any(|c| c.0 == p && c.1 == g),
            &mut || log.next_capture(),
            &run,
        );
        if was != self.remote.capture.is_on() {
            self.update_subscriptions();
        }
    }

    fn recording_changed(&mut self, pane: u64, on: bool) {
        let (rows, cols) = self
            .env
            .panes
            .panes()
            .into_iter()
            .find(|p| p.pane.0 == pane)
            .map_or((0, 0), |p| (p.rows, p.cols));
        let kind = bit(Kinds::RECORDING);
        for s in &self.slots {
            let Some(sh) = &s.shared else { continue };
            if lock(&sh.subscription).wants(kind, Some(pane)) {
                sh.push_event(ev::Event::RecordingChanged((pane, rows, cols, on)), kind);
            }
        }
    }

    fn recording_subscribers(&self) -> Vec<Arc<PluginShared>> {
        let rec = bit(Kinds::RECORDING);
        self.slots
            .iter()
            .filter_map(|s| s.shared.clone())
            .filter(|sh| {
                lock(&sh.subscription).kinds & rec != 0
                    || lock(&sh.ext.t2).kinds & rr::Kinds2::RECORDING_RESIZED != 0
            })
            .collect()
    }

    /// Refreshes who receives recorded output (after subscriptions
    /// change).
    pub(super) fn refresh_recordings(&mut self) {
        let subs = self.recording_subscribers();
        for r in self.remote.recordings.values() {
            *lock(&r.mux.subs) = subs.clone();
        }
        for pane in std::mem::take(&mut self.remote.stopped) {
            self.recording_changed(pane, false);
        }
    }

    /// `terminal2.set-recording` (on the host thread): switching on a pane
    /// that records already, or off one that does not, changes nothing.
    pub(super) fn set_recording(&mut self, plugin: &str, pane: u64, on: bool) -> Result<(), Error> {
        if on {
            if let Some(r) = self.remote.recordings.get_mut(&pane) {
                r.plugins.insert(plugin.to_owned());
                return Ok(());
            }
            let mux = Arc::new(RecordMux {
                pane,
                started: Instant::now(),
                subs: Mutex::new(self.recording_subscribers()),
                tx: Mutex::new(self.env.tx.clone()),
                total: AtomicU64::new(0),
            });
            if !self
                .env
                .panes
                .record_output(PaneId(pane), Some(mux.clone() as Arc<dyn RecordSink>))
            {
                return Err(Error::Unsupported(
                    "this pane cannot be recorded here".into(),
                ));
            }
            let mut plugins = BTreeSet::new();
            plugins.insert(plugin.to_owned());
            self.remote
                .recordings
                .insert(pane, Recording { plugins, mux });
            self.recording_changed(pane, true);
            self.light_indicator(plugin);
        } else {
            let stop = match self.remote.recordings.get_mut(&pane) {
                Some(r) => r.plugins.remove(plugin) && r.plugins.is_empty(),
                None => false,
            };
            if stop {
                self.remote.recordings.remove(&pane);
                self.env.panes.record_output(PaneId(pane), None);
                self.recording_changed(pane, false);
            }
        }
        Ok(())
    }

    /// The core ended a recording (the pane closed).
    pub(super) fn recording_ended(&mut self, pane: u64) {
        if self.remote.recordings.remove(&pane).is_some() {
            self.recording_changed(pane, false);
        }
    }

    fn light_indicator(&mut self, plugin: &str) {
        if let Some(s) = self.slot(plugin) {
            let now = Instant::now();
            if s.high_risk_until
                .is_none_or(|t| t < now + Duration::from_secs(1))
            {
                s.high_risk_until = Some(now + INDICATOR);
                s.high_risk_cap = Some("terminal.record".into());
                self.dirty = true;
            }
        }
    }

    // ------------------------------------------------ notification kinds

    /// Routes a notification channel call to the plugin providing `kind`
    /// (the first usable one in load order).
    pub(super) fn notify(&mut self, kind: &str, call: Call) {
        let id = self
            .slots
            .iter()
            .find(|s| {
                s.usable() && !s.lifecycle.suspended && s.manifest.channel_kind(kind).is_some()
            })
            .map(|s| s.id().to_owned());
        let Some(id) = id else {
            let msg = format!("no plugin provides the channel kind {kind:?}");
            match call {
                Call::NotifyValidate { reply, .. } => reply.send(Err(msg)),
                Call::NotifyDeliver { reply, .. } => reply.send(Err(rr::DeliveryError {
                    retryable: false,
                    message: msg,
                })),
                _ => {}
            }
            return;
        };
        self.call(&id, call, Some(format!("onNotifyKind:{kind}")));
    }

    // ------------------------------------------------ teardown and timers

    /// When the host thread must wake for API 1.1 work.
    pub(super) fn remote_wake(&self) -> Option<Instant> {
        let mut t = self.remote.hook_deadlines.keys().next().map(|(at, _)| *at);
        let summary = self.slots.iter().any(|s| {
            s.shared
                .as_ref()
                .is_some_and(|sh| lock(&sh.ext.t2).kinds & rr::Kinds2::CAPABILITY_USE != 0)
        });
        if summary {
            t = Some(t.map_or(self.remote.next_summary, |x| {
                x.min(self.remote.next_summary)
            }));
        }
        if !self.remote.recordings.is_empty() {
            let soon = Instant::now() + INDICATOR / 2;
            t = Some(t.map_or(soon, |x| x.min(soon)));
        }
        if let Some(c) = self.remote.capture.wake() {
            t = Some(t.map_or(c, |x| x.min(c)));
        }
        t
    }

    /// Hook deadlines, the capability summary (at most every 10 s, only to
    /// holders of `plugins.capability-log`), the recording indicator.
    pub(super) fn remote_tick(&mut self, now: Instant) {
        self.expire_hooks(now);
        if self.remote.capture.wake().is_some_and(|t| t <= now) {
            self.pump_capture(now);
        }
        if now >= self.remote.next_summary {
            self.remote.next_summary = now + SUMMARY_INTERVAL;
            let list = self.env.tally.take();
            if !list.is_empty() {
                for s in &self.slots {
                    let Some(sh) = &s.shared else { continue };
                    if lock(&sh.ext.t2).kinds & rr::Kinds2::CAPABILITY_USE != 0
                        && s.grants.holds(|c| {
                            matches!(c, crabitty_plugin_api::Capability::PluginsCapabilityLog)
                        })
                    {
                        sh.ext.push_t2(
                            rr::TerminalEvent::CapabilitySummary(list.clone()),
                            rr::Kinds2::CAPABILITY_USE,
                        );
                        sh.nudge();
                    }
                }
            }
        }
        let recording: Vec<String> = self
            .remote
            .recordings
            .values()
            .flat_map(|r| r.plugins.iter().cloned())
            .collect();
        for p in recording {
            self.light_indicator(&p);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::Receiver;

    use crabitty_core::layout::{TabId, WindowId};
    use crabitty_core::plugins::{OutputSink, PaneAccess, PaneAccessError, PaneSnapshot};
    use crabitty_plugin_api::TrustLevel;
    use crabitty_plugin_api::index::{FileStamp, IndexEntry};
    use crabitty_plugin_package::store::Layout;

    use super::*;
    use crate::bridge::HostMode;
    use crate::caps::GrantSet;
    use crate::env::{HostServices, RequestQueue};
    use crate::hostloop::LoopConfig;
    use crate::pluginlog::PluginLog;
    use crate::runtime::Limits;

    mod capture_tests;
    mod start_hold_tests;

    /// Panes whose recording a test can drive.
    #[derive(Default)]
    struct Panes {
        sink: Mutex<Option<Arc<dyn RecordSink>>>,
        calls: Mutex<Vec<bool>>,
    }

    impl PaneAccess for Panes {
        fn panes(&self) -> Vec<PaneSnapshot> {
            vec![PaneSnapshot {
                pane: PaneId(7),
                tab: TabId(2),
                window: WindowId(1),
                title: String::new(),
                cwd: None,
                foreground: None,
                profile: None,
                rows: 24,
                cols: 80,
                focused: false,
                integrated: false,
            }]
        }
        fn read_rows(
            &self,
            _: PaneId,
            _: u32,
            _: u32,
            _: usize,
        ) -> Result<Vec<String>, PaneAccessError> {
            Ok(Vec::new())
        }
        fn subscribe_output(&self, _: PaneId, _: Option<Arc<dyn OutputSink>>) -> bool {
            true
        }
        fn record_output(&self, pane: PaneId, sink: Option<Arc<dyn RecordSink>>) -> bool {
            if pane != PaneId(7) {
                return false;
            }
            lock(&self.calls).push(sink.is_some());
            *lock(&self.sink) = sink;
            true
        }
    }

    fn manifest(id: &str, hosts: &str, caps: &[&str], extra: &str) -> Manifest {
        let list: Vec<String> = caps.iter().map(|c| format!("\"{c}\"")).collect();
        let text = format!(
            "manifest = 1\nid = \"{id}\"\nname = \"T\"\nversion = \"1.0.0\"\n\
             api = \"1.0.0-draft.1\"\nkind = \"component\"\nhosts = [{hosts}]\n\
             capabilities = [{}]\n[entry]\ncomponent = \"x.wasm\"\n{extra}\n",
            list.join(",")
        );
        Manifest::parse(text.as_bytes()).unwrap_or_else(|e| panic!("{e}"))
    }

    fn entry(m: Manifest) -> IndexEntry {
        IndexEntry {
            manifest: m,
            trust: TrustLevel::Bundled,
            enabled: true,
            dir: "/nonexistent/plugin".into(),
            manifest_stamp: FileStamp::default(),
            entry_sha256: [0; 32],
            palette: Vec::new(),
            profiles: Vec::new(),
        }
    }

    fn host(mode: HostMode, panes: Arc<Panes>) -> (HostLoop, Receiver<HostMsg>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let dir = std::env::temp_dir().join(format!(
            "plugin-loop-test-{}-nonexistent",
            std::process::id()
        ));
        let mut env = HostEnv::new(
            Arc::new(crate::env::RequestQueue::default()),
            panes,
            HostServices::default(),
            tx,
            Layout {
                data: dir.join("d"),
                state: dir.join("s"),
                cache: dir.join("c"),
                config: dir.join("cfg"),
                bundled: None,
            },
        );
        env.mode = mode;
        let cfg = LoopConfig {
            env: Arc::new(env),
            config: crabitty_config::model::Plugins::default(),
            commands: Arc::new(crabitty_core::events::CommandLog::new()),
            contributions: Arc::default(),
            logs: Arc::default(),
            published: Arc::default(),
        };
        let _ = RequestQueue::default();
        (HostLoop::new(cfg), rx)
    }

    /// Gives slot `id` a running instance (no worker: calls go nowhere).
    fn instance(h: &mut HostLoop, id: &str) -> Arc<PluginShared> {
        let i = h.slot_idx(id).unwrap();
        let env = h.env.clone();
        let s = &mut h.slots[i];
        let sh = Arc::new(PluginShared::new(
            s.manifest.clone(),
            TrustLevel::Bundled,
            Arc::new(GrantSet::compute(&s.manifest, TrustLevel::Bundled, &[])),
            Arc::new(PluginLog::default()),
            Limits::default(),
            s.generation,
            env,
        ));
        s.shared = Some(sh.clone());
        s.state = SlotState::Active;
        sh
    }

    fn unavailable(h: &HostLoop, id: &str) -> Option<String> {
        h.slots[h.slot_idx(id).unwrap()].unavailable.clone()
    }

    #[test]
    fn hosts_keep_gui_plugins_out_of_daemons_and_back() {
        for mode in [HostMode::Gui, HostMode::Headless] {
            let (mut h, _rx) = host(mode, Arc::default());
            h.add_entry(entry(manifest("dev.example.gui", "\"gui\"", &[], "")));
            h.add_entry(entry(manifest("dev.example.daemon", "\"daemon\"", &[], "")));
            h.add_entry(entry(manifest(
                "dev.example.both",
                "\"gui\", \"daemon\"",
                &[],
                "",
            )));
            h.check_availability();
            let (on, off) = match mode {
                HostMode::Gui => ("dev.example.gui", "dev.example.daemon"),
                HostMode::Headless => ("dev.example.daemon", "dev.example.gui"),
            };
            assert_eq!(unavailable(&h, on), None, "{mode:?}");
            assert_eq!(unavailable(&h, "dev.example.both"), None, "{mode:?}");
            assert!(unavailable(&h, off).is_some(), "{mode:?}");
        }
        // A Phase 4 manifest (no `hosts`) is a GUI plugin.
        let m = Manifest::parse(
            b"manifest = 1\nid = \"dev.example.old\"\nname = \"O\"\nversion = \"1.0.0\"\n\
              api = \"1.0\"\nkind = \"component\"\n[entry]\ncomponent = \"x.wasm\"\n",
        )
        .unwrap();
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        h.add_entry(entry(m));
        h.check_availability();
        assert!(unavailable(&h, "dev.example.old").is_some());
    }

    type Got = Arc<Mutex<Option<Option<Vec<u8>>>>>;

    fn reply_slot() -> (HookReplier, Got) {
        let got = Arc::new(Mutex::new(None));
        let g = got.clone();
        (HookReplier::new(move |r| *lock(&g) = Some(r)), got)
    }

    fn call(plugin: &str, hook: &str) -> HookRequest {
        HookRequest {
            plugin: plugin.into(),
            hook: hook.into(),
            args: Vec::new(),
            payload: b"{}".to_vec(),
            pane: None,
            verified: false,
        }
    }

    #[test]
    fn hooks_fail_open_on_every_refusal() {
        let hooked = "[[hook]]\nname = \"claude\"\ntimeout_s = 1\n";
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        h.add_entry(entry(manifest("dev.example.a", "\"daemon\"", &[], hooked)));
        h.check_availability();
        for c in [
            call("dev.example.nope", "claude"),
            call("dev.example.a", "codex"),
        ] {
            let (r, got) = reply_slot();
            h.hook(c, r);
            assert_eq!(*lock(&got), Some(None));
        }
        let mut big = call("dev.example.a", "claude");
        big.payload = vec![0; (1 << 20) + 1];
        let (r, got) = reply_slot();
        h.hook(big, r);
        assert_eq!(*lock(&got), Some(None));
        // In the GUI there are no hooks at all.
        let (mut g, _rx) = host(HostMode::Gui, Arc::default());
        g.add_entry(entry(manifest(
            "dev.example.a",
            "\"gui\", \"daemon\"",
            &[],
            hooked,
        )));
        g.check_availability();
        let (r, got) = reply_slot();
        g.hook(call("dev.example.a", "claude"), r);
        assert_eq!(*lock(&got), Some(None));
    }

    #[test]
    fn hooks_wait_for_their_timeout_then_answer_no_decision() {
        let hooked = "[[hook]]\nname = \"claude\"\ntimeout_s = 1\n";
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        h.add_entry(entry(manifest("dev.example.a", "\"daemon\"", &[], hooked)));
        h.check_availability();
        let sh = instance(&mut h, "dev.example.a");
        let mut waiting = Vec::new();
        for _ in 0..MAX_PENDING_HOOKS {
            let (r, got) = reply_slot();
            h.hook(call("dev.example.a", "claude"), r);
            assert_eq!(*lock(&got), None, "pending");
            waiting.push(got);
        }
        // The 17th waiting call is refused at once.
        let (r, got) = reply_slot();
        h.hook(call("dev.example.a", "claude"), r);
        assert_eq!(*lock(&got), Some(None));
        assert_eq!(lock(&sh.ext.hooks).len(), MAX_PENDING_HOOKS);
        // The declared timeout (1 s) ends them all with no decision.
        h.remote_tick(Instant::now() + Duration::from_millis(1100));
        assert!(lock(&sh.ext.hooks).is_empty());
        for g in waiting {
            assert_eq!(*lock(&g), Some(None));
        }
    }

    fn open(chan: u64, plugin: &str, name: &str, read_only: bool) -> ChannelOpen {
        ChannelOpen {
            chan,
            client: 4,
            read_only,
            admin: false,
            plugin: plugin.into(),
            name: name.into(),
            peer: crabitty_core::plugins::ChannelPeer::Local,
        }
    }

    #[test]
    fn channels_open_only_when_served_and_respect_read_only_rules() {
        let served = "[[channel]]\nname = \"agents\"\nreadonly = \"observe\"\n\
                      [[channel]]\nname = \"admin\"\n";
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        h.add_entry(entry(manifest("dev.example.a", "\"daemon\"", &[], served)));
        h.check_availability();
        let sh = instance(&mut h, "dev.example.a");
        let refused = |h: &HostLoop, chan: u64| {
            h.env.remote.take().iter().any(|r| {
                matches!(r, RemoteRequest::ChannelClosed { chan: c, reason: ChannelEnd::Refused } if *c == chan)
            })
        };
        h.channel_opened(open(1, "dev.example.a", "nope", false));
        assert!(refused(&h, 1), "undeclared name");
        h.channel_opened(open(2, "dev.example.a", "admin", true));
        assert!(refused(&h, 2), "read-only on a channel that is not observe");
        h.channel_opened(open(3, "dev.example.other", "agents", false));
        assert!(refused(&h, 3), "no such plugin");
        h.channel_opened(open(4, "dev.example.a", "agents", true));
        assert!(!refused(&h, 4), "read-only may observe");
        assert!(lock(&sh.ext.channels).get(&4).is_some_and(|c| c.read_only));
        // The same channel id twice: refused.
        h.channel_opened(open(4, "dev.example.a", "agents", false));
        assert!(refused(&h, 4));
        // A read-only client's message never reaches the plugin.
        lock(&sh.ext.channels).get_mut(&4).unwrap().open = true;
        h.channel_data(4, b"x".to_vec());
        assert!(
            h.slots[h.slot_idx("dev.example.a").unwrap()]
                .pending
                .is_empty()
        );
    }

    /// A served channel with `peers` (also at a cold start, before the
    /// bridge could check it): another kind of client is refused before
    /// the plugin hears of it; a shared account never opens one.
    #[test]
    fn a_channel_with_peers_refuses_other_kinds() {
        use crabitty_core::plugins::ChannelPeer;
        let served = "[[channel]]\nname = \"audit\"\npeers = [\"local\", \"ssh\"]\n";
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        h.add_entry(entry(manifest("dev.example.a", "\"daemon\"", &[], served)));
        h.check_availability();
        let sh = instance(&mut h, "dev.example.a");
        let refused = |h: &HostLoop, chan: u64| {
            h.env.remote.take().iter().any(|r| {
                matches!(r, RemoteRequest::ChannelClosed { chan: c, reason: ChannelEnd::Refused } if *c == chan)
            })
        };
        let with = |chan: u64, peer: ChannelPeer| ChannelOpen {
            peer,
            ..open(chan, "dev.example.a", "audit", false)
        };
        h.channel_opened(with(1, ChannelPeer::Device));
        assert!(refused(&h, 1), "a paired device");
        h.channel_opened(with(2, ChannelPeer::Shared));
        assert!(refused(&h, 2), "a shared account");
        assert!(lock(&sh.ext.channels).is_empty());
        h.channel_opened(with(3, ChannelPeer::Local));
        assert!(!refused(&h, 3));
        h.channel_opened(with(4, ChannelPeer::Ssh));
        assert!(!refused(&h, 4));
        assert_eq!(lock(&sh.ext.channels).len(), 2);
    }

    /// Broken, this would show a channel to a plugin that is suspended
    /// closed as a rule's refusal (the other side then says "not allowed"
    /// for an audit log that is only switched off), or a client that may
    /// not open the channel told that the plugin does not run.
    #[test]
    fn a_plugin_that_does_not_run_is_told_apart_from_a_refusal() {
        use crabitty_core::plugins::ChannelPeer;
        let served = "[[channel]]\nname = \"audit\"\npeers = [\"local\", \"ssh\"]\n";
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        h.add_entry(entry(manifest("dev.example.a", "\"daemon\"", &[], served)));
        h.check_availability();
        let _sh = instance(&mut h, "dev.example.a");
        let i = h.slot_idx("dev.example.a").unwrap();
        h.slots[i].lifecycle.suspended = true;
        let ends = |h: &HostLoop, chan: u64| -> Vec<ChannelEnd> {
            h.env
                .remote
                .take()
                .iter()
                .filter_map(|r| match r {
                    RemoteRequest::ChannelClosed { chan: c, reason } if *c == chan => Some(*reason),
                    _ => None,
                })
                .collect()
        };
        let with = |chan: u64, peer: ChannelPeer| ChannelOpen {
            peer,
            ..open(chan, "dev.example.a", "audit", false)
        };
        h.channel_opened(with(1, ChannelPeer::Ssh));
        assert_eq!(ends(&h, 1), [ChannelEnd::NotRunning], "its owner over ssh");
        h.channel_opened(with(2, ChannelPeer::Device));
        assert_eq!(ends(&h, 2), [ChannelEnd::Refused], "a paired device");
        h.slots[i].lifecycle.suspended = false;
        h.channel_opened(with(3, ChannelPeer::Ssh));
        assert!(ends(&h, 3).is_empty(), "running again: it opens");
    }

    /// Broken, this would show what the terminal knows about an ssh pane
    /// kept from a plugin that is granted capture but stores no output
    /// now (its commands would lose their label), given to a plugin
    /// without the grant, or a marks failure dropped for a pane the
    /// plugin holds no id for (one opened in a new window or from its
    /// profile), so that host would never be set to connect without
    /// them; or told to a plugin that did not open it.
    #[test]
    fn ssh_pane_facts_and_a_marks_failure_reach_the_plugins_they_are_for() {
        use crabitty_core::remote_launch::{RemoteEnv, RemoteLaunch, RemoteMarks, ViaMarks};
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        h.add_entry(entry(manifest(
            "dev.example.log",
            "\"daemon\"",
            &["terminal.capture"],
            "",
        )));
        h.add_entry(entry(manifest("dev.example.ssh", "\"daemon\"", &[], "")));
        h.add_entry(entry(manifest("dev.example.other", "\"daemon\"", &[], "")));
        h.check_availability();
        let log = instance(&mut h, "dev.example.log");
        let ssh = instance(&mut h, "dev.example.ssh");
        let other = instance(&mut h, "dev.example.other");
        let launch = RemoteLaunch::new(
            "web",
            RemoteEnv::Native,
            RemoteMarks::Posix,
            None,
            None,
            None,
            "dev.example.ssh",
        )
        .unwrap();
        assert!(!log.ext.ext6.waiting());
        // The plugin granted capture never asked for output: it is told
        // all the same. A plugin without the grant is not.
        h.pane_via(crabitty_core::plugins::PaneVia {
            pane: PaneId(7),
            launch,
            marks: ViaMarks::Injected,
        });
        assert!(log.ext.ext6.waiting(), "granted capture, storing no output");
        assert!(!ssh.ext.ext6.waiting(), "no grant");
        assert!(!other.ext.ext6.waiting(), "no grant");
        // The marks failed in a pane the plugin holds no id for.
        assert!(lock(&ssh.owned_panes).is_empty());
        h.ssh_marks_failed("dev.example.ssh", 7, "web");
        assert!(ssh.ext.ext6.waiting(), "the plugin the launch names");
        assert!(!other.ext.ext6.waiting(), "another plugin");
    }

    /// Without `peers` every kind opens a channel, as before the key.
    #[test]
    fn a_channel_without_peers_opens_as_before() {
        use crabitty_core::plugins::ChannelPeer;
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        h.add_entry(entry(manifest(
            "dev.example.a",
            "\"daemon\"",
            &[],
            "[[channel]]\nname = \"agents\"\n",
        )));
        h.check_availability();
        let sh = instance(&mut h, "dev.example.a");
        for (chan, peer) in [
            (1, ChannelPeer::Local),
            (2, ChannelPeer::Ssh),
            (3, ChannelPeer::Device),
        ] {
            h.channel_opened(ChannelOpen {
                peer,
                ..open(chan, "dev.example.a", "agents", false)
            });
            assert!(!h.env.remote.take().iter().any(|r| matches!(
                r,
                RemoteRequest::ChannelClosed {
                    reason: ChannelEnd::Refused,
                    ..
                }
            )));
        }
        assert_eq!(lock(&sh.ext.channels).len(), 3);
    }

    #[test]
    fn a_gui_opened_channel_refused_before_it_opened_tells_its_plugin() {
        use crate::worker::WorkerMsg;
        let (mut h, _rx) = host(HostMode::Gui, Arc::default());
        h.add_entry(entry(manifest(
            "dev.example.ui",
            "\"gui\"",
            &[],
            "[[channel]]\nname = \"agents\"\nplugin = \"dev.example.d\"\n",
        )));
        h.check_availability();
        let sh = instance(&mut h, "dev.example.ui");
        let (tx, rx) = crate::worker::channel();
        let i = h.slot_idx("dev.example.ui").unwrap();
        h.slots[i].worker = Some(tx);
        let pending = |open: bool| ChanState {
            name: "agents".into(),
            client: 0,
            read_only: false,
            admin: false,
            opened_here: true,
            open,
        };
        // Refused (or the session went away) before `opened`.
        lock(&sh.ext.channels).insert(9, pending(false));
        h.channel_closed(9, ChannelEnd::Normal);
        let got = rx.try_recv().expect("the plugin is told");
        assert!(
            matches!(
                got,
                WorkerMsg::Call(Call::Channel(rr::ChannelEvent::Closed(
                    9,
                    rr::CloseReason::Refused
                )))
            ),
            "{got:?}"
        );
        assert!(lock(&sh.ext.channels).get(&9).is_none());
        // An open one closes normally.
        lock(&sh.ext.channels).insert(10, pending(true));
        h.channel_closed(10, ChannelEnd::Normal);
        assert!(matches!(
            rx.try_recv(),
            Ok(WorkerMsg::Call(Call::Channel(rr::ChannelEvent::Closed(
                10,
                rr::CloseReason::Normal
            ))))
        ));
        // The session window detached (or the link was lost): `detached`.
        lock(&sh.ext.channels).insert(12, pending(true));
        h.channel_closed(12, ChannelEnd::Detached);
        assert!(matches!(
            rx.try_recv(),
            Ok(WorkerMsg::Call(Call::Channel(rr::ChannelEvent::Closed(
                12,
                rr::CloseReason::Detached
            ))))
        ));
        // Unknown: nothing.
        h.channel_closed(11, ChannelEnd::Normal);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn bus_events_reach_matching_subscriptions_only() {
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        h.add_entry(entry(manifest(
            "dev.example.a",
            "\"daemon\"",
            &["events.read:command.*"],
            "",
        )));
        h.add_entry(entry(manifest("dev.example.b", "\"daemon\"", &[], "")));
        h.check_availability();
        let a = instance(&mut h, "dev.example.a");
        let b = instance(&mut h, "dev.example.b");
        *lock(&a.ext.bus_patterns) = vec!["command.*".into()];
        let ev = |t: &str, n: usize| BusEvent {
            id: "01J00000000000000000000000".into(),
            event_type: t.into(),
            time_ms: 1,
            origin: "daemon".into(),
            envelope_json: "x".repeat(n),
        };
        h.bus(vec![
            ev("command.finished", 10),
            ev("session.created", 10),
            ev("command.finished", MAX_ENVELOPE + 1),
        ]);
        let batch = lock(&a.ext.bus).take_batch().unwrap();
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0].event_type, "command.finished");
        assert!(lock(&b.ext.bus).take_batch().is_none());
    }

    #[test]
    fn a_quiet_event_starts_no_plugin_and_needs_the_capability_and_a_pattern_that_names_it() {
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        // Holds the capability and names the type.
        h.add_entry(entry(manifest(
            "dev.example.named",
            "\"daemon\"",
            &["events.read:*", "terminal.commands"],
            "",
        )));
        // Holds the capability, subscribed to everything.
        h.add_entry(entry(manifest(
            "dev.example.star",
            "\"daemon\"",
            &["events.read:*", "terminal.commands"],
            "",
        )));
        // Names the type without the capability.
        h.add_entry(entry(manifest(
            "dev.example.nocap",
            "\"daemon\"",
            &["events.read:*"],
            "",
        )));
        // Asks to be started by the quiet types (the activation list is a
        // top-level key, so it rides in after the hosts).
        h.add_entry(entry(manifest(
            "dev.example.idle",
            "\"daemon\"]\nactivation = [\"onEvent:shell.*\", \"onEvent:shell.prompt\"",
            &["events.read:*", "terminal.commands"],
            "",
        )));
        h.check_availability();
        let named = instance(&mut h, "dev.example.named");
        let star = instance(&mut h, "dev.example.star");
        let nocap = instance(&mut h, "dev.example.nocap");
        *lock(&named.ext.bus_patterns) = vec!["shell.*".into()];
        *lock(&star.ext.bus_patterns) = vec!["*".into()];
        *lock(&nocap.ext.bus_patterns) = vec!["shell.*".into(), "shell.prompt".into()];
        let ev = |t: &str| BusEvent {
            id: "01J00000000000000000000000".into(),
            event_type: t.into(),
            time_ms: 1,
            origin: "daemon".into(),
            envelope_json: "{}".into(),
        };
        h.bus(vec![
            ev("shell.prompt"),
            ev("shell.command_started"),
            ev("shell.command_ended"),
        ]);
        let got = lock(&named.ext.bus).take_batch().unwrap();
        let types: Vec<&str> = got.events.iter().map(|e| e.event_type.as_str()).collect();
        assert_eq!(
            types,
            [
                "shell.prompt",
                "shell.command_started",
                "shell.command_ended"
            ]
        );
        assert!(lock(&star.ext.bus).take_batch().is_none());
        assert!(lock(&nocap.ext.bus).take_batch().is_none());
        let idle = h
            .slots
            .iter()
            .find(|s| s.id() == "dev.example.idle")
            .unwrap();
        assert_eq!(idle.manifest.activation.len(), 2);
        assert_eq!(
            idle.state,
            SlotState::Idle,
            "no quiet event starts a plugin"
        );
        // Another event still reaches the one subscribed to everything.
        h.bus(vec![ev("bell")]);
        assert_eq!(lock(&star.ext.bus).take_batch().unwrap().events.len(), 1);
        assert!(lock(&named.ext.bus).take_batch().is_none());
    }

    #[test]
    fn the_capability_summary_goes_to_holders_of_the_capability_only() {
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        h.add_entry(entry(manifest(
            "dev.example.audit",
            "\"daemon\"",
            &["plugins.capability-log"],
            "",
        )));
        h.add_entry(entry(manifest("dev.example.nosy", "\"daemon\"", &[], "")));
        h.check_availability();
        let audit = instance(&mut h, "dev.example.audit");
        let nosy = instance(&mut h, "dev.example.nosy");
        *lock(&audit.ext.t2) = crate::remote::T2Sub {
            kinds: rr::Kinds2::CAPABILITY_USE,
            panes: None,
        };
        // Forged into the state: the summary still checks the grant.
        *lock(&nosy.ext.t2) = crate::remote::T2Sub {
            kinds: rr::Kinds2::CAPABILITY_USE,
            panes: None,
        };
        h.env.tally.used("dev.example.x", "scrollback.read");
        h.remote_tick(Instant::now());
        assert!(lock(&audit.ext.t2_events).is_empty(), "not before 10 s");
        h.remote_tick(Instant::now() + SUMMARY_INTERVAL + Duration::from_millis(10));
        let got = lock(&audit.ext.t2_events).take_batch().unwrap();
        assert!(matches!(
            got.events.as_slice(),
            [rr::TerminalEvent::CapabilitySummary(l)] if l[0].plugin == "dev.example.x"
        ));
        assert!(lock(&nosy.ext.t2_events).is_empty());
    }

    #[test]
    fn command_started_honours_the_pane_filter_and_clips() {
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        h.add_entry(entry(manifest(
            "dev.example.a",
            "\"daemon\"",
            &["terminal.commands"],
            "",
        )));
        h.check_availability();
        let a = instance(&mut h, "dev.example.a");
        *lock(&a.ext.t2) = crate::remote::T2Sub {
            kinds: rr::Kinds2::COMMAND_STARTED,
            panes: Some(vec![7]),
        };
        let start = |pane: u64| CommandStart {
            window: WindowId(1),
            tab: TabId(2),
            pane: PaneId(pane),
            command_line: Some("x".repeat(10_000)),
            cwd: Some("/tmp".into()),
            started_at: std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1),
            facts: Default::default(),
        };
        h.command_started(start(8));
        assert!(lock(&a.ext.t2_events).is_empty());
        h.command_started(start(7));
        let got = lock(&a.ext.t2_events).take_batch().unwrap();
        match got.events.as_slice() {
            [rr::TerminalEvent::CommandStarted(c)] => {
                assert_eq!(c.command_line.as_ref().unwrap().len(), MAX_COMMAND_LINE);
                assert_eq!(c.started, 1000);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn recording_switched_on_by_plugins_with_offsets_resizes_and_no_op_repeats() {
        let panes = Arc::new(Panes::default());
        let (mut h, _rx) = host(HostMode::Headless, panes.clone());
        h.add_entry(entry(manifest(
            "dev.example.a",
            "\"daemon\"",
            &["terminal.record"],
            "",
        )));
        h.add_entry(entry(manifest(
            "dev.example.b",
            "\"daemon\"",
            &["terminal.record"],
            "",
        )));
        h.check_availability();
        let a = instance(&mut h, "dev.example.a");
        *lock(&a.subscription) = crate::env::Subscription {
            kinds: bit(Kinds::RECORDING),
            panes: None,
        };
        *lock(&a.ext.t2) = crate::remote::T2Sub {
            kinds: rr::Kinds2::RECORDING_RESIZED,
            panes: None,
        };
        assert!(
            h.set_recording("dev.example.a", 99, true).is_err(),
            "unknown pane"
        );
        h.set_recording("dev.example.a", 7, true).unwrap();
        h.set_recording("dev.example.a", 7, true).unwrap();
        h.set_recording("dev.example.b", 7, true).unwrap();
        assert_eq!(*lock(&panes.calls), vec![true], "recording started once");
        let changed: Vec<_> = lock(&a.events).take_batch().unwrap().events;
        assert_eq!(changed.len(), 1, "one recording-changed: {changed:?}");
        assert!(matches!(
            changed[0],
            ev::Event::RecordingChanged((7, 24, 80, true))
        ));
        let sink = lock(&panes.sink).clone().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        sink.bytes(PaneId(7), 0, &vec![b'x'; MAX_RECORDED_CHUNK + 1]);
        sink.resized(PaneId(7), 30, 100);
        let rec = lock(&a.events).take_batch().unwrap().events;
        assert_eq!(rec.len(), 2, "split at 64 KiB");
        match &rec[0] {
            ev::Event::Recorded(r) => {
                assert!(r.offset_ms >= 20, "ms since the start: {}", r.offset_ms);
                assert_eq!(r.data.len(), MAX_RECORDED_CHUNK);
            }
            other => panic!("{other:?}"),
        }
        let t2 = lock(&a.ext.t2_events).take_batch().unwrap().events;
        assert!(matches!(
            t2.as_slice(),
            [rr::TerminalEvent::RecordingResized(r)]
                if r.rows == 30 && r.cols == 100 && r.offset_ms >= 20
        ));
        // Off by one plugin keeps it on for the other; off by the last
        // stops it.
        h.set_recording("dev.example.a", 7, false).unwrap();
        assert_eq!(*lock(&panes.calls), vec![true]);
        h.set_recording("dev.example.b", 7, false).unwrap();
        assert_eq!(*lock(&panes.calls), vec![true, false]);
        let changed = lock(&a.events).take_batch().unwrap().events;
        assert!(matches!(
            changed[0],
            ev::Event::RecordingChanged((7, 24, 80, false))
        ));
        // Off again: nothing.
        h.set_recording("dev.example.b", 7, false).unwrap();
        assert!(lock(&a.events).take_batch().is_none());
    }

    #[test]
    fn notification_kinds_route_to_their_plugin_or_fail() {
        let kinds = "[[channel_kind]]\nid = \"ntfy\"\ntitle = \"ntfy\"\n";
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        h.add_entry(entry(manifest("dev.example.n", "\"daemon\"", &[], kinds)));
        h.check_availability();
        h.publish_manifests();
        assert_eq!(
            h.remote.published.kinds(),
            vec![("ntfy".to_owned(), "dev.example.n".to_owned())]
        );
        let (tx, rx) = std::sync::mpsc::channel();
        h.notify(
            "slack",
            Call::NotifyValidate {
                kind: "slack".into(),
                options: "{}".into(),
                reply: Reply::new(tx),
            },
        );
        assert!(rx.try_recv().unwrap().is_err());
    }

    // ------------------------------------------------ capture (API 1.3)

    fn subscribe_commands(sh: &PluginShared) {
        *lock(&sh.subscription) = crate::env::Subscription {
            kinds: bit(Kinds::COMMANDS),
            panes: None,
        };
    }

    /// A command's `begin` and `end` as the core queues them.
    fn begin_end(pane: u64, capture: u64) -> crabitty_core::events::CaptureDrain {
        use crabitty_core::events::{CommandFacts, CommandOutcome, CommandRecord, EndState};
        use crabitty_core::plugins::{CaptureEvent, CommandElevated};
        let facts = CommandFacts {
            capture,
            cmd: 1,
            host: Some("web1".into()),
            session: Some(4),
            session_name: Some("build".into()),
            user: Some("me".into()),
            cols: 80,
            rows: 24,
            ..CommandFacts::default()
        };
        let start = CommandStart {
            window: WindowId(4),
            tab: TabId(2),
            pane: PaneId(pane),
            command_line: Some("x".repeat(10_000)),
            cwd: Some("/srv".into()),
            started_at: std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(2),
            facts: facts.clone(),
        };
        let now = Instant::now();
        let end = CommandRecord {
            window: WindowId(4),
            tab: TabId(2),
            pane: PaneId(pane),
            input_started: None,
            output_started: Some(now),
            finished: now,
            duration: Some(Duration::ZERO),
            finished_at: std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(3),
            exit_code: Some(1),
            cwd: Some("/srv".into()),
            command: Some("make".into()),
            facts,
            outcome: CommandOutcome {
                state: EndState::Superseded,
                typed_by: vec!["local".into(), "ssh".into()],
                ..CommandOutcome::default()
            },
        };
        crabitty_core::events::CaptureDrain {
            events: vec![
                CaptureEvent::Begin(Box::new(start)),
                CaptureEvent::Elevated(CommandElevated {
                    capture,
                    pane: PaneId(pane),
                    how: "root".into(),
                    by: Some("sudo".into()),
                }),
                CaptureEvent::End(Box::new(end)),
            ],
            lost: 0,
            flood: 0,
            held_lost: 0,
        }
    }

    fn queued_capture(sh: &PluginShared) -> Vec<rc::CaptureEvent> {
        lock(&sh.ext.capture)
            .take_batch()
            .map(|b| b.events)
            .unwrap_or_default()
    }

    #[test]
    fn capture_guest_begin_end_need_terminal_commands() {
        let (mut h, _rx) = host(HostMode::Headless, Arc::default());
        h.env = {
            let mut env = HostEnv::new(
                Arc::new(RequestQueue::default()),
                Arc::new(Panes::default()),
                HostServices::default(),
                std::sync::mpsc::channel().0,
                h.env.layout.clone(),
            );
            env.run = 0xfeed;
            env.mode = HostMode::Headless;
            Arc::new(env)
        };
        h.add_entry(entry(manifest(
            "dev.example.a",
            "\"daemon\"",
            &["terminal.commands"],
            "",
        )));
        h.add_entry(entry(manifest("dev.example.b", "\"daemon\"", &[], "")));
        h.add_entry(entry(manifest(
            "dev.example.c",
            "\"daemon\"",
            &["terminal.commands"],
            "",
        )));
        h.check_availability();
        let a = instance(&mut h, "dev.example.a");
        let b = instance(&mut h, "dev.example.b");
        let c = instance(&mut h, "dev.example.c");
        subscribe_commands(&a);
        // Without the capability, even with a subscription: nothing.
        subscribe_commands(&b);
        // With it, but not listening to commands: nothing.
        let _ = &c;
        h.deliver_capture(begin_end(7, 41));
        let got = queued_capture(&a);
        match got.as_slice() {
            [
                rc::CaptureEvent::Begin(x),
                rc::CaptureEvent::Elevated(e),
                rc::CaptureEvent::End(z),
            ] => {
                assert_eq!(x.capture, 41);
                assert_eq!(x.run, "000000000000feed", "the host's run");
                assert_eq!((x.pane, x.tab, x.window, x.cmd), (7, 2, 4, 1));
                assert_eq!(x.command.as_ref().unwrap().len(), MAX_COMMAND_LINE);
                assert_eq!(x.host.as_deref(), Some("web1"));
                assert_eq!(x.session, Some(4));
                assert_eq!(x.session_name.as_deref(), Some("build"));
                assert_eq!(x.user.as_deref(), Some("me"));
                assert_eq!(x.started, 2000);
                assert_eq!((x.cols, x.rows), (80, 24));
                assert_eq!(e.how, "root");
                assert_eq!(e.by.as_deref(), Some("sudo"));
                assert_eq!(z.capture, 41);
                assert_eq!(z.state, rc::EndState::Superseded);
                assert_eq!(z.exit, Some(1));
                assert_eq!(z.finished, 3000);
                assert_eq!(z.total_bytes, 0);
                assert_eq!(z.typed_by, ["local", "ssh"]);
            }
            other => panic!("{other:?}"),
        }
        assert!(queued_capture(&b).is_empty(), "no terminal.commands");
        assert!(queued_capture(&c).is_empty(), "not listening to commands");
        // A pane filter applies; the log's own losses are told as a
        // `commands` loss.
        *lock(&a.subscription) = crate::env::Subscription {
            kinds: bit(Kinds::COMMANDS),
            panes: Some(vec![9]),
        };
        let mut d = begin_end(7, 42);
        d.lost = 3;
        h.deliver_capture(d);
        assert!(queued_capture(&a).is_empty());
        let lost = lock(&a.events).take_batch().unwrap();
        assert_eq!((lost.lost, lost.lost_kinds), (3, bit(Kinds::COMMANDS)));
        // A plugin found without the export is not queued for any more.
        subscribe_commands(&a);
        a.ext
            .no_capture_export
            .store(true, std::sync::atomic::Ordering::Release);
        h.deliver_capture(begin_end(7, 43));
        assert!(queued_capture(&a).is_empty());
    }

    #[test]
    fn an_old_instance_gets_no_events() {
        let (mut h, _rx) = host(HostMode::Gui, Arc::default());
        h.add_entry(entry(manifest(
            "dev.example.a",
            "\"gui\"",
            &["terminal.commands"],
            "",
        )));
        h.check_availability();
        let a = instance(&mut h, "dev.example.a");
        subscribe_commands(&a);
        h.deliver_capture(begin_end(7, 1));
        assert_eq!(queued_capture(&a).len(), 3, "the current instance");
        // The slot moves on to the next instance (its files changed): the
        // instance still stopping is not the current one any more.
        let i = h.slot_idx("dev.example.a").unwrap();
        h.slots[i].generation += 1;
        h.deliver_capture(begin_end(7, 2));
        assert!(queued_capture(&a).is_empty());
        assert!(lock(&a.events).take_batch().is_none());
    }
}
