//! Every message of attach protocol version 1 (spec 6.4), with its fields.
//! Complete (WP-0); the field-by-field decisions are recorded in spec 26.2.
//!
//! Bodies are postcard with frozen structs: within a major version a
//! struct never changes; additions are new message kinds behind a feature
//! bit (spec 6.2). Kind numbers are assigned in `WIRE.md` by WP-PROTO and
//! never reused.
//!
//! Every string and list here is attacker-controlled on receipt. Caps are
//! stated on each field (the [`crate::text`] constants and [`Limits`]);
//! decoders refuse values over them and receivers sanitise text before
//! showing it.
//!
//! [`Limits`]: crate::Limits

use serde::{Deserialize, Serialize};

use crate::Lane;
use crate::automation::{
    CaptureWhat2, InputItem, ManageOp, PaneOnExit, ScreenEnd, ScreenPart, TreeSession2, WatchTarget,
};
use crate::command::{CommandRec, CommandState, MarkLevel, Refusal};
use crate::control::{
    CaptureWhat, ControlInfo, Gap, OutputPartial, ReadCursor, ReadStart, Rights, RowText, SendMode,
    TokenInfo, WaitFor, WaitResult,
};
use crate::features;
use crate::host_stats::HostSample;
use crate::ids::{
    ChanId, ClientId, DaemonEpoch, Instance, IntentId, PaneId, ResumeToken, SessionId, TabId,
};
use crate::intent::{Intent, IntentOutcome, Launch, SizePolicy};
use crate::layout::{LayoutDoc, PaneMetaDoc};
use crate::move_in::{MoveInto, MoveOutcome, MoveWhat};
use crate::overview::TreeSession;
use crate::sharing::{RosterEntry, ShareAccount, ShareAccountById, ShareSocket};
use crate::shown::ShownSession;
use crate::token::TokenValue;

// ------------------------------------------------------------------ shared

/// What kind of client connects (spec 6.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClientKind {
    /// The GUI.
    Gui,
    /// The in-terminal client.
    Tui,
    /// A control command (`ls`, `kill`, `hook`, `relay`, …).
    Ctl,
    /// A phone (Phase 7).
    Mobile,
    /// Tests.
    Test,
}

/// An attachment's role (spec 7.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Role {
    /// May type, send intents and write to plugin channels.
    #[default]
    ReadWrite,
    /// Watches only.
    ReadOnly,
}

/// Whether a client follows the session's active tab and focus (spec 5.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ViewMode {
    /// Shows the session's active tab and focus (default).
    #[default]
    Follow,
    /// Navigates on its own (feature `INDEPENDENT_VIEW`).
    Independent,
}

/// Which panes a client is streamed (spec 6.4, 7.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Subscription {
    /// Every pane of every tab (not parked panes, spec 5.7).
    #[default]
    All,
    /// The panes the client reports visible in [`Presence`].
    Visible,
    /// None until `Subscribe`.
    None,
}

/// A client's available area for panes, in cells (spec 5.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Area {
    /// Columns (1 to 4096).
    pub cols: u16,
    /// Rows (1 to 4096).
    pub rows: u16,
}

/// A clipboard selection (as `core::ClipboardKind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClipboardKind {
    /// The clipboard.
    Clipboard,
    /// The primary selection.
    Primary,
}

/// Names a session in a request (spec 8.2).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SessionTarget {
    /// The most recently used session (`attach` without `-t`).
    MostRecent,
    /// Exact name, else the unique name with this prefix (at most 64 B).
    Name(String),
    /// By id (`ls --json`).
    Id(SessionId),
}

/// A client's presence (spec 12.4): sent on change and at most every 5 s
/// while idle time grows. Never logged; never leaves the daemon.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Presence {
    /// The client's window (GUI) or outer terminal (in-terminal client) has
    /// focus.
    pub focused: bool,
    /// Milliseconds since the user's last input to this client.
    pub idle_ms: u64,
    /// The panes this client shows now (following clients: the active
    /// tab's panes); at most 1024.
    pub visible_panes: Vec<PaneId>,
    /// The tray band is expanded (previews are wanted, spec 5.7).
    pub tray_expanded: bool,
}

/// The parameters of an attachment, shared by `Attach` and `NewSession`.
/// `Debug` never shows the resume token (it is the only proof a resume
/// needs).
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AttachParams {
    /// Role asked for (a Phase 6 transport may lower it).
    pub role: Role,
    /// Follow or independent.
    pub view: ViewMode,
    /// Available area in cells.
    pub area: Area,
    /// Cell size in pixels, `(0, 0)` unknown.
    pub cell_px: (u16, u16),
    /// What is streamed.
    pub subscribe: Subscription,
    /// Presence at attach time.
    pub presence: Presence,
    /// Names this client's slot across reconnects (spec 3.4, 6.10).
    pub resume_token: ResumeToken,
    /// Present when resuming a dropped attachment (spec 6.10).
    pub resume: Option<Resume>,
}

impl std::fmt::Debug for AttachParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachParams")
            .field("role", &self.role)
            .field("view", &self.view)
            .field("area", &self.area)
            .field("cell_px", &self.cell_px)
            .field("subscribe", &self.subscribe)
            .field("presence", &self.presence)
            .field("resume_token", &"<redacted>")
            .field("resume", &self.resume)
            .finish()
    }
}

/// A resume attempt (spec 6.10).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Resume {
    /// The daemon epoch of the dropped attachment (must match).
    pub daemon_epoch: DaemonEpoch,
    /// The client id the daemon gave the dropped attachment.
    pub client: ClientId,
    /// What the client holds per mirrored pane (at most 1024).
    pub panes: Vec<ResumePane>,
    /// The last `input_seq` the client sent.
    pub input_seq: u32,
}

/// One mirrored pane in a [`Resume`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ResumePane {
    /// Pane.
    pub pane: PaneId,
    /// Instance the mirror holds.
    pub instance: Instance,
    /// Stream position applied.
    pub applied_seq: u64,
    /// `Terminal::digest` of the mirror.
    pub digest: u64,
}

/// One session in `SessionList` (spec 8.1 `ls`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Id.
    pub id: SessionId,
    /// Name.
    pub name: String,
    /// Tabs ("windows" in `ls`).
    pub tabs: u32,
    /// Panes, parked ones included.
    pub panes: u32,
    /// Session size.
    pub cols: u16,
    /// Session size.
    pub rows: u16,
    /// Size policy.
    pub policy: SizePolicy,
    /// Attached clients.
    pub clients: u32,
    /// Created (daemon wall clock, ms since the Unix epoch).
    pub created_ms: u64,
    /// Last attach or detach (ms), if ever attached.
    pub last_attached_ms: Option<u64>,
    /// Dormant: saved before a daemon restart, not running (spec 5.10).
    pub dormant: bool,
    /// An adopted tmux session (spec 11.1).
    pub tmux: bool,
    /// The last activity (ms since the Unix epoch): input to or output of
    /// any pane, an attach or a detach; `None` when the daemon does not
    /// know it.
    pub last_active_ms: Option<u64>,
    /// A pane runs a program other than its shell, or the daemon cannot
    /// tell for one (false for a dormant session).
    pub running: bool,
}

/// The daemon's configured limits of spec 4.5, for messages and pickers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LimitSummary {
    /// Sessions per daemon.
    pub sessions: u32,
    /// Panes per session (tabs and parked).
    pub panes_per_session: u32,
    /// Panes per daemon.
    pub panes: u32,
    /// Tabs per session.
    pub tabs_per_session: u32,
    /// Clients per session.
    pub clients_per_session: u32,
    /// Clients per daemon.
    pub clients: u32,
    /// Output ring per pane in bytes.
    pub output_ring: u64,
    /// History rows in an attach snapshot (`session.snapshot_history_rows`
    /// is the client's wish; this is the daemon's cap).
    pub snapshot_history_rows: u32,
}

/// Why a hello was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RefuseReason {
    /// No common major version.
    Version,
    /// The client cannot read the daemon's saved-state version and no
    /// down-conversion exists ("update the client", spec 4.4).
    SavedState,
    /// A daemon limit (connections, clients).
    Limit,
    /// The daemon is shutting down or upgrading.
    ShuttingDown,
    /// The peer is not allowed on this transport.
    Forbidden,
}

/// Why a connection ends (`Bye`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ByeReason {
    /// The client detached.
    Detach,
    /// Another client detached this one (`detach -a`, `attach -d`).
    Kicked,
    /// The session ended.
    SessionEnded,
    /// The daemon is exiting (`kill-server`, shutdown).
    ServerExit,
    /// A live upgrade hands over to a new daemon; resume.
    Upgrade,
    /// The peer stopped answering keepalives.
    Timeout,
    /// The same client resumed its slot on another connection (spec
    /// 6.10: a resume whose token matches a slot that is still bound takes
    /// it over). The client must not reconnect on its own.
    ResumedElsewhere,
}

/// An error code (`Error`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorCode {
    /// A protocol violation; the connection closes.
    Protocol,
    /// No such session, pane, plugin, channel or watch.
    NotFound,
    /// A name already in use.
    Exists,
    /// Refused for this client's role or transport.
    Forbidden,
    /// A limit of spec 4.5 or 6.13.
    Limit,
    /// A rate limit.
    Limited,
    /// Invalid arguments (a bad name, size, URL or policy).
    Invalid,
    /// Not available here (a tmux session's unsupported feature, a feature
    /// this daemon was built without, a Windows preview).
    Unsupported,
    /// A dependency failed (relay, secret store, tmux, plugin host).
    Failed,
    /// Timed out.
    Timeout,
}

/// What an `Error` refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorAbout {
    /// The connection or the request just sent (control-only requests are
    /// answered in order, so the request is implied).
    Request,
    /// A session.
    Session(SessionId),
    /// A pane.
    Pane(PaneId),
    /// A plugin channel.
    Channel(ChanId),
}

/// A snapshot's mode (spec 6.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SnapshotMode {
    /// Followed by `Output` records from its `seq`.
    Bytes,
    /// Screen mode: repeated snapshots, no records.
    Screens,
}

/// What a client asks for when subscribing (spec 6.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SubscribeMode {
    /// Byte mode when the conformance revisions match, else screen mode.
    #[default]
    Auto,
    /// Screen mode (feature `SCREEN_MODE`).
    Screens,
}

/// Why a pane's stream ends (`PaneGone`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GoneReason {
    /// The pane was closed.
    Closed,
    /// The pane was parked (parked panes are not streamed, spec 5.7).
    Parked,
    /// The client unsubscribed.
    Unsubscribed,
    /// An internal error ended the pane (spec 4.3).
    Failed,
}

/// A desktop-channel delivery to a client (spec 14.4).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Notification {
    /// The event's id (26-character ULID), for deduplication.
    pub event_id: String,
    /// Title (at most 256 B, sanitised by the daemon, untrusted).
    pub title: String,
    /// Body (at most 1 KiB, untrusted).
    pub body: String,
    /// 0 low, 1 normal, 2 critical.
    pub urgency: u8,
    /// Session it concerns, for activation.
    pub session: Option<SessionId>,
    /// Pane it concerns, for activation.
    pub pane: Option<PaneId>,
    /// Plugin that raised it (`ui.notify`, spec 16.1).
    pub plugin: Option<String>,
}

/// A question the daemon needs a person to answer (spec 16.4: first-use
/// grants and plugin confirmations), shown as a dialog (GUI) or a
/// `y/n/always` status-line prompt (in-terminal client). Fields as in
/// `core::ConfirmRequest`, plus the plugin and whether "always" is offered.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConfirmPrompt {
    /// Id echoed in the answer.
    pub id: u64,
    /// The plugin asking (an id, at most 255 B).
    pub plugin: String,
    /// Short question (at most 256 B).
    pub title: String,
    /// Detail, plain text (at most 4 KiB).
    pub detail: String,
    /// Label of the affirmative choice (at most 64 B).
    pub accept: String,
    /// The affirmative choice is destructive.
    pub destructive: bool,
    /// "Always" may be offered (a first-use grant).
    pub always: bool,
}

/// The answer to a [`ConfirmPrompt`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConfirmChoice {
    /// Yes, this time.
    Accept,
    /// Yes, and remember (only when `always` was offered).
    AcceptAlways,
    /// No (also sent on dismissal).
    Decline,
}

/// A profile of the daemon's host (`Profiles`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProfileInfo {
    /// Name (at most 64 B).
    pub name: String,
    /// The default profile.
    pub default: bool,
    /// New windows of it are sessions (spec 10.2).
    pub persistent: bool,
}

/// A watch request sent to the watched host's daemon (spec 15.2).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WatchRequest {
    /// The watcher's device public key: 65-byte SEC1 uncompressed P-256
    /// point (exactly 65 bytes).
    pub device_key: Vec<u8>,
    /// A label for the watcher (at most 64 B; shown in `relay status`).
    pub watcher_label: String,
}

/// The watched host's answer to a [`WatchRequest`] (spec 15.2). Travels
/// only over admin transports; `k_notify` is secret.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WatchGranted {
    /// The watch's random handle.
    pub handle: [u8; 16],
    /// The notice sealing key.
    pub k_notify: [u8; 32],
    /// The relay the watched daemon is enrolled with (untrusted: confirmed
    /// by the user unless it equals the watcher's own relay, spec 15.2; at
    /// most 2 KiB).
    pub relay_url: String,
    /// The watched host's id (16 lowercase hex digits, spec 12.1).
    pub host_id: String,
    /// The watched host's label (at most 255 B).
    pub host_label: String,
    /// Its heartbeat deadline in seconds.
    pub deadline_s: u32,
}

/// The last heartbeat's outcome (`RelayStatusReply`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HeartbeatResult {
    /// None sent yet.
    Never,
    /// Accepted at this daemon time (ms).
    Ok {
        /// When.
        at_ms: u64,
    },
    /// Failed at this time with a message (at most 1 KiB).
    Failed {
        /// When.
        at_ms: u64,
        /// Why.
        message: String,
    },
}

/// This daemon's enrolment (`RelayStatusReply`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RelayEnrollment {
    /// The relay URL.
    pub url: String,
    /// The daemon key's id (32 lowercase hex digits).
    pub key_id: String,
    /// Heartbeat interval in seconds.
    pub interval_s: u32,
    /// Deadline in seconds.
    pub deadline_s: u32,
    /// The last heartbeat.
    pub last: HeartbeatResult,
    /// Watches this daemon has granted (its watchers).
    pub watchers: u32,
}

/// A watch this daemon holds as a watcher (`RelayStatusReply`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WatchInfo {
    /// Handle.
    pub handle: [u8; 16],
    /// Watched host id.
    pub host_id: String,
    /// Watched host label.
    pub host_label: String,
    /// The relay's origin (`scheme://host[:port]`).
    pub relay_origin: String,
    /// The watched host is currently reported unreachable.
    pub unreachable: bool,
    /// Last successful inbox poll (ms), if any.
    pub last_poll_ms: Option<u64>,
    /// The relay has not been reachable since (ms), if so (spec 15.4: a
    /// diagnostic after 10 minutes).
    pub relay_down_since_ms: Option<u64>,
}

/// `relay status` (spec 15.2 item 4).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RelayStatusReply {
    /// The daemon's enrolment, if enrolled.
    pub enrollment: Option<RelayEnrollment>,
    /// Watches held as a watcher (at most 256).
    pub watching: Vec<WatchInfo>,
}

/// `sessiond --verify-log` (spec 16.5).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LogVerdict {
    /// The chain and every checkpoint verified.
    pub ok: bool,
    /// Records checked.
    pub records: u64,
    /// Checkpoints found.
    pub checkpoints: u64,
    /// Checkpoints whose signature verified (the rest were unsigned:
    /// written before the daemon had an identity).
    pub signed_checkpoints: u64,
    /// Index of the first record that broke the chain, if any.
    pub first_bad: Option<u64>,
    /// A human-readable summary (at most 4 KiB).
    pub message: String,
}

/// Why a plugin channel closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChannelCloseReason {
    /// Closed by either side normally.
    Normal,
    /// The plugin stopped, crashed or was disabled.
    PluginGone,
    /// A cap of spec 6.12 was exceeded.
    Limit,
    /// The client detached.
    Detached,
}

// ------------------------------------------------------------------ Phase 6

/// A device's platform (supporter-services spec 4.2, 6.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Platform {
    /// Linux.
    Linux,
    /// Windows.
    Windows,
    /// macOS.
    Macos,
    /// iOS.
    Ios,
    /// Android.
    Android,
    /// Anything else.
    Other,
}

/// A paired device's role in a daemon's registry (supporter-services spec
/// 4.3). Distinct from [`Role`], the attachment role: `Admin` and
/// `ReadWrite` give a `ReadWrite` ceiling, and `Admin` also sets
/// `PeerInfo.admin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeviceRole {
    /// Watches, history, notifications.
    ReadOnly,
    /// Also input, intents and plugin channels.
    ReadWrite,
    /// Also invitations, the registry, keys, services and secrets.
    Admin,
}

/// A hosted service (supporter-services spec 9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ServiceKind {
    /// The relay (`relay` grants).
    Relay,
    /// Settings sync (`sync` grants).
    Sync,
    /// The broker (`tunnel` grants).
    Tunnel,
}

/// Which paths an invitation offers (spec 6.4 `InviteCreate`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InviteVia {
    /// The daemon's TLS endpoints.
    pub tls: bool,
    /// Its broker route (only with a working registration, 7.1).
    pub broker: bool,
}

/// A broker route: the broker URL, the daemon's routing id and a ticket
/// (spec 8.4).
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BrokerRoute {
    /// The broker's URL, without credential (at most 2 KiB).
    pub url: String,
    /// The daemon's routing id.
    pub routing_id: [u8; 16],
    /// The binary ticket (exactly 106 bytes, spec 8.4).
    pub ticket: Vec<u8>,
}

/// What a `DeviceProof` signs (spec 7.4). The daemon builds the signed
/// bytes from these typed fields: it is never an oracle for arbitrary
/// bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProofPurpose {
    /// The SSH bootstrap's signature (spec 7.4).
    EnrollSsh {
        /// The remote daemon's nonce (`EnrollNonce`).
        nonce: [u8; 32],
        /// The remote daemon's key id.
        daemon_key_id: [u8; 16],
    },
}

/// One registry entry as `DevicesList` shows it (spec 4.2, 15).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// The device key's id.
    pub key_id: [u8; 16],
    /// Its name (at most 64 B, sanitised at entry; untrusted).
    pub name: String,
    /// Its platform.
    pub platform: Platform,
    /// Its role.
    pub role: DeviceRole,
    /// Who added it: a key id in hex, `local` or `ssh` (at most 64 B).
    pub added_by: String,
    /// Added (daemon wall clock, ms).
    pub added_ms: u64,
    /// Expiry (guests), if any.
    pub expires_ms: Option<u64>,
    /// Last seen, if ever.
    pub last_seen_ms: Option<u64>,
    /// It has an enabled push target (10.3).
    pub push: bool,
    /// This entry is the asking connection's own device.
    pub this_device: bool,
}

/// Which identity `IdentityRequest2` asks for (spec 4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IdentityWhich {
    /// The daemon identity (as `IdentityRequest`).
    Daemon,
    /// The device identity the local daemon holds (13.2).
    Device,
}

/// A network target the local daemon dials for a local client (spec 6.4,
/// 6.5).
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DialTarget {
    /// Direct TLS.
    Tls {
        /// `ip:port` or `[ipv6]:port` (at most 255 B).
        addr: String,
        /// The pinned daemon key (65-byte SEC1 point).
        daemon_key: Vec<u8>,
    },
    /// Through the broker.
    Broker {
        /// The broker URL (at most 2 KiB).
        url: String,
        /// The daemon's routing id.
        routing_id: [u8; 16],
        /// The pinned daemon key (65-byte SEC1 point).
        daemon_key: Vec<u8>,
        /// The ticket (exactly 106 bytes).
        ticket: Vec<u8>,
    },
}

/// The daemon's broker link (spec 8.3, 8.6; `DaemonInfo`, `doctor`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BrokerState {
    /// No hosted channel configured.
    #[default]
    Off,
    /// Connecting or reconnecting (backoff).
    Connecting,
    /// Registered under this routing id.
    Registered {
        /// The routing id.
        routing_id: [u8; 16],
    },
    /// The tunnel grant expired or is missing; waiting for a deposit.
    NeedsGrant,
    /// The broker refused (its reason, sanitised, at most 256 B; the named
    /// limit when the reason is a limit).
    Refused {
        /// Reason.
        reason: String,
        /// Named limit (9.4), if any.
        limit: Option<String>,
    },
}

/// Failure counters of the network paths (spec 6.3), for admins.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DaemonCounters {
    /// Failed authentications (handshakes, proofs, tickets).
    pub auth_failures: u64,
    /// Rate-limit hits before authentication.
    pub rate_limited: u64,
    /// Unpaired connections closed.
    pub unpaired_closed: u64,
}

/// A service's state on this daemon (`ServiceStatusReply`, spec 9.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ServiceState {
    /// No URL configured.
    Unconfigured,
    /// A URL but neither a credential nor a deposited grant.
    NoGrant,
    /// A valid grant.
    Ready,
    /// Renewing (or retrying with backoff).
    Renewing,
    /// The last request failed (see the reason).
    Failed,
    /// The service said `not_entitled` or `lapsed` (9.8).
    Ending,
}

/// A daemon this device paired with, as the local daemon's known-daemons
/// file and its dialler hold it (`KnownDaemonsReply`; mobile spec 18.2;
/// supporter-services 6.5, 7.3 step 5, 15 "Connect"). Never the ticket,
/// never `K_notify`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KnownDaemonInfo {
    /// The pinned daemon key's id.
    pub key_id: [u8; 16],
    /// Its name (at most 255 B, sanitised).
    pub name: String,
    /// Its direct endpoints (at most 4, each at most 255 B).
    pub endpoints: Vec<String>,
    /// Its broker URL, without credential (at most 2 KiB).
    pub broker_url: Option<String>,
    /// The role this device has there.
    pub role: DeviceRole,
    /// The current `K_notify` epoch (10.2).
    pub notify_epoch: u32,
    /// The daemon announced a next key (7.7).
    pub rotating: bool,
    /// "Daemon key changed" (6.5 item 3, 7.7): dials to it fail until
    /// this device pairs with it again.
    pub key_changed: bool,
    /// The kept broker ticket's expiry (ms), if one is kept.
    pub ticket_exp_ms: Option<u64>,
}

/// What rotating this device's own key did at one paired daemon
/// (`OwnKeyRotation`, 7.7).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OwnKeyResult {
    /// The daemon's key id.
    pub daemon_key_id: [u8; 16],
    /// Its name (at most 255 B; untrusted).
    pub name: String,
    /// The outcome.
    pub outcome: OwnKeyOutcome,
}

/// One daemon's outcome of `RotateOwnKey`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OwnKeyOutcome {
    /// The daemon took the new key in this run.
    Rotated,
    /// It had taken the new key in an earlier run.
    Already,
    /// Not reached; the old key stays valid for it until a later run.
    Unreachable {
        /// Why (sanitised, at most 256 B).
        reason: String,
    },
    /// It answered with an error (sanitised, at most 256 B).
    Refused {
        /// Why.
        reason: String,
    },
}

/// A named limit and its value as the broker announced it (9.4; shown,
/// never interpreted).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NamedLimit {
    /// The limit's name (at most 64 B).
    pub name: String,
    /// Its value.
    pub value: u64,
}

/// The device's sync state (`SyncStatusReply`, spec 11).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SyncStatusInfo {
    /// Sync is enabled on this device.
    pub enabled: bool,
    /// The current key epoch, when a key is held.
    pub epoch: Option<u32>,
    /// Blobs tracked (the sync server keeps at most 256 per namespace; a
    /// count, not checked by the codec).
    pub blobs: u32,
    /// The last successful sync (ms), if any.
    pub last_sync_ms: Option<u64>,
    /// Conflict copies written since the last look (11.5).
    pub conflicts: u32,
    /// The last error (sanitised, at most 1 KiB), if any.
    pub error: Option<String>,
}

// ------------------------------------------------------------------ control

/// Lane 0 messages (spec 6.4).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlMsg {
    /// The client's first frame (at most 4 KiB, within 5 s).
    ClientHello {
        /// [`crabitty_brand::SESSION_PROTO_MAGIC`].
        magic: [u8; 8],
        /// Major versions spoken, `[min, max]`.
        versions: [u16; 2],
        /// The client's application version (at most 64 B).
        app_version: String,
        /// Client kind.
        client_kind: ClientKind,
        /// Feature bits ([`crate::features`]).
        features: u64,
        /// The client engine's `CONFORMANCE_REV`.
        conformance_rev: u32,
        /// `SAVED_STATE_VERSION`s the client restores (at most 8).
        saved_state_versions: Vec<u32>,
        /// Largest frame the client accepts (64 KiB to 1 MiB).
        max_frame: u32,
        /// The client intends to resume an attachment.
        resume: bool,
    },
    /// The daemon's answer to a hello.
    ServerHello {
        /// Major version chosen.
        version: u16,
        /// The daemon's application version (at most 64 B).
        app_version: String,
        /// Random per daemon life (spec 3.4).
        daemon_epoch: DaemonEpoch,
        /// Host label (at most 255 B).
        host_label: String,
        /// The daemon identity's key id, when it has one (spec 18.4).
        daemon_key_id: Option<[u8; 16]>,
        /// The daemon engine's `CONFORMANCE_REV`.
        conformance_rev: u32,
        /// The saved-state version snapshots will use (one the client
        /// listed).
        saved_state_version: u32,
        /// Negotiated features (the intersection).
        features: u64,
        /// Negotiated `max_frame` (the minimum).
        max_frame: u32,
        /// The client is an admin of this daemon (every Phase 5 transport;
        /// spec 7.1, 7.2).
        admin: bool,
        /// The highest role this connection may attach with (Phase 6
        /// pairings may lower it; spec 7.3).
        role_ceiling: Role,
        /// The daemon's configured limits.
        limits: LimitSummary,
    },
    /// The hello was refused; the daemon closes.
    Refused {
        /// Why.
        reason: RefuseReason,
        /// The daemon's major versions `[min, max]`.
        daemon_versions: [u16; 2],
        /// For the user (at most 4 KiB).
        message: String,
    },
    /// Keepalive (spec 6.11).
    Ping {
        /// Echoed.
        nonce: u64,
    },
    /// Keepalive answer.
    Pong {
        /// The ping's nonce.
        nonce: u64,
    },
    /// The sender closes the connection.
    Bye {
        /// Why.
        reason: ByeReason,
    },
    /// An error; `Protocol` errors close the connection.
    Error {
        /// Code.
        code: ErrorCode,
        /// For the user (at most 4 KiB).
        message: String,
        /// What it refers to.
        about: ErrorAbout,
    },
    /// Generic success answer of a control-only request.
    Done,

    // -------------------------------------------------- sessions
    /// List sessions (`ls`); `dormant` includes dormant ones.
    ListSessions {
        /// Include dormant sessions.
        dormant: bool,
    },
    /// The answer to `ListSessions` (at most 1 MiB).
    SessionList {
        /// Sessions.
        sessions: Vec<SessionInfo>,
    },
    /// Create a session. Answered with `Attached` when `attach` is set,
    /// else `Created`.
    NewSession {
        /// Name; `None` picks the lowest unused number (spec 8.2).
        name: Option<String>,
        /// What runs in its first pane.
        launch: Launch,
        /// Initial size; `None` uses the attach area or 80×24.
        size: Option<Area>,
        /// Attach at once with these parameters.
        attach: Option<AttachParams>,
    },
    /// The answer to a detached `NewSession` and to `Resurrect`.
    Created {
        /// Id.
        session: SessionId,
        /// Name chosen.
        name: String,
    },
    /// Attach to a session (spec 6.4, 6.10).
    Attach {
        /// Which session.
        target: SessionTarget,
        /// How.
        params: AttachParams,
    },
    /// The answer to `Attach` (and an attaching `NewSession`), at most
    /// 1 MiB. `PaneMeta` for every pane follows; then the streams.
    Attached {
        /// Session.
        session: SessionId,
        /// This client's id.
        client_id: ClientId,
        /// The layout document.
        layout: LayoutDoc,
        /// Every pane's instance and grid size.
        panes: Vec<PaneHeader>,
        /// The resume was accepted (streams continue where possible).
        resumed: bool,
    },
    /// Detach this client.
    Detach,
    /// Detach the session's clients (`detach -s`, `attach -d`).
    DetachClients {
        /// Session.
        target: SessionTarget,
        /// Every client except the sender.
        all_but_me: bool,
    },
    /// End a session.
    KillSession {
        /// Session.
        target: SessionTarget,
    },
    /// End a session only if it is idle and detached when the daemon
    /// handles this: no client, no control attachment, no pane running a
    /// program. `Done`, or `Error{Invalid}` naming why it was kept.
    KillIdleSession {
        /// Session.
        target: SessionTarget,
    },
    /// Rename a session.
    RenameSession {
        /// Session.
        target: SessionTarget,
        /// New name (spec 8.2).
        name: String,
    },
    /// End every session and stop the daemon.
    KillServer {
        /// The user confirmed (the command asks unless `-y`).
        confirm: bool,
    },
    /// Revive a dormant session (spec 5.10).
    Resurrect {
        /// Session.
        target: SessionTarget,
    },

    // -------------------------------------------------- layout
    /// A layout intent (spec 5.6).
    Intent {
        /// Client-chosen id.
        id: IntentId,
        /// The layout revision it was made against.
        rev: u64,
        /// The intent.
        intent: Intent,
    },
    /// The daemon's answer to an intent.
    IntentResult {
        /// The intent's id.
        id: IntentId,
        /// Outcome.
        outcome: IntentOutcome,
    },
    /// A new layout document (at most 1 MiB).
    LayoutUpdate {
        /// Document.
        doc: LayoutDoc,
    },
    /// The session size changed (spec 5.4).
    SessionSize {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
        /// Policy.
        policy: SizePolicy,
    },
    /// The client's available area changed (spec 5.3).
    ClientArea {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
        /// Cell size in pixels, `(0, 0)` unknown.
        cell_px: (u16, u16),
    },
    /// The client's presence (spec 12.4).
    Presence(Presence),
    /// Follow or independent (feature `INDEPENDENT_VIEW`).
    ViewMode(ViewMode),
    /// Independent view only: the client's own active tab and focus, so
    /// input routing and visibility follow it (spec 5.5).
    IndependentFocus {
        /// Tab shown.
        tab: TabId,
        /// Pane focused.
        pane: PaneId,
    },

    // -------------------------------------------------- panes
    /// Stream these panes (at most 1024).
    Subscribe {
        /// Panes.
        panes: Vec<PaneId>,
        /// Byte or screen mode.
        mode: SubscribeMode,
    },
    /// Stop streaming these panes.
    Unsubscribe {
        /// Panes.
        panes: Vec<PaneId>,
    },
    /// A pane's variable-size data (at most 64 KiB; coalesced per pane).
    PaneMeta {
        /// Pane.
        pane: PaneId,
        /// Data.
        meta: PaneMetaDoc,
    },
    /// Preview lines of a parked pane (feature `TRAY_PREVIEW`; at most 20
    /// lines of 256 characters).
    TrayPreview {
        /// Pane.
        pane: PaneId,
        /// Lines, oldest first.
        lines: Vec<String>,
    },
    /// Records applied up to `seq` (spec 6.9).
    Ack {
        /// Pane.
        pane: PaneId,
        /// Instance.
        instance: Instance,
        /// Stream position applied.
        seq: u64,
    },
    /// Ask for history rows older than `before_row` (spec 6.6).
    HistoryRequest {
        /// Pane.
        pane: PaneId,
        /// Geometry epoch the client holds.
        epoch: u64,
        /// Row id.
        before_row: u64,
        /// At most 2000.
        max_rows: u32,
    },
    /// The mirror diverged (digest mismatch): send a fresh snapshot.
    ResyncRequest {
        /// Pane.
        pane: PaneId,
    },
    /// Ask for an image blob (spec 6.7).
    BlobRequest {
        /// SHA-256 of the blob.
        hash: [u8; 32],
    },

    // -------------------------------------------------- host interaction
    /// An OSC 52 write for the active client (at most 1 MiB; spec 5.8).
    ClipboardWrite {
        /// The pane that wrote it.
        pane: PaneId,
        /// Selection.
        kind: ClipboardKind,
        /// Bytes.
        data: Vec<u8>,
    },
    /// An OSC 52 read for the active read-write client to prompt (one at a
    /// time; answered within 30 s).
    ClipboardRead {
        /// Id echoed in the answer.
        id: u64,
        /// The pane that asked.
        pane: PaneId,
        /// Selection.
        kind: ClipboardKind,
    },
    /// The answer to `ClipboardRead`; `None` refused (at most 1 MiB).
    ClipboardAnswer {
        /// Id.
        id: u64,
        /// Clipboard content.
        data: Option<Vec<u8>>,
    },
    /// A desktop-channel delivery (spec 14.4; at most 30 per minute).
    Notify {
        /// The notification.
        delivery: Notification,
    },
    /// A question for the user (one at a time; spec 16.4).
    ConfirmRequest(ConfirmPrompt),
    /// The user's answer.
    ConfirmAnswer {
        /// Prompt id.
        id: u64,
        /// Choice.
        choice: ConfirmChoice,
    },
    /// List the daemon host's profiles.
    ListProfiles,
    /// The answer to `ListProfiles`.
    Profiles {
        /// Profiles (at most 256).
        profiles: Vec<ProfileInfo>,
    },
    /// Receive the daemon's events for display (feature `EVENTS`).
    EventsSubscribe {
        /// Event type patterns as in rules (spec 13.1; at most 64, each at
        /// most 256 B); empty unsubscribes.
        filter: Vec<String>,
    },
    /// One event, its 12.1 JSON (at most 64 KiB).
    EventNotice {
        /// JSON.
        json: String,
    },
    /// Ask this daemon to grant a watch (feature `RELAY_WATCH`; admin).
    WatchRequest(WatchRequest),
    /// The granted watch.
    WatchGranted(WatchGranted),

    // -------------------------------------------------- control-only requests
    /// A hook call (spec 16.3): answered by `HookReply` or `Error`.
    HookCall {
        /// Plugin id (at most 255 B).
        plugin: String,
        /// Arguments (at most 16 of at most 4 KiB).
        args: Vec<String>,
        /// Standard input (at most 1 MiB).
        payload: Vec<u8>,
        /// `<P>_PANE` of the caller, if set.
        pane: Option<PaneId>,
    },
    /// The plugin's reply; `None` is "no decision" (at most 1 MiB).
    HookReply {
        /// Reply bytes.
        reply: Option<Vec<u8>>,
    },
    /// Ask for this daemon's device identity public key (admin).
    IdentityRequest,
    /// The identity (created on first need, spec 18.4).
    IdentityKey {
        /// Key id (first 16 bytes of SHA-256 of `public`).
        key_id: [u8; 16],
        /// 65-byte SEC1 uncompressed P-256 point.
        public: Vec<u8>,
    },
    /// Install a granted watch on this (the watcher's) daemon (admin).
    WatchInstall {
        /// The grant.
        granted: WatchGranted,
    },
    /// Remove a watch this daemon granted.
    Unwatch {
        /// Handle.
        handle: [u8; 16],
    },
    /// Remove the watches this daemon holds on a host.
    UnwatchHost {
        /// Host id.
        host_id: String,
    },
    /// Enrol with a relay (admin; the token is never stored).
    RelayEnroll {
        /// Relay URL (at most 2 KiB).
        url: String,
        /// Enrolment token (at most 1 KiB).
        token: String,
    },
    /// `relay status`.
    RelayStatus,
    /// The answer to `RelayStatus`.
    RelayStatusReply(RelayStatusReply),
    /// Send a test notification through a channel.
    NotifyTest {
        /// Channel name.
        channel: String,
    },
    /// Store a channel secret (admin; never logged).
    SecretSet {
        /// Secret name (at most 64 B).
        name: String,
        /// Value (at most 64 KiB).
        value: Vec<u8>,
    },
    /// Remove a channel secret (admin).
    SecretDelete {
        /// Secret name.
        name: String,
    },
    /// Adopt a local tmux session (spec 11.1); `None`: the most recent.
    TmuxAdopt {
        /// tmux session name.
        target: Option<String>,
    },
    /// Verify the access log.
    VerifyLog,
    /// The answer to `VerifyLog`.
    LogVerdict(LogVerdict),
    /// Change a session's size policy (`resize-policy`).
    SetSizePolicy {
        /// Session.
        target: SessionTarget,
        /// Policy.
        policy: SizePolicy,
    },
    /// `hook-env` (spec 17.6): which daemon pane shows tmux pane `%pane`
    /// of an adopted tmux session.
    TmuxPane {
        /// The tmux pane number (`TMUX_PANE` without its `%`).
        pane: u32,
    },
    /// The answer to `TmuxPane`: both `None` when no adopted session shows
    /// that tmux pane, else both set.
    TmuxPaneIs {
        /// The adopted session.
        session: Option<SessionId>,
        /// The daemon pane.
        pane: Option<PaneId>,
    },

    // -------------------------------------------------- Phase 6: devices
    // (supporter-services spec 6.4; feature `DEVICES` unless stated)
    /// An unpaired TLS or broker peer proves an invitation (7.3).
    PairRequest {
        /// The invitation.
        inv_id: [u8; 16],
        /// The device's name (at most 64 B).
        name: String,
        /// Its platform.
        platform: Platform,
        /// Its install id (4.1).
        install_id: [u8; 16],
        /// `HMAC-SHA256(secret, …)` of 7.3.
        proof: [u8; 32],
    },
    /// The answer to `PairRequest` and `EnrollOverSsh`.
    Paired {
        /// The role the device got.
        role: DeviceRole,
        /// The daemon's name (at most 255 B).
        daemon_name: String,
        /// The `K_notify` epoch derived at pairing (10.2).
        notify_epoch: u32,
        /// A broker ticket when the daemon has a broker registration
        /// (exactly 106 bytes).
        ticket: Option<Vec<u8>>,
    },
    /// Mint an invitation (admin; 7.1).
    InviteCreate {
        /// The offered role.
        role: DeviceRole,
        /// Lifetime in seconds (30 to 600).
        ttl_s: u32,
        /// Paths offered.
        via: InviteVia,
        /// The showing device will deposit a join wrap (11.3).
        join: bool,
    },
    /// The minted invitation.
    Invitation {
        /// Id.
        inv_id: [u8; 16],
        /// The secret (shown, never sent on another connection).
        secret: [u8; 32],
        /// Expiry (ms).
        expires_ms: u64,
        /// Direct endpoints (at most 4, each at most 255 B).
        endpoints: Vec<String>,
        /// The broker route, if offered.
        broker: Option<BrokerRoute>,
        /// The pairing URI of 7.2 built by the daemon from the fields above
        /// (at most 1 024 bytes), so a GUI that links no pairing crate can
        /// draw it (3.5); a device adding a join secret appends `&j=…`
        /// (the URI's last parameter).
        uri: String,
    },
    /// Cancel (burn) an invitation (admin).
    InviteCancel {
        /// Id.
        inv_id: [u8; 16],
    },
    /// Deposit the join wrap for an invitation (admin; feature `SYNC`;
    /// 11.3).
    JoinDeposit {
        /// The invitation.
        inv_id: [u8; 16],
        /// The wrap (at most 256 B).
        wrap: Vec<u8>,
    },
    /// Register a device directly (admin; 7.5).
    DeviceAdd {
        /// Its key (65-byte SEC1 point).
        public: Vec<u8>,
        /// Name (at most 64 B).
        name: String,
        /// Platform.
        platform: Platform,
        /// Role.
        role: DeviceRole,
    },
    /// Ask the local daemon to sign with the device identity (a local
    /// admin peer only; 7.4).
    DeviceProof {
        /// What is signed.
        purpose: ProofPurpose,
    },
    /// The answer to `DeviceProof`.
    Proof {
        /// The device key (65-byte SEC1 point).
        device_key: Vec<u8>,
        /// Its fixed-form signature (64 bytes).
        sig: Vec<u8>,
    },
    /// List the registry (admin; others get their own entry).
    DevicesList,
    /// The answer to `DevicesList` (at most 64).
    Devices {
        /// Entries.
        devices: Vec<DeviceInfo>,
    },
    /// Change an entry (admin).
    DeviceSet {
        /// The device.
        key_id: [u8; 16],
        /// New name (at most 64 B).
        name: Option<String>,
        /// New role.
        role: Option<DeviceRole>,
        /// New expiry: `Some(None)` removes it.
        expires_ms: Option<Option<u64>>,
    },
    /// Revoke a device (admin; answered after the closes of 4.4).
    DeviceRevoke {
        /// The device.
        key_id: [u8; 16],
    },
    /// A single-use nonce for the SSH bootstrap (a local or SSH peer).
    EnrollNonce,
    /// The answer to `EnrollNonce` (valid 60 s).
    Nonce {
        /// Nonce.
        nonce: [u8; 32],
    },
    /// Register this device as admin over SSH (a local or SSH peer; 7.4).
    EnrollOverSsh {
        /// The device key (65-byte SEC1 point).
        public: Vec<u8>,
        /// Name (at most 64 B).
        name: String,
        /// Platform.
        platform: Platform,
        /// Install id.
        install_id: [u8; 16],
        /// The device key's signature of 7.4 (64 bytes).
        sig: Vec<u8>,
    },
    /// Replace this connection's device key (7.7).
    RotateDeviceKey {
        /// The new key (65-byte SEC1 point).
        new_public: Vec<u8>,
        /// The new key's signature of 7.7 (64 bytes).
        sig_new: Vec<u8>,
    },
    /// Daemon → client: the daemon's next key (7.7).
    DaemonRotation {
        /// The next key (65-byte SEC1 point).
        next_public: Vec<u8>,
        /// The current key's signature (64 bytes).
        sig_old: Vec<u8>,
        /// The next key's signature (64 bytes).
        sig_next: Vec<u8>,
    },
    /// Client → daemon: the next key is stored as a second pin.
    RotationAck {
        /// The acknowledged next key's id.
        next_key_id: [u8; 16],
    },
    /// A paired device asks for a watch on itself (10.2).
    WatchPaired {
        /// Also push its notices (10.4).
        push: bool,
    },
    /// The answer to `WatchPaired` (no key travels: both ends derived it).
    WatchPairedGranted {
        /// The watch's handle.
        handle: [u8; 16],
        /// The relay (at most 2 KiB; untrusted).
        relay_url: String,
        /// The host id (16 hex digits).
        host_id: String,
        /// Heartbeat deadline (s).
        deadline_s: u32,
        /// The `K_notify` epoch used.
        epoch: u32,
    },
    /// A paired device names its push registration (10.3).
    PushTarget {
        /// The relay's push id.
        push_id: [u8; 16],
        /// That relay (at most 2 KiB).
        relay_url: String,
        /// Pushes enabled.
        enabled: bool,
    },
    /// Daemon → client: a new `K_notify` epoch (10.2).
    NotifyEpoch {
        /// Epoch.
        epoch: u32,
    },
    /// A paired device asks for a fresh broker ticket (8.4).
    TicketRenew,
    /// The answer to `TicketRenew`.
    TicketIssued {
        /// The ticket (exactly 106 bytes).
        ticket: Vec<u8>,
        /// The broker URL (at most 2 KiB).
        broker_url: String,
    },
    /// `IdentityRequest` naming the identity (admin; 4.1). Answered with
    /// `IdentityKey`.
    IdentityRequest2 {
        /// Which identity.
        which: IdentityWhich,
    },
    /// Dial a network target for this local client (a local peer only;
    /// 6.5).
    Dial {
        /// Target.
        target: DialTarget,
    },
    /// The dial succeeded: the connection is a byte splice from now on.
    Dialed {
        /// The daemon key the TLS handshake verified.
        daemon_key_id: [u8; 16],
    },
    /// Version, key id and status (any peer; 13.4).
    DaemonInfo,
    /// The answer to `DaemonInfo`.
    DaemonInfoReply {
        /// The daemon's application version (at most 64 B).
        app_version: String,
        /// The daemon identity's key id, when it has one.
        daemon_key_id: Option<[u8; 16]>,
        /// The daemon's install id.
        install_id: [u8; 16],
        /// The TLS listener's address (admin only; at most 255 B).
        listen: Option<String>,
        /// The broker link (admin only).
        broker: Option<BrokerState>,
        /// Failure counters (admin only).
        counters: Option<DaemonCounters>,
    },
    /// Pair this desktop with a remote daemon through the local daemon,
    /// which holds the device key and the TLS stack (a local peer only;
    /// supporter-services 6.4, 7.3, 13.2; decided at J2). The local daemon
    /// parses the target, dials it with its device key, computes the proof
    /// from its own TLS exporter, sends `PairRequest` and stores the pinned
    /// daemon in its known-daemons file. Answered `PairedVia`, or
    /// `PairViaCheck` (short form without `expect_key_id`), or `Error`.
    PairVia {
        /// What to pair with.
        target: PairTarget,
        /// This device's name for the daemon (at most 64 B).
        name: String,
        /// This device's platform.
        platform: Platform,
        /// The daemon key id the user confirmed (7.6): required before the
        /// short form sends its proof; with the URI form it must equal the
        /// URI's `d` when present.
        expect_key_id: Option<[u8; 16]>,
    },
    /// The answer to `PairVia`: the daemon this device is now paired with.
    /// Never a secret.
    PairedVia {
        /// The remote daemon's key id (pinned; show its fingerprint, 7.6).
        daemon_key_id: [u8; 16],
        /// The remote daemon's name (at most 255 B; untrusted).
        daemon_name: String,
        /// The role this device got.
        role: DeviceRole,
    },
    /// The short form's first answer (7.6): the key the daemon at the typed
    /// address presented, for the user to compare before the proof is
    /// sent; nothing was sent and the invitation is unused. The caller asks
    /// again with `expect_key_id`.
    PairViaCheck {
        /// The presented daemon key's id.
        daemon_key_id: [u8; 16],
    },
    /// Start, inspect or finish a daemon key rotation (7.7; admin on a local
    /// or SSH peer only; decided at J2).
    RotateDaemonKey {
        /// What to do.
        step: RotationStep,
    },
    /// The answer to `RotateDaemonKey`.
    DaemonKeyRotation {
        /// The key the daemon presents now.
        current_key_id: [u8; 16],
        /// The announced next key, while a rotation runs.
        next_key_id: Option<[u8; 16]>,
        /// When it was announced (daemon wall clock, ms).
        announced_ms: Option<u64>,
        /// Registered devices that acknowledged the next key.
        acked: u32,
        /// Registered devices.
        devices: u32,
        /// The switch may happen now (every device acknowledged, or the
        /// window of 7.7 passed).
        due: bool,
    },

    // -------------------------------------------------- Phase 6: services
    // (feature `SERVICES`)
    /// Set a service URL with its credential (admin on a local or SSH peer
    /// only; 9.5).
    ServiceSet {
        /// Service.
        service: ServiceKind,
        /// The URL with credential (at most 2 KiB; never logged).
        url: String,
    },
    /// Remove a service URL and its credential (admin).
    ServiceClear {
        /// Service.
        service: ServiceKind,
    },
    /// A service's status (admin).
    ServiceStatus {
        /// Service.
        service: ServiceKind,
    },
    /// The answer to `ServiceStatus`.
    ServiceStatusReply {
        /// The URL with its credential redacted (at most 2 KiB).
        url_redacted: String,
        /// The grant's expiry (ms), if one is held.
        grant_exp_ms: Option<u64>,
        /// State.
        state: ServiceState,
        /// The service's last reason (sanitised, at most 256 B).
        reason: Option<String>,
    },
    /// Deposit a grant for this daemon's subject (admin; any path).
    GrantDeposit {
        /// Service.
        service: ServiceKind,
        /// The grant (at most 2 KiB).
        grant: String,
    },
    /// What grants this daemon needs (admin; 9.6).
    GrantNeeds,
    /// The answer to `GrantNeeds`.
    GrantNeedsReply {
        /// The daemon's install id.
        install_id: [u8; 16],
        /// The daemon key (65-byte SEC1 point).
        daemon_key: Vec<u8>,
        /// The daemon's platform.
        platform: Platform,
        /// Services it wants grants for (at most 3).
        wanted: Vec<ServiceKind>,
    },

    // -------------------------------------------------- Phase 6: sync
    // (feature `SYNC`)
    /// The sync agent's status (admin).
    SyncStatus,
    /// The answer to `SyncStatus`.
    SyncStatusReply(SyncStatusInfo),
    /// Fetch the join wrap of the invitation this connection paired with
    /// (11.3).
    JoinFetch {
        /// The invitation.
        inv_id: [u8; 16],
    },
    /// The answer to `JoinFetch` (at most 256 B; answered once).
    JoinWrap {
        /// The wrap.
        wrap: Vec<u8>,
    },
    /// Install managed notification rules (admin; 12). An empty document
    /// removes them.
    ManagedApply {
        /// TOML (at most 1 MiB; on the wire at most 1 MiB − 3 bytes, since
        /// the whole message is a 1 MiB large control kind, `WIRE.md` 4.1).
        doc: String,
    },
    /// The answer to `ManagedApply`.
    ManagedApplied {
        /// Channel secrets the host is missing (at most 64 names of at most
        /// 64 B).
        missing_secrets: Vec<String>,
    },
    /// `sync now` (admin; 11.5; J2). Answered `Done` once a round ran, or
    /// `Error`.
    SyncNow,
    /// `sync rotate`: a new `K_sync` epoch (admin on a local or SSH peer
    /// only; 11.1, 11.3; J2). Answered `Done`, or `Error`.
    SyncRotate,
    /// `sync recovery`: the recovery code of 11.3 (admin on a local or SSH
    /// peer only; J2). Answered `RecoveryCode`, or `Error`.
    SyncRecovery,
    /// The answer to `SyncRecovery`: a secret (it opens every synced blob;
    /// never logged; at most 128 B).
    RecoveryCode {
        /// The recovery code (Crockford Base32 with separators, 11.3).
        recovery_code: String,
    },
    /// `sync invite`: a re-join URI for another device (admin on a local
    /// or SSH peer only; 11.3; J3). The daemon puts the wrap in the sync
    /// server's mailbox. Answered `SyncInviteUri`, or `Error`.
    SyncInvite,
    /// The answer to `SyncInvite`: the re-join URI (a secret: shown once,
    /// never logged; at most 1 024 B).
    SyncInviteUri {
        /// The URI (`<scheme>:v1?k=join&…`, 11.3).
        uri: String,
    },
    /// `sync join`: adopt the sync key a re-join URI opens (admin on a
    /// local or SSH peer only; 11.3; J3). Answered `Done`, or `Error`.
    SyncJoin {
        /// The re-join URI (a secret; at most 1 024 B).
        uri: String,
    },
    /// `devices rotate-route`: a new broker routing id (admin on a local
    /// or SSH peer only; 8.3, 8.5; J3). Every device then needs a ticket
    /// for the new route. Answered `Done`, or `Error`.
    RotateRoute,

    // -------------------------------------------------- after Phase 6
    /// The daemons this device paired with (a local peer only; the local
    /// daemon's known-daemons file, 6.5, 15 "Connect"; mobile spec 18.2).
    /// Answered `KnownDaemonsReply`, or `Error{Unsupported}` without a
    /// dialler.
    KnownDaemons,
    /// The answer to `KnownDaemons` (at most 256 daemons; a large control
    /// kind).
    KnownDaemonsReply {
        /// The daemons.
        daemons: Vec<KnownDaemonInfo>,
    },
    /// `devices rotate-key` (7.7; a local peer only): the local daemon
    /// creates the device's next key when none is pending, dials every
    /// known daemon not yet moved to it and sends `RotateDeviceKey` there.
    /// When every daemon moved (or `finish`), the next key replaces the
    /// device identity. Answered `OwnKeyRotation`, or `Error`.
    RotateOwnKey {
        /// Replace the identity even when some daemons were not reached
        /// (those then fail and must pair again).
        finish: bool,
    },
    /// The answer to `RotateOwnKey`.
    OwnKeyRotation {
        /// The device key in use for daemons not yet moved.
        current_key_id: [u8; 16],
        /// The pending next key (`None` once the rotation finished).
        next_key_id: Option<[u8; 16]>,
        /// Per known daemon (at most 256).
        results: Vec<OwnKeyResult>,
        /// The next key replaced the identity in this run.
        finished: bool,
    },
    /// The broker link's state, its named limits and its last refusal
    /// (admin; 8.6, 9.4; `service show tunnel`). Answered
    /// `BrokerLinkStatusReply`.
    BrokerLinkStatus,
    /// The answer to `BrokerLinkStatus`.
    BrokerLinkStatusReply {
        /// The link's state.
        state: BrokerState,
        /// The named limits the broker announced (at most 64).
        limits: Vec<NamedLimit>,
        /// The latest refusal that did not end the registration: reason
        /// (at most 256 B) and named limit.
        last_refusal: Option<(String, Option<String>)>,
        /// Why the link does not run as configured (at most 256 B).
        error: Option<String>,
    },
    /// A join wrap of this desktop's sync key for an invitation another
    /// host's daemon made (`pair -H HOST --join`; a local peer only;
    /// 7.5, 11.3). Answered `JoinMinted`, or `Error`.
    JoinMint {
        /// The remote invitation's id (the wrap's binding).
        inv_id: [u8; 16],
    },
    /// The answer to `JoinMint`: the join secret `j` (exactly 32 bytes;
    /// goes only into the URI) and the wrap (at most 256 B) for
    /// `JoinDeposit` on the inviting daemon. Both secrets.
    JoinMinted {
        /// `j`.
        secret: Vec<u8>,
        /// The wrap.
        wrap: Vec<u8>,
    },
    // -------------------------------------------------- Phase 7
    // (docs/specs/mobile.md 18.2).
    /// A paired device leaves the daemon's registry, for itself (feature
    /// `DEVICES`; a TLS or broker peer with a registry entry only; mobile
    /// 18.2). Answered `Done`, then the daemon closes the connection;
    /// local and SSH peers get `Error{Invalid}`.
    DeviceLeave,
    /// Client → daemon: the device stored `K_notify` of this epoch
    /// (feature `DEVICES`, sent only on a connection granted `EPOCH_ACK`;
    /// supporter-services 10.2 as amended). No answer.
    NotifyEpochAck {
        /// The epoch the device now holds.
        epoch: u32,
    },
    // -------------------------------------------------- Window hand-over
    /// Client → daemon: which pane of which session does the asking
    /// process run in? (feature `PROMOTE`). The message carries nothing:
    /// the daemon works the answer out from what its own machine tells it
    /// about the peer of a local connection, so a shell that a window
    /// handed over, and that has no session variable, still gets one.
    /// Answered `Here` or `Nowhere`. A hint against attaching a session
    /// inside itself, never a permission.
    WhereAmI,
    /// The answer to `WhereAmI` when the asking process is the program of
    /// a pane, or a descendant of it (feature `PROMOTE`).
    Here {
        /// The session the pane belongs to.
        session: SessionId,
        /// The pane.
        pane: PaneId,
    },
    /// The answer to `WhereAmI` when the daemon found no pane, cannot
    /// know (the peer is not local, or the platform has no way to ask),
    /// or does not tell (feature `PROMOTE`).
    Nowhere,
    // -------------------------------------------------- Command records
    /// Client → daemon: the command records of a pane with an id above
    /// `after`, oldest first (feature `COMMANDS`). Any attachment of the
    /// pane's session may ask, a read-only one too. Answered
    /// `CommandsReply` or `CallError`.
    CommandsRequest {
        /// The caller's id for this call; the answer repeats it.
        call: u32,
        /// Pane.
        pane: PaneId,
        /// Only records with a larger id (0: from the oldest kept).
        after: u64,
        /// At most this many records, 1 to 128.
        max: u16,
    },
    /// The answer to `CommandsRequest` (feature `COMMANDS`). Everything in
    /// it is what the pane's output claimed.
    CommandsReply {
        /// The request's `call`.
        call: u32,
        /// Pane.
        pane: PaneId,
        /// The pane's instance now.
        instance: Instance,
        /// How much the pane's shell reports.
        marks: MarkLevel,
        /// The last mark was a prompt and no command started since.
        at_prompt: bool,
        /// The id of the running record, if one runs.
        running: Option<u64>,
        /// The oldest record id kept (0: none).
        oldest: u64,
        /// The newest record id kept (0: none).
        newest: u64,
        /// At most 128 records, oldest first.
        records: Vec<CommandRec>,
    },
    /// Daemon → client: a call was refused (features `COMMANDS` and
    /// `CONTROL`; this build sends it under `COMMANDS`).
    CallError {
        /// The refused call's `call`.
        call: u32,
        /// Why, for programs.
        name: Refusal,
        /// Why, for a person: plain text of at most 256 bytes.
        message: String,
    },
    /// Client → daemon: end a pending call (feature `CONTROL`). A call
    /// that is not pending is not an error; nothing is answered then.
    CallCancel {
        /// The call to end.
        call: u32,
    },
    // --------------------------------------------------- Control calls
    /// Client → daemon: open a control attachment on one session, in place
    /// of `Attach` (feature `CONTROL`). A connection does one or the
    /// other. Answered `ControlOpened`, or `Error` about the session.
    ControlOpen {
        /// The session.
        session: SessionTarget,
        /// A token (`TokenMinted`): the attachment gets what the token,
        /// the connection and `want` all allow, never more than without
        /// it. A token that is unknown, ended or for another session
        /// refuses the open. Never in a `Debug` print.
        token: Option<TokenValue>,
        /// The rights asked for; the daemon may grant fewer, never more.
        want: Rights,
        /// What the caller calls itself, at most 64 bytes. Shown to the
        /// session's clients as a claim.
        label: String,
    },
    /// The answer to `ControlOpen` (feature `CONTROL`).
    ControlOpened {
        /// The control attachment's id, from the daemon's id counter.
        control: u64,
        /// The session it is bound to.
        session: SessionId,
        /// The session's name.
        name: String,
        /// The rights granted.
        rights: Rights,
        /// The session's layout now. It is sent once; no update follows.
        layout: LayoutDoc,
    },
    /// Client → daemon: write bytes to a pane (feature `CONTROL`).
    /// Answered `PaneSent` or `CallError`.
    PaneSend {
        /// The caller's id for this call; the answer repeats it.
        call: u32,
        /// Pane.
        pane: PaneId,
        /// As they are, or as a paste.
        mode: SendMode,
        /// The bytes, at most [`crate::control::SEND_MAX`].
        bytes: Vec<u8>,
    },
    /// The answer to `PaneSend` (feature `CONTROL`).
    PaneSent {
        /// The request's `call`.
        call: u32,
        /// The bytes handed to the pane's program, after paste encoding.
        written: u32,
    },
    /// Client → daemon: rows of a pane as text (feature `CONTROL`).
    /// Answered `PaneCaptured` or `CallError`.
    PaneCapture {
        /// The caller's id for this call; the answer repeats it.
        call: u32,
        /// Pane.
        pane: PaneId,
        /// Which rows.
        what: CaptureWhat,
        /// At most this many rows (0: the daemon's limit, which a larger
        /// value does not raise).
        max_rows: u16,
        /// At most this many bytes of text (0: the daemon's limit, which a
        /// larger value does not raise).
        max_bytes: u32,
    },
    /// The answer to `PaneCapture` (feature `CONTROL`).
    PaneCaptured {
        /// The request's `call`.
        call: u32,
        /// Pane.
        pane: PaneId,
        /// The pane's instance now.
        instance: Instance,
        /// The geometry epoch the row ids belong to.
        epoch: u64,
        /// The id of the first row returned.
        first: u64,
        /// At most 2000 rows and 960 KiB of text, oldest first.
        rows: Vec<RowText>,
        /// The terminal cursor: row id and column.
        cursor: (u64, u16),
        /// The pane's size: columns and rows.
        size: (u16, u16),
        /// The pane shows its alternate screen now.
        alt_screen: bool,
        /// A limit cut the answer.
        truncated: bool,
        /// Just after the last row returned.
        next: ReadCursor,
    },
    /// Client → daemon: the finished rows of a pane since a cursor, with
    /// an optional wait for new ones (feature `CONTROL`). Answered
    /// `PaneRows` or `CallError`.
    PaneRead {
        /// The caller's id for this call; the answer repeats it.
        call: u32,
        /// Pane.
        pane: PaneId,
        /// Where the last answer ended; `None` starts at `start`.
        cursor: Option<ReadCursor>,
        /// Where to start without a cursor.
        start: ReadStart,
        /// At most this many rows (0: the daemon's limit, which a larger
        /// value does not raise).
        max_rows: u16,
        /// At most this many bytes of text (0: the daemon's limit, which a
        /// larger value does not raise).
        max_bytes: u32,
        /// How long to wait for a new row when there is none (0: answer at
        /// once; at most 30 000).
        wait_ms: u32,
    },
    /// The answer to `PaneRead` (feature `CONTROL`).
    PaneRows {
        /// The request's `call`.
        call: u32,
        /// Pane.
        pane: PaneId,
        /// Why the rows do not go on from the cursor, if they do not.
        gap: Option<Gap>,
        /// At most 2000 finished rows and 960 KiB of text, oldest first.
        rows: Vec<RowText>,
        /// The row the terminal cursor is on, not finished yet; sent again
        /// in the next answer (at most 16 KiB).
        tail: Option<String>,
        /// Where the next read goes on.
        cursor: ReadCursor,
        /// The pane shows its alternate screen; no row is finished then.
        alt_screen: bool,
        /// The pane's program has ended.
        exited: bool,
        /// The wait ran out with nothing new.
        timed_out: bool,
    },
    /// Client → daemon: wait until one of 1 to 4 things happens in a pane
    /// (feature `CONTROL`). Answered `PaneWaited` or `CallError`.
    PaneWait {
        /// The caller's id for this call; the answer repeats it.
        call: u32,
        /// Pane.
        pane: PaneId,
        /// What to wait for; the first one met ends the wait.
        until: Vec<WaitFor>,
        /// How long to wait at most (0: look once; at most 600 000).
        timeout_ms: u32,
    },
    /// The answer to `PaneWait` (feature `CONTROL`).
    PaneWaited {
        /// The request's `call`.
        call: u32,
        /// The index in `until` of what was met; `None` on a time-out.
        met: Option<u8>,
        /// What was met.
        result: WaitResult,
        /// A read cursor at the end now, to go on with `PaneRead`.
        cursor: ReadCursor,
    },
    /// Client → daemon: type one command line at the shell's prompt and
    /// wait for it to end (feature `CONTROL`). Answered `PaneRan` or
    /// `CallError`.
    PaneRun {
        /// The caller's id for this call; the answer repeats it.
        call: u32,
        /// Pane.
        pane: PaneId,
        /// One line of UTF-8, 1 to 4096 bytes.
        command: String,
        /// How long to wait for the end (0: answer once it started; at
        /// most 600 000).
        timeout_ms: u32,
        /// At most this many bytes of output (0: none; `u32::MAX`: 64 KiB;
        /// at most 960 KiB).
        max_output: u32,
    },
    /// The answer to `PaneRun` (feature `CONTROL`). Everything about the
    /// end is what the pane's output claimed, unless `confirmed`.
    PaneRan {
        /// The request's `call`.
        call: u32,
        /// The command record the start opened.
        record: u64,
        /// The shell reported the end.
        finished: bool,
        /// The command still ran when the time was up.
        still_running: bool,
        /// How the record was closed, when it was.
        end: Option<CommandState>,
        /// The exit code the shell reported.
        exit_code: Option<i32>,
        /// How long it ran.
        duration_ms: Option<u64>,
        /// The end rests on the pane's jobs report, not on marks alone.
        confirmed: bool,
        /// The command line the screen showed is the one that was sent.
        matched: bool,
        /// The output, its end kept when it was cut (at most 960 KiB).
        output: String,
        /// The output was cut to fit.
        output_truncated: bool,
        /// Why the output may be incomplete.
        output_partial: Option<OutputPartial>,
    },
    /// Daemon → client: the control attachments of the session the client
    /// is attached to (feature `CONTROL`). Sent when the list changes, and
    /// on attach when it is not empty. Never sent to a guest.
    ControlNotice {
        /// The session.
        session: SessionId,
        /// At most 32 entries, oldest first.
        controls: Vec<ControlInfo>,
    },
    /// Client → daemon: close a control attachment of the session the
    /// client is attached to (feature `CONTROL`). Only a client that may
    /// manage sessions. Answered `Done` or `Error`.
    ControlKick {
        /// The control attachment.
        control: u64,
    },
    /// Client → daemon: make a token (feature `CONTROL`). Only from an
    /// admin peer with a read-write ceiling, no read-only attachment on the
    /// connection, and never from a control connection. Answered
    /// `TokenMinted` or `Error`.
    TokenMint {
        /// Its name: 1 to 64 of `A-Z a-z 0-9 . _ -`, unique.
        name: String,
        /// The rights it holds at most; it can only ever lower what a
        /// connection is granted.
        rights: Rights,
        /// The one session it opens, by name; `None` for any session.
        session: Option<String>,
        /// Its life in seconds: 0 for 24 hours, at most 90 days.
        life_s: u32,
    },
    /// The answer to `TokenMint` (feature `CONTROL`): the only time the
    /// daemon sends a token. Sent to the connection that asked, once.
    TokenMinted {
        /// Its name.
        name: String,
        /// The token. Never in a `Debug` print.
        token: TokenValue,
        /// Wall clock when it ends, in milliseconds since the Unix epoch.
        expires_ms: u64,
    },
    /// Client → daemon: the tokens there are (feature `CONTROL`). As
    /// `TokenMint` for who may ask. Answered `TokenListed` or `Error`.
    TokenList,
    /// The answer to `TokenList` (feature `CONTROL`): what each token
    /// allows and how it was used; never a token and never its hash.
    TokenListed {
        /// At most 64, by name.
        tokens: Vec<TokenInfo>,
    },
    /// Client → daemon: end a token now (feature `CONTROL`). As
    /// `TokenMint` for who may ask. Every control attachment opened with it
    /// is closed. Answered `Done` or `Error`.
    TokenRevoke {
        /// Its name.
        name: String,
    },
    // ------------------------------------------------------------ Sharing
    /// Client → daemon: the state of the shared socket and the other
    /// accounts attached through it (feature `SHARING`). An admin peer
    /// only; never on a connection from another account. Answered
    /// `SharingStatus`, or `SharingStatus2` or `SharingStatus3` as the
    /// client's features allow.
    SharingStatusRequest,
    /// The answer to `SharingStatusRequest` (feature `SHARING`) to a
    /// client that did not negotiate `ACCOUNT_IDS`: accounts by uid only.
    SharingStatus {
        /// The shared socket.
        socket: ShareSocket,
        /// The accounts the daemon admits now, at most 32.
        accounts: Vec<ShareAccount>,
    },
    /// The answer to `SharingStatusRequest` to a client that negotiated
    /// `SHARING` and `ACCOUNT_IDS`: as `SharingStatus`, with each account
    /// named by the system's own identifier (a uid, or a Windows security
    /// identifier), so accounts that have no uid are reported too.
    SharingStatus2 {
        /// The shared socket (or pipe).
        socket: ShareSocket,
        /// The accounts the daemon admits now, root first while it is
        /// connected, at most 32.
        accounts: Vec<ShareAccountById>,
    },
    /// The answer to `SharingStatusRequest` to a client that negotiated
    /// `SHARING`, `ACCOUNT_IDS` and `SHARE_APPLIED`: as `SharingStatus2`,
    /// with the digest of the list the daemon applied last, so that a
    /// command that wrote a list can tell when the daemon has taken it.
    SharingStatus3 {
        /// The shared socket (or pipe).
        socket: ShareSocket,
        /// The accounts the daemon admits now, root first while it is
        /// connected, at most 32.
        accounts: Vec<ShareAccountById>,
        /// SHA-256 of the list the daemon applied last, as the
        /// configuration gave it (every entry's account, role and
        /// sessions); `None` until it has applied one since it started.
        applied: Option<[u8; 32]>,
    },
    /// Daemon → every attached client of a session that negotiated
    /// `ROSTER`, peers from other accounts included: who is attached to
    /// it. The whole list each time, never a change. Sent once after
    /// `Attached`, then when somebody attaches or leaves, and for the
    /// coarse focus and typing marks on a two-second tick; at most one a
    /// second to each client, none while nothing changes.
    Roster {
        /// The session.
        session: SessionId,
        /// Its attachments, at most 24.
        entries: Vec<RosterEntry>,
    },
    // ------------------------------------------------------------ Overview
    /// Client → daemon: every session the connection may list, with its
    /// tabs, panes and parked panes (feature `OVERVIEW`). Answered
    /// `SessionTree`.
    TreeRequest {
        /// Include dormant sessions (never for a peer from another
        /// account).
        dormant: bool,
    },
    /// The answer to `TreeRequest` (feature `OVERVIEW`; at most 1 MiB).
    SessionTree {
        /// The sessions, live ones first.
        sessions: Vec<TreeSession>,
        /// Parts were left out to fit the cap: dormant sessions first,
        /// then folders and program names, then whole sessions.
        truncated: bool,
    },
    /// Client → daemon: the visible screens of one pane, without attaching
    /// (feature `OVERVIEW`). Answered `PanePeeked`, or `Error` about the
    /// pane.
    PanePeek {
        /// The caller's id for this call; the answer repeats it.
        call: u32,
        /// The session the pane belongs to.
        session: SessionId,
        /// The pane.
        pane: PaneId,
    },
    /// The answer to `PanePeek` (feature `OVERVIEW`).
    PanePeeked {
        /// The request's `call`.
        call: u32,
        /// The pane.
        pane: PaneId,
        /// The pane's instance now.
        instance: Instance,
        /// The pane's size: columns.
        cols: u16,
        /// The pane's size: rows.
        rows: u16,
        /// A screen-mode snapshot container without scrollback rows (at
        /// most [`crate::overview::PEEK_CONTAINER_MAX`] bytes).
        container: Vec<u8>,
    },
    // ------------------------------------------------- Programs that drive
    /// Client → daemon: change a session's layout: close a pane, a tab or
    /// the session, add a tab or a split (feature `AUTOMATION`). A
    /// management connection only (never a peer from another account, never
    /// a control connection); the daemon checks the right to manage.
    /// Answered `ManageDone` or `Error`.
    ManageLayout {
        /// The session (resolved by the client).
        session: SessionId,
        /// What to do.
        op: ManageOp,
    },
    /// The answer to `ManageLayout` (feature `AUTOMATION`).
    ManageDone {
        /// The session.
        session: SessionId,
        /// The tab closed or made; for a closed pane its tab, `None` when
        /// the tab went with it; `None` for a closed session.
        tab: Option<TabId>,
        /// The pane closed or made; `None` for a closed tab or session.
        pane: Option<PaneId>,
        /// The session ended with it.
        session_ended: bool,
    },
    /// Client → daemon: every session the connection may list, with every
    /// pane's process facts (feature `AUTOMATION`). Sent where
    /// `TreeRequest` may be. Answered `SessionTree2`.
    TreeRequest2 {
        /// Include dormant sessions (never for a peer from another
        /// account).
        dormant: bool,
    },
    /// The answer to `TreeRequest2` (feature `AUTOMATION`; at most 1 MiB,
    /// cut as `SessionTree`).
    SessionTree2 {
        /// The sessions, live ones first.
        sessions: Vec<TreeSession2>,
        /// Parts were left out to fit the cap.
        truncated: bool,
    },
    /// Client → daemon: rows of a pane with their colours when asked, the
    /// cursor and the pane's modes (feature `AUTOMATION`). A call of a
    /// control attachment, as `PaneCapture`. Answered `PaneCaptured2` or
    /// `CallError`.
    PaneCapture2 {
        /// The caller's id for this call; the answer repeats it.
        call: u32,
        /// Pane.
        pane: PaneId,
        /// Which rows.
        what: CaptureWhat2,
        /// At most this many rows (0: the daemon's limit).
        max_rows: u16,
        /// At most this many bytes of text and colours (0: the daemon's
        /// limit).
        max_bytes: u32,
        /// Each row also with its colours and styles (`StyledRow.ansi`).
        styled: bool,
    },
    /// The answer to `PaneCapture2` (feature `AUTOMATION`).
    PaneCaptured2 {
        /// The request's `call`.
        call: u32,
        /// Pane.
        pane: PaneId,
        /// The pane's instance now.
        instance: Instance,
        /// The geometry epoch the row ids belong to.
        epoch: u64,
        /// The id of the first row of `part.rows`.
        first: u64,
        /// The id of the cursor's row in the grid of the active screen
        /// (what `PaneCaptured.cursor.0` carries); `part.cursor` counts the
        /// same row from the top of the screen.
        cursor_row: u64,
        /// The rows, the history, the cursor, the size and the modes.
        part: ScreenPart,
        /// A limit cut the answer.
        truncated: bool,
        /// Just after the last row returned.
        next: ReadCursor,
    },
    /// Client → daemon: start a session without attaching, and learn its
    /// first tab and pane (feature `AUTOMATION`). A management connection
    /// only. Answered `Created2` or `Error`.
    NewSession2 {
        /// Its name (at most 64 bytes); `None`: the daemon picks one.
        name: Option<String>,
        /// What its first pane runs.
        launch: Launch,
        /// Its size; `None`: the daemon's default.
        size: Option<Area>,
        /// What its panes do when their program ends; `None`: the daemon's
        /// own setting.
        on_exit: Option<PaneOnExit>,
    },
    /// The answer to `NewSession2` (feature `AUTOMATION`).
    Created2 {
        /// The session.
        session: SessionId,
        /// Its name (at most 64 bytes).
        name: String,
        /// Its first tab.
        tab: TabId,
        /// Its first pane.
        pane: PaneId,
    },
    /// Client → daemon: forget a dormant session: its saved state is
    /// removed and it can no longer be resurrected (feature `AUTOMATION`).
    /// A management connection only. Answered `ForgetDone` or `Error`.
    ForgetDormant {
        /// The dormant session.
        target: SessionTarget,
    },
    /// The answer to `ForgetDormant` (feature `AUTOMATION`).
    ForgetDone {
        /// The session forgotten.
        session: SessionId,
        /// Its name (at most 64 bytes).
        name: String,
    },
    /// Client → daemon: type text, pastes and named keys into a pane, in
    /// order (feature `AUTOMATION`). A call of a control attachment that
    /// may write, as `PaneSend`, with the same budget. Answered
    /// `PaneInputDone` or `CallError`.
    PaneInput {
        /// The caller's id for this call; the answer repeats it.
        call: u32,
        /// Pane.
        pane: PaneId,
        /// 1 to 256 items, text of at most `SEND_MAX` bytes over all.
        items: Vec<InputItem>,
    },
    /// The answer to `PaneInput` (feature `AUTOMATION`).
    PaneInputDone {
        /// The request's `call`.
        call: u32,
        /// The bytes handed to the pane's program.
        written: u32,
        /// One per item: the pane's keyboard mode could not tell the key
        /// apart from another (always false for text and pastes).
        lossy: Vec<bool>,
    },
    /// Client → daemon: one paste of up to `PASTE_TEXT_MAX` bytes into a
    /// pane (feature `PASTE`), the whole text in one message of its own
    /// size class: written to the pane's program as one paste (one pair of
    /// brackets when it asked for bracketed paste, filtered as a person's
    /// paste is) in one write. A call of a control attachment that may
    /// write, as `PaneSend`, with the same budget (one write) and one
    /// access-log record. Answered `PaneSent` or `CallError`.
    PanePaste {
        /// The caller's id for this call; the answer repeats it.
        call: u32,
        /// Pane.
        pane: PaneId,
        /// The text, 1 to `PASTE_TEXT_MAX` bytes.
        text: String,
    },
    /// Client → daemon: follow the screens of panes as they change
    /// (feature `AUTOMATION`). Sent where `PanePeek` may be. Answered with
    /// `ScreenFrame`s and, at the end of a pane, `ScreenGone`; a refusal is
    /// `Error` about the pane.
    ScreenWatch {
        /// The caller's id for the watch; a second `ScreenWatch` with the
        /// same id adds panes to it.
        watch: u32,
        /// 1 to 256 panes.
        panes: Vec<WatchTarget>,
        /// Every row also with its colours.
        styled: bool,
        /// History rows in a pane's first frame (at most 2000).
        history: u16,
        /// The shortest time between two frames of a pane (0: 100 ms; else
        /// 50 to 60 000).
        interval_ms: u32,
    },
    /// Client → daemon: a frame was handled (feature `AUTOMATION`). No
    /// answer.
    ScreenAck {
        /// The watch.
        watch: u32,
        /// The pane.
        pane: PaneId,
        /// The frame's `seq`.
        seq: u64,
    },
    /// Daemon → client: a pane's screen (feature `AUTOMATION`).
    ScreenFrame {
        /// The watch.
        watch: u32,
        /// The pane's session.
        session: SessionId,
        /// The pane.
        pane: PaneId,
        /// The pane's instance now.
        instance: Instance,
        /// The frame's number for this pane, from 1.
        seq: u64,
        /// `None`: the whole screen; `Some`: the screen rows `part.rows`
        /// holds, in that order (a screen over the caps of a part).
        changed: Option<Vec<u16>>,
        /// The rows, the history, the cursor, the size and the modes.
        part: ScreenPart,
    },
    /// Daemon → client: no more frames of a pane (feature `AUTOMATION`).
    ScreenGone {
        /// The watch.
        watch: u32,
        /// The pane's session.
        session: SessionId,
        /// The pane.
        pane: PaneId,
        /// Why.
        reason: ScreenEnd,
    },
    /// Client → daemon: stop following panes (feature `AUTOMATION`). No
    /// answer.
    ScreenUnwatch {
        /// The watch.
        watch: u32,
        /// The panes to stop following; empty: every pane of the watch.
        panes: Vec<PaneId>,
    },
    // ------------------------------------------------ A window as a session
    /// Client → daemon: the window's whole environment, for the panes this
    /// connection asks for from now on (feature `CLIENT_ENV`). Taken only
    /// from a local connection of the daemon's own account that may manage,
    /// never by a daemon that runs as root. At most
    /// [`crate::window_session::ENV_VARS_MAX`] variables, as
    /// [`crate::window_session::check_env`] says. Replaces what the
    /// connection sent before. Answered `Done` or `Error`.
    ClientEnv {
        /// Name and value of each variable.
        vars: Vec<(String, String)>,
    },
    /// Client → daemon: start a session with every tab, split and parked
    /// pane of a layout document at once, without attaching (feature
    /// `CLIENT_ENV`). The document's ids are the client's own; the daemon
    /// gives every tab and pane a new one. Answered `SessionBuilt` or
    /// `Error`.
    NewSessionLayout {
        /// The layout: tabs, splits, the active tab, each tab's focus
        /// (first, so a receiver checks its depth as for `LayoutUpdate`).
        layout: LayoutDoc,
        /// Its name (at most 64 bytes); `None`: the daemon picks one.
        name: Option<String>,
        /// When `name` is taken, the daemon takes the next free name after
        /// it instead of refusing.
        free_name: bool,
        /// What each pane runs: `launches[i]` for `layout.panes[i]`.
        launches: Vec<Launch>,
    },
    /// The answer to `NewSessionLayout` and `BreakTab` (feature
    /// `CLIENT_ENV`).
    SessionBuilt {
        /// The session.
        session: SessionId,
        /// Its name (at most 64 bytes).
        name: String,
        /// Its tabs, in the order of the request's document.
        tabs: Vec<TabId>,
        /// Its panes, in the order of the request's `layout.panes` (for a
        /// tab that left its session: the tab's panes, first to last).
        panes: Vec<PaneId>,
    },
    /// Client → daemon: the tab leaves the session this client is attached
    /// to and becomes a session of its own; its panes keep running with
    /// their ids (feature `CLIENT_ENV`). Answered `SessionBuilt` or
    /// `Error`.
    BreakTab {
        /// The tab.
        tab: TabId,
        /// The new session's name (at most 64 bytes); `None`: the daemon
        /// picks one.
        name: Option<String>,
        /// When `name` is taken, the daemon takes the next free name after
        /// it instead of refusing.
        free_name: bool,
    },
    /// Client → daemon: `NewSessionLayout` with what each pane shows above
    /// its new prompt before its program writes (feature `PRELUDE`): a
    /// restored window's kept text and its lines about a program not
    /// started again or a folder that is gone. The daemon writes only text
    /// and colours of it (`window_session::clean_prelude`). Answered
    /// `SessionBuilt` or `Error`, as `NewSessionLayout`.
    NewSessionLayout2 {
        /// As `NewSessionLayout.layout`.
        layout: LayoutDoc,
        /// As `NewSessionLayout.name`.
        name: Option<String>,
        /// As `NewSessionLayout.free_name`.
        free_name: bool,
        /// As `NewSessionLayout.launches`.
        launches: Vec<Launch>,
        /// What `layout.panes[i]` shows first: `preludes[i]`, one per
        /// launch; at most `window_session::PRELUDES_TOTAL_MAX` bytes
        /// together.
        preludes: Vec<Vec<u8>>,
    },
    // ------------------------------------------------------------ Bring here
    /// Client → daemon: bring a session, a tab or a pane of this daemon
    /// into another session (feature `MOVE_IN`). The panes keep running
    /// with their ids. Answered `MovedIn` with the same `call`.
    MoveIn {
        /// The caller's id for this call; the answer repeats it.
        call: u32,
        /// Where it goes.
        into: MoveInto,
        /// What moves.
        what: MoveWhat,
        /// What moved becomes the target's active tab and focused pane.
        select: bool,
        /// The person agreed to what a `NeedsConfirm` answer asked.
        confirmed: bool,
    },
    /// The answer to `MoveIn` and to `BreakPane` (feature `MOVE_IN`).
    MovedIn {
        /// The request's `call`.
        call: u32,
        /// What it came to.
        outcome: MoveOutcome,
    },
    /// Daemon → every client of a session that a move emptied and that
    /// negotiated `MOVE_IN`: the session went into another one. Sent just
    /// before `Bye` with `SessionEnded`.
    SessionMerged {
        /// The session that went away.
        session: SessionId,
        /// The session that holds its tabs and panes now.
        into: SessionId,
        /// That session's name (at most 64 bytes).
        into_name: String,
    },
    /// Client → daemon: the pane leaves the session this client is
    /// attached to and becomes a session of its own, with one tab; it keeps
    /// running with its id (feature `MOVE_IN`). Answered `MovedIn` with the
    /// same `call`.
    BreakPane {
        /// The caller's id for this call; the answer repeats it.
        call: u32,
        /// The pane.
        pane: PaneId,
        /// The new session's name (at most 64 bytes); `None`: the daemon
        /// picks one.
        name: Option<String>,
        /// When `name` is taken, the daemon takes the next free name after
        /// it instead of refusing.
        free_name: bool,
    },
    // ---------------------------------------------------- Who shows a session
    /// Client → daemon: which process and which window this attachment is
    /// shown in (feature `SHOWN`), sent after `Attached` and again when it
    /// changes. No answer.
    ClientPlace {
        /// A random tag the client process chose for its life.
        process: [u8; crate::shown::PROCESS_TAG_LEN],
        /// The window's number in that process.
        window: u64,
        /// The client can bring that window to the front when asked
        /// (`RaiseAsked`).
        raise: bool,
    },
    /// Daemon → client: every view of every session the connection may
    /// list (feature `SHOWN`). Sent right after every `SessionTree`.
    SessionShown {
        /// The sessions (at most `shown::SHOWN_SESSIONS_MAX`, with at most
        /// `shown::SHOWN_VIEWS_TOTAL_MAX` views together).
        sessions: Vec<ShownSession>,
    },
    /// Client → daemon: ask another client to bring its window that shows
    /// a session to the front (feature `SHOWN`). Answered `RaiseDone` with
    /// the same `call`.
    RaiseView {
        /// The caller's id for this call; the answer repeats it.
        call: u32,
        /// The session.
        session: SessionId,
        /// The client whose window should come forward.
        client: ClientId,
        /// The activation token the asking window got from its desktop (1
        /// to 256 bytes of printable ASCII), passed on as it is.
        token: Option<String>,
        /// The tab and pane to show when the window comes forward.
        focus: Option<(TabId, PaneId)>,
    },
    /// The answer to `RaiseView` (feature `SHOWN`).
    RaiseDone {
        /// The request's `call`.
        call: u32,
        /// `RaiseAsked` was sent to the client; whether its window came
        /// forward is its desktop's to decide.
        sent: bool,
    },
    /// Daemon → the client named in a `RaiseView`: bring the window that
    /// shows this session to the front (feature `SHOWN`). No answer.
    RaiseAsked {
        /// The session.
        session: SessionId,
        /// The asking window's activation token, as `RaiseView.token`.
        token: Option<String>,
        /// The tab and pane to show first.
        focus: Option<(TabId, PaneId)>,
    },
    // -------------------------------------------- Figures of the machine
    /// Client → daemon: send this connection samples of the machine's
    /// figures (feature `HOST_STATS`), replacing its last subscription. The
    /// first sample follows at once, then one each period.
    StatsSubscribe {
        /// The period in milliseconds; the daemon clamps it to 1000 to
        /// 60 000 (`host_stats::clamp_every`).
        every_ms: u32,
        /// Which figures: `host_stats::STATS_*` bits; others are ignored.
        what: u32,
        /// The folders whose disks to report (at most 4, each 1 to 4096
        /// bytes without NUL); a peer from another account is sent none.
        disks: Vec<String>,
        /// Names of commands the daemon's own machine defines (at most 8,
        /// each as `host_stats::command_name_ok`); never a command line. A
        /// name it does not define is left out of the samples.
        commands: Vec<String>,
    },
    /// Client → daemon: no more samples (feature `HOST_STATS`). No answer.
    StatsUnsubscribe,
    /// Daemon → client: one sample (feature `HOST_STATS`).
    HostStats(HostSample),
    // -------------------------------------------- The daemon's config file
    /// Client → daemon: say whether you could read your config file, now
    /// and whenever that changes (feature `CONFIG_STATE`). Answered
    /// `ConfigState`; asking again is answered again.
    ConfigWatch,
    /// Daemon → client: whether the daemon could read its config file
    /// (feature `CONFIG_STATE`): the answer to `ConfigWatch`, and sent
    /// again to a connection that asked whenever it changes.
    ConfigState {
        /// `None`: the daemon runs with what the file says. Otherwise one
        /// sentence for a person (at most 4096 bytes): what the daemon
        /// could not read, and that it keeps the settings it had.
        problem: Option<String>,
    },
    // ------------------------------------------ Panes connected with ssh
    /// Client → daemon: a layout intent that opens a pane (`NewTab` or
    /// `Split`; any other is refused) whose program is ssh to a host, built
    /// by the daemon from `remote` (feature `REMOTE_MARKS`). The intent's
    /// own launch gives the profile and the folder; its `argv` is not used.
    /// The daemon keeps the connection's facts with the new pane. Answered
    /// `IntentResult`, as `Intent` is.
    IntentSsh {
        /// Client-chosen id.
        id: IntentId,
        /// The layout revision it was made against.
        rev: u64,
        /// The intent (`NewTab` or `Split`).
        intent: Intent,
        /// The connection (caps in [`crate::remote`]).
        remote: crate::remote::RemoteSpawn,
    },
    /// Client → daemon: the connections of the panes of the
    /// `NewSessionLayout` or `NewSessionLayout2` this connection sends
    /// next (feature `REMOTE_MARKS`): `(i, remote)` for `launches[i]`, at
    /// most one per launch. The daemon starts each such pane as that
    /// connection without command marks and keeps its facts; an entry it
    /// refuses leaves its pane to its launch. Not answered; any other
    /// request of the connection in between drops it.
    LayoutRemotes {
        /// The launch index and the connection (caps in
        /// [`crate::remote`]; at most
        /// [`crate::remote::LAYOUT_REMOTES_MAX`]).
        remotes: Vec<(u32, crate::remote::RemoteSpawn)>,
    },
}

/// What `PairVia` pairs with (supporter-services 7.2, 7.6; J2).
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PairTarget {
    /// The pairing URI of 7.2 as pasted or scanned (at most 1 024 B).
    Uri {
        /// The URI.
        uri: String,
    },
    /// The short form of 7.6: the daemon's address as the user typed it
    /// (`ip:port` or `[ipv6]:port`) and the short code.
    ShortCode {
        /// The daemon's address (at most 255 B).
        endpoint: String,
        /// The short code (at most 64 B; hyphens as group separators).
        short_code: String,
    },
}

/// A step of `RotateDaemonKey` (supporter-services 7.7; J2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RotationStep {
    /// Report the rotation's state only.
    Status,
    /// Create the next key and announce it (`DaemonRotation` to every
    /// connected device and to each device as it connects).
    Begin,
    /// Present the next key from now on: only when due, or with `force`
    /// (devices that did not acknowledge then fail closed and pair again).
    Switch {
        /// Switch before every device acknowledged and before the window
        /// ended.
        force: bool,
    },
}

/// A pane's instance and grid size in `Attached`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PaneHeader {
    /// Pane.
    pub pane: PaneId,
    /// Instance.
    pub instance: Instance,
    /// Grid columns.
    pub cols: u16,
    /// Grid rows.
    pub rows: u16,
}

// ------------------------------------------------------------------ other lanes

/// Lane 1 (spec 6.4, 6.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputMsg {
    /// Encoded keys, mouse or paste for a pane (at most 64 KiB).
    Input {
        /// Pane.
        pane: PaneId,
        /// Increments per message (feature `INPUT_ACKS`).
        input_seq: u32,
        /// Bytes.
        bytes: Vec<u8>,
    },
}

/// Lane 2 (spec 6.4, 6.5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamMsg {
    /// A pane's state (the section container; at most 32 MiB decompressed).
    Snapshot {
        /// Pane.
        pane: PaneId,
        /// Instance.
        instance: Instance,
        /// The stream position it reflects.
        seq: u64,
        /// Byte or screen mode.
        mode: SnapshotMode,
        /// Last `input_seq` written to the PTY.
        input_ack: u32,
        /// Container bytes.
        container: Vec<u8>,
    },
    /// Records from `seq` (whole records, at most 1 MiB).
    Output {
        /// Pane.
        pane: PaneId,
        /// Instance.
        instance: Instance,
        /// Stream position of the first record.
        seq: u64,
        /// Last `input_seq` written to the PTY.
        input_ack: u32,
        /// Encoded records ([`crate::records`]).
        records: Vec<u8>,
    },
    /// The pane's stream ends.
    PaneGone {
        /// Pane.
        pane: PaneId,
        /// Why.
        reason: GoneReason,
    },
}

/// Lane 3 (spec 6.4, 6.6, 6.7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BulkMsg {
    /// History rows (the section container; at most 2000 rows, 8 MiB).
    HistoryPage {
        /// Pane.
        pane: PaneId,
        /// Geometry epoch.
        epoch: u64,
        /// Row id of the first row.
        first_row: u64,
        /// The epoch moved on: discard fetched history and page again.
        stale: bool,
        /// Container bytes.
        container: Vec<u8>,
    },
    /// Part of an image blob.
    BlobChunk {
        /// SHA-256 of the whole blob.
        hash: [u8; 32],
        /// Offset of `bytes`.
        offset: u64,
        /// Blob length.
        total: u64,
        /// Bytes.
        bytes: Vec<u8>,
    },
}

/// Lane 4 (spec 6.4, 6.12; feature `PLUGIN_CHANNELS`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginMsg {
    /// Open a declared channel of a plugin in the daemon's host.
    ChannelOpen {
        /// Chosen by the client.
        chan: ChanId,
        /// Plugin id.
        plugin: String,
        /// Channel name from the plugin's manifest.
        name: String,
    },
    /// The channel is open.
    ChannelOpened {
        /// Channel.
        chan: ChanId,
    },
    /// The channel was refused.
    ChannelRefused {
        /// Channel.
        chan: ChanId,
        /// Why (at most 4 KiB).
        message: String,
    },
    /// Opaque plugin data (at most 64 KiB).
    ChannelData {
        /// Channel.
        chan: ChanId,
        /// Bytes.
        bytes: Vec<u8>,
    },
    /// The channel closed.
    ChannelClose {
        /// Channel.
        chan: ChanId,
        /// Why.
        reason: ChannelCloseReason,
    },
}

/// Any message of version 1.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Message {
    /// Lane 0.
    Control(ControlMsg),
    /// Lane 1.
    Input(InputMsg),
    /// Lane 2.
    Stream(StreamMsg),
    /// Lane 3.
    Bulk(BulkMsg),
    /// Lane 4.
    Plugin(PluginMsg),
}

impl Message {
    /// The lane this message travels on.
    #[must_use]
    pub fn lane(&self) -> Lane {
        match self {
            Self::Control(_) => Lane::Control,
            Self::Input(_) => Lane::Input,
            Self::Stream(_) => Lane::Stream,
            Self::Bulk(_) => Lane::Bulk,
            Self::Plugin(_) => Lane::Plugin,
        }
    }

    /// Whether a connection that negotiated `features` may carry this
    /// message: its bit of [`Message::required_feature`] is there. One
    /// kind has two bits that allow it: `CallError` answers a refused call
    /// of either `COMMANDS` or `CONTROL`, so either bit is enough; and the
    /// which-pane kinds (`WhereAmI`, `Here`, `Nowhere`) are allowed by
    /// `PROMOTE` or `WHERE_AM_I`.
    #[must_use]
    pub fn feature_negotiated(&self, features: u64) -> bool {
        if let Self::Control(ControlMsg::CallError { .. }) = self {
            return features & (features::COMMANDS | features::CONTROL) != 0;
        }
        if let Self::Control(ControlMsg::WhereAmI | ControlMsg::Here { .. } | ControlMsg::Nowhere) =
            self
        {
            return features & (features::PROMOTE | features::WHERE_AM_I) != 0;
        }
        self.required_feature() & !features == 0
    }

    /// The feature bit that must have been negotiated before this message
    /// may be sent (0: none). Sending it otherwise is a protocol error
    /// (spec 6.3). For `CallError` this names `COMMANDS`; `CONTROL` allows
    /// it too, and for `WhereAmI`, `Here` and `Nowhere` it names `PROMOTE`,
    /// which `WHERE_AM_I` stands in for ([`Message::feature_negotiated`]).
    #[must_use]
    pub fn required_feature(&self) -> u64 {
        match self {
            Self::Control(c) => match c {
                ControlMsg::ViewMode(_) | ControlMsg::IndependentFocus { .. } => {
                    features::INDEPENDENT_VIEW
                }
                ControlMsg::TrayPreview { .. } => features::TRAY_PREVIEW,
                ControlMsg::EventsSubscribe { .. } | ControlMsg::EventNotice { .. } => {
                    features::EVENTS
                }
                ControlMsg::WatchRequest(_) | ControlMsg::WatchGranted(_) => features::RELAY_WATCH,
                ControlMsg::BlobRequest { .. } => features::IMAGES,
                ControlMsg::Subscribe {
                    mode: SubscribeMode::Screens,
                    ..
                } => features::SCREEN_MODE,
                ControlMsg::WhereAmI | ControlMsg::Here { .. } | ControlMsg::Nowhere => {
                    features::PROMOTE
                }
                ControlMsg::CommandsRequest { .. }
                | ControlMsg::CommandsReply { .. }
                | ControlMsg::CallError { .. } => features::COMMANDS,
                ControlMsg::CallCancel { .. }
                | ControlMsg::ControlOpen { .. }
                | ControlMsg::ControlOpened { .. }
                | ControlMsg::PaneSend { .. }
                | ControlMsg::PaneSent { .. }
                | ControlMsg::PaneCapture { .. }
                | ControlMsg::PaneCaptured { .. }
                | ControlMsg::PaneRead { .. }
                | ControlMsg::PaneRows { .. }
                | ControlMsg::PaneWait { .. }
                | ControlMsg::PaneWaited { .. }
                | ControlMsg::PaneRun { .. }
                | ControlMsg::PaneRan { .. }
                | ControlMsg::ControlNotice { .. }
                | ControlMsg::ControlKick { .. }
                | ControlMsg::TokenMint { .. }
                | ControlMsg::TokenMinted { .. }
                | ControlMsg::TokenList
                | ControlMsg::TokenListed { .. }
                | ControlMsg::TokenRevoke { .. } => features::CONTROL,
                ControlMsg::SharingStatusRequest | ControlMsg::SharingStatus { .. } => {
                    features::SHARING
                }
                ControlMsg::SharingStatus2 { .. } => features::SHARING | features::ACCOUNT_IDS,
                ControlMsg::SharingStatus3 { .. } => {
                    features::SHARING | features::ACCOUNT_IDS | features::SHARE_APPLIED
                }
                ControlMsg::Roster { .. } => features::ROSTER,
                ControlMsg::TreeRequest { .. }
                | ControlMsg::SessionTree { .. }
                | ControlMsg::PanePeek { .. }
                | ControlMsg::PanePeeked { .. } => features::OVERVIEW,
                ControlMsg::ManageLayout { .. }
                | ControlMsg::ManageDone { .. }
                | ControlMsg::TreeRequest2 { .. }
                | ControlMsg::SessionTree2 { .. }
                | ControlMsg::PaneCapture2 { .. }
                | ControlMsg::PaneCaptured2 { .. }
                | ControlMsg::NewSession2 { .. }
                | ControlMsg::Created2 { .. }
                | ControlMsg::ForgetDormant { .. }
                | ControlMsg::ForgetDone { .. }
                | ControlMsg::PaneInput { .. }
                | ControlMsg::PaneInputDone { .. }
                | ControlMsg::ScreenWatch { .. }
                | ControlMsg::ScreenAck { .. }
                | ControlMsg::ScreenFrame { .. }
                | ControlMsg::ScreenGone { .. }
                | ControlMsg::ScreenUnwatch { .. } => features::AUTOMATION,
                ControlMsg::ClientEnv { .. }
                | ControlMsg::NewSessionLayout { .. }
                | ControlMsg::SessionBuilt { .. }
                | ControlMsg::BreakTab { .. } => features::CLIENT_ENV,
                ControlMsg::PanePaste { .. } => features::PASTE,
                ControlMsg::NewSessionLayout2 { .. } => features::PRELUDE,
                ControlMsg::MoveIn { .. }
                | ControlMsg::MovedIn { .. }
                | ControlMsg::SessionMerged { .. }
                | ControlMsg::BreakPane { .. } => features::MOVE_IN,
                ControlMsg::ClientPlace { .. }
                | ControlMsg::SessionShown { .. }
                | ControlMsg::RaiseView { .. }
                | ControlMsg::RaiseDone { .. }
                | ControlMsg::RaiseAsked { .. } => features::SHOWN,
                ControlMsg::StatsSubscribe { .. }
                | ControlMsg::StatsUnsubscribe
                | ControlMsg::HostStats(_) => features::HOST_STATS,
                ControlMsg::ConfigWatch | ControlMsg::ConfigState { .. } => features::CONFIG_STATE,
                ControlMsg::IntentSsh { .. } | ControlMsg::LayoutRemotes { .. } => {
                    features::REMOTE_MARKS
                }
                c => c.phase6_feature(),
            },
            Self::Input(_) => 0,
            Self::Stream(StreamMsg::Snapshot {
                mode: SnapshotMode::Screens,
                ..
            }) => features::SCREEN_MODE,
            Self::Stream(_) => 0,
            Self::Bulk(BulkMsg::BlobChunk { .. }) => features::IMAGES,
            Self::Bulk(_) => 0,
            Self::Plugin(_) => features::PLUGIN_CHANNELS,
        }
    }

    /// The reassembled-size cap of this message under `l` (spec 6.13):
    /// `hello_bytes` (4 KiB) for the two hellos, the payload cap plus the
    /// arguments plus 1 KiB for `HookCall` and `HookReply` (so a 1 MiB
    /// payload or reply fits), 1 MiB for the other large control kinds,
    /// 64 KiB for other control kinds, and the lane's own
    /// caps for the rest (the decoder applies the same caps).
    #[must_use]
    pub fn size_cap(&self, l: &crate::Limits) -> usize {
        match self {
            Self::Control(ControlMsg::ClientHello { .. } | ControlMsg::ServerHello { .. }) => {
                l.hello_bytes
            }
            Self::Control(ControlMsg::HookCall { .. } | ControlMsg::HookReply { .. }) => {
                l.hook_message_bytes()
            }
            Self::Control(ControlMsg::PanePaste { .. }) => crate::automation::PASTE_BODY_MAX,
            Self::Control(c) => {
                if c.is_large() {
                    l.large_control_bytes
                } else {
                    l.control_bytes
                }
            }
            // Bytes plus postcard overhead.
            Self::Input(_) => l.input_bytes + 64,
            Self::Stream(StreamMsg::Snapshot { .. }) => l.snapshot_bytes + 64,
            Self::Stream(StreamMsg::Output { .. }) => l.output_bytes + 64,
            Self::Stream(StreamMsg::PaneGone { .. }) => l.control_bytes,
            Self::Bulk(BulkMsg::HistoryPage { .. }) => l.history_bytes + 64,
            Self::Bulk(BulkMsg::BlobChunk { .. }) => (64 << 10) + 64,
            Self::Plugin(_) => l.channel_message_bytes + 1024,
        }
    }
}

impl ControlMsg {
    /// The control kinds capped at 1 MiB rather than 64 KiB (spec 6.13).
    #[must_use]
    pub fn is_large(&self) -> bool {
        matches!(
            self,
            Self::LayoutUpdate { .. }
                | Self::Attached { .. }
                | Self::SessionList { .. }
                | Self::ClipboardWrite { .. }
                | Self::ClipboardAnswer { .. }
                | Self::HookCall { .. }
                | Self::HookReply { .. }
                | Self::ManagedApply { .. }
                | Self::KnownDaemonsReply { .. }
                | Self::CommandsReply { .. }
                | Self::ControlOpened { .. }
                | Self::PaneCaptured { .. }
                | Self::PaneRows { .. }
                | Self::PaneRan { .. }
                | Self::TokenListed { .. }
                | Self::SessionTree { .. }
                | Self::PanePeeked { .. }
                | Self::SessionTree2 { .. }
                | Self::PaneCaptured2 { .. }
                | Self::ScreenFrame { .. }
                | Self::ClientEnv { .. }
                | Self::NewSessionLayout { .. }
                | Self::NewSessionLayout2 { .. }
                | Self::LayoutRemotes { .. }
        )
    }

    /// The Phase 6 feature bit of a Phase 6 kind (supporter-services spec
    /// 6.4), else 0.
    #[must_use]
    pub fn phase6_feature(&self) -> u64 {
        match self {
            Self::PairRequest { .. }
            | Self::Paired { .. }
            | Self::InviteCreate { .. }
            | Self::Invitation { .. }
            | Self::InviteCancel { .. }
            | Self::DeviceAdd { .. }
            | Self::DeviceProof { .. }
            | Self::Proof { .. }
            | Self::DevicesList
            | Self::Devices { .. }
            | Self::DeviceSet { .. }
            | Self::DeviceRevoke { .. }
            | Self::EnrollNonce
            | Self::Nonce { .. }
            | Self::EnrollOverSsh { .. }
            | Self::RotateDeviceKey { .. }
            | Self::DaemonRotation { .. }
            | Self::RotationAck { .. }
            | Self::WatchPaired { .. }
            | Self::WatchPairedGranted { .. }
            | Self::PushTarget { .. }
            | Self::NotifyEpoch { .. }
            | Self::TicketRenew
            | Self::TicketIssued { .. }
            | Self::IdentityRequest2 { .. }
            | Self::Dial { .. }
            | Self::Dialed { .. }
            | Self::DaemonInfo
            | Self::DaemonInfoReply { .. }
            | Self::PairVia { .. }
            | Self::PairedVia { .. }
            | Self::PairViaCheck { .. }
            | Self::RotateDaemonKey { .. }
            | Self::DaemonKeyRotation { .. }
            | Self::RotateRoute
            | Self::KnownDaemons
            | Self::KnownDaemonsReply { .. }
            | Self::RotateOwnKey { .. }
            | Self::OwnKeyRotation { .. }
            | Self::DeviceLeave
            | Self::NotifyEpochAck { .. } => features::DEVICES,
            Self::BrokerLinkStatus | Self::BrokerLinkStatusReply { .. } => features::SERVICES,
            Self::ServiceSet { .. }
            | Self::ServiceClear { .. }
            | Self::ServiceStatus { .. }
            | Self::ServiceStatusReply { .. }
            | Self::GrantDeposit { .. }
            | Self::GrantNeeds
            | Self::GrantNeedsReply { .. } => features::SERVICES,
            Self::JoinDeposit { .. }
            | Self::SyncStatus
            | Self::SyncStatusReply(_)
            | Self::JoinFetch { .. }
            | Self::JoinWrap { .. }
            | Self::ManagedApply { .. }
            | Self::ManagedApplied { .. }
            | Self::SyncNow
            | Self::SyncRotate
            | Self::SyncRecovery
            | Self::RecoveryCode { .. }
            | Self::SyncInvite
            | Self::SyncInviteUri { .. }
            | Self::SyncJoin { .. }
            | Self::JoinMint { .. }
            | Self::JoinMinted { .. } => features::SYNC,
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt(m: &Message) {
        let b = postcard::to_stdvec(m).unwrap();
        assert_eq!(&postcard::from_bytes::<Message>(&b).unwrap(), m);
    }

    fn params() -> AttachParams {
        AttachParams {
            role: Role::ReadOnly,
            view: ViewMode::Independent,
            area: Area { cols: 80, rows: 23 },
            cell_px: (9, 18),
            subscribe: Subscription::Visible,
            presence: Presence {
                focused: true,
                idle_ms: 5,
                visible_panes: vec![PaneId(1)],
                tray_expanded: false,
            },
            resume_token: [7; 16],
            resume: Some(Resume {
                daemon_epoch: 42,
                client: ClientId(3),
                panes: vec![ResumePane {
                    pane: PaneId(1),
                    instance: Instance(2),
                    applied_seq: 99,
                    digest: 5,
                }],
                input_seq: 8,
            }),
        }
    }

    #[test]
    fn a_sample_of_every_lane_round_trips() {
        let granted = WatchGranted {
            handle: [1; 16],
            k_notify: [2; 32],
            relay_url: "https://relay.example".into(),
            host_id: "3f9c0a1e5b7d2c48".into(),
            host_label: "prod1".into(),
            deadline_s: 180,
        };
        let msgs = [
            Message::Control(ControlMsg::ClientHello {
                magic: crabitty_brand::SESSION_PROTO_MAGIC,
                versions: [1, 1],
                app_version: "0.0.0".into(),
                client_kind: ClientKind::Tui,
                features: features::ALL_V1,
                conformance_rev: 9,
                saved_state_versions: vec![6, 5],
                max_frame: 1 << 20,
                resume: false,
            }),
            Message::Control(ControlMsg::ServerHello {
                version: 1,
                app_version: "0.0.0".into(),
                daemon_epoch: 1,
                host_label: "h".into(),
                daemon_key_id: Some([3; 16]),
                conformance_rev: 9,
                saved_state_version: 6,
                features: features::ZSTD,
                max_frame: 1 << 16,
                admin: true,
                role_ceiling: Role::ReadWrite,
                limits: LimitSummary::default(),
            }),
            Message::Control(ControlMsg::Attach {
                target: SessionTarget::Name("w".into()),
                params: params(),
            }),
            Message::Control(ControlMsg::NewSession {
                name: None,
                launch: Launch::default(),
                size: Some(Area { cols: 1, rows: 1 }),
                attach: Some(params()),
            }),
            Message::Control(ControlMsg::RelayStatusReply(RelayStatusReply {
                enrollment: Some(RelayEnrollment {
                    url: "u".into(),
                    key_id: "k".into(),
                    interval_s: 60,
                    deadline_s: 180,
                    last: HeartbeatResult::Failed {
                        at_ms: 1,
                        message: "m".into(),
                    },
                    watchers: 1,
                }),
                watching: vec![WatchInfo {
                    handle: [0; 16],
                    host_id: "h".into(),
                    host_label: "l".into(),
                    relay_origin: "o".into(),
                    unreachable: true,
                    last_poll_ms: None,
                    relay_down_since_ms: Some(2),
                }],
            })),
            Message::Control(ControlMsg::WatchInstall { granted }),
            Message::Control(ControlMsg::ConfirmRequest(ConfirmPrompt {
                id: 1,
                plugin: "p".into(),
                title: "t".into(),
                detail: "d".into(),
                accept: "Allow".into(),
                destructive: false,
                always: true,
            })),
            Message::Input(InputMsg::Input {
                pane: PaneId(1),
                input_seq: 2,
                bytes: b"ls\r".to_vec(),
            }),
            Message::Stream(StreamMsg::Output {
                pane: PaneId(1),
                instance: Instance(1),
                seq: 10,
                input_ack: 2,
                records: vec![3],
            }),
            Message::Bulk(BulkMsg::BlobChunk {
                hash: [9; 32],
                offset: 0,
                total: 1,
                bytes: vec![0],
            }),
            Message::Plugin(PluginMsg::ChannelClose {
                chan: 1,
                reason: ChannelCloseReason::PluginGone,
            }),
        ];
        for m in &msgs {
            rt(m);
        }
    }

    #[test]
    fn features_and_caps() {
        let l = crate::Limits::default();
        let m = Message::Control(ControlMsg::LayoutUpdate {
            doc: crate::layout::tests_support::doc(),
        });
        assert_eq!(m.size_cap(&l), 1 << 20);
        assert_eq!(m.required_feature(), 0);
        let m = Message::Control(ControlMsg::Ping { nonce: 1 });
        assert_eq!(m.size_cap(&l), 64 << 10);
        // Hooks: a payload or reply of exactly 1 MiB fits with the rest.
        let m = Message::Control(ControlMsg::HookReply { reply: None });
        assert_eq!(m.size_cap(&l), (1 << 20) + 16 * 4096 + 1024);
        // The hellos: 4 KiB, as the decoder (spec 6.13).
        let m = Message::Control(ControlMsg::ServerHello {
            version: 1,
            app_version: String::new(),
            daemon_epoch: 1,
            host_label: String::new(),
            daemon_key_id: None,
            conformance_rev: 9,
            saved_state_version: 6,
            features: 0,
            max_frame: 1 << 16,
            admin: true,
            role_ceiling: Role::ReadWrite,
            limits: LimitSummary::default(),
        });
        assert_eq!(m.size_cap(&l), 4 << 10);
        let m = Message::Plugin(PluginMsg::ChannelOpened { chan: 1 });
        assert_eq!(m.required_feature(), features::PLUGIN_CHANNELS);
        assert_eq!(m.lane(), Lane::Plugin);
        let m = Message::Control(ControlMsg::Subscribe {
            panes: vec![],
            mode: SubscribeMode::Screens,
        });
        assert_eq!(m.required_feature(), features::SCREEN_MODE);
    }
}
