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

use hermitty_core::layout::PaneId;
use hermitty_core::plugins::{
    BusEvent, ChannelEnd, ChannelOpen, CommandStart, HookReplier, HookRequest, NotifyDelivery,
    NotifyFailure, NotifyKinds, RecordSink, RemoteRequest,
};
use hermitty_plugin_api::Manifest;
use hermitty_plugin_api::manifest::{ActivationEvent, ChannelReadOnly, MAX_HOOK_TIMEOUT_S};
use hermitty_plugin_rpc::remote as rr;

use super::{HostLoop, HostMsg, SlotState};
use crate::bindings::plugin::hermitty::plugin::events::{self as ev, Kinds};
use crate::bindings::plugin::hermitty::plugin::types::Error;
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
#[derive(Debug, Default)]
pub struct Published {
    manifests: Mutex<Arc<HashMap<String, Arc<Manifest>>>>,
}

impl Published {
    /// The manifest of a usable plugin.
    pub fn manifest(&self, id: &str) -> Option<Arc<Manifest>> {
        lock(&self.manifests).get(id).cloned()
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
        rx.recv_timeout(hermitty_core::plugins::NOTIFY_DEADLINE + NOTIFY_SLACK)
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
                allow_private: d.allow_private_host,
                reply: Reply::new(tx),
            },
        };
        if lock(&self.tx).send(msg).is_err() {
            return Err(NotifyFailure {
                retryable: true,
                message: "the plugin host stopped".into(),
            });
        }
        match rx.recv_timeout(hermitty_core::plugins::NOTIFY_DEADLINE + NOTIFY_SLACK) {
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
    hermitty_core::plugins::clip_to(s, max)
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
        *lock(&self.remote.published.manifests) = Arc::new(m);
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
                s.log.host("hook call refused: 16 calls are waiting already");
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
        let Some(i) = self.slot_idx(&o.plugin) else {
            return refuse(&self.env);
        };
        {
            let s = &self.slots[i];
            let Some(decl) = s.manifest.served_channel(&o.name) else {
                return refuse(&self.env);
            };
            if (o.read_only && decl.readonly != ChannelReadOnly::Observe)
                || !s.usable()
                || s.lifecycle.suspended
                || self.remote.chan_owner.contains_key(&o.chan)
            {
                return refuse(&self.env);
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
            return refuse(&self.env);
        }
        let id = self.slots[i].id().to_owned();
        let sh = self.slots[i].shared.clone().expect("instance");
        lock(&sh.ext.channels).insert(
            o.chan,
            ChanState {
                name: o.name.clone(),
                client: o.client,
                read_only: o.read_only,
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

    /// The client side closed a channel.
    pub(super) fn channel_closed(&mut self, chan: u64) {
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
        let was_open = lock(&sh.ext.channels)
            .remove(&chan)
            .is_some_and(|c| c.open);
        if was_open {
            self.call(
                &owner,
                Call::Channel(rr::ChannelEvent::Closed(chan, rr::CloseReason::Normal)),
                None,
            );
        }
    }

    // ------------------------------------------------ bus events

    /// Bus events: `onEvent:<pattern>` activation, then fan-out to
    /// `events2` subscriptions.
    pub(super) fn bus(&mut self, events: Vec<BusEvent>) {
        use hermitty_plugin_api::bus;
        for e in &events {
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
            let mut any = false;
            for e in &events {
                if e.envelope_json.len() > MAX_ENVELOPE
                    || !patterns.iter().any(|p| bus::matches(p, &e.event_type))
                {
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
            if s.high_risk_until.is_none_or(|t| t < now + Duration::from_secs(1)) {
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
            .find(|s| s.usable() && !s.lifecycle.suspended && s.manifest.channel_kind(kind).is_some())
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
            s.shared.as_ref().is_some_and(|sh| {
                lock(&sh.ext.t2).kinds & rr::Kinds2::CAPABILITY_USE != 0
            })
        });
        if summary {
            t = Some(t.map_or(self.remote.next_summary, |x| x.min(self.remote.next_summary)));
        }
        if !self.remote.recordings.is_empty() {
            let soon = Instant::now() + INDICATOR / 2;
            t = Some(t.map_or(soon, |x| x.min(soon)));
        }
        t
    }

    /// Hook deadlines, the capability summary (at most every 10 s, only to
    /// holders of `plugins.capability-log`), the recording indicator.
    pub(super) fn remote_tick(&mut self, now: Instant) {
        self.expire_hooks(now);
        if now >= self.remote.next_summary {
            self.remote.next_summary = now + SUMMARY_INTERVAL;
            let list = self.env.tally.take();
            if !list.is_empty() {
                for s in &self.slots {
                    let Some(sh) = &s.shared else { continue };
                    if lock(&sh.ext.t2).kinds & rr::Kinds2::CAPABILITY_USE != 0
                        && s.grants.holds(|c| {
                            matches!(c, hermitty_plugin_api::Capability::PluginsCapabilityLog)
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
