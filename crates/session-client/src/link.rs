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
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use crabitty_core::layout::{PaneId as CorePaneId, TabId as CoreTabId};
use crabitty_core::session::controls::{
    KICK_CLOSED, KICK_LOST, KICK_NO_CONTROL, KICK_RECONNECTING, KICK_TOO_MANY,
};
use crabitty_core::session::{
    BrokenTab, CallRefused, ChannelCloseCause, ChannelId, ClientAnswer, ConnectionState,
    ControlMember, IntentId, KickOutcome, LayoutView, Presence, RosterMember, SessionInfoView,
    SessionLink, SessionUpdate, StatsSpec, ViewMode,
};
use crabitty_core::session_layout::{LayoutError, RevisionGate, SessionLayout};
use crabitty_core::window_registry::recorder::DEBOUNCE;
use crabitty_core::window_registry::{FolderProbe, SessionStamp};
use crabitty_core::{Pane, PaneSource, Waker};
use crabitty_session_proto::control::{CONTROLS_MAX, LABEL_MAX, TOKEN_NAME_MAX};
use crabitty_session_proto::ids::Instance as WireInstance;
use crabitty_session_proto::ids::{ClientId, Instance, PaneId, SessionId};
use crabitty_session_proto::intent::{Intent, IntentOutcome, SizePolicy};
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::move_in::{MoveInto, MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::{
    AttachParams, BulkMsg, ByeReason, ChannelCloseReason, ControlMsg, ErrorCode, InputMsg,
    PaneHeader, PluginMsg, Presence as WirePresence, RefuseReason, Resume, ResumePane, Role,
    SnapshotMode, StreamMsg, SubscribeMode,
};
use crabitty_session_proto::records::{Record, RecordReader};
use crabitty_session_proto::sharing::{ROSTER_ENTRIES_MAX, ROSTER_LABEL_MAX};
use crabitty_session_proto::{Limits, Message, ProtoError, features, text};
use crabitty_session_transport::PeerKind;
use crabitty_vt_core::config::EngineRole;

use crate::blobs::BlobFetcher;
use crate::guard::{Guard, LinkStats};
use crate::ids::IdMap;
use crate::mirror::{GateVerdict, MirrorError, MirrorRequest, MirrorSetup, SnapshotGate};
use crate::wire::{Chan, Ev, Net, ServerInfo, Wire};
use crate::{ClientError, HelloOptions, Mirror, Options};

/// `ListSessions` requests of the window waiting for their reply; more are
/// answered locally with an empty list (our choice).
const MAX_PENDING_LISTS: u32 = 4;

/// `ControlKick` requests waiting for their answer; more are answered
/// locally as failed (our choice).
const MAX_PENDING_KICKS: usize = 8;

/// `BreakTab` requests waiting for their answer; more are answered locally
/// as failed (our choice).
const MAX_PENDING_BREAKS: usize = 4;

/// How long a read of a pane's folder waits for the service's answer
/// ([`SessionLink::folder_probe`] of [`AttachedSession`]). A local service
/// answers in a round trip on its socket; a read that runs out answers
/// with what was known.
pub const FOLDERS_WAIT: Duration = Duration::from_millis(300);

/// `MoveIn` and `BreakPane` requests waiting for their answer; more are
/// answered locally as refused (our choice).
const MAX_PENDING_MOVES: usize = 4;

/// Why a move or a break was not sent: the connection is being restored.
const MOVE_RECONNECTING: &str =
    "The connection to the session daemon is being restored. Try again in a moment.";
/// Why a move or a break got no answer: the connection was lost after it
/// was sent.
const MOVE_LOST: &str = "The connection to the session daemon was lost before it answered, so \
                         the move may or may not have been made.";
/// Why a move or a break got no answer: the link closed after it was
/// sent, or before it could be sent.
const MOVE_CLOSED: &str = "The session link closed before the daemon answered.";
/// Why a move or a break was not sent: too many wait for their answer.
const MOVE_TOO_MANY: &str =
    "Too many moves are waiting for the session daemon. Try again in a moment.";
/// Why a break was not sent: the pane is not in the session.
const MOVE_NO_PANE: &str = "The pane is not in this session.";
/// Why a move was not sent: the pane to put it beside is not in the
/// session.
const MOVE_NO_BESIDE: &str = "The pane to put it beside is not in this session.";
/// Why a move or a break was not sent after a reconnect to a daemon
/// without the feature.
const MOVE_OLDER: &str =
    "The session daemon is older and cannot move tabs or panes between sessions.";

/// Why a `BreakTab` was not sent: the connection is being restored.
const BREAK_RECONNECTING: &str = "the connection to the session daemon is being restored";
/// Why a `BreakTab` got no answer: the connection was lost.
const BREAK_LOST: &str = "the connection to the session daemon was lost";
/// Why a `BreakTab` got no answer: the link closed.
const BREAK_CLOSED: &str = "the session link closed";

/// A request with one answer sent on the attached connection, in the
/// order sent: the daemon answers control-only requests in order, so a
/// `Done` or an `Error` about the request belongs to the oldest one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    /// `ListSessions`.
    List,
    /// `ControlKick` of this control attachment.
    Kick(u64),
    /// `BreakTab` of this tab (this process's id).
    Break(CoreTabId),
    /// `TreeRequest2` for the folders of this session's panes.
    Folders,
    /// `ListSessions` for this session's id and time of making.
    Made,
    /// `MoveIn` or `BreakPane` with this call number (answered `MovedIn`
    /// with it, or `Error` in order).
    Move(u32),
}

/// What the window asked for.
#[derive(Debug)]
enum Cmd {
    Intent(u64, Intent),
    IntentSsh(u64, Intent, crabitty_session_proto::remote::RemoteSpawn),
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
    ChannelClose(u32),
    Input(PaneId, Vec<u8>),
    History {
        pane: CorePaneId,
        view_top: u64,
    },
    Focus {
        tab: CoreTabId,
        pane: CorePaneId,
    },
    List,
    Kick(u64),
    BreakTab(CoreTabId, Option<String>),
    MoveIn {
        call: u32,
        into: MoveInto,
        what: MoveWhat,
        select: bool,
        confirmed: bool,
    },
    BreakPane {
        call: u32,
        pane: CorePaneId,
        name: Option<String>,
        free_name: bool,
    },
    Place {
        window: u64,
        raise: bool,
    },
    Stats(Option<StatsSpec>),
    Folders,
    Made,
    Detach,
    WatchConfig,
}

#[derive(Debug)]
struct SharedState {
    updates: Vec<SessionUpdate>,
    info: SessionInfoView,
    stats: LinkStats,
    closed: bool,
    channels: usize,
    features: u64,
    /// Why a reconnect's hello was refused, when that closed the link.
    refused: Option<RefuseReason>,
    /// What the current connection's hello said of this client: its
    /// admin flag and role ceiling (a daemon may lower them between
    /// connections, supporter-services spec 7.3).
    server_role: (bool, Role),
    /// The other account whose session this is (the dialer's
    /// `guest_of`); fixed for the link's life, reconnects included.
    guest_of: Option<String>,
    /// The first connection was to a service on this machine's own local
    /// socket ([`PeerKind::Local`]); its dialer reconnects the same way.
    local: bool,
    /// The attached session's id and time of making, once the service's
    /// list said them ([`SessionLink::made`]).
    made: Option<SessionStamp>,
    /// The window asked for them and the request is out (or was answered
    /// without them): asked once per attach.
    made_asked: bool,
    /// The session's id in the service, as the last `Attached` said.
    session: SessionId,
    /// Why the daemon does not run with what its config file says, as
    /// its last `ConfigState` said (`None`: it does, or nobody asked).
    config_problem: Option<String>,
    /// The current connection's daemon life and build stamp, as its hello
    /// said ([`SessionLink::local_daemon`]; each reconnect's hello
    /// replaces them).
    greeting: (u64, String),
}

/// What the service last said of the folders of the session's panes
/// (`TreeRequest2`), for the window's record.
#[derive(Debug, Default)]
struct Folders {
    /// The folder of each pane the answer named one for.
    by_pane: BTreeMap<PaneId, String>,
    /// The process id of each pane's program the answer named.
    pids: BTreeMap<PaneId, u32>,
    /// When the last request was sent.
    asked_at: Option<Instant>,
    /// A request was sent and not answered.
    waiting: bool,
}

/// State shared by the window's handle, input sinks and the worker.
struct Shared {
    st: Mutex<SharedState>,
    cmds: Mutex<VecDeque<Cmd>>,
    tx: std::sync::mpsc::SyncSender<Ev>,
    waker: Arc<dyn Waker>,
    next_intent: AtomicU64,
    next_chan: AtomicU32,
    /// The number of the next `MoveIn` or `BreakPane` (never 0).
    next_call: AtomicU32,
    max_channels: usize,
    folders: Mutex<Folders>,
    folders_answered: Condvar,
    /// The command line each pane was started with, when the window that
    /// made the session asked for one ([`AttachedSession::set_started`]).
    started: Mutex<BTreeMap<PaneId, Vec<String>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shared {
    /// Queues `c` for the worker; `false` when the link is closed and `c`
    /// was dropped. The closed flag is read and the command queued under
    /// one lock, so a command queued here is always seen by the worker's
    /// last look at the queue (which answers calls it can no longer send).
    fn cmd(&self, c: Cmd) -> bool {
        let st = lock(&self.st);
        if st.closed {
            return false;
        }
        lock(&self.cmds).push_back(c);
        drop(st);
        // A full channel already holds a wake-up for the worker.
        let _ = self.tx.try_send(Ev::Wake);
        true
    }

    /// The next call number of a move or a break.
    fn call(&self) -> u32 {
        loop {
            let n = self.next_call.fetch_add(1, Ordering::Relaxed);
            if n != 0 {
                return n;
            }
        }
    }

    /// Whether a call that needs `bit` may be asked now: the link is open,
    /// the daemon negotiated the bit, and (`own`) the session is not
    /// another account's.
    fn may_call(&self, bit: u64, own: bool) -> Result<(), CallRefused> {
        let st = lock(&self.st);
        if st.closed {
            Err(CallRefused::NotConnected)
        } else if st.features & bit == 0 || (own && st.guest_of.is_some()) {
            Err(CallRefused::Unsupported)
        } else {
            Ok(())
        }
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

    /// The folder of `pane` as the service last told it. Asks again when
    /// the last request is at least the record's [`DEBOUNCE`] old and none
    /// is unanswered, then waits for the answer at most [`FOLDERS_WAIT`];
    /// the other panes of the same write read that answer.
    fn folder_of(&self, pane: PaneId) -> Option<std::path::PathBuf> {
        self.facts_now()
            .by_pane
            .get(&pane)
            .map(std::path::PathBuf::from)
    }

    /// The process id of `pane`'s program as the service last told it,
    /// asked as [`Shared::folder_of`] asks (the same request answers both).
    fn pid_of(&self, pane: PaneId) -> Option<u32> {
        self.facts_now().pids.get(&pane).copied()
    }

    /// The service's facts of the session's panes, asked again when due
    /// (see [`Shared::folder_of`]).
    fn facts_now(&self) -> MutexGuard<'_, Folders> {
        let now = Instant::now();
        let ask = {
            let mut f = lock(&self.folders);
            let due = !f.waiting && f.asked_at.is_none_or(|t| now.duration_since(t) >= DEBOUNCE);
            if due {
                f.waiting = true;
                f.asked_at = Some(now);
            }
            due
        };
        if ask {
            if lock(&self.st).closed {
                self.folders_done(None);
            } else {
                self.cmd(Cmd::Folders);
            }
        }
        let f = lock(&self.folders);
        let (f, _) = self
            .folders_answered
            .wait_timeout_while(f, FOLDERS_WAIT, |f| f.waiting)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f
    }

    /// The service answered (`Some`: the folders of the session's panes),
    /// or no answer will come (`None`: what was known stays).
    fn folders_done(&self, answer: Option<(BTreeMap<PaneId, String>, BTreeMap<PaneId, u32>)>) {
        let mut f = lock(&self.folders);
        f.waiting = false;
        if let Some((by_pane, pids)) = answer {
            f.by_pane = by_pane;
            f.pids = pids;
        }
        drop(f);
        self.folders_answered.notify_all();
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

/// The remote `PaneSource` of a session pane (spec 10.1): input goes to the
/// link's [`InputSink`]; the daemon decides sizes (`owns_geometry()` is
/// `false`: sizes arrive as `Resized` records) and answers device queries
/// (`EngineRole::Mirror`); closing a pane is an intent, so `terminate`
/// does nothing.
#[derive(Debug)]
pub struct RemoteSource {
    sink: InputSink,
}

impl RemoteSource {
    /// A source writing to `sink`.
    #[must_use]
    pub fn new(sink: InputSink) -> Self {
        Self { sink }
    }
}

impl PaneSource for RemoteSource {
    fn write(&self, bytes: Vec<u8>) {
        self.sink.send(bytes);
    }

    fn resize(&self, _: crabitty_pty::WinSize) {}

    fn terminate(&self) {}

    fn engine_role(&self) -> EngineRole {
        EngineRole::Mirror
    }

    fn owns_geometry(&self) -> bool {
        false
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
                    crabitty_session_transport::TransportError::Io(std::io::Error::new(
                        std::io::ErrorKind::ConnectionAborted,
                        format!(
                            "the session daemon closed the connection ({})",
                            crate::bye_words(reason)
                        ),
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
                refused: None,
                server_role: (s.server.admin, s.server.role_ceiling),
                guest_of: s.opts.dialer.as_ref().and_then(|d| d.guest_of()),
                local: s.wire.peer.kind == PeerKind::Local,
                made: None,
                made_asked: false,
                session: s.attached.session,
                config_problem: s.server.config_problem.clone(),
                greeting: (s.server.daemon_epoch, s.server.app_version.clone()),
            }),
            cmds: Mutex::new(VecDeque::new()),
            tx: s.chan.tx.clone(),
            waker,
            next_intent: AtomicU64::new(1),
            next_chan: AtomicU32::new(1),
            next_call: AtomicU32::new(1),
            max_channels: limits.channels,
            folders: Mutex::new(Folders::default()),
            folders_answered: Condvar::new(),
            started: Mutex::new(BTreeMap::new()),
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
            fetcher: BlobFetcher::new(&limits),
            history_sent: VecDeque::new(),
            lists: 0,
            asks: VecDeque::new(),
            kicks_errored: VecDeque::new(),
            controls_shown: false,
            last_exit: None,
            exited: std::collections::BTreeSet::new(),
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
            place: None,
            stats_spec: None,
            config_watch: false,
        };
        link.attached(s.attached, false)?;
        shared.state(ConnectionState::Connected { screen_mode: false });
        std::thread::Builder::new()
            .name("session-client-link".into())
            .spawn(move || link.run(s.stray))
            .map_err(|e| {
                ClientError::Transport(crabitty_session_transport::TransportError::Io(e))
            })?;
        Ok(Self { shared, ids })
    }

    /// Why the daemon refused a reconnect's hello, when that closed the
    /// link for good (`Version`, `SavedState` or `Forbidden`, spec 6.10);
    /// set before [`ConnectionState::Closed`] is reported. `Forbidden`
    /// from a network daemon means this device's key is not paired with
    /// it (revoked or expired; supporter-services spec 7.3).
    #[must_use]
    pub fn refused(&self) -> Option<RefuseReason> {
        lock(&self.shared.st).refused
    }

    /// The feature bits the current connection negotiated (each
    /// reconnect's hello replaces them): what the window and the terminal
    /// client tell an older daemon from (`MOVE_IN`, `SHOWN`, `HOST_STATS`).
    #[must_use]
    pub fn features(&self) -> u64 {
        lock(&self.shared.st).features
    }

    /// Asks the daemon to say whether it could read its config file, now
    /// and whenever that changes (feature `CONFIG_STATE`; again after
    /// every reconnect); [`AttachedSession::config_problem`] then has the
    /// last word. Nothing is sent to a daemon without the feature or to
    /// another account's session.
    pub fn watch_config(&self) {
        self.shared.cmd(Cmd::WatchConfig);
    }

    /// Why the daemon does not run with what its config file says (one
    /// sentence, cleaned), as it last told this link; `None` when it does,
    /// before it answered, and when nobody asked.
    #[must_use]
    pub fn config_problem(&self) -> Option<String> {
        lock(&self.shared.st).config_problem.clone()
    }

    /// The current connection's admin flag and role ceiling, as its
    /// daemon's hello said (each reconnect's hello replaces them; set
    /// before [`ConnectionState::Connected`] is reported). A resumed
    /// attachment keeps the lower of its old role and the new ceiling on
    /// the daemon's side.
    #[must_use]
    pub fn server_role(&self) -> (bool, Role) {
        lock(&self.shared.st).server_role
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

    /// The command lines the session's panes were started with, by the
    /// service's pane id, as the window that made the session asked for
    /// them (a layout file's `run`): what a layout saved from the window
    /// writes for them, as an ordinary window writes what it started a
    /// pane with. Replaces what was set before.
    pub fn set_started(&self, started: Vec<(PaneId, Vec<String>)>) {
        *lock(&self.shared.started) = started.into_iter().collect();
    }

    /// Sends a `MoveIn` (`SessionLink::move_in` into this session,
    /// `SessionLink::move_to` into another one of the same daemon).
    fn move_call(
        &self,
        into: MoveInto,
        what: MoveWhat,
        select: bool,
        confirmed: bool,
    ) -> Result<u32, CallRefused> {
        self.shared.may_call(features::MOVE_IN, true)?;
        let call = self.shared.call();
        if self.shared.cmd(Cmd::MoveIn {
            call,
            into,
            what,
            select,
            confirmed,
        }) {
            Ok(call)
        } else {
            Err(CallRefused::NotConnected)
        }
    }

    /// The wire id of a pane of this process (`None`: not this session's).
    #[must_use]
    pub fn wire_pane(&self, pane: CorePaneId) -> Option<PaneId> {
        lock(&self.ids).wire_pane_of(pane)
    }

    /// `view`'s layout written back as a wire document with this
    /// attachment's id map (the header fields `rev`, `daemon_now_ms`,
    /// session, name, size and policy are left as `to_doc` leaves them):
    /// what the client believes, comparable with the daemon's document.
    #[must_use]
    pub fn wire_doc(&self, view: &LayoutView) -> LayoutDoc {
        let ids = lock(&self.ids);
        view.layout.to_doc(&*ids, &|p| {
            view.facts
                .iter()
                .find(|(q, _)| *q == p)
                .map(|(_, f)| f.clone())
                .unwrap_or_else(|| crabitty_session_proto::layout::PaneFacts {
                    pane: PaneId(0),
                    instance: Instance(0),
                    profile: None,
                    program: String::new(),
                    integrated: false,
                    exited: None,
                    command_since_ms: None,
                    program_running: None,
                    monitor_activity: false,
                    monitor_silence_s: 0,
                })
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

    fn admin(&self) -> bool {
        self.server_role().0
    }

    fn guest_of(&self) -> Option<String> {
        lock(&self.shared.st).guest_of.clone()
    }

    fn send_intent(&self, i: Intent) -> IntentId {
        let id = self.shared.next_intent.fetch_add(1, Ordering::Relaxed);
        let (closed, bits) = {
            let st = lock(&self.shared.st);
            (st.closed, st.features)
        };
        let pane_move = matches!(
            i,
            Intent::PaneToTab { .. } | Intent::JoinPane { .. } | Intent::SwapPane { .. }
        );
        if closed {
            self.shared.update(SessionUpdate::IntentResult {
                id: IntentId(id),
                outcome: IntentOutcome::Failed("the session link is closed".into()),
            });
        } else if pane_move && bits & features::PANE_MOVES == 0 {
            // Never sent to a daemon that does not know it.
            self.shared.update(SessionUpdate::IntentResult {
                id: IntentId(id),
                outcome: IntentOutcome::Failed(crabitty_core::session::pane_moves_older()),
            });
        } else {
            self.shared.cmd(Cmd::Intent(id, i));
        }
        IntentId(id)
    }

    fn send_intent_ssh(
        &self,
        i: Intent,
        remote: crabitty_session_proto::remote::RemoteSpawn,
    ) -> Option<IntentId> {
        {
            let st = lock(&self.shared.st);
            if st.closed || st.features & features::REMOTE_MARKS == 0 {
                return None;
            }
        }
        let id = self.shared.next_intent.fetch_add(1, Ordering::Relaxed);
        self.shared.cmd(Cmd::IntentSsh(id, i, remote));
        Some(IntentId(id))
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
                return Err("the session daemon does not offer plugin channels".into());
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

    fn close_channel(&self, c: ChannelId) {
        self.shared.cmd(Cmd::ChannelClose(c.0));
    }

    fn detach(&self) {
        self.shared.cmd(Cmd::Detach);
    }

    fn want_history(&self, pane: CorePaneId, view_top_row: u64) {
        self.shared.cmd(Cmd::History {
            pane,
            view_top: view_top_row,
        });
    }

    fn independent_focus(&self, tab: CoreTabId, pane: CorePaneId) {
        self.shared.cmd(Cmd::Focus { tab, pane });
    }

    fn control_kick(&self, control: u64) -> bool {
        if lock(&self.shared.st).closed {
            return false;
        }
        // A link that closed meanwhile dropped it: no answer follows.
        self.shared.cmd(Cmd::Kick(control))
    }

    fn list_sessions(&self) {
        self.shared.cmd(Cmd::List);
    }

    fn break_tab(&self, tab: CoreTabId, stem: &str) -> bool {
        {
            let st = lock(&self.shared.st);
            if st.closed
                || st.features & features::CLIENT_ENV == 0
                || st.guest_of.is_some()
                || st.info.role == Role::ReadOnly
            {
                return false;
            }
        }
        // A stem outside the name rule gives the daemon's own name.
        let name = Some(format!("{stem}-1")).filter(|n| text::is_session_name(n));
        // A link that closed meanwhile dropped it: no answer follows.
        self.shared.cmd(Cmd::BreakTab(tab, name))
    }

    fn features(&self) -> u64 {
        AttachedSession::features(self)
    }

    /// Who may move what is the daemon's to decide: a read-only
    /// attachment's request is sent and refused there.
    fn move_in(&self, what: MoveWhat, select: bool, confirmed: bool) -> Result<u32, CallRefused> {
        self.move_call(MoveInto::Attached, what, select, confirmed)
    }

    /// Into another session of the same daemon, by its id; every id in
    /// `what` is the daemon's. A pane that arrives as a tab, and a tab that
    /// lands at a place, need a daemon with pane moves.
    fn move_to(
        &self,
        into: SessionId,
        what: MoveWhat,
        select: bool,
        confirmed: bool,
    ) -> Result<u32, CallRefused> {
        if matches!(what, MoveWhat::PaneAsTab { .. } | MoveWhat::TabAt { .. }) {
            self.shared.may_call(features::PANE_MOVES, true)?;
        }
        self.move_call(MoveInto::Session(into), what, select, confirmed)
    }

    fn pane_moves(&self) -> bool {
        AttachedSession::features(self) & features::PANE_MOVES != 0
    }

    fn daemon_session(&self) -> Option<SessionId> {
        Some(lock(&self.shared.st).session)
    }

    fn daemon_tab(&self, tab: CoreTabId) -> Option<crabitty_session_proto::ids::TabId> {
        lock(&self.ids).wire_tab_of(tab)
    }

    fn daemon_pane(&self, pane: CorePaneId) -> Option<PaneId> {
        lock(&self.ids).wire_pane_of(pane)
    }

    fn break_pane(
        &self,
        pane: CorePaneId,
        name: Option<&str>,
        free_name: bool,
    ) -> Result<u32, CallRefused> {
        self.shared.may_call(features::MOVE_IN, true)?;
        let call = self.shared.call();
        // A name outside the name rule gives the daemon's own name.
        let name = name.filter(|n| text::is_session_name(n)).map(str::to_owned);
        if self.shared.cmd(Cmd::BreakPane {
            call,
            pane,
            name,
            free_name,
        }) {
            Ok(call)
        } else {
            Err(CallRefused::NotConnected)
        }
    }

    /// Kept for every reconnect even when this daemon does not have the
    /// feature; never on another account's session.
    fn client_place(&self, window: u64, raise: bool) -> Result<(), CallRefused> {
        let r = self.shared.may_call(features::SHOWN, true);
        let guest = lock(&self.shared.st).guest_of.is_some();
        if guest {
            return Err(CallRefused::Unsupported);
        }
        if r == Err(CallRefused::NotConnected) || !self.shared.cmd(Cmd::Place { window, raise }) {
            return Err(CallRefused::NotConnected);
        }
        r
    }

    /// Kept for every reconnect even when this daemon does not have the
    /// feature. Another account's daemon is sent no disk and no command.
    fn stats_subscribe(&self, spec: StatsSpec) -> Result<(), CallRefused> {
        let r = self.shared.may_call(features::HOST_STATS, false);
        if r == Err(CallRefused::NotConnected) || !self.shared.cmd(Cmd::Stats(Some(spec))) {
            return Err(CallRefused::NotConnected);
        }
        r
    }

    fn stats_unsubscribe(&self) {
        self.shared.cmd(Cmd::Stats(None));
    }

    /// Asks the service's list once, at the first call after an attach
    /// that needs it, and only for this machine's own service, of this
    /// account, never for a tmux session; `None` until the answer came.
    /// A link nobody asks sends nothing more than before.
    fn made(&self) -> Option<SessionStamp> {
        let ask = {
            let mut st = lock(&self.shared.st);
            if st.made.is_some() || st.made_asked {
                return st.made;
            }
            let ask = !st.closed && st.local && st.guest_of.is_none() && !st.info.tmux;
            st.made_asked = ask;
            ask
        };
        if ask {
            self.shared.cmd(Cmd::Made);
        }
        None
    }

    /// Reads the folder from the service's tree (`TreeRequest2`), only for
    /// a session of this machine's own service: a link over SSH, TLS or
    /// the broker, or to another account's session, knows none and asks
    /// nothing. The probe holds the link weakly.
    fn folder_probe(&self, pane: CorePaneId) -> FolderProbe {
        {
            let st = lock(&self.shared.st);
            if !st.local || st.guest_of.is_some() {
                return FolderProbe::none();
            }
        }
        let shared: Weak<Shared> = Arc::downgrade(&self.shared);
        let ids = Arc::downgrade(&self.ids);
        FolderProbe::new(move || {
            let shared = shared.upgrade()?;
            let ids = ids.upgrade()?;
            let wire = lock(&ids).wire_pane_of(pane)?;
            shared.folder_of(wire)
        })
    }

    /// The process id of `pane`'s program, read from this machine's own
    /// service as the folders are (never another computer's, where the
    /// number means nothing here, and never another account's).
    fn pid_probe(&self, pane: CorePaneId) -> crabitty_core::session::PidProbe {
        {
            let st = lock(&self.shared.st);
            if !st.local || st.guest_of.is_some() {
                return crabitty_core::session::PidProbe::none();
            }
        }
        let shared: Weak<Shared> = Arc::downgrade(&self.shared);
        let ids = Arc::downgrade(&self.ids);
        crabitty_core::session::PidProbe::new(move || {
            let shared = shared.upgrade()?;
            let ids = ids.upgrade()?;
            let wire = lock(&ids).wire_pane_of(pane)?;
            shared.pid_of(wire)
        })
    }

    /// The command line `pane` was started with, as the window that made
    /// the session asked for it ([`AttachedSession::set_started`]).
    fn started_with(&self, pane: CorePaneId) -> Option<Vec<String>> {
        let wire = lock(&self.ids).wire_pane_of(pane)?;
        lock(&self.shared.started).get(&wire).cloned()
    }

    /// This machine's own daemon of this account only (its local socket
    /// or pipe, not another account's session, not a tmux session): its
    /// hello's life and build stamp, and its last word on the config file.
    fn local_daemon(&self) -> Option<crabitty_core::session::LocalDaemon> {
        let st = lock(&self.shared.st);
        (st.local && st.guest_of.is_none() && !st.info.tmux).then(|| {
            crabitty_core::session::LocalDaemon {
                epoch: st.greeting.0,
                version: st.greeting.1.clone(),
                config_problem: st.config_problem.clone(),
            }
        })
    }

    /// The session's and its panes' ids in the service, read at each
    /// question (a reconnect may bring a new session id), and how the link
    /// reaches the service: this machine's own local socket and not
    /// another account's session, another account's, or another computer.
    /// The resolver holds the link weakly and never waits.
    fn service_place(&self) -> Option<Arc<dyn crabitty_core::plugins::ServicePlace>> {
        Some(Arc::new(LinkPlace {
            shared: Arc::downgrade(&self.shared),
            ids: Arc::downgrade(&self.ids),
        }))
    }
}

/// [`AttachedSession::service_place`]'s resolver.
struct LinkPlace {
    shared: Weak<Shared>,
    ids: Weak<Mutex<IdMap>>,
}

impl crabitty_core::plugins::ServicePlace for LinkPlace {
    fn place(&self, pane: CorePaneId) -> Option<(crabitty_core::plugins::ServiceLink, u64, u64)> {
        use crabitty_core::plugins::ServiceLink;
        let shared = self.shared.upgrade()?;
        let ids = self.ids.upgrade()?;
        let (link, session) = {
            let st = lock(&shared.st);
            if st.closed {
                return None;
            }
            let link = if st.guest_of.is_some() {
                ServiceLink::OtherAccount
            } else if st.local {
                ServiceLink::ThisService
            } else {
                ServiceLink::OtherComputer
            };
            (link, st.session)
        };
        let wire = lock(&ids).wire_pane_of(pane)?;
        Some((link, session.0, wire.0))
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
    /// The mirror, from the pane's first accepted snapshot on. The window's
    /// [`Pane`] shares its engine.
    mirror: Option<Mirror>,
    /// Refused first snapshots in a row (the mirror counts later ones).
    gate: SnapshotGate,
    /// A resync was asked for: records are ignored until a snapshot.
    waiting: bool,
    /// A resync is due but the per-pane rate held it back.
    resync_due: bool,
    resyncs: VecDeque<Instant>,
    /// `Subscribe{Screens}` was sent for this pane on this connection.
    screens_asked: bool,
    /// Keep paging until the history is complete (a search, spec 9.6).
    page_all: bool,
}

impl PaneState {
    fn new(core: CorePaneId, instance: Instance) -> Self {
        Self {
            core,
            instance,
            mirror: None,
            gate: SnapshotGate::default(),
            waiting: false,
            resync_due: false,
            resyncs: VecDeque::new(),
            screens_asked: false,
            page_all: false,
        }
    }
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
    /// Blob transfers of this connection (spec 6.7), fed with the mirrors'
    /// wants; complete blobs go to the process's cache and every mirror.
    /// The one reassembly path of the client.
    fetcher: BlobFetcher,
    /// History requests sent in the last second (spec 6.13: per client).
    history_sent: VecDeque<Instant>,
    /// `ListSessions` sent and not answered.
    lists: u32,
    /// Requests with one answer sent on this connection and not answered,
    /// oldest first.
    asks: VecDeque<Ask>,
    /// Kicks an error about the request answered, oldest first (at most
    /// [`MAX_PENDING_KICKS`]): that error may have answered another
    /// request (a blob request is answered off the actor's order), so a
    /// later `Done` with no kick waiting is the kick's real answer.
    kicks_errored: VecDeque<u64>,
    /// The last list of programs posted was not empty.
    controls_shown: bool,
    /// The exit code of the session's pane that exited last (spec 8.4).
    last_exit: Option<i32>,
    /// Panes known to have exited (each exit counted once).
    exited: std::collections::BTreeSet<PaneId>,
    /// Plugin channels: opened (true) or waiting for the daemon.
    chans: BTreeMap<u32, bool>,
    phase: Phase,
    nonce: u64,
    done: bool,
    /// Snapshots refused for size since the last accepted one.
    snapshot_strikes: u32,
    screen_mode: bool,
    /// The window and raise flag of `ClientPlace` (feature `SHOWN`), said
    /// again after every reconnect.
    place: Option<(u64, bool)>,
    /// The subscription to the machine's figures (feature `HOST_STATS`),
    /// as cleaned and sent, made again after every reconnect; its disks
    /// name the places of a sample's disks.
    stats_spec: Option<StatsSpec>,
    /// The window asked to be told whether the daemon could read its
    /// config file (`ConfigWatch`, feature `CONFIG_STATE`): asked again
    /// after every reconnect.
    config_watch: bool,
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
        // The link is closed: nothing more is queued (`Shared::cmd`), and
        // a call still queued is answered rather than lost.
        self.drain_cmds();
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
                    if let Some(a) = p.mirror.as_ref().and_then(Mirror::ack_deadline) {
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

    /// The session ended while attached: its exit code, then closed.
    fn ended(&mut self) {
        self.shared.update(SessionUpdate::Ended {
            code: self.last_exit,
        });
        self.close("the session ended".into());
    }

    fn violation(&mut self, e: &ProtoError) {
        self.stats(|s| s.note(|| e.to_string()));
        if let Some(w) = &mut self.wire {
            w.violation(e);
        }
        self.close(format!("the session daemon broke the protocol: {e}"));
    }

    fn close(&mut self, why: String) {
        self.done = true;
        if let Some(w) = self.wire.take() {
            w.close();
        }
        self.kicks_errored.clear();
        for a in std::mem::take(&mut self.asks) {
            match a {
                Ask::Kick(control) => self.shared.update(SessionUpdate::ControlKicked {
                    control,
                    outcome: KickOutcome::Failed(KICK_CLOSED.into()),
                }),
                Ask::Break(tab) => self.shared.update(SessionUpdate::TabBroken {
                    tab,
                    result: Err(BREAK_CLOSED.into()),
                }),
                Ask::Move(call) => self.move_refused(call, ErrorCode::Failed, MOVE_CLOSED),
                Ask::List | Ask::Folders | Ask::Made => {}
            }
        }
        self.close_channels(ChannelCloseCause::LinkEnded, "the session link closed");
        self.shared.state(ConnectionState::Closed(text::sanitize(
            &why,
            text::MESSAGE_MAX,
        )));
        // A read of a folder waiting for an answer gets none; one that
        // starts from now on sees the link closed and asks nothing.
        self.shared.folders_done(None);
    }

    fn close_channels(&mut self, cause: ChannelCloseCause, why: &str) {
        let chans = std::mem::take(&mut self.chans);
        for c in chans.keys() {
            self.shared.update(SessionUpdate::ChannelClosed {
                chan: ChannelId(*c),
                cause,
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
                // The programs that control the session (feature
                // `CONTROL`), of the attached session only, never on
                // another account's session (the daemon sends a guest none).
                // Labels and token names are the programs' own text: they
                // are cleaned again here, whatever the daemon did.
                C::ControlNotice { session, controls } => {
                    if session == self.session && self.shared.stats().guest_of.is_none() {
                        let list: Vec<ControlMember> = controls
                            .into_iter()
                            .take(CONTROLS_MAX)
                            .map(|c| ControlMember {
                                control: c.control,
                                label: text::sanitize(&c.label, LABEL_MAX),
                                pid: c.pid,
                                uid: c.uid,
                                transport: c.transport,
                                rights: c.rights,
                                token: c.token.map(|t| text::sanitize(&t, TOKEN_NAME_MAX)),
                                opened_ms: c.opened_ms,
                                writes: c.writes,
                                last_write_ms: c.last_write_ms,
                                who: c.who.map(|w| {
                                    text::sanitize(&w, crabitty_session_proto::control::WHO_MAX)
                                }),
                            })
                            .collect();
                        self.controls_shown = !list.is_empty();
                        self.shared.update(SessionUpdate::Controls(list));
                    } else {
                        self.stats(|s| s.unknown_dropped += 1);
                    }
                }
                // Only a kick is answered with `Done` on this connection: the
                // oldest waiting kick, wherever it stands; with none waiting,
                // the oldest kick an error answered (that error was not the
                // kick's, and the person is told what really happened).
                C::Done
                    if self.asks.iter().any(|a| matches!(a, Ask::Kick(_)))
                        || !self.kicks_errored.is_empty() =>
                {
                    let waiting = self.asks.iter().position(|a| matches!(a, Ask::Kick(_)));
                    let control = match waiting.and_then(|i| self.asks.remove(i)) {
                        Some(Ask::Kick(control)) => Some(control),
                        _ => self.kicks_errored.pop_front(),
                    };
                    if let Some(control) = control {
                        self.shared.update(SessionUpdate::ControlKicked {
                            control,
                            outcome: KickOutcome::Done,
                        });
                    }
                }
                // Who is attached (feature `ROSTER`), of the attached
                // session only. The names are another party's text: they
                // are cleaned again here, whatever the daemon did.
                C::Roster { session, entries } => {
                    if session == self.session {
                        let members: Vec<RosterMember> = entries
                            .into_iter()
                            .take(ROSTER_ENTRIES_MAX)
                            .map(|e| RosterMember {
                                client: e.client.0,
                                me: e.me,
                                who: e.who,
                                label: text::sanitize(&e.label, ROSTER_LABEL_MAX),
                                role: e.role,
                                focused: e.focused.and_then(|p| self.core_pane(p)),
                                typing: e.typing,
                            })
                            .collect();
                        self.shared.update(SessionUpdate::Roster(members));
                    } else {
                        self.stats(|s| s.unknown_dropped += 1);
                    }
                }
                // Unprompted Phase 6 notices (supporter-services spec 7.7,
                // 10.2) are the device agent's business: on the desktop the
                // local daemon's (13.2), so without a notice sink they are
                // dropped and counted, never a violation; a phone's link
                // hands them to its sink (mobile spec 18.4).
                n @ (C::DaemonRotation { .. } | C::NotifyEpoch { .. }) => self.notice(&n),
                // The answer to a `BreakTab` of this window: the oldest one
                // waiting (the daemon answers in order).
                C::SessionBuilt { session, name, .. }
                    if self.asks.iter().any(|a| matches!(a, Ask::Break(_))) =>
                {
                    let i = self.asks.iter().position(|a| matches!(a, Ask::Break(_)));
                    if let Some(Ask::Break(tab)) = i.and_then(|i| self.asks.remove(i)) {
                        self.shared.update(SessionUpdate::TabBroken {
                            tab,
                            result: Ok(BrokenTab {
                                session,
                                name: text::sanitize(&name, text::NAME_MAX),
                            }),
                        });
                    }
                }
                // The answer to a move or a break of this window, by its
                // call number: one that names no call waiting is dropped
                // (counted).
                C::MovedIn { call, outcome } => {
                    match self.asks.iter().position(|a| *a == Ask::Move(call)) {
                        Some(i) => {
                            self.asks.remove(i);
                            self.shared.update(SessionUpdate::MovedIn {
                                call,
                                outcome: crate::clean_move_outcome(outcome),
                            });
                        }
                        None => self.stats(|s| s.unknown_dropped += 1),
                    }
                }
                // The attached session went into another one; `Bye` follows.
                C::SessionMerged {
                    session,
                    into,
                    into_name,
                } => {
                    if session == self.session {
                        self.shared.update(SessionUpdate::Merged {
                            into,
                            into_name: text::sanitize(&into_name, text::NAME_MAX),
                        });
                    } else {
                        self.stats(|s| s.unknown_dropped += 1);
                    }
                }
                // Another client asks for this window: only of this session,
                // only when the window said it can be raised; the token is
                // the desktop's and must look like one, and the focus is
                // mapped to this process's ids (or left out).
                C::RaiseAsked {
                    session,
                    token,
                    focus,
                } => {
                    if session == self.session && self.place.is_some_and(|(_, raise)| raise) {
                        let token = token
                            .filter(|t| crabitty_session_proto::shown::activation_token_ok(t))
                            .map(crabitty_core::session::ActivationToken);
                        let focus = focus.and_then(|(t, p)| {
                            let ids = lock(&self.ids);
                            Some((ids.known_tab(t)?, ids.known_pane(p)?))
                        });
                        self.shared
                            .update(SessionUpdate::RaiseAsked { token, focus });
                    } else {
                        self.stats(|s| s.unknown_dropped += 1);
                    }
                }
                // A sample of the machine's figures, while subscribed.
                C::HostStats(sample) => match &self.stats_spec {
                    Some(spec) => {
                        let figures =
                            crabitty_core::session::figures::host_figures(&sample, &spec.disks);
                        self.shared
                            .update(SessionUpdate::HostStats(Box::new(figures)));
                    }
                    None => self.stats(|s| s.unknown_dropped += 1),
                },
                // Who shows the sessions follows a tree this link does not
                // ask for, and a raise's answer goes to the overview's
                // connection: neither is this link's business.
                C::SessionShown { .. } | C::RaiseDone { .. } => {
                    self.stats(|s| s.unknown_dropped += 1);
                }
                // The answer to this link's request for its panes' folders:
                // only its own session's are kept.
                C::SessionTree2 { sessions, .. } if self.asks.contains(&Ask::Folders) => {
                    if let Some(i) = self.asks.iter().position(|a| *a == Ask::Folders) {
                        self.asks.remove(i);
                    }
                    let panes: Vec<_> = sessions
                        .into_iter()
                        .filter(|s| s.info.id == self.session)
                        .flat_map(|s| {
                            let parked = s.parked;
                            s.tabs.into_iter().flat_map(|t| t.panes).chain(parked)
                        })
                        .collect();
                    let pids = panes
                        .iter()
                        .filter_map(|p| Some((p.pane.pane, p.pid?)))
                        .collect();
                    let by_pane = panes
                        .into_iter()
                        .filter_map(|p| Some((p.pane.pane, p.pane.cwd?)))
                        .collect();
                    self.shared.folders_done(Some((by_pane, pids)));
                }
                // A list answers the oldest of the window's lists and the
                // link's own request for its session's stamp (the daemon
                // answers in order).
                C::SessionList { mut sessions }
                    if self.lists > 0 || self.asks.contains(&Ask::Made) =>
                {
                    let i = self
                        .asks
                        .iter()
                        .position(|a| matches!(a, Ask::List | Ask::Made));
                    if i.and_then(|i| self.asks.remove(i)) == Some(Ask::Made) {
                        let made = sessions
                            .iter()
                            .find(|s| s.id == self.session && !s.dormant)
                            .map(|s| SessionStamp {
                                id: s.id.0,
                                created_ms: s.created_ms,
                            });
                        if made.is_some() {
                            self.shared.stats().made = made;
                            self.shared.waker.wake();
                        }
                    } else {
                        self.lists = self.lists.saturating_sub(1);
                        for s in &mut sessions {
                            s.name = text::sanitize(&s.name, text::NAME_MAX);
                        }
                        self.shared.update(SessionUpdate::Sessions(sessions));
                    }
                }
                // Whether the daemon could read its config file, after this
                // link or the connection before it asked: kept for the
                // window.
                C::ConfigState { problem } => {
                    let problem = crate::clean_config_problem(problem);
                    self.server.config_problem.clone_from(&problem);
                    self.shared.stats().config_problem = problem;
                    // The window reads it on this wake, with the daemon's
                    // build (`SessionLink::local_daemon`).
                    self.shared.waker.wake();
                }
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
                | C::SessionTree2 { .. }
                | C::Created { .. }
                | C::Profiles { .. }
                | C::HookReply { .. }
                | C::IdentityKey { .. }
                | C::RelayStatusReply(_)
                | C::LogVerdict(_)
                | C::TmuxPaneIs { .. }
                | C::Here { .. }
                | C::Nowhere
                | C::WatchGranted(_)
                | C::Paired { .. }
                | C::Invitation { .. }
                | C::Proof { .. }
                | C::Devices { .. }
                | C::Nonce { .. }
                | C::WatchPairedGranted { .. }
                | C::TicketIssued { .. }
                | C::Dialed { .. }
                | C::DaemonInfoReply { .. }
                | C::ServiceStatusReply { .. }
                | C::GrantNeedsReply { .. }
                | C::SyncStatusReply(_)
                | C::JoinWrap { .. }
                | C::ManagedApplied { .. } => {
                    self.violation(&ProtoError::Malformed("a reply nobody asked for"));
                }
                _ => self.violation(&ProtoError::Malformed(
                    "a client request from the session daemon",
                )),
            },
            Message::Stream(s) => self.stream(s, now),
            Message::Bulk(b) => self.bulk(b),
            Message::Plugin(p) => self.plugin(p),
            Message::Input(_) => {
                self.violation(&ProtoError::Malformed("input from the session daemon"));
            }
        }
    }

    /// A `DaemonRotation` or `NotifyEpoch`: to the connection's notice
    /// sink, whose answer is carried out (18.4); without one, dropped and
    /// counted as before.
    fn notice(&mut self, m: &ControlMsg) {
        let (Some(sink), Some(n)) = (self.opts.notices.clone(), crate::phase6::notice(m)) else {
            self.stats(|s| s.unknown_dropped += 1);
            return;
        };
        match sink.notice(n) {
            crate::NoticeReply::Continue => {}
            crate::NoticeReply::Ack { next_key_id } => {
                if self.server.features & features::DEVICES != 0 {
                    self.control(ControlMsg::RotationAck { next_key_id });
                }
            }
            crate::NoticeReply::AckEpoch { epoch } => {
                if crate::phase7::epoch_ack_granted(self.server.features) {
                    self.control(ControlMsg::NotifyEpochAck { epoch });
                }
            }
            crate::NoticeReply::Close => {
                self.close("closed after a notice from the session daemon".into());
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
        let before = self.panes.len();
        self.panes.retain(|p, _| present.contains(p));
        if self.panes.len() != before {
            self.prune_blob_wants();
        }
        // The last pane to exit gives the session's exit code (spec 8.4).
        for f in &doc.panes {
            if let Some(e) = &f.exited
                && self.exited.insert(f.pane)
            {
                self.last_exit = e
                    .code
                    .or_else(|| e.signal.map(|s| 128_i32.saturating_add(s)));
            }
        }
        self.exited.retain(|p| present.contains(p));
        let name = text::sanitize(&doc.name, text::NAME_MAX);
        {
            let mut st = self.shared.stats();
            st.info.name.clone_from(&name);
            st.info.tmux = doc.name.starts_with("tmux:");
        }
        self.shared
            .update(SessionUpdate::Layout(Box::new(LayoutView {
                name,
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
        lock(&self.shared.st).session = a.session;
        self.client_id = a.client_id;
        // A reattach document below the last one used in this daemon epoch:
        // the daemon counts its revisions anew (a hand-over to a daemon
        // that starts over keeps the epoch). It is the daemon's word on the
        // layout now; without this every document after it would be
        // dropped as stale and the window would stop following the layout.
        if resumed_link
            && let Some((e, r)) = self.gate.last()
            && e == self.server.daemon_epoch
            && a.layout.rev < r
        {
            self.gate = RevisionGate::default();
        }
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
            match self.panes.get_mut(&h.pane) {
                // A reattach in the same daemon life keeps the mirror (and
                // the window's pane over it): the daemon resumes its stream
                // or sends a snapshot that replaces the mirror's state.
                Some(st) if resumed_link => {
                    if st.instance != h.instance {
                        st.waiting = true;
                    }
                }
                _ => {
                    self.panes.insert(h.pane, PaneState::new(core, h.instance));
                }
            }
        }
        // A new daemon life may give the session another id: its stamp
        // is asked again.
        {
            let mut st = self.shared.stats();
            if st.made.is_some_and(|m| m.id != self.session.0) {
                st.made = None;
                st.made_asked = false;
            }
        }
        Ok(())
    }

    fn bye(&mut self, reason: ByeReason) {
        match reason {
            ByeReason::Upgrade | ByeReason::Timeout => {
                self.lost(&format!(
                    "the session daemon closed the connection ({})",
                    crate::bye_words(reason)
                ));
            }
            ByeReason::Detach => {
                self.shared
                    .update(SessionUpdate::Detached { by_other: false });
                self.close("detached".into());
            }
            ByeReason::Kicked => {
                self.shared
                    .update(SessionUpdate::Detached { by_other: true });
                self.close("detached by another client".into());
            }
            // Another connection holding this slot's token resumed it:
            // reconnecting would only take it back (spec 6.10).
            ByeReason::ResumedElsewhere => {
                self.shared
                    .update(SessionUpdate::Detached { by_other: true });
                self.close("resumed on another connection".into());
            }
            ByeReason::SessionEnded => self.ended(),
            ByeReason::ServerExit => self.close("the session daemon stopped".into()),
        }
    }

    fn error(
        &mut self,
        code: ErrorCode,
        message: &str,
        about: crabitty_session_proto::msg::ErrorAbout,
    ) {
        use crabitty_session_proto::msg::ErrorAbout as A;
        let message = text::sanitize(message, text::MESSAGE_MAX);
        // An error about the request just sent answers the oldest one.
        if code != ErrorCode::Protocol && about == A::Request {
            match self.asks.pop_front() {
                Some(Ask::Kick(control)) => {
                    let outcome = match code {
                        ErrorCode::NotFound => KickOutcome::NotFound,
                        ErrorCode::Forbidden => KickOutcome::Forbidden,
                        _ => KickOutcome::Failed(message),
                    };
                    self.shared
                        .update(SessionUpdate::ControlKicked { control, outcome });
                    if self.kicks_errored.len() >= MAX_PENDING_KICKS {
                        self.kicks_errored.pop_front();
                    }
                    self.kicks_errored.push_back(control);
                    return;
                }
                Some(Ask::Break(tab)) => {
                    self.shared.update(SessionUpdate::TabBroken {
                        tab,
                        result: Err(message),
                    });
                    return;
                }
                Some(Ask::Move(call)) => {
                    self.move_refused(call, code, &message);
                    return;
                }
                Some(Ask::Folders) => {
                    self.shared.folders_done(None);
                    return;
                }
                // Not known: the record holds no stamp, which is the safe
                // side (the window is built again, never attached).
                Some(Ask::Made) => return,
                Some(Ask::List) | None => {}
            }
        }
        match (code, about) {
            (ErrorCode::Protocol, _) => {
                self.close(format!(
                    "the session daemon reported a protocol error: {message}"
                ));
            }
            (_, A::Channel(c)) => {
                if self.chans.remove(&c).is_some() {
                    {
                        let mut st = self.shared.stats();
                        st.channels = st.channels.saturating_sub(1);
                    }
                    self.shared.update(SessionUpdate::ChannelClosed {
                        chan: ChannelId(c),
                        cause: ChannelCloseCause::Error,
                        reason: message,
                    });
                }
            }
            (_, A::Session(s)) if s == self.session && code == ErrorCode::NotFound => {
                self.ended();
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
                self.snapshot(pane, instance, seq, mode, &container, now);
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
                if st.instance != instance || st.waiting {
                    // A previous incarnation's tail, or waiting for a
                    // snapshot: ignored.
                    return;
                }
                let Some(m) = st.mirror.as_mut() else {
                    return; // waiting for the first snapshot
                };
                match m.apply_output(instance, seq, &records) {
                    Ok(_) | Err(MirrorError::Diverged) => {}
                    Err(MirrorError::Protocol(e)) => {
                        self.violation(&e);
                        return;
                    }
                    // Not at the applied position (or refused): a fresh
                    // snapshot (spec 6.6).
                    Err(_) => {
                        self.resync(pane, now);
                        return;
                    }
                }
                self.mirror_requests(pane, now);
                self.acks(now);
            }
            StreamMsg::PaneGone { pane, reason } => {
                if let Some(st) = self.panes.remove(&pane) {
                    self.prune_blob_wants();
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

    /// A `Snapshot`: the pane's first one opens its mirror and the window's
    /// [`Pane`] over it (`PaneAdded`); later ones replace the mirror's
    /// state. A refused snapshot asks for a resync once, the second in a
    /// row closes (spec 6.13).
    fn snapshot(
        &mut self,
        pane: PaneId,
        instance: WireInstance,
        seq: u64,
        mode: SnapshotMode,
        container: &[u8],
        now: Instant,
    ) {
        let Some(core) = self.core_pane(pane) else {
            self.stats(|s| s.unknown_dropped += 1);
            return;
        };
        let setup = MirrorSetup {
            local: self.opts.engine.clone(),
            instance,
            mode,
            limits: self.limits.clone(),
        };
        let sink = InputSink {
            shared: self.shared.clone(),
            pane,
        };
        let waker = self.shared.waker.clone();
        let st = self
            .panes
            .entry(pane)
            .or_insert_with(|| PaneState::new(core, instance));
        st.waiting = false;
        st.resync_due = false;
        let mut added = None;
        // The message's position must be the container's (spec 6.5): a
        // snapshot that disagrees with itself is refused like a broken one.
        let mismatch = || MirrorError::Protocol(ProtoError::Malformed("snapshot seq"));
        let refused = match &mut st.mirror {
            Some(m) => match m.receive_snapshot(instance, mode, container) {
                Ok(()) if m.seq() != seq => Some((mismatch(), Some(st.gate.refused()))),
                Ok(()) => {
                    st.gate.accepted();
                    None
                }
                // The mirror asked for a resync or to close.
                Err(e) => Some((e, None)),
            },
            None => match st.gate.decode(container, &setup.limits) {
                Err((e, verdict)) => Some((e, Some(verdict))),
                Ok(d) if d.seq != seq => Some((mismatch(), Some(st.gate.refused()))),
                Ok(d) => match Mirror::open_with_pane(d, setup, |t| {
                    Pane::from_source(t, Arc::new(RemoteSource::new(sink)), waker)
                }) {
                    Ok((m, p)) => {
                        st.gate.accepted();
                        st.mirror = Some(m);
                        added = Some(Box::new(p));
                        None
                    }
                    Err(e) => Some((e, Some(st.gate.refused()))),
                },
            },
        };
        st.instance = instance;
        if let Some((e, verdict)) = refused {
            self.stats(|s| {
                s.snapshots_refused += 1;
                s.note(|| e.to_string());
            });
            match verdict {
                Some(GateVerdict::Close) => {
                    self.violation(&ProtoError::Malformed("a second refused snapshot"));
                    return;
                }
                Some(GateVerdict::Resync) => self.resync(pane, now),
                None => {}
            }
        } else {
            self.snapshot_strikes = 0;
        }
        if let Some(handle) = added {
            self.shared
                .update(SessionUpdate::PaneAdded { pane: core, handle });
        }
        self.want_blobs(pane, now);
        self.mirror_requests(pane, now);
        self.acks(now);
        self.update_screen_mode();
    }

    /// Sends what a pane's mirror asks for (spec 6.5, 6.6, 6.13).
    fn mirror_requests(&mut self, pane: PaneId, now: Instant) {
        let Some(st) = self.panes.get_mut(&pane) else {
            return;
        };
        let Some(m) = st.mirror.as_mut() else {
            return;
        };
        for r in m.take_requests() {
            match r {
                MirrorRequest::Resync => self.resync(pane, now),
                MirrorRequest::ScreenMode => {
                    let Some(st) = self.panes.get_mut(&pane) else {
                        return;
                    };
                    if self.server.features & features::SCREEN_MODE == 0 {
                        // The mirror shows the snapshot it has; without
                        // screen mode nothing newer can be shown.
                        self.stats(|s| s.note(|| "screen mode not offered".into()));
                    } else if !st.screens_asked {
                        st.screens_asked = true;
                        self.control(ControlMsg::Subscribe {
                            panes: vec![pane],
                            mode: SubscribeMode::Screens,
                        });
                    }
                }
                MirrorRequest::Close => {
                    self.violation(&ProtoError::Malformed("a second refused snapshot"));
                    return;
                }
            }
        }
    }

    /// Registers the blobs a pane's mirror waits for with the fetcher,
    /// after filling what the process's cache holds (spec 6.7).
    fn want_blobs(&mut self, pane: PaneId, now: Instant) {
        let Some(m) = self.panes.get_mut(&pane).and_then(|p| p.mirror.as_mut()) else {
            return;
        };
        m.fill_from_cache(&self.opts.blobs);
        if self.server.features & features::IMAGES == 0 {
            return;
        }
        // The mirror lists only blobs within the engine's per-image caps.
        for b in m.wanted_blobs() {
            self.fetcher.want(b, u64::MAX, now);
        }
        self.prune_blob_wants();
    }

    /// Blobs no mirror waits for any more (replaced by a snapshot, or of
    /// panes gone) are forgotten: the wants stay bounded by what the
    /// mirrors hold, whatever a daemon sends (threat model item 26). After
    /// every snapshot and whenever panes leave.
    fn prune_blob_wants(&mut self) {
        let wanted: std::collections::BTreeSet<[u8; 32]> = self
            .panes
            .values()
            .filter_map(|p| p.mirror.as_ref())
            .flat_map(Mirror::wanted_blobs)
            .map(|b| b.sha256)
            .collect();
        self.fetcher.retain(|h| wanted.contains(h));
    }

    fn update_screen_mode(&mut self) {
        let screen = self
            .panes
            .values()
            .any(|p| p.mirror.as_ref().is_some_and(Mirror::is_screen_mode));
        if screen != self.screen_mode {
            self.screen_mode = screen;
            self.shared.state(ConnectionState::Connected {
                screen_mode: screen,
            });
        }
    }

    /// Every `Ack` due (spec 6.9: 64 KiB applied, or 50 ms after applying;
    /// in screen mode each snapshot shown).
    fn acks(&mut self, now: Instant) {
        if !self.live() {
            return;
        }
        let mut due = Vec::new();
        for (p, st) in &mut self.panes {
            if let Some(m) = &mut st.mirror
                && let Some(seq) = m.ack_due(now)
            {
                due.push(ControlMsg::Ack {
                    pane: *p,
                    instance: m.instance(),
                    seq,
                });
            }
        }
        for a in due {
            self.control(a);
        }
    }

    /// `ResyncRequest`, at most `resync_per_s` per pane (spec 6.13); one
    /// held back by the rate is sent by the timer.
    fn resync(&mut self, pane: PaneId, now: Instant) {
        let per_s = self.limits.resync_per_s as usize;
        let Some(st) = self.panes.get_mut(&pane) else {
            self.control(ControlMsg::ResyncRequest { pane });
            return;
        };
        st.waiting = true;
        while st
            .resyncs
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(1))
        {
            st.resyncs.pop_front();
        }
        if st.resyncs.len() >= per_s || !matches!(self.phase, Phase::Live) {
            st.resync_due = true;
            return;
        }
        st.resync_due = false;
        st.resyncs.push_back(now);
        self.control(ControlMsg::ResyncRequest { pane });
    }

    /// The next `HistoryRequest` of a pane whose view's top row is
    /// `view_top` (spec 6.6), within the client's request rate.
    fn page(&mut self, pane: PaneId, view_top: u64, now: Instant) {
        if !self.live() {
            return;
        }
        while self
            .history_sent
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(1))
        {
            self.history_sent.pop_front();
        }
        if self.history_sent.len() >= self.limits.history_per_s as usize {
            return; // the timer asks again
        }
        let Some(st) = self.panes.get_mut(&pane) else {
            return;
        };
        if st.waiting {
            return;
        }
        let Some(m) = st.mirror.as_mut() else {
            return;
        };
        if m.history_complete() {
            st.page_all = false;
        }
        if let Some((epoch, before_row, max_rows)) = m.want_history(view_top) {
            self.history_sent.push_back(now);
            self.control(ControlMsg::HistoryRequest {
                pane,
                epoch,
                before_row,
                max_rows,
            });
        }
        self.mirror_requests(pane, now);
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
        let now = Instant::now();
        match b {
            BulkMsg::HistoryPage {
                pane,
                epoch,
                first_row,
                stale,
                container,
            } => {
                let Some(st) = self.panes.get_mut(&pane) else {
                    self.stats(|s| s.unknown_dropped += 1);
                    return;
                };
                let Some(m) = st.mirror.as_mut() else {
                    self.stats(|s| s.pages_refused += 1);
                    return;
                };
                // Checked against the request in flight and the caps
                // (spec 6.13: refused, nothing changes).
                if let Err(e) = m.receive_page(epoch, first_row, stale, &container) {
                    self.stats(|s| {
                        s.pages_refused += 1;
                        s.note(|| e.to_string());
                    });
                } else if st.page_all {
                    self.page(pane, 0, now);
                }
                self.mirror_requests(pane, now);
            }
            BulkMsg::BlobChunk {
                hash,
                offset,
                total,
                bytes,
            } => match self.fetcher.chunk(&hash, offset, total, &bytes) {
                Ok(None) => {}
                Ok(Some(blob)) => {
                    self.opts.blobs.insert(&blob);
                    for p in self.panes.values_mut() {
                        if let Some(m) = &mut p.mirror {
                            m.provide_verified(&blob);
                        }
                    }
                }
                Err(_) => self.stats(|s| s.blobs_refused += 1),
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
                        cause: ChannelCloseCause::Refused,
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
                    let (cause, reason) = match reason {
                        ChannelCloseReason::Normal => (ChannelCloseCause::Normal, "closed"),
                        ChannelCloseReason::PluginGone => {
                            (ChannelCloseCause::PluginGone, "the plugin stopped")
                        }
                        ChannelCloseReason::Limit => {
                            (ChannelCloseCause::Limit, "a channel limit was exceeded")
                        }
                        ChannelCloseReason::Detached => (ChannelCloseCause::Detached, "detached"),
                    };
                    self.shared.update(SessionUpdate::ChannelClosed {
                        chan: ChannelId(chan),
                        cause,
                        reason: reason.into(),
                    });
                } else {
                    self.stats(|s| s.unknown_dropped += 1);
                }
            }
            PluginMsg::ChannelOpen { .. } => {
                self.violation(&ProtoError::Malformed(
                    "a channel opened by the session daemon",
                ));
            }
        }
    }

    // ------------------------------------------------------------ commands

    fn drain_cmds(&mut self) {
        loop {
            let c = lock(&self.shared.cmds).pop_front();
            let Some(c) = c else { return };
            if self.done {
                self.unsent(c);
                continue;
            }
            self.command(c);
        }
    }

    fn live(&self) -> bool {
        matches!(self.phase, Phase::Live) && self.wire.is_some()
    }

    /// A command the closed link can no longer carry out: a call that
    /// promised an answer gets one that says so; the rest are dropped.
    fn unsent(&self, c: Cmd) {
        match c {
            Cmd::MoveIn { call, .. } | Cmd::BreakPane { call, .. } => {
                self.move_refused(call, ErrorCode::Failed, MOVE_CLOSED)
            }
            Cmd::BreakTab(tab, _) => self.shared.update(SessionUpdate::TabBroken {
                tab,
                result: Err(BREAK_CLOSED.into()),
            }),
            Cmd::Kick(control) => self.shared.update(SessionUpdate::ControlKicked {
                control,
                outcome: KickOutcome::Failed(KICK_CLOSED.into()),
            }),
            _ => {}
        }
    }

    /// The answer to the move or break `call` that the daemon never saw.
    fn move_refused(&self, call: u32, code: ErrorCode, text: &str) {
        self.shared.update(SessionUpdate::MovedIn {
            call,
            outcome: MoveOutcome::Refused {
                code,
                text: text.to_owned(),
            },
        });
    }

    /// Sends a move or a break (`m`, numbered `call`), or answers it here
    /// when it cannot be sent: the connection is being restored, the
    /// daemon of a reconnect lacks the feature, too many wait, or it is
    /// over a limit.
    fn send_move(&mut self, call: u32, m: ControlMsg) {
        let waiting = self
            .asks
            .iter()
            .filter(|a| matches!(a, Ask::Move(_)))
            .count();
        let refused = if !self.live() {
            Some((ErrorCode::Failed, MOVE_RECONNECTING.to_owned()))
        } else if self.server.features & features::MOVE_IN == 0 {
            Some((ErrorCode::Unsupported, MOVE_OLDER.to_owned()))
        } else if waiting >= MAX_PENDING_MOVES {
            Some((ErrorCode::Limited, MOVE_TOO_MANY.to_owned()))
        } else {
            let m = Message::Control(m);
            match crabitty_session_proto::check_message(&m, &self.limits) {
                Ok(()) => {
                    self.asks.push_back(Ask::Move(call));
                    self.send(m);
                    None
                }
                Err(e) => Some((ErrorCode::Invalid, e.to_string())),
            }
        };
        if let Some((code, text)) = refused {
            self.move_refused(call, code, &text);
        }
    }

    /// Says where this attachment is shown (`ClientPlace`), when the
    /// window said it, the connection is up, the daemon has `SHOWN` and
    /// the session is this account's own.
    fn send_place(&mut self) {
        let Some((window, raise)) = self.place else {
            return;
        };
        if self.live()
            && self.server.features & features::SHOWN != 0
            && self.shared.stats().guest_of.is_none()
        {
            self.control(ControlMsg::ClientPlace {
                process: crabitty_core::session::process_tag(),
                window,
                raise,
            });
        }
    }

    /// Asks whether the daemon could read its config file, when the window
    /// asked, the connection is up, the daemon has `CONFIG_STATE` and the
    /// session is this account's own.
    fn send_config_watch(&mut self) {
        if self.config_watch
            && self.live()
            && self.server.features & features::CONFIG_STATE != 0
            && self.shared.stats().guest_of.is_none()
        {
            self.control(ControlMsg::ConfigWatch);
        }
    }

    /// Subscribes to the machine's figures as the window asked, when the
    /// connection is up and the daemon has `HOST_STATS`.
    fn send_stats(&mut self) {
        let guest = self.shared.stats().guest_of.is_some();
        let Some(spec) = &self.stats_spec else {
            return;
        };
        if self.live() && self.server.features & features::HOST_STATS != 0 {
            let m = spec.request(guest);
            self.control(m);
        }
    }

    #[allow(clippy::too_many_lines)] // one arm per command
    fn command(&mut self, c: Cmd) {
        match c {
            Cmd::IntentSsh(id, i, remote) => {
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
                            let m = Message::Control(ControlMsg::IntentSsh {
                                id,
                                rev: self.rev,
                                intent: i,
                                remote,
                            });
                            match crabitty_session_proto::check_message(&m, &self.limits) {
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
                            match crabitty_session_proto::check_message(&m, &self.limits) {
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
                self.params.area = crabitty_session_proto::msg::Area { cols, rows };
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
                        cause: ChannelCloseCause::LinkEnded,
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
            Cmd::ChannelClose(chan) => {
                // The GUI's plugin closed it: the daemon's plugin is told;
                // nothing comes back to the window.
                if self.chans.remove(&chan).is_some() {
                    {
                        let mut st = self.shared.stats();
                        st.channels = st.channels.saturating_sub(1);
                    }
                    if self.live() {
                        self.send(Message::Plugin(PluginMsg::ChannelClose {
                            chan,
                            reason: ChannelCloseReason::Normal,
                        }));
                    }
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
            Cmd::History { pane, view_top } => {
                let Some(w) = lock(&self.ids).wire_pane_of(pane) else {
                    return;
                };
                if view_top == 0
                    && let Some(st) = self.panes.get_mut(&w)
                {
                    st.page_all = true;
                }
                self.page(w, view_top, Instant::now());
            }
            Cmd::Focus { tab, pane } => {
                if self.server.features & features::INDEPENDENT_VIEW == 0
                    || self.params.view != ViewMode::Independent
                    || !self.live()
                {
                    return;
                }
                let mapped = {
                    let ids = lock(&self.ids);
                    ids.wire_tab_of(tab).zip(ids.wire_pane_of(pane))
                };
                if let Some((tab, pane)) = mapped {
                    self.control(ControlMsg::IndependentFocus { tab, pane });
                }
            }
            Cmd::List => {
                if self.live() && self.lists < MAX_PENDING_LISTS {
                    self.lists += 1;
                    self.asks.push_back(Ask::List);
                    self.control(ControlMsg::ListSessions { dormant: false });
                } else {
                    self.shared.update(SessionUpdate::Sessions(Vec::new()));
                }
            }
            Cmd::Kick(control) => {
                let refused = if self.server.features & features::CONTROL == 0 {
                    Some(KICK_NO_CONTROL)
                } else if !self.live() {
                    Some(KICK_RECONNECTING)
                } else if self
                    .asks
                    .iter()
                    .filter(|a| matches!(a, Ask::Kick(_)))
                    .count()
                    >= MAX_PENDING_KICKS
                {
                    Some(KICK_TOO_MANY)
                } else {
                    None
                };
                if let Some(why) = refused {
                    self.shared.update(SessionUpdate::ControlKicked {
                        control,
                        outcome: KickOutcome::Failed(why.into()),
                    });
                } else if self.params.role == Role::ReadOnly {
                    // The daemon refuses it from a read-only client.
                    self.shared.update(SessionUpdate::ControlKicked {
                        control,
                        outcome: KickOutcome::Forbidden,
                    });
                } else {
                    self.asks.push_back(Ask::Kick(control));
                    self.control(ControlMsg::ControlKick { control });
                }
            }
            Cmd::BreakTab(tab, name) => {
                let wire = lock(&self.ids).wire_tab_of(tab);
                let waiting = self
                    .asks
                    .iter()
                    .filter(|a| matches!(a, Ask::Break(_)))
                    .count();
                let refused = if !self.live() {
                    Some(BREAK_RECONNECTING)
                } else if waiting >= MAX_PENDING_BREAKS {
                    Some("too many tabs are leaving their session at once")
                } else if wire.is_none() {
                    Some("the tab is not in this session")
                } else {
                    None
                };
                match (refused, wire) {
                    (None, Some(w)) => {
                        self.asks.push_back(Ask::Break(tab));
                        // Named as a new window's session is: the stem and
                        // the first free number, which the daemon picks.
                        let free_name = name.is_some();
                        self.control(ControlMsg::BreakTab {
                            tab: w,
                            name,
                            free_name,
                        });
                    }
                    (why, _) => self.shared.update(SessionUpdate::TabBroken {
                        tab,
                        result: Err(why.unwrap_or(BREAK_CLOSED).into()),
                    }),
                }
            }
            Cmd::MoveIn {
                call,
                into,
                what,
                select,
                confirmed,
            } => {
                // Into this session, `beside` is this process's id of a pane
                // of it; into another session, the daemon's already.
                let what = match what {
                    MoveWhat::Pane {
                        session,
                        pane,
                        beside: Some(b),
                        axis,
                    } if into == MoveInto::Attached => {
                        match lock(&self.ids).wire_pane_of(CorePaneId(b.0)) {
                            Some(w) => MoveWhat::Pane {
                                session,
                                pane,
                                beside: Some(w),
                                axis,
                            },
                            None => {
                                self.move_refused(call, ErrorCode::NotFound, MOVE_NO_BESIDE);
                                return;
                            }
                        }
                    }
                    w => w,
                };
                self.send_move(
                    call,
                    ControlMsg::MoveIn {
                        call,
                        into,
                        what,
                        select,
                        confirmed,
                    },
                );
            }
            Cmd::BreakPane {
                call,
                pane,
                name,
                free_name,
            } => {
                let Some(w) = lock(&self.ids).wire_pane_of(pane) else {
                    self.move_refused(call, ErrorCode::NotFound, MOVE_NO_PANE);
                    return;
                };
                self.send_move(
                    call,
                    ControlMsg::BreakPane {
                        call,
                        pane: w,
                        name,
                        free_name,
                    },
                );
            }
            Cmd::Place { window, raise } => {
                self.place = Some((window, raise));
                self.send_place();
            }
            Cmd::Stats(Some(spec)) => {
                let guest = self.shared.stats().guest_of.is_some();
                self.stats_spec = Some(spec.cleaned(guest));
                self.send_stats();
            }
            Cmd::Stats(None) => {
                if self.stats_spec.take().is_some()
                    && self.live()
                    && self.server.features & features::HOST_STATS != 0
                {
                    self.control(ControlMsg::StatsUnsubscribe);
                }
            }
            Cmd::WatchConfig => {
                self.config_watch = true;
                self.send_config_watch();
            }
            Cmd::Made => {
                let local = self
                    .wire
                    .as_ref()
                    .is_some_and(|w| w.peer.kind == PeerKind::Local);
                if !self.live() || !local {
                    // Asked again at the window's next look.
                    self.shared.stats().made_asked = false;
                } else if !self.asks.contains(&Ask::Made) {
                    self.asks.push_back(Ask::Made);
                    self.control(ControlMsg::ListSessions { dormant: false });
                }
            }
            Cmd::Folders => {
                // Only this machine's own service, of this account, with the
                // request, and one request at a time.
                let ok = self.live()
                    && self.server.features & features::AUTOMATION != 0
                    && self
                        .wire
                        .as_ref()
                        .is_some_and(|w| w.peer.kind == PeerKind::Local)
                    && self.shared.stats().guest_of.is_none();
                if !self.asks.contains(&Ask::Folders) {
                    if ok {
                        self.asks.push_back(Ask::Folders);
                        self.stats(|s| s.folder_requests += 1);
                        self.control(ControlMsg::TreeRequest2 { dormant: false });
                    } else {
                        self.shared.folders_done(None);
                    }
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
                self.acks(now);
                // Resyncs the rate held back, history a search still
                // wants, blobs not pushed in time (spec 6.6, 6.7, 6.13).
                let (resync, page): (Vec<PaneId>, Vec<PaneId>) = (
                    self.panes
                        .iter()
                        .filter(|(_, p)| p.resync_due)
                        .map(|(k, _)| *k)
                        .collect(),
                    self.panes
                        .iter()
                        .filter(|(_, p)| p.page_all)
                        .map(|(k, _)| *k)
                        .collect(),
                );
                for p in resync {
                    self.resync(p, now);
                }
                for p in page {
                    self.page(p, 0, now);
                }
                if self.server.features & features::IMAGES != 0 {
                    for hash in self.fetcher.requests(now) {
                        self.control(ControlMsg::BlobRequest { hash });
                    }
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
            Some(PeerKind::Shared) => "shared",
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
        // Transfers and requests of the lost connection are gone; the
        // mirrors stay (spec 6.10).
        self.fetcher = BlobFetcher::new(&self.limits);
        self.history_sent.clear();
        self.lists = 0;
        // Requests of the lost connection get no answer; the list of
        // programs is the daemon's to send again after the reattach.
        self.kicks_errored.clear();
        for a in std::mem::take(&mut self.asks) {
            match a {
                Ask::Kick(control) => self.shared.update(SessionUpdate::ControlKicked {
                    control,
                    outcome: KickOutcome::Failed(KICK_LOST.into()),
                }),
                Ask::Break(tab) => self.shared.update(SessionUpdate::TabBroken {
                    tab,
                    result: Err(BREAK_LOST.into()),
                }),
                Ask::Move(call) => self.move_refused(call, ErrorCode::Failed, MOVE_LOST),
                Ask::List => {}
                Ask::Made => self.shared.stats().made_asked = false,
                Ask::Folders => self.shared.folders_done(None),
            }
        }
        if std::mem::take(&mut self.controls_shown) {
            self.shared.update(SessionUpdate::Controls(Vec::new()));
        }
        self.guard.reset_prompts();
        self.close_channels(ChannelCloseCause::LinkEnded, "the connection was lost");
        for p in self.panes.values_mut() {
            p.screens_asked = false;
            if let Some(m) = &mut p.mirror {
                m.connection_lost();
            }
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
            Err(crabitty_session_transport::TransportError::BadAlias(b)) => {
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
        if d.guest_of().is_some() {
            hello.features &= crate::FOREIGN_OFFER;
        }
        let hold = || d.awaiting_user();
        let server = match wire.handshake(&self.chan, &hello, self.opts.timing.hello, &hold) {
            Ok(s) => s,
            Err(ClientError::Protocol(e)) => {
                self.violation_on(&mut wire, &e);
                return;
            }
            Err(ClientError::Refused {
                reason:
                    reason
                    @ (RefuseReason::Version | RefuseReason::SavedState | RefuseReason::Forbidden),
                message,
            }) => {
                lock(&self.shared.st).refused = Some(reason);
                self.close(format!("the session daemon refused: {message}"));
                return;
            }
            Err(_) => {
                self.retry_later();
                return;
            }
        };
        let same_epoch = server.daemon_epoch == self.server.daemon_epoch;
        let resume = if same_epoch {
            // Each byte-mode mirror names its position and digest; the
            // daemon resumes its stream or sends a snapshot.
            let panes: Vec<ResumePane> = self
                .panes
                .iter()
                .filter_map(|(p, st)| {
                    let m = st.mirror.as_ref()?;
                    if st.waiting || m.awaiting_snapshot() || m.is_screen_mode() {
                        return None;
                    }
                    Some(ResumePane {
                        pane: *p,
                        instance: m.instance(),
                        applied_seq: m.seq(),
                        digest: m.digest(),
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
                self.close(format!("the session daemon broke the protocol: {e}"));
                return;
            }
            Err(ClientError::Daemon {
                code: ErrorCode::NotFound,
                ..
            }) => {
                self.ended();
                return;
            }
            Err(ClientError::Daemon { message, .. }) => {
                self.close(format!("the session daemon refused to reattach: {message}"));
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
                    reason: crabitty_session_proto::msg::GoneReason::Closed,
                });
            }
            self.unacked.clear();
        }
        // Another daemon, or the same after a hand-over to another build:
        // what the old one said of the config file is not this one's word
        // (it answers again at once when it has the feature).
        let other_daemon = !same_epoch || server.app_version != self.server.app_version;
        self.server = server;
        {
            let mut st = self.shared.stats();
            st.features = self.server.features;
            st.server_role = (self.server.admin, self.server.role_ceiling);
            st.greeting = (self.server.daemon_epoch, self.server.app_version.clone());
            if other_daemon {
                st.config_problem = None;
            }
        }
        self.wire = Some(wire);
        self.phase = Phase::Live;
        self.snapshot_strikes = 0;
        if let Err(e) = self.attached(attached, true) {
            self.close(format!("the session daemon broke the protocol: {e}"));
            return;
        }
        self.screen_mode = false;
        self.shared
            .state(ConnectionState::Connected { screen_mode: false });
        // What this connection said of itself and asked for goes again on
        // the new one.
        self.send_place();
        self.send_stats();
        self.send_config_watch();
        if let Some(e) = &self.opts.events {
            e.restored(u64::try_from(lost_at.elapsed().as_millis()).unwrap_or(u64::MAX));
        }
        // Resumed panes get no snapshot: their wants go to the new fetcher.
        let now = Instant::now();
        let panes: Vec<PaneId> = self.panes.keys().copied().collect();
        for p in panes {
            self.want_blobs(p, now);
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
        self.close(format!("the session daemon broke the protocol: {e}"));
    }
}

fn w_gone(w: &Option<Wire>) -> bool {
    w.as_ref().is_none_or(|w| w.ended)
}

/// Checks a record stream (spec 6.5, 6.13): known tags, `Data` of 1 to
/// 65 536 bytes, `Resized` within vt-core's grid limits.
fn check_records(b: &[u8]) -> Result<(), ProtoError> {
    use crabitty_vt_core::config::{MAX_COLS, MAX_ROWS};
    for r in RecordReader::new(b) {
        if let (_, Record::Resized { cols, rows, .. }) = r?
            && (!(1..=MAX_COLS).contains(&cols) || !(1..=MAX_ROWS).contains(&rows))
        {
            return Err(ProtoError::Record("resize outside the engine's limits"));
        }
    }
    Ok(())
}
