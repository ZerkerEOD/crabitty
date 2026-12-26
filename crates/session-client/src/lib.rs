//! The attach protocol's client (`docs/specs/remote-sessions.md` 6, 10;
//! WP-CLIENT, with WP-MIRROR's [`mirror`], [`blobs`] and [`history`] and
//! WP-TMUXI's [`tmux`]).
//!
//! The GUI, the in-terminal client, control commands and tests use this
//! crate directly; the GUI reaches it through the core's
//! `session::SessionConnector`, which the GUI executable implements with
//! [`Connection`] and [`AttachedSession`].
//!
//! - [`Connection::open`] runs the hello exchange (spec 6.3) and checks the
//!   daemon's answer; [`Connection::list`] and [`Connection::control`] are
//!   the request and reply kinds of spec 6.4; [`Connection::attach`] turns
//!   the connection into an [`AttachedSession`].
//! - [`AttachedSession`] is the core's [`SessionLink`]: a worker thread owns
//!   the connection, validates every layout document
//!   (`LayoutDoc::validate`, then `SessionLayout::from_doc`) and uses only
//!   newer revisions (`RevisionGate`), feeds pane streams to the mirrors,
//!   acknowledges records (spec 6.9), keeps the connection alive (spec
//!   6.11), reports `transport.lost` and `transport.restored`
//!   ([`TransportEvents`]) and reconnects with backoff and resume (spec
//!   6.10) when it has a [`Dialer`].
//! - The daemon is untrusted input (threat model B2, client view): every
//!   cap of spec 6.13 is applied on receipt; violations close the
//!   connection or drop and count ([`LinkStats`]).
//!
//! Every thread this crate starts ends when its transport ends; a blocked
//! read is ended through `Transport::shutdown_handle` (spec 26.2).

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::Waker;
use crabitty_session_proto::ids::{Instance, PaneId, SessionId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::move_in::{MoveInto, MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::{
    Area, AttachParams, ClientKind, ControlMsg, SessionInfo, SessionTarget,
};
use crabitty_session_proto::overview::TreeSession;
use crabitty_session_proto::sharing::{ListApplied, ShareSocket};
use crabitty_session_proto::shown::ShownSession;
use crabitty_session_proto::{Message, features, text};
use crabitty_session_transport::{Transport, TransportError};

pub mod blobs;
mod calls;
mod dial;
pub mod fuzz;
mod guard;
pub mod guest;
pub mod history;
mod ids;
mod link;
pub mod mirror;
pub mod phase6;
pub mod phase7;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod root;
pub mod root_windows;
mod secrets;
pub mod tmux;
pub mod window_session;
mod wire;

pub use blobs::{BlobCache, BlobFetcher, VerifiedBlob};
pub use dial::{DIAL_TIMEOUT, DialDialer, DialError};
pub use guard::LinkStats;
pub use history::HistoryPager;
pub use ids::IdMap;
pub use link::{AttachedSession, FOLDERS_WAIT, InputSink, RemoteSource};
pub use mirror::{GateVerdict, Mirror, MirrorRequest, MirrorSetup, ScreenReason, SnapshotGate};
pub use phase6::{
    BrokerLinkStatus, DaemonInfo, DaemonKeyRotation, DaemonNotice, DeviceChange, DeviceProofReply,
    EnrollArgs, Feature, GrantNeeds, IdentityKey, Invitation, InviteParams, JoinMaterial,
    OwnKeyRotation, PairArgs, PairTarget, Paired, PairedVia, RequestError, Route, Secret,
    SecretBytes, SecretText, ServiceStatus, TicketIssued, WatchPairedGrant, fingerprint, key_id,
};
pub use phase7::{NO_PLUGIN_WORDS, NoticeReply, NoticeSink, UnattachedChannel};
pub use wire::ServerInfo;

use wire::{Chan, Wire};

/// Why a client operation failed.
#[derive(Debug)]
pub enum ClientError {
    /// The transport failed.
    Transport(crabitty_session_transport::TransportError),
    /// The daemon broke the protocol (a cap, an unnegotiated message).
    Protocol(crabitty_session_proto::ProtoError),
    /// The daemon refused the hello (versions, limits).
    Refused {
        /// Why (spec 8.4: `Version` and `SavedState` are a version
        /// mismatch).
        reason: crabitty_session_proto::msg::RefuseReason,
        /// For the user (sanitised).
        message: String,
    },
    /// The daemon answered `Error`.
    Daemon {
        /// Code.
        code: crabitty_session_proto::msg::ErrorCode,
        /// Message (sanitised).
        message: String,
    },
    /// Timed out.
    Timeout,
    /// Not implemented by this build, or not a request this call sends.
    Unsupported(&'static str),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => e.fmt(f),
            Self::Protocol(e) => e.fmt(f),
            Self::Refused { message, .. } => {
                write!(f, "the session daemon refused: {message}")
            }
            Self::Daemon { code, message } => write!(f, "{code:?}: {message}"),
            Self::Timeout => f.write_str("the session daemon did not answer in time"),
            Self::Unsupported(w) => write!(f, "not supported: {w}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// Why the daemon said goodbye, in words for the end of a sentence (never
/// the protocol's name of the reason).
pub(crate) const fn bye_words(reason: crabitty_session_proto::msg::ByeReason) -> &'static str {
    use crabitty_session_proto::msg::ByeReason as B;
    match reason {
        B::Detach => "this client detached",
        B::Kicked => "another client disconnected this one",
        B::SessionEnded => "the session ended",
        B::ServerExit => "it stopped",
        B::Upgrade => "it is being upgraded",
        B::Timeout => "it stopped hearing from this client",
        B::ResumedElsewhere => "this client resumed on another connection",
    }
}

/// What a client offers the service of another account (a dialer with
/// [`Dialer::guest_of`], root's included): the features that service
/// offers a guest, without images, whatever the caller asked for. The
/// hello check refuses a service that grants more than was offered. Who
/// shows a session and the figures of the machine are offered (that
/// service strips what is the owner's own from them), and pane moves
/// inside the shared session (`PANE_MOVES`); bring here (`MOVE_IN`) never
/// is: a session never moves between accounts.
pub const FOREIGN_OFFER: u64 = features::ZSTD
    | features::SCREEN_MODE
    | features::INPUT_ACKS
    | features::TRAY_PREVIEW
    | features::INDEPENDENT_VIEW
    | features::COMMANDS
    | features::CONTROL
    | features::OVERVIEW
    | features::AUTOMATION
    | features::ROSTER
    | features::SHOWN
    | features::HOST_STATS
    | features::PANE_MOVES;

/// What a client says in its hello (spec 6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelloOptions {
    /// Client kind.
    pub client_kind: ClientKind,
    /// Feature bits offered (limited to `features::OFFERED`).
    pub features: u64,
    /// Largest frame accepted (clamped to 64 KiB to 1 MiB).
    pub max_frame: u32,
    /// This build's version (for messages).
    pub app_version: String,
    /// The client intends to resume.
    pub resume: bool,
}

impl HelloOptions {
    /// Every feature this build offers, 1 MiB frames.
    #[must_use]
    pub fn new(client_kind: ClientKind, app_version: &str) -> Self {
        Self {
            client_kind,
            features: features::OFFERED,
            max_frame: crabitty_session_proto::MAX_MAX_FRAME,
            app_version: app_version.to_owned(),
            resume: false,
        }
    }
}

/// What [`Connection::tree`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeAnswer {
    /// The daemon's tree (feature `OVERVIEW`): every session the
    /// connection may list with its tabs, panes and parked panes, and
    /// whether parts were left out to fit. Every string is cleaned.
    Tree(Vec<TreeSession>, bool),
    /// A daemon without the overview: its session list, as
    /// [`Connection::list`] gives it.
    Flat(Vec<SessionInfo>),
}

/// The answer to [`Connection::peek`]: the visible screens of one pane, as
/// a snapshot container for [`mirror::preview_terminal`].
#[derive(Clone, PartialEq, Eq)]
pub struct Peeked {
    /// The pane.
    pub pane: PaneId,
    /// Its instance now.
    pub instance: Instance,
    /// Its columns.
    pub cols: u16,
    /// Its rows.
    pub rows: u16,
    /// The container (at most
    /// [`crabitty_session_proto::overview::PEEK_CONTAINER_MAX`] bytes).
    pub container: Vec<u8>,
}

impl std::fmt::Debug for Peeked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The screen may hold anything a program printed.
        f.debug_struct("Peeked")
            .field("pane", &self.pane)
            .field("instance", &self.instance)
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .field("container", &self.container.len())
            .finish()
    }
}

/// Why [`Connection::peek`] cannot ask a daemon without the overview.
pub const NO_PREVIEW: &str = "the session daemon is older and shows no preview";

/// Why [`Connection::move_in`] does not ask a daemon without `MOVE_IN`.
pub const NO_MOVE_IN: &str =
    "the session daemon is older and cannot move tabs or panes between sessions";

/// Why [`Connection::move_in`] does not ask a daemon without
/// `PANE_MOVES` to take a pane in as a tab of its own, or a tab in at a
/// place among its tabs.
pub const NO_PANE_MOVES: &str = "the session daemon is older and cannot take a pane in as a tab of its own, or a tab in at a place among its tabs";

/// Why [`Connection::raise_view`] does not ask a daemon without `SHOWN`.
pub const NO_SHOWN: &str =
    "the session daemon is older and cannot bring another client's window forward";

/// How long [`Connection::tree_and_shown`] waits for the `SessionShown`
/// a daemon with `SHOWN` sends right after the tree (it is written in the
/// same step, so it is normally there already).
pub const SHOWN_WAIT: Duration = Duration::from_secs(1);

/// A move's or break's outcome with its texts cleaned of control and
/// bidirectional characters and cut to their limits: the daemon is
/// untrusted input.
#[must_use]
pub fn clean_move_outcome(o: MoveOutcome) -> MoveOutcome {
    match o {
        MoveOutcome::Done {
            session,
            name,
            tabs,
            panes,
            source_ended,
        } => MoveOutcome::Done {
            session,
            name: text::sanitize(&name, text::NAME_MAX),
            tabs,
            panes,
            source_ended,
        },
        MoveOutcome::NeedsConfirm(t) => {
            MoveOutcome::NeedsConfirm(text::sanitize(&t, text::MESSAGE_MAX))
        }
        MoveOutcome::Refused { code, text: t } => MoveOutcome::Refused {
            code,
            text: text::sanitize(&t, text::MESSAGE_MAX),
        },
    }
}

/// A control-only request of spec 6.4 (a [`ControlMsg`] request variant).
pub type ControlRequest = ControlMsg;
/// Its reply (`Done`, the request's own reply variant, or `Error`).
pub type ControlReply = ControlMsg;

/// What to attach to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachKind {
    /// An existing session.
    Existing(SessionTarget),
    /// A new session.
    New {
        /// Name.
        name: Option<String>,
        /// First pane.
        launch: Launch,
        /// Initial size.
        size: Option<Area>,
    },
}

/// An attach request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachRequest {
    /// Target.
    pub kind: AttachKind,
    /// Parameters (role, view, area, …; `resume` is filled by the client,
    /// and an all-zero `resume_token` is replaced by a random one).
    pub params: AttachParams,
    /// `attach -d` (spec 8.1): detach the session's other clients first
    /// (`DetachClients{all_but_me}` on this connection, which is not yet
    /// attached, so every attached client goes; then the attach).
    pub detach_others: bool,
}

/// Timers of the client side of the protocol. The defaults are the spec's
/// numbers; tests shorten them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timing {
    /// Each hello (spec 6.3: 5 s).
    pub hello: Duration,
    /// A request's reply, and `Attached` after `Attach` (our choice: 60 s;
    /// a hook call may wait for its plugin).
    pub request: Duration,
    /// A `Ping` after this long without sending anything (spec 6.11: 5 s).
    pub ping_after: Duration,
    /// `transport.lost` after this long without any received frame
    /// (`session.lost_after`, spec 6.11: 15 s).
    pub lost_after: Duration,
    /// The first reconnect delay (spec 6.11: 0.5 s), doubling to
    /// [`Timing::backoff_max`].
    pub backoff_first: Duration,
    /// The longest reconnect delay (spec 6.11: 30 s).
    pub backoff_max: Duration,

    /// An unanswered clipboard read or confirmation stops blocking the next
    /// one after this long (the daemon's 30 s for clipboard reads, spec
    /// 6.4; our choice for confirmations).
    pub prompt_expiry: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            hello: Duration::from_secs(5),
            request: Duration::from_secs(60),
            ping_after: Duration::from_secs(5),
            lost_after: Duration::from_secs(15),
            backoff_first: Duration::from_millis(500),
            backoff_max: Duration::from_secs(30),

            prompt_expiry: Duration::from_secs(30),
        }
    }
}

/// Opens new transports to the same daemon, for reconnecting (spec 6.11).
/// The GUI and the in-terminal client implement it with
/// `session_transport::connect_local` or `connect_ssh`.
pub trait Dialer: Send + Sync {
    /// A new transport to the daemon.
    fn dial(&self) -> Result<Box<dyn Transport>, TransportError>;
    /// The SSH alias, for `SessionInfoView::alias` and `transport.lost`.
    fn alias(&self) -> Option<String> {
        None
    }
    /// Whether the user is answering, or has just answered, a prompt of
    /// this dialer's transport (an SSH askpass prompt, spec 7.2): the
    /// hello timer (spec 6.3) does not expire meanwhile, so a slowly typed
    /// passphrase fails neither the connect ([`Connection::dial`]) nor a
    /// reconnect.
    fn awaiting_user(&self) -> bool {
        false
    }
    /// The other account whose shared socket this dialer reaches, as it
    /// was asked for (`attach --of OWNER`, [`guest::GuestDialer`]); `None`
    /// for a daemon of one's own.
    fn guest_of(&self) -> Option<String> {
        None
    }
}

/// The client-side events of spec 12.2, raised by an attached session for
/// the client's own rules (spec 12.3): the GUI executable evaluates them
/// with its `[notify]` rules, the in-terminal client with its host's.
pub trait TransportEvents: Send + Sync {
    /// `transport.lost`: no frames for `session.lost_after`, or a transport
    /// error. `transport` is `local`, `ssh`, `tls` or `broker`.
    fn lost(&self, transport: &str, host_alias: Option<&str>);
    /// `transport.restored`: reattached after `transport.lost`.
    fn restored(&self, down_ms: u64);
}

/// Everything a connection carries into an attachment besides the wire.
#[derive(Clone)]
pub(crate) struct Options {
    pub(crate) timing: Timing,
    pub(crate) dialer: Option<Arc<dyn Dialer>>,
    pub(crate) engine: crabitty_vt_core::Config,
    pub(crate) blobs: Arc<BlobCache>,
    pub(crate) events: Option<Arc<dyn TransportEvents>>,
    /// Where `DaemonRotation` and `NotifyEpoch` go (mobile spec 18.4);
    /// `None`: kept for [`Connection::take_notices`], dropped by a link.
    pub(crate) notices: Option<Arc<dyn phase7::NoticeSink>>,
}

/// One connection to a daemon after the hello exchange.
pub struct Connection {
    chan: Chan,
    wire: Wire,
    server: ServerInfo,
    hello: HelloOptions,
    opts: Options,
    /// Opened unpaired (Phase 6, 7.3): only `PairRequest` may be sent.
    unpaired: bool,
    /// Unprompted Phase 6 notices seen while waiting for replies.
    notices: Vec<phase6::DaemonNotice>,
    /// The reader of a connection that carries plugin channels without an
    /// attachment (mobile spec 18.1); `None` until the first one opens.
    pump: Option<phase7::Pump>,
    /// The call number of the last `PanePeek`.
    peek_call: u32,
    /// The call number of the last `MoveIn` or `RaiseView`.
    call: u32,
    /// The last `SessionShown` that arrived while another reply was
    /// awaited (feature `SHOWN`), for [`Connection::tree_and_shown`].
    shown: Option<Vec<ShownSession>>,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("server", &self.server)
            .field("hello", &self.hello)
            .finish_non_exhaustive()
    }
}

impl Connection {
    /// Runs the hello exchange on a transport (spec 6.3), with the default
    /// [`Timing`].
    pub fn open(t: Box<dyn Transport>, h: HelloOptions) -> Result<Self, ClientError> {
        Self::open_with(t, h, Timing::default())
    }

    /// [`Connection::open`] with explicit timers.
    pub fn open_with(
        t: Box<dyn Transport>,
        h: HelloOptions,
        timing: Timing,
    ) -> Result<Self, ClientError> {
        Self::open_held(t, h, timing, &|| false)
    }

    /// [`Connection::open_with`] whose hello timer `hold` can stop.
    fn open_held(
        t: Box<dyn Transport>,
        h: HelloOptions,
        timing: Timing,
        hold: &dyn Fn() -> bool,
    ) -> Result<Self, ClientError> {
        let mut chan = Chan::new();
        let mut wire = Wire::start(t, &mut chan)?;
        let server = wire.handshake(&chan, &h, timing.hello, hold)?;
        Ok(Self {
            chan,
            wire,
            server,
            hello: h,
            opts: Options {
                timing,
                dialer: None,
                engine: crabitty_vt_core::Config::default(),
                blobs: Arc::new(BlobCache::new(blobs::DEFAULT_CAPACITY)),
                events: None,
                notices: None,
            },
            unpaired: false,
            notices: Vec::new(),
            pump: None,
            peek_call: 0,
            call: 0,
            shown: None,
        })
    }

    /// Dials with `d` and runs the hello exchange; an attachment made from
    /// this connection reconnects through `d` (spec 6.10, 6.11).
    pub fn dial(
        d: Arc<dyn Dialer>,
        mut h: HelloOptions,
        timing: Timing,
    ) -> Result<Self, ClientError> {
        if d.guest_of().is_some() {
            h.features &= FOREIGN_OFFER;
        }
        let t = d.dial().map_err(ClientError::Transport)?;
        let mut c = Self::open_held(t, h, timing, &|| d.awaiting_user())?;
        c.opts.dialer = Some(d);
        let engine = std::mem::take(&mut c.opts.engine);
        c.set_engine_config(engine);
        Ok(c)
    }

    /// Sets the dialer an attachment reconnects with. A dialer of another
    /// account's service also narrows what every reconnect offers
    /// ([`FOREIGN_OFFER`]).
    pub fn set_dialer(&mut self, d: Arc<dyn Dialer>) {
        if d.guest_of().is_some() {
            self.hello.features &= FOREIGN_OFFER;
        }
        self.opts.dialer = Some(d);
        let engine = std::mem::take(&mut self.opts.engine);
        self.set_engine_config(engine);
    }

    /// The other account whose session this connection reaches (its
    /// dialer's [`Dialer::guest_of`]); `None` for one's own daemon.
    #[must_use]
    pub fn guest_of(&self) -> Option<String> {
        self.opts.dialer.as_ref().and_then(|d| d.guest_of())
    }

    /// The engine configuration the mirrors of an attachment get (tests).
    #[doc(hidden)]
    #[must_use]
    pub fn engine_config(&self) -> &crabitty_vt_core::Config {
        &self.opts.engine
    }

    /// Sets this client's engine configuration (the policies that stay the
    /// client's own in a mirror, spec 6.5). On another account's session
    /// the mirrors refuse OSC 52 writes and reads whatever `c` says: that
    /// session's programs never reach this account's clipboard.
    pub fn set_engine_config(&mut self, mut c: crabitty_vt_core::Config) {
        if self.guest_of().is_some() {
            c.clipboard = crabitty_vt_core::config::ClipboardPolicy {
                write: crabitty_vt_core::config::ClipboardAccess::Deny,
                read: crabitty_vt_core::config::ClipboardAccess::Deny,
            };
        }
        self.opts.engine = c;
    }

    /// Shares a process-wide blob cache (spec 6.7).
    pub fn set_blob_cache(&mut self, c: Arc<BlobCache>) {
        self.opts.blobs = c;
    }

    /// Where `transport.lost` and `transport.restored` go (spec 12.3).
    pub fn set_transport_events(&mut self, e: Arc<dyn TransportEvents>) {
        self.opts.events = Some(e);
    }

    /// What the daemon said in its hello.
    #[must_use]
    pub fn server(&self) -> &ServerInfo {
        &self.server
    }

    /// `ListSessions` (spec 8.1 `ls`). Names are sanitised.
    pub fn list(&mut self, dormant: bool) -> Result<Vec<SessionInfo>, ClientError> {
        match self.control(ControlMsg::ListSessions { dormant })? {
            ControlMsg::SessionList { mut sessions } => {
                for s in &mut sessions {
                    s.name = text::sanitize(&s.name, text::NAME_MAX);
                }
                Ok(sessions)
            }
            _ => Err(ClientError::Protocol(
                crabitty_session_proto::ProtoError::Malformed("reply"),
            )),
        }
    }

    /// The tree of the sessions this connection may list, with their tabs,
    /// panes and parked panes (`TreeRequest`, feature `OVERVIEW`); from a
    /// daemon without the overview, its flat list (`ListSessions`).
    /// `dormant` includes dormant sessions (a daemon gives a connection
    /// from another account none). Works before an attachment, as
    /// [`Connection::list`] does. Every string is cleaned of control and
    /// bidirectional characters.
    ///
    /// # Errors
    /// The daemon's `Error` ([`ClientError::Daemon`]: `Limited` over its
    /// rate of 2 a second), or what [`Connection::control`] returns.
    pub fn tree(&mut self, dormant: bool) -> Result<TreeAnswer, ClientError> {
        if self.server.features & features::OVERVIEW == 0 {
            return self.list(dormant).map(TreeAnswer::Flat);
        }
        match self.control(ControlMsg::TreeRequest { dormant })? {
            ControlMsg::SessionTree {
                mut sessions,
                truncated,
            } => {
                for s in &mut sessions {
                    s.sanitize();
                }
                Ok(TreeAnswer::Tree(sessions, truncated))
            }
            _ => Err(ClientError::Protocol(
                crabitty_session_proto::ProtoError::Malformed("reply"),
            )),
        }
    }

    /// The visible screens of `pane` of `session`, without attaching
    /// (`PanePeek`, feature `OVERVIEW`); [`mirror::preview_terminal`]
    /// turns the container into a terminal to show. Works before an
    /// attachment.
    ///
    /// # Errors
    /// [`ClientError::Unsupported`] with [`NO_PREVIEW`] from a daemon
    /// without the overview (nothing is sent); the daemon's `Error`
    /// ([`ClientError::Daemon`]: `NotFound` for a pane or session this
    /// connection may not see, `Limited` over 10 a second, `Limit` for a
    /// screen too large to send); a protocol error for an answer about
    /// another call or pane.
    pub fn peek(&mut self, session: SessionId, pane: PaneId) -> Result<Peeked, ClientError> {
        if self.server.features & features::OVERVIEW == 0 {
            return Err(ClientError::Unsupported(NO_PREVIEW));
        }
        self.peek_call = self.peek_call.wrapping_add(1);
        let call = self.peek_call;
        let mut answer = self.control(ControlMsg::PanePeek {
            call,
            session,
            pane,
        })?;
        // The late answer of an earlier peek that timed out here is not
        // this call's: it is skipped.
        let deadline = Instant::now() + self.opts.timing.request;
        while matches!(answer, ControlMsg::PanePeeked { call: got, .. } if got != call) {
            answer = self.await_reply(|m| matches!(m, ControlMsg::PanePeeked { .. }), deadline)?;
        }
        match answer {
            ControlMsg::PanePeeked {
                call: got,
                pane: shown,
                instance,
                cols,
                rows,
                container,
            } if got == call && shown == pane => Ok(Peeked {
                pane,
                instance,
                cols,
                rows,
                container,
            }),
            _ => {
                let e = crabitty_session_proto::ProtoError::Malformed("a peek of another pane");
                // A reply nobody here asked about breaks the protocol.
                self.wire.violation(&e);
                Err(ClientError::Protocol(e))
            }
        }
    }

    /// The next call number of a `MoveIn` or `RaiseView` (never 0).
    fn next_call(&mut self) -> u32 {
        self.call = self.call.wrapping_add(1).max(1);
        self.call
    }

    /// [`Connection::tree`], and from a daemon with `SHOWN` the views of
    /// the sessions it sends right after the tree (`SessionShown`), waited
    /// for at most [`SHOWN_WAIT`]. `None` for the views from a daemon
    /// without the feature, with the flat list of a daemon without the
    /// overview, and when they did not come in time (the connection stays
    /// usable; a late list is not taken for the next tree's).
    ///
    /// # Errors
    /// As [`Connection::tree`].
    pub fn tree_and_shown(
        &mut self,
        dormant: bool,
    ) -> Result<(TreeAnswer, Option<Vec<ShownSession>>), ClientError> {
        self.shown = None;
        let tree = self.tree(dormant)?;
        if !matches!(tree, TreeAnswer::Tree(..)) || self.server.features & features::SHOWN == 0 {
            return Ok((tree, None));
        }
        if let Some(s) = self.shown.take() {
            return Ok((tree, Some(s)));
        }
        let deadline = Instant::now() + SHOWN_WAIT.min(self.opts.timing.request);
        let shown =
            match self.await_reply(|m| matches!(m, ControlMsg::SessionShown { .. }), deadline) {
                Ok(ControlMsg::SessionShown { sessions }) => Some(sessions),
                Ok(_) | Err(ClientError::Timeout) => None,
                Err(e) => return Err(e),
            };
        Ok((tree, shown))
    }

    /// Brings a session, a tab or a pane of this daemon into the session
    /// `into` names (`MoveIn`, feature `MOVE_IN`): on a connection that is
    /// not attached, `MoveInto::Session` (the command line's form; the
    /// daemon asks for the right to manage). Ids are the daemon's. The
    /// outcome's texts are cleaned. The late answer of an earlier call that
    /// timed out here is skipped.
    ///
    /// # Errors
    /// [`ClientError::Unsupported`] with [`NO_MOVE_IN`] from a daemon
    /// without the feature (nothing is sent; a peer from another account
    /// never has it), and with [`NO_PANE_MOVES`] for a pane that arrives
    /// as a tab (`MoveWhat::PaneAsTab`) or a tab that lands at a place
    /// (`MoveWhat::TabAt`) from a daemon without `PANE_MOVES`; what
    /// [`Connection::control`] returns otherwise.
    pub fn move_in(
        &mut self,
        into: MoveInto,
        what: MoveWhat,
        select: bool,
        confirmed: bool,
    ) -> Result<MoveOutcome, ClientError> {
        if self.unpaired {
            return Err(ClientError::Unsupported(phase6::UNPAIRED));
        }
        if self.server.features & features::MOVE_IN == 0 {
            return Err(ClientError::Unsupported(NO_MOVE_IN));
        }
        if matches!(what, MoveWhat::PaneAsTab { .. } | MoveWhat::TabAt { .. })
            && self.server.features & features::PANE_MOVES == 0
        {
            return Err(ClientError::Unsupported(NO_PANE_MOVES));
        }
        let call = self.next_call();
        let m = ControlMsg::MoveIn {
            call,
            into,
            what,
            select,
            confirmed,
        };
        crabitty_session_proto::check_message(
            &Message::Control(m.clone()),
            self.wire.decoder.limits(),
        )
        .map_err(ClientError::Protocol)?;
        let expect: fn(&ControlMsg) -> bool = |m| matches!(m, ControlMsg::MovedIn { .. });
        let deadline = Instant::now() + self.opts.timing.request;
        let mut answer = self.exchange(m, expect, deadline)?;
        while matches!(answer, ControlMsg::MovedIn { call: got, .. } if got != call) {
            answer = self.await_reply(expect, deadline)?;
        }
        match answer {
            ControlMsg::MovedIn { outcome, .. } => Ok(clean_move_outcome(outcome)),
            _ => Err(ClientError::Protocol(
                crabitty_session_proto::ProtoError::Malformed("reply"),
            )),
        }
    }

    /// Asks the daemon to bring the window of `client` that shows
    /// `session` to the front (`RaiseView`, feature `SHOWN`), with the
    /// asking window's activation token (left out unless it is 1 to 256
    /// bytes of printable ASCII) and the tab and pane to show. `true`: the
    /// daemon passed it on; `false`: it did not (no such client, or one
    /// that cannot be raised). The late answer of an earlier call that
    /// timed out here is skipped.
    ///
    /// # Errors
    /// [`ClientError::Unsupported`] with [`NO_SHOWN`] from a daemon
    /// without the feature (nothing is sent); what
    /// [`Connection::control`] returns otherwise.
    pub fn raise_view(
        &mut self,
        session: SessionId,
        client: crabitty_session_proto::ids::ClientId,
        token: Option<String>,
        focus: Option<(crabitty_session_proto::ids::TabId, PaneId)>,
    ) -> Result<bool, ClientError> {
        if self.unpaired {
            return Err(ClientError::Unsupported(phase6::UNPAIRED));
        }
        if self.server.features & features::SHOWN == 0 {
            return Err(ClientError::Unsupported(NO_SHOWN));
        }
        let call = self.next_call();
        let m = ControlMsg::RaiseView {
            call,
            session,
            client,
            token: token.filter(|t| crabitty_session_proto::shown::activation_token_ok(t)),
            focus,
        };
        crabitty_session_proto::check_message(
            &Message::Control(m.clone()),
            self.wire.decoder.limits(),
        )
        .map_err(ClientError::Protocol)?;
        let expect: fn(&ControlMsg) -> bool = |m| matches!(m, ControlMsg::RaiseDone { .. });
        let deadline = Instant::now() + self.opts.timing.request;
        let mut answer = self.exchange(m, expect, deadline)?;
        while matches!(answer, ControlMsg::RaiseDone { call: got, .. } if got != call) {
            answer = self.await_reply(expect, deadline)?;
        }
        match answer {
            ControlMsg::RaiseDone { sent, .. } => Ok(sent),
            _ => Err(ClientError::Protocol(
                crabitty_session_proto::ProtoError::Malformed("reply"),
            )),
        }
    }

    /// Ends every running session of this daemon that this connection may
    /// end: the daemon's list (dormant sessions are not running and are
    /// left), `KillSession` for each by its id, in the list's order, then
    /// the list again. A session the daemon refuses is reported with its
    /// reason (cleaned); one that had ended already counts as ended; a
    /// session that is in the second list and not the first appeared
    /// meanwhile and is left running. A failure that is not the daemon's
    /// answer (the connection lost, no answer in time) stops the pass: the
    /// sessions not asked about yet are reported as refused with it, and
    /// nothing is listed again. No new message: works with every daemon.
    ///
    /// # Errors
    /// The first list failed (what [`Connection::list`] returns).
    pub fn end_all(&mut self) -> Result<crabitty_core::session::EndAll, ClientError> {
        use crabitty_session_proto::msg::ErrorCode;
        let before = self.list(false)?;
        let known: std::collections::BTreeSet<SessionId> = before.iter().map(|s| s.id).collect();
        let mut out = crabitty_core::session::EndAll::default();
        let mut stopped: Option<String> = None;
        for s in before {
            if let Some(why) = &stopped {
                out.refused.push((s, why.clone()));
                continue;
            }
            match self.control(ControlMsg::KillSession {
                target: SessionTarget::Id(s.id),
            }) {
                Ok(_)
                | Err(ClientError::Daemon {
                    code: ErrorCode::NotFound,
                    ..
                }) => out.ended.push(s),
                Err(ClientError::Daemon { message, .. }) => out.refused.push((s, message)),
                Err(e) => {
                    let why = text::sanitize(&e.to_string(), text::MESSAGE_MAX);
                    out.refused.push((s, why.clone()));
                    stopped = Some(why);
                }
            }
        }
        if stopped.is_none()
            && let Ok(after) = self.list(false)
        {
            out.appeared = after
                .into_iter()
                .filter(|s| !known.contains(&s.id))
                .collect();
        }
        Ok(out)
    }

    /// Every running session of this daemon with the programs that run in
    /// it and, from a daemon with `SHOWN`, who shows it: the tree
    /// ([`Connection::tree_and_shown`]), or from a daemon without the
    /// overview its list (no programs). Dormant sessions are left out.
    /// Blocks for at most the request timer for the tree and
    /// [`SHOWN_WAIT`] for the views.
    ///
    /// # Errors
    /// As [`Connection::tree`].
    pub fn summaries(
        &mut self,
    ) -> Result<Vec<crabitty_core::session::SessionSummary>, ClientError> {
        use crabitty_core::session::SessionSummary;
        let (tree, shown) = self.tree_and_shown(false)?;
        Ok(match tree {
            TreeAnswer::Tree(sessions, _) => sessions
                .into_iter()
                .filter(|s| !s.info.dormant)
                .map(|s| {
                    let mut programs: Vec<String> = Vec::new();
                    let panes = s.tabs.iter().flat_map(|t| t.panes.iter()).chain(&s.parked);
                    for p in panes {
                        if p.running == Some(true)
                            && !p.exited
                            && !p.program.is_empty()
                            && !programs.contains(&p.program)
                        {
                            programs.push(p.program.clone());
                        }
                    }
                    let views = shown.as_ref().map(|all| {
                        all.iter()
                            .find(|v| v.session == s.info.id)
                            .map(|v| v.views.clone())
                            .unwrap_or_default()
                    });
                    SessionSummary {
                        info: s.info,
                        programs,
                        views,
                    }
                })
                .collect(),
            TreeAnswer::Flat(list) => list
                .into_iter()
                .filter(|s| !s.dormant)
                .map(SessionSummary::from_info)
                .collect(),
        })
    }

    /// `SharingStatusRequest` (feature `SHARING`; admin only): the shared
    /// socket's state and the other accounts attached through it, each
    /// named by the system's own identifier. A daemon that negotiated
    /// `ACCOUNT_IDS` answers `SharingStatus2`; an older one `SharingStatus`,
    /// whose accounts are taken by uid. A daemon that negotiated
    /// `SHARE_APPLIED` as well answers `SharingStatus3`, which also says
    /// which list it applied last; the earlier answers give
    /// [`ListApplied::Unknown`]. Paths, reasons and session names are
    /// sanitised; a security identifier is in its text form (the codec
    /// refused any other).
    pub fn sharing_status(
        &mut self,
    ) -> Result<
        (
            ShareSocket,
            Vec<crabitty_session_proto::sharing::ShareAccountById>,
            ListApplied,
        ),
        ClientError,
    > {
        let reply = self.control(ControlMsg::SharingStatusRequest)?;
        let (socket, mut accounts, applied) = match reply {
            ControlMsg::SharingStatus3 {
                socket,
                accounts,
                applied,
            } => (socket, accounts, ListApplied::of(applied)),
            ControlMsg::SharingStatus2 { socket, accounts } => {
                (socket, accounts, ListApplied::Unknown)
            }
            ControlMsg::SharingStatus { socket, accounts } => (
                socket,
                accounts.into_iter().map(Into::into).collect(),
                ListApplied::Unknown,
            ),
            _ => {
                return Err(ClientError::Protocol(
                    crabitty_session_proto::ProtoError::Malformed("reply"),
                ));
            }
        };
        let socket = match socket {
            ShareSocket::Off => ShareSocket::Off,
            ShareSocket::Listening { path } => ShareSocket::Listening {
                path: text::sanitize(&path, 1024),
            },
            ShareSocket::Failed { reason } => ShareSocket::Failed {
                reason: text::sanitize(&reason, 256),
            },
        };
        for a in &mut accounts {
            for x in &mut a.attached {
                x.session = text::sanitize(&x.session, text::NAME_MAX);
            }
        }
        Ok((socket, accounts, applied))
    }

    /// A request of spec 6.4 that has one reply, and its reply: the
    /// control-only requests, the session commands (`DetachClients`,
    /// `KillSession`, `RenameSession`, `KillServer`, `Resurrect`, a
    /// detached `NewSession`), `ListSessions`, `ListProfiles` and
    /// `WatchRequest`. `Error` becomes [`ClientError::Daemon`]. A request
    /// whose feature was not negotiated is refused without sending.
    pub fn control(&mut self, c: ControlRequest) -> Result<ControlReply, ClientError> {
        let wait = self.opts.timing.request;
        self.control_within(c, wait)
    }

    /// [`Connection::control`], waiting up to `wait` for the reply instead
    /// of the request timer: for a request the daemon answers late on
    /// purpose (a close that gives the programs a grace).
    pub fn control_within(
        &mut self,
        c: ControlRequest,
        wait: Duration,
    ) -> Result<ControlReply, ClientError> {
        let Some(expect) = reply_of(&c) else {
            return Err(ClientError::Unsupported("not a request with one reply"));
        };
        if self.unpaired && !matches!(c, ControlMsg::PairRequest { .. }) {
            return Err(ClientError::Unsupported(phase6::UNPAIRED));
        }
        let mut probe = Message::Control(c.clone());
        let negotiated = probe.feature_negotiated(self.server.features);
        secrets::wipe(&mut probe);
        if !negotiated {
            return Err(ClientError::Unsupported(match phase6::Feature::of(&c) {
                Some(f) => f.not_granted(),
                None => "the session daemon does not offer this",
            }));
        }
        // What the writer would drop is refused here, not sent and waited
        // for.
        phase6::precheck(&c, self.wire.decoder.limits(), self.server.max_frame)
            .map_err(ClientError::Protocol)?;
        let deadline = Instant::now() + wait;
        self.exchange(c, expect, deadline)
    }

    /// Sends `c` and waits until `deadline` for the reply `expect`
    /// accepts. `Error` becomes [`ClientError::Daemon`], `Bye` a closed
    /// transport, the reply of another request a protocol violation; the
    /// daemon's unprompted Phase 6 notices are kept for
    /// [`Connection::take_notices`]; other messages are not for this
    /// request.
    pub(crate) fn exchange(
        &mut self,
        c: ControlMsg,
        expect: fn(&ControlMsg) -> bool,
        deadline: Instant,
    ) -> Result<ControlMsg, ClientError> {
        self.wire.control(c);
        self.await_reply(expect, deadline)
    }

    /// Waits until `deadline` for the reply `expect` accepts, as
    /// [`Connection::exchange`] does after sending.
    fn await_reply(
        &mut self,
        expect: fn(&ControlMsg) -> bool,
        deadline: Instant,
    ) -> Result<ControlMsg, ClientError> {
        loop {
            let m = self.next(deadline)?;
            let Message::Control(m) = m else { continue };
            if let ControlMsg::Error { code, message, .. } = m {
                return Err(ClientError::Daemon {
                    code,
                    message: text::sanitize(&message, text::MESSAGE_MAX),
                });
            }
            if let ControlMsg::Bye { reason } = m {
                self.wire.kill();
                return Err(ClientError::Transport(TransportError::Io(
                    std::io::Error::new(
                        std::io::ErrorKind::ConnectionAborted,
                        format!(
                            "the session daemon closed the connection ({})",
                            crate::bye_words(reason)
                        ),
                    ),
                )));
            }
            if expect(&m) {
                return Ok(m);
            }
            // Who shows the sessions follows a tree: kept for the caller
            // that asks (`tree_and_shown`), never an error.
            if let ControlMsg::SessionShown { sessions } = m {
                self.shown = Some(sessions);
                continue;
            }
            // Whether the daemon could read its config file, told again
            // when it changes after `config_problem` asked.
            if let ControlMsg::ConfigState { problem } = m {
                self.server.config_problem = clean_config_problem(problem);
                continue;
            }
            if is_reply(&m) {
                let e = crabitty_session_proto::ProtoError::Malformed("a reply of another request");
                self.wire.violation(&e);
                return Err(ClientError::Protocol(e));
            }
            if let Some(n) = phase6::notice(&m) {
                if let Some(sink) = self.opts.notices.clone() {
                    self.deliver_notice(&sink, n)?;
                } else {
                    if self.notices.len() >= phase6::NOTICES_MAX {
                        self.notices.remove(0);
                    }
                    self.notices.push(n);
                }
            }
            // Anything else (notices, a `Pong`) is not for this request.
        }
    }

    /// Whether the daemon could read its config file (feature
    /// `CONFIG_STATE`): `None` when it runs with what the file says, else
    /// one sentence for a person. The daemon tells this connection again
    /// whenever that changes ([`ServerInfo::config_problem`] keeps the
    /// last word; an attached session's link takes over from there,
    /// [`AttachedSession::watch_config`]). An older daemon:
    /// [`ClientError::Unsupported`].
    pub fn config_problem(&mut self) -> Result<Option<String>, ClientError> {
        match self.control(ControlMsg::ConfigWatch)? {
            ControlMsg::ConfigState { problem } => {
                self.server.config_problem = clean_config_problem(problem);
                Ok(self.server.config_problem.clone())
            }
            _ => Err(ClientError::Protocol(
                crabitty_session_proto::ProtoError::Malformed("a reply of another request"),
            )),
        }
    }

    /// Asks for the daemon's events for display (feature `EVENTS`; spec
    /// 12.3); [`Connection::next_event`] receives them. An empty filter
    /// unsubscribes.
    pub fn subscribe_events(&mut self, filter: Vec<String>) -> Result<(), ClientError> {
        if self.unpaired {
            return Err(ClientError::Unsupported(phase6::UNPAIRED));
        }
        if self.server.features & features::EVENTS == 0 {
            return Err(ClientError::Unsupported(
                "the session daemon does not offer events",
            ));
        }
        let m = ControlMsg::EventsSubscribe { filter };
        crabitty_session_proto::check_message(
            &Message::Control(m.clone()),
            self.wire.decoder.limits(),
        )
        .map_err(ClientError::Protocol)?;
        self.wire.control(m);
        Ok(())
    }

    /// As [`Connection::subscribe_events`], but waits for the daemon's
    /// answer (`Done`, or its `Error`: `Unsupported` without an event bus,
    /// `Forbidden` for a peer that may not manage it), so the connection
    /// can carry other requests afterwards. Events that arrive while
    /// another request is answered are not kept: a caller that waits for
    /// one event subscribes first, then waits with
    /// [`Connection::next_event`] (supporter-services 15: the pairing
    /// dialogs wait for `device.paired`).
    pub fn watch_events(&mut self, filter: Vec<String>) -> Result<(), ClientError> {
        if self.unpaired {
            return Err(ClientError::Unsupported(phase6::UNPAIRED));
        }
        if self.server.features & features::EVENTS == 0 {
            return Err(ClientError::Unsupported(
                "the session daemon does not offer events",
            ));
        }
        let m = ControlMsg::EventsSubscribe { filter };
        crabitty_session_proto::check_message(
            &Message::Control(m.clone()),
            self.wire.decoder.limits(),
        )
        .map_err(ClientError::Protocol)?;
        let deadline = Instant::now() + self.opts.timing.request;
        self.exchange(m, |r| matches!(r, ControlMsg::Done), deadline)
            .map(drop)
    }

    /// The next event's 12.1 JSON (untrusted text), waiting at most
    /// `timeout`; `None` when none arrived in time.
    /// While it waits it sends a `Ping` every [`Timing::ping_after`], so
    /// the daemon keeps a quiet subscriber (spec 6.11).
    pub fn next_event(&mut self, timeout: Duration) -> Result<Option<String>, ClientError> {
        let deadline = Instant::now() + timeout;
        let mut nonce = 0u64;
        loop {
            let step = (Instant::now() + self.opts.timing.ping_after).min(deadline);
            match self.next(step) {
                Ok(Message::Control(ControlMsg::EventNotice { json })) => return Ok(Some(json)),
                Ok(Message::Control(ControlMsg::Bye { .. })) => {
                    self.wire.kill();
                    return Err(ClientError::Transport(TransportError::Io(wire::eof())));
                }
                // With a notice sink, notices reach it here too (18.4).
                Ok(Message::Control(m)) => {
                    if let (Some(sink), Some(n)) = (self.opts.notices.clone(), phase6::notice(&m)) {
                        self.deliver_notice(&sink, n)?;
                    }
                }
                Ok(_) => {}
                Err(ClientError::Timeout) if Instant::now() < deadline => {
                    nonce = nonce.wrapping_add(1);
                    self.wire.control(ControlMsg::Ping { nonce });
                }
                Err(ClientError::Timeout) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }

    /// The next message; a decoder error closes the connection with
    /// `Error{Protocol}` (spec 6.13).
    fn next(&mut self, deadline: Instant) -> Result<Message, ClientError> {
        // A connection with unattached channels reads through its pump,
        // which keeps the channels' messages and hands over the rest.
        if let Some(p) = &self.pump {
            return p.next(deadline);
        }
        match self.wire.next_message(&self.chan, deadline) {
            Err(ClientError::Protocol(e)) => {
                self.wire.violation(&e);
                Err(ClientError::Protocol(e))
            }
            r => r,
        }
    }

    /// Attaches; the result reconnects by itself when the connection has a
    /// [`Dialer`] (spec 6.10, 6.11). The layout document of `Attached` is
    /// validated; an invalid one fails the attach.
    pub fn attach(
        mut self,
        r: AttachRequest,
        waker: Arc<dyn Waker>,
    ) -> Result<AttachedSession, ClientError> {
        if self.unpaired {
            return Err(ClientError::Unsupported(phase6::UNPAIRED));
        }
        if self.pump.is_some() {
            return Err(ClientError::Unsupported(phase7::CHANNELS_THEN_ATTACH));
        }
        let mut params = r.params;
        params.resume = None;
        if params.resume_token == [0; 16] {
            params.resume_token = random_token()?;
        }
        if params.view == crabitty_session_proto::msg::ViewMode::Independent
            && self.server.features & features::INDEPENDENT_VIEW == 0
        {
            return Err(ClientError::Unsupported(
                "the session daemon does not offer an independent view",
            ));
        }
        if r.detach_others
            && let AttachKind::Existing(target) = &r.kind
        {
            self.control(ControlMsg::DetachClients {
                target: target.clone(),
                all_but_me: true,
            })?;
        }
        let m = match r.kind {
            AttachKind::Existing(target) => ControlMsg::Attach {
                target,
                params: params.clone(),
            },
            AttachKind::New { name, launch, size } => ControlMsg::NewSession {
                name,
                launch,
                size,
                attach: Some(params.clone()),
            },
        };
        crabitty_session_proto::check_message(
            &Message::Control(m.clone()),
            self.wire.decoder.limits(),
        )
        .map_err(ClientError::Protocol)?;
        self.wire.control(m);
        let deadline = Instant::now() + self.opts.timing.request;
        let (attached, stray) = link::await_attached(&mut self.wire, &self.chan, deadline)?;
        AttachedSession::start(
            link::Start {
                chan: self.chan,
                wire: self.wire,
                server: self.server,
                hello: self.hello,
                opts: self.opts,
                params,
                attached,
                stray,
            },
            waker,
        )
    }
}

/// A random resume token (spec 3.4).
fn random_token() -> Result<[u8; 16], ClientError> {
    let mut t = [0u8; 16];
    getrandom::getrandom(&mut t).map_err(|_| {
        ClientError::Transport(TransportError::Io(std::io::Error::other(
            "no random source for the resume token",
        )))
    })?;
    Ok(t)
}

/// The reply a request expects, when it is a request with one reply
/// (`Dial` is not one: its connection becomes a splice, see
/// [`DialDialer`]).
pub(crate) fn reply_of(c: &ControlMsg) -> Option<fn(&ControlMsg) -> bool> {
    use ControlMsg as C;
    Some(match c {
        C::ListSessions { .. } => |m| matches!(m, C::SessionList { .. }),
        // A revived session is named in its reply, as a created one is.
        C::NewSession { attach: None, .. } | C::Resurrect { .. } => {
            |m| matches!(m, C::Created { .. })
        }
        C::ListProfiles => |m| matches!(m, C::Profiles { .. }),
        C::WatchRequest(_) => |m| matches!(m, C::WatchGranted(_)),
        C::HookCall { .. } => |m| matches!(m, C::HookReply { .. }),
        C::IdentityRequest => |m| matches!(m, C::IdentityKey { .. }),
        C::RelayStatus => |m| matches!(m, C::RelayStatusReply(_)),
        C::VerifyLog => |m| matches!(m, C::LogVerdict(_)),
        C::TmuxPane { .. } => |m| matches!(m, C::TmuxPaneIs { .. }),
        C::WhereAmI => |m| matches!(m, C::Here { .. } | C::Nowhere),
        C::SharingStatusRequest => |m| matches!(m, C::SharingStatus { .. } | C::SharingStatus2 { .. } | C::SharingStatus3 { .. }),
        C::TreeRequest { .. } => |m| matches!(m, C::SessionTree { .. }),
        C::PanePeek { .. } => |m| matches!(m, C::PanePeeked { .. }),
        // Programs that drive sessions (feature AUTOMATION). The calls
        // (`PaneCapture2`, `PaneInput`) go through `send_call`, and a
        // screen watch is answered with a stream, not one reply.
        C::ManageLayout { .. } => |m| matches!(m, C::ManageDone { .. }),
        C::TreeRequest2 { .. } => |m| matches!(m, C::SessionTree2 { .. }),
        C::NewSession2 { .. } => |m| matches!(m, C::Created2 { .. }),
        C::ForgetDormant { .. } => |m| matches!(m, C::ForgetDone { .. }),
        // A window as a session (feature CLIENT_ENV).
        C::NewSessionLayout { .. } | C::NewSessionLayout2 { .. } | C::BreakTab { .. } => {
            |m| matches!(m, C::SessionBuilt { .. })
        }
        C::ClientEnv { .. } => |m| matches!(m, C::Done),
        C::DetachClients { .. }
        | C::KillSession { .. }
        | C::KillIdleSession { .. }
        | C::RenameSession { .. }
        | C::KillServer { .. }
        | C::WatchInstall { .. }
        | C::Unwatch { .. }
        | C::UnwatchHost { .. }
        | C::RelayEnroll { .. }
        | C::NotifyTest { .. }
        | C::SecretSet { .. }
        | C::SecretDelete { .. }
        | C::TmuxAdopt { .. }
        | C::SetSizePolicy { .. }
        // Phase 6 (supporter-services spec 6.4).
        | C::InviteCancel { .. }
        | C::JoinDeposit { .. }
        | C::DeviceAdd { .. }
        | C::DeviceSet { .. }
        | C::DeviceRevoke { .. }
        | C::RotateDeviceKey { .. }
        | C::PushTarget { .. }
        | C::ServiceSet { .. }
        | C::ServiceClear { .. }
        | C::GrantDeposit { .. }
        // J2.
        | C::SyncNow
        | C::SyncRotate
        // J3.
        | C::SyncJoin { .. }
        | C::RotateRoute
        // Phase 7 (mobile spec 18.2).
        | C::DeviceLeave => |m| matches!(m, C::Done),
        C::SyncInvite => |m| matches!(m, C::SyncInviteUri { .. }),
        // After Phase 6.
        C::KnownDaemons => |m| matches!(m, C::KnownDaemonsReply { .. }),
        C::RotateOwnKey { .. } => |m| matches!(m, C::OwnKeyRotation { .. }),
        C::BrokerLinkStatus => |m| matches!(m, C::BrokerLinkStatusReply { .. }),
        C::JoinMint { .. } => |m| matches!(m, C::JoinMinted { .. }),
        C::PairVia { .. } => |m| matches!(m, C::PairedVia { .. } | C::PairViaCheck { .. }),
        C::RotateDaemonKey { .. } => |m| matches!(m, C::DaemonKeyRotation { .. }),
        C::SyncRecovery => |m| matches!(m, C::RecoveryCode { .. }),
        C::PairRequest { .. } | C::EnrollOverSsh { .. } => |m| matches!(m, C::Paired { .. }),
        C::InviteCreate { .. } => |m| matches!(m, C::Invitation { .. }),
        C::DeviceProof { .. } => |m| matches!(m, C::Proof { .. }),
        C::DevicesList => |m| matches!(m, C::Devices { .. }),
        C::EnrollNonce => |m| matches!(m, C::Nonce { .. }),
        C::WatchPaired { .. } => |m| matches!(m, C::WatchPairedGranted { .. }),
        C::TicketRenew => |m| matches!(m, C::TicketIssued { .. }),
        C::IdentityRequest2 { .. } => |m| matches!(m, C::IdentityKey { .. }),
        C::DaemonInfo => |m| matches!(m, C::DaemonInfoReply { .. }),
        C::ServiceStatus { .. } => |m| matches!(m, C::ServiceStatusReply { .. }),
        C::GrantNeeds => |m| matches!(m, C::GrantNeedsReply { .. }),
        C::SyncStatus => |m| matches!(m, C::SyncStatusReply(_)),
        C::JoinFetch { .. } => |m| matches!(m, C::JoinWrap { .. }),
        C::ManagedApply { .. } => |m| matches!(m, C::ManagedApplied { .. }),
        // Whether the daemon could read its config file (also sent
        // unprompted later, so it is no reply in `is_reply`).
        C::ConfigWatch => |m| matches!(m, C::ConfigState { .. }),
        _ => return None,
    })
}

/// A `ConfigState`'s sentence as a client keeps it: cleaned, within the
/// message cap.
pub(crate) fn clean_config_problem(p: Option<String>) -> Option<String> {
    p.map(|t| text::sanitize(&t, text::MESSAGE_MAX))
}

/// Whether `m` is the reply of some request (a reply nobody asked for is a
/// protocol error).
fn is_reply(m: &ControlMsg) -> bool {
    use ControlMsg as C;
    matches!(
        m,
        C::SessionList { .. }
            | C::Created { .. }
            | C::Profiles { .. }
            | C::WatchGranted(_)
            | C::HookReply { .. }
            | C::IdentityKey { .. }
            | C::RelayStatusReply(_)
            | C::LogVerdict(_)
            | C::TmuxPaneIs { .. }
            | C::Here { .. }
            | C::Nowhere
            | C::SharingStatus { .. }
            | C::SharingStatus2 { .. }
            | C::SharingStatus3 { .. }
            | C::SessionTree { .. }
            | C::PanePeeked { .. }
            | C::ManageDone { .. }
            | C::SessionTree2 { .. }
            | C::Created2 { .. }
            | C::ForgetDone { .. }
            | C::SessionBuilt { .. }
            | C::Done
            | C::Attached { .. }
            // Phase 6.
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
            | C::ManagedApplied { .. }
            | C::PairedVia { .. }
            | C::PairViaCheck { .. }
            | C::DaemonKeyRotation { .. }
            | C::RecoveryCode { .. }
            | C::SyncInviteUri { .. }
            | C::KnownDaemonsReply { .. }
            | C::OwnKeyRotation { .. }
            | C::BrokerLinkStatusReply { .. }
            | C::JoinMinted { .. }
    )
}

/// The session id an [`AttachedSession`] reattaches to.
pub(crate) fn reattach_target(s: SessionId) -> SessionTarget {
    SessionTarget::Id(s)
}

/// Predictive local echo (Phase 8; spec 6.8). Only [`NoPrediction`] exists
/// in Phase 5; overlays never enter the mirror engine.
pub trait EchoPredictor: Send {
    /// Input bytes sent with `input_seq`.
    fn sent(&mut self, input_seq: u32, bytes: &[u8]);
    /// The daemon acknowledged input up to `input_ack`.
    fn acknowledged(&mut self, input_ack: u32);
}

/// No prediction (complete).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoPrediction;

impl EchoPredictor for NoPrediction {
    fn sent(&mut self, _: u32, _: &[u8]) {}
    fn acknowledged(&mut self, _: u32) {}
}

#[cfg(test)]
mod offer_tests {
    use super::*;

    /// Broken, this shows bring here offered to another account's daemon
    /// (a session would move between accounts), or who shows a session
    /// and the machine's figures not offered there (a guest's window
    /// would call that daemon older than it is).
    #[test]
    fn another_account_is_offered_the_views_and_figures_but_never_a_move() {
        assert_eq!(FOREIGN_OFFER & features::MOVE_IN, 0);
        assert_eq!(
            FOREIGN_OFFER & (features::SHOWN | features::HOST_STATS),
            features::SHOWN | features::HOST_STATS
        );
        // An own client offers all three.
        let own = HelloOptions::new(ClientKind::Gui, "0").features;
        let all = features::MOVE_IN | features::SHOWN | features::HOST_STATS;
        assert_eq!(own & all, all);
        // Pane moves inside the shared session are offered to another
        // account's daemon, and by an own client.
        assert_eq!(FOREIGN_OFFER & features::PANE_MOVES, features::PANE_MOVES);
        assert_eq!(own & features::PANE_MOVES, features::PANE_MOVES);
    }

    /// Broken, this shows a daemon's sentence passed to a window with its
    /// escape sequences, or a name over the name limit.
    #[test]
    fn a_move_s_texts_are_cleaned() {
        let o = clean_move_outcome(MoveOutcome::Done {
            session: SessionId(1),
            name: format!("a\x1b{}", "n".repeat(100)),
            tabs: Vec::new(),
            panes: Vec::new(),
            source_ended: false,
        });
        let MoveOutcome::Done { name, .. } = o else {
            panic!("not done");
        };
        assert!(!name.contains('\x1b') && name.len() <= text::NAME_MAX);
        assert_eq!(
            clean_move_outcome(MoveOutcome::Refused {
                code: crabitty_session_proto::msg::ErrorCode::Forbidden,
                text: "no\u{202E}".into(),
            }),
            MoveOutcome::Refused {
                code: crabitty_session_proto::msg::ErrorCode::Forbidden,
                text: "no".into(),
            }
        );
    }
}
