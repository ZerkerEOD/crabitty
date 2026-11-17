//! The attached session (spec 6.4 to 6.12): the core's [`SessionLink`] over
//! one worker thread that owns the connection.
//!
//! The window's calls return at once: they queue a command and wake the
//! worker. The worker decodes what the daemon sends, applies the caps of
//! spec 6.13 that concern a connection, validates layout documents and
//! posts [`SessionUpdate`]s, waking the window through its [`Waker`]. It
//! keeps the connection alive (spec 6.11), and when the transport is lost
//! it reports `transport.lost`, reconnects with backoff through its
//! [`Dialer`] and resumes (spec 6.10).
//!
//! Choices where the spec is silent (recorded in the package report): a
//! protocol violation by the daemon closes the link for good rather than
//! reconnecting to the same daemon; a read-only link refuses intents and
//! clipboard reads locally; dropping an [`AttachedSession`] detaches it.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use hermitty_core::Waker;
use hermitty_core::layout::PaneId as CorePaneId;
use hermitty_core::session::{
    ChannelId, ClientAnswer, ConnectionState, IntentId, LayoutView, Presence, SessionInfoView,
    SessionLink, SessionUpdate, ViewMode,
};
use hermitty_core::session_layout::{LayoutError, RevisionGate, SessionLayout};
use hermitty_session_proto::ids::{ClientId, Instance, PaneId, SessionId};
use hermitty_session_proto::intent::{Intent, IntentOutcome, SizePolicy};
use hermitty_session_proto::layout::LayoutDoc;
use hermitty_session_proto::msg::{
    AttachParams, BulkMsg, ByeReason, ChannelCloseReason, ControlMsg, ErrorCode, InputMsg,
    PaneHeader, PluginMsg, Presence as WirePresence, RefuseReason, Resume, ResumePane, Role,
    SnapshotMode, StreamMsg,
};
use hermitty_session_proto::records::{Record, RecordReader};
use hermitty_session_proto::{Limits, Message, ProtoError, features, snapshot, text};
use hermitty_session_transport::PeerKind;

use crate::guard::{Guard, LinkStats};
use crate::ids::IdMap;
use crate::inflight::{Chunk, Inflight};
use crate::mirror::MirrorError;
use crate::wire::{Chan, Ev, Net, ServerInfo, Wire};
use crate::{ClientError, HelloOptions, Mirror, Options, mirror_glue};

/// An `Ack` at once after this many applied record bytes (spec 6.9).
const ACK_BYTES: u64 = 64 << 10;

/// What the window asked for.
#[derive(Debug)]
enum Cmd {
    Intent(u64, Intent),
    Area {
        cols: u16,
        rows: u16,
        cell_px: (u16, u16),
    },
    Presence(Presence),
    Answer(ClientAnswer),
    View(ViewMode),
    Open {
        chan: u32,
        plugin: String,
        name: String,
    },
    ChannelSend(u32, Vec<u8>),
    Input(PaneId, Vec<u8>),
    Detach,
}

#[derive(Debug)]
struct SharedState {
    updates: Vec<SessionUpdate>,
    info: SessionInfoView,
    stats: LinkStats,
    closed: bool,
    channels: usize,
    features: u64,
}

/// State shared by the window's handle, input sinks and the worker.
struct Shared {
    st: Mutex<SharedState>,
    cmds: Mutex<VecDeque<Cmd>>,
    tx: std::sync::mpsc::SyncSender<Ev>,
    waker: Arc<dyn Waker>,
    next_intent: AtomicU64,
    next_chan: AtomicU32,
    max_channels: usize,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shared {
    fn cmd(&self, c: Cmd) {
        if lock(&self.st).closed {
            return;
        }
        lock(&self.cmds).push_back(c);
        // A full channel already holds a wake-up for the worker.
        let _ = self.tx.try_send(Ev::Wake);
    }

    fn update(&self, u: SessionUpdate) {
        lock(&self.st).updates.push(u);
        self.waker.wake();
    }

    fn state(&self, s: ConnectionState) {
        {
            let mut st = lock(&self.st);
            if st.info.state == s {
                return;
            }
            st.info.state = s.clone();
            if matches!(s, ConnectionState::Closed(_)) {
                st.closed = true;
            }
            st.updates.push(SessionUpdate::Connection(s));
        }
        self.waker.wake();
    }

    fn stats(&self) -> MutexGuard<'_, SharedState> {
        lock(&self.st)
    }
}

/// Sends one pane's input through its link (spec 6.8): the mirror's remote
/// `PaneSource` writes here. Never blocks; input is dropped on a read-only
/// link and while reconnecting (spec 6.11: input disabled).
#[derive(Clone)]
pub struct InputSink {
    shared: Arc<Shared>,
    pane: PaneId,
}

impl std::fmt::Debug for InputSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputSink")
            .field("pane", &self.pane)
            .finish()
    }
}

impl InputSink {
    /// Queues encoded keys, mouse or paste bytes for the pane.
    pub fn send(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            self.shared.cmd(Cmd::Input(self.pane, bytes));
        }
    }
}

/// An attached session: the core's [`SessionLink`] for the GUI, and the
/// in-terminal client's model. Reconnects by itself (spec 6.10, 6.11).
pub struct AttachedSession {
    shared: Arc<Shared>,
    ids: Arc<Mutex<IdMap>>,
}

impl std::fmt::Debug for AttachedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachedSession")
            .field("info", &lock(&self.shared.st).info)
            .finish_non_exhaustive()
    }
}

/// What [`crate::Connection::attach`] hands to the worker.
pub(crate) struct Start {
    pub(crate) chan: Chan,
    pub(crate) wire: Wire,
    pub(crate) server: ServerInfo,
    pub(crate) hello: HelloOptions,
    pub(crate) opts: Options,
    pub(crate) params: AttachParams,
    pub(crate) attached: Attached,
    pub(crate) stray: Vec<Message>,
}

/// The fields of an `Attached` message.
pub(crate) struct Attached {
    session: SessionId,
    client_id: ClientId,
    layout: LayoutDoc,
    panes: Vec<PaneHeader>,
}

/// Waits for `Attached` after an `Attach` or attaching `NewSession`. Other
/// messages are kept for the worker. The layout is validated here; an
/// invalid one fails the attach (spec 6.4: refused whole).
pub(crate) fn await_attached(
    wire: &mut Wire,
    chan: &Chan,
    deadline: Instant,
) -> Result<(Attached, Vec<Message>), ClientError> {
    let mut stray = Vec::new();
    loop {
        let m = match wire.next_message(chan, deadline) {
            Ok(m) => m,
            Err(ClientError::Protocol(e)) => {
                wire.violation(&e);
                return Err(ClientError::Protocol(e));
            }
            Err(e) => {
                wire.kill();
                return Err(e);
            }
        };
        match m {
            Message::Control(ControlMsg::Attached {
                session,
                client_id,
                layout,
                panes,
                resumed: _,
            }) => {
                if let Err(e) = layout.validate(wire.decoder.limits()) {
                    wire.violation(&e);
                    return Err(ClientError::Protocol(e));
                }
                return Ok((
                    Attached {
                        session,
                        client_id,
                        layout,
                        panes,
                    },
                    stray,
                ));
            }
            Message::Control(ControlMsg::Error { code, message, .. }) => {
                wire.close();
                return Err(ClientError::Daemon {
                    code,
                    message: text::sanitize(&message, text::MESSAGE_MAX),
                });
            }
            Message::Control(ControlMsg::Bye { reason }) => {
                wire.kill();
                return Err(ClientError::Transport(
                    hermitty_session_transport::TransportError::Io(std::io::Error::new(
                        std::io::ErrorKind::ConnectionAborted,
                        format!("the daemon closed the connection ({reason:?})"),
                    )),
                ));
            }
            Message::Control(ControlMsg::Pong { .. }) => {}
            m => {
                // Bounded: a daemon that never attaches runs into the
                // deadline; a flood before it is a broken daemon.
                if stray.len() >= 4096 {
                    let e = ProtoError::Malformed("messages before Attached");
                    wire.violation(&e);
                    return Err(ClientError::Protocol(e));
                }
                stray.push(m);
            }
        }
    }
}

impl AttachedSession {
    pub(crate) fn start(s: Start, waker: Arc<dyn Waker>) -> Result<Self, ClientError> {
        let alias = s.opts.dialer.as_ref().and_then(|d| d.alias());
        let host = if s.server.host_label.is_empty() {
            alias.clone().unwrap_or_default()
        } else {
            s.server.host_label.clone()
        };
        let info = SessionInfoView {
            name: text::sanitize(&s.attached.layout.name, text::NAME_MAX),
            host,
            alias,
            role: s.params.role,
            view: s.params.view,
            state: ConnectionState::Connecting,
            tmux: s.attached.layout.name.starts_with("tmux:"),
        };
        let limits = s.wire.decoder.limits().clone();
        let shared = Arc::new(Shared {
            st: Mutex::new(SharedState {
                updates: Vec::new(),
                info,
                stats: LinkStats::default(),
                closed: false,
                channels: 0,
                features: s.server.features,
            }),
            cmds: Mutex::new(VecDeque::new()),
            tx: s.chan.tx.clone(),
            waker,
            next_intent: AtomicU64::new(1),
            next_chan: AtomicU32::new(1),
            max_channels: limits.channels,
        });
        let ids = Arc::new(Mutex::new(IdMap::default()));
        let mut link = Link {
            shared: shared.clone(),
            ids: ids.clone(),
            chan: s.chan,
            wire: Some(s.wire),
            server: s.server,
            hello: s.hello,
            guard: Guard::new(limits.notify_per_min, s.opts.timing.prompt_expiry),
            inflight: Inflight::new(limits.blob_outstanding, limits.blob_bytes),
            opts: s.opts,
            limits,
            session: s.attached.session,
            client_id: s.attached.client_id,
            params: s.params,
            gate: RevisionGate::default(),
            rev: 0,
            size: None,
            panes: BTreeMap::new(),
            input_seq: 0,
            unacked: VecDeque::new(),
            chans: BTreeMap::new(),
            phase: Phase::Live,
            nonce: 0,
            done: false,
            snapshot_strikes: 0,
            screen_mode: false,
        };
        link.attached(s.attached, false)?;
        shared.state(ConnectionState::Connected { screen_mode: false });
        std::thread::Builder::new()
            .name("session-client-link".into())
            .spawn(move || link.run(s.stray))
            .map_err(|e| {
                ClientError::Transport(hermitty_session_transport::TransportError::Io(e))
            })?;
        Ok(Self { shared, ids })
    }

    /// What this link refused or dropped from its daemon.
    #[must_use]
    pub fn stats(&self) -> LinkStats {
        self.shared.stats().stats.clone()
    }

    /// The input sink of a pane of this process (for its mirror's
    /// `PaneSource`); `None` for a pane this session does not have.
    #[must_use]
    pub fn input_sink(&self, pane: CorePaneId) -> Option<InputSink> {
        let w = lock(&self.ids).wire_pane_of(pane)?;
        Some(InputSink {
            shared: self.shared.clone(),
            pane: w,
        })
    }
}

impl Drop for AttachedSession {
    fn drop(&mut self) {
        self.shared.cmd(Cmd::Detach);
    }
}

impl SessionLink for AttachedSession {
    fn info(&self) -> SessionInfoView {
        lock(&self.shared.st).info.clone()
    }

    fn send_intent(&self, i: Intent) -> IntentId {
        let id = self.shared.next_intent.fetch_add(1, Ordering::Relaxed);
        if lock(&self.shared.st).closed {
            self.shared.update(SessionUpdate::IntentResult {
                id: IntentId(id),
                outcome: IntentOutcome::Failed("the session link is closed".into()),
            });
        } else {
            self.shared.cmd(Cmd::Intent(id, i));
        }
        IntentId(id)
    }

    fn take_updates(&self) -> Vec<SessionUpdate> {
        std::mem::take(&mut lock(&self.shared.st).updates)
    }

    fn report_area(&self, cols: u16, rows: u16, cell_px: (u16, u16)) {
        self.shared.cmd(Cmd::Area {
            cols: cols.clamp(1, 4096),
            rows: rows.clamp(1, 4096),
            cell_px,
        });
    }

    fn presence(&self, p: Presence) {
        self.shared.cmd(Cmd::Presence(p));
    }

    fn answer(&self, a: ClientAnswer) {
        self.shared.cmd(Cmd::Answer(a));
    }

    fn set_view(&self, v: ViewMode) {
        self.shared.cmd(Cmd::View(v));
    }

    fn open_channel(&self, plugin: &str, name: &str) -> Result<ChannelId, String> {
        if plugin.is_empty() || name.is_empty() || plugin.len() > 255 || name.len() > text::NAME_MAX
        {
            return Err("invalid plugin or channel name".into());
        }
        {
            let mut st = lock(&self.shared.st);
            if st.closed {
                return Err("the session link is closed".into());
            }
            if st.features & features::PLUGIN_CHANNELS == 0 {
                return Err("the daemon does not offer plugin channels".into());
            }
            if st.channels >= self.shared.max_channels {
                return Err("too many plugin channels".into());
            }
            st.channels += 1;
        }
        let chan = self.shared.next_chan.fetch_add(1, Ordering::Relaxed);
        self.shared.cmd(Cmd::Open {
            chan,
            plugin: plugin.to_owned(),
            name: name.to_owned(),
        });
        Ok(ChannelId(chan))
    }

    fn channel_send(&self, c: ChannelId, bytes: Vec<u8>) {
        self.shared.cmd(Cmd::ChannelSend(c.0, bytes));
    }

    fn detach(&self) {
        self.shared.cmd(Cmd::Detach);
    }
}

// ------------------------------------------------------------------ worker

#[derive(Debug)]
enum Phase {
    Live,
    Reconnecting {
        attempt: u32,
        next_at: Instant,
        lost_at: Instant,
    },
}

/// One mirrored pane.
struct PaneState {
    core: CorePaneId,
    instance: Instance,
    /// Stream position applied; `None` while waiting for a snapshot.
    applied: Option<u64>,
    mirror: Option<Mirror>,
    ack_bytes: u64,
    ack_due: Option<Instant>,
    resyncs: VecDeque<Instant>,
    screen: bool,
}

struct Link {
    shared: Arc<Shared>,
    ids: Arc<Mutex<IdMap>>,
    chan: Chan,
    wire: Option<Wire>,
    server: ServerInfo,
    hello: HelloOptions,
    opts: Options,
    limits: Limits,
    session: SessionId,
    client_id: ClientId,
    params: AttachParams,
    gate: RevisionGate,
    rev: u64,
    size: Option<(u16, u16, SizePolicy)>,
    panes: BTreeMap<PaneId, PaneState>,
    input_seq: u32,
    /// `(input_seq, bytes)` sent and not acknowledged (feature
    /// `INPUT_ACKS`).
    unacked: VecDeque<(u32, u64)>,
    guard: Guard,
    inflight: Inflight,
    /// Plugin channels: opened (true) or waiting for the daemon.
    chans: BTreeMap<u32, bool>,
    phase: Phase,
    nonce: u64,
    done: bool,
    /// Snapshots refused for size since the last accepted one.
    snapshot_strikes: u32,
    screen_mode: bool,
}

impl Link {
    fn run(mut self, stray: Vec<Message>) {
        for m in stray {
            if self.done {
                break;
            }
            self.on_message(m);
        }
        if !self.done {
            self.pump();
        }
        while !self.done {
            let now = Instant::now();
            let deadline = self.next_deadline(now);
            if let Ok(Ev::Net { wid, net }) = self
                .chan
                .rx
                .recv_timeout(deadline.saturating_duration_since(now))
                && self.wire.as_ref().is_some_and(|w| w.wid == wid)
            {
                self.on_net(net);
            }
            self.drain_cmds();
            if !self.done {
                self.timers(Instant::now());
            }
        }
        lock(&self.shared.cmds).clear();
    }

    fn next_deadline(&self, now: Instant) -> Instant {
        let t = &self.opts.timing;
        let mut d = now + Duration::from_secs(1);
        match (&self.phase, &self.wire) {
            (Phase::Live, Some(w)) => {
                d = d
                    .min(w.last_sent + t.ping_after)
                    .min(w.last_recv + t.lost_after);
                for p in self.panes.values() {
                    if let Some(a) = p.ack_due {
                        d = d.min(a);
                    }
                }
            }
            (Phase::Reconnecting { next_at, .. }, _) => d = d.min(*next_at),
            _ => {}
        }
        d.max(now)
    }

    fn stats(&self, f: impl FnOnce(&mut LinkStats)) {
        f(&mut self.shared.stats().stats);
    }

    fn send(&mut self, m: Message) {
        if let Some(w) = &mut self.wire {
            w.send(m);
        }
    }

    fn control(&mut self, c: ControlMsg) {
        self.send(Message::Control(c));
    }

    // -------------------------------------------------------------- input

    fn on_net(&mut self, net: Net) {
        match net {
            Net::Bytes(b) => {
                let Some(w) = &mut self.wire else { return };
                if let Err(e) = w.feed(&b) {
                    self.violation(&e);
                    return;
                }
                self.pump();
            }
            Net::End(e) => {
                let why = crate::wire::end_error(e).to_string();
                self.lost(&why);
            }
        }
    }

    /// Handles every message the decoder holds (also those that arrived
    /// with `Attached`, before the worker took the connection over).
    fn pump(&mut self) {
        loop {
            let Some(w) = &mut self.wire else { return };
            match w.decoder.next() {
                Ok(Some(m)) => self.on_message(m),
                Ok(None) => return,
                Err(e) => self.message_error(&e),
            }
            if self.done || w_gone(&self.wire) {
                return;
            }
        }
    }

    /// A message the decoder refused while the stream stayed in sync (spec
    /// 6.13's actions).
    fn message_error(&mut self, e: &ProtoError) {
        match e {
            // A layout document over a cap (the depth pre-scan): refused,
            // the connection stays.
            ProtoError::Layout(_) => {
                self.stats(|s| {
                    s.layouts_refused += 1;
                    s.note(|| e.to_string());
                });
            }
            ProtoError::TooLarge { limit, .. }
                if *limit == (self.limits.history_bytes + 64) as u64 =>
            {
                self.stats(|s| {
                    s.pages_refused += 1;
                    s.note(|| e.to_string());
                });
            }
            ProtoError::TooLarge { limit, .. }
                if *limit == (self.limits.snapshot_bytes + 64) as u64 =>
            {
                // Refused; the pane's next output then misses its position
                // and asks for a resync. A second refusal closes.
                self.snapshot_strikes += 1;
                self.stats(|s| {
                    s.snapshots_refused += 1;
                    s.note(|| e.to_string());
                });
                if self.snapshot_strikes > 1 {
                    self.violation(e);
                }
            }
            _ => self.violation(e),
        }
    }

    fn violation(&mut self, e: &ProtoError) {
        self.stats(|s| s.note(|| e.to_string()));
        if let Some(w) = &mut self.wire {
            w.violation(e);
        }
        self.close(format!("the daemon broke the protocol: {e}"));
    }

    fn close(&mut self, why: String) {
        self.done = true;
        if let Some(w) = self.wire.take() {
            w.close();
        }
        self.close_channels("the session link closed");
        self.shared.state(ConnectionState::Closed(text::sanitize(
            &why,
            text::MESSAGE_MAX,
        )));
    }

    fn close_channels(&mut self, why: &str) {
        let chans = std::mem::take(&mut self.chans);
        for c in chans.keys() {
            self.shared.update(SessionUpdate::ChannelClosed {
                chan: ChannelId(*c),
                reason: why.into(),
            });
        }
        self.shared.stats().channels = 0;
    }

    #[allow(clippy::too_many_lines)] // one arm per message kind
    fn on_message(&mut self, m: Message) {
        use ControlMsg as C;
        let now = Instant::now();
        match m {
            Message::Control(c) => match c {
                C::Ping { nonce } => self.control(C::Pong { nonce }),
                C::Pong { .. } => {}
                C::LayoutUpdate { doc } => self.layout(doc),
                C::SessionSize { cols, rows, policy } => self.size(cols, rows, policy),
                C::PaneMeta { pane, meta } => {
                    let core = self.core_pane(pane);
                    match (core, meta.validate()) {
                        (Some(pane), Ok(())) => {
                            self.shared.update(SessionUpdate::Meta { pane, meta });
                        }
                        (_, r) => self.stats(|s| {
                            s.meta_refused += 1;
                            if let Err(e) = r {
                                s.note(|| e.to_string());
                            }
                        }),
                    }
                }
                C::TrayPreview { pane, lines } => {
                    if let Some(pane) = self.core_pane(pane) {
                        let lines = lines
                            .iter()
                            .map(|l| text::sanitize(l, text::TITLE_MAX))
                            .collect();
                        self.shared
                            .update(SessionUpdate::TrayPreview { pane, lines });
                    } else {
                        self.stats(|s| s.unknown_dropped += 1);
                    }
                }
                C::IntentResult { id, outcome } => {
                    let outcome = match outcome {
                        IntentOutcome::NeedsConfirm(t) => {
                            IntentOutcome::NeedsConfirm(text::sanitize(&t, text::MESSAGE_MAX))
                        }
                        IntentOutcome::Failed(t) => {
                            IntentOutcome::Failed(text::sanitize(&t, text::MESSAGE_MAX))
                        }
                        o => o,
                    };
                    self.shared.update(SessionUpdate::IntentResult {
                        id: IntentId(id),
                        outcome,
                    });
                }
                C::ClipboardWrite { pane, kind, data } => match self.core_pane(pane) {
                    // The window applies its OSC 52 policy (spec 5.8).
                    Some(pane) => {
                        self.shared
                            .update(SessionUpdate::ClipboardWrite { pane, kind, data })
                    }
                    None => self.stats(|s| s.unknown_dropped += 1),
                },
                C::ClipboardRead { id, pane, kind } => {
                    let Some(core) = self.core_pane(pane) else {
                        self.stats(|s| s.unknown_dropped += 1);
                        self.control(C::ClipboardAnswer { id, data: None });
                        return;
                    };
                    if self.params.role == Role::ReadOnly {
                        // Only a read-write client answers (spec 5.8).
                        self.stats(|s| s.clipboard_read_refused += 1);
                        self.control(C::ClipboardAnswer { id, data: None });
                    } else if self.guard.clipboard_begin(id, now) {
                        // Always prompted (threat model 9 item 7).
                        self.shared.update(SessionUpdate::ClipboardRead {
                            id,
                            pane: core,
                            kind,
                        });
                    } else {
                        self.stats(|s| s.clipboard_read_dropped += 1);
                    }
                }
                C::Notify { mut delivery } => {
                    if self.guard.notify(now) {
                        delivery.title = text::sanitize(&delivery.title, 256);
                        delivery.body = text::sanitize(&delivery.body, 1024);
                        delivery.plugin = delivery.plugin.map(|p| text::sanitize(&p, 255));
                        self.shared.update(SessionUpdate::Notify(delivery));
                    } else {
                        self.stats(|s| s.notify_dropped += 1);
                    }
                }
                C::ConfirmRequest(mut p) => {
                    if self.params.role == Role::ReadOnly || !self.guard.confirm_begin(p.id, now) {
                        self.stats(|s| s.confirm_dropped += 1);
                    } else {
                        p.plugin = text::sanitize(&p.plugin, 255);
                        p.title = text::sanitize(&p.title, 256);
                        p.detail = text::sanitize(&p.detail, text::MESSAGE_MAX);
                        p.accept = text::sanitize(&p.accept, text::NAME_MAX);
                        self.shared.update(SessionUpdate::Confirm(p));
                    }
                }
                C::EventNotice { json } => self.shared.update(SessionUpdate::Event(json)),
                C::Bye { reason } => self.bye(reason),
                C::Error {
                    code,
                    message,
                    about,
                } => self.error(code, &message, about),
                // Replies nobody here asked for, and requests a daemon never
                // sends, break the protocol.
                C::ClientHello { .. }
                | C::ServerHello { .. }
                | C::Refused { .. }
                | C::Attached { .. }
                | C::Done
                | C::SessionList { .. }
                | C::Created { .. }
                | C::Profiles { .. }
                | C::HookReply { .. }
                | C::IdentityKey { .. }
                | C::RelayStatusReply(_)
                | C::LogVerdict(_)
                | C::WatchGranted(_) => {
                    self.violation(&ProtoError::Malformed("a reply nobody asked for"));
                }
                _ => self.violation(&ProtoError::Malformed("a client request from the daemon")),
            },
            Message::Stream(s) => self.stream(s, now),
            Message::Bulk(b) => self.bulk(b),
            Message::Plugin(p) => self.plugin(p),
            Message::Input(_) => {
                self.violation(&ProtoError::Malformed("input from the daemon"));
            }
        }
    }

    fn core_pane(&self, p: PaneId) -> Option<CorePaneId> {
        lock(&self.ids).known_pane(p)
    }

    fn size(&mut self, cols: u16, rows: u16, policy: SizePolicy) {
        if self.size == Some((cols, rows, policy)) {
            return;
        }
        self.size = Some((cols, rows, policy));
        self.shared
            .update(SessionUpdate::Size { cols, rows, policy });
    }

    /// A layout document: validated (spec 6.13), used only when newer than
    /// the last one of this daemon epoch (`RevisionGate`), refused whole
    /// when invalid.
    fn layout(&mut self, doc: LayoutDoc) {
        if let Err(e) = self.take_layout(doc) {
            self.stats(|s| {
                s.layouts_refused += 1;
                s.note(|| e.to_string());
            });
        }
    }

    fn take_layout(&mut self, doc: LayoutDoc) -> Result<(), ProtoError> {
        doc.validate(&self.limits)?;
        let epoch = self.server.daemon_epoch;
        if let Some((e, r)) = self.gate.last()
            && e == epoch
            && doc.rev <= r
        {
            self.stats(|s| s.layouts_stale += 1);
            return Ok(());
        }
        let (layout, facts) = {
            let mut ids = lock(&self.ids);
            let layout = SessionLayout::from_doc(&doc, &mut *ids).map_err(|e| match e {
                LayoutError::Invalid(p) => p,
                LayoutError::Unimplemented => ProtoError::Unsupported("layout documents"),
            })?;
            let facts: Vec<_> = doc
                .panes
                .iter()
                .map(|f| (ids.known_pane(f.pane), f.clone()))
                .filter_map(|(p, f)| p.map(|p| (p, f)))
                .collect();
            (layout, facts)
        };
        self.gate.accept(epoch, doc.rev);
        self.rev = doc.rev;
        // Panes no longer in the session stop being mirrored.
        let present: std::collections::BTreeSet<PaneId> =
            doc.panes.iter().map(|f| f.pane).collect();
        self.panes.retain(|p, _| present.contains(p));
        {
            let mut st = self.shared.stats();
            st.info.name = text::sanitize(&doc.name, text::NAME_MAX);
            st.info.tmux = doc.name.starts_with("tmux:");
        }
        self.shared
            .update(SessionUpdate::Layout(Box::new(LayoutView {
                layout,
                rev: doc.rev,
                facts,
                daemon_now_ms: doc.daemon_now_ms,
                received: Instant::now(),
            })));
        self.size(doc.cols, doc.rows, doc.policy);
        Ok(())
    }

    /// An `Attached` (first attach or reattach).
    fn attached(&mut self, a: Attached, resumed_link: bool) -> Result<(), ClientError> {
        self.session = a.session;
        self.client_id = a.client_id;
        if let Err(e) = self.take_layout(a.layout) {
            if let Some(w) = &mut self.wire {
                w.violation(&e);
            }
            return Err(ClientError::Protocol(e));
        }
        for h in a.panes {
            let Some(core) = self.core_pane(h.pane) else {
                continue;
            };
            let keep = resumed_link
                && self
                    .panes
                    .get(&h.pane)
                    .is_some_and(|p| p.instance == h.instance);
            if !keep {
                self.panes.insert(
                    h.pane,
                    PaneState {
                        core,
                        instance: h.instance,
                        applied: None,
                        mirror: None,
                        ack_bytes: 0,
                        ack_due: None,
                        resyncs: VecDeque::new(),
                        screen: false,
                    },
                );
            }
        }
        Ok(())
    }

    fn bye(&mut self, reason: ByeReason) {
        match reason {
            ByeReason::Upgrade | ByeReason::Timeout => {
                self.lost(&format!("the daemon closed the connection ({reason:?})"));
            }
            ByeReason::Detach => self.close("detached".into()),
            ByeReason::Kicked => self.close("detached by another client".into()),
            ByeReason::SessionEnded => self.close("the session ended".into()),
            ByeReason::ServerExit => self.close("the session daemon exited".into()),
        }
    }

    fn error(
        &mut self,
        code: ErrorCode,
        message: &str,
        about: hermitty_session_proto::msg::ErrorAbout,
    ) {
        use hermitty_session_proto::msg::ErrorAbout as A;
        let message = text::sanitize(message, text::MESSAGE_MAX);
        match (code, about) {
            (ErrorCode::Protocol, _) => {
                self.close(format!("the daemon reported a protocol error: {message}"));
            }
            (_, A::Channel(c)) => {
                if self.chans.remove(&c).is_some() {
                    {
                        let mut st = self.shared.stats();
                        st.channels = st.channels.saturating_sub(1);
                    }
                    self.shared.update(SessionUpdate::ChannelClosed {
                        chan: ChannelId(c),
                        reason: message,
                    });
                }
            }
            (_, A::Session(s)) if s == self.session && code == ErrorCode::NotFound => {
                self.close("the session ended".into());
            }
            _ => self.stats(|s| s.note(|| format!("{code:?}: {message}"))),
        }
    }

    // ------------------------------------------------------------- streams

    fn stream(&mut self, s: StreamMsg, now: Instant) {
        match s {
            StreamMsg::Snapshot {
                pane,
                instance,
                seq,
                mode,
                input_ack,
                container,
            } => {
                self.input_ack(input_ack);
                let Some(core) = self.core_pane(pane) else {
                    self.stats(|s| s.unknown_dropped += 1);
                    return;
                };
                let decoded = match snapshot::decode(&container, &self.limits) {
                    Ok(d) => d,
                    Err(e) => {
                        // Refused; resync once, then close (spec 6.13).
                        self.snapshot_strikes += 1;
                        self.stats(|s| {
                            s.snapshots_refused += 1;
                            s.note(|| e.to_string());
                        });
                        if self.snapshot_strikes > 1 {
                            self.violation(&e);
                        } else {
                            self.resync(pane, now);
                        }
                        return;
                    }
                };
                self.snapshot_strikes = 0;
                let screen = mode == SnapshotMode::Screens;
                let engine = self.opts.engine.clone();
                let st = self.panes.entry(pane).or_insert_with(|| PaneState {
                    core,
                    instance,
                    applied: None,
                    mirror: None,
                    ack_bytes: 0,
                    ack_due: None,
                    resyncs: VecDeque::new(),
                    screen,
                });
                let fresh = st.instance != instance || st.mirror.is_none();
                st.instance = instance;
                st.applied = Some(seq);
                st.ack_bytes = 0;
                st.ack_due = None;
                st.screen = screen;
                let r = match (&mut st.mirror, fresh) {
                    (Some(m), false) => m.apply_snapshot(decoded),
                    _ => Mirror::new(decoded, engine).map(|m| {
                        st.mirror = Some(m);
                    }),
                };
                let made = fresh && st.mirror.is_some();
                match r {
                    Ok(()) => {}
                    // WP-MIRROR's stub: the pane is followed without an
                    // engine until the mirror exists.
                    Err(MirrorError::Unsupported) => st.mirror = None,
                    Err(MirrorError::Protocol(e)) => {
                        st.mirror = None;
                        self.violation(&e);
                        return;
                    }
                    Err(_) => {
                        st.mirror = None;
                        self.resync(pane, now);
                    }
                }
                if made {
                    self.pane_added(pane);
                }
                self.update_screen_mode();
            }
            StreamMsg::Output {
                pane,
                instance,
                seq,
                input_ack,
                records,
            } => {
                self.input_ack(input_ack);
                // Records are checked whatever the mirror does: an unknown
                // tag or a bad length closes (spec 6.13).
                if let Err(e) = check_records(&records) {
                    self.violation(&e);
                    return;
                }
                let Some(st) = self.panes.get_mut(&pane) else {
                    self.stats(|s| s.unknown_dropped += 1);
                    return;
                };
                if st.instance != instance {
                    // A previous incarnation's tail: ignored.
                    return;
                }
                let Some(applied) = st.applied else {
                    return; // waiting for a snapshot
                };
                if applied != seq {
                    st.applied = None;
                    st.mirror = None;
                    self.resync(pane, now);
                    return;
                }
                let n = records.len() as u64;
                let r = st.mirror.as_mut().map(|m| m.apply_records(seq, &records));
                match r {
                    None | Some(Ok(_) | Err(MirrorError::Unsupported)) => {}
                    Some(Err(MirrorError::Protocol(e))) => {
                        self.violation(&e);
                        return;
                    }
                    Some(Err(_)) => {
                        // Diverged (digest mismatch) or out of order: a
                        // fresh snapshot (spec 6.6).
                        if let Some(st) = self.panes.get_mut(&pane) {
                            st.applied = None;
                        }
                        self.resync(pane, now);
                        return;
                    }
                }
                let Some(st) = self.panes.get_mut(&pane) else {
                    return;
                };
                st.applied = Some(seq + n);
                st.ack_bytes += n;
                if st.ack_bytes >= ACK_BYTES {
                    self.ack(pane);
                } else if st.ack_due.is_none() {
                    st.ack_due = Some(now + self.opts.timing.ack_delay);
                }
            }
            StreamMsg::PaneGone { pane, reason } => {
                if let Some(st) = self.panes.remove(&pane) {
                    self.shared.update(SessionUpdate::PaneGone {
                        pane: st.core,
                        reason,
                    });
                } else if let Some(core) = self.core_pane(pane) {
                    self.shared
                        .update(SessionUpdate::PaneGone { pane: core, reason });
                } else {
                    self.stats(|s| s.unknown_dropped += 1);
                }
            }
        }
    }

    fn pane_added(&mut self, pane: PaneId) {
        let input = InputSink {
            shared: self.shared.clone(),
            pane,
        };
        let waker = self.shared.waker.clone();
        let Some(st) = self.panes.get_mut(&pane) else {
            return;
        };
        let core = st.core;
        if let Some(m) = &mut st.mirror
            && let Some(handle) = mirror_glue::take_pane(m, input, waker)
        {
            self.shared
                .update(SessionUpdate::PaneAdded { pane: core, handle });
        }
    }

    fn update_screen_mode(&mut self) {
        let screen = self.panes.values().any(|p| p.screen);
        if screen != self.screen_mode {
            self.screen_mode = screen;
            self.shared.state(ConnectionState::Connected {
                screen_mode: screen,
            });
        }
    }

    fn ack(&mut self, pane: PaneId) {
        let Some(st) = self.panes.get_mut(&pane) else {
            return;
        };
        let (Some(seq), instance) = (st.applied, st.instance) else {
            return;
        };
        st.ack_bytes = 0;
        st.ack_due = None;
        self.control(ControlMsg::Ack {
            pane,
            instance,
            seq,
        });
    }

    /// `ResyncRequest`, at most `resync_per_s` per pane (spec 6.13).
    fn resync(&mut self, pane: PaneId, now: Instant) {
        let per_s = self.limits.resync_per_s as usize;
        let Some(st) = self.panes.get_mut(&pane) else {
            self.control(ControlMsg::ResyncRequest { pane });
            return;
        };
        st.applied = None;
        while st
            .resyncs
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(1))
        {
            st.resyncs.pop_front();
        }
        if st.resyncs.len() >= per_s {
            return;
        }
        st.resyncs.push_back(now);
        self.control(ControlMsg::ResyncRequest { pane });
    }

    fn input_ack(&mut self, ack: u32) {
        if self.server.features & features::INPUT_ACKS == 0 {
            return;
        }
        // Sequence numbers wrap; an entry is acknowledged when it is at most
        // `ack` in wrapping order.
        while self
            .unacked
            .front()
            .is_some_and(|(s, _)| ack.wrapping_sub(*s) < (1 << 31))
        {
            self.unacked.pop_front();
        }
    }

    fn unacked_bytes(&self) -> u64 {
        self.unacked.iter().map(|(_, n)| n).sum()
    }

    fn bulk(&mut self, b: BulkMsg) {
        match b {
            BulkMsg::HistoryPage {
                pane,
                stale,
                container,
                ..
            } => {
                if stale {
                    return;
                }
                let page = match snapshot::decode_page(&container, &self.limits) {
                    Ok(p) => p,
                    Err(e) => {
                        self.stats(|s| {
                            s.pages_refused += 1;
                            s.note(|| e.to_string());
                        });
                        return;
                    }
                };
                if let Some(m) = self.panes.get_mut(&pane).and_then(|p| p.mirror.as_mut())
                    && m.page(&page).is_err()
                {
                    self.stats(|s| s.pages_refused += 1);
                }
            }
            BulkMsg::BlobChunk {
                hash,
                offset,
                total,
                bytes,
            } => match self.inflight.chunk(hash, offset, total, &bytes) {
                Chunk::More | Chunk::Ignored => {}
                Chunk::Refused => self.stats(|s| s.blobs_refused += 1),
                Chunk::Done(data) => {
                    let data: Arc<[u8]> = data.into();
                    if self.opts.blobs.put(&hash, data.clone()) {
                        for p in self.panes.values_mut() {
                            if let Some(m) = &mut p.mirror {
                                m.provide_blob(&hash, data.to_vec());
                            }
                        }
                    } else {
                        self.stats(|s| s.blobs_refused += 1);
                    }
                }
            },
        }
    }

    fn plugin(&mut self, p: PluginMsg) {
        match p {
            PluginMsg::ChannelOpened { chan } => match self.chans.get_mut(&chan) {
                Some(open @ false) => {
                    *open = true;
                    self.shared
                        .update(SessionUpdate::ChannelOpened(ChannelId(chan)));
                }
                _ => self.stats(|s| s.unknown_dropped += 1),
            },
            PluginMsg::ChannelRefused { chan, message } => {
                if self.chans.remove(&chan).is_some() {
                    {
                        let mut st = self.shared.stats();
                        st.channels = st.channels.saturating_sub(1);
                    }
                    self.shared.update(SessionUpdate::ChannelClosed {
                        chan: ChannelId(chan),
                        reason: text::sanitize(&message, text::MESSAGE_MAX),
                    });
                } else {
                    self.stats(|s| s.unknown_dropped += 1);
                }
            }
            PluginMsg::ChannelData { chan, bytes } => {
                if self.chans.get(&chan) == Some(&true) {
                    self.shared.update(SessionUpdate::ChannelData {
                        chan: ChannelId(chan),
                        bytes,
                    });
                } else {
                    self.stats(|s| s.unknown_dropped += 1);
                }
            }
            PluginMsg::ChannelClose { chan, reason } => {
                if self.chans.remove(&chan).is_some() {
                    {
                        let mut st = self.shared.stats();
                        st.channels = st.channels.saturating_sub(1);
                    }
                    let reason = match reason {
                        ChannelCloseReason::Normal => "closed",
                        ChannelCloseReason::PluginGone => "the plugin stopped",
                        ChannelCloseReason::Limit => "a channel limit was exceeded",
                        ChannelCloseReason::Detached => "detached",
                    };
                    self.shared.update(SessionUpdate::ChannelClosed {
                        chan: ChannelId(chan),
                        reason: reason.into(),
                    });
                } else {
                    self.stats(|s| s.unknown_dropped += 1);
                }
            }
            PluginMsg::ChannelOpen { .. } => {
                self.violation(&ProtoError::Malformed("a channel opened by the daemon"));
            }
        }
    }

    // ------------------------------------------------------------ commands

    fn drain_cmds(&mut self) {
        loop {
            let c = lock(&self.shared.cmds).pop_front();
            let Some(c) = c else { return };
            if self.done {
                continue;
            }
            self.command(c);
        }
    }

    fn live(&self) -> bool {
        matches!(self.phase, Phase::Live) && self.wire.is_some()
    }

    #[allow(clippy::too_many_lines)] // one arm per command
    fn command(&mut self, c: Cmd) {
        match c {
            Cmd::Intent(id, i) => {
                let outcome = if self.params.role == Role::ReadOnly {
                    Some(IntentOutcome::Forbidden)
                } else if !self.live() {
                    Some(IntentOutcome::Failed(
                        "the connection is being restored".into(),
                    ))
                } else {
                    let mapped = lock(&self.ids).intent_to_wire(&i);
                    match mapped {
                        Some(i) => {
                            let m = Message::Control(ControlMsg::Intent {
                                id,
                                rev: self.rev,
                                intent: i,
                            });
                            match hermitty_session_proto::check_message(&m, &self.limits) {
                                Ok(()) => {
                                    self.send(m);
                                    None
                                }
                                Err(e) => Some(IntentOutcome::Failed(e.to_string())),
                            }
                        }
                        None => Some(IntentOutcome::Stale),
                    }
                };
                if let Some(outcome) = outcome {
                    self.shared.update(SessionUpdate::IntentResult {
                        id: IntentId(id),
                        outcome,
                    });
                }
            }
            Cmd::Area {
                cols,
                rows,
                cell_px,
            } => {
                self.params.area = hermitty_session_proto::msg::Area { cols, rows };
                self.params.cell_px = cell_px;
                if self.live() {
                    self.control(ControlMsg::ClientArea {
                        cols,
                        rows,
                        cell_px,
                    });
                }
            }
            Cmd::Presence(p) => {
                let visible = {
                    let ids = lock(&self.ids);
                    p.visible_panes
                        .iter()
                        .filter_map(|v| ids.wire_pane_of(*v))
                        .take(self.limits.layout_panes)
                        .collect()
                };
                let w = WirePresence {
                    focused: p.focused,
                    idle_ms: p.idle_ms,
                    visible_panes: visible,
                    tray_expanded: p.tray_expanded,
                };
                if w != self.params.presence {
                    self.params.presence = w.clone();
                    if self.live() {
                        self.control(ControlMsg::Presence(w));
                    }
                }
            }
            Cmd::Answer(ClientAnswer::Clipboard { id, data }) => {
                if self.live() && self.guard.clipboard_end(id) {
                    let data = data.filter(|d| d.len() <= self.limits.clipboard_bytes);
                    self.control(ControlMsg::ClipboardAnswer { id, data });
                } else {
                    self.stats(|s| s.unknown_dropped += 1);
                }
            }
            Cmd::Answer(ClientAnswer::Confirm { id, choice }) => {
                if self.live() && self.guard.confirm_end(id) {
                    self.control(ControlMsg::ConfirmAnswer { id, choice });
                } else {
                    self.stats(|s| s.unknown_dropped += 1);
                }
            }
            Cmd::View(v) => {
                if self.server.features & features::INDEPENDENT_VIEW == 0 {
                    return;
                }
                self.params.view = v;
                self.shared.stats().info.view = v;
                if self.live() {
                    self.control(ControlMsg::ViewMode(v));
                }
            }
            Cmd::Open { chan, plugin, name } => {
                if self.live() {
                    self.chans.insert(chan, false);
                    self.send(Message::Plugin(PluginMsg::ChannelOpen {
                        chan,
                        plugin,
                        name,
                    }));
                } else {
                    {
                        let mut st = self.shared.stats();
                        st.channels = st.channels.saturating_sub(1);
                    }
                    self.shared.update(SessionUpdate::ChannelClosed {
                        chan: ChannelId(chan),
                        reason: "not connected".into(),
                    });
                }
            }
            Cmd::ChannelSend(chan, bytes) => {
                if self.live()
                    && self.chans.get(&chan) == Some(&true)
                    && bytes.len() <= self.limits.channel_message_bytes
                {
                    self.send(Message::Plugin(PluginMsg::ChannelData { chan, bytes }));
                } else {
                    self.stats(|s| s.unknown_dropped += 1);
                }
            }
            Cmd::Input(pane, bytes) => {
                if self.params.role == Role::ReadOnly || !self.live() {
                    self.stats(|s| s.input_dropped += 1);
                    return;
                }
                for chunk in bytes.chunks(self.limits.input_bytes) {
                    self.input_seq = self.input_seq.wrapping_add(1);
                    if self.server.features & features::INPUT_ACKS != 0 {
                        self.unacked.push_back((self.input_seq, chunk.len() as u64));
                    }
                    self.send(Message::Input(InputMsg::Input {
                        pane,
                        input_seq: self.input_seq,
                        bytes: chunk.to_vec(),
                    }));
                }
            }
            Cmd::Detach => {
                if let Some(w) = &mut self.wire {
                    w.control(ControlMsg::Detach);
                }
                self.close("detached".into());
            }
        }
    }

    // -------------------------------------------------------------- timers

    fn timers(&mut self, now: Instant) {
        match self.phase {
            Phase::Live => {
                let t = self.opts.timing.clone();
                let Some(w) = &mut self.wire else { return };
                if now.duration_since(w.last_recv) >= t.lost_after {
                    self.lost(&format!("no frames for {} s", t.lost_after.as_secs_f32()));
                    return;
                }
                if now.duration_since(w.last_sent) >= t.ping_after {
                    self.nonce = self.nonce.wrapping_add(1);
                    w.control(ControlMsg::Ping { nonce: self.nonce });
                }
                let due: Vec<PaneId> = self
                    .panes
                    .iter()
                    .filter(|(_, p)| p.ack_due.is_some_and(|d| d <= now))
                    .map(|(k, _)| *k)
                    .collect();
                for p in due {
                    self.ack(p);
                }
            }
            Phase::Reconnecting { next_at, .. } => {
                if now >= next_at {
                    self.reconnect();
                }
            }
        }
    }

    fn transport_name(&self) -> &'static str {
        match self.wire.as_ref().map(|w| w.peer.kind) {
            Some(PeerKind::Ssh) => "ssh",
            Some(PeerKind::Tls) => "tls",
            Some(PeerKind::Broker) => "broker",
            Some(PeerKind::Local) | None => "local",
        }
    }

    /// The transport was lost (spec 6.11): `transport.lost`, input
    /// disabled, reconnect with backoff.
    fn lost(&mut self, why: &str) {
        if !matches!(self.phase, Phase::Live) {
            return;
        }
        let transport = self.transport_name();
        if let Some(mut w) = self.wire.take() {
            w.kill();
        }
        self.inflight.clear();
        self.guard.reset_prompts();
        self.close_channels("the connection was lost");
        for p in self.panes.values_mut() {
            p.ack_due = None;
            p.ack_bytes = 0;
        }
        if let Some(e) = &self.opts.events {
            let alias = self.opts.dialer.as_ref().and_then(|d| d.alias());
            e.lost(transport, alias.as_deref());
        }
        if self.opts.dialer.is_none() {
            self.close(format!("the connection was lost: {why}"));
            return;
        }
        let now = Instant::now();
        self.phase = Phase::Reconnecting {
            attempt: 0,
            next_at: now + self.opts.timing.backoff_first,
            lost_at: now,
        };
        self.announce_reconnect(self.opts.timing.backoff_first);
    }

    fn announce_reconnect(&self, delay: Duration) {
        self.shared.state(ConnectionState::Reconnecting {
            next_attempt_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            unacked_input: self.unacked_bytes(),
        });
    }

    fn retry_later(&mut self) {
        let Phase::Reconnecting {
            attempt, lost_at, ..
        } = self.phase
        else {
            return;
        };
        let attempt = attempt.saturating_add(1);
        let t = &self.opts.timing;
        let delay = t
            .backoff_first
            .saturating_mul(1u32 << attempt.min(16))
            .min(t.backoff_max);
        self.phase = Phase::Reconnecting {
            attempt,
            next_at: Instant::now() + delay,
            lost_at,
        };
        self.announce_reconnect(delay);
    }

    /// One reconnect attempt: dial, hello with `resume`, `Attach` with the
    /// `Resume` of spec 6.10.
    fn reconnect(&mut self) {
        let Phase::Reconnecting { lost_at, .. } = self.phase else {
            return;
        };
        let Some(d) = self.opts.dialer.clone() else {
            self.close("the connection was lost".into());
            return;
        };
        let t = match d.dial() {
            Ok(t) => t,
            Err(hermitty_session_transport::TransportError::BadAlias(b)) => {
                self.close(format!("invalid SSH alias: {b:?}"));
                return;
            }
            Err(_) => {
                self.retry_later();
                return;
            }
        };
        let mut wire = match Wire::start(t, &mut self.chan) {
            Ok(w) => w,
            Err(_) => {
                self.retry_later();
                return;
            }
        };
        let mut hello = self.hello.clone();
        hello.resume = true;
        let server = match wire.handshake(&self.chan, &hello, self.opts.timing.hello) {
            Ok(s) => s,
            Err(ClientError::Protocol(e)) => {
                self.violation_on(&mut wire, &e);
                return;
            }
            Err(ClientError::Refused(m))
                if matches!(
                    wire.refused,
                    Some(
                        RefuseReason::Version | RefuseReason::SavedState | RefuseReason::Forbidden
                    )
                ) =>
            {
                self.close(format!("the daemon refused: {m}"));
                return;
            }
            Err(_) => {
                self.retry_later();
                return;
            }
        };
        let same_epoch = server.daemon_epoch == self.server.daemon_epoch;
        let resume = if same_epoch {
            let panes: Vec<ResumePane> = self
                .panes
                .iter()
                .filter_map(|(p, st)| {
                    let m = st.mirror.as_ref()?;
                    Some(ResumePane {
                        pane: *p,
                        instance: st.instance,
                        applied_seq: st.applied?,
                        digest: mirror_glue::digest(m)?,
                    })
                })
                .take(self.limits.layout_panes)
                .collect();
            Some(Resume {
                daemon_epoch: self.server.daemon_epoch,
                client: self.client_id,
                panes,
                input_seq: self.input_seq,
            })
        } else {
            None
        };
        let mut params = self.params.clone();
        params.resume = resume;
        wire.control(ControlMsg::Attach {
            target: crate::reattach_target(self.session),
            params,
        });
        let deadline = Instant::now() + self.opts.timing.request;
        let (attached, stray) = match await_attached(&mut wire, &self.chan, deadline) {
            Ok(a) => a,
            Err(ClientError::Protocol(e)) => {
                self.close(format!("the daemon broke the protocol: {e}"));
                return;
            }
            Err(ClientError::Daemon {
                code: ErrorCode::NotFound,
                ..
            }) => {
                self.close("the session ended".into());
                return;
            }
            Err(ClientError::Daemon { message, .. }) => {
                self.close(format!("the daemon refused to reattach: {message}"));
                return;
            }
            Err(_) => {
                self.retry_later();
                return;
            }
        };
        if !same_epoch {
            // A new daemon life: every id is new (spec 3.4).
            let gone: Vec<CorePaneId> = self.panes.values().map(|p| p.core).collect();
            self.panes.clear();
            lock(&self.ids).clear();
            for pane in gone {
                self.shared.update(SessionUpdate::PaneGone {
                    pane,
                    reason: hermitty_session_proto::msg::GoneReason::Closed,
                });
            }
            self.unacked.clear();
        }
        self.server = server;
        self.shared.stats().features = self.server.features;
        self.wire = Some(wire);
        self.phase = Phase::Live;
        self.snapshot_strikes = 0;
        if let Err(e) = self.attached(attached, true) {
            self.close(format!("the daemon broke the protocol: {e}"));
            return;
        }
        self.screen_mode = false;
        self.shared
            .state(ConnectionState::Connected { screen_mode: false });
        if let Some(e) = &self.opts.events {
            e.restored(u64::try_from(lost_at.elapsed().as_millis()).unwrap_or(u64::MAX));
        }
        for m in stray {
            if self.done {
                break;
            }
            self.on_message(m);
        }
        if !self.done {
            self.pump();
        }
    }

    fn violation_on(&mut self, wire: &mut Wire, e: &ProtoError) {
        wire.violation(e);
        self.close(format!("the daemon broke the protocol: {e}"));
    }
}

fn w_gone(w: &Option<Wire>) -> bool {
    w.as_ref().is_none_or(|w| w.ended)
}

/// Checks a record stream (spec 6.5, 6.13): known tags, `Data` of 1 to
/// 65 536 bytes, `Resized` within vt-core's grid limits.
fn check_records(b: &[u8]) -> Result<(), ProtoError> {
    use hermitty_vt_core::config::{MAX_COLS, MAX_ROWS};
    for r in RecordReader::new(b) {
        if let (_, Record::Resized { cols, rows, .. }) = r?
            && (!(1..=MAX_COLS).contains(&cols) || !(1..=MAX_ROWS).contains(&rows))
        {
            return Err(ProtoError::Record("resize outside the engine's limits"));
        }
    }
    Ok(())
}
