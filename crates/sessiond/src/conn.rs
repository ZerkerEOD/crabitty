//! Per-connection reader and scheduler threads (spec 3.3, 4.2 item 3, 6.2,
//! 6.3, 6.8, 6.11 to 6.13): the bridge preamble, the hello and feature
//! negotiation, lane priority and fragment bounds, input routed past the
//! actor, read-only input refused at the reader, the request rates and
//! the daemon-to-client caps, keepalive and timeouts.
//!
//! Owner: WP-STREAM (spec 26.3).
//!
//! # Threads
//! [`spawn`] starts two threads per accepted connection:
//!
//! - The **reader** owns the `Box<dyn Transport>` and blocks in `read`. It
//!   reads the optional bridge preamble (replacing the peer with
//!   `PeerInfo::via_bridge`), the `ClientHello` (within the hello deadline
//!   and the 4 KiB hello cap; anything else first closes the connection),
//!   negotiates, then calls `Decoder::set_features` and
//!   `Decoder::set_max_frame` with the result before decoding anything
//!   else. Afterwards it decodes frames and routes each message: input
//!   straight to the pane's [`InputSink`] (role check against a snapshot
//!   of the connection's [`Routes`], spec 3.3: never through the actor),
//!   acks and history, resync and blob requests to the scheduler, plugin
//!   channel messages to the channel port, hook calls to the actor with a
//!   reply waiter, everything else to the actor as `ActorMsg::Control`.
//! - The **scheduler** owns the split writer and the `Encoder`: it frames
//!   messages by lane priority (control, input, stream, plugin, bulk;
//!   fragments bounded per lane), pulls pane output from rings within
//!   credits ([`crate::stream::Streams`]), applies the daemon-to-client
//!   gates of 6.13, sends keepalives and enforces the hello deadline and
//!   the idle timeout. Writes block on a slow client; nothing else does
//!   (the actor's sends are queued; panes never wait, spec 6.9).
//!
//! Either side ends the connection through `Transport::shutdown_handle`
//! (taken before the transport moved into the reader): the blocked read
//! returns end of file, a blocked write fails. The reader then joins the
//! scheduler and posts `ActorMsg::ConnClosed` exactly once (only for a
//! connection the actor was told about with `ActorMsg::Accepted`).
//!
//! # The actor's side
//! The actor reaches a connection through its [`ConnHandle`] (from
//! [`Connections`], filled by [`spawn`] before the hello can complete):
//! [`ConnHandle::hello`] says what the client negotiated,
//! [`ConnHandle::send`] queues a message, [`ConnHandle::set_routes`]
//! publishes the attached client's role and input sinks,
//! [`ConnHandle::subscribe`] / [`ConnHandle::unsubscribe`] start and stop
//! pane streams, [`ConnHandle::wake`] reports new pane output, and
//! [`ConnHandle::close`] ends the connection.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crabitty_session_proto::ids::{ChanId, ClientId, Instance, PaneId};
use crabitty_session_proto::intent::IntentOutcome;
use crabitty_session_proto::msg::{
    BulkMsg, ByeReason, ClientKind, ControlMsg, ErrorAbout, ErrorCode, GoneReason, InputMsg,
    LimitSummary, PluginMsg as WirePluginMsg, RefuseReason, Role, StreamMsg,
};
use crabitty_session_proto::{
    DEFAULT_MAX_FRAME, Decoder, Encoder, FRAME_HEADER_LEN, FrameHeader, Lane, Limits,
    MAX_MAX_FRAME, MIN_MAX_FRAME, Message, PROTO_VERSION, features, kind_of,
};
use crabitty_session_transport::preamble::{self, PREAMBLE_LEN};
use crabitty_session_transport::{PeerInfo, PeerKind, ShutdownHandle, Transport};

use crate::credits::{ClientRates, ClockAction, ConnClock, Dropped, LogGate, OutboundGate};
use crate::msg::{ActorMsg, ChannelMsg, CloseReason, ConnId, HookCall, HookReplyTx};
use crate::stream::{InputSink, StreamConfig, StreamStats, Streams, Subscription};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ------------------------------------------------------------------ configuration

/// What the daemon says about itself in the `ServerHello` (spec 6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerInfo {
    /// The daemon's build version (at most 64 bytes).
    pub app_version: String,
    /// Random at daemon start (spec 3.4).
    pub daemon_epoch: u64,
    /// Host label (at most 255 bytes).
    pub host_label: String,
    /// The daemon identity key's id, once it has one.
    pub daemon_key_id: Option<[u8; 16]>,
    /// The daemon engine's conformance revision.
    pub conformance_rev: u32,
    /// The newest saved-state layout the daemon writes (it also writes
    /// the older layouts vt-core can down-convert to, 4.4).
    pub saved_state_version: u32,
    /// Feature bits the daemon offers.
    pub features: u64,
    /// Largest frame body the daemon accepts and sends.
    pub max_frame: u32,
    /// The daemon's configured limits (4.5).
    pub limits: LimitSummary,
}

impl ServerInfo {
    /// This build's values for everything but the per-daemon fields: its
    /// version is the build stamp ([`crabitty_brand::VERSION_TEXT`]), by
    /// which a window tells a daemon an install left running from the
    /// program installed since.
    #[must_use]
    pub fn new(daemon_epoch: u64, host_label: String, limits: LimitSummary) -> Self {
        Self {
            app_version: crabitty_brand::VERSION_TEXT.to_owned(),
            daemon_epoch,
            host_label,
            daemon_key_id: None,
            conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
            saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
            features: features::OFFERED,
            max_frame: MAX_MAX_FRAME,
            limits,
        }
    }
}

/// The oldest saved-state layout the daemon can still write (vt-core's
/// down-conversion, spec 4.4).
pub const OLDEST_SAVED_STATE_VERSION: u32 =
    crabitty_vt_core::snapshot::SAVED_STATE_VERSION_NO_IMAGES;

/// Times a connection keeps (spec 6.3, 6.11); tests shorten them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeouts {
    /// Preamble and hello together (5 s).
    pub hello: Duration,
    /// Nothing received (30 s).
    pub idle: Duration,
    /// Nothing sent: send a `Ping` (5 s, plus
    /// [`crate::credits::DAEMON_PING_SLACK`]).
    pub ping: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            hello: Duration::from_secs(5),
            idle: crate::credits::IDLE_TIMEOUT,
            ping: crate::credits::PING_AFTER + crate::credits::DAEMON_PING_SLACK,
        }
    }
}

/// Where the reader posts actor messages (the actor's queue).
pub trait ActorPort: Send + Sync {
    /// Posts `m`; a gone actor is ignored.
    fn post(&self, m: ActorMsg);
}

impl ActorPort for mpsc::Sender<ActorMsg> {
    fn post(&self, m: ActorMsg) {
        let _ = self.send(m);
    }
}

impl ActorPort for SyncSender<ActorMsg> {
    fn post(&self, m: ActorMsg) {
        let _ = self.send(m);
    }
}

/// Where plugin-channel messages from clients go (the plugin host's
/// `PluginsPort::channel`, spec 6.12).
pub type ChannelPort = Arc<dyn Fn(ChannelMsg) + Send + Sync>;

/// A log line sink (the daemon's log; tests collect lines).
pub type LogSink = Arc<dyn Fn(&str) + Send + Sync>;

/// The clock the per-client request rates read (intents, history, blob
/// and resync requests; spec 6.13): `Instant::now` in the daemon, a held
/// instant in tests so a burst is judged without the bucket refilling.
pub type RateClock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Pending (pre-handshake) connections, daemon-wide (spec 4.5: 16 by
/// default). Cloned into every [`ConnConfig`].
#[derive(Clone, Debug)]
pub struct PendingSlots {
    used: Arc<AtomicUsize>,
    max: usize,
}

impl PendingSlots {
    /// At most `max` connections before their hello completes.
    #[must_use]
    pub fn new(max: usize) -> Self {
        Self {
            used: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    /// Connections still in their handshake.
    #[must_use]
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }

    fn enter(&self) -> Option<PendingGuard> {
        let mut n = self.used.load(Ordering::Acquire);
        loop {
            if n >= self.max {
                return None;
            }
            match self
                .used
                .compare_exchange(n, n + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(PendingGuard(self.used.clone())),
                Err(v) => n = v,
            }
        }
    }
}

#[derive(Debug)]
struct PendingGuard(Arc<AtomicUsize>);

/// The slot a connection holds until its hello completes: one of the
/// daemon's, or one of the guests'.
#[derive(Debug)]
#[allow(dead_code)] // held for its `Drop`
enum HelloSlot {
    Daemon(PendingGuard),
    Guest(crate::sharing::GuestGuard),
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Everything a connection needs from the daemon.
#[derive(Clone)]
pub struct ConnConfig {
    /// Caps (6.9, 6.13).
    pub limits: Limits,
    /// The hello contents.
    pub server: ServerInfo,
    /// History rows in a byte-mode snapshot (`session.snapshot_history_rows`).
    pub snapshot_history_rows: usize,
    /// The actor's queue.
    pub actor: Arc<dyn ActorPort>,
    /// Plugin channels (`None`: every `ChannelOpen` is refused).
    pub channels: Option<ChannelPort>,
    /// Log lines.
    pub log: LogSink,
    /// The daemon's pending-connection slots (`None`: unlimited). Never
    /// taken by a peer from another account.
    pub pending: Option<PendingSlots>,
    /// The pending slots of peers from other accounts (`None`:
    /// unlimited); apart from `pending`, so they never use the owner's.
    pub guests: Option<crate::sharing::GuestSlots>,
    /// The registry the actor looks connections up in.
    pub registry: Connections,
    /// Timeouts.
    pub timeouts: Timeouts,
    /// The clock of the per-client request rates.
    pub rate_clock: RateClock,
    /// The dialler (supporter-services 6.5; `None`: `Dial` goes to the
    /// actor, which answers `Unsupported`).
    pub dial: Option<Arc<dyn crate::msg::DialPort>>,
}

impl std::fmt::Debug for ConnConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnConfig")
            .field("server", &self.server)
            .field("timeouts", &self.timeouts)
            .finish_non_exhaustive()
    }
}

impl ConnConfig {
    /// A configuration with the spec's defaults.
    #[must_use]
    pub fn new(server: ServerInfo, actor: Arc<dyn ActorPort>, registry: Connections) -> Self {
        Self {
            limits: Limits::default(),
            snapshot_history_rows: 1000,
            server,
            actor,
            channels: None,
            log: Arc::new(|line: &str| eprintln!("{line}")),
            pending: None,
            guests: None,
            registry,
            timeouts: Timeouts::default(),
            rate_clock: Arc::new(Instant::now),
            dial: None,
        }
    }
}

// ------------------------------------------------------------------ hello

/// What the client negotiated (spec 6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelloInfo {
    /// The client's kind.
    pub client_kind: ClientKind,
    /// The client's build version (at most 64 bytes; display only).
    pub app_version: String,
    /// The negotiated feature bits.
    pub features: u64,
    /// The negotiated frame cap.
    pub max_frame: u32,
    /// The client's conformance revision.
    pub conformance_rev: u32,
    /// The saved-state layout version the daemon sends this client.
    pub saved_state_version: u32,
    /// The client says it is resuming.
    pub resume: bool,
    /// The revisions differ: every pane streams in screen mode (4.4).
    pub screens_only: bool,
}

/// The result of a hello.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelloOutcome {
    /// Accepted: the negotiated values and the `ServerHello` to send.
    Accept(HelloInfo, ControlMsg),
    /// Refused: the `Refused` to send before closing.
    Refuse(ControlMsg),
    /// Closed without a reply (not a hello, wrong magic).
    Close(&'static str),
}

/// Negotiates a `ClientHello` (spec 6.3, 4.4): the major version must be
/// in the client's range; the saved-state version is the newest the
/// client reads that the daemon can write; features are the
/// intersection; `max_frame` the minimum. A conformance revision other
/// than the daemon's needs `SCREEN_MODE` (refused otherwise: the client
/// can only be served snapshots).
#[must_use]
pub fn negotiate(hello: &ControlMsg, s: &ServerInfo, peer: &PeerInfo) -> HelloOutcome {
    let ControlMsg::ClientHello {
        magic,
        versions,
        app_version,
        client_kind,
        features: client_features,
        conformance_rev,
        saved_state_versions,
        max_frame,
        resume,
    } = hello
    else {
        return HelloOutcome::Close("the first message is not a hello");
    };
    if *magic != crabitty_brand::SESSION_PROTO_MAGIC {
        return HelloOutcome::Close("wrong hello magic");
    }
    let major = PROTO_VERSION.0;
    let refuse = |reason, message: &str| {
        HelloOutcome::Refuse(ControlMsg::Refused {
            reason,
            daemon_versions: [major, major],
            message: message.to_owned(),
        })
    };
    if !(versions[0] <= major && major <= versions[1]) {
        return refuse(
            RefuseReason::Version,
            "protocol version mismatch: attach with a matching client",
        );
    }
    if !(MIN_MAX_FRAME..=MAX_MAX_FRAME).contains(max_frame) {
        return HelloOutcome::Close("max_frame out of range");
    }
    let Some(version) = saved_state_versions
        .iter()
        .copied()
        .filter(|v| (OLDEST_SAVED_STATE_VERSION..=s.saved_state_version).contains(v))
        .max()
    else {
        return refuse(
            RefuseReason::SavedState,
            "the client cannot read this daemon's saved states: update the client",
        );
    };
    // A peer from another account is offered the guest features only,
    // so the codec refuses every kind of another feature in both
    // directions, whatever the client asked for.
    let guest = peer.kind == PeerKind::Shared;
    let offered = if guest {
        s.features & GUEST_FEATURES
    } else {
        s.features
    };
    let negotiated = client_features & offered;
    let screens_only = *conformance_rev != s.conformance_rev;
    if screens_only && negotiated & features::SCREEN_MODE == 0 {
        return refuse(
            RefuseReason::Version,
            "engine revisions differ and the client has no screen mode: update the client",
        );
    }
    let frame = (*max_frame).min(s.max_frame).max(MIN_MAX_FRAME);
    let info = HelloInfo {
        client_kind: *client_kind,
        app_version: app_version.clone(),
        features: negotiated,
        max_frame: frame,
        conformance_rev: *conformance_rev,
        saved_state_version: version,
        resume: *resume,
        screens_only,
    };
    let reply = ControlMsg::ServerHello {
        version: major,
        app_version: s.app_version.clone(),
        daemon_epoch: s.daemon_epoch,
        host_label: s.host_label.clone(),
        daemon_key_id: s.daemon_key_id,
        conformance_rev: s.conformance_rev,
        saved_state_version: version,
        features: negotiated,
        max_frame: frame,
        admin: peer.admin && !guest,
        role_ceiling: peer.role_ceiling,
        limits: s.limits,
    };
    HelloOutcome::Accept(info, reply)
}

fn hello_kind() -> u8 {
    kind_of(&Message::Control(ControlMsg::ClientHello {
        magic: [0; 8],
        versions: [0; 2],
        app_version: String::new(),
        client_kind: ClientKind::Test,
        features: 0,
        conformance_rev: 0,
        saved_state_versions: Vec::new(),
        max_frame: 0,
        resume: false,
    }))
    .1
}

/// Checks the first frame header of a connection (after any preamble):
/// it must be a whole `ClientHello` (control lane, no flags) within the
/// hello cap (spec 6.3, 6.13). Returns its body length.
pub fn check_hello_header(first8: &[u8; 8], l: &Limits) -> Result<usize, &'static str> {
    let h = FrameHeader::parse(first8).ok_or("malformed frame header")?;
    if h.lane != Lane::Control || h.kind != hello_kind() {
        return Err("a frame before the hello");
    }
    if h.flags != 0 {
        return Err("a fragmented or compressed hello");
    }
    if h.len as usize > l.hello_bytes {
        return Err("hello over its cap");
    }
    Ok(h.len as usize)
}

/// Whether a client may send this message to the daemon at all; any other
/// closes the connection with `Error{Protocol}` (spec 6.3, 6.13). The
/// first `ClientHello` is handled before this applies.
#[must_use]
pub fn client_may_send(m: &Message) -> bool {
    match m {
        Message::Control(c) => match c {
            ControlMsg::Ping { .. }
            | ControlMsg::Pong { .. }
            | ControlMsg::Bye { .. }
            | ControlMsg::Error { .. }
            | ControlMsg::ListSessions { .. }
            | ControlMsg::NewSession { .. }
            | ControlMsg::Attach { .. }
            | ControlMsg::Detach
            | ControlMsg::DetachClients { .. }
            | ControlMsg::KillSession { .. }
            | ControlMsg::KillIdleSession { .. }
            | ControlMsg::RenameSession { .. }
            | ControlMsg::KillServer { .. }
            | ControlMsg::Resurrect { .. }
            | ControlMsg::Intent { .. }
            | ControlMsg::ClientArea { .. }
            | ControlMsg::Presence(_)
            | ControlMsg::ViewMode(_)
            | ControlMsg::IndependentFocus { .. }
            | ControlMsg::Subscribe { .. }
            | ControlMsg::Unsubscribe { .. }
            | ControlMsg::Ack { .. }
            | ControlMsg::HistoryRequest { .. }
            | ControlMsg::ResyncRequest { .. }
            | ControlMsg::BlobRequest { .. }
            | ControlMsg::ClipboardAnswer { .. }
            | ControlMsg::ConfirmAnswer { .. }
            | ControlMsg::ListProfiles
            | ControlMsg::EventsSubscribe { .. }
            | ControlMsg::WatchRequest(_)
            | ControlMsg::HookCall { .. }
            | ControlMsg::IdentityRequest
            | ControlMsg::WatchInstall { .. }
            | ControlMsg::Unwatch { .. }
            | ControlMsg::UnwatchHost { .. }
            | ControlMsg::RelayEnroll { .. }
            | ControlMsg::RelayStatus
            | ControlMsg::NotifyTest { .. }
            | ControlMsg::SecretSet { .. }
            | ControlMsg::SecretDelete { .. }
            | ControlMsg::TmuxAdopt { .. }
            | ControlMsg::TmuxPane { .. }
            | ControlMsg::WhereAmI
            | ControlMsg::VerifyLog
            | ControlMsg::SetSizePolicy { .. }
            // Command records (session-control spec 2.10).
            | ControlMsg::CommandsRequest { .. }
            // Control calls (session-control spec 4 and 5): opening a
            // control attachment, its calls, cancelling one, and a client
            // removing one.
            | ControlMsg::CallCancel { .. }
            | ControlMsg::ControlOpen { .. }
            | ControlMsg::PaneSend { .. }
            | ControlMsg::PaneCapture { .. }
            | ControlMsg::PaneRead { .. }
            | ControlMsg::PaneWait { .. }
            | ControlMsg::PaneRun { .. }
            | ControlMsg::ControlKick { .. }
            // Tokens (the actor checks who asks).
            | ControlMsg::TokenMint { .. }
            | ControlMsg::TokenList
            | ControlMsg::TokenRevoke { .. }
            // The owner asks for the state of sharing with other accounts.
            | ControlMsg::SharingStatusRequest
            // The overview: the tree of sessions and a peek at a pane.
            | ControlMsg::TreeRequest { .. }
            | ControlMsg::PanePeek { .. }
            // Programs that drive sessions (the actor checks who asks and
            // which connection it comes on).
            | ControlMsg::ManageLayout { .. }
            | ControlMsg::TreeRequest2 { .. }
            | ControlMsg::PaneCapture2 { .. }
            | ControlMsg::NewSession2 { .. }
            | ControlMsg::ForgetDormant { .. }
            | ControlMsg::PaneInput { .. }
            | ControlMsg::PanePaste { .. }
            | ControlMsg::ScreenWatch { .. }
            | ControlMsg::ScreenAck { .. }
            | ControlMsg::ScreenUnwatch { .. }
            // A window as a session (the actor checks who asks and which
            // connection it comes on).
            | ControlMsg::ClientEnv { .. }
            | ControlMsg::NewSessionLayout { .. }
            | ControlMsg::NewSessionLayout2 { .. }
            | ControlMsg::BreakTab { .. }
            // Bring here, who shows a session and the machine's figures
            // (the actor checks who asks and which connection it comes on).
            | ControlMsg::MoveIn { .. }
            | ControlMsg::BreakPane { .. }
            | ControlMsg::ClientPlace { .. }
            | ControlMsg::RaiseView { .. }
            | ControlMsg::StatsSubscribe { .. }
            | ControlMsg::StatsUnsubscribe
            // Whether the daemon could read its config file (the actor
            // refuses a peer from another account and a control
            // connection).
            | ControlMsg::ConfigWatch
            // A pane that is a connection: an intent, with the same rules;
            // the connections of a session layout's panes, as the layout.
            | ControlMsg::IntentSsh { .. }
            | ControlMsg::LayoutRemotes { .. } => true,
            // Phase 6 requests (supporter-services spec 6.4); the actor
            // applies their transport and role rules (`actor::phase6`).
            ControlMsg::PairRequest { .. }
            | ControlMsg::InviteCreate { .. }
            | ControlMsg::InviteCancel { .. }
            | ControlMsg::JoinDeposit { .. }
            | ControlMsg::DeviceAdd { .. }
            | ControlMsg::DeviceProof { .. }
            | ControlMsg::DevicesList
            | ControlMsg::DeviceSet { .. }
            | ControlMsg::DeviceRevoke { .. }
            | ControlMsg::EnrollNonce
            | ControlMsg::EnrollOverSsh { .. }
            | ControlMsg::RotateDeviceKey { .. }
            | ControlMsg::RotationAck { .. }
            | ControlMsg::WatchPaired { .. }
            | ControlMsg::PushTarget { .. }
            | ControlMsg::TicketRenew
            | ControlMsg::IdentityRequest2 { .. }
            | ControlMsg::Dial { .. }
            | ControlMsg::DaemonInfo
            | ControlMsg::ServiceSet { .. }
            | ControlMsg::ServiceClear { .. }
            | ControlMsg::ServiceStatus { .. }
            | ControlMsg::GrantDeposit { .. }
            | ControlMsg::GrantNeeds
            | ControlMsg::SyncStatus
            | ControlMsg::JoinFetch { .. }
            | ControlMsg::ManagedApply { .. }
            | ControlMsg::PairVia { .. }
            | ControlMsg::RotateDaemonKey { .. }
            | ControlMsg::SyncNow
            | ControlMsg::SyncRotate
            | ControlMsg::SyncRecovery
            | ControlMsg::SyncInvite
            | ControlMsg::SyncJoin { .. }
            | ControlMsg::RotateRoute
            | ControlMsg::KnownDaemons
            | ControlMsg::RotateOwnKey { .. }
            | ControlMsg::BrokerLinkStatus
            | ControlMsg::JoinMint { .. }
            // Phase 7 (mobile spec 18.2; supporter-services 10.2 as
            // amended).
            | ControlMsg::DeviceLeave
            | ControlMsg::NotifyEpochAck { .. } => true,
            ControlMsg::PairedVia { .. }
            | ControlMsg::PairViaCheck { .. }
            | ControlMsg::DaemonKeyRotation { .. }
            | ControlMsg::RecoveryCode { .. }
            | ControlMsg::SyncInviteUri { .. }
            | ControlMsg::KnownDaemonsReply { .. }
            | ControlMsg::OwnKeyRotation { .. }
            | ControlMsg::BrokerLinkStatusReply { .. }
            | ControlMsg::JoinMinted { .. } => false,
            // The answers to a call and to a control open, and the list
            // of control attachments.
            ControlMsg::CommandsReply { .. }
            | ControlMsg::CallError { .. }
            | ControlMsg::ControlOpened { .. }
            | ControlMsg::PaneSent { .. }
            | ControlMsg::PaneCaptured { .. }
            | ControlMsg::PaneRows { .. }
            | ControlMsg::PaneWaited { .. }
            | ControlMsg::PaneRan { .. }
            | ControlMsg::TokenMinted { .. }
            | ControlMsg::TokenListed { .. }
            | ControlMsg::ControlNotice { .. }
            | ControlMsg::SharingStatus { .. }
            | ControlMsg::SharingStatus2 { .. }
            | ControlMsg::SharingStatus3 { .. }
            | ControlMsg::Roster { .. }
            | ControlMsg::SessionTree { .. }
            | ControlMsg::PanePeeked { .. }
            // The answers to the requests of programs that drive sessions,
            // and the screen stream.
            | ControlMsg::ManageDone { .. }
            | ControlMsg::SessionTree2 { .. }
            | ControlMsg::PaneCaptured2 { .. }
            | ControlMsg::Created2 { .. }
            | ControlMsg::ForgetDone { .. }
            | ControlMsg::PaneInputDone { .. }
            | ControlMsg::ScreenFrame { .. }
            | ControlMsg::ScreenGone { .. }
            | ControlMsg::SessionBuilt { .. }
            | ControlMsg::MovedIn { .. }
            | ControlMsg::SessionMerged { .. }
            | ControlMsg::SessionShown { .. }
            | ControlMsg::RaiseDone { .. }
            | ControlMsg::RaiseAsked { .. }
            | ControlMsg::HostStats(_)
            | ControlMsg::ConfigState { .. } => false,
            ControlMsg::Paired { .. }
            | ControlMsg::Invitation { .. }
            | ControlMsg::Proof { .. }
            | ControlMsg::Devices { .. }
            | ControlMsg::Nonce { .. }
            | ControlMsg::DaemonRotation { .. }
            | ControlMsg::WatchPairedGranted { .. }
            | ControlMsg::NotifyEpoch { .. }
            | ControlMsg::TicketIssued { .. }
            | ControlMsg::Dialed { .. }
            | ControlMsg::DaemonInfoReply { .. }
            | ControlMsg::ServiceStatusReply { .. }
            | ControlMsg::GrantNeedsReply { .. }
            | ControlMsg::SyncStatusReply(_)
            | ControlMsg::JoinWrap { .. }
            | ControlMsg::ManagedApplied { .. } => false,
            ControlMsg::ClientHello { .. }
            | ControlMsg::ServerHello { .. }
            | ControlMsg::Refused { .. }
            | ControlMsg::Done
            | ControlMsg::SessionList { .. }
            | ControlMsg::Created { .. }
            | ControlMsg::Attached { .. }
            | ControlMsg::IntentResult { .. }
            | ControlMsg::LayoutUpdate { .. }
            | ControlMsg::SessionSize { .. }
            | ControlMsg::PaneMeta { .. }
            | ControlMsg::TrayPreview { .. }
            | ControlMsg::ClipboardWrite { .. }
            | ControlMsg::ClipboardRead { .. }
            | ControlMsg::Notify { .. }
            | ControlMsg::ConfirmRequest(_)
            | ControlMsg::Profiles { .. }
            | ControlMsg::EventNotice { .. }
            | ControlMsg::WatchGranted(_)
            | ControlMsg::HookReply { .. }
            | ControlMsg::IdentityKey { .. }
            | ControlMsg::RelayStatusReply(_)
            | ControlMsg::TmuxPaneIs { .. }
            | ControlMsg::Here { .. }
            | ControlMsg::Nowhere
            | ControlMsg::LogVerdict(_) => false,
        },
        Message::Input(_) => true,
        Message::Stream(_) | Message::Bulk(_) => false,
        Message::Plugin(p) => match p {
            WirePluginMsg::ChannelOpen { .. }
            | WirePluginMsg::ChannelData { .. }
            | WirePluginMsg::ChannelClose { .. } => true,
            WirePluginMsg::ChannelOpened { .. } | WirePluginMsg::ChannelRefused { .. } => false,
        },
    }
}

/// The features a peer from another account (`PeerKind::Shared`) is
/// offered, whatever it asks for: compression, images, screen mode, input
/// acknowledgements, tray previews, its own view, command records of the
/// session it is attached to, the control calls on the sessions it was
/// given (with the role of its entry as their ceiling, never a token), who
/// else is attached to it, the overview of the sessions it was given, and
/// of the commands of programs that drive sessions the reading and typing
/// ones (the kind lists below leave out every request that manages), who
/// shows the sessions it may list (every view without its process, window
/// or raise), the figures of the machine (no disk, no command), and pane
/// moves inside the session it shares (`PANE_MOVES`: a pane to a tab of
/// its own, into another tab, swapped with a neighbour; a pane brought in
/// as a tab from another session stays out of reach, as bring here does).
/// Never bring here (`MOVE_IN`): a guest moves nothing between sessions. A
/// feature added later is not here until somebody decides that it is for
/// guests.
pub const GUEST_FEATURES: u64 = features::ZSTD
    | features::IMAGES
    | features::SCREEN_MODE
    | features::INPUT_ACKS
    | features::TRAY_PREVIEW
    | features::INDEPENDENT_VIEW
    | features::COMMANDS
    | features::CONTROL
    | features::OVERVIEW
    | features::AUTOMATION
    | features::PASTE
    | features::ROSTER
    | features::SHOWN
    | features::HOST_STATS
    | features::PANE_MOVES;

/// The answer to a request that a client may make and a peer from another
/// account may not.
pub const GUEST_REFUSED: &str = "not available on a shared connection";

/// How many such answers one connection gets in a second; the next one
/// closes it.
pub const GUEST_REFUSALS_PER_SEC: usize = 10;

/// Whether a peer from another account may send this control message.
/// An allow list: every kind is named, and a new kind does not compile
/// until it is placed. Place it under `false` unless there is a reason
/// and a test for the other. The actor asks again
/// ([`crate::actor`]), so a path that skips the reader is covered too.
#[must_use]
pub fn guest_may_send_control(c: &ControlMsg) -> bool {
    match c {
        // Liveness and leaving.
        ControlMsg::Ping { .. }
        | ControlMsg::Pong { .. }
        | ControlMsg::Bye { .. }
        | ControlMsg::Error { .. }
        // Sessions in the peer's scope: list, attach, detach.
        | ControlMsg::ListSessions { .. }
        | ControlMsg::Attach { .. }
        | ControlMsg::Detach
        // Using the attached session; the role and the guest intent list
        // apply to an intent.
        | ControlMsg::Intent { .. }
        | ControlMsg::ClientArea { .. }
        | ControlMsg::Presence(_)
        | ControlMsg::ViewMode(_)
        | ControlMsg::IndependentFocus { .. }
        // Panes of the attached session only.
        | ControlMsg::Subscribe { .. }
        | ControlMsg::Unsubscribe { .. }
        | ControlMsg::Ack { .. }
        | ControlMsg::HistoryRequest { .. }
        | ControlMsg::ResyncRequest { .. }
        | ControlMsg::BlobRequest { .. }
        // Command records of a pane of the attached session.
        | ControlMsg::CommandsRequest { .. }
        // A control attachment on a session of its scope, its calls on the
        // panes of that session and the cancelling of one (the actor gives
        // it the role of its entry as the ceiling and refuses a token; a
        // session outside the scope answers as one that does not exist).
        | ControlMsg::ControlOpen { .. }
        | ControlMsg::PaneSend { .. }
        | ControlMsg::PaneCapture { .. }
        | ControlMsg::PaneRead { .. }
        | ControlMsg::PaneWait { .. }
        | ControlMsg::PaneRun { .. }
        | ControlMsg::CallCancel { .. }
        // The tree of the sessions of its scope and a peek at one of their
        // panes (the actor answers within the scope; a peek is not an
        // attachment and is written to the owner's log).
        | ControlMsg::TreeRequest { .. }
        | ControlMsg::PanePeek { .. }
        // The same with each pane's process facts (the actor leaves the
        // process id out for a guest), a capture with colours and modes, typing
        // with key names, and the screen stream of the panes of its scope.
        | ControlMsg::TreeRequest2 { .. }
        | ControlMsg::PaneCapture2 { .. }
        | ControlMsg::PaneInput { .. }
        | ControlMsg::PanePaste { .. }
        | ControlMsg::ScreenWatch { .. }
        | ControlMsg::ScreenAck { .. }
        | ControlMsg::ScreenUnwatch { .. }
        // Which window shows its attachment (taken and never passed on: a
        // guest's view is sent to nobody with a process, a window or a
        // raise), and the figures of the machine (sent without disks and
        // commands).
        | ControlMsg::ClientPlace { .. }
        | ControlMsg::StatsSubscribe { .. }
        | ControlMsg::StatsUnsubscribe => true,
        // Creating, ending and managing sessions and the daemon, and a
        // window's environment and its sessions.
        ControlMsg::NewSession { .. }
        | ControlMsg::ClientEnv { .. }
        | ControlMsg::NewSessionLayout { .. }
        | ControlMsg::NewSessionLayout2 { .. }
        | ControlMsg::BreakTab { .. }
        | ControlMsg::ManageLayout { .. }
        | ControlMsg::NewSession2 { .. }
        | ControlMsg::ForgetDormant { .. }
        | ControlMsg::DetachClients { .. }
        | ControlMsg::KillSession { .. }
        | ControlMsg::KillIdleSession { .. }
        | ControlMsg::RenameSession { .. }
        | ControlMsg::KillServer { .. }
        | ControlMsg::SetSizePolicy { .. }
        | ControlMsg::Resurrect { .. }
        // Answers to questions a guest is never asked.
        | ControlMsg::ClipboardAnswer { .. }
        | ControlMsg::ConfirmAnswer { .. }
        // The owner's settings, events, hooks, notifications, relay,
        // secrets, audit log, tmux and window hand-over.
        | ControlMsg::ListProfiles
        | ControlMsg::EventsSubscribe { .. }
        | ControlMsg::HookCall { .. }
        | ControlMsg::NotifyTest { .. }
        | ControlMsg::WatchRequest(_)
        | ControlMsg::WatchInstall { .. }
        | ControlMsg::Unwatch { .. }
        | ControlMsg::UnwatchHost { .. }
        | ControlMsg::RelayEnroll { .. }
        | ControlMsg::RelayStatus
        | ControlMsg::IdentityRequest
        | ControlMsg::SecretSet { .. }
        | ControlMsg::SecretDelete { .. }
        | ControlMsg::VerifyLog
        | ControlMsg::TmuxAdopt { .. }
        | ControlMsg::TmuxPane { .. }
        | ControlMsg::WhereAmI
        // Disconnecting the owner's programs: the owner's to do.
        | ControlMsg::ControlKick { .. }
        // Tokens: the owner's own, never a guest's to make, see or end.
        | ControlMsg::TokenMint { .. }
        | ControlMsg::TokenList
        | ControlMsg::TokenRevoke { .. }
        // Who else the owner shares with: the owner's to know.
        | ControlMsg::SharingStatusRequest
        // Moving tabs and panes between sessions (a guest is never offered
        // the bit), and bringing another client's window to the front
        // (the owner's windows are the owner's to raise).
        | ControlMsg::MoveIn { .. }
        | ControlMsg::BreakPane { .. }
        | ControlMsg::RaiseView { .. }
        // Whether the owner's config file could be read: the owner's to
        // know (a guest is never offered the bit).
        | ControlMsg::ConfigWatch
        // A connection the owner's daemon makes for the owner's windows
        // (a guest is never offered the bit).
        | ControlMsg::IntentSsh { .. }
        | ControlMsg::LayoutRemotes { .. } => false,
        // Devices, services and sync.
        ControlMsg::PairRequest { .. }
        | ControlMsg::InviteCreate { .. }
        | ControlMsg::InviteCancel { .. }
        | ControlMsg::JoinDeposit { .. }
        | ControlMsg::DeviceAdd { .. }
        | ControlMsg::DeviceProof { .. }
        | ControlMsg::DevicesList
        | ControlMsg::DeviceSet { .. }
        | ControlMsg::DeviceRevoke { .. }
        | ControlMsg::EnrollNonce
        | ControlMsg::EnrollOverSsh { .. }
        | ControlMsg::RotateDeviceKey { .. }
        | ControlMsg::RotationAck { .. }
        | ControlMsg::WatchPaired { .. }
        | ControlMsg::PushTarget { .. }
        | ControlMsg::TicketRenew
        | ControlMsg::IdentityRequest2 { .. }
        | ControlMsg::Dial { .. }
        | ControlMsg::DaemonInfo
        | ControlMsg::ServiceSet { .. }
        | ControlMsg::ServiceClear { .. }
        | ControlMsg::ServiceStatus { .. }
        | ControlMsg::GrantDeposit { .. }
        | ControlMsg::GrantNeeds
        | ControlMsg::SyncStatus
        | ControlMsg::JoinFetch { .. }
        | ControlMsg::ManagedApply { .. }
        | ControlMsg::PairVia { .. }
        | ControlMsg::RotateDaemonKey { .. }
        | ControlMsg::SyncNow
        | ControlMsg::SyncRotate
        | ControlMsg::SyncRecovery
        | ControlMsg::SyncInvite
        | ControlMsg::SyncJoin { .. }
        | ControlMsg::RotateRoute
        | ControlMsg::KnownDaemons
        | ControlMsg::RotateOwnKey { .. }
        | ControlMsg::BrokerLinkStatus
        | ControlMsg::JoinMint { .. }
        | ControlMsg::DeviceLeave
        | ControlMsg::NotifyEpochAck { .. } => false,
        // Kinds only a daemon sends: no client may send them.
        ControlMsg::ClientHello { .. }
        | ControlMsg::ServerHello { .. }
        | ControlMsg::Refused { .. }
        | ControlMsg::Done
        | ControlMsg::SessionList { .. }
        | ControlMsg::Created { .. }
        | ControlMsg::Attached { .. }
        | ControlMsg::IntentResult { .. }
        | ControlMsg::LayoutUpdate { .. }
        | ControlMsg::SessionSize { .. }
        | ControlMsg::PaneMeta { .. }
        | ControlMsg::TrayPreview { .. }
        | ControlMsg::ClipboardWrite { .. }
        | ControlMsg::ClipboardRead { .. }
        | ControlMsg::Notify { .. }
        | ControlMsg::ConfirmRequest(_)
        | ControlMsg::Profiles { .. }
        | ControlMsg::EventNotice { .. }
        | ControlMsg::WatchGranted(_)
        | ControlMsg::HookReply { .. }
        | ControlMsg::IdentityKey { .. }
        | ControlMsg::RelayStatusReply(_)
        | ControlMsg::TmuxPaneIs { .. }
        | ControlMsg::Here { .. }
        | ControlMsg::Nowhere
        | ControlMsg::LogVerdict(_)
        | ControlMsg::CommandsReply { .. }
        | ControlMsg::CallError { .. }
        | ControlMsg::ControlOpened { .. }
        | ControlMsg::PaneSent { .. }
        | ControlMsg::PaneCaptured { .. }
        | ControlMsg::PaneRows { .. }
        | ControlMsg::PaneWaited { .. }
        | ControlMsg::PaneRan { .. }
        | ControlMsg::TokenMinted { .. }
        | ControlMsg::TokenListed { .. }
        | ControlMsg::ControlNotice { .. }
        | ControlMsg::SharingStatus { .. }
        | ControlMsg::SharingStatus2 { .. }
        | ControlMsg::SharingStatus3 { .. }
        | ControlMsg::Roster { .. }
        | ControlMsg::SessionTree { .. }
        | ControlMsg::PanePeeked { .. }
        | ControlMsg::ManageDone { .. }
        | ControlMsg::SessionTree2 { .. }
        | ControlMsg::PaneCaptured2 { .. }
        | ControlMsg::Created2 { .. }
        | ControlMsg::ForgetDone { .. }
        | ControlMsg::PaneInputDone { .. }
        | ControlMsg::ScreenFrame { .. }
        | ControlMsg::ScreenGone { .. }
        | ControlMsg::SessionBuilt { .. }
        | ControlMsg::PairedVia { .. }
        | ControlMsg::PairViaCheck { .. }
        | ControlMsg::DaemonKeyRotation { .. }
        | ControlMsg::RecoveryCode { .. }
        | ControlMsg::SyncInviteUri { .. }
        | ControlMsg::KnownDaemonsReply { .. }
        | ControlMsg::OwnKeyRotation { .. }
        | ControlMsg::BrokerLinkStatusReply { .. }
        | ControlMsg::JoinMinted { .. }
        | ControlMsg::Paired { .. }
        | ControlMsg::Invitation { .. }
        | ControlMsg::Proof { .. }
        | ControlMsg::Devices { .. }
        | ControlMsg::Nonce { .. }
        | ControlMsg::DaemonRotation { .. }
        | ControlMsg::WatchPairedGranted { .. }
        | ControlMsg::NotifyEpoch { .. }
        | ControlMsg::TicketIssued { .. }
        | ControlMsg::Dialed { .. }
        | ControlMsg::DaemonInfoReply { .. }
        | ControlMsg::ServiceStatusReply { .. }
        | ControlMsg::GrantNeedsReply { .. }
        | ControlMsg::SyncStatusReply(_)
        | ControlMsg::JoinWrap { .. }
        | ControlMsg::ManagedApplied { .. }
        | ControlMsg::MovedIn { .. }
        | ControlMsg::SessionMerged { .. }
        | ControlMsg::SessionShown { .. }
        | ControlMsg::RaiseDone { .. }
        | ControlMsg::RaiseAsked { .. }
        | ControlMsg::HostStats(_)
        | ControlMsg::ConfigState { .. } => false,
    }
}

/// The answer to a message that a connection which opened a control
/// attachment (or tried to) may not send.
pub const CONTROL_REFUSED: &str = "not available on a control connection";

/// Whether a connection that sent `ControlOpen` may send this control
/// message (session-control spec 4.2). An allow list like
/// [`guest_may_send_control`]: every kind is named, and a new kind does
/// not compile until it is placed. Place it under `false` unless the kind
/// is a call a program makes on a session's panes. The actor asks again,
/// so a path that skips the reader is covered too.
#[must_use]
pub fn control_may_send_control(c: &ControlMsg) -> bool {
    match c {
        // Liveness and leaving; opening (a second one is refused by the
        // actor); the calls and the cancelling of one; command records
        // and events of the session it works on.
        ControlMsg::Ping { .. }
        | ControlMsg::Pong { .. }
        | ControlMsg::Bye { .. }
        | ControlMsg::Error { .. }
        | ControlMsg::ControlOpen { .. }
        | ControlMsg::PaneSend { .. }
        | ControlMsg::PaneCapture { .. }
        | ControlMsg::PaneRead { .. }
        | ControlMsg::PaneWait { .. }
        | ControlMsg::PaneRun { .. }
        | ControlMsg::CallCancel { .. }
        | ControlMsg::CommandsRequest { .. }
        | ControlMsg::EventsSubscribe { .. }
        // The same calls with colours, modes and key names.
        | ControlMsg::PaneCapture2 { .. }
        | ControlMsg::PaneInput { .. }
        | ControlMsg::PanePaste { .. } => true,
        // Everything a client does for a person: attaching, a size, focus,
        // the stream, plugins, the daemon and its services. Also the kinds
        // only a daemon sends.
        ControlMsg::ListSessions { .. }
        | ControlMsg::Attach { .. }
        | ControlMsg::Detach
        | ControlMsg::Intent { .. }
        | ControlMsg::ClientArea { .. }
        | ControlMsg::Presence(_)
        | ControlMsg::ViewMode(_)
        | ControlMsg::IndependentFocus { .. }
        | ControlMsg::Subscribe { .. }
        | ControlMsg::Unsubscribe { .. }
        | ControlMsg::Ack { .. }
        | ControlMsg::HistoryRequest { .. }
        | ControlMsg::ResyncRequest { .. }
        | ControlMsg::BlobRequest { .. }
        | ControlMsg::NewSession { .. }
        | ControlMsg::DetachClients { .. }
        | ControlMsg::KillSession { .. }
        | ControlMsg::KillIdleSession { .. }
        | ControlMsg::RenameSession { .. }
        | ControlMsg::KillServer { .. }
        | ControlMsg::SetSizePolicy { .. }
        | ControlMsg::Resurrect { .. }
        | ControlMsg::ClipboardAnswer { .. }
        | ControlMsg::ConfirmAnswer { .. }
        | ControlMsg::ListProfiles
        | ControlMsg::HookCall { .. }
        | ControlMsg::NotifyTest { .. }
        | ControlMsg::WatchRequest(_)
        | ControlMsg::WatchInstall { .. }
        | ControlMsg::Unwatch { .. }
        | ControlMsg::UnwatchHost { .. }
        | ControlMsg::RelayEnroll { .. }
        | ControlMsg::RelayStatus
        | ControlMsg::IdentityRequest
        | ControlMsg::SecretSet { .. }
        | ControlMsg::SecretDelete { .. }
        | ControlMsg::VerifyLog
        | ControlMsg::TmuxAdopt { .. }
        | ControlMsg::TmuxPane { .. }
        | ControlMsg::WhereAmI
        | ControlMsg::ControlKick { .. }
        // The overview: a program reads a pane with `PaneCapture`.
        | ControlMsg::TreeRequest { .. }
        | ControlMsg::PanePeek { .. }
        // Managing and the tree and stream of programs that drive sessions:
        // the management connection's, never a control attachment's.
        | ControlMsg::ManageLayout { .. }
        | ControlMsg::TreeRequest2 { .. }
        | ControlMsg::NewSession2 { .. }
        | ControlMsg::ForgetDormant { .. }
        | ControlMsg::ScreenWatch { .. }
        | ControlMsg::ScreenAck { .. }
        | ControlMsg::ScreenUnwatch { .. }
        // A window's environment and its sessions: a window's, never a
        // control attachment's.
        | ControlMsg::ClientEnv { .. }
        | ControlMsg::NewSessionLayout { .. }
        | ControlMsg::NewSessionLayout2 { .. }
        | ControlMsg::BreakTab { .. }
        | ControlMsg::MoveIn { .. }
        | ControlMsg::BreakPane { .. }
        | ControlMsg::ClientPlace { .. }
        | ControlMsg::RaiseView { .. }
        | ControlMsg::StatsSubscribe { .. }
        | ControlMsg::StatsUnsubscribe
        // Whether the daemon could read its config file: a window's
        // question, never a control attachment's.
        | ControlMsg::ConfigWatch
        // A window's pane that is a connection, never a control
        // attachment's.
        | ControlMsg::IntentSsh { .. }
        | ControlMsg::LayoutRemotes { .. }
        // A token cannot make, list or end a token.
        | ControlMsg::TokenMint { .. }
        | ControlMsg::TokenList
        | ControlMsg::TokenRevoke { .. }
        | ControlMsg::SharingStatusRequest
        | ControlMsg::PairRequest { .. }
        | ControlMsg::InviteCreate { .. }
        | ControlMsg::InviteCancel { .. }
        | ControlMsg::JoinDeposit { .. }
        | ControlMsg::DeviceAdd { .. }
        | ControlMsg::DeviceProof { .. }
        | ControlMsg::DevicesList
        | ControlMsg::DeviceSet { .. }
        | ControlMsg::DeviceRevoke { .. }
        | ControlMsg::EnrollNonce
        | ControlMsg::EnrollOverSsh { .. }
        | ControlMsg::RotateDeviceKey { .. }
        | ControlMsg::RotationAck { .. }
        | ControlMsg::WatchPaired { .. }
        | ControlMsg::PushTarget { .. }
        | ControlMsg::TicketRenew
        | ControlMsg::IdentityRequest2 { .. }
        | ControlMsg::Dial { .. }
        | ControlMsg::DaemonInfo
        | ControlMsg::ServiceSet { .. }
        | ControlMsg::ServiceClear { .. }
        | ControlMsg::ServiceStatus { .. }
        | ControlMsg::GrantDeposit { .. }
        | ControlMsg::GrantNeeds
        | ControlMsg::SyncStatus
        | ControlMsg::JoinFetch { .. }
        | ControlMsg::ManagedApply { .. }
        | ControlMsg::PairVia { .. }
        | ControlMsg::RotateDaemonKey { .. }
        | ControlMsg::SyncNow
        | ControlMsg::SyncRotate
        | ControlMsg::SyncRecovery
        | ControlMsg::SyncInvite
        | ControlMsg::SyncJoin { .. }
        | ControlMsg::RotateRoute
        | ControlMsg::KnownDaemons
        | ControlMsg::RotateOwnKey { .. }
        | ControlMsg::BrokerLinkStatus
        | ControlMsg::JoinMint { .. }
        | ControlMsg::DeviceLeave
        | ControlMsg::NotifyEpochAck { .. }
        | ControlMsg::ClientHello { .. }
        | ControlMsg::ServerHello { .. }
        | ControlMsg::Refused { .. }
        | ControlMsg::Done
        | ControlMsg::SessionList { .. }
        | ControlMsg::Created { .. }
        | ControlMsg::Attached { .. }
        | ControlMsg::IntentResult { .. }
        | ControlMsg::LayoutUpdate { .. }
        | ControlMsg::SessionSize { .. }
        | ControlMsg::PaneMeta { .. }
        | ControlMsg::TrayPreview { .. }
        | ControlMsg::ClipboardWrite { .. }
        | ControlMsg::ClipboardRead { .. }
        | ControlMsg::Notify { .. }
        | ControlMsg::ConfirmRequest(_)
        | ControlMsg::Profiles { .. }
        | ControlMsg::EventNotice { .. }
        | ControlMsg::WatchGranted(_)
        | ControlMsg::HookReply { .. }
        | ControlMsg::IdentityKey { .. }
        | ControlMsg::RelayStatusReply(_)
        | ControlMsg::TmuxPaneIs { .. }
        | ControlMsg::Here { .. }
        | ControlMsg::Nowhere
        | ControlMsg::LogVerdict(_)
        | ControlMsg::CommandsReply { .. }
        | ControlMsg::CallError { .. }
        | ControlMsg::ControlOpened { .. }
        | ControlMsg::PaneSent { .. }
        | ControlMsg::PaneCaptured { .. }
        | ControlMsg::PaneRows { .. }
        | ControlMsg::PaneWaited { .. }
        | ControlMsg::PaneRan { .. }
        | ControlMsg::TokenMinted { .. }
        | ControlMsg::TokenListed { .. }
        | ControlMsg::ControlNotice { .. }
        | ControlMsg::SharingStatus { .. }
        | ControlMsg::SharingStatus2 { .. }
        | ControlMsg::SharingStatus3 { .. }
        | ControlMsg::Roster { .. }
        | ControlMsg::SessionTree { .. }
        | ControlMsg::PanePeeked { .. }
        | ControlMsg::ManageDone { .. }
        | ControlMsg::SessionTree2 { .. }
        | ControlMsg::PaneCaptured2 { .. }
        | ControlMsg::Created2 { .. }
        | ControlMsg::ForgetDone { .. }
        | ControlMsg::PaneInputDone { .. }
        | ControlMsg::ScreenFrame { .. }
        | ControlMsg::ScreenGone { .. }
        | ControlMsg::SessionBuilt { .. }
        | ControlMsg::PairedVia { .. }
        | ControlMsg::PairViaCheck { .. }
        | ControlMsg::DaemonKeyRotation { .. }
        | ControlMsg::RecoveryCode { .. }
        | ControlMsg::SyncInviteUri { .. }
        | ControlMsg::KnownDaemonsReply { .. }
        | ControlMsg::OwnKeyRotation { .. }
        | ControlMsg::BrokerLinkStatusReply { .. }
        | ControlMsg::JoinMinted { .. }
        | ControlMsg::Paired { .. }
        | ControlMsg::Invitation { .. }
        | ControlMsg::Proof { .. }
        | ControlMsg::Devices { .. }
        | ControlMsg::Nonce { .. }
        | ControlMsg::DaemonRotation { .. }
        | ControlMsg::WatchPairedGranted { .. }
        | ControlMsg::NotifyEpoch { .. }
        | ControlMsg::TicketIssued { .. }
        | ControlMsg::Dialed { .. }
        | ControlMsg::DaemonInfoReply { .. }
        | ControlMsg::ServiceStatusReply { .. }
        | ControlMsg::GrantNeedsReply { .. }
        | ControlMsg::SyncStatusReply(_)
        | ControlMsg::JoinWrap { .. }
        | ControlMsg::ManagedApplied { .. }
        | ControlMsg::MovedIn { .. }
        | ControlMsg::SessionMerged { .. }
        | ControlMsg::SessionShown { .. }
        | ControlMsg::RaiseDone { .. }
        | ControlMsg::RaiseAsked { .. }
        | ControlMsg::HostStats(_)
        | ControlMsg::ConfigState { .. } => false,
    }
}

/// Whether a connection that sent `ControlOpen` may send this message,
/// on any lane. Such a connection types through `PaneSend`, never on the
/// input lane, and opens no plugin channel.
#[must_use]
pub fn control_may_send(m: &Message) -> bool {
    match m {
        Message::Control(c) => control_may_send_control(c),
        Message::Input(InputMsg::Input { .. }) => false,
        Message::Stream(
            StreamMsg::Snapshot { .. } | StreamMsg::Output { .. } | StreamMsg::PaneGone { .. },
        )
        | Message::Bulk(BulkMsg::HistoryPage { .. } | BulkMsg::BlobChunk { .. }) => false,
        Message::Plugin(
            WirePluginMsg::ChannelOpen { .. }
            | WirePluginMsg::ChannelOpened { .. }
            | WirePluginMsg::ChannelRefused { .. }
            | WirePluginMsg::ChannelData { .. }
            | WirePluginMsg::ChannelClose { .. },
        ) => false,
    }
}

/// Whether a peer from another account may send this message, on any
/// lane. Checked by the reader after [`client_may_send`]: a kind refused
/// here that a client may send is answered [`GUEST_REFUSED`] and the
/// connection stays open.
#[must_use]
pub fn guest_may_send(m: &Message) -> bool {
    match m {
        Message::Control(c) => guest_may_send_control(c),
        // Typing; a read-only guest's input is dropped like any
        // read-only client's.
        Message::Input(InputMsg::Input { .. }) => true,
        // Not client kinds.
        Message::Stream(
            StreamMsg::Snapshot { .. } | StreamMsg::Output { .. } | StreamMsg::PaneGone { .. },
        )
        | Message::Bulk(BulkMsg::HistoryPage { .. } | BulkMsg::BlobChunk { .. }) => false,
        // Plugin channels are not for guests.
        Message::Plugin(
            WirePluginMsg::ChannelOpen { .. }
            | WirePluginMsg::ChannelOpened { .. }
            | WirePluginMsg::ChannelRefused { .. }
            | WirePluginMsg::ChannelData { .. }
            | WirePluginMsg::ChannelClose { .. },
        ) => false,
    }
}

/// Whether the daemon may send this message to a peer from another
/// account. An allow list like [`guest_may_send`], and a backstop: the
/// places that choose who gets a message already leave guests out, so a
/// message refused here is a mistake elsewhere. It is dropped and counted
/// ([`ConnStats::guest_dropped`]).
#[must_use]
pub fn guest_may_receive(m: &Message) -> bool {
    match m {
        Message::Control(c) => match c {
            // The hello's answers, liveness, leaving, refusals.
            ControlMsg::ServerHello { .. }
            | ControlMsg::Refused { .. }
            | ControlMsg::Ping { .. }
            | ControlMsg::Pong { .. }
            | ControlMsg::Bye { .. }
            | ControlMsg::Error { .. }
            // The list, already cut down to the peer's scope.
            | ControlMsg::SessionList { .. }
            // The attached session.
            | ControlMsg::Attached { .. }
            | ControlMsg::LayoutUpdate { .. }
            | ControlMsg::SessionSize { .. }
            | ControlMsg::PaneMeta { .. }
            | ControlMsg::TrayPreview { .. }
            | ControlMsg::IntentResult { .. }
            // Answers to a command-record request.
            | ControlMsg::CommandsReply { .. }
            | ControlMsg::CallError { .. }
            // Answers to its own control open and calls.
            | ControlMsg::ControlOpened { .. }
            | ControlMsg::PaneSent { .. }
            | ControlMsg::PaneCaptured { .. }
            | ControlMsg::PaneRows { .. }
            | ControlMsg::PaneWaited { .. }
            | ControlMsg::PaneRan { .. }
            // Who is attached to its session; a paired device is named
            // by the owner's account there, never by its own name.
            | ControlMsg::Roster { .. }
            // The overview of the sessions of its scope, and its peeks.
            | ControlMsg::SessionTree { .. }
            | ControlMsg::PanePeeked { .. }
            // The answers to its reading and typing requests of programs that
            // drive sessions, and the screens of the panes it watches.
            | ControlMsg::SessionTree2 { .. }
            | ControlMsg::PaneCaptured2 { .. }
            | ControlMsg::PaneInputDone { .. }
            | ControlMsg::ScreenFrame { .. }
            | ControlMsg::ScreenGone { .. }
            // Who shows the sessions of its scope, every view stripped of
            // its process, window and raise; the machine's figures without
            // disks and commands.
            | ControlMsg::SessionShown { .. }
            | ControlMsg::HostStats(_) => true,
            // The owner's clipboard, notifications, questions and events.
            ControlMsg::ClipboardWrite { .. }
            | ControlMsg::ClipboardRead { .. }
            | ControlMsg::Notify { .. }
            | ControlMsg::ConfirmRequest(_)
            | ControlMsg::EventNotice { .. }
            // Answers to requests a guest may not make.
            | ControlMsg::Done
            | ControlMsg::Created { .. }
            | ControlMsg::Profiles { .. }
            | ControlMsg::WatchGranted(_)
            | ControlMsg::HookReply { .. }
            | ControlMsg::IdentityKey { .. }
            | ControlMsg::RelayStatusReply(_)
            | ControlMsg::TmuxPaneIs { .. }
            | ControlMsg::Here { .. }
            | ControlMsg::Nowhere
            | ControlMsg::LogVerdict(_)
            | ControlMsg::CallCancel { .. }
            // Who works on the owner's session (names, process ids, token
            // names): the owner's to know.
            | ControlMsg::ControlNotice { .. }
            // The owner's tokens.
            | ControlMsg::TokenMinted { .. }
            | ControlMsg::TokenListed { .. }
            // Who else the owner shares with.
            | ControlMsg::SharingStatus { .. }
            | ControlMsg::SharingStatus2 { .. }
            | ControlMsg::SharingStatus3 { .. }
            // Answers to the managing requests of programs that drive
            // sessions, which a guest may not make.
            | ControlMsg::ManageDone { .. }
            | ControlMsg::Created2 { .. }
            | ControlMsg::ForgetDone { .. }
            // The answer to a window's session requests, which a guest
            // may not make.
            | ControlMsg::SessionBuilt { .. }
            // Bring here, which a guest may not ask for, and a raise, which
            // it may neither ask for nor be asked.
            | ControlMsg::MovedIn { .. }
            | ControlMsg::SessionMerged { .. }
            | ControlMsg::RaiseDone { .. }
            | ControlMsg::RaiseAsked { .. } => false,
            // Devices, services and sync: answers and pushes.
            ControlMsg::PairedVia { .. }
            | ControlMsg::PairViaCheck { .. }
            | ControlMsg::DaemonKeyRotation { .. }
            | ControlMsg::RecoveryCode { .. }
            | ControlMsg::SyncInviteUri { .. }
            | ControlMsg::KnownDaemonsReply { .. }
            | ControlMsg::OwnKeyRotation { .. }
            | ControlMsg::BrokerLinkStatusReply { .. }
            | ControlMsg::JoinMinted { .. }
            | ControlMsg::Paired { .. }
            | ControlMsg::Invitation { .. }
            | ControlMsg::Proof { .. }
            | ControlMsg::Devices { .. }
            | ControlMsg::Nonce { .. }
            | ControlMsg::DaemonRotation { .. }
            | ControlMsg::WatchPairedGranted { .. }
            | ControlMsg::NotifyEpoch { .. }
            | ControlMsg::TicketIssued { .. }
            | ControlMsg::Dialed { .. }
            | ControlMsg::DaemonInfoReply { .. }
            | ControlMsg::ServiceStatusReply { .. }
            | ControlMsg::GrantNeedsReply { .. }
            | ControlMsg::SyncStatusReply(_)
            | ControlMsg::JoinWrap { .. }
            | ControlMsg::ManagedApplied { .. } => false,
            // Kinds only a client sends.
            ControlMsg::ClientHello { .. }
            | ControlMsg::ListSessions { .. }
            | ControlMsg::NewSession { .. }
            | ControlMsg::Attach { .. }
            | ControlMsg::Detach
            | ControlMsg::DetachClients { .. }
            | ControlMsg::KillSession { .. }
            | ControlMsg::KillIdleSession { .. }
            | ControlMsg::RenameSession { .. }
            | ControlMsg::KillServer { .. }
            | ControlMsg::Resurrect { .. }
            | ControlMsg::Intent { .. }
            | ControlMsg::ClientArea { .. }
            | ControlMsg::Presence(_)
            | ControlMsg::ViewMode(_)
            | ControlMsg::IndependentFocus { .. }
            | ControlMsg::Subscribe { .. }
            | ControlMsg::Unsubscribe { .. }
            | ControlMsg::Ack { .. }
            | ControlMsg::HistoryRequest { .. }
            | ControlMsg::ResyncRequest { .. }
            | ControlMsg::BlobRequest { .. }
            | ControlMsg::ClipboardAnswer { .. }
            | ControlMsg::ConfirmAnswer { .. }
            | ControlMsg::ListProfiles
            | ControlMsg::EventsSubscribe { .. }
            | ControlMsg::WatchRequest(_)
            | ControlMsg::HookCall { .. }
            | ControlMsg::IdentityRequest
            | ControlMsg::WatchInstall { .. }
            | ControlMsg::Unwatch { .. }
            | ControlMsg::UnwatchHost { .. }
            | ControlMsg::RelayEnroll { .. }
            | ControlMsg::RelayStatus
            | ControlMsg::NotifyTest { .. }
            | ControlMsg::SecretSet { .. }
            | ControlMsg::SecretDelete { .. }
            | ControlMsg::TmuxAdopt { .. }
            | ControlMsg::TmuxPane { .. }
            | ControlMsg::WhereAmI
            | ControlMsg::VerifyLog
            | ControlMsg::SetSizePolicy { .. }
            | ControlMsg::CommandsRequest { .. }
            | ControlMsg::ControlOpen { .. }
            | ControlMsg::PaneSend { .. }
            | ControlMsg::PaneCapture { .. }
            | ControlMsg::PaneRead { .. }
            | ControlMsg::PaneWait { .. }
            | ControlMsg::PaneRun { .. }
            | ControlMsg::ControlKick { .. }
            | ControlMsg::TokenMint { .. }
            | ControlMsg::TokenList
            | ControlMsg::TokenRevoke { .. }
            | ControlMsg::SharingStatusRequest
            | ControlMsg::TreeRequest { .. }
            | ControlMsg::PanePeek { .. }
            | ControlMsg::ManageLayout { .. }
            | ControlMsg::TreeRequest2 { .. }
            | ControlMsg::PaneCapture2 { .. }
            | ControlMsg::NewSession2 { .. }
            | ControlMsg::ForgetDormant { .. }
            | ControlMsg::PaneInput { .. }
            | ControlMsg::PanePaste { .. }
            | ControlMsg::ScreenWatch { .. }
            | ControlMsg::ScreenAck { .. }
            | ControlMsg::ScreenUnwatch { .. }
            | ControlMsg::ClientEnv { .. }
            | ControlMsg::NewSessionLayout { .. }
            | ControlMsg::NewSessionLayout2 { .. }
            | ControlMsg::BreakTab { .. }
            | ControlMsg::PairRequest { .. }
            | ControlMsg::InviteCreate { .. }
            | ControlMsg::InviteCancel { .. }
            | ControlMsg::JoinDeposit { .. }
            | ControlMsg::DeviceAdd { .. }
            | ControlMsg::DeviceProof { .. }
            | ControlMsg::DevicesList
            | ControlMsg::DeviceSet { .. }
            | ControlMsg::DeviceRevoke { .. }
            | ControlMsg::EnrollNonce
            | ControlMsg::EnrollOverSsh { .. }
            | ControlMsg::RotateDeviceKey { .. }
            | ControlMsg::RotationAck { .. }
            | ControlMsg::WatchPaired { .. }
            | ControlMsg::PushTarget { .. }
            | ControlMsg::TicketRenew
            | ControlMsg::IdentityRequest2 { .. }
            | ControlMsg::Dial { .. }
            | ControlMsg::DaemonInfo
            | ControlMsg::ServiceSet { .. }
            | ControlMsg::ServiceClear { .. }
            | ControlMsg::ServiceStatus { .. }
            | ControlMsg::GrantDeposit { .. }
            | ControlMsg::GrantNeeds
            | ControlMsg::SyncStatus
            | ControlMsg::JoinFetch { .. }
            | ControlMsg::ManagedApply { .. }
            | ControlMsg::PairVia { .. }
            | ControlMsg::RotateDaemonKey { .. }
            | ControlMsg::SyncNow
            | ControlMsg::SyncRotate
            | ControlMsg::SyncRecovery
            | ControlMsg::SyncInvite
            | ControlMsg::SyncJoin { .. }
            | ControlMsg::RotateRoute
            | ControlMsg::KnownDaemons
            | ControlMsg::RotateOwnKey { .. }
            | ControlMsg::BrokerLinkStatus
            | ControlMsg::JoinMint { .. }
            | ControlMsg::DeviceLeave
            | ControlMsg::NotifyEpochAck { .. }
            | ControlMsg::MoveIn { .. }
            | ControlMsg::BreakPane { .. }
            | ControlMsg::ClientPlace { .. }
            | ControlMsg::RaiseView { .. }
            | ControlMsg::StatsSubscribe { .. }
            | ControlMsg::StatsUnsubscribe
            // Whether the owner's config file could be read.
            | ControlMsg::ConfigWatch
            | ControlMsg::ConfigState { .. }
            // Only a client sends them.
            | ControlMsg::IntentSsh { .. }
            | ControlMsg::LayoutRemotes { .. } => false,
        },
        // The daemon sends no input.
        Message::Input(InputMsg::Input { .. }) => false,
        // Output, history and blobs of panes the client subscribed to,
        // which are panes of its own session.
        Message::Stream(
            StreamMsg::Snapshot { .. } | StreamMsg::Output { .. } | StreamMsg::PaneGone { .. },
        )
        | Message::Bulk(BulkMsg::HistoryPage { .. } | BulkMsg::BlobChunk { .. }) => true,
        // Plugin channels are not for guests.
        Message::Plugin(
            WirePluginMsg::ChannelOpen { .. }
            | WirePluginMsg::ChannelOpened { .. }
            | WirePluginMsg::ChannelRefused { .. }
            | WirePluginMsg::ChannelData { .. }
            | WirePluginMsg::ChannelClose { .. },
        ) => false,
    }
}

/// The start of a connection's bytes (spec 4.2 item 3): a bridge
/// preamble or the hello's frame header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Prefix {
    /// A valid bridge preamble (64 bytes) follows.
    Bridge(preamble::Preamble),
    /// The preamble magic with a malformed preamble: close.
    BadPreamble,
    /// No preamble: these 8 bytes are the hello's frame header, whose body
    /// has this length.
    Hello(usize),
    /// Neither: close.
    BadHeader(&'static str),
}

/// Classifies the first bytes of a connection: `b` holds the first 8
/// bytes, and 64 when they are the preamble magic.
#[must_use]
pub fn classify_prefix(b: &[u8], l: &Limits) -> Option<Prefix> {
    let first8 = b.first_chunk::<8>()?;
    if preamble::is_preamble_magic(first8) {
        let all = b.first_chunk::<PREAMBLE_LEN>()?;
        return Some(match preamble::parse(all) {
            Some(p) => Prefix::Bridge(p),
            None => Prefix::BadPreamble,
        });
    }
    Some(match check_hello_header(first8, l) {
        Ok(n) => Prefix::Hello(n),
        Err(e) => Prefix::BadHeader(e),
    })
}

// ------------------------------------------------------------------ routes

/// The attached client's input routing table (spec 3.3, 6.8): its id, its
/// role and the panes it may type into. The actor publishes a new one on
/// every attach, role change and layout change with
/// [`ConnHandle::set_routes`]; the reader reads a snapshot of it per
/// `Input` (an `Arc` clone under a read lock held for a pointer copy).
#[derive(Clone, Default)]
pub struct Routes {
    /// The attached client (`None`: not attached).
    pub client: Option<ClientId>,
    /// Its role; input from `ReadOnly` is refused at the reader.
    pub role: Role,
    /// Input sinks of the panes it may type into.
    pub panes: BTreeMap<PaneId, Arc<dyn InputSink>>,
}

impl std::fmt::Debug for Routes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Routes")
            .field("client", &self.client)
            .field("role", &self.role)
            .field("panes", &self.panes.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Routes {
    /// Not attached: every input is refused.
    #[must_use]
    pub fn detached() -> Self {
        Self {
            client: None,
            role: Role::ReadOnly,
            panes: BTreeMap::new(),
        }
    }
}

// ------------------------------------------------------------------ handle

/// Counters of one connection (refusals and drops of 6.8, 6.12, 6.13).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConnStats {
    /// `Input` from a read-only client, refused.
    pub input_read_only: u64,
    /// `Input` for a pane the client may not type into.
    pub input_unrouted: u64,
    /// Input bytes handed to panes.
    pub input_bytes: u64,
    /// `ChannelData` dropped (read-only client or unknown channel).
    pub channel_dropped: u64,
    /// Requests refused over their rate (intents, history, blobs, resync).
    pub rate_limited: u64,
    /// Daemon-to-client messages dropped by the 6.13 gates.
    pub outbound_dropped: u64,
    /// Messages not sent because the peer is from another account and
    /// the kind is not one for guests ([`guest_may_receive`]). Any count
    /// above zero is a mistake in the daemon.
    pub guest_dropped: u64,
    /// Stream counters.
    pub stream: StreamStats,
}

#[derive(Debug, Default)]
struct Counters {
    input_read_only: AtomicU64,
    input_unrouted: AtomicU64,
    input_bytes: AtomicU64,
    channel_dropped: AtomicU64,
    rate_limited: AtomicU64,
    outbound_dropped: AtomicU64,
    guest_dropped: AtomicU64,
}

/// Commands to the scheduler.
enum Cmd {
    Hello(Box<HelloInfo>, ControlMsg),
    Refuse(ControlMsg),
    Send(Message),
    Subscribe(Subscription),
    Unsubscribe(PaneId, Option<GoneReason>),
    Ack(PaneId, Instance, u64),
    History(PaneId, u64, u64, u32),
    Resync(PaneId),
    Blob([u8; 32]),
    Answered(ControlMsg),
    Wake,
    /// `Dial` (supporter-services 6.5): flush the control lane and end
    /// without shutting the transport down; the reader hands it over.
    Handover,
    Close {
        bye: Option<ByeReason>,
        error: Option<String>,
    },
}

/// Commands queued to a scheduler at most; more means the client is not
/// reading and the connection is closed (our choice: the actor never
/// blocks on a client, and its queue for one client stays bounded).
pub const SEND_QUEUE: usize = 4096;

struct Shared {
    id: ConnId,
    started: Instant,
    peer: Mutex<PeerInfo>,
    hello: Mutex<Option<HelloInfo>>,
    routes: RwLock<Arc<Routes>>,
    input_acks: Mutex<BTreeMap<PaneId, u32>>,
    reason: Mutex<Option<CloseReason>>,
    closed: AtomicBool,
    /// The actor closed the connection: its scheduler writes what is
    /// queued (the last answer, `Bye`) and then shuts it.
    closing: AtomicBool,
    accepted: AtomicBool,
    wake_queued: AtomicBool,
    last_rx_ms: AtomicU64,
    cmds: SyncSender<Cmd>,
    shutdown: ShutdownHandle,
    counters: Counters,
    stream_stats: Mutex<StreamStats>,
    log: LogSink,
    /// The channel-only client slot's id (mobile spec 18.1), given on the
    /// first `ChannelOpen` before an attachment of a connection granted
    /// `CHANNELS_UNATTACHED`.
    channel_client: Mutex<Option<ClientId>>,
    /// Counts this connection in [`Connections::close_all`] until the
    /// last holder lets go (with it the transport's shutdown handle, which
    /// on Windows holds a handle of the pipe instance).
    _live: Live,
}

/// One connection's share of [`Connections`]' count of connection states
/// still held anywhere.
struct Live(Arc<AtomicUsize>);

impl Live {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(count))
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A transport handed over to the dialler (supporter-services 6.5),
/// counted in [`Connections::close_all`] while it, or a writer split from
/// it, is held.
struct Held {
    t: Box<dyn Transport>,
    _live: Live,
}

impl std::io::Read for Held {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.t.read(b)
    }
}

impl std::io::Write for Held {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.t.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.t.flush()
    }
}

impl Transport for Held {
    fn split_writer(&self) -> std::io::Result<Box<dyn std::io::Write + Send>> {
        Ok(Box::new(HeldWriter {
            w: self.t.split_writer()?,
            _live: Live::new(&self._live.0),
        }))
    }
    fn shutdown(&self) {
        self.t.shutdown();
    }
    fn shutdown_handle(&self) -> ShutdownHandle {
        self.t.shutdown_handle()
    }
    fn peer(&self) -> &PeerInfo {
        self.t.peer()
    }
}

/// A writer split from a [`Held`] transport, counted as it is.
struct HeldWriter {
    w: Box<dyn std::io::Write + Send>,
    _live: Live,
}

impl std::io::Write for HeldWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.w.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }
}

impl Shared {
    fn set_reason(&self, r: CloseReason) {
        let mut g = lock(&self.reason);
        if g.is_none() {
            *g = Some(r);
        }
    }

    /// Ends the connection now (both threads see end of file or a failed
    /// write).
    fn shut(&self, r: CloseReason) {
        self.set_reason(r);
        self.closed.store(true, Ordering::Release);
        self.shutdown.shutdown();
        // The scheduler waits for commands without a poll: wake it so it
        // sees the close (a full queue means it is busy and looks anyway).
        let _ = self.cmds.try_send(Cmd::Wake);
    }

    fn cmd(&self, c: Cmd) -> bool {
        match self.cmds.try_send(c) {
            Ok(()) => true,
            Err(TrySendError::Full(Cmd::Wake)) => true,
            Err(TrySendError::Full(_)) => {
                (self.log)(&format!(
                    "connection {}: send queue full, closing a client that does not read",
                    self.id.0
                ));
                self.shut(CloseReason::Io("send queue full".into()));
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    fn rx_now(&self) {
        let ms = self.started.elapsed().as_millis() as u64;
        self.last_rx_ms.store(ms, Ordering::Release);
    }

    fn peer_label(&self) -> String {
        let p = lock(&self.peer);
        format!(
            "connection {} ({:?}, pid {:?}, uid {:?}{})",
            self.id.0,
            p.kind,
            p.pid,
            p.uid,
            p.bridge_addr
                .as_deref()
                .map(|a| format!(", from {a}"))
                .unwrap_or_default()
        )
    }
}

/// The actor's handle on one connection. Cheap to clone; every method is
/// non-blocking.
#[derive(Clone)]
pub struct ConnHandle(Arc<Shared>);

impl std::fmt::Debug for ConnHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ConnHandle").field(&self.0.id).finish()
    }
}

impl ConnHandle {
    /// The connection's id.
    #[must_use]
    pub fn id(&self) -> ConnId {
        self.0.id
    }

    /// The peer: `PeerInfo::via_bridge` after a valid bridge preamble,
    /// else what `Listener::accept` reported.
    #[must_use]
    pub fn peer(&self) -> PeerInfo {
        lock(&self.0.peer).clone()
    }

    /// What the client negotiated (`None` before the hello completed).
    #[must_use]
    pub fn hello(&self) -> Option<HelloInfo> {
        lock(&self.0.hello).clone()
    }

    /// Queues a message for the client: control (subject to the 6.13
    /// daemon-to-client gates; `PaneMeta` and `TrayPreview` coalesced per
    /// pane, 6.9), input-lane never, stream `PaneGone`, plugin channel
    /// messages. `false` when the connection is closed or its queue
    /// overflowed (it is then closed).
    pub fn send(&self, m: Message) -> bool {
        !self.is_closed() && self.0.cmd(Cmd::Send(m))
    }

    /// Publishes the attached client's routing table (role and input
    /// sinks).
    pub fn set_routes(&self, r: Routes) {
        *self
            .0
            .routes
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(r);
    }

    /// The id of this connection's channel-only client slot (mobile spec
    /// 18.1), if it opened a plugin channel before attaching: an
    /// attachment later on this connection keeps it.
    #[must_use]
    pub fn channel_client(&self) -> Option<ClientId> {
        *lock(&self.0.channel_client)
    }

    /// The routing table in force.
    #[must_use]
    pub fn routes(&self) -> Arc<Routes> {
        self.0
            .routes
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Writes `bytes` to `pane`'s input sink while the routing table
    /// cannot change, if the table in force still routes that pane for a
    /// read-write client; `false` otherwise. A route the actor cleared (a
    /// detach, a revocation: supporter-services spec 4.4, 23.2) is never
    /// written through once `set_routes` returned, however long the input
    /// waited for its rate before.
    pub(crate) fn write_routed(&self, pane: PaneId, bytes: Vec<u8>) -> bool {
        let g = self.0.routes.read().unwrap_or_else(PoisonError::into_inner);
        if g.client.is_none() || g.role != Role::ReadWrite {
            return false;
        }
        let Some(sink) = g.panes.get(&pane) else {
            return false;
        };
        sink.write(bytes);
        true
    }

    /// Starts (or restarts) streaming a pane: a snapshot at an exact
    /// sequence number, or a replay for a resumed pane (6.10), then its
    /// records within credits.
    pub fn subscribe(&self, s: Subscription) -> bool {
        !self.is_closed() && self.0.cmd(Cmd::Subscribe(s))
    }

    /// Stops streaming a pane; with a reason, the client is sent
    /// `PaneGone`.
    pub fn unsubscribe(&self, pane: PaneId, reason: Option<GoneReason>) {
        self.0.cmd(Cmd::Unsubscribe(pane, reason));
    }

    /// Pane output arrived, or a pane's ring changed otherwise (a recorded
    /// resize): the scheduler looks at its rings. It does not poll them, so
    /// every ring change must be followed by a wake (the event pump's, or
    /// the actor's after a recorded resize).
    pub fn wake(&self) {
        // One wake queued at most: the pump wakes every connection per
        // output burst, and a queue full of wakes would close a slow
        // client for the actor's next real message.
        if !self.0.wake_queued.swap(true, Ordering::AcqRel)
            && self.0.cmds.try_send(Cmd::Wake).is_err()
        {
            self.0.wake_queued.store(false, Ordering::Release);
        }
    }

    /// Ends the connection: `Bye` (when given) is sent first, then the
    /// transport is shut down. The reader posts `ConnClosed(Closed)`.
    pub fn close(&self, bye: Option<ByeReason>) {
        self.0.set_reason(CloseReason::Closed);
        self.0.closing.store(true, Ordering::Release);
        if !self.0.cmd(Cmd::Close { bye, error: None }) {
            self.0.shut(CloseReason::Closed);
        }
    }

    /// Ends the connection at once, from any thread
    /// (`Transport::shutdown_handle`).
    pub fn shutdown(&self) {
        self.0.shut(CloseReason::Closed);
    }

    /// Whether the connection is closing or closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.0.closed.load(Ordering::Acquire)
    }

    /// Counters.
    #[must_use]
    pub fn stats(&self) -> ConnStats {
        let c = &self.0.counters;
        ConnStats {
            input_read_only: c.input_read_only.load(Ordering::Relaxed),
            input_unrouted: c.input_unrouted.load(Ordering::Relaxed),
            input_bytes: c.input_bytes.load(Ordering::Relaxed),
            channel_dropped: c.channel_dropped.load(Ordering::Relaxed),
            rate_limited: c.rate_limited.load(Ordering::Relaxed),
            outbound_dropped: c.outbound_dropped.load(Ordering::Relaxed),
            guest_dropped: c.guest_dropped.load(Ordering::Relaxed),
            stream: *lock(&self.0.stream_stats),
        }
    }
}

/// The daemon's live connections by id: [`spawn`] adds one before its
/// hello can complete and the reader removes it when it ends, so the
/// actor finds the handle of every `Accepted` it receives.
///
/// The second field counts the connection states still held anywhere (a
/// connection's threads, the actor, a service): it falls to zero only once
/// every connection's threads ended and its transport is closed.
#[derive(Clone, Default)]
pub struct Connections(Arc<Mutex<BTreeMap<ConnId, ConnHandle>>>, Arc<AtomicUsize>);

impl std::fmt::Debug for Connections {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Connections").field(&self.len()).finish()
    }
}

impl Connections {
    /// A connection's handle.
    #[must_use]
    pub fn get(&self, id: ConnId) -> Option<ConnHandle> {
        lock(&self.0).get(&id).cloned()
    }

    /// Every live connection.
    #[must_use]
    pub fn all(&self) -> Vec<ConnHandle> {
        lock(&self.0).values().cloned().collect()
    }

    /// Live connections.
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.0).len()
    }

    /// No live connection.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Wakes every connection's scheduler (new pane output somewhere).
    pub fn wake_all(&self) {
        for c in self.all() {
            c.wake();
        }
    }

    /// Shuts every registered connection down and waits until no
    /// connection's state is held any more (its reader and scheduler ended,
    /// its transport closed; a transport handed over to the dialler
    /// dropped, which the dialler's own stop brings about), at most until
    /// `deadline`; `false` when some still were then. The daemon's stop:
    /// on Windows a pipe instance a
    /// connection still holds keeps the pipe's name taken, so the next
    /// daemon could not bind it.
    ///
    /// A connection the actor closed first writes what was queued for it
    /// (the answer to `kill-server`, `Bye`): it is shut down only once its
    /// scheduler did so, or after [`CLOSE_FLUSH_WAIT`] (a peer that does
    /// not read holds the stop no longer).
    pub fn close_all(&self, deadline: Instant) -> bool {
        let flush_until = deadline.min(Instant::now() + CLOSE_FLUSH_WAIT);
        while Instant::now() < flush_until
            && self
                .all()
                .iter()
                .any(|c| c.0.closing.load(Ordering::Acquire) && !c.is_closed())
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        for c in self.all() {
            c.shutdown();
        }
        while self.1.load(Ordering::SeqCst) > 0 {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }
}

// ------------------------------------------------------------------ the actor's seam

/// The actor reaches a real connection through its handle.
impl crate::msg::ConnPort for ConnHandle {
    fn send(&self, m: Message) -> bool {
        ConnHandle::send(self, m)
    }

    fn stream(&self, c: crate::msg::StreamCmd) {
        match c {
            crate::msg::StreamCmd::Start { pane, mode, resume } => {
                let id = pane.id();
                match pane.stream_source() {
                    Some(source) => {
                        self.subscribe(Subscription {
                            pane: id,
                            source,
                            mode,
                            resume,
                        });
                    }
                    // A pane without a ring cannot be streamed (never a
                    // daemon pane; tests only).
                    None => self.unsubscribe(id, Some(GoneReason::Failed)),
                }
            }
            crate::msg::StreamCmd::Stop { pane, reason } => self.unsubscribe(pane, Some(reason)),
        }
    }

    fn set_routes(&self, r: Routes) {
        ConnHandle::set_routes(self, r);
    }

    fn close(&self) {
        ConnHandle::close(self, None);
    }

    fn shutdown_now(&self) {
        ConnHandle::shutdown(self);
    }
}

impl ActorPort for crate::actor::ActorHandle {
    fn post(&self, m: ActorMsg) {
        let _ = crate::actor::ActorHandle::post(self, m);
    }
}

/// The daemon's connection server (spec 3.3): every accepted transport
/// gets a reader and a scheduler ([`spawn`]), registered in the actor's
/// [`Connections`] so the actor finds the handle of every `Accepted`.
#[derive(Clone)]
pub struct StreamServer {
    /// Caps (6.9, 6.13).
    pub limits: Limits,
    /// History rows in a byte-mode snapshot
    /// (`session.snapshot_history_rows`): read when a connection starts,
    /// so a reload ([`crate::actor::ConnServer::config_reloaded`]) reaches
    /// the connections made after it.
    pub snapshot_history_rows: Arc<AtomicUsize>,
    /// Plugin channels (`None`: refused).
    pub channels: Option<ChannelPort>,
    /// Log lines.
    pub log: LogSink,
    /// The daemon's pending-connection slots.
    pub pending: PendingSlots,
    /// The pending slots of peers from other accounts.
    pub guests: crate::sharing::GuestSlots,
    /// Timeouts.
    pub timeouts: Timeouts,
    /// The dialler (supporter-services 6.5).
    pub dial: Option<Arc<dyn crate::msg::DialPort>>,
}

impl std::fmt::Debug for StreamServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamServer")
            .field("timeouts", &self.timeouts)
            .finish_non_exhaustive()
    }
}

impl StreamServer {
    /// With the spec's defaults and `pending` pre-handshake slots.
    #[must_use]
    pub fn new(pending: usize) -> Self {
        Self {
            limits: Limits::default(),
            snapshot_history_rows: Arc::new(AtomicUsize::new(1000)),
            channels: None,
            log: Arc::new(|line: &str| eprintln!("{line}")),
            pending: PendingSlots::new(pending),
            guests: crate::sharing::GuestSlots::default(),
            timeouts: Timeouts::default(),
            dial: None,
        }
    }

    /// The `ServerHello` contents of a daemon.
    #[must_use]
    pub fn server_info(d: &crate::clients::DaemonInfo) -> ServerInfo {
        let mut s = ServerInfo::new(d.epoch, d.host_label.clone(), d.limits);
        s.app_version.clone_from(&d.app_version);
        s.daemon_key_id = d.key_id;
        s
    }
}

impl crate::actor::ConnServer for StreamServer {
    fn serve(&self, conn: ConnId, t: Box<dyn Transport>, h: crate::actor::ActorHandle) {
        let mut server = Self::server_info(&h.info());
        server.features = h.offered(server.features);
        let cfg = ConnConfig {
            limits: self.limits.clone(),
            server,
            snapshot_history_rows: self.snapshot_history_rows.load(Ordering::Acquire),
            channels: self.channels.clone(),
            log: self.log.clone(),
            pending: Some(self.pending.clone()),
            guests: Some(self.guests.clone()),
            registry: h.connections().clone(),
            timeouts: self.timeouts,
            actor: Arc::new(h),
            rate_clock: Arc::new(Instant::now),
            dial: self.dial.clone(),
        };
        if let Err(e) = spawn(conn, t, cfg) {
            (self.log)(&format!("connection {}: not served: {e}", conn.0));
        }
    }

    fn config_reloaded(&self, config: &crabitty_config::Config) {
        self.snapshot_history_rows.store(
            usize::try_from(config.session.snapshot_history_rows).unwrap_or(usize::MAX),
            Ordering::Release,
        );
    }
}

// ------------------------------------------------------------------ spawn

/// Serves an accepted connection on two new threads; returns its handle
/// (already in `cfg.registry`). Over the pending-connection limit, the
/// client is sent `Refused{Limit}` and the connection is closed at once
/// (spec 4.5).
pub fn spawn(
    id: ConnId,
    mut transport: Box<dyn Transport>,
    cfg: ConnConfig,
) -> std::io::Result<ConnHandle> {
    // A peer from another account takes a slot of the guests', never one
    // of the daemon's: guests cannot keep the owner out.
    let peer_now = transport.peer().clone().normalized();
    let slot = if peer_now.kind == PeerKind::Shared {
        match &cfg.guests {
            Some(g) => g
                .enter_id(crate::sharing::guest_key(&peer_now))
                .map(|g| Some(HelloSlot::Guest(g))),
            None => Some(None),
        }
    } else {
        match &cfg.pending {
            Some(p) => p.enter().map(|g| Some(HelloSlot::Daemon(g))),
            None => Some(None),
        }
    };
    let guard = match slot {
        Some(g) => g,
        None => {
            let mut out = Vec::new();
            let refused = Message::Control(ControlMsg::Refused {
                reason: RefuseReason::Limit,
                daemon_versions: [PROTO_VERSION.0; 2],
                message: "too many connections waiting for their handshake".into(),
            });
            if Encoder::new(DEFAULT_MAX_FRAME, false)
                .encode(&refused, &mut out)
                .is_ok()
            {
                let _ = transport.write_all(&out);
            }
            transport.shutdown();
            return Err(std::io::Error::other("too many pending connections"));
        }
    };
    let writer = transport.split_writer()?;
    let (tx, rx) = mpsc::sync_channel(SEND_QUEUE);
    let shared = Arc::new(Shared {
        id,
        started: Instant::now(),
        peer: Mutex::new(peer_now),
        hello: Mutex::new(None),
        routes: RwLock::new(Arc::new(Routes::detached())),
        input_acks: Mutex::new(BTreeMap::new()),
        reason: Mutex::new(None),
        closed: AtomicBool::new(false),
        closing: AtomicBool::new(false),
        accepted: AtomicBool::new(false),
        wake_queued: AtomicBool::new(false),
        last_rx_ms: AtomicU64::new(0),
        cmds: tx,
        shutdown: transport.shutdown_handle(),
        counters: Counters::default(),
        stream_stats: Mutex::new(StreamStats::default()),
        log: cfg.log.clone(),
        channel_client: Mutex::new(None),
        _live: Live::new(&cfg.registry.1),
    });
    let handle = ConnHandle(shared.clone());
    lock(&cfg.registry.0).insert(id, handle.clone());
    let (exit_tx, exit_rx) = mpsc::channel::<()>();
    let sched = {
        let shared = shared.clone();
        let cfg = cfg.clone();
        std::thread::Builder::new()
            .name(format!("conn-{}-sched", id.0))
            .spawn(move || {
                let _exit = exit_tx;
                let mine = shared.clone();
                // A panic here ends this connection only (spec 4.3's
                // isolation, applied to connections): the transport is shut,
                // so the reader ends and reports the close.
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    Scheduler::new(shared, writer, rx, &cfg).run();
                }));
                if r.is_err() {
                    (mine.log)(&format!(
                        "connection {}: internal error in the scheduler",
                        mine.id.0
                    ));
                    mine.shut(CloseReason::Io("internal error".into()));
                }
            })
    };
    let sched = match sched {
        Ok(j) => j,
        Err(e) => {
            lock(&cfg.registry.0).remove(&id);
            transport.shutdown();
            return Err(e);
        }
    };
    let reader = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name(format!("conn-{}-read", id.0))
            .spawn(move || {
                let mine = shared.clone();
                let (registry, actor) = (cfg.registry.clone(), cfg.actor.clone());
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut r = Reader::new(shared, cfg, guard);
                    r.run(transport, sched, exit_rx);
                }));
                if r.is_err() {
                    // This connection ends; the daemon and every other
                    // connection go on (the transport closed as it dropped).
                    (mine.log)(&format!(
                        "connection {}: internal error in the reader",
                        mine.id.0
                    ));
                    mine.shut(CloseReason::Io("internal error".into()));
                    lock(&registry.0).remove(&mine.id);
                    if mine.accepted.load(Ordering::Acquire) {
                        actor.post(ActorMsg::ConnClosed(
                            mine.id,
                            CloseReason::Io("internal error".into()),
                        ));
                    }
                }
            })
    };
    if let Err(e) = reader {
        shared.shut(CloseReason::Io("thread".into()));
        return Err(e);
    }
    Ok(handle)
}

// ------------------------------------------------------------------ reader

/// Input waits while the pane's writer has more than this queued (spec
/// 6.8: input runs only as fast as the writer drains; our number).
pub const INPUT_QUEUE_MAX: usize = 1 << 20;

/// A hook call waits at most this long for the plugin host's reply, then
/// answers "no decision" (spec 16.3: hooks fail open). The plugin host
/// answers at the hook's own declared `timeout_s` (1 to 600 s, enforced
/// there); this is only the backstop, so it is the longest declarable
/// timeout plus a margin and never cuts a long hold (a permission hook
/// held for minutes).
pub const HOOK_REPLY_DEADLINE: Duration = Duration::from_secs(MAX_HOOK_TIMEOUT_S + 5);

/// The longest `timeout_s` a `[[hook]]` may declare (plugin manifest rule,
/// `plugin-api`'s `MAX_HOOK_TIMEOUT_S`; checked equal in a test).
pub const MAX_HOOK_TIMEOUT_S: u64 = 600;

struct Reader {
    shared: Arc<Shared>,
    cfg: ConnConfig,
    pending: Option<HelloSlot>,
    decoder: Decoder,
    rates: ClientRates,
    read_only_log: LogGate,
    channels: BTreeSet<ChanId>,
    hook_busy: Arc<AtomicBool>,
    /// A local client's `Dial`: the transport goes to the dialler.
    handover: Option<crabitty_session_proto::msg::DialTarget>,
    /// The peer is from another account (set at the hello).
    guest: bool,
    /// The connection sent `ControlOpen`: from then on it may send only
    /// what [`control_may_send`] allows, whether the open was granted or
    /// not, and it never becomes a client.
    control: bool,
    /// When this connection was last told [`GUEST_REFUSED`] or
    /// [`CONTROL_REFUSED`] (at most [`GUEST_REFUSALS_PER_SEC`] times, all
    /// within the last second).
    guest_refusals: VecDeque<Instant>,
    /// The overview's requests: `TreeRequest` ([`TREES_PER_SEC`]) and
    /// `PanePeek` ([`PEEKS_PER_SEC`]).
    overview: (crate::credits::Rate, crate::credits::Rate),
}

/// `TreeRequest`s a connection may make each second; over that the reader
/// answers `Error{Limited}`.
pub const TREES_PER_SEC: u32 = 2;
/// `PanePeek`s a connection may make each second (as the capture calls,
/// [`crate::control::CAPTURES_PER_SEC`]).
pub const PEEKS_PER_SEC: u32 = crate::control::CAPTURES_PER_SEC;

fn protocol(e: impl std::fmt::Display) -> CloseReason {
    CloseReason::Protocol(e.to_string())
}

impl Reader {
    fn new(shared: Arc<Shared>, cfg: ConnConfig, pending: Option<HelloSlot>) -> Self {
        Self {
            decoder: Decoder::new(cfg.limits.clone()),
            rates: ClientRates::new(&cfg.limits),
            shared,
            cfg,
            pending,
            read_only_log: LogGate::default(),
            channels: BTreeSet::new(),
            hook_busy: Arc::new(AtomicBool::new(false)),
            handover: None,
            guest: false,
            control: false,
            guest_refusals: VecDeque::new(),
            overview: (
                crate::credits::Rate::per_second(TREES_PER_SEC),
                crate::credits::Rate::per_second(PEEKS_PER_SEC),
            ),
        }
    }

    fn handle(&self) -> ConnHandle {
        ConnHandle(self.shared.clone())
    }

    fn run(&mut self, mut t: Box<dyn Transport>, sched: JoinHandle<()>, exit: Receiver<()>) {
        let reason = match self.hello(t.as_mut()) {
            Ok(()) => self.serve(t.as_mut()).err().unwrap_or(CloseReason::Eof),
            Err(r) => r,
        };
        self.pending = None;
        if let Some(target) = self.handover.take() {
            self.hand_over(t, sched, &exit, target);
            return;
        }
        let error = match &reason {
            CloseReason::Protocol(m) => {
                (self.shared.log)(&format!(
                    "{}: protocol violation: {m}",
                    self.shared.peer_label()
                ));
                // Before the hello the connection closes without a reply
                // (spec 6.3); afterwards with `Error{Protocol}` (6.13).
                self.shared
                    .accepted
                    .load(Ordering::Acquire)
                    .then(|| m.clone())
            }
            _ => None,
        };
        self.shared.set_reason(reason);
        // Let the scheduler send `Error` and flush (bounded), then end both.
        if !self.shared.closed.load(Ordering::Acquire) {
            let _ = self.shared.cmds.try_send(Cmd::Close { bye: None, error });
            let _ = exit.recv_timeout(Duration::from_secs(1));
        }
        self.shared.closed.store(true, Ordering::Release);
        t.shutdown();
        let _ = sched.join();
        if let Some(port) = &self.cfg.channels {
            for chan in std::mem::take(&mut self.channels) {
                port(ChannelMsg::Close {
                    conn: self.shared.id,
                    chan,
                });
            }
        }
        lock(&self.cfg.registry.0).remove(&self.shared.id);
        if self.shared.accepted.load(Ordering::Acquire) {
            let reason = lock(&self.shared.reason)
                .clone()
                .unwrap_or(CloseReason::Eof);
            self.cfg
                .actor
                .post(ActorMsg::ConnClosed(self.shared.id, reason));
        }
    }

    /// `Dial` from a local client (supporter-services 6.5): the scheduler
    /// flushes what it has and ends without shutting the transport down,
    /// the actor sees the connection close, and the dialler takes the
    /// transport over (it answers `Dialed` or `Error` on it itself). A
    /// scheduler that does not end within a second (a client that does not
    /// read) closes the connection instead.
    fn hand_over(
        &mut self,
        t: Box<dyn Transport>,
        sched: JoinHandle<()>,
        exit: &Receiver<()>,
        target: crabitty_session_proto::msg::DialTarget,
    ) {
        let ended = self.shared.cmds.try_send(Cmd::Handover).is_ok()
            && matches!(
                exit.recv_timeout(Duration::from_secs(1)),
                Err(RecvTimeoutError::Disconnected)
            );
        self.shared.set_reason(CloseReason::Closed);
        self.shared.closed.store(true, Ordering::Release);
        if !ended {
            t.shutdown();
        }
        let _ = sched.join();
        lock(&self.cfg.registry.0).remove(&self.shared.id);
        if self.shared.accepted.load(Ordering::Acquire) {
            self.cfg
                .actor
                .post(ActorMsg::ConnClosed(self.shared.id, CloseReason::Closed));
        }
        if ended && let Some(port) = &self.cfg.dial {
            let peer = lock(&self.shared.peer).clone();
            // The dialler's copy of the transport (and of its writer) is
            // counted in `Connections::close_all` until it is dropped: the
            // daemon's stop waits for dialled connections too.
            let t = Box::new(Held {
                t,
                _live: Live::new(&self.cfg.registry.1),
            });
            port.dial(&peer, target, t);
        }
    }

    fn read_exact(&self, t: &mut dyn Transport, buf: &mut [u8]) -> Result<(), CloseReason> {
        match t.read_exact(buf) {
            Ok(()) => {
                self.shared.rx_now();
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Err(CloseReason::Eof),
            Err(e) => Err(CloseReason::Io(e.to_string())),
        }
    }

    /// The preamble and the hello (spec 4.2 item 3, 6.3). The deadline is
    /// the scheduler's: it shuts the transport down, which ends these
    /// reads.
    fn hello(&mut self, t: &mut dyn Transport) -> Result<(), CloseReason> {
        let mut head = [0u8; PREAMBLE_LEN];
        self.read_exact(t, &mut head[..8])?;
        let mut prefix = classify_prefix(&head[..8], &self.cfg.limits);
        if prefix.is_none() {
            self.read_exact(t, &mut head[8..])?;
            prefix = classify_prefix(&head, &self.cfg.limits);
        }
        let len = match prefix {
            // Supporter-services 6.6: the SSH bridge preamble is the local
            // SSH bridge's alone. From a network peer (TLS, broker) it would
            // turn the connection into an SSH peer (admin, `EnrollOverSsh`),
            // so it is refused whatever `PeerInfo::via_bridge` would do.
            Some(Prefix::Bridge(_)) if lock(&self.shared.peer).kind != PeerKind::Local => {
                return Err(protocol("a bridge preamble on a network connection"));
            }
            Some(Prefix::Bridge(p)) => {
                {
                    let mut peer = lock(&self.shared.peer);
                    *peer = peer.via_bridge(&p);
                }
                let mut first8 = [0u8; 8];
                self.read_exact(t, &mut first8)?;
                head[..8].copy_from_slice(&first8);
                check_hello_header(&first8, &self.cfg.limits).map_err(protocol)?
            }
            Some(Prefix::Hello(n)) => n,
            Some(Prefix::BadPreamble) => return Err(protocol("malformed bridge preamble")),
            Some(Prefix::BadHeader(e)) => return Err(protocol(e)),
            None => return Err(protocol("short prefix")),
        };
        let mut frame = vec![0u8; FRAME_HEADER_LEN + len];
        frame[..FRAME_HEADER_LEN].copy_from_slice(&head[..FRAME_HEADER_LEN]);
        self.read_exact(t, &mut frame[FRAME_HEADER_LEN..])?;
        self.decoder.push(&frame).map_err(protocol)?;
        let hello = match self.decoder.next() {
            Ok(Some(Message::Control(h))) => h,
            Ok(_) => return Err(protocol("not a hello")),
            Err(e) => return Err(protocol(e)),
        };
        let peer = lock(&self.shared.peer).clone();
        self.guest = peer.kind == PeerKind::Shared;
        match negotiate(&hello, &self.cfg.server, &peer) {
            HelloOutcome::Accept(info, reply) => {
                // Spec 26.2: the receiver MUST set the negotiated bits right
                // after the hello; until then a feature message or a
                // compressed frame is an error.
                self.decoder.set_features(info.features);
                self.decoder.set_max_frame(info.max_frame);
                *lock(&self.shared.hello) = Some(info.clone());
                self.shared.cmd(Cmd::Hello(Box::new(info), reply));
                self.pending = None;
                self.shared.accepted.store(true, Ordering::Release);
                self.cfg
                    .actor
                    .post(ActorMsg::Accepted(self.shared.id, peer));
                Ok(())
            }
            HelloOutcome::Refuse(m) => {
                self.shared.cmd(Cmd::Refuse(m));
                Err(CloseReason::Closed)
            }
            HelloOutcome::Close(why) => Err(protocol(why)),
        }
    }

    fn serve(&mut self, t: &mut dyn Transport) -> Result<(), CloseReason> {
        let mut buf = vec![0u8; 64 << 10];
        loop {
            let n = match t.read(&mut buf) {
                Ok(0) => return Err(CloseReason::Eof),
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(CloseReason::Io(e.to_string())),
            };
            if self.shared.closed.load(Ordering::Acquire) {
                return Err(CloseReason::Closed);
            }
            self.shared.rx_now();
            self.decoder.push(&buf[..n]).map_err(protocol)?;
            while let Some(m) = self.decoder.next().map_err(protocol)? {
                self.route(m)?;
            }
        }
    }

    fn send(&self, m: ControlMsg) {
        self.shared.cmd(Cmd::Send(Message::Control(m)));
    }

    fn limited(&self, about: ErrorAbout, what: &str) {
        self.shared
            .counters
            .rate_limited
            .fetch_add(1, Ordering::Relaxed);
        self.send(ControlMsg::Error {
            code: ErrorCode::Limited,
            message: format!("{what} over its rate"),
            about,
        });
    }

    /// A request that a client may make and this peer, from another
    /// account, may not: refused, and the connection stays open, because
    /// an ordinary client sends some of these on its own. A peer that
    /// keeps asking is closed.
    fn guest_refused(&mut self, now: Instant) -> Result<(), CloseReason> {
        self.refused(
            now,
            GUEST_REFUSED,
            "too many requests that a shared connection may not make",
        )
    }

    /// A message that a control connection may not send: refused the same
    /// way, and the connection stays open unless it keeps asking.
    fn control_refused(&mut self, now: Instant) -> Result<(), CloseReason> {
        self.refused(
            now,
            CONTROL_REFUSED,
            "too many requests that a control connection may not make",
        )
    }

    fn refused(
        &mut self,
        now: Instant,
        answer: &'static str,
        too_many: &'static str,
    ) -> Result<(), CloseReason> {
        while self
            .guest_refusals
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= Duration::from_secs(1))
        {
            self.guest_refusals.pop_front();
        }
        if self.guest_refusals.len() >= GUEST_REFUSALS_PER_SEC {
            return Err(protocol(too_many));
        }
        self.guest_refusals.push_back(now);
        self.send(ControlMsg::Error {
            code: ErrorCode::Forbidden,
            message: answer.into(),
            about: ErrorAbout::Request,
        });
        Ok(())
    }

    fn route(&mut self, m: Message) -> Result<(), CloseReason> {
        if !client_may_send(&m) {
            return Err(protocol("a message a client may not send"));
        }
        let now = (self.cfg.rate_clock)();
        if self.guest && !guest_may_send(&m) {
            // The owner's log learns of it (at most a line a minute for
            // this connection: the actor counts).
            let (_, _, name) = kind_of(&m);
            self.cfg
                .actor
                .post(ActorMsg::GuestRefused(self.shared.id, name));
            return self.guest_refused(now);
        }
        // A control connection is never also a client (session-control
        // spec 4.2): from its `ControlOpen` on, the short list applies on
        // every lane.
        if self.control && !control_may_send(&m) {
            return self.control_refused(now);
        }
        if matches!(m, Message::Control(ControlMsg::ControlOpen { .. })) {
            self.control = true;
        }
        let id = self.shared.id;
        match m {
            Message::Input(InputMsg::Input {
                pane,
                input_seq,
                bytes,
            }) => self.input(pane, input_seq, bytes),
            Message::Plugin(p) => {
                self.plugin(p);
                Ok(())
            }
            Message::Control(c) => {
                match c {
                    ControlMsg::Ping { nonce } => self.send(ControlMsg::Pong { nonce }),
                    ControlMsg::Pong { .. } => {}
                    ControlMsg::Bye { reason } => return Err(CloseReason::Bye(reason)),
                    ControlMsg::Error { code, message, .. } => (self.shared.log)(&format!(
                        "{}: client reported {code:?}: {}",
                        self.shared.peer_label(),
                        crabitty_session_proto::text::sanitize(
                            &message,
                            crabitty_session_proto::text::MESSAGE_MAX
                        )
                    )),
                    ControlMsg::Ack {
                        pane,
                        instance,
                        seq,
                    } => {
                        self.shared.cmd(Cmd::Ack(pane, instance, seq));
                    }
                    ControlMsg::HistoryRequest {
                        pane,
                        epoch,
                        before_row,
                        max_rows,
                    } => {
                        if self.rates.history.try_take(now, 1) {
                            self.shared
                                .cmd(Cmd::History(pane, epoch, before_row, max_rows));
                        } else {
                            self.limited(ErrorAbout::Pane(pane), "history requests");
                        }
                    }
                    ControlMsg::ResyncRequest { pane } => {
                        if self.rates.resync(now, pane.0) {
                            self.shared.cmd(Cmd::Resync(pane));
                        } else {
                            self.limited(ErrorAbout::Pane(pane), "resync requests");
                        }
                    }
                    ControlMsg::BlobRequest { hash } => {
                        if self.rates.blobs.try_take(now, 1) {
                            self.shared.cmd(Cmd::Blob(hash));
                        } else {
                            self.limited(ErrorAbout::Request, "blob requests");
                        }
                    }
                    // A command-records call counts against the history
                    // rate (session-control spec 5.9) and is answered by
                    // name, with its call number.
                    ControlMsg::CommandsRequest { call, .. }
                        if !self.rates.history.try_take(now, 1) =>
                    {
                        self.shared
                            .counters
                            .rate_limited
                            .fetch_add(1, Ordering::Relaxed);
                        self.send(ControlMsg::CallError {
                            call,
                            name: crabitty_session_proto::command::Refusal::Limited,
                            message: "command record requests over their rate".into(),
                        });
                    }
                    // The overview's rates (remote-sessions 28); the tree with
                    // process facts shares the tree's, and a screen watch the
                    // previews'.
                    ControlMsg::TreeRequest { .. } | ControlMsg::TreeRequest2 { .. }
                        if !self.overview.0.try_take(now, 1) =>
                    {
                        self.limited(ErrorAbout::Request, "tree requests");
                    }
                    ControlMsg::PanePeek { pane, .. } if !self.overview.1.try_take(now, 1) => {
                        self.limited(ErrorAbout::Pane(pane), "pane previews");
                    }
                    ControlMsg::ScreenWatch { .. } if !self.overview.1.try_take(now, 1) => {
                        self.limited(ErrorAbout::Request, "screen watches");
                    }
                    ControlMsg::Intent { id: intent, .. }
                    | ControlMsg::IntentSsh { id: intent, .. }
                        if !self.rates.intents.try_take(now, 1) =>
                    {
                        self.shared
                            .counters
                            .rate_limited
                            .fetch_add(1, Ordering::Relaxed);
                        self.send(ControlMsg::IntentResult {
                            id: intent,
                            outcome: IntentOutcome::Limited,
                        });
                    }
                    ControlMsg::ConfirmAnswer { .. } | ControlMsg::ClipboardAnswer { .. } => {
                        self.shared.cmd(Cmd::Answered(c.clone()));
                        self.cfg.actor.post(ActorMsg::Control(id, c));
                    }
                    ControlMsg::HookCall {
                        plugin,
                        args,
                        payload,
                        pane,
                    } => self.hook(plugin, args, payload, pane),
                    ControlMsg::Dial { target }
                        if self.cfg.dial.is_some()
                            && lock(&self.shared.peer).kind
                                == crabitty_session_transport::PeerKind::Local =>
                    {
                        // Supporter-services 6.5: the dialler takes this
                        // connection over (network peers go on to the
                        // actor, which refuses them, 6.6).
                        self.handover = Some(target);
                        return Err(CloseReason::Closed);
                    }
                    other => self.cfg.actor.post(ActorMsg::Control(id, other)),
                }
                Ok(())
            }
            Message::Stream(_) | Message::Bulk(_) => {
                Err(protocol("a message a client may not send"))
            }
        }
    }

    /// Input bypasses the actor (spec 3.3, 6.8).
    fn input(&mut self, pane: PaneId, input_seq: u32, bytes: Vec<u8>) -> Result<(), CloseReason> {
        let routes = self.handle().routes();
        let c = &self.shared.counters;
        if routes.client.is_none() {
            c.input_unrouted.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        if routes.role == Role::ReadOnly {
            c.input_read_only.fetch_add(1, Ordering::Relaxed);
            if let Some(n) = self.read_only_log.per_minute(Instant::now()) {
                (self.shared.log)(&format!(
                    "{}: input from a read-only client refused ({n} more since the last report)",
                    self.shared.peer_label()
                ));
            }
            return Ok(());
        }
        let Some(sink) = routes.panes.get(&pane) else {
            c.input_unrouted.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        };
        let len = bytes.len() as u64;
        while let Some(wait) = self.rates.input.take_or_wait(Instant::now(), len) {
            std::thread::sleep(wait.min(Duration::from_millis(50)));
            if self.shared.closed.load(Ordering::Acquire) {
                return Err(CloseReason::Closed);
            }
        }
        while sink.queued() > INPUT_QUEUE_MAX {
            std::thread::sleep(Duration::from_millis(2));
            if self.shared.closed.load(Ordering::Acquire) {
                return Err(CloseReason::Closed);
            }
        }
        // Re-checked under the table's lock: the route may have gone while
        // this input waited (a revocation answers only after it is gone).
        if !self.handle().write_routed(pane, bytes) {
            c.input_unrouted.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        c.input_bytes.fetch_add(len, Ordering::Relaxed);
        lock(&self.shared.input_acks).insert(pane, input_seq);
        Ok(())
    }

    /// The client a plugin channel belongs to and the role it acts with:
    /// the attached client (spec 6.12), or, before or without an
    /// attachment, the channel-only slot of a connection granted
    /// `CHANNELS_UNATTACHED` (mobile spec 18.1): a client id of its own
    /// and the connection's role ceiling, the same ceiling an attachment
    /// would be held to. The slot has no panes, size or presence and the
    /// actor never hears of it (no `client.attached`); the connection
    /// itself already counts against the daemon's client limit. `create`:
    /// give the slot its id now (a `ChannelOpen`); `None` when neither
    /// applies.
    fn channel_slot(&self, routes: &Routes, create: bool) -> Option<(ClientId, Role)> {
        if let Some(c) = routes.client {
            return Some((c, routes.role));
        }
        let granted = lock(&self.shared.hello)
            .as_ref()
            .is_some_and(|h| h.features & features::CHANNELS_UNATTACHED != 0);
        if !granted {
            return None;
        }
        let role = lock(&self.shared.peer).role_ceiling;
        let mut slot = lock(&self.shared.channel_client);
        let id = match *slot {
            Some(id) => id,
            None if create => *slot.insert(ClientId(crabitty_core::layout::WindowId::next().0)),
            None => return None,
        };
        Some((id, role))
    }

    fn plugin(&mut self, p: WirePluginMsg) {
        let id = self.shared.id;
        let routes = self.handle().routes();
        let refuse = |chan, message: &str| {
            self.shared
                .cmd(Cmd::Send(Message::Plugin(WirePluginMsg::ChannelRefused {
                    chan,
                    message: message.to_owned(),
                })));
        };
        match p {
            WirePluginMsg::ChannelOpen { chan, plugin, name } => {
                let Some(port) = &self.cfg.channels else {
                    return refuse(chan, "plugin channels are not available");
                };
                let Some((client, role)) = self.channel_slot(&routes, true) else {
                    return refuse(chan, "not attached");
                };
                if self.channels.contains(&chan) {
                    return refuse(chan, "channel already open");
                }
                if self.channels.len() >= self.cfg.limits.channels {
                    return refuse(chan, "too many channels");
                }
                self.channels.insert(chan);
                port(ChannelMsg::Open {
                    conn: id,
                    client,
                    role,
                    chan,
                    plugin,
                    name,
                });
            }
            WirePluginMsg::ChannelData { chan, bytes } => {
                // Read-only clients may only open `observe` channels and
                // their data is dropped by the core (spec 6.12).
                let port = self.cfg.channels.as_ref();
                let role = self.channel_slot(&routes, false).map(|(_, r)| r);
                match port {
                    Some(port)
                        if self.channels.contains(&chan) && role == Some(Role::ReadWrite) =>
                    {
                        port(ChannelMsg::Data {
                            conn: id,
                            chan,
                            bytes,
                        });
                    }
                    _ => {
                        self.shared
                            .counters
                            .channel_dropped
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            WirePluginMsg::ChannelClose { chan, .. } => {
                if self.channels.remove(&chan)
                    && let Some(port) = &self.cfg.channels
                {
                    port(ChannelMsg::Close { conn: id, chan });
                }
            }
            WirePluginMsg::ChannelOpened { .. } | WirePluginMsg::ChannelRefused { .. } => {}
        }
    }

    /// A control-only hook call (spec 16.3): one in flight per connection;
    /// the reply (or "no decision" at the deadline) is sent by a waiter
    /// thread so the reader keeps reading.
    fn hook(&mut self, plugin: String, args: Vec<String>, payload: Vec<u8>, pane: Option<PaneId>) {
        if self.hook_busy.swap(true, Ordering::AcqRel) {
            self.limited(ErrorAbout::Request, "hook calls (one at a time)");
            return;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let call = HookCall {
            conn: self.shared.id,
            plugin,
            args,
            payload,
            pane,
            // Verification (the caller's parent chain reaches the pane's
            // shell) belongs to the plugin host's ingress (WP-PHOST).
            verified: false,
            pid: lock(&self.shared.peer).pid,
        };
        self.cfg.actor.post(ActorMsg::Hook(call, HookReplyTx(tx)));
        let handle = self.handle();
        let busy = self.hook_busy.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("conn-{}-hook", self.shared.id.0))
            .spawn(move || {
                let reply = rx.recv_timeout(HOOK_REPLY_DEADLINE).ok().flatten();
                busy.store(false, Ordering::Release);
                handle.send(Message::Control(ControlMsg::HookReply { reply }));
            });
        if spawned.is_err() {
            self.hook_busy.store(false, Ordering::Release);
            self.send(ControlMsg::HookReply { reply: None });
        }
    }
}

// ------------------------------------------------------------------ scheduler

/// Bytes written per `write` call at most, so commands are looked at
/// between batches (our choice).
const WRITE_BATCH: usize = 256 << 10;

/// Plugin-lane bytes queued per connection at most: one channel window
/// for each channel a client may open (spec 6.9, 6.12: 256 KiB per
/// channel, 16 channels). Data beyond it is dropped and counted (our
/// approximation of the per-channel window; the plugin host paces).
fn plugin_queue_max(l: &Limits) -> usize {
    l.channel_window * l.channels
}

struct Scheduler {
    shared: Arc<Shared>,
    writer: Box<dyn Write + Send>,
    rx: Receiver<Cmd>,
    limits: Limits,
    history_rows: usize,
    clock: ConnClock,
    enc: Encoder,
    streams: Option<Streams>,
    gate: OutboundGate,
    coalesce: BTreeMap<(u8, u64), Message>,
    nonce: u64,
    out: Vec<u8>,
    /// The last pass produced nothing: work the streams report is not
    /// retried until a command, a wake or a deadline (never a spin).
    stalled: bool,
    /// A write failed (its error): the scheduler stops writing and drains.
    write_failed: Option<String>,
    /// Limits the log line about a message held back from a guest.
    guest_log: LogGate,
}

/// After a failed write, the least time the scheduler waits for the reader
/// to reach the end of the stream before it ends the transport (our
/// number: a client that closed is read to its end at once). It waits
/// longer when something was received lately: up to the idle limit counted
/// from the last byte received, so a reader that the system runs late does
/// not lose what the client sent last (see `Scheduler::drain`). A peer that
/// stopped reading but keeps the connection open is held no longer than a
/// silent connection.
pub const WRITE_FAILED_DRAIN: Duration = Duration::from_secs(2);

/// At a stop, how long [`Connections::close_all`] lets the connections the
/// actor closed write what was queued for them before it shuts them (our
/// number: a client that reads takes milliseconds; this only bounds a peer
/// that does not read).
pub const CLOSE_FLUSH_WAIT: Duration = Duration::from_secs(1);

impl Scheduler {
    fn new(
        shared: Arc<Shared>,
        writer: Box<dyn Write + Send>,
        rx: Receiver<Cmd>,
        cfg: &ConnConfig,
    ) -> Self {
        let mut clock = ConnClock::new(shared.started, cfg.timeouts.hello);
        clock.idle_timeout = cfg.timeouts.idle;
        clock.ping_after = cfg.timeouts.ping;
        let mut enc = Encoder::new(DEFAULT_MAX_FRAME, false);
        enc.set_limits(cfg.limits.clone());
        Self {
            shared,
            writer,
            rx,
            limits: cfg.limits.clone(),
            history_rows: cfg.snapshot_history_rows,
            clock,
            enc,
            streams: None,
            gate: OutboundGate::new(&cfg.limits),
            coalesce: BTreeMap::new(),
            nonce: 0,
            out: Vec::new(),
            stalled: false,
            write_failed: None,
            guest_log: LogGate::default(),
        }
    }

    fn log(&self, line: &str) {
        (self.shared.log)(&format!("connection {}: {line}", self.shared.id.0));
    }

    fn run(&mut self) {
        self.serve();
        if let Some(why) = self.write_failed.take()
            && !self.shared.closed.load(Ordering::Acquire)
        {
            self.drain(why);
        }
    }

    /// A write failed: the client is gone or no longer reads. What it sent
    /// before (a `Detach` written just before it closed) may still be
    /// unread, and shutting the transport now would lose it: the slot would
    /// then wait for a resume and no `client.detached` would be raised. The
    /// reader goes on to the end of the stream and sends `Close`; this waits
    /// for that (or the actor's close), then ends the transport.
    ///
    /// The wait is [`WRITE_FAILED_DRAIN`] at least, and up to the idle limit
    /// after the last byte received. A fixed two seconds was not enough: on
    /// a busy machine the reader may not run for that long, and ending the
    /// transport then marks the connection closed, so the reader drops the
    /// `Detach` it reads afterwards. A client that really closed is read to
    /// its end at once either way; a peer that stops reading and keeps the
    /// connection open is held at most as long as a silent one.
    fn drain(&mut self, why: String) {
        let now = Instant::now();
        let last_rx = self.shared.started
            + Duration::from_millis(self.shared.last_rx_ms.load(Ordering::Acquire));
        let until = (now + WRITE_FAILED_DRAIN).max(last_rx + self.clock.idle_timeout);
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || self.shared.closed.load(Ordering::Acquire) {
                break;
            }
            match self.rx.recv_timeout(left) {
                Ok(Cmd::Close { .. }) | Err(_) => break,
                Ok(Cmd::Wake) => self.shared.wake_queued.store(false, Ordering::Release),
                Ok(_) => {}
            }
        }
        self.shared.shut(CloseReason::Io(why));
    }

    fn serve(&mut self) {
        loop {
            if self.shared.closed.load(Ordering::Acquire) || self.write_failed.is_some() {
                return;
            }
            // Event-driven (spec 22 idle budget): a command, a pane's wake
            // (new records), or the nearest real deadline (the keepalive
            // clock, a screen-mode pane's next screen); never a poll. Work
            // the last pass left (a pane further behind than one batch, a
            // queued history page) goes on at once: no wake would come for
            // it once the program is quiet.
            let busy = !self.enc.is_idle()
                || !self.coalesce.is_empty()
                || (!self.stalled && self.streams.as_ref().is_some_and(Streams::has_work));
            let first = if busy {
                self.rx.try_recv().ok()
            } else {
                let now = Instant::now();
                let deadline = self.next_deadline(now);
                let r = match deadline {
                    None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    Some(d) => self.rx.recv_timeout(d.saturating_duration_since(now)),
                };
                match r {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            };
            let mut cmds: Vec<Cmd> = first.into_iter().collect();
            while cmds.len() < 256 {
                match self.rx.try_recv() {
                    Ok(c) => cmds.push(c),
                    Err(_) => break,
                }
            }
            for c in cmds {
                if !self.command(c) {
                    return;
                }
            }
            let now = Instant::now();
            self.clock.last_rx = self.shared.started
                + Duration::from_millis(self.shared.last_rx_ms.load(Ordering::Acquire));
            match self.clock.check(now) {
                ClockAction::Timeout => {
                    self.log(if self.clock.hello_done {
                        "nothing received for too long: closing"
                    } else {
                        "no hello in time: closing"
                    });
                    self.shared.shut(CloseReason::Timeout);
                    return;
                }
                ClockAction::Ping if self.enc.is_idle() => {
                    self.nonce += 1;
                    let _ = self
                        .enc
                        .queue(&Message::Control(ControlMsg::Ping { nonce: self.nonce }));
                }
                _ => {}
            }
            self.produce(now);
            // Nothing queued by this pass (and nothing left over).
            self.stalled = self.enc.is_idle();
            if !self.write_batch(now) {
                return;
            }
        }
    }

    /// When the scheduler must look again without a command: the
    /// keepalive clock's next action (re-read from the reader's last
    /// receive time), and the streams' next screen.
    fn next_deadline(&mut self, now: Instant) -> Option<Instant> {
        self.clock.last_rx = self.shared.started
            + Duration::from_millis(self.shared.last_rx_ms.load(Ordering::Acquire));
        let clock = Some(self.clock.next_deadline());
        let streams = self.streams.as_ref().and_then(|s| s.next_deadline(now));
        clock.into_iter().chain(streams).min()
    }

    fn produce(&mut self, now: Instant) {
        if let Some(s) = &mut self.streams {
            let acks = lock(&self.shared.input_acks).clone();
            let failures = s.produce(&mut self.enc, &|p| acks.get(&p).copied().unwrap_or(0), now);
            *lock(&self.shared.stream_stats) = s.stats();
            for f in failures {
                self.log(&f);
            }
        }
        if self.enc.pending(Lane::Control) == 0 && !self.coalesce.is_empty() {
            for (_, m) in std::mem::take(&mut self.coalesce) {
                self.queue(&m);
            }
        }
    }

    fn write_batch(&mut self, now: Instant) -> bool {
        self.out.clear();
        while self.out.len() < WRITE_BATCH && self.enc.next_frame(&mut self.out).is_some() {}
        self.flush(now)
    }

    fn flush(&mut self, now: Instant) -> bool {
        if self.out.is_empty() {
            return true;
        }
        let r = self
            .writer
            .write_all(&self.out)
            .and_then(|()| self.writer.flush());
        self.out.clear();
        match r {
            Ok(()) => {
                self.clock.last_tx = now;
                true
            }
            Err(e) => {
                // Not shut here: see `drain`. The callers that close anyway
                // (`Close`, `Refuse`, a bad `Ack`) shut right after.
                self.shared.set_reason(CloseReason::Io(e.to_string()));
                self.write_failed = Some(e.to_string());
                false
            }
        }
    }

    /// Writes the control lane's queued frames now (before a close).
    fn flush_control(&mut self) {
        self.out.clear();
        while self.enc.pending(Lane::Control) > 0 && self.enc.next_frame(&mut self.out).is_some() {}
        let _ = self.flush(Instant::now());
    }

    /// Queues a control, stream-notice or plugin message. For a peer from
    /// another account this is the last check: a kind that is not for
    /// guests is dropped here, counted, and logged at most once a minute.
    fn queue(&mut self, m: &Message) {
        if !guest_may_receive(m) && lock(&self.shared.peer).kind == PeerKind::Shared {
            self.shared
                .counters
                .guest_dropped
                .fetch_add(1, Ordering::Relaxed);
            if let Some(more) = self.guest_log.per_minute(Instant::now()) {
                let (_, _, name) = kind_of(m);
                self.log(&format!(
                    "held back a {name} message that is not for a shared connection \
                     ({more} more since the last line)"
                ));
            }
            return;
        }
        if let Err(e) = self.enc.queue(m) {
            self.log(&format!("dropped a message: {e}"));
        }
    }

    fn error(&mut self, e: ControlMsg) {
        self.queue(&Message::Control(e));
    }

    /// Handles one command; `false` ends the scheduler.
    fn command(&mut self, c: Cmd) -> bool {
        let now = Instant::now();
        match c {
            Cmd::Hello(info, reply) => {
                // The ServerHello goes out framed with the pre-hello cap;
                // everything after it with the negotiated values.
                self.queue(&Message::Control(reply));
                self.flush_control();
                self.enc = Encoder::new(info.max_frame, info.features & features::ZSTD != 0);
                self.limits.max_frame = info.max_frame;
                self.enc.set_limits(self.limits.clone());
                self.streams = Some(Streams::new(StreamConfig {
                    limits: self.limits.clone(),
                    saved_state_version: info.saved_state_version,
                    same_conformance: !info.screens_only,
                    images: info.features & features::IMAGES != 0,
                    history_rows: self.history_rows,
                }));
                self.clock.hello_done = true;
            }
            Cmd::Refuse(m) => {
                self.queue(&Message::Control(m));
                self.flush_control();
                self.shared.shut(CloseReason::Closed);
                return false;
            }
            Cmd::Handover => {
                self.flush_control();
                return false;
            }
            Cmd::Close { bye, error } => {
                if let Some(message) = error {
                    let message = crabitty_session_proto::text::sanitize(&message, 1024);
                    self.error(ControlMsg::Error {
                        code: ErrorCode::Protocol,
                        message,
                        about: ErrorAbout::Request,
                    });
                }
                if let Some(reason) = bye {
                    self.queue(&Message::Control(ControlMsg::Bye { reason }));
                }
                self.flush_control();
                self.shared.shut(CloseReason::Closed);
                return false;
            }
            Cmd::Send(m) => {
                if self.streams.is_none() {
                    return true; // before the hello: nothing for the actor to send
                }
                self.send(m, now);
            }
            Cmd::Subscribe(s) => {
                if let Some(st) = &mut self.streams {
                    st.subscribe(s);
                }
            }
            Cmd::Unsubscribe(pane, reason) => {
                let was = self.streams.as_mut().is_some_and(|st| st.unsubscribe(pane));
                if let (true, Some(reason)) = (was, reason) {
                    self.queue(&Message::Stream(StreamMsg::PaneGone { pane, reason }));
                }
            }
            Cmd::Ack(pane, instance, seq) => {
                if let Some(st) = &mut self.streams
                    && let Err(e) = st.ack(pane, instance, seq)
                {
                    self.shared.set_reason(protocol(&e));
                    self.error(ControlMsg::Error {
                        code: ErrorCode::Protocol,
                        message: e.to_string(),
                        about: ErrorAbout::Pane(pane),
                    });
                    self.flush_control();
                    self.shared.shut(protocol(e));
                    return false;
                }
            }
            Cmd::History(pane, epoch, before, max) => {
                if let Some(st) = &mut self.streams
                    && let Err(e) = st.request_history(pane, epoch, before, max)
                {
                    self.error(e.to_control());
                }
            }
            Cmd::Resync(pane) => {
                if let Some(st) = &mut self.streams
                    && let Err(e) = st.resync(pane)
                {
                    self.error(e.to_control());
                }
            }
            Cmd::Blob(hash) => {
                if let Some(st) = &mut self.streams
                    && let Err(e) = st.request_blob(hash)
                {
                    self.error(e.to_control());
                }
            }
            Cmd::Answered(m) => self.gate.answered(&m),
            Cmd::Wake => self.shared.wake_queued.store(false, Ordering::Release),
        }
        true
    }

    fn drop_counted(&self, what: Dropped) {
        self.shared
            .counters
            .outbound_dropped
            .fetch_add(1, Ordering::Relaxed);
        let _ = what;
    }

    fn send(&mut self, m: Message, now: Instant) {
        match &m {
            Message::Control(c) => {
                if let Err(d) = self.gate.admit(c, now) {
                    self.drop_counted(d);
                    return;
                }
                let key = match c {
                    ControlMsg::PaneMeta { pane, .. } => Some((0, pane.0)),
                    ControlMsg::TrayPreview { pane, .. } => Some((1, pane.0)),
                    _ => None,
                };
                if let Some(k) = key {
                    self.coalesce.insert(k, m);
                    return;
                }
            }
            Message::Plugin(WirePluginMsg::ChannelData { bytes, .. })
                if self.enc.pending(Lane::Plugin) + bytes.len()
                    > plugin_queue_max(&self.limits) =>
            {
                self.shared
                    .counters
                    .channel_dropped
                    .fetch_add(1, Ordering::Relaxed);
                return;
            }
            Message::Input(_) => {
                self.log("dropped an input-lane message from the daemon");
                return;
            }
            _ => {}
        }
        self.queue(&m);
    }
}

// ------------------------------------------------------------------ fuzz

/// Fuzz body of `bridge_preamble` (spec 23.4): a connection's first bytes
/// as the reader takes them: the optional preamble (and the peer it
/// yields), the hello's frame header, the hello and its negotiation.
#[doc(hidden)]
pub fn fuzz_bridge_preamble(data: &[u8]) {
    let l = Limits::default();
    let mut peer = PeerInfo {
        kind: crabitty_session_transport::PeerKind::Local,
        admin: true,
        pid: Some(1),
        uid: Some(1000),
        bridge_addr: None,
        device: None,
        role_ceiling: Role::ReadWrite,
        scope: crabitty_session_transport::Scope::All,
        account: None,
        account_id: Some(crabitty_session_transport::AccountId::Uid(1000)),
        integrity: None,
    };
    let mut rest = data;
    let len = match classify_prefix(rest, &l) {
        Some(Prefix::Bridge(p)) => {
            peer = peer.via_bridge(&p);
            assert_eq!(peer.kind, crabitty_session_transport::PeerKind::Ssh);
            assert!(peer.bridge_addr.as_ref().is_none_or(|a| {
                a.len() <= preamble::ADDR_MAX && a.bytes().all(|b| b.is_ascii_graphic())
            }));
            rest = &rest[PREAMBLE_LEN..];
            let Some(first8) = rest.first_chunk::<8>() else {
                return;
            };
            match check_hello_header(first8, &l) {
                Ok(n) => n,
                Err(_) => return,
            }
        }
        Some(Prefix::Hello(n)) => n,
        _ => return,
    };
    let Some(frame) = rest.get(..FRAME_HEADER_LEN + len) else {
        return;
    };
    let mut d = Decoder::new(l);
    if d.push(frame).is_err() {
        return;
    }
    if let Ok(Some(Message::Control(h))) = d.next() {
        let s = ServerInfo::new(1, "host".into(), LimitSummary::default());
        if let HelloOutcome::Accept(info, ControlMsg::ServerHello { features, .. }) =
            negotiate(&h, &s, &peer)
        {
            assert_eq!(info.features, features);
            assert_eq!(info.features & !s.features, 0);
            assert!((MIN_MAX_FRAME..=MAX_MAX_FRAME).contains(&info.max_frame));
        }
    }
}

// ------------------------------------------------------------------ tests

#[cfg(all(test, unix))]
mod tests {
    //! Hostile-client and end-to-end tests over a Unix socket pair: the
    //! daemon side is [`spawn`] with a fake actor (an mpsc queue); the
    //! client side is a hand-driven encoder and decoder.

    use super::*;
    use crate::stream::StreamPane;
    use crate::stream::tests::{TestPane, apply, mirror};
    use crabitty_session_proto::intent::Intent;
    use crabitty_session_proto::msg::{
        BulkMsg, ClipboardKind, ConfirmPrompt, Notification, SnapshotMode, SubscribeMode,
    };
    use crabitty_session_proto::{FLAG_ZSTD, compress_body};
    use crabitty_session_transport::PeerKind;
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    const T: Duration = Duration::from_secs(5);

    struct Pipe {
        s: UnixStream,
        peer: PeerInfo,
    }

    impl Read for Pipe {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            // As the local transport reads and shuts its socket.
            crabitty_pty::read_stream(&self.s, b)
        }
    }

    impl Write for Pipe {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.s.write(b)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.s.flush()
        }
    }

    impl Transport for Pipe {
        fn split_writer(&self) -> std::io::Result<Box<dyn Write + Send>> {
            Ok(Box::new(self.s.try_clone()?))
        }
        fn shutdown(&self) {
            crabitty_pty::shut_stream(&self.s);
        }
        fn shutdown_handle(&self) -> ShutdownHandle {
            let c = self.s.try_clone().unwrap();
            ShutdownHandle::new(move || crabitty_pty::shut_stream(&c))
        }
        fn peer(&self) -> &PeerInfo {
            &self.peer
        }
    }

    fn local_peer() -> PeerInfo {
        PeerInfo {
            kind: PeerKind::Local,
            admin: true,
            pid: Some(4242),
            uid: Some(1000),
            bridge_addr: None,
            device: None,
            role_ceiling: Role::ReadWrite,
            scope: crabitty_session_transport::Scope::All,
            account: None,
            account_id: Some(crabitty_session_transport::AccountId::Uid(1000)),
            integrity: None,
        }
    }

    /// Reads from the test's end of a socket pair, waiting at most `left`:
    /// `None` when that ran out. The wait is a `poll` and no read time
    /// limit of the socket: on macOS a thread asleep in `read` can miss the
    /// end the other side made with `shutdown` (it then sleeps to its time
    /// limit; `crabitty_pty::read_stream`), and the system refuses to set
    /// a time limit once the other side has closed.
    fn read_within(
        mut s: &UnixStream,
        buf: &mut [u8],
        left: Duration,
    ) -> Option<std::io::Result<usize>> {
        use std::os::fd::AsFd as _;
        match crabitty_pty::stream_readable(s.as_fd(), Some(left)) {
            Ok(true) => Some(s.read(buf)),
            Ok(false) => None,
            Err(e) => Some(Err(e)),
        }
    }

    struct Client {
        s: UnixStream,
        enc: Encoder,
        dec: Decoder,
    }

    impl Client {
        fn send(&mut self, m: &Message) {
            let mut out = Vec::new();
            self.enc.encode(m, &mut out).unwrap();
            let _ = self.s.write_all(&out);
        }

        fn control(&mut self, c: ControlMsg) {
            self.send(&Message::Control(c));
        }

        /// The next message, `None` at end of file or after `t`.
        fn recv(&mut self, t: Duration) -> Option<Message> {
            let end = Instant::now() + t;
            let mut buf = [0u8; 65536];
            loop {
                if let Some(m) = self.dec.next().unwrap() {
                    return Some(m);
                }
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return None;
                }
                match read_within(&self.s, &mut buf, left) {
                    None | Some(Ok(0) | Err(_)) => return None,
                    Some(Ok(n)) => self.dec.push(&buf[..n]).unwrap(),
                }
            }
        }

        /// Skips messages until one matches.
        fn until(&mut self, mut f: impl FnMut(&Message) -> bool) -> Message {
            let end = Instant::now() + T;
            loop {
                let left = end.saturating_duration_since(Instant::now());
                let m = self.recv(left).expect("message before the deadline");
                if f(&m) {
                    return m;
                }
            }
        }

        /// Collects every message until end of file; panics on a timeout.
        fn rest(&mut self) -> Vec<Message> {
            let end = Instant::now() + T;
            let mut out = Vec::new();
            let mut buf = [0u8; 65536];
            loop {
                while let Ok(Some(m)) = self.dec.next() {
                    out.push(m);
                }
                let left = end.saturating_duration_since(Instant::now());
                assert!(!left.is_zero(), "connection still open: {out:?}");
                match read_within(&self.s, &mut buf, left) {
                    None => {}
                    Some(Ok(0)) => return out,
                    Some(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionReset => return out,
                    Some(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Some(Err(e)) => panic!("{e}"),
                    Some(Ok(n)) if self.dec.push(&buf[..n]).is_err() => return out,
                    Some(Ok(_)) => {}
                }
            }
        }
    }

    fn hello_msg(features: u64, max_frame: u32) -> Message {
        Message::Control(ControlMsg::ClientHello {
            magic: crabitty_brand::SESSION_PROTO_MAGIC,
            versions: [1, 1],
            app_version: "test".into(),
            client_kind: ClientKind::Test,
            features,
            conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: vec![6, 5, 4],
            max_frame,
            resume: false,
        })
    }

    fn hello_bytes(features: u64, max_frame: u32) -> Vec<u8> {
        let mut out = Vec::new();
        Encoder::new(DEFAULT_MAX_FRAME, false)
            .encode(&hello_msg(features, max_frame), &mut out)
            .unwrap();
        out
    }

    struct Rig {
        c: Client,
        h: ConnHandle,
        actor: mpsc::Receiver<ActorMsg>,
        logs: Arc<Mutex<Vec<String>>>,
        channels: Arc<Mutex<Vec<ChannelMsg>>>,
        registry: Connections,
    }

    fn server() -> ServerInfo {
        ServerInfo::new(77, "host".into(), LimitSummary::default())
    }

    /// A served connection before any byte was sent.
    fn rig_raw(f: impl FnOnce(&mut ConnConfig), peer: PeerInfo) -> Rig {
        let (a, b) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let logs = Arc::new(Mutex::new(Vec::new()));
        let channels = Arc::new(Mutex::new(Vec::new()));
        let registry = Connections::default();
        let mut cfg = ConnConfig::new(server(), Arc::new(tx), registry.clone());
        let l = logs.clone();
        cfg.log = Arc::new(move |s: &str| lock(&l).push(s.to_owned()));
        let ch = channels.clone();
        cfg.channels = Some(Arc::new(move |m| lock(&ch).push(m)));
        f(&mut cfg);
        let h = spawn(ConnId(1), Box::new(Pipe { s: a, peer }), cfg).unwrap();
        let mut dec = Decoder::new(Limits::default());
        dec.set_features(features::OFFERED);
        Rig {
            c: Client {
                s: b,
                enc: Encoder::new(DEFAULT_MAX_FRAME, false),
                dec,
            },
            h,
            actor: rx,
            logs,
            channels,
            registry,
        }
    }

    /// A connection after a successful hello with `features`.
    fn rig_with(features: u64, f: impl FnOnce(&mut ConnConfig)) -> Rig {
        let mut r = rig_raw(f, local_peer());
        r.c.send(&hello_msg(features, MAX_MAX_FRAME));
        let Some(Message::Control(ControlMsg::ServerHello {
            features: got,
            max_frame,
            ..
        })) = r.c.recv(T)
        else {
            panic!("no ServerHello")
        };
        assert_eq!(got, features & features::OFFERED);
        r.c.enc = Encoder::new(max_frame, got & features::ZSTD != 0);
        r.c.dec.set_max_frame(max_frame);
        match r.actor.recv_timeout(T).unwrap() {
            ActorMsg::Accepted(ConnId(1), _) => {}
            m => panic!("{m:?}"),
        }
        r
    }

    fn rig() -> Rig {
        rig_with(features::OFFERED, |_| {})
    }

    fn closed_with(r: &Rig) -> CloseReason {
        loop {
            match r.actor.recv_timeout(T).expect("ConnClosed") {
                ActorMsg::ConnClosed(_, reason) => return reason,
                _ => continue,
            }
        }
    }

    #[derive(Default)]
    struct Capture(Mutex<Vec<u8>>, AtomicUsize);
    impl InputSink for Capture {
        fn write(&self, bytes: Vec<u8>) {
            lock(&self.0).extend(bytes);
        }
        fn queued(&self) -> usize {
            self.1.load(Ordering::Acquire)
        }
    }

    fn routes(role: Role, pane: PaneId, sink: Arc<Capture>) -> Routes {
        let mut panes: BTreeMap<PaneId, Arc<dyn InputSink>> = BTreeMap::new();
        panes.insert(pane, sink);
        Routes {
            client: Some(ClientId(9)),
            role,
            panes,
        }
    }

    fn wait_for(mut f: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + T;
        while Instant::now() < end {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    // ------------------------------------------------------------ pure parts

    fn hello_ctl(versions: [u16; 2], saved: Vec<u32>, rev: u32, features: u64) -> ControlMsg {
        ControlMsg::ClientHello {
            magic: crabitty_brand::SESSION_PROTO_MAGIC,
            versions,
            app_version: "x".into(),
            client_kind: ClientKind::Gui,
            features,
            conformance_rev: rev,
            saved_state_versions: saved,
            max_frame: 64 << 10,
            resume: true,
        }
    }

    #[test]
    fn negotiation_rules() {
        let s = server();
        let p = local_peer();
        let rev = s.conformance_rev;
        let HelloOutcome::Accept(info, ControlMsg::ServerHello { max_frame, .. }) = negotiate(
            &hello_ctl([1, 2], vec![4, 6, 5], rev, features::ZSTD | 1 << 40),
            &s,
            &p,
        ) else {
            panic!()
        };
        assert_eq!(info.features, features::ZSTD, "the intersection");
        assert_eq!(
            (info.max_frame, max_frame),
            (64 << 10, 64 << 10),
            "the minimum"
        );
        assert_eq!(info.saved_state_version, 6, "the newest both know");
        assert!(info.resume && !info.screens_only);
        // Older readers get a down-converted layout.
        let HelloOutcome::Accept(info, _) =
            negotiate(&hello_ctl([1, 1], vec![5, 3], rev, 0), &s, &p)
        else {
            panic!()
        };
        assert_eq!(info.saved_state_version, 5);
        assert!(matches!(
            negotiate(&hello_ctl([1, 1], vec![3, 7], rev, 0), &s, &p),
            HelloOutcome::Refuse(ControlMsg::Refused {
                reason: RefuseReason::SavedState,
                ..
            })
        ));
        for v in [[2, 3], [0, 0]] {
            assert!(matches!(
                negotiate(&hello_ctl(v, vec![6], rev, 0), &s, &p),
                HelloOutcome::Refuse(ControlMsg::Refused {
                    reason: RefuseReason::Version,
                    daemon_versions: [1, 1],
                    ..
                })
            ));
        }
        // Another engine revision: screens only, and only with SCREEN_MODE.
        assert!(matches!(
            negotiate(&hello_ctl([1, 1], vec![6], rev + 1, 0), &s, &p),
            HelloOutcome::Refuse(_)
        ));
        let HelloOutcome::Accept(info, _) = negotiate(
            &hello_ctl([1, 1], vec![6], rev + 1, features::SCREEN_MODE),
            &s,
            &p,
        ) else {
            panic!()
        };
        assert!(info.screens_only);
        // Not a hello, a wrong magic, a frame cap out of range: closed.
        assert!(matches!(
            negotiate(&ControlMsg::Done, &s, &p),
            HelloOutcome::Close(_)
        ));
        let mut h = hello_ctl([1, 1], vec![6], rev, 0);
        if let ControlMsg::ClientHello { magic, .. } = &mut h {
            magic[0] ^= 1;
        }
        assert!(matches!(negotiate(&h, &s, &p), HelloOutcome::Close(_)));
        let mut h = hello_ctl([1, 1], vec![6], rev, 0);
        if let ControlMsg::ClientHello { max_frame, .. } = &mut h {
            *max_frame = 1000;
        }
        assert!(matches!(negotiate(&h, &s, &p), HelloOutcome::Close(_)));
        // The peer's admin flag and role ceiling are reported.
        let ro = PeerInfo {
            admin: false,
            role_ceiling: Role::ReadOnly,
            ..local_peer()
        };
        let HelloOutcome::Accept(
            _,
            ControlMsg::ServerHello {
                admin,
                role_ceiling,
                ..
            },
        ) = negotiate(&hello_ctl([1, 1], vec![6], rev, 0), &s, &ro)
        else {
            panic!()
        };
        assert_eq!((admin, role_ceiling), (false, Role::ReadOnly));
    }

    #[test]
    fn the_first_frame_must_be_a_whole_small_hello() {
        let l = Limits::default();
        let ok = hello_bytes(0, MAX_MAX_FRAME);
        let first8: [u8; 8] = ok[..8].try_into().unwrap();
        assert_eq!(check_hello_header(&first8, &l), Ok(ok.len() - 8));
        let header = |len: u32, lane, kind, flags| {
            FrameHeader {
                len,
                lane,
                kind,
                flags,
            }
            .to_bytes()
        };
        let k = hello_kind();
        assert!(check_hello_header(&header(5000, Lane::Control, k, 0), &l).is_err());
        assert!(check_hello_header(&header(10, Lane::Input, k, 0), &l).is_err());
        assert!(check_hello_header(&header(10, Lane::Control, k + 1, 0), &l).is_err());
        assert!(check_hello_header(&header(10, Lane::Control, k, 1), &l).is_err());
        assert!(check_hello_header(&header(10, Lane::Control, k, FLAG_ZSTD), &l).is_err());
        assert!(check_hello_header(&[0xff; 8], &l).is_err());
        // A preamble.
        let p = preamble::encode(Some("203.0.113.5 50000 192.0.2.1 22"));
        assert_eq!(classify_prefix(&p[..8], &l), None, "needs 64 bytes");
        assert_eq!(
            classify_prefix(&p, &l),
            Some(Prefix::Bridge(preamble::Preamble {
                addr: "203.0.113.5".into()
            }))
        );
        let mut bad = p;
        bad[63] = 1;
        assert_eq!(classify_prefix(&bad, &l), Some(Prefix::BadPreamble));
        assert_eq!(classify_prefix(&ok, &l), Some(Prefix::Hello(ok.len() - 8)));
    }

    #[test]
    fn only_client_kinds_are_accepted() {
        for m in [
            ControlMsg::Done,
            ControlMsg::SessionList { sessions: vec![] },
            ControlMsg::Notify {
                delivery: notification(),
            },
            ControlMsg::HookReply { reply: None },
        ] {
            assert!(!client_may_send(&Message::Control(m)));
        }
        assert!(client_may_send(&Message::Control(ControlMsg::Detach)));
        assert!(client_may_send(&Message::Control(ControlMsg::Ack {
            pane: PaneId(1),
            instance: Instance(1),
            seq: 0
        })));
        assert!(!client_may_send(&Message::Stream(StreamMsg::PaneGone {
            pane: PaneId(1),
            reason: GoneReason::Closed
        })));
        assert!(!client_may_send(&Message::Bulk(BulkMsg::BlobChunk {
            hash: [0; 32],
            offset: 0,
            total: 0,
            bytes: vec![]
        })));
        assert!(!client_may_send(&Message::Plugin(
            WirePluginMsg::ChannelOpened { chan: 1 }
        )));
    }

    #[test]
    fn the_fuzz_body_takes_every_prefix() {
        let mut ok = preamble::encode(Some("198.51.100.7 1 2 3")).to_vec();
        ok.extend(hello_bytes(features::OFFERED, MAX_MAX_FRAME));
        fuzz_bridge_preamble(&ok);
        fuzz_bridge_preamble(&hello_bytes(0, MIN_MAX_FRAME));
        for n in 0..ok.len() {
            fuzz_bridge_preamble(&ok[..n]);
        }
        let mut flipped = ok.clone();
        for i in 0..flipped.len() {
            flipped[i] ^= 0x5a;
            fuzz_bridge_preamble(&flipped);
            flipped[i] ^= 0x5a;
        }
    }

    fn notification() -> Notification {
        Notification {
            event_id: "e".into(),
            title: "t".into(),
            body: "b".into(),
            urgency: 1,
            session: None,
            pane: None,
            plugin: None,
        }
    }

    // ------------------------------------------------------------ hello

    #[test]
    fn hello_sets_the_negotiated_features_on_the_decoder() {
        // IMAGES negotiated: a BlobRequest is decoded (answered NotFound).
        let mut r = rig_with(features::IMAGES, |_| {});
        r.c.control(ControlMsg::BlobRequest { hash: [3; 32] });
        let m = r.c.recv(T).unwrap();
        assert!(
            matches!(
                m,
                Message::Control(ControlMsg::Error {
                    code: ErrorCode::NotFound,
                    ..
                })
            ),
            "{m:?}"
        );
        // ZSTD not negotiated: a compressed frame closes the connection.
        let body = compress_body(&[0u8; 16]);
        let ping = kind_of(&Message::Control(ControlMsg::Ping { nonce: 0 })).1;
        let mut frame = FrameHeader {
            len: body.len() as u32,
            lane: Lane::Control,
            kind: ping,
            flags: FLAG_ZSTD,
        }
        .to_bytes()
        .to_vec();
        frame.extend(body);
        r.c.s.write_all(&frame).unwrap();
        let rest = r.c.rest();
        assert!(
            rest.iter().any(|m| matches!(
                m,
                Message::Control(ControlMsg::Error {
                    code: ErrorCode::Protocol,
                    ..
                })
            )),
            "{rest:?}"
        );
        assert!(matches!(closed_with(&r), CloseReason::Protocol(_)));
        assert!(r.registry.get(ConnId(1)).is_none());
        // Logged once, with the peer.
        assert!(
            lock(&r.logs)
                .iter()
                .any(|l| l.contains("protocol violation") && l.contains("pid Some(4242)"))
        );
    }

    #[test]
    fn a_feature_message_without_the_feature_closes() {
        let mut r = rig_with(features::ZSTD, |_| {});
        // The client's own encoder does not check features.
        r.c.control(ControlMsg::BlobRequest { hash: [3; 32] });
        let rest = r.c.rest();
        assert!(rest.iter().any(|m| matches!(
            m,
            Message::Control(ControlMsg::Error {
                code: ErrorCode::Protocol,
                ..
            })
        )));
    }

    /// The which-pane question is behind the window hand-over bit or its
    /// own bit: on a connection with neither the decoder refuses it as it
    /// refuses every gated kind and the actor never sees it; with one of
    /// them the actor gets the question.
    #[test]
    fn the_which_pane_question_needs_its_feature_bit() {
        let mut r = rig_with(
            features::OFFERED & !(features::PROMOTE | features::WHERE_AM_I),
            |_| {},
        );
        r.c.control(ControlMsg::WhereAmI);
        let rest = r.c.rest();
        assert!(
            rest.iter().any(|m| matches!(
                m,
                Message::Control(ControlMsg::Error {
                    code: ErrorCode::Protocol,
                    ..
                })
            )),
            "{rest:?}"
        );
        assert!(
            !rest.iter().any(|m| matches!(
                m,
                Message::Control(ControlMsg::Here { .. } | ControlMsg::Nowhere)
            )),
            "{rest:?}"
        );
        assert!(
            r.actor
                .try_iter()
                .all(|m| !matches!(m, ActorMsg::Control(..))),
            "the question reached the actor"
        );
        // A bit is offered where the asker's ancestry can be read.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut r = rig_with(features::OFFERED & !features::PROMOTE, |_| {});
            r.c.control(ControlMsg::WhereAmI);
            loop {
                match r.actor.recv_timeout(T).expect("the question") {
                    ActorMsg::Control(_, ControlMsg::WhereAmI) => break,
                    ActorMsg::Control(_, m) => panic!("{m:?}"),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn compressed_input_flows_when_zstd_was_negotiated() {
        let r = rig();
        let mut c = r.c;
        let sink = Arc::new(Capture::default());
        r.h.set_routes(routes(Role::ReadWrite, PaneId(1), sink.clone()));
        let bytes = vec![b'a'; 32 << 10];
        c.send(&Message::Input(InputMsg::Input {
            pane: PaneId(1),
            input_seq: 1,
            bytes: bytes.clone(),
        }));
        assert!(wait_for(|| lock(&sink.0).len() == bytes.len()));
    }

    #[test]
    fn the_daemon_frames_within_the_negotiated_max_frame() {
        let mut r = rig_raw(|_| {}, local_peer());
        r.c.send(&hello_msg(
            features::OFFERED & !features::ZSTD,
            MIN_MAX_FRAME,
        ));
        let Some(Message::Control(ControlMsg::ServerHello { max_frame, .. })) = r.c.recv(T) else {
            panic!()
        };
        assert_eq!(max_frame, MIN_MAX_FRAME);
        // The client's decoder refuses any frame over 64 KiB from now on.
        r.c.dec.set_max_frame(max_frame);
        let data = vec![b'z'; 900 << 10];
        assert!(r.h.send(Message::Control(ControlMsg::ClipboardWrite {
            pane: PaneId(1),
            kind: ClipboardKind::Clipboard,
            data: data.clone(),
        })));
        let m =
            r.c.until(|m| matches!(m, Message::Control(ControlMsg::ClipboardWrite { .. })));
        let Message::Control(ControlMsg::ClipboardWrite { data: got, .. }) = m else {
            panic!()
        };
        assert_eq!(got, data);
    }

    #[test]
    fn a_bridge_preamble_makes_the_peer_ssh() {
        let mut r = rig_raw(|_| {}, local_peer());
        let mut bytes = preamble::encode(Some("203.0.113.5 50000 192.0.2.1 22")).to_vec();
        bytes.extend(hello_bytes(features::OFFERED, MAX_MAX_FRAME));
        r.c.s.write_all(&bytes).unwrap();
        assert!(matches!(
            r.c.recv(T),
            Some(Message::Control(ControlMsg::ServerHello { .. }))
        ));
        let ActorMsg::Accepted(_, peer) = r.actor.recv_timeout(T).unwrap() else {
            panic!()
        };
        assert_eq!(peer.kind, PeerKind::Ssh);
        assert_eq!(peer.bridge_addr.as_deref(), Some("203.0.113.5"));
        assert_eq!(
            (peer.pid, peer.uid, peer.admin),
            (Some(4242), Some(1000), true)
        );
        assert_eq!(r.h.peer(), peer);
    }

    /// Supporter-services 6.6 (the LISTEN security finding, defended here
    /// too): a TLS or broker peer, or a peer from another account, that
    /// sends the SSH bridge preamble is closed before its hello and never
    /// becomes an SSH peer.
    #[test]
    fn a_bridge_preamble_from_a_network_peer_is_refused() {
        for kind in [PeerKind::Tls, PeerKind::Broker, PeerKind::Shared] {
            let peer = PeerInfo {
                kind,
                admin: false,
                pid: None,
                uid: None,
                bridge_addr: (kind == PeerKind::Tls).then(|| "100.64.0.9:5000".to_owned()),
                device: None,
                role_ceiling: Role::ReadOnly,
                scope: crabitty_session_transport::Scope::All,
                account: None,
                account_id: None,
                integrity: None,
            };
            let mut r = rig_raw(|_| {}, peer.clone());
            let mut bytes = preamble::encode(Some("203.0.113.5 50000 192.0.2.1 22")).to_vec();
            bytes.extend(hello_bytes(features::OFFERED, MAX_MAX_FRAME));
            r.c.s.write_all(&bytes).unwrap();
            let rest = r.c.rest();
            assert!(
                !rest
                    .iter()
                    .any(|m| matches!(m, Message::Control(ControlMsg::ServerHello { .. }))),
                "{kind:?}: {rest:?}"
            );
            // Nothing reached the actor: no `Accepted` for an SSH peer.
            assert!(
                r.actor.recv_timeout(Duration::from_millis(200)).is_err(),
                "{kind:?}"
            );
            assert_eq!(r.h.peer(), peer, "{kind:?}: the peer is unchanged");
        }
    }

    #[test]
    fn a_malformed_preamble_closes_without_a_reply() {
        for mutate in [9usize, 10, 63] {
            let mut r = rig_raw(|_| {}, local_peer());
            let mut p = preamble::encode(Some("203.0.113.5")).to_vec();
            p[mutate] = 0xee;
            p.extend(hello_bytes(features::OFFERED, MAX_MAX_FRAME));
            r.c.s.write_all(&p).unwrap();
            let rest = r.c.rest();
            assert!(
                !rest
                    .iter()
                    .any(|m| matches!(m, Message::Control(ControlMsg::ServerHello { .. }))),
                "{rest:?}"
            );
            assert!(r.actor.recv_timeout(Duration::from_millis(200)).is_err());
            assert_eq!(r.h.peer().kind, PeerKind::Local);
        }
    }

    #[test]
    fn no_hello_in_time_closes() {
        let fast = |c: &mut ConnConfig| {
            c.timeouts.hello = Duration::from_millis(200);
        };
        // Nothing at all.
        let mut r = rig_raw(fast, local_peer());
        let t0 = Instant::now();
        assert!(r.c.rest().is_empty());
        assert!(t0.elapsed() < Duration::from_secs(3));
        // Half a preamble, then a stall (slowloris).
        let mut r = rig_raw(fast, local_peer());
        r.c.s.write_all(&preamble::encode(None)[..20]).unwrap();
        assert!(r.c.rest().is_empty());
        // The preamble and part of a hello.
        let mut r = rig_raw(fast, local_peer());
        let mut b = preamble::encode(None).to_vec();
        b.extend(&hello_bytes(0, MAX_MAX_FRAME)[..12]);
        r.c.s.write_all(&b).unwrap();
        assert!(r.c.rest().is_empty());
        assert!(r.actor.try_recv().is_err(), "the actor never heard of it");
        assert!(wait_for(|| r.registry.is_empty()));
    }

    #[test]
    fn anything_but_a_hello_first_closes() {
        // Another kind first.
        let mut r = rig_raw(|_| {}, local_peer());
        r.c.control(ControlMsg::Ping { nonce: 1 });
        assert!(r.c.rest().iter().all(|m| !matches!(
            m,
            Message::Control(ControlMsg::Pong { .. } | ControlMsg::ServerHello { .. })
        )));
        // A hello header over 4 KiB.
        let mut r = rig_raw(|_| {}, local_peer());
        let h = FrameHeader {
            len: 5000,
            lane: Lane::Control,
            kind: hello_kind(),
            flags: 0,
        };
        // The daemon refuses on the header alone and may close before the
        // body is written: a failed body write is part of the outcome.
        r.c.s.write_all(&h.to_bytes()).unwrap();
        let _ = r.c.s.write_all(&[0u8; 5000]);
        assert!(
            r.c.rest()
                .iter()
                .all(|m| !matches!(m, Message::Control(ControlMsg::ServerHello { .. })))
        );
        // A wrong magic.
        let mut r = rig_raw(|_| {}, local_peer());
        // (Patched in the frame: the client's encoder refuses the field.)
        let mut b = hello_bytes(0, MAX_MAX_FRAME);
        b[8..16].copy_from_slice(b"NOTMAGIC");
        r.c.s.write_all(&b).unwrap();
        assert!(r.c.rest().is_empty());
        // A version this daemon does not speak: Refused, then closed.
        let mut r = rig_raw(|_| {}, local_peer());
        let mut m = hello_msg(0, MAX_MAX_FRAME);
        if let Message::Control(ControlMsg::ClientHello { versions, .. }) = &mut m {
            *versions = [2, 2];
        }
        r.c.send(&m);
        let rest = r.c.rest();
        assert!(matches!(
            rest.as_slice(),
            [Message::Control(ControlMsg::Refused {
                reason: RefuseReason::Version,
                ..
            })]
        ));
        assert!(r.actor.try_recv().is_err());
    }

    #[test]
    fn pending_connections_are_capped() {
        let slots = PendingSlots::new(1);
        let s2 = slots.clone();
        let first = rig_raw(move |c| c.pending = Some(s2), local_peer());
        assert_eq!(slots.used(), 1);
        // The second is refused at once with a reason.
        let (a, b) = UnixStream::pair().unwrap();
        // Set before the refusal closes the other end: macOS refuses a
        // socket option with `EINVAL` once the peer has closed.
        b.set_read_timeout(Some(T)).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut cfg = ConnConfig::new(server(), Arc::new(tx), Connections::default());
        cfg.pending = Some(slots.clone());
        assert!(
            spawn(
                ConnId(2),
                Box::new(Pipe {
                    s: a,
                    peer: local_peer()
                }),
                cfg
            )
            .is_err()
        );
        let mut buf = Vec::new();
        crabitty_pty::StreamReader(&b)
            .read_to_end(&mut buf)
            .unwrap();
        let mut d = Decoder::new(Limits::default());
        d.push(&buf).unwrap();
        assert!(matches!(
            d.next().unwrap(),
            Some(Message::Control(ControlMsg::Refused {
                reason: RefuseReason::Limit,
                ..
            }))
        ));
        // The first finishes its hello: its slot frees.
        let mut first = first;
        first.c.send(&hello_msg(0, MAX_MAX_FRAME));
        assert!(first.c.recv(T).is_some());
        assert!(wait_for(|| slots.used() == 0));
    }

    // ------------------------------------------------------------ keepalive and close

    #[test]
    fn ping_pong_keepalive_and_idle_timeout() {
        let mut r = rig_with(0, |c| {
            c.timeouts.ping = Duration::from_millis(100);
            c.timeouts.idle = Duration::from_millis(600);
        });
        r.c.control(ControlMsg::Ping { nonce: 9 });
        assert!(matches!(
            r.c.recv(T),
            Some(Message::Control(ControlMsg::Pong { nonce: 9 }))
        ));
        // Silence: the daemon pings, then closes for idleness.
        let rest = r.c.rest();
        assert!(
            rest.iter()
                .any(|m| matches!(m, Message::Control(ControlMsg::Ping { .. })))
        );
        assert_eq!(closed_with(&r), CloseReason::Timeout);
    }

    #[test]
    fn the_actor_closes_with_bye_and_the_shutdown_handle() {
        let mut r = rig();
        r.h.close(Some(ByeReason::Detach));
        let rest = r.c.rest();
        assert!(matches!(
            rest.last(),
            Some(Message::Control(ControlMsg::Bye {
                reason: ByeReason::Detach
            }))
        ));
        assert_eq!(closed_with(&r), CloseReason::Closed);
        assert!(
            r.actor.recv_timeout(Duration::from_millis(200)).is_err(),
            "once"
        );
        assert!(r.registry.is_empty());
        // From another thread, while the reader is blocked in read.
        let mut r = rig();
        let h = r.h.clone();
        std::thread::spawn(move || h.shutdown()).join().unwrap();
        assert!(r.c.rest().is_empty());
        assert_eq!(closed_with(&r), CloseReason::Closed);
        assert!(!r.h.send(Message::Control(ControlMsg::Done)));
    }

    /// The daemon's stop: an answer and `Bye` the actor queued just before
    /// it closed the connection are written before the stop shuts it (the
    /// answer to `kill-server` was lost when the stop came first).
    #[test]
    fn the_stop_writes_what_the_actor_queued_before_it_shuts_a_connection() {
        for round in 0..50 {
            let Rig {
                mut c,
                h,
                registry,
                actor: _actor,
                ..
            } = rig();
            assert!(h.send(Message::Control(ControlMsg::Done)));
            h.close(Some(ByeReason::ServerExit));
            // The actor lets go of the connection at its stop.
            drop(h);
            assert!(registry.close_all(Instant::now() + T), "round {round}");
            let rest = c.rest();
            assert!(
                matches!(
                    rest.as_slice(),
                    [
                        Message::Control(ControlMsg::Done),
                        Message::Control(ControlMsg::Bye {
                            reason: ByeReason::ServerExit
                        })
                    ]
                ),
                "round {round}: {rest:?}"
            );
        }
    }

    /// A peer that does not read holds the stop no longer than
    /// [`CLOSE_FLUSH_WAIT`]: then it is shut down all the same.
    #[test]
    fn a_peer_that_does_not_read_holds_the_stop_only_briefly() {
        let Rig {
            h,
            registry,
            c,
            actor: _actor,
            ..
        } = rig();
        // Far more than a socket buffer holds (and nothing compression
        // shrinks): the scheduler's write blocks.
        let mut x: u32 = 1;
        for _ in 0..2000 {
            let message = (0..1000)
                .map(|_| {
                    x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    char::from(b'a' + ((x >> 16) % 26) as u8)
                })
                .collect();
            h.send(Message::Control(ControlMsg::Error {
                code: ErrorCode::Invalid,
                message,
                about: ErrorAbout::Request,
            }));
        }
        h.close(Some(ByeReason::ServerExit));
        drop(h);
        let t0 = Instant::now();
        assert!(registry.close_all(t0 + T));
        let took = t0.elapsed();
        assert!(
            took >= CLOSE_FLUSH_WAIT && took < CLOSE_FLUSH_WAIT + Duration::from_secs(2),
            "{took:?}"
        );
        drop(c);
    }

    /// A transport whose reads wait while its gate is shut, and whose
    /// writer counts failed writes: forces the reader to leave bytes unread
    /// while the scheduler's write fails.
    struct Gated {
        s: UnixStream,
        peer: PeerInfo,
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        write_errors: Arc<AtomicUsize>,
    }

    impl Read for Gated {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            let (open, cv) = &*self.gate;
            let mut g = lock(open);
            while !*g {
                g = cv.wait(g).unwrap_or_else(PoisonError::into_inner);
            }
            drop(g);
            crabitty_pty::read_stream(&self.s, b)
        }
    }

    impl Write for Gated {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.s.write(b)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.s.flush()
        }
    }

    struct CountingWriter(UnixStream, Arc<AtomicUsize>);

    impl Write for CountingWriter {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.write(b).inspect_err(|_| {
                self.1.fetch_add(1, Ordering::AcqRel);
            })
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }

    impl Transport for Gated {
        fn split_writer(&self) -> std::io::Result<Box<dyn Write + Send>> {
            Ok(Box::new(CountingWriter(
                self.s.try_clone()?,
                self.write_errors.clone(),
            )))
        }
        fn shutdown(&self) {
            crabitty_pty::shut_stream(&self.s);
        }
        fn shutdown_handle(&self) -> ShutdownHandle {
            let c = self.s.try_clone().unwrap();
            ShutdownHandle::new(move || crabitty_pty::shut_stream(&c))
        }
        fn peer(&self) -> &PeerInfo {
            &self.peer
        }
    }

    /// A client that writes `Detach` and closes at once: when the daemon
    /// writes to it before reading the `Detach` (the write fails: the client
    /// is gone), the `Detach` still reaches the actor, before the close.
    /// Without it the client's slot would wait for a resume that never
    /// comes and no `client.detached` would be raised.
    #[test]
    fn a_detach_sent_just_before_the_close_survives_a_failed_write() {
        let (a, b) = UnixStream::pair().unwrap();
        let (tx, actor) = mpsc::channel();
        let cfg = ConnConfig::new(server(), Arc::new(tx), Connections::default());
        let gate = Arc::new((Mutex::new(true), std::sync::Condvar::new()));
        let write_errors = Arc::new(AtomicUsize::new(0));
        let h = spawn(
            ConnId(1),
            Box::new(Gated {
                s: a,
                peer: local_peer(),
                gate: gate.clone(),
                write_errors: write_errors.clone(),
            }),
            cfg,
        )
        .unwrap();
        let mut dec = Decoder::new(Limits::default());
        dec.set_features(features::OFFERED);
        let mut c = Client {
            s: b,
            enc: Encoder::new(DEFAULT_MAX_FRAME, false),
            dec,
        };
        c.send(&hello_msg(0, MAX_MAX_FRAME));
        assert!(matches!(
            c.recv(T),
            Some(Message::Control(ControlMsg::ServerHello { .. }))
        ));
        assert!(matches!(
            actor.recv_timeout(T),
            Ok(ActorMsg::Accepted(ConnId(1), _))
        ));
        // Shut the gate, then let the reader pass through one read (a
        // ping): its next read waits at the gate.
        *lock(&gate.0) = false;
        c.control(ControlMsg::Ping { nonce: 1 });
        assert!(matches!(
            c.recv(T),
            Some(Message::Control(ControlMsg::Pong { nonce: 1 }))
        ));
        // The client: `Detach`, then gone, in one go.
        // Closed, not shut down: after `shutdown` alone a write to the
        // other end still succeeds on macOS, while a closed client is gone
        // on every system.
        c.control(ControlMsg::Detach);
        drop(c);
        // The daemon writes to it before reading: the write fails.
        assert!(h.send(Message::Control(ControlMsg::Done)));
        assert!(
            wait_for(|| write_errors.load(Ordering::Acquire) > 0),
            "the daemon's write did not fail"
        );
        // Give a scheduler that shuts at once the time to do it, then let
        // the reader read.
        std::thread::sleep(Duration::from_millis(100));
        *lock(&gate.0) = true;
        gate.1.notify_all();
        let mut seen = Vec::new();
        loop {
            match actor.recv_timeout(T).expect("ConnClosed") {
                ActorMsg::ConnClosed(_, why) => {
                    seen.push(format!("closed {why:?}"));
                    break;
                }
                ActorMsg::Control(_, m) => seen.push(format!("{m:?}")),
                m => seen.push(format!("{m:?}")),
            }
        }
        assert_eq!(seen.first().map(String::as_str), Some("Detach"), "{seen:?}");
    }

    /// If broken, a client that detached and closed while the daemon's
    /// reader ran late (a busy machine) is taken for a lost one: its slot
    /// waits two minutes for a resume and no `client.detached` is raised.
    /// The reader is held at its gate for longer than
    /// [`WRITE_FAILED_DRAIN`] after the daemon's write failed; the `Detach`
    /// must still reach the actor first.
    #[test]
    fn a_detach_survives_a_reader_that_runs_late_after_a_failed_write() {
        let (a, b) = UnixStream::pair().unwrap();
        let (tx, actor) = mpsc::channel();
        let cfg = ConnConfig::new(server(), Arc::new(tx), Connections::default());
        let gate = Arc::new((Mutex::new(true), std::sync::Condvar::new()));
        let write_errors = Arc::new(AtomicUsize::new(0));
        let h = spawn(
            ConnId(1),
            Box::new(Gated {
                s: a,
                peer: local_peer(),
                gate: gate.clone(),
                write_errors: write_errors.clone(),
            }),
            cfg,
        )
        .unwrap();
        let mut dec = Decoder::new(Limits::default());
        dec.set_features(features::OFFERED);
        let mut c = Client {
            s: b,
            enc: Encoder::new(DEFAULT_MAX_FRAME, false),
            dec,
        };
        c.send(&hello_msg(0, MAX_MAX_FRAME));
        assert!(matches!(
            c.recv(T),
            Some(Message::Control(ControlMsg::ServerHello { .. }))
        ));
        assert!(matches!(
            actor.recv_timeout(T),
            Ok(ActorMsg::Accepted(ConnId(1), _))
        ));
        // The reader passes one read (a ping), then waits at the gate.
        *lock(&gate.0) = false;
        c.control(ControlMsg::Ping { nonce: 1 });
        assert!(matches!(
            c.recv(T),
            Some(Message::Control(ControlMsg::Pong { nonce: 1 }))
        ));
        // `Detach`, then gone (closed: see the test above).
        c.control(ControlMsg::Detach);
        drop(c);
        assert!(h.send(Message::Control(ControlMsg::Done)));
        assert!(
            wait_for(|| write_errors.load(Ordering::Acquire) > 0),
            "the daemon's write did not fail"
        );
        // The write failed by now: the reader stays held past the least
        // wait after it, so a scheduler that ends the transport after that
        // least wait has done so before the reader reads.
        std::thread::sleep(WRITE_FAILED_DRAIN + Duration::from_millis(500));
        *lock(&gate.0) = true;
        gate.1.notify_all();
        let mut seen = Vec::new();
        loop {
            match actor.recv_timeout(T).expect("ConnClosed") {
                ActorMsg::ConnClosed(_, why) => {
                    seen.push(format!("closed {why:?}"));
                    break;
                }
                ActorMsg::Control(_, m) => seen.push(format!("{m:?}")),
                m => seen.push(format!("{m:?}")),
            }
        }
        assert_eq!(seen.first().map(String::as_str), Some("Detach"), "{seen:?}");
    }

    #[test]
    fn a_client_bye_ends_the_connection() {
        let mut r = rig();
        r.c.control(ControlMsg::Bye {
            reason: ByeReason::Detach,
        });
        assert!(r.c.rest().is_empty());
        assert_eq!(closed_with(&r), CloseReason::Bye(ByeReason::Detach));
    }

    #[test]
    fn server_only_kinds_and_other_lanes_close() {
        let msgs = [
            Message::Control(ControlMsg::Done),
            Message::Control(ControlMsg::Notify {
                delivery: notification(),
            }),
            Message::Stream(StreamMsg::PaneGone {
                pane: PaneId(1),
                reason: GoneReason::Closed,
            }),
            Message::Bulk(BulkMsg::HistoryPage {
                pane: PaneId(1),
                epoch: 0,
                first_row: 0,
                stale: false,
                container: vec![],
            }),
            hello_msg(0, MAX_MAX_FRAME),
        ];
        for m in msgs {
            let mut r = rig();
            r.c.send(&m);
            let rest = r.c.rest();
            assert!(
                rest.iter().any(|x| matches!(
                    x,
                    Message::Control(ControlMsg::Error {
                        code: ErrorCode::Protocol,
                        ..
                    })
                )),
                "{m:?}: {rest:?}"
            );
            assert!(matches!(closed_with(&r), CloseReason::Protocol(_)));
        }
    }

    #[test]
    fn garbage_after_the_hello_closes() {
        let mut r = rig();
        r.c.s.write_all(&[0xff; 64]).unwrap();
        r.c.rest();
        assert!(matches!(closed_with(&r), CloseReason::Protocol(_)));
        // A frame over the negotiated max_frame.
        let mut r = rig_with(0, |_| {});
        let h = FrameHeader {
            len: MAX_MAX_FRAME + 1,
            lane: Lane::Input,
            kind: 1,
            flags: 0,
        };
        r.c.s.write_all(&h.to_bytes()).unwrap();
        r.c.rest();
        assert!(matches!(closed_with(&r), CloseReason::Protocol(_)));
    }

    // ------------------------------------------------------------ input

    #[test]
    fn read_only_input_is_refused_at_the_reader() {
        let r = rig();
        let mut c = r.c;
        let sink = Arc::new(Capture::default());
        r.h.set_routes(routes(Role::ReadOnly, PaneId(1), sink.clone()));
        let input = |pane, seq| {
            Message::Input(InputMsg::Input {
                pane: PaneId(pane),
                input_seq: seq,
                bytes: b"rm -rf ~\r".to_vec(),
            })
        };
        for i in 0..3 {
            c.send(&input(1, i));
        }
        assert!(wait_for(|| r.h.stats().input_read_only == 3));
        assert!(lock(&sink.0).is_empty());
        assert_eq!(
            lock(&r.logs)
                .iter()
                .filter(|l| l.contains("read-only"))
                .count(),
            1,
            "logged once a minute"
        );
        // Unrouted panes are dropped too.
        r.h.set_routes(routes(Role::ReadWrite, PaneId(1), sink.clone()));
        c.send(&input(2, 4));
        assert!(wait_for(|| r.h.stats().input_unrouted == 1));
        c.send(&input(1, 5));
        assert!(wait_for(|| lock(&sink.0).as_slice() == b"rm -rf ~\r"));
        assert_eq!(lock(&r.h.0.input_acks).get(&PaneId(1)), Some(&5));
        // No input reached the actor.
        while let Ok(m) = r.actor.try_recv() {
            assert!(!matches!(m, ActorMsg::Control(..)), "{m:?}");
        }
    }

    #[test]
    fn input_waits_for_the_pane_writer() {
        let r = rig();
        let mut c = r.c;
        let sink = Arc::new(Capture::default());
        sink.1.store(INPUT_QUEUE_MAX + 1, Ordering::Release);
        r.h.set_routes(routes(Role::ReadWrite, PaneId(1), sink.clone()));
        c.send(&Message::Input(InputMsg::Input {
            pane: PaneId(1),
            input_seq: 1,
            bytes: b"x".to_vec(),
        }));
        // Meanwhile nothing else is read either (back-pressure).
        c.control(ControlMsg::Ping { nonce: 1 });
        std::thread::sleep(Duration::from_millis(100));
        assert!(lock(&sink.0).is_empty());
        assert!(c.recv(Duration::from_millis(50)).is_none());
        sink.1.store(0, Ordering::Release);
        assert!(wait_for(|| lock(&sink.0).as_slice() == b"x"));
        assert!(matches!(
            c.recv(T),
            Some(Message::Control(ControlMsg::Pong { nonce: 1 }))
        ));
    }

    /// Supporter-services 4.4 and 23.2: input that was waiting for its pane
    /// writer when the route went (a detach, a revocation) is dropped, never
    /// written through the route it was decoded under.
    #[test]
    fn input_waiting_when_the_route_goes_is_dropped() {
        let r = rig();
        let mut c = r.c;
        let sink = Arc::new(Capture::default());
        sink.1.store(INPUT_QUEUE_MAX + 1, Ordering::Release);
        r.h.set_routes(routes(Role::ReadWrite, PaneId(1), sink.clone()));
        c.send(&Message::Input(InputMsg::Input {
            pane: PaneId(1),
            input_seq: 1,
            bytes: b"after revoke".to_vec(),
        }));
        // The reader holds the input (the queue is full) while the actor
        // clears the route, then the queue drains.
        std::thread::sleep(Duration::from_millis(100));
        r.h.set_routes(Routes::detached());
        sink.1.store(0, Ordering::Release);
        assert!(wait_for(|| r.h.stats().input_unrouted == 1));
        assert!(lock(&sink.0).is_empty());
        assert_eq!(r.h.stats().input_bytes, 0);
    }

    // ------------------------------------------------------------ rates

    #[test]
    fn intents_over_50_a_second_are_answered_limited() {
        // A held clock: the burst is judged without the bucket refilling.
        let t0 = Instant::now();
        let mut r = rig_with(features::OFFERED, |c| c.rate_clock = Arc::new(move || t0));
        for id in 0..60 {
            r.c.control(ControlMsg::Intent {
                id,
                rev: 0,
                intent: Intent::ToggleTraySeen,
            });
        }
        let mut limited = 0;
        while limited < 10 {
            match r.c.recv(T) {
                Some(Message::Control(ControlMsg::IntentResult {
                    outcome: IntentOutcome::Limited,
                    ..
                })) => limited += 1,
                m => panic!("{m:?}"),
            }
        }
        // The last answer is for the last intent: every forwarded one is
        // queued for the actor by now.
        let mut forwarded = 0;
        while let Ok(m) = r.actor.try_recv() {
            if let ActorMsg::Control(_, ControlMsg::Intent { .. }) = m {
                forwarded += 1;
            }
        }
        assert_eq!(forwarded, 50);
        assert_eq!(r.h.stats().rate_limited, 10);
    }

    /// Reads until `n` errors with `code` arrived (or the deadline: a hang
    /// guard only).
    fn count_errors(c: &mut Client, code: ErrorCode, n: usize) -> usize {
        let mut seen = 0;
        while let Some(m) = c.recv(T) {
            if let Message::Control(ControlMsg::Error { code: got, .. }) = m
                && got == code
            {
                seen += 1;
            }
            if seen == n {
                break;
            }
        }
        seen
    }

    #[test]
    fn history_blob_and_resync_rates() {
        // A held clock: each burst is judged without the buckets refilling.
        let t0 = Instant::now();
        let mut r = rig_with(features::OFFERED, |c| c.rate_clock = Arc::new(move || t0));
        let pane = TestPane::new(1 << 20);
        r.h.subscribe(Subscription {
            pane: PaneId(1),
            source: pane,
            mode: SubscribeMode::Auto,
            resume: None,
        });
        for _ in 0..25 {
            r.c.control(ControlMsg::HistoryRequest {
                pane: PaneId(1),
                epoch: 0,
                before_row: 0,
                max_rows: 10,
            });
        }
        assert_eq!(count_errors(&mut r.c, ErrorCode::Limited, 5), 5);
        for _ in 0..60 {
            r.c.control(ControlMsg::BlobRequest { hash: [7; 32] });
        }
        assert_eq!(count_errors(&mut r.c, ErrorCode::Limited, 10), 10);
        for _ in 0..7 {
            r.c.control(ControlMsg::ResyncRequest { pane: PaneId(1) });
        }
        assert_eq!(count_errors(&mut r.c, ErrorCode::Limited, 2), 2);
    }

    /// The overview's rates: 2 trees and 10 peeks a second per connection;
    /// over that the reader answers `Error{Limited}` and the actor never
    /// sees the request.
    #[test]
    fn tree_and_peek_are_rate_limited() {
        let t0 = Instant::now();
        let mut r = rig_with(features::OFFERED, |c| c.rate_clock = Arc::new(move || t0));
        for _ in 0..5 {
            r.c.control(ControlMsg::TreeRequest { dormant: false });
        }
        for call in 0..12 {
            r.c.control(ControlMsg::PanePeek {
                call,
                session: crabitty_session_proto::ids::SessionId(1),
                pane: PaneId(7),
            });
        }
        let mut limited = Vec::new();
        while limited.len() < 5 {
            match r.c.recv(T) {
                Some(Message::Control(ControlMsg::Error {
                    code: ErrorCode::Limited,
                    about,
                    ..
                })) => limited.push(about),
                m => panic!("{m:?}"),
            }
        }
        assert_eq!(
            limited,
            [
                ErrorAbout::Request,
                ErrorAbout::Request,
                ErrorAbout::Request,
                ErrorAbout::Pane(PaneId(7)),
                ErrorAbout::Pane(PaneId(7)),
            ]
        );
        let (mut trees, mut peeks) = (0, 0);
        while let Ok(m) = r.actor.try_recv() {
            match m {
                ActorMsg::Control(_, ControlMsg::TreeRequest { .. }) => trees += 1,
                ActorMsg::Control(_, ControlMsg::PanePeek { .. }) => peeks += 1,
                _ => {}
            }
        }
        assert_eq!((trees, peeks), (2, 10));
        assert_eq!(r.h.stats().rate_limited, 5);
    }

    /// A connection that did not negotiate the overview may not send its
    /// kinds: the decoder refuses them as any kind of a feature that was
    /// not negotiated, and the connection closes.
    #[test]
    fn a_daemon_without_the_bit_refuses_the_kinds() {
        for m in [
            ControlMsg::TreeRequest { dormant: true },
            ControlMsg::PanePeek {
                call: 1,
                session: crabitty_session_proto::ids::SessionId(1),
                pane: PaneId(1),
            },
        ] {
            let mut r = rig_with(features::OFFERED & !features::OVERVIEW, |_| {});
            r.c.control(m.clone());
            assert!(matches!(closed_with(&r), CloseReason::Protocol(_)), "{m:?}");
        }
    }

    #[test]
    fn command_record_calls_share_the_history_rate_and_are_refused_by_name() {
        use crabitty_session_proto::command::Refusal;
        let t0 = Instant::now();
        let mut r = rig_with(features::OFFERED, |c| c.rate_clock = Arc::new(move || t0));
        for call in 0..25 {
            r.c.control(ControlMsg::CommandsRequest {
                call,
                pane: PaneId(1),
                after: 0,
                max: 128,
            });
        }
        // The first 20 go on to the actor; the last five are answered here,
        // each with its own call number.
        for call in 20..25 {
            match r.c.recv(T).unwrap() {
                Message::Control(ControlMsg::CallError {
                    call: got,
                    name,
                    message,
                }) => {
                    assert_eq!((got, name), (call, Refusal::Limited));
                    assert!(message.len() <= crabitty_session_proto::command::CALL_MESSAGE_MAX);
                }
                m => panic!("{m:?}"),
            }
        }
        // The same bucket: a history request is over the rate too.
        r.c.control(ControlMsg::HistoryRequest {
            pane: PaneId(1),
            epoch: 0,
            before_row: 0,
            max_rows: 10,
        });
        assert_eq!(count_errors(&mut r.c, ErrorCode::Limited, 1), 1);
    }

    #[test]
    fn a_client_may_ask_for_command_records_and_may_not_send_the_answers() {
        use crabitty_session_proto::command::{MarkLevel, Refusal};
        assert!(client_may_send(&Message::Control(
            ControlMsg::CommandsRequest {
                call: 1,
                pane: PaneId(1),
                after: 0,
                max: 1
            }
        )));
        for m in [
            ControlMsg::CommandsReply {
                call: 1,
                pane: PaneId(1),
                instance: Instance(1),
                marks: MarkLevel::None,
                at_prompt: false,
                running: None,
                oldest: 0,
                newest: 0,
                records: vec![],
            },
            ControlMsg::CallError {
                call: 1,
                name: Refusal::Invalid,
                message: String::new(),
            },
            ControlMsg::ControlNotice {
                session: crabitty_session_proto::ids::SessionId(1),
                controls: vec![],
            },
        ] {
            assert!(!client_may_send(&Message::Control(m)));
        }
    }

    // ------------------------------------------------------------ outbound caps

    fn confirm(id: u64) -> Message {
        Message::Control(ControlMsg::ConfirmRequest(ConfirmPrompt {
            id,
            plugin: "p".into(),
            title: "t".into(),
            detail: "d".into(),
            accept: "Allow".into(),
            destructive: false,
            always: false,
        }))
    }

    #[test]
    fn daemon_to_client_caps_drop_and_count() {
        let mut r = rig();
        assert!(r.h.send(confirm(1)));
        assert!(r.h.send(confirm(2)));
        for _ in 0..31 {
            r.h.send(Message::Control(ControlMsg::Notify {
                delivery: notification(),
            }));
        }
        r.h.send(Message::Control(ControlMsg::Done));
        let mut confirms = 0;
        let mut notifies = 0;
        loop {
            match r.c.recv(T).unwrap() {
                Message::Control(ControlMsg::ConfirmRequest(_)) => confirms += 1,
                Message::Control(ControlMsg::Notify { .. }) => notifies += 1,
                Message::Control(ControlMsg::Done) => break,
                m => panic!("{m:?}"),
            }
        }
        assert_eq!((confirms, notifies), (1, 30));
        assert_eq!(r.h.stats().outbound_dropped, 2);
        // The answer reopens the confirm gate.
        r.c.control(ControlMsg::ConfirmAnswer {
            id: 1,
            choice: crabitty_session_proto::msg::ConfirmChoice::Decline,
        });
        assert!(wait_for(|| {
            matches!(
                r.actor.try_recv(),
                Ok(ActorMsg::Control(_, ControlMsg::ConfirmAnswer { .. }))
            )
        }));
        r.h.send(confirm(3));
        assert!(matches!(
            r.c.recv(T),
            Some(Message::Control(ControlMsg::ConfirmRequest(
                ConfirmPrompt { id: 3, .. }
            )))
        ));
    }

    #[test]
    fn pane_meta_is_coalesced_per_pane() {
        let mut r = rig();
        // Hold the control lane busy with one large message so the metas
        // wait in the coalescing map.
        r.h.send(Message::Control(ControlMsg::ClipboardWrite {
            pane: PaneId(1),
            kind: ClipboardKind::Clipboard,
            data: vec![0; 1 << 20],
        }));
        for i in 0..50u16 {
            r.h.send(Message::Control(ControlMsg::PaneMeta {
                pane: PaneId(1),
                meta: crabitty_session_proto::layout::PaneMetaDoc {
                    hold_text: Some(format!("{i}")),
                    jobs: vec![],
                },
            }));
        }
        let mut metas = Vec::new();
        while metas.last().map(String::as_str) != Some("49") {
            if let Message::Control(ControlMsg::PaneMeta { meta, .. }) = r.c.recv(T).unwrap() {
                metas.push(meta.hold_text.unwrap());
            }
        }
        assert!(metas.len() < 50, "{}", metas.len());
        assert_eq!(metas.last().map(String::as_str), Some("49"));
    }

    // ------------------------------------------------------------ hooks and channels

    #[test]
    fn one_hook_call_at_a_time() {
        let mut r = rig();
        let call = || ControlMsg::HookCall {
            plugin: "agents".into(),
            args: vec!["PreToolUse".into()],
            payload: b"{}".to_vec(),
            pane: Some(PaneId(3)),
        };
        r.c.control(call());
        r.c.control(call());
        assert_eq!(count_errors(&mut r.c, ErrorCode::Limited, 1), 1);
        let (hc, tx) = loop {
            if let ActorMsg::Hook(hc, tx) = r.actor.recv_timeout(T).unwrap() {
                break (hc, tx);
            }
        };
        assert_eq!(
            (hc.conn, hc.pid, hc.pane, hc.verified),
            (ConnId(1), Some(4242), Some(PaneId(3)), false)
        );
        assert!(
            r.actor.recv_timeout(Duration::from_millis(100)).is_err(),
            "only one reached the actor"
        );
        tx.send(Some(b"allow".to_vec()));
        assert!(matches!(
            r.c.until(|m| matches!(m, Message::Control(ControlMsg::HookReply { .. }))),
            Message::Control(ControlMsg::HookReply { reply: Some(b) }) if b == b"allow"
        ));
        // A dropped reply is "no decision", and frees the slot.
        r.c.control(call());
        let ActorMsg::Hook(_, tx) = r.actor.recv_timeout(T).unwrap() else {
            panic!()
        };
        drop(tx);
        assert!(matches!(
            r.c.until(|m| matches!(m, Message::Control(ControlMsg::HookReply { .. }))),
            Message::Control(ControlMsg::HookReply { reply: None })
        ));
    }

    #[test]
    fn plugin_channels_are_capped_and_read_only_data_is_dropped() {
        // Without `CHANNELS_UNATTACHED` (mobile spec 18.1) a channel needs
        // an attachment.
        let mut r = rig_with(features::OFFERED & !features::CHANNELS_UNATTACHED, |_| {});
        let open = |chan| {
            Message::Plugin(WirePluginMsg::ChannelOpen {
                chan,
                plugin: "agents".into(),
                name: "agents".into(),
            })
        };
        // Not attached yet.
        r.c.send(&open(1));
        assert!(matches!(
            r.c.recv(T),
            Some(Message::Plugin(WirePluginMsg::ChannelRefused {
                chan: 1,
                ..
            }))
        ));
        let sink = Arc::new(Capture::default());
        r.h.set_routes(routes(Role::ReadOnly, PaneId(1), sink.clone()));
        for chan in 1..=17 {
            r.c.send(&open(chan));
        }
        assert!(matches!(
            r.c.recv(T),
            Some(Message::Plugin(WirePluginMsg::ChannelRefused {
                chan: 17,
                ..
            }))
        ));
        assert!(wait_for(|| lock(&r.channels).len() == 16));
        assert!(matches!(
            lock(&r.channels)[0],
            ChannelMsg::Open {
                role: Role::ReadOnly,
                client: ClientId(9),
                ..
            }
        ));
        let data = |chan| {
            Message::Plugin(WirePluginMsg::ChannelData {
                chan,
                bytes: b"make".to_vec(),
            })
        };
        r.c.send(&data(1));
        r.c.send(&data(99));
        assert!(wait_for(|| r.h.stats().channel_dropped == 2));
        r.h.set_routes(routes(Role::ReadWrite, PaneId(1), sink));
        r.c.send(&data(1));
        assert!(wait_for(|| lock(&r.channels).len() == 17));
        // Closing the connection closes every open channel.
        r.h.close(None);
        assert_eq!(closed_with(&r), CloseReason::Closed);
        let closes = lock(&r.channels)
            .iter()
            .filter(|m| matches!(m, ChannelMsg::Close { .. }))
            .count();
        assert_eq!(closes, 16);
    }

    /// A connection after a hello with `features` from `peer`.
    fn rig_peer(features: u64, peer: PeerInfo) -> Rig {
        let mut r = rig_raw(|_| {}, peer);
        r.c.send(&hello_msg(features, MAX_MAX_FRAME));
        let Some(Message::Control(ControlMsg::ServerHello { max_frame, .. })) = r.c.recv(T) else {
            panic!("no ServerHello")
        };
        r.c.dec.set_max_frame(max_frame);
        r.c.enc = Encoder::new(max_frame, false);
        assert!(matches!(
            r.actor.recv_timeout(T).unwrap(),
            ActorMsg::Accepted(ConnId(1), _)
        ));
        r
    }

    fn device_peer(role_ceiling: Role) -> PeerInfo {
        PeerInfo {
            kind: PeerKind::Tls,
            admin: false,
            pid: None,
            uid: None,
            bridge_addr: Some("100.64.0.9:5000".into()),
            device: Some(crabitty_session_transport::DeviceRef {
                key_id: "ab".repeat(16),
            }),
            role_ceiling,
            scope: crabitty_session_transport::Scope::All,
            account: None,
            account_id: None,
            integrity: None,
        }
    }

    // ------------------------------------------- a peer of another account

    /// A peer from another account. Its transport wrongly calls it an
    /// admin: the connection must not believe that.
    fn shared_peer() -> PeerInfo {
        PeerInfo {
            kind: PeerKind::Shared,
            admin: true,
            pid: None,
            uid: Some(60_001),
            bridge_addr: None,
            device: None,
            role_ceiling: Role::ReadWrite,
            scope: crabitty_session_transport::Scope::Sessions(vec!["work".into()]),
            account: Some("guest".into()),
            account_id: Some(crabitty_session_transport::AccountId::Uid(60_001)),
            integrity: None,
        }
    }

    /// A guest's connection after its hello, which asked for every
    /// feature; the features and the admin flag the daemon answered.
    fn rig_guest(f: impl FnOnce(&mut ConnConfig)) -> (Rig, u64, bool) {
        let mut r = rig_raw(f, shared_peer());
        r.c.send(&hello_msg(features::OFFERED, MAX_MAX_FRAME));
        let Some(Message::Control(ControlMsg::ServerHello {
            features: got,
            max_frame,
            admin,
            ..
        })) = r.c.recv(T)
        else {
            panic!("no ServerHello")
        };
        r.c.dec.set_max_frame(max_frame);
        r.c.enc = Encoder::new(max_frame, got & features::ZSTD != 0);
        assert!(matches!(
            r.actor.recv_timeout(T).unwrap(),
            ActorMsg::Accepted(ConnId(1), _)
        ));
        (r, got, admin)
    }

    fn expect_guest_refusal(r: &mut Rig, what: &str) {
        match r.c.recv(T) {
            Some(Message::Control(ControlMsg::Error {
                code: ErrorCode::Forbidden,
                message,
                about: ErrorAbout::Request,
            })) => assert_eq!(message, GUEST_REFUSED, "{what}"),
            m => panic!("{what}: {m:?}"),
        }
    }

    #[test]
    fn a_guest_is_offered_the_guest_features_and_is_never_an_admin() {
        let (r, got, admin) = rig_guest(|_| {});
        assert_eq!(got, features::OFFERED & GUEST_FEATURES);
        // None of the features that reach beyond the shared session.
        let beyond = features::PLUGIN_CHANNELS
            | features::TMUX_SESSIONS
            | features::EVENTS
            | features::RELAY_WATCH
            | features::PHASE6
            | features::PHASE7
            | features::PROMOTE;
        assert_eq!(GUEST_FEATURES & beyond, 0);
        // The control calls are, on the sessions it was given.
        assert_eq!(got & features::CONTROL, features::CONTROL);
        // Who else is attached is for guests too, where the build has it.
        assert_eq!(got & features::ROSTER, features::ROSTER_OFFERED);
        // Who shows a session and the machine's figures too (stripped by
        // the daemon); bring here never.
        assert_eq!(got & features::SHOWN, features::SHOWN);
        assert_eq!(got & features::HOST_STATS, features::HOST_STATS);
        assert_eq!(GUEST_FEATURES & features::MOVE_IN, 0);
        // Pane moves inside the shared session are for guests (the
        // intents are on its list); moving one in from another session is
        // not, as bring here is not.
        assert_eq!(got & features::PANE_MOVES, features::PANE_MOVES);
        // Whether the owner's config file could be read is the owner's.
        assert_eq!(GUEST_FEATURES & features::CONFIG_STATE, 0);
        // The overview of the sessions it was given too.
        assert_eq!(got & features::OVERVIEW, features::OVERVIEW);
        assert!(!admin);
        let peer = r.h.peer();
        assert_eq!(peer.kind, PeerKind::Shared);
        assert!(!peer.admin);
        // The owner's own connection is offered everything and is one.
        let mut owner = rig_raw(|_| {}, local_peer());
        owner.c.send(&hello_msg(features::OFFERED, MAX_MAX_FRAME));
        assert!(matches!(
            owner.c.recv(T),
            Some(Message::Control(ControlMsg::ServerHello {
                features: features::OFFERED,
                admin: true,
                ..
            }))
        ));
    }

    #[test]
    fn a_message_of_a_feature_a_guest_was_not_offered_closes_its_connection() {
        for m in [
            Message::Control(ControlMsg::EventsSubscribe { filter: vec![] }),
            Message::Control(ControlMsg::DevicesList),
            open_agents(1),
        ] {
            let (mut r, _, _) = rig_guest(|_| {});
            r.c.send(&m);
            // The decoder refuses it: nothing but the close reaches the
            // actor.
            match r.actor.recv_timeout(T).expect("the close") {
                ActorMsg::ConnClosed(_, CloseReason::Protocol(_)) => {}
                other => panic!("{m:?}: {other:?}"),
            }
            assert!(lock(&r.channels).is_empty(), "{m:?}");
        }
    }

    #[test]
    fn a_request_a_guest_may_not_make_is_refused_and_the_connection_stays() {
        let (mut r, _, _) = rig_guest(|_| {});
        let work = || crabitty_session_proto::msg::SessionTarget::Name("work".into());
        for (what, m) in [
            ("kill", ControlMsg::KillSession { target: work() }),
            ("kill-server", ControlMsg::KillServer { confirm: true }),
            (
                "rename",
                ControlMsg::RenameSession {
                    target: work(),
                    name: "mine".into(),
                },
            ),
            (
                "detach others",
                ControlMsg::DetachClients {
                    target: work(),
                    all_but_me: true,
                },
            ),
            (
                "a new session",
                ControlMsg::NewSession {
                    name: None,
                    launch: crabitty_session_proto::intent::Launch::default(),
                    size: None,
                    attach: None,
                },
            ),
            ("a resurrection", ControlMsg::Resurrect { target: work() }),
            ("the profiles", ControlMsg::ListProfiles),
            (
                "a clipboard answer",
                ControlMsg::ClipboardAnswer { id: 1, data: None },
            ),
        ] {
            r.c.control(m);
            expect_guest_refusal(&mut r, what);
        }
        // Not one of them reached the actor; a request it may make does,
        // on the same connection.
        r.c.control(ControlMsg::ListSessions { dormant: false });
        // Each refusal was only reported, for the owner's log.
        let mut reported = 0;
        loop {
            match r.actor.recv_timeout(T).unwrap() {
                ActorMsg::GuestRefused(ConnId(1), _) => reported += 1,
                ActorMsg::Control(ConnId(1), ControlMsg::ListSessions { .. }) => break,
                other => panic!("{other:?}"),
            }
        }
        assert!(reported > 0);
        // A blob it was never sent: not found, as for anybody.
        r.c.control(ControlMsg::BlobRequest { hash: [3; 32] });
        let m = r.c.recv(T).unwrap();
        assert!(
            matches!(
                m,
                Message::Control(ControlMsg::Error {
                    code: ErrorCode::NotFound,
                    ..
                })
            ),
            "{m:?}"
        );
        // The same requests from the owner's connection go to the actor.
        let mut owner = rig();
        owner.c.control(ControlMsg::ListProfiles);
        match owner.actor.recv_timeout(T).unwrap() {
            ActorMsg::Control(ConnId(1), ControlMsg::ListProfiles) => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_eleventh_refusal_within_a_second_closes_a_guest() {
        // A held clock: all of them fall into one second.
        let t0 = Instant::now();
        let (mut r, _, _) = rig_guest(|c| c.rate_clock = Arc::new(move || t0));
        for _ in 0..=GUEST_REFUSALS_PER_SEC {
            r.c.control(ControlMsg::ListProfiles);
        }
        let rest = r.c.rest();
        let refused = rest
            .iter()
            .filter(|m| {
                matches!(
                    m,
                    Message::Control(ControlMsg::Error {
                        code: ErrorCode::Forbidden,
                        ..
                    })
                )
            })
            .count();
        assert_eq!(refused, GUEST_REFUSALS_PER_SEC, "{rest:?}");
        assert!(matches!(closed_with(&r), CloseReason::Protocol(_)));
    }

    #[test]
    fn ten_refusals_a_second_do_not_close_a_guest() {
        let clock = Arc::new(Mutex::new(Instant::now()));
        let held = clock.clone();
        let (mut r, _, _) = rig_guest(move |c| c.rate_clock = Arc::new(move || *lock(&held)));
        for _ in 0..3 {
            for _ in 0..GUEST_REFUSALS_PER_SEC {
                r.c.control(ControlMsg::ListProfiles);
                expect_guest_refusal(&mut r, "the profiles");
            }
            *lock(&clock) += Duration::from_secs(1);
        }
        r.c.control(ControlMsg::ListSessions { dormant: false });
        // Each refusal was only reported, for the owner's log.
        let mut reported = 0;
        loop {
            match r.actor.recv_timeout(T).unwrap() {
                ActorMsg::GuestRefused(ConnId(1), "ListProfiles") => reported += 1,
                ActorMsg::Control(ConnId(1), ControlMsg::ListSessions { .. }) => break,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(reported, 3 * GUEST_REFUSALS_PER_SEC);
    }

    #[test]
    fn a_message_that_is_not_for_a_guest_is_held_back_at_the_writer() {
        let (mut r, _, _) = rig_guest(|_| {});
        // Whatever the actor hands the connection: these never leave.
        r.h.send(Message::Control(ControlMsg::Notify {
            delivery: notification(),
        }));
        r.h.send(Message::Control(ControlMsg::ClipboardWrite {
            pane: PaneId(1),
            kind: ClipboardKind::Clipboard,
            data: b"owner's".to_vec(),
        }));
        r.h.send(Message::Control(ControlMsg::ClipboardRead {
            id: 1,
            pane: PaneId(1),
            kind: ClipboardKind::Clipboard,
        }));
        r.h.send(Message::Control(ControlMsg::EventNotice {
            json: "{\"type\":\"shell.command_started\"}".into(),
        }));
        r.h.send(Message::Control(ControlMsg::Done));
        // One that is for a guest follows, and arrives first.
        r.h.send(Message::Control(ControlMsg::SessionList {
            sessions: vec![],
        }));
        let m = r.c.recv(T).unwrap();
        assert!(
            matches!(m, Message::Control(ControlMsg::SessionList { .. })),
            "{m:?}"
        );
        assert_eq!(r.h.stats().guest_dropped, 5);
        // One log line for the five, naming the kind and no content.
        let logs = lock(&r.logs).clone();
        let lines: Vec<&String> = logs
            .iter()
            .filter(|l| l.contains("not for a shared connection"))
            .collect();
        assert_eq!(lines.len(), 1, "{logs:?}");
        assert!(lines[0].contains("Notify"), "{logs:?}");
        assert!(!logs.iter().any(|l| l.contains("owner's")), "{logs:?}");
        // The owner's connection gets every one of them.
        let mut owner = rig();
        owner.h.send(Message::Control(ControlMsg::Notify {
            delivery: notification(),
        }));
        let m = owner.c.recv(T).unwrap();
        assert!(
            matches!(m, Message::Control(ControlMsg::Notify { .. })),
            "{m:?}"
        );
        assert_eq!(owner.h.stats().guest_dropped, 0);
    }

    #[test]
    fn the_guest_lists_agree_with_the_client_list() {
        // What a guest may send is a part of what a client may send.
        for m in [
            ControlMsg::ListSessions { dormant: true },
            ControlMsg::Detach,
            ControlMsg::Ping { nonce: 1 },
            ControlMsg::BlobRequest { hash: [0; 32] },
            ControlMsg::CallCancel { call: 1 },
        ] {
            let m = Message::Control(m);
            assert!(guest_may_send(&m) && client_may_send(&m), "{m:?}");
        }
        for m in [
            ControlMsg::KillServer { confirm: true },
            ControlMsg::ListProfiles,
            ControlMsg::VerifyLog,
            ControlMsg::DevicesList,
            ControlMsg::ControlKick { control: 1 },
            ControlMsg::TokenList,
            ControlMsg::EventsSubscribe { filter: vec![] },
        ] {
            assert!(!guest_may_send(&Message::Control(m.clone())), "{m:?}");
            assert!(!guest_may_send_control(&m), "{m:?}");
        }
        assert!(!guest_may_send(&open_agents(1)));
        assert!(!guest_may_receive(&Message::Control(
            ControlMsg::EventNotice {
                json: String::new()
            }
        )));
        assert!(!guest_may_receive(&Message::Plugin(
            WirePluginMsg::ChannelOpened { chan: 1 }
        )));
        assert!(guest_may_receive(&Message::Stream(StreamMsg::PaneGone {
            pane: PaneId(1),
            reason: GoneReason::Closed
        })));
    }

    fn open_agents(chan: u32) -> Message {
        Message::Plugin(WirePluginMsg::ChannelOpen {
            chan,
            plugin: "agents".into(),
            name: "agents".into(),
        })
    }

    /// Mobile spec 18.1: a connection granted `CHANNELS_UNATTACHED` opens
    /// plugin channels with no attachment, as a channel-only client slot:
    /// one client id for all its channels, the connection's role ceiling,
    /// the 16-channel limit, nothing told to the actor; an attachment
    /// later keeps the id on offer ([`ConnHandle::channel_client`]); the
    /// connection's close closes its channels.
    #[test]
    fn a_channel_opens_without_an_attachment_when_bit_13_was_granted() {
        let ext = features::OFFERED;
        let mut r = rig_peer(ext, device_peer(Role::ReadWrite));
        assert_eq!(r.h.channel_client(), None);
        for chan in 1..=17 {
            r.c.send(&open_agents(chan));
        }
        assert!(matches!(
            r.c.recv(T),
            Some(Message::Plugin(WirePluginMsg::ChannelRefused {
                chan: 17,
                ..
            }))
        ));
        assert!(wait_for(|| lock(&r.channels).len() == 16));
        let slot = r.h.channel_client().expect("a channel-only slot");
        for m in lock(&r.channels).iter() {
            let ChannelMsg::Open { client, role, .. } = m else {
                panic!("{m:?}")
            };
            assert_eq!((*client, *role), (slot, Role::ReadWrite));
        }
        // Read-write data reaches the plugin; an unknown channel's does not.
        r.c.send(&Message::Plugin(WirePluginMsg::ChannelData {
            chan: 1,
            bytes: b"hello".to_vec(),
        }));
        r.c.send(&Message::Plugin(WirePluginMsg::ChannelData {
            chan: 99,
            bytes: b"x".to_vec(),
        }));
        assert!(wait_for(|| lock(&r.channels).len() == 17));
        assert!(wait_for(|| r.h.stats().channel_dropped == 1));
        // Nothing of it reached the actor (no `client.attached`, no slot).
        assert!(r.actor.recv_timeout(Duration::from_millis(100)).is_err());
        r.h.close(None);
        assert_eq!(closed_with(&r), CloseReason::Closed);
        let closes = lock(&r.channels)
            .iter()
            .filter(|m| matches!(m, ChannelMsg::Close { .. }))
            .count();
        assert_eq!(closes, 16, "the connection's close closes its channels");
    }

    /// The channel-only slot holds the connection to its role ceiling, the
    /// same rule as an attachment: a read-only device's channel opens
    /// read-only and its data is dropped.
    #[test]
    fn a_channel_only_slot_keeps_the_role_ceiling() {
        let mut r = rig_peer(features::OFFERED, device_peer(Role::ReadOnly));
        r.c.send(&open_agents(1));
        assert!(wait_for(|| lock(&r.channels).len() == 1));
        assert!(matches!(
            lock(&r.channels)[0],
            ChannelMsg::Open {
                role: Role::ReadOnly,
                ..
            }
        ));
        r.c.send(&Message::Plugin(WirePluginMsg::ChannelData {
            chan: 1,
            bytes: b"make".to_vec(),
        }));
        assert!(wait_for(|| r.h.stats().channel_dropped == 1));
        assert_eq!(lock(&r.channels).len(), 1);
    }

    /// Without bit 13 granted (the client did not offer it) the refusal of
    /// Phase 5 stands and no slot is made.
    #[test]
    fn without_bit_13_a_channel_needs_an_attachment() {
        let mut r = rig_peer(
            features::OFFERED & !features::CHANNELS_UNATTACHED,
            device_peer(Role::ReadWrite),
        );
        r.c.send(&open_agents(1));
        assert!(matches!(
            r.c.recv(T),
            Some(Message::Plugin(WirePluginMsg::ChannelRefused { chan: 1, message }))
                if message == "not attached"
        ));
        assert_eq!(r.h.channel_client(), None);
        assert!(lock(&r.channels).is_empty());
    }

    // ------------------------------------------------------------ streaming

    #[test]
    fn a_subscribed_pane_streams_a_snapshot_then_records_within_credit() {
        let mut r = rig();
        let pane = TestPane::new(4 << 20);
        pane.feed(b"before\r\n");
        r.h.subscribe(Subscription {
            pane: PaneId(5),
            source: pane.clone(),
            mode: SubscribeMode::Auto,
            resume: None,
        });
        let Message::Stream(StreamMsg::Snapshot {
            seq,
            container,
            mode: SnapshotMode::Bytes,
            ..
        }) =
            r.c.until(|m| matches!(m, Message::Stream(StreamMsg::Snapshot { .. })))
        else {
            panic!()
        };
        let mut m = mirror(&container);
        let mut at = seq;
        pane.feed(b"after\r\n");
        pane.resize(90, 20, 8, 16);
        r.h.wake();
        while at < pane.head() {
            if let Message::Stream(StreamMsg::Output {
                seq,
                records,
                instance,
                ..
            }) =
                r.c.until(|m| matches!(m, Message::Stream(StreamMsg::Output { .. })))
            {
                assert_eq!(seq, at);
                apply(&mut m, &records);
                at += records.len() as u64;
                r.c.control(ControlMsg::Ack {
                    pane: PaneId(5),
                    instance,
                    seq: at,
                });
            }
        }
        assert_eq!(
            m.save_state(&crabitty_vt_core::snapshot::SaveOptions { history_rows: None }),
            pane.state()
        );
        // An ack beyond what was sent closes the connection.
        r.c.control(ControlMsg::Ack {
            pane: PaneId(5),
            instance: Instance(1),
            seq: at + 1_000_000,
        });
        r.c.rest();
        assert!(matches!(closed_with(&r), CloseReason::Protocol(_)));
    }

    #[test]
    fn a_client_that_stops_reading_never_blocks_the_pane_and_is_skipped() {
        let mut r = rig_with(features::OFFERED & !features::ZSTD, |_| {});
        let pane = TestPane::new(4 << 20);
        r.h.subscribe(Subscription {
            pane: PaneId(1),
            source: pane.clone(),
            mode: SubscribeMode::Auto,
            resume: None,
        });
        // The subscription's snapshot is taken at the empty head before any
        // output arrives, so everything fed below is backlog for this
        // client. (Feeding first would let a descheduled writer take its
        // first snapshot after the feed, leaving nothing to skip.)
        let Message::Stream(StreamMsg::Snapshot { seq, .. }) =
            r.c.until(|m| matches!(m, Message::Stream(StreamMsg::Snapshot { .. })))
        else {
            panic!()
        };
        assert_eq!(seq, 0);
        // The client reads nothing more while 12 MiB of output arrive. The
        // pane never waits for it: a wake is a non-blocking send of at most
        // one queued command, so this loop ends whatever the client does.
        let chunk = vec![b'q'; 64 << 10];
        for _ in 0..192 {
            pane.feed(&chunk);
            r.h.wake();
        }
        assert_eq!(pane.head() >> 20, 12, "the pane never waited");
        // Now it reads and acks everything: it is skipped to a snapshot
        // at a recent head instead of receiving the backlog. The deadline
        // only bounds a hang; the loop ends at the second snapshot.
        let mut snapshots = 1;
        let mut output = 0u64;
        let end = Instant::now() + Duration::from_secs(20);
        while snapshots < 2 {
            match r.c.recv(end.saturating_duration_since(Instant::now())) {
                Some(Message::Stream(StreamMsg::Snapshot { .. })) => snapshots += 1,
                Some(Message::Stream(StreamMsg::Output {
                    seq,
                    records,
                    instance,
                    ..
                })) => {
                    output += records.len() as u64;
                    r.c.control(ControlMsg::Ack {
                        pane: PaneId(1),
                        instance,
                        seq: seq + records.len() as u64,
                    });
                }
                Some(_) => {}
                None => break,
            }
        }
        assert_eq!(snapshots, 2, "subscribe, then the skip");
        assert!(output < 6 << 20, "{output}");
        assert!(r.h.stats().stream.skips >= 1);
    }

    #[test]
    fn lanes_by_priority_and_fragments_bounded() {
        let r = rig_with(features::OFFERED & !features::ZSTD, |_| {});
        let mut c = r.c;
        let pane = TestPane::new(4 << 20);
        // Rows of varied text, so a page of them is far larger than the
        // socket buffer (a run of one character packs small).
        for i in 0..3000usize {
            let text: String = (0..70)
                .map(|j| char::from(b'a' + ((i * 7 + j * 13) % 26) as u8))
                .collect();
            pane.feed(format!("history row {i:05} {text}\r\n").as_bytes());
        }
        r.h.subscribe(Subscription {
            pane: PaneId(1),
            source: pane.clone(),
            mode: SubscribeMode::Auto,
            resume: None,
        });
        // The subscription's first screen is read before the history is
        // asked for: on macOS a Unix socket holds 8 KiB, less than that
        // screen, so a client that read nothing would hold the scheduler
        // in its write before any page is made (seen: 8192 bytes unread,
        // one snapshot, no page). Linux's buffer takes the screen whole.
        let mut raw = Vec::new();
        let mut buf = [0u8; 65536];
        let end = Instant::now() + T;
        'screen: loop {
            let left = end.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the first screen did not arrive");
            match read_within(&c.s, &mut buf, left) {
                None => continue,
                Some(Ok(0)) => panic!("end of file"),
                Some(Err(e)) => panic!("{e}"),
                Some(Ok(n)) => raw.extend_from_slice(&buf[..n]),
            }
            while raw.len() >= 8 {
                let h = FrameHeader::parse(raw[..8].try_into().unwrap()).unwrap();
                let len = h.len as usize;
                if raw.len() < 8 + len {
                    break;
                }
                raw.drain(..8 + len);
                if h.lane == Lane::Stream && h.flags & crabitty_session_proto::FLAG_MORE == 0 {
                    break 'screen;
                }
            }
        }
        let epoch = pane.history_page(u64::MAX, 0).geometry_epoch;
        const PAGES: usize = 8;
        for _ in 0..PAGES {
            c.control(ControlMsg::HistoryRequest {
                pane: PaneId(1),
                epoch,
                before_row: u64::MAX,
                max_rows: 2000,
            });
        }
        // `Done` is queued only once the scheduler has history pages in its
        // bulk lane. The client reads nothing until then, so at most the
        // socket buffer and one write batch of them can be out before the
        // scheduler takes `Done`: it has to overtake the rest.
        assert!(
            wait_for(|| r.h.stats().stream.pages > 0),
            "no history page was made; {} bytes wait unread at the client; stats {:?}; log {:?}",
            rustix::io::ioctl_fionread(&c.s).unwrap_or(u64::MAX),
            r.h.stats(),
            lock(&r.logs)
        );
        r.h.send(Message::Control(ControlMsg::Done));
        // Read raw frames until every page and `Done` are in (the deadline
        // only bounds a hang): no bulk fragment over 16 KiB, no stream
        // fragment over 64 KiB, and the control `Done` is not stuck behind
        // the bulk pages.
        let mut frames: Vec<(Lane, usize, u8)> = Vec::new();
        let end = Instant::now() + T;
        let mut bulk_last = 0usize;
        let mut bulk_bytes = 0usize;
        let mut pages = 0usize;
        let mut done_at = None;
        let done_kind = kind_of(&Message::Control(ControlMsg::Done)).1;
        while pages < PAGES || done_at.is_none() {
            let left = end.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "{pages} pages, done {done_at:?}");
            match read_within(&c.s, &mut buf, left) {
                None => continue,
                Some(Ok(0)) => panic!("end of file"),
                Some(Err(e)) => panic!("{e}"),
                Some(Ok(n)) => raw.extend_from_slice(&buf[..n]),
            }
            while raw.len() >= 8 {
                let h = FrameHeader::parse(raw[..8].try_into().unwrap()).unwrap();
                let len = h.len as usize;
                if raw.len() < 8 + len {
                    break;
                }
                if h.lane == Lane::Control && h.kind == done_kind {
                    done_at = Some(frames.len());
                }
                if h.lane == Lane::Bulk {
                    bulk_last = frames.len();
                    bulk_bytes += len;
                    if h.flags & crabitty_session_proto::FLAG_MORE == 0 {
                        pages += 1;
                    }
                }
                frames.push((h.lane, len, h.flags));
                raw.drain(..8 + len);
            }
        }
        for (lane, len, _) in &frames {
            match lane {
                Lane::Bulk => assert!(*len <= 16 << 10),
                Lane::Stream => assert!(*len <= 64 << 10),
                _ => {}
            }
        }
        // The pages are far more than a socket buffer and a write batch.
        assert!(bulk_bytes > 4 * WRITE_BATCH, "{bulk_bytes}");
        let done_at = done_at.expect("Done arrived");
        assert!(done_at < bulk_last, "control overtakes the bulk lane");
        assert!(frames.iter().filter(|f| f.0 == Lane::Bulk).count() > 4);
    }
}
