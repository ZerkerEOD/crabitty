//! The session actor's message queue and the daemon's internal seams
//! (spec 3.3, 26.2). Complete (WP-0); the integration owner's file: wave-2
//! packages code against it and ask for new variants.
//!
//! Ids here are wire ids; on the daemon a wire id is the `core::layout` id
//! of the same name (spec 3.4), so `PaneId(p.0)` converts either way.

use std::path::PathBuf;
use std::sync::mpsc::SyncSender;
use std::time::Duration;

use hermitty_config::dirs::AppDirs;
use hermitty_session_proto::ids::{ChanId, ClientId, PaneId, SessionId};
use hermitty_session_proto::layout::LayoutDoc;
use hermitty_session_proto::msg::{
    ClientKind, ControlMsg, HeartbeatResult, Notification, RelayStatusReply, Role,
};
use hermitty_session_transport::{Endpoint, PeerInfo, PeerKind};

pub use hermitty_session_proto::msg::{WatchGranted, WatchRequest};

/// The `relay status` answer.
pub type RelayStatus = RelayStatusReply;

/// A connection, numbered by the daemon (never reused within its life).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnId(pub u64);

/// A timer the actor set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimerId(pub u64);

/// Why a connection closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloseReason {
    /// The peer closed (end of stream).
    Eof,
    /// The peer sent `Bye`.
    Bye(hermitty_session_proto::msg::ByeReason),
    /// A protocol violation (logged once per connection with the peer).
    Protocol(String),
    /// No frame for 30 s (spec 6.11).
    Timeout,
    /// An I/O error.
    Io(String),
    /// The actor closed it (detach, kick, shutdown).
    Closed,
}

/// Why the daemon stops.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShutdownReason {
    /// `kill-server`.
    KillServer,
    /// Nothing to do for `sessiond.exit_when_idle`.
    Idle,
    /// `SIGTERM`, `SIGHUP`, `SIGINT` or the unit stopping.
    Signal,
    /// A live upgrade handed over (spec 4.4).
    Upgrade,
}

/// A hook call routed to the plugin host (spec 16.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookCall {
    /// The connection it came on.
    pub conn: ConnId,
    /// Plugin id.
    pub plugin: String,
    /// Arguments (at most 16 of at most 4 KiB).
    pub args: Vec<String>,
    /// Standard input (at most 1 MiB).
    pub payload: Vec<u8>,
    /// `<P>_PANE` of the caller.
    pub pane: Option<PaneId>,
    /// The caller's parent chain reaches that pane's shell (spec 16.3).
    pub verified: bool,
    /// The caller's pid (peer credentials).
    pub pid: Option<u32>,
}

/// Where a hook's reply goes. Dropping it without sending is "no
/// decision" (fail open, spec 16.3).
#[derive(Debug)]
pub struct HookReplyTx(pub SyncSender<Option<Vec<u8>>>);

impl HookReplyTx {
    /// Sends the reply (`None`: no decision). A caller that went away is
    /// ignored.
    pub fn send(self, reply: Option<Vec<u8>>) {
        let _ = self.0.try_send(reply);
    }
}

/// A plugin channel message between connections and the plugin host
/// (spec 6.12), with the client's identity and role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelMsg {
    /// A client opens a declared channel.
    Open {
        /// Connection.
        conn: ConnId,
        /// Client.
        client: ClientId,
        /// Its role (read-only clients may open `observe` channels).
        role: Role,
        /// Channel.
        chan: ChanId,
        /// Plugin id.
        plugin: String,
        /// Channel name.
        name: String,
    },
    /// Data from a client (already dropped by the core for read-only
    /// clients on `observe` channels).
    Data {
        /// Connection.
        conn: ConnId,
        /// Channel.
        chan: ChanId,
        /// Bytes (at most 64 KiB).
        bytes: Vec<u8>,
    },
    /// A client closed the channel or went away.
    Close {
        /// Connection.
        conn: ConnId,
        /// Channel.
        chan: ChanId,
    },
}

/// From the plugin host to the actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginMsg {
    /// The host has requests: call `PluginBridge::take_requests`.
    RequestsReady,
    /// A message for a client's channel.
    ToClient {
        /// Connection.
        conn: ConnId,
        /// The lane 4 message.
        msg: hermitty_session_proto::msg::PluginMsg,
    },
    /// The host stopped (crash or disabled); its channels are closed.
    HostStopped(String),
}

/// From the bus thread to the actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventsMsg {
    /// A desktop-channel delivery for the session's GUI clients (spec
    /// 14.4); the actor picks the client.
    Desktop {
        /// The session it concerns; `None`: any GUI connected.
        session: Option<SessionId>,
        /// The notification.
        delivery: Notification,
        /// Answered with whether a client took it (no GUI client: the
        /// bus shows it through the helper instead, spec 14.4).
        taken: DesktopAck,
    },
    /// An event for clients that subscribed (`EventNotice`, feature
    /// `EVENTS`): its 12.1 JSON.
    Notice {
        /// The session it concerns.
        session: Option<SessionId>,
        /// Type string (for the clients' filters).
        kind: String,
        /// JSON.
        json: String,
    },
}

/// The actor's answer to [`EventsMsg::Desktop`]: whether a GUI client
/// took the notification. Dropping it unanswered counts as taken (the
/// behaviour before the answer existed). Compares equal to any other (it
/// carries no data a test would compare).
#[derive(Clone, Debug, Default)]
pub struct DesktopAck(pub Option<SyncSender<bool>>);

impl DesktopAck {
    /// Answers (once; a gone asker is ignored).
    pub fn answer(&self, taken: bool) {
        if let Some(tx) = &self.0 {
            let _ = tx.try_send(taken);
        }
    }
}

impl PartialEq for DesktopAck {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for DesktopAck {}

/// From the relay-agent and watcher threads to the actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayMsg {
    /// The last heartbeat's result.
    Heartbeat(HeartbeatResult),
    /// A watched host changed state (the watcher already raised the event
    /// on the bus).
    Watch {
        /// Handle.
        handle: [u8; 16],
        /// Unreachable now.
        unreachable: bool,
    },
    /// A relay has not been reachable for 10 minutes (spec 15.4): shown on
    /// next attach.
    Diagnostic(String),
}

/// The actor's queue (spec 3.3).
#[derive(Debug)]
pub enum ActorMsg {
    /// A connection passed its peer check and hello.
    Accepted(ConnId, PeerInfo),
    /// A control message from a connection (lane 0).
    Control(ConnId, ControlMsg),
    /// A connection closed.
    ConnClosed(ConnId, CloseReason),
    /// A pane event from a pane's threads.
    Pane(PaneId, hermitty_core::PaneEvent),
    /// A timer fired.
    Timer(TimerId),
    /// From the plugin host.
    Plugin(PluginMsg),
    /// From the bus.
    Events(EventsMsg),
    /// From the relay threads.
    Relay(RelayMsg),
    /// A hook call to route (the reader answers on `HookReplyTx`).
    Hook(HookCall, HookReplyTx),
    /// The configuration was reloaded and the services took their part
    /// (the bus its `[notify]` rules, spec 13.2): the actor re-checks what
    /// depends on them (trigger taps, 13.3).
    ConfigReloaded,
    /// From an adopted tmux session's worker (spec 11.1; WP-TMUXI).
    Tmux(SessionId, crate::tmux::adopt::AdoptEvent),
    /// A live upgrade's new daemon brings the handed sessions back (spec
    /// 4.4): each dormant session by id, with the panes the factory took
    /// over, without the signs of a resurrection (no `session.created`, no
    /// access-log record, whatever `sessiond.resurrect` says). The reply
    /// says, per session, why it did not come back.
    Import {
        /// The handed sessions.
        ids: Vec<SessionId>,
        /// `(session, why not)` for each one that failed.
        reply: std::sync::mpsc::Sender<Vec<(SessionId, String)>>,
    },
    /// Stop.
    Shutdown(ShutdownReason),
}

// ------------------------------------------------ actor and connections

/// What the actor tells a connection's scheduler about streams (the
/// scheduler, `crate::conn`, carries them out: snapshots, records,
/// credits, resume decisions).
#[derive(Clone, Debug)]
pub enum StreamCmd {
    /// Stream this pane to the connection: a snapshot (or, when `resume`
    /// is given and ADR 0115's conditions hold, records from its
    /// `applied_seq`), then records.
    Start {
        /// The pane.
        pane: crate::panes::PaneHandle,
        /// Byte or screen mode as asked.
        mode: hermitty_session_proto::msg::SubscribeMode,
        /// What the client holds of it after a dropped transport.
        resume: Option<hermitty_session_proto::msg::ResumePane>,
    },
    /// Stop streaming this pane; the scheduler sends `PaneGone` with the
    /// reason (after anything already queued for it).
    Stop {
        /// The pane.
        pane: PaneId,
        /// Why.
        reason: hermitty_session_proto::msg::GoneReason,
    },
}

/// The actor's handle on one connection (`crate::conn::ConnHandle` for a
/// real connection, an in-process port in `crate::testing`). Never blocks
/// the actor: everything is queued.
pub trait ConnPort: Send + Sync {
    /// Queues a message (any lane) for the connection; `false` when the
    /// connection is gone.
    fn send(&self, m: hermitty_session_proto::msg::Message) -> bool;
    /// A stream instruction for the scheduler.
    fn stream(&self, c: StreamCmd);
    /// Publishes the attached client's input routes (role and the panes it
    /// may type into), read by the connection's reader without asking the
    /// actor (spec 3.3). Sent on every attach, detach, role and pane-set
    /// change.
    fn set_routes(&self, r: crate::conn::Routes) {
        let _ = r;
    }
    /// Flushes what is queued (best effort, bounded) and closes.
    fn close(&self);
}

/// What a connection registers with the actor after its hello.
#[derive(Clone)]
pub struct ConnInfo {
    /// Where to send.
    pub port: std::sync::Arc<dyn ConnPort>,
    /// Client kind from the hello.
    pub kind: ClientKind,
    /// Negotiated features.
    pub features: u64,
    /// The client engine's conformance revision.
    pub conformance_rev: u32,
    /// The saved-state version snapshots use.
    pub saved_state_version: u32,
    /// The peer (after the bridge preamble, if any).
    pub peer: PeerInfo,
}

impl std::fmt::Debug for ConnInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnInfo")
            .field("kind", &self.kind)
            .field("features", &self.features)
            .field("peer", &self.peer)
            .finish_non_exhaustive()
    }
}

/// Presence-derived facts for rules (spec 12.4), sent on change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FactsUpdate {
    /// Session.
    pub session: Option<SessionId>,
    /// Panes shown by a focused following read-write client.
    pub focused_panes: Vec<PaneId>,
    /// Panes some client shows.
    pub visible_panes: Vec<PaneId>,
    /// A client is attached to the session.
    pub client_attached: bool,
    /// A client is connected to the daemon.
    pub app_running: bool,
    /// Minimum idle minutes over attached clients; `None`: none attached.
    pub idle_minutes: Option<u32>,
}

/// The event bus (WP-EVENTS implements; WP-DAEMON calls).
pub trait Bus: Send + Sync {
    /// Raises an event (rate-limited into the bus, spec 4.5).
    fn raise(&self, e: hermitty_notify::Event);
    /// Updates the presence facts.
    fn facts(&self, f: FactsUpdate);
}

/// The headless plugin host as the actor sees it (WP-PHOST implements).
pub trait PluginsPort: Send + Sync {
    /// Routes a hook call; the reply goes to `reply` (or is dropped: no
    /// decision).
    fn hook(&self, c: HookCall, reply: HookReplyTx);
    /// Routes a channel message.
    fn channel(&self, m: ChannelMsg);
    /// Events for plugins that subscribed (`events2`).
    fn bus_events(&self, e: &[hermitty_notify::Event]);
}

/// The relay agent and watchers (WP-RELAYD implements).
pub trait RelayPort: Send + Sync {
    /// Grants a watch on this (the watched) daemon (spec 15.2).
    fn watch_request(&self, r: WatchRequest) -> Result<WatchGranted, String>;
    /// Installs a granted watch on this (the watcher's) daemon.
    fn install(&self, g: WatchGranted) -> Result<(), String>;
    /// Enrols with a relay.
    fn enroll(&self, url: &str, token: &str) -> Result<(), String>;
    /// `relay status`.
    fn status(&self) -> RelayStatus;
    /// Answers a relay control request of 6.4 (`IdentityRequest`,
    /// `WatchRequest`, `WatchInstall`, `Unwatch`, `UnwatchHost`,
    /// `RelayEnroll`, `RelayStatus`). Blocking: called on a request worker,
    /// never on the actor. `admin`: an admin peer with a read-write
    /// ceiling and no read-only attachment on that connection.
    fn answer(&self, admin: bool, c: ControlMsg) -> ControlMsg {
        let _ = (admin, c);
        ControlMsg::Error {
            code: hermitty_session_proto::msg::ErrorCode::Unsupported,
            message: "the relay agent is not in this build of the daemon".into(),
            about: hermitty_session_proto::msg::ErrorAbout::Request,
        }
    }
    /// The daemon stops; `clean` (not a live upgrade) sends `bye`.
    fn stop(&self, clean: bool) {
        let _ = clean;
    }
    /// The configuration was reloaded: the new `[relay]` table.
    fn reconfigure(&self, relay: &hermitty_config::remote::Relay) {
        let _ = relay;
    }
}

/// What a pane was started with, for resurrection (spec 5.10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchFacts {
    /// Pane.
    pub pane: PaneId,
    /// Profile.
    pub profile: Option<String>,
    /// Program and arguments.
    pub argv: Vec<String>,
    /// Directory (OSC 7 or `/proc`).
    pub cwd: Option<PathBuf>,
    /// Title.
    pub title: String,
}

/// What an access-log record is about (spec 16.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccessAction {
    /// `new`.
    New,
    /// Attach.
    Attach,
    /// Detach.
    Detach,
    /// Resume after a dropped transport.
    Resume,
    /// Kill a session.
    Kill,
    /// Rename a session.
    Rename,
    /// `kill-server`.
    KillServer,
    /// Relay enrolment.
    Enroll,
    /// A watch granted, installed or removed.
    Watch,
    /// A refused connection or request.
    Refused,
}

/// One access-log record (spec 16.5); the hash chain is added by
/// WP-PERSIST.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessRecord {
    /// Daemon wall clock, ms since the Unix epoch.
    pub time_ms: u64,
    /// What.
    pub action: AccessAction,
    /// Session, when one is concerned.
    pub session: Option<SessionId>,
    /// Client kind, after the hello.
    pub client_kind: Option<ClientKind>,
    /// Role.
    pub role: Option<Role>,
    /// Transport.
    pub transport: PeerKind,
    /// Peer pid.
    pub pid: Option<u32>,
    /// Peer uid.
    pub uid: Option<u32>,
    /// SSH client address from the bridge preamble.
    pub bridge_addr: Option<String>,
    /// A short reason for refusals (no secrets, no content).
    pub detail: Option<String>,
}

/// Layout files and the access log (WP-PERSIST implements).
pub trait Persist: Send + Sync {
    /// A session's layout changed (debounced 1 s by the implementation).
    fn layout_changed(&self, s: SessionId, doc: &LayoutDoc, launch: &[LaunchFacts]);
    /// Appends an access-log record.
    fn access(&self, r: AccessRecord);
    /// A session ended for good (killed, its last pane closed,
    /// `kill-server`): its files go. Not called when the daemon stops
    /// otherwise (its sessions become dormant, spec 5.10).
    fn session_ended(&self, _s: SessionId) {}
    /// A pane closed: its scrollback file goes.
    fn pane_closed(&self, _s: SessionId, _pane: PaneId) {}
    /// Writes everything pending now (clean exit).
    fn flush(&self) {}
}

/// How the daemon starts.
#[derive(Clone, Debug)]
pub struct DaemonOptions {
    /// The endpoint to listen on.
    pub endpoint: Endpoint,
    /// Directories (state, runtime, config).
    pub dirs: AppDirs,
    /// The config file to load (`None`: the platform location).
    pub config: Option<PathBuf>,
    /// Stay in the foreground (`--foreground`, the user unit); else
    /// `setsid` first (`--detach`).
    pub foreground: bool,
    /// Take over from a running daemon (`--take-over`, spec 4.4).
    pub take_over: bool,
    /// How long the actor waits between timer checks at most: a backstop,
    /// as it wakes on messages and on its nearest deadline (tests may
    /// shorten it).
    pub tick: Duration,
}

/// Why the daemon could not start or stopped with an error.
#[derive(Debug)]
pub enum DaemonError {
    /// Refused to run as root (spec 4.3).
    Root,
    /// Another daemon holds the lock.
    AlreadyRunning,
    /// A directory failed the checks (spec 18.1).
    UnsafePath(PathBuf),
    /// The transport failed.
    Transport(hermitty_session_transport::TransportError),
    /// Anything else.
    Failed(String),
    /// Not implemented by this build (WP-0 skeleton).
    Unsupported(&'static str),
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Root => f.write_str("the session daemon refuses to run as root"),
            Self::AlreadyRunning => f.write_str("a session daemon is already running"),
            Self::UnsafePath(p) => write!(f, "refusing unsafe path {}", p.display()),
            Self::Transport(e) => e.fmt(f),
            Self::Failed(m) => f.write_str(m),
            Self::Unsupported(w) => write!(f, "not implemented yet: {w}"),
        }
    }
}

impl std::error::Error for DaemonError {}
