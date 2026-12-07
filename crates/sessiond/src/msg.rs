//! The session actor's message queue and the daemon's internal seams
//! (spec 3.3, 26.2). Complete (WP-0); the integration owner's file: wave-2
//! packages code against it and ask for new variants.
//!
//! Ids here are wire ids; on the daemon a wire id is the `core::layout` id
//! of the same name (spec 3.4), so `PaneId(p.0)` converts either way.

use std::path::PathBuf;
use std::sync::mpsc::SyncSender;
use std::time::Duration;

use crabitty_config::dirs::AppDirs;
use crabitty_session_proto::ids::{ChanId, ClientId, PaneId, SessionId};
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, HeartbeatResult, Notification, RelayStatusReply, Role,
};
use crabitty_session_transport::{Endpoint, PeerInfo, PeerKind};

pub use crabitty_session_proto::msg::{WatchGranted, WatchRequest};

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
    Bye(crabitty_session_proto::msg::ByeReason),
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
        msg: crabitty_session_proto::msg::PluginMsg,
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

/// What the actor holds for a window that is handing over
/// ([`ActorMsg::AdoptReserve`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdoptHold {
    /// The session's id.
    pub session: SessionId,
    /// The name held: the one asked for, or with `free_name` the first
    /// free one after it.
    pub name: String,
    /// One id per tab.
    pub tabs: Vec<u64>,
    /// One id per pane, parked ones included.
    pub panes: Vec<PaneId>,
}

/// Why [`ActorMsg::AdoptReserve`] was refused, with a text for a person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdoptRefusal {
    /// A running or saved session has the name.
    NameTaken(String),
    /// A limit of the daemon.
    Limits(String),
    /// Another window holds the daemon.
    Busy(String),
    /// Anything else.
    Other(String),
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
    Pane(PaneId, crabitty_core::PaneEvent),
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
    /// (the bus its `[notify]` rules, spec 13.2): the actor takes its own
    /// part from the reloaded configuration
    /// (`actor::ActorConfig::reloadable_from`, the pane factory, the
    /// default colours of running panes, the files, the connection
    /// server), re-checks what depends on the services (trigger taps,
    /// 13.3) and clears a problem it had with the file.
    ConfigReloaded(Box<crabitty_config::Config>),
    /// A reload the daemon could not use (the file does not parse, or a
    /// service running as root refused a setting in it): the settings in
    /// force stay, and the sentence is what connections that asked are
    /// told (`ConfigState`) until a reload is used.
    ConfigRefused(String),
    /// The `sessiond.control` settings as the reloaded configuration has
    /// them (they apply at once, session-control spec 14).
    ControlSettings(crate::control::ControlSettings),
    /// The worker of the token table finished a job (session-control 6.2).
    TokenStore(crate::control::tokens::Done),
    /// The `[sessiond.status_command]` table as the reloaded configuration
    /// has it: the commands a status bar of a session may name.
    StatusCommands(
        std::collections::BTreeMap<String, crabitty_config::status_bar::StatusCommandDef>,
    ),
    /// Tests only: the role of the client attached on a connection
    /// changes in place.
    #[cfg(test)]
    TestRole(ConnId, Role),
    /// Tests only: how many output passes ran, and the number of the last
    /// one that found output.
    #[cfg(test)]
    TestPasses(std::sync::mpsc::Sender<(u64, u64)>),
    /// Tests only: how many sampler threads of the machine's figures are
    /// alive, and how many samples were taken since the daemon started.
    #[cfg(test)]
    TestStats(std::sync::mpsc::Sender<(usize, u64)>),
    /// Tests only: runs on the actor's thread with the actor (handed as
    /// `Any`, the actor being private to the crate), between two messages.
    #[cfg(test)]
    TestProbe(TestProbe),
    /// The sharing list as configured and resolved (at start, after an
    /// applied reload, and again every few minutes): the actor applies it
    /// in one turn, closing every connection of another account that the
    /// new list does not cover in full.
    Sharing(crate::sharing::ListUpdate),
    /// The reader of a connection from another account refused a kind it
    /// may not send (named here); the actor writes it to the access log at
    /// most once a minute for that connection.
    GuestRefused(ConnId, &'static str),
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
    /// Window hand-over (window-handover 4): holds `name` and fresh ids
    /// for a window that is about to hand its panes over. One hold at a
    /// time; it ends with `Adopt` or `AdoptRelease`.
    AdoptReserve {
        /// The session's name.
        name: String,
        /// Tabs.
        tabs: u32,
        /// Panes shown in tabs.
        panes: u32,
        /// Parked panes.
        parked: u32,
        /// A taken name is replaced by the first free one after it
        /// (`name-2`, …), as for a new window's session.
        free_name: bool,
        /// The held ids, or why not.
        reply: std::sync::mpsc::Sender<Result<AdoptHold, AdoptRefusal>>,
    },
    /// Ends the hold of this session id, if it is still held.
    AdoptRelease(SessionId),
    /// Makes the held session from the window's layout; its panes are the
    /// ones the factory took over (as `Import`, but the session is new:
    /// `session.created` is raised and one `Promote` record written). The
    /// reply names the panes that could not be started, or says why
    /// nothing was made.
    Adopt {
        /// The layout with the held ids.
        saved: Box<crate::persist::SavedSession>,
        /// The window's process (the socket's peer), for the record;
        /// `None` when the system could not tell it.
        pid: Option<u32>,
        /// Its user (the socket's peer; ours).
        uid: u32,
        /// Panes not started, or the failure.
        reply: std::sync::mpsc::Sender<Result<Vec<PaneId>, String>>,
    },
    /// Whether a session with this id runs.
    AdoptQuery {
        /// The session.
        session: SessionId,
        /// The answer.
        reply: std::sync::mpsc::Sender<bool>,
    },
    /// Phase 6 (supporter-services spec 4.4): the device registry removed
    /// this device; the actor closes every connection authenticated by it,
    /// then answers on `done` (before the `DeviceRevoke` is answered).
    DeviceRevoked {
        /// The device key's id.
        key_id: KeyId,
        /// Answered once the connections are closed.
        done: SyncSender<()>,
    },
    /// Phase 6 (supporter-services 7.7): a daemon key rotation began; the
    /// actor sends this `DaemonRotation` to every connected device that
    /// negotiated `DEVICES` (each device that connects later gets it from
    /// the registry).
    DaemonRotationAnnounce(ControlMsg),
    /// Stop.
    Shutdown(ShutdownReason),
}

/// Tests only: a closure [`ActorMsg::TestProbe`] runs, given the actor.
#[cfg(test)]
pub type TestProbeFn = Box<dyn FnOnce(&mut (dyn std::any::Any + 'static)) + Send>;

/// Tests only: what [`ActorMsg::TestProbe`] runs on the actor's thread.
#[cfg(test)]
pub struct TestProbe(
    /// Called with the actor.
    pub TestProbeFn,
);

#[cfg(test)]
impl std::fmt::Debug for TestProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TestProbe")
    }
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
        mode: crabitty_session_proto::msg::SubscribeMode,
        /// What the client holds of it after a dropped transport.
        resume: Option<crabitty_session_proto::msg::ResumePane>,
    },
    /// Stop streaming this pane; the scheduler sends `PaneGone` with the
    /// reason (after anything already queued for it).
    Stop {
        /// The pane.
        pane: PaneId,
        /// Why.
        reason: crabitty_session_proto::msg::GoneReason,
    },
}

/// The actor's handle on one connection (`crate::conn::ConnHandle` for a
/// real connection, an in-process port in `crate::testing`). Never blocks
/// the actor: everything is queued.
pub trait ConnPort: Send + Sync {
    /// Queues a message (any lane) for the connection; `false` when the
    /// connection is gone.
    fn send(&self, m: crabitty_session_proto::msg::Message) -> bool;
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
    /// Ends the connection now, from the calling thread: the transport is
    /// shut down before this returns, and anything still queued may be
    /// lost (revocation, supporter-services 4.4: closed before the
    /// request is answered). Default: [`close`](Self::close).
    fn shutdown_now(&self) {
        self.close();
    }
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
    /// The TLS exporter of a `Tls` or `Broker` connection (supporter-
    /// services spec 5.1, 7.7, 10.2); `None` for local and SSH peers.
    pub exporter: Option<std::sync::Arc<dyn ExporterSource>>,
}

impl std::fmt::Debug for ConnInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnInfo")
            .field("kind", &self.kind)
            .field("features", &self.features)
            .field("peer", &self.peer)
            .field("exporter", &self.exporter.is_some())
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
    fn raise(&self, e: crabitty_notify::Event);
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
    fn bus_events(&self, e: &[crabitty_notify::Event]);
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
            code: crabitty_session_proto::msg::ErrorCode::Unsupported,
            message: "the relay agent is not in this build of the daemon".into(),
            about: crabitty_session_proto::msg::ErrorAbout::Request,
        }
    }
    /// The daemon stops; `clean` (not a live upgrade) sends `bye`.
    fn stop(&self, clean: bool) {
        let _ = clean;
    }
    /// The configuration was reloaded: the new `[relay]` table.
    fn reconfigure(&self, relay: &crabitty_config::remote::Relay) {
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
    /// Phase 6 (supporter-services spec 4.2): a device paired.
    Pair,
    /// A device revoked or expired.
    Revoke,
    /// A device's role, name or expiry changed.
    RoleChange,
    /// A device rotated its key.
    DeviceKeyRotate,
    /// The daemon key rotation was announced or completed.
    DaemonKeyRotate,
    /// The TLS listener's address changed.
    BindChange,
    /// A grant was deposited.
    GrantDeposit,
    /// Failed authentications and rate-limit hits, summarised.
    AuthFailureSummary,
    /// A dial for a local client (supporter-services 6.5): target kind,
    /// daemon key id, outcome.
    Dial,
    /// Managed notification rules applied or removed (supporter-services
    /// 12; the detail carries the document's SHA-256).
    ManagedApply,
    /// A paired device removed itself with `DeviceLeave` (mobile spec
    /// 18.2): its key id.
    DeviceLeave,
    /// A window of this user handed its panes over and became a session
    /// (window-handover 4): the window's pid, the pane count in the
    /// detail.
    Promote,
    /// A control attachment opened (session-control spec 8): its id and
    /// what it was granted.
    ControlOpen,
    /// A control attachment closed.
    ControlClose,
    /// A control attachment wrote to a pane: how many bytes and their
    /// SHA-256, never the bytes unless the owner turned that on.
    ControlSend,
    /// A control attachment typed a command line at a pane's prompt: as
    /// [`AccessAction::ControlSend`].
    ControlRun,
    /// A control attachment read rows of a pane.
    ControlCapture,
    /// A write of a control attachment was refused after the pane was
    /// found; the detail names the refusal.
    ControlRefused,
    /// A client removed a control attachment.
    ControlKick,
    /// A plugin of the daemon wrote to a pane (session-control 11): its
    /// id, how many bytes and their SHA-256, and how a person decided when
    /// one was asked. Written before the bytes reach the pane.
    PluginWrite,
    /// A plugin of the daemon read rows of a pane: summed as the reads of
    /// a control attachment are.
    PluginRead,
    /// A token was made, or a request for one refused (session-control
    /// 6.2): its name and rights, the person who allowed it, or the
    /// refusal in the detail. Never the token, never its hash.
    TokenMint,
    /// A token was revoked: its name and rights.
    TokenRevoke,
    /// A token ended: its name and rights, and in the detail how many
    /// control attachments that were open with it were closed.
    TokenExpired,
    /// Sharing with another account (session-sharing 9.1): the list in
    /// force gained an entry, or an entry a role or sessions; at start,
    /// one for every entry that counts. The entry's uid; the detail names
    /// the account, the role and the sessions.
    ShareAllow,
    /// The list in force lost an entry, or an entry a role or sessions, or
    /// its name now resolves to another uid or to none: the old uid, what
    /// changed and how many connections were closed.
    ShareDeny,
    /// The shared socket was made, removed, or could not be made.
    ShareSocket,
    /// Connections to the shared socket from accounts that are not listed,
    /// summarised at most once a minute.
    ShareRefused,
    /// A peer from another account looked at a pane's screen without
    /// attaching (the overview's preview, remote-sessions 28): the session,
    /// and in the detail the account's name and the pane. At most one record
    /// a minute for each connection and pane.
    Peek,
    /// A session, a tab or a pane was brought into another session of this
    /// daemon (bring here): the session that took it, and in the detail
    /// what moved and where from ("tab @12 from work"). No program ended.
    Moved,
}

/// What an access-log record about a control attachment says beyond the
/// fields of every record (session-control spec 8). A field that does not
/// apply stays `None` and is left out of the line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ControlAccess {
    /// The control attachment's id.
    pub control: u64,
    /// The pane a call was about.
    pub pane: Option<u64>,
    /// How many bytes were written or returned.
    pub bytes: Option<u64>,
    /// How many rows were returned.
    pub rows: Option<u32>,
    /// How many calls the line sums up.
    pub calls: Option<u32>,
    /// SHA-256 (hex) of the bytes written, or of the returned rows
    /// joined with line feeds.
    pub sha256: Option<String>,
    /// The name of the token the attachment opened with.
    pub token: Option<String>,
    /// The rights granted, by name.
    pub rights: Option<String>,
    /// The start of the written text, when the setting for it is on.
    pub text: Option<String>,
    /// The text is longer than what was kept.
    pub text_cut: Option<bool>,
    /// The plugin of the daemon the record is about (its id); the record
    /// then names no control attachment.
    pub plugin: Option<String>,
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
    /// More, for a record about a control attachment.
    pub control: Option<Box<ControlAccess>>,
}

/// What became of a record given to [`Persist::access_try`].
#[derive(Debug)]
pub enum Handed {
    /// The log's writer has it.
    Taken,
    /// The writer's queue is full; the record is given back.
    Full(AccessRecord),
    /// The log is closed; it takes nothing more.
    Closed,
}

/// Layout files and the access log (WP-PERSIST implements).
pub trait Persist: Send + Sync {
    /// A session's layout changed (debounced 1 s by the implementation).
    fn layout_changed(&self, s: SessionId, doc: &LayoutDoc, launch: &[LaunchFacts]);
    /// Appends an access-log record.
    fn access(&self, r: AccessRecord);
    /// Hands over a record that must be in the log before what it
    /// describes happens (a write by a control attachment, session-control
    /// spec 5.10), without waiting: the writer's queue takes it now, or the
    /// record comes back so that the caller can try again later. The
    /// caller does not go on until it was [`Handed::Taken`].
    fn access_try(&self, r: AccessRecord) -> Handed {
        self.access(r);
        Handed::Taken
    }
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
    /// `setsid` first (`--detach`), and the standard streams go to
    /// `/dev/null` right after the bind.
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
    /// The start was refused because of the account the service runs as:
    /// real and effective uids that differ, a folder or file that failed
    /// the chain check as root, or a feature a root service does not run.
    /// The sentence a person reads.
    Privilege(String),
    /// Another daemon holds the lock.
    AlreadyRunning,
    /// A directory failed the checks (spec 18.1).
    UnsafePath(PathBuf),
    /// The transport failed.
    Transport(crabitty_session_transport::TransportError),
    /// Anything else.
    Failed(String),
    /// Not implemented by this build (WP-0 skeleton).
    Unsupported(&'static str),
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Privilege(m) => f.write_str(m),
            Self::AlreadyRunning => f.write_str("a session daemon is already running"),
            Self::UnsafePath(p) => write!(f, "refusing unsafe path {}", p.display()),
            Self::Transport(e) => e.fmt(f),
            Self::Failed(m) => f.write_str(m),
            Self::Unsupported(w) => write!(f, "not implemented yet: {w}"),
        }
    }
}

impl std::error::Error for DaemonError {}

// ------------------------------------------------ Phase 6 ports
//
// The daemon packages of Phase 6 (supporter-services spec 27.2.1, 27.3)
// meet only through these traits and the actor's dispatch
// (`crate::actor::phase6`). Complete as traits (WP-0); each is optional in
// `crate::actor::Ports`, and a kind whose port is absent answers
// `Error{Unsupported}`.

pub use crabitty_crypto::{KeyId, PublicKey};
pub use crabitty_session_proto::msg::{BrokerState, DialTarget};

/// A connection's TLS exporter (RFC 8446 7.5): label `PROTOCOL_CONTEXT ‖
/// " " ‖ label_suffix`, 32 bytes; `None` when the connection has no TLS
/// session or the export failed.
pub trait ExporterSource: Send + Sync {
    /// The exporter value.
    fn exporter(&self, label_suffix: &str, context: Option<&[u8]>) -> Option<[u8; 32]>;
}

/// The device registry, pairing, roles and rotation (WP-DEVICES;
/// `crate::devices`). Answers the `DEVICES` kinds the actor routes to it,
/// `JoinDeposit` and `JoinFetch` (the join wrap travels with the
/// invitation), `DaemonInfo` and `IdentityRequest2`.
pub trait DevicesPort: Send + Sync {
    /// After every handshake (5.1): the device's attach ceiling and whether
    /// it is an admin; `None` for an unknown, revoked or expired key.
    fn lookup(&self, key: &PublicKey) -> Option<(Role, bool)>;
    /// Answers one request of `peer` on `conn`. Blocking: called on a
    /// request worker, never on the actor.
    fn answer(
        &self,
        peer: &PeerInfo,
        conn: ConnId,
        c: ControlMsg,
        tls: Option<&dyn ExporterSource>,
    ) -> ControlMsg;
    /// Registers what runs when a device is revoked (4.4): the actor
    /// closes its connections before the revocation is answered. More
    /// than one may be registered (the broker link, the grant agent); each
    /// also runs when a device's role is lowered or its expiry passes, so a
    /// listener that does more than close connections checks
    /// [`DevicesPort::registered`] first.
    fn on_revoke(&self, f: Box<dyn Fn(KeyId) + Send + Sync>);
    /// The unpaired path (7.3): an unpaired `Tls` or `Broker` connection's
    /// one `PairRequest`, with the key its handshake proved and its
    /// exporter. Returns the answer and, on success, the connection's new
    /// `PeerInfo` (the connection then continues as an attach
    /// connection); any failure is `Error{Forbidden}` and the caller
    /// closes. Blocking: never on the actor.
    fn pair(
        &self,
        key: &PublicKey,
        peer: &PeerInfo,
        c: ControlMsg,
        tls: &dyn ExporterSource,
    ) -> (ControlMsg, Option<PeerInfo>);
    /// Why `devices.json` was refused (4.2); `Some` keeps the TLS listener
    /// and the broker link off.
    fn refused(&self) -> Option<String>;
    /// Whether a device key id is registered and unexpired.
    fn registered(&self, id: &KeyId) -> bool;
    /// The name a registered device was paired under, for the list of who
    /// is attached that an admin client sees. `None` when it is not
    /// registered or not known here.
    fn device_name(&self, id: &KeyId) -> Option<String> {
        let _ = id;
        None
    }
    /// The denied broker ticket ids and their expiry (8.5), for the deny
    /// list after a reconnection.
    fn denied_tickets(&self) -> Vec<([u8; 16], u64)>;
    /// The `DaemonRotation` to send a device as it connects (7.7), if a
    /// daemon key rotation is running.
    fn daemon_rotation(&self) -> Option<ControlMsg>;
    /// Records a device's push target (10.3; `None` removes it): the
    /// service agent answers `PushTarget`, the registry owns the file.
    fn set_push(&self, id: &KeyId, push: Option<crabitty_pairing::PushEntry>)
    -> Result<(), String>;
    /// Records a device's new `K_notify` epoch (10.2; only forward).
    fn set_notify_epoch(&self, id: &KeyId, epoch: u32) -> Result<(), String>;
    /// `RotateDaemonKey` (7.7; J2): the actor has checked the peer (admin
    /// on a local or SSH connection). Answers `DaemonKeyRotation` or
    /// `Error`; `Switch` only when due or forced. Blocking: on a request
    /// worker.
    fn rotate_daemon(&self, step: crabitty_session_proto::msg::RotationStep) -> ControlMsg;
}

/// The grant agent, service URLs, deposits, paired-device watches and push
/// targets (WP-SERVICES; `crate::services`).
pub trait ServicesPort: Send + Sync {
    /// Answers `ServiceSet`, `ServiceClear`, `ServiceStatus`,
    /// `GrantDeposit`, `GrantNeeds`, `WatchPaired` and `PushTarget`.
    /// Blocking: on a request worker.
    fn answer(&self, peer: &PeerInfo, c: ControlMsg) -> ControlMsg;
    /// The deposited or requested tunnel grant, for the broker link.
    fn tunnel_grant(&self) -> Option<crabitty_grant::Grant>;
    /// The sync grant of the device subject this daemon holds (11.4, 13.2;
    /// J3), unexpired. Blocking (the key store).
    fn sync_grant(&self) -> Option<crabitty_grant::Grant> {
        None
    }
    /// Asks the sync service's grant endpoint now for the device subject
    /// (after a sync `401`, 11.4; J3): `not_entitled` for that subject is
    /// reported as such. Blocking (the network).
    fn renew_sync_grant(&self) -> crate::sync::Renewal {
        crate::sync::Renewal::Unavailable("no grant agent in this daemon".into())
    }
    /// A device connected over TLS or the broker (10.2; J3; amended in
    /// Phase 7): the `NotifyEpoch` to send on that connection when its
    /// `K_notify` epoch rolled over (derived from this connection's
    /// exporter), or, on a connection granted `EPOCH_ACK` (`acks`), when
    /// the device has not acknowledged its current epoch. Blocking (the
    /// key store): never on the actor.
    fn notify_epoch_on_attach(
        &self,
        peer: &PeerInfo,
        tls: &std::sync::Arc<dyn ExporterSource>,
        acks: bool,
    ) -> Option<ControlMsg> {
        let _ = (peer, tls, acks);
        None
    }
    /// `NotifyEpochAck { epoch }` from a device (10.2 as amended in Phase
    /// 7): no answer. Blocking (the key store): never on the actor.
    fn notify_epoch_ack(&self, peer: &PeerInfo, epoch: u32, tls: &dyn ExporterSource) {
        let _ = (peer, epoch, tls);
    }
    /// The configuration was reloaded.
    fn reconfigure(&self, cfg: &crabitty_config::Config);
    /// The daemon stops.
    fn stop(&self);
}

/// The sync agent (WP-SYNCD; `crate::sync`).
pub trait SyncPort: Send + Sync {
    /// Answers `SyncStatus`. Blocking: on a request worker.
    fn answer(&self, peer: &PeerInfo, c: ControlMsg) -> ControlMsg;
    /// The configuration or a synced file changed.
    fn config_changed(&self);
    /// The daemon stops.
    fn stop(&self);
}

/// Dialling network targets for local clients (WP-DIAL; `crate::dial`).
/// Takes the local connection over: after `Dialed` it is a byte splice
/// (6.5).
pub trait DialPort: Send + Sync {
    /// Dials `target` for `peer` and splices it with `local`.
    fn dial(
        &self,
        peer: &PeerInfo,
        target: DialTarget,
        local: Box<dyn crabitty_session_transport::Transport>,
    );
    /// `PairVia` (supporter-services 6.4, 7.3, 7.6, 13.2; J2): pairs this
    /// desktop's device identity with the daemon `c` names, stores the
    /// pinned daemon in the known-daemons file, and answers `PairedVia`,
    /// `PairViaCheck` or `Error`. The actor has checked that `peer` is a
    /// local peer. Blocking: on a request worker.
    fn pair_via(&self, peer: &PeerInfo, c: ControlMsg) -> ControlMsg;
    /// `KnownDaemons` (6.5, 15 "Connect"): the known-daemons file as
    /// `KnownDaemonList`, or `Error`. The actor has checked that the peer
    /// is local. Blocking: on a request worker.
    fn known_daemons(&self) -> ControlMsg {
        ControlMsg::Error {
            code: crabitty_session_proto::msg::ErrorCode::Unsupported,
            message: "this daemon has no known-daemons file".into(),
            about: crabitty_session_proto::msg::ErrorAbout::Request,
        }
    }
    /// `RotateOwnKey` (7.7, `devices rotate-key`): moves every known
    /// daemon to the device's next key and answers `OwnKeyRotation`, or
    /// `Error`. The actor has checked that the peer is local. Blocking.
    fn rotate_own_key(&self, finish: bool) -> ControlMsg {
        let _ = finish;
        ControlMsg::Error {
            code: crabitty_session_proto::msg::ErrorCode::Unsupported,
            message: "this daemon cannot rotate the device key".into(),
            about: crabitty_session_proto::msg::ErrorAbout::Request,
        }
    }
    /// The daemon stops (before it waits for its connections): later
    /// `Dial` and `PairVia` requests are refused, every live dial is shut
    /// down on both sides and its threads are waited for until `deadline`;
    /// `false` when some had not ended by then.
    fn stop(&self, deadline: std::time::Instant) -> bool {
        let _ = deadline;
        true
    }
}

/// The daemon's broker link (WP-BROKERD; `crate::broker`).
pub trait BrokerPort: Send + Sync {
    /// The link's state (`DaemonInfo`, `doctor`).
    fn state(&self) -> BrokerState;
    /// A fresh ticket for a paired device and the broker URL it is for
    /// (without credential), for `TicketRenew` (8.4); `None` without a
    /// registration.
    fn ticket(&self, device: &KeyId) -> Option<(crabitty_broker_client::Ticket, String)>;
    /// Sends ticket ids to the broker's deny list (8.5).
    fn deny(&self, tids: Vec<[u8; 16]>);
    /// `RotateRoute` (8.3, 8.5; J3): a new routing id; the link
    /// re-registers with it.
    ///
    /// # Errors
    /// No broker link is configured.
    fn rotate_route(&self) -> Result<(), String> {
        Err("this daemon has no broker link".into())
    }
    /// The named limits the broker announced (9.4; `BrokerLinkStatus`).
    fn limits(&self) -> std::collections::BTreeMap<String, u64> {
        std::collections::BTreeMap::new()
    }
    /// The latest refusal that did not end the registration: reason and
    /// named limit (`BrokerLinkStatus`).
    fn last_refusal(&self) -> Option<(String, Option<String>)> {
        None
    }
    /// Why the link does not run as configured (`BrokerLinkStatus`).
    fn last_error(&self) -> Option<String> {
        None
    }
    /// The brokered path's failure counters (6.3; `DaemonInfo`, J3).
    fn counters(&self) -> crabitty_session_proto::msg::DaemonCounters {
        crabitty_session_proto::msg::DaemonCounters::default()
    }
    /// The configuration was reloaded.
    fn reconfigure(&self, cfg: &crabitty_config::Config);
    /// The daemon stops.
    fn stop(&self);
}

/// The `push` channel kind (10.3; WP-SERVICES; `crate::push`).
pub trait PushPort: Send + Sync {
    /// Seals and sends one delivery to every paired device with an
    /// enabled push target.
    fn deliver(&self, d: &crabitty_notify::Delivery) -> Result<(), crabitty_notify::DeliveryError>;
}

/// Managed notification rules (12; WP-SYNCD; `crate::managed`).
pub trait ManagedPort: Send + Sync {
    /// Validates and stores a document (empty removes the rules): the
    /// channel secrets the host is missing, or the diagnostics.
    fn apply(&self, doc: &str) -> Result<Vec<String>, Vec<crabitty_notify::Diagnostic>>;
    /// The stored document, parsed.
    fn current(&self) -> Option<toml::Table>;
}
