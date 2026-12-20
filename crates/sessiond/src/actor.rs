//! The session actor (spec 3.3): one thread owning every session model, client registry and timer, processing `msg::ActorMsg`.
//!
//! Owner: WP-DAEMON (spec 26.3).
//!
//! The actor owns the sessions, the client slots and every timer; it is
//! the only writer of layouts and the only thread that spawns, resizes and
//! ends panes. Other threads reach it through [`ActorHandle`]: the
//! connection threads (WP-STREAM) register a connection after its hello
//! ([`ActorHandle::register`]), post its control messages, and route input
//! straight to panes with [`ActorHandle::input_target`] (input never
//! passes through the actor, spec 3.3).
//!
//! [`run_daemon`] is the daemon's whole start-up in the order spec 4.2 and
//! 4.3 fix: refuse root, process hardening, **bind the endpoint before any
//! other side effect**, then directories, configuration, the key store and
//! the threads. (`--detach`'s `setsid` comes before all of it, in the
//! session executable.)

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant, SystemTime};

use crabitty_config::model::OnExit;
use crabitty_core::PaneEvent;
use crabitty_core::layout::{PaneId as CorePane, TabId as CoreTab, WindowId};
use crabitty_core::session_layout::{Effect, LayoutRules, SessionLayout};
use crabitty_core::stream::RingConfig;
use crabitty_session_proto::ids::{ClientId, PaneId, SessionId};
use crabitty_session_proto::intent::{Intent, Launch, SizePolicy};
use crabitty_session_proto::layout::{ExitDoc, PaneFacts, PaneMetaDoc};
use crabitty_session_proto::msg::{
    AttachParams, ByeReason, ClientKind, ControlMsg, ErrorAbout, ErrorCode, GoneReason, Message,
    PaneHeader, Role, SessionTarget, Subscription, ViewMode,
};
use crabitty_session_proto::token::TokenValue;
use crabitty_session_proto::{features, text};
use crabitty_session_transport::{PeerInfo, PeerKind, Scope};
use crabitty_vt_core::Event;

use crate::clients::{
    ClientSlot, DaemonInfo, INTENTS_PER_SEC, RESUME_GRACE, RateLimiter, clamp_area, effective_role,
};
use crate::limits::DaemonLimits;
use crate::msg::{
    AccessAction, AccessRecord, ActorMsg, Bus, CloseReason, ConnId, ConnInfo, FactsUpdate,
    LaunchFacts, Persist, PluginsPort, RelayPort, ShutdownReason, StreamCmd,
};
use crate::panes::{PaneFactory, PaneHandle, PaneTable, WakeQueue};
use crate::sessions::{self, Session};
use crate::sizing::{self, FocusReports};

// Programs that drive sessions (feature AUTOMATION): one file for each
// part, so that each is filled without touching the others.
mod capture2;
mod commands;
mod control;
mod facts;
mod folders;
mod idle;
mod manage;
// Bring here (feature MOVE_IN).
mod movein;
mod overview;
mod phase6;
mod relay_glue;
// Only the relay daemon tests (Unix) read it.
#[cfg(all(test, unix))]
pub(crate) use relay_glue::RELAY_WORKERS;
mod roster;
mod running;
mod screen_watch;
pub(crate) mod services;
mod sharing;
// Who shows a session (feature SHOWN).
mod shown;
// Figures of the session's machine (feature HOST_STATS).
mod stats;
mod whereami;
// A window that is a session from its first frame (feature CLIENT_ENV).
mod winproto;

/// The answer to a request of programs that drive sessions whose handling
/// this build does not have yet (`Error{Unsupported}`). No request is
/// answered so in this build; the next kind added starts with it.
#[allow(dead_code)]
pub(crate) const NOT_BUILT_YET: &str =
    "This build of the session daemon does not have this command yet.";

pub(crate) use sharing::INTENT_REFUSED;

pub use folders::FOLDER_CHECK;
pub use services::{DaemonPanes, channel_secret_service};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Daemon wall clock in milliseconds since the Unix epoch.
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// How long a clipboard read waits for the client (spec 5.8).
pub const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The answer to a client that may write but is not an admin, for an
/// operation that takes one (kill, rename, detach others, size policy,
/// stopping the daemon).
pub const FORBIDDEN_ADMIN: &str = "only the owner or an admin device can do this";

/// What a window is told (`ConfigState`) after a reload whose file does not
/// parse.
pub const CONFIG_UNREADABLE: &str =
    "The session daemon could not read your config file; it keeps the settings it had.";

/// What a window is told after a reload that a daemon running as root
/// refused (a setting it does not allow).
pub const CONFIG_REFUSED_AS_ROOT: &str = "The session daemon runs as root and does not allow a setting in your config file; it keeps the settings it had.";

/// What a window is told when the daemon could not read the file when it
/// started.
pub const CONFIG_UNREADABLE_AT_START: &str = "The session daemon could not read your config file when it started; it runs with the default settings.";

/// When a change of a setting the daemon reads takes effect in a running
/// daemon ([`DAEMON_KEYS`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Follows {
    /// At the reload, for what runs (within the limits each entry of
    /// [`DAEMON_KEYS`] notes).
    AtOnce,
    /// For panes started after the reload.
    NewPanes,
    /// When the daemon starts again.
    Restart,
}

/// Every setting the daemon's own start and reload read ([`actor_config`],
/// [`ActorConfig::reloadable_from`], the pane factories, the connection
/// server, the layout files), with when a changed value takes effect. One
/// list, so the settings table can be compared with it. The services that
/// reload on their own in [`watch_config`] (relay, broker, listener,
/// notifications, sync, sharing, plugins) are not here.
///
/// Within `AtOnce`: the colours reach running panes (their defaults; a
/// colour a program set itself stays); `sessiond.size_policy` is the
/// policy of sessions made after the reload; `session.snapshot_history_rows`
/// applies to connections made after it; `tmux.adopt` adopts the tmux
/// sessions it names that are not adopted yet (one taken out stays
/// adopted); `tmux.pause_after` applies to adoptions started after it;
/// `sessiond.dormant_days` forgets at once the dormant sessions older than
/// the new value. `sessiond.host_label` and `sessiond.host_tags` are
/// copied by the event bus, the relay agent, the plugin host and the
/// device registry when they start, so they wait for a restart. The
/// shells a pane factory offers as profiles (`profile_detection.*`) are
/// looked at when a pane starts, as the profiles are.
pub const DAEMON_KEYS: &[(&str, Follows)] = &[
    ("theme", Follows::AtOnce),
    ("colors.foreground", Follows::AtOnce),
    ("colors.background", Follows::AtOnce),
    ("colors.cursor", Follows::AtOnce),
    ("colors.palette", Follows::AtOnce),
    ("shell.on_exit", Follows::AtOnce),
    ("sessiond.size_policy", Follows::AtOnce),
    ("sessiond.exit_when_idle", Follows::AtOnce),
    ("sessiond.persist_scrollback", Follows::AtOnce),
    ("sessiond.dormant_days", Follows::AtOnce),
    ("tmux.adopt", Follows::AtOnce),
    ("tmux.pause_after", Follows::AtOnce),
    ("session.snapshot_history_rows", Follows::AtOnce),
    ("sessiond.control.enabled", Follows::AtOnce),
    ("sessiond.control.default_rights", Follows::AtOnce),
    ("sessiond.control.log_text", Follows::AtOnce),
    ("sessiond.status_command", Follows::AtOnce),
    ("shell.program", Follows::NewPanes),
    ("shell.args", Follows::NewPanes),
    ("shell.login", Follows::NewPanes),
    ("shell.working_directory", Follows::NewPanes),
    ("shell.env", Follows::NewPanes),
    ("shell.term", Follows::NewPanes),
    ("scrollback.lines", Follows::NewPanes),
    ("scrollback.max_memory", Follows::NewPanes),
    ("shell_integration.enabled", Follows::NewPanes),
    ("jobs.enabled", Follows::NewPanes),
    ("profile", Follows::NewPanes),
    ("default_profile", Follows::NewPanes),
    ("profile_detection.enabled", Follows::NewPanes),
    ("profile_detection.hidden", Follows::NewPanes),
    ("sessiond.output_ring", Follows::NewPanes),
    ("sessiond.limits.sessions", Follows::Restart),
    ("sessiond.limits.panes_per_session", Follows::Restart),
    ("sessiond.limits.panes", Follows::Restart),
    ("sessiond.limits.tabs_per_session", Follows::Restart),
    ("sessiond.limits.clients_per_session", Follows::Restart),
    ("sessiond.limits.clients", Follows::Restart),
    ("sessiond.limits.pending_connections", Follows::Restart),
    ("sessiond.limits.image_budget", Follows::Restart),
    ("sessiond.limits.event_rate", Follows::Restart),
    ("sessiond.limits.control_per_session", Follows::Restart),
    ("sessiond.limits.control", Follows::Restart),
    ("sessiond.limits.screen_watch.connections", Follows::Restart),
    ("sessiond.limits.screen_watch.panes", Follows::Restart),
    ("sessiond.resurrect", Follows::Restart),
    ("sessiond.host_label", Follows::Restart),
    ("sessiond.host_tags", Follows::Restart),
    ("tmux.path", Follows::Restart),
];

/// How often the daemon forgets the dormant sessions older than
/// `sessiond.dormant_days` while it runs (and at every reload).
pub const DORMANT_EXPIRY_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// The other wave-2 packages' services, as the actor calls them. Each is
/// optional: a daemon without one behaves as if the service had nothing
/// to do (tests, and this package before integration).
#[derive(Clone, Default)]
pub struct Ports {
    /// The event bus (WP-EVENTS).
    pub bus: Option<Arc<dyn Bus>>,
    /// Layout files and the access log (WP-PERSIST).
    pub persist: Option<Arc<dyn Persist>>,
    /// The headless plugin host (WP-PHOST).
    pub plugins: Option<Arc<dyn PluginsPort>>,
    /// The relay agent and watchers (WP-RELAYD).
    pub relay: Option<Arc<dyn RelayPort>>,
    /// The event bus itself (panes, monitors, the desktop channel, `notify
    /// test`); `bus` is the same object as a trait.
    pub events: Option<Arc<crate::events::Events>>,
    /// The layout files, scrollback and access log; `persist` is the same
    /// object as a trait.
    pub files: Option<Arc<crate::persist::FilePersist>>,
    /// Dormant sessions found at start (spec 5.10).
    pub dormant: Vec<crate::persist::DormantSession>,
    /// The headless plugin host itself (requests, prompts, activity);
    /// `plugins` is the same object as a trait.
    pub host: Option<Arc<crate::plugins::DaemonPlugins>>,
    /// The view of the daemon's panes the plugin host reads.
    pub panes_view: Option<Arc<DaemonPanes>>,
    /// The key store (channel secrets, the access log's identity).
    pub key_store: Option<Arc<dyn crabitty_crypto::KeyStore>>,
    // Phase 6 (supporter-services spec 27.2.1): `None` answers the kinds
    // `Error{Unsupported}` (`phase6`).
    /// The device registry and pairing (WP-DEVICES).
    pub devices: Option<Arc<dyn crate::msg::DevicesPort>>,
    /// The grant agent and service URLs (WP-SERVICES).
    pub services: Option<Arc<dyn crate::msg::ServicesPort>>,
    /// The sync agent (WP-SYNCD).
    pub sync: Option<Arc<dyn crate::msg::SyncPort>>,
    /// Dialling for local clients (WP-DIAL).
    pub dial: Option<Arc<dyn crate::msg::DialPort>>,
    /// The broker link (WP-BROKERD).
    pub broker: Option<Arc<dyn crate::msg::BrokerPort>>,
    /// The `push` channel kind (WP-SERVICES).
    pub push: Option<Arc<dyn crate::msg::PushPort>>,
    /// Managed notification rules (WP-SYNCD).
    pub managed: Option<Arc<dyn crate::msg::ManagedPort>>,
    /// The shared socket for other accounts of this machine (Linux).
    pub share: Option<Arc<dyn crate::sharing::SharePort>>,
}

impl std::fmt::Debug for Ports {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ports")
            .field("bus", &self.bus.is_some())
            .field("persist", &self.persist.is_some())
            .field("plugins", &self.plugins.is_some())
            .field("relay", &self.relay.is_some())
            .field("events", &self.events.is_some())
            .field("files", &self.files.is_some())
            .field("dormant", &self.dormant.len())
            .field("host", &self.host.is_some())
            .field("devices", &self.devices.is_some())
            .field("services", &self.services.is_some())
            .field("sync", &self.sync.is_some())
            .field("dial", &self.dial.is_some())
            .field("broker", &self.broker.is_some())
            .field("push", &self.push.is_some())
            .field("managed", &self.managed.is_some())
            .field("share", &self.share.is_some())
            .finish()
    }
}

/// The actor's settings.
#[derive(Clone, Debug)]
pub struct ActorConfig {
    /// Limits (spec 4.5).
    pub limits: DaemonLimits,
    /// Size policy of new sessions.
    pub policy: SizePolicy,
    /// Exit after this long with nothing to do; `None` never.
    pub exit_when_idle: Option<Duration>,
    /// Longest wait between timer checks.
    pub tick: Duration,
    /// How long after input to a pane the panes' folders are read again
    /// ([`FOLDER_CHECK`]; tests shorten it).
    pub folder_check: Duration,
    /// Layout rules (tab position, restore rule); the limits are applied
    /// on top.
    pub rules: LayoutRules,
    /// `shell.on_exit`.
    pub on_exit: OnExit,
    /// The endpoint path (for `<P>_SESSION`, spec 5.11).
    pub socket: PathBuf,
    /// What the daemon says in `ServerHello`.
    pub info: DaemonInfo,
    /// `sessiond.resurrect` (spec 5.10).
    pub resurrect: crabitty_config::remote::Resurrect,
    /// `[tmux]` (spec 11.1, 21): adoption of local tmux sessions.
    pub tmux: crate::tmux::adopt::TmuxSettings,
    /// `[sessiond.control]`: what programs that control a session may do.
    pub control: crate::control::ControlSettings,
    /// The daemon's own account name, as the clients of a session see it
    /// in the list of who is attached (sanitised, at most 64 bytes).
    pub owner: String,
    /// The service runs as root: tmux adoption and relay requests are
    /// refused.
    pub root: bool,
    /// `[sessiond.status_command]`: the commands a status bar of a session
    /// may name, from this machine's own configuration.
    pub status_commands: BTreeMap<String, crabitty_config::status_bar::StatusCommandDef>,
}

/// What [`ActorConfig::reloadable_from`] changed that the actor acts on
/// at once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reloaded {
    /// `sessiond.exit_when_idle`: the idle count starts again.
    pub idle: bool,
    /// `tmux.adopt`: the sessions it names are adopted.
    pub adopt: bool,
    /// `sessiond.output_ring`: the greeting's limit summary says it.
    pub output_ring: bool,
}

impl ActorConfig {
    /// Takes from a reloaded configuration what may change while the
    /// daemon runs: the size policy of new sessions, the idle exit,
    /// `shell.on_exit`, the output ring of new panes, `tmux.adopt` and
    /// `tmux.pause_after`. Everything else stays as the daemon started:
    /// the other limits, `sessiond.resurrect`, `tmux.path`, the host label
    /// ([`DAEMON_KEYS`]); the control settings and status commands have
    /// their own messages. Says what changed that needs more than the
    /// value.
    pub fn reloadable_from(&mut self, c: &crabitty_config::Config) -> Reloaded {
        let exit_when_idle =
            (!c.sessiond.exit_when_idle.is_zero()).then(|| c.sessiond.exit_when_idle.as_std());
        let output_ring =
            DaemonLimits::from_config(&c.sessiond.limits, c.sessiond.output_ring.as_bytes())
                .output_ring;
        // `tmux.path` is resolved at the start only; nothing is looked up
        // here (no search path given).
        let tmux = crate::tmux::adopt::TmuxSettings::from_config(&c.tmux, None);
        let changed = Reloaded {
            idle: exit_when_idle != self.exit_when_idle,
            adopt: tmux.adopt != self.tmux.adopt,
            output_ring: output_ring != self.limits.output_ring,
        };
        self.policy = sizing::configured_policy(c.sessiond.size_policy);
        self.exit_when_idle = exit_when_idle;
        self.on_exit = c.shell.on_exit;
        self.limits.output_ring = output_ring;
        self.tmux.adopt = tmux.adopt;
        self.tmux.pause_after_s = tmux.pause_after_s;
        changed
    }
}

/// One attached connection's input route (spec 3.3: the reader checks
/// role and pane against it without asking the actor).
#[derive(Debug)]
pub struct Route {
    /// The attached client.
    pub client: ClientId,
    /// The attachment's role.
    pub role: Role,
    /// Its session.
    pub session: SessionId,
    /// The session's panes now.
    pub panes: BTreeSet<PaneId>,
    /// Stamp of the last input (for the `active` policy and the clipboard
    /// target); kept across route updates, shared with the connection's
    /// input sinks.
    pub last_input: Arc<AtomicU64>,
}

/// A connection's input sink for one pane: the pane's own sink, and the
/// connection's last-input stamp (the `active` policy and the clipboard's
/// active client, spec 5.4, 5.8).
struct StampedInput {
    inner: Arc<dyn crate::stream::InputSink>,
    last: Arc<AtomicU64>,
    stamps: Arc<AtomicU64>,
    nudge: ActorHandle,
    /// The pane's note of who writes to it, and this connection's name
    /// there (`typed_by` of command records).
    typed: Option<(Arc<commands::TypedBy>, Arc<str>)>,
}

impl crate::stream::InputSink for StampedInput {
    fn write(&self, bytes: Vec<u8>) {
        let stamp = self.stamps.fetch_add(1, Ordering::Relaxed) + 1;
        let mine = self.last.swap(stamp, Ordering::Relaxed);
        if let Some((typed, label)) = &self.typed {
            typed.note(label);
        }
        self.inner.write(bytes);
        self.nudge.input_seen();
        // Another connection typed since this one did (or this is its
        // first input): the `active` size policy may pick another client.
        if mine + 1 != stamp {
            self.nudge.nudge();
        }
    }
    fn queued(&self) -> usize {
        self.inner.queued()
    }
}

fn nudge(flag: &AtomicBool, tx: &Sender<ActorMsg>) {
    if !flag.swap(true, Ordering::AcqRel) {
        let _ = tx.send(ActorMsg::Timer(crate::msg::TimerId(0)));
    }
}

/// Why input was not routed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputRefusal {
    /// The connection is not attached.
    NotAttached,
    /// A read-only attachment (spec 7.3).
    ReadOnly,
    /// Not a pane of the attached session (or gone).
    NoSuchPane,
}

struct Shared {
    tx: Sender<ActorMsg>,
    /// What the greeting says; the actor updates the limit summary's
    /// output ring at a reload.
    info: RwLock<DaemonInfo>,
    conns: Mutex<HashMap<ConnId, ConnInfo>>,
    panes: Arc<PaneTable>,
    routes: RwLock<HashMap<ConnId, Arc<Route>>>,
    registry: crate::conn::Connections,
    next_conn: AtomicU64,
    stamps: Arc<AtomicU64>,
    stopping: AtomicBool,
    /// A [`ActorHandle::nudge`] is queued or its work not done yet.
    nudged: Arc<AtomicBool>,
    /// A pane got input since the actor last read the panes' folders
    /// ([`ActorHandle::input_seen`]).
    typed: AtomicBool,
    /// The owner turned the control calls off (`sessiond.control.enabled`):
    /// a new connection is not offered `CONTROL`.
    control_off: AtomicBool,
    /// Phase 6: the TLS exporters of network connections served by
    /// `crate::conn`, set by the listener (or the broker link) before
    /// `ConnServer::serve`; `accepted` copies one into `ConnInfo.exporter`.
    exporters: Mutex<HashMap<ConnId, Arc<dyn crate::msg::ExporterSource>>>,
}

/// The way into the actor from other threads. Cloning is cheap.
#[derive(Clone)]
pub struct ActorHandle(Arc<Shared>);

impl std::fmt::Debug for ActorHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ActorHandle")
    }
}

impl ActorHandle {
    /// A new connection id (never reused within the daemon's life).
    #[must_use]
    pub fn next_conn_id(&self) -> ConnId {
        ConnId(self.0.next_conn.fetch_add(1, Ordering::Relaxed))
    }

    /// Phase 6 (supporter-services spec 5.1, 27.3): the TLS exporter of
    /// `conn` for its `ConnInfo.exporter`. Set before the connection is
    /// served; [`ActorHandle::clear_exporter`] when it ends.
    pub fn set_exporter(&self, conn: ConnId, e: Arc<dyn crate::msg::ExporterSource>) {
        lock(&self.0.exporters).insert(conn, e);
    }

    /// Forgets the exporter of an ended connection (idempotent).
    pub fn clear_exporter(&self, conn: ConnId) {
        lock(&self.0.exporters).remove(&conn);
    }

    /// What the daemon says in `ServerHello` now.
    #[must_use]
    pub fn info(&self) -> DaemonInfo {
        self.0
            .info
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The greeting's limit summary says a reloaded `sessiond.output_ring`.
    fn set_output_ring(&self, bytes: u64) {
        self.0
            .info
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .limits
            .output_ring = bytes;
    }

    /// The feature bits a new connection is offered: the build's, less
    /// `CONTROL` while the owner has the control calls turned off.
    #[must_use]
    pub fn offered(&self, build: u64) -> u64 {
        if self.0.control_off.load(Ordering::Acquire) {
            build & !crabitty_session_proto::features::CONTROL
        } else {
            build
        }
    }

    /// Whether a new connection is offered the control calls.
    pub(crate) fn set_control_offered(&self, on: bool) {
        self.0.control_off.store(!on, Ordering::Release);
    }

    /// The daemon is stopping (new connections are refused with
    /// `ShuttingDown`).
    #[must_use]
    pub fn stopping(&self) -> bool {
        self.0.stopping.load(Ordering::Acquire)
    }

    /// Registers a connection that passed its hello and posts
    /// `ActorMsg::Accepted`. Returns `false` when the actor is gone.
    pub fn register(&self, conn: ConnId, info: ConnInfo) -> bool {
        let peer = info.peer.clone();
        lock(&self.0.conns).insert(conn, info);
        self.post(ActorMsg::Accepted(conn, peer))
    }

    /// Posts a message to the actor; `false` when it is gone.
    pub fn post(&self, m: ActorMsg) -> bool {
        self.0.tx.send(m).is_ok()
    }

    /// Asks the actor to look at its timers (pane output arrived: activity
    /// markers and tray previews; input from another client: the `active`
    /// size policy). The actor does not poll (spec 22 idle budget); one
    /// nudge is outstanding at most, until the actor did the output work.
    pub fn nudge(&self) {
        nudge(&self.0.nudged, &self.0.tx);
    }

    /// A pane got input: what was typed may have changed a folder without
    /// the program saying so, so the actor reads the panes' folders again
    /// [`ActorConfig::folder_check`] later. Only the first input since the
    /// last such read tells the actor; every other call is one load.
    pub(crate) fn input_seen(&self) {
        if !self.0.typed.load(Ordering::Relaxed) && !self.0.typed.swap(true, Ordering::AcqRel) {
            let _ = self.0.tx.send(ActorMsg::Timer(folders::INPUT_SEEN));
        }
    }

    /// The pane table (rings, snapshots, input).
    #[must_use]
    pub fn panes(&self) -> &Arc<PaneTable> {
        &self.0.panes
    }

    /// The live connections served by [`crate::conn`] (the actor looks up
    /// the handle of every `Accepted` here).
    #[must_use]
    pub fn connections(&self) -> &crate::conn::Connections {
        &self.0.registry
    }

    /// Where a connection's input for `pane` goes: refused for an
    /// unattached connection, a read-only attachment or a pane outside its
    /// session (spec 3.3, 7.3).
    pub fn input_target(&self, conn: ConnId, pane: PaneId) -> Result<PaneHandle, InputRefusal> {
        let route = self
            .0
            .routes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&conn)
            .cloned()
            .ok_or(InputRefusal::NotAttached)?;
        if route.role != Role::ReadWrite {
            return Err(InputRefusal::ReadOnly);
        }
        if !route.panes.contains(&pane) {
            return Err(InputRefusal::NoSuchPane);
        }
        self.0.panes.get(pane).ok_or(InputRefusal::NoSuchPane)
    }

    /// Notes that a connection sent input (the `active` sizing policy and
    /// the clipboard's active client, spec 5.4, 5.8).
    pub fn note_input(&self, conn: ConnId) {
        let stamp = self.0.stamps.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(r) = self
            .0
            .routes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&conn)
        {
            r.last_input.store(stamp, Ordering::Relaxed);
        }
        self.input_seen();
    }

    fn stamp(&self) -> u64 {
        self.0.stamps.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn port(&self, conn: ConnId) -> Option<ConnInfo> {
        lock(&self.0.conns).get(&conn).cloned()
    }
}

/// Per-pane state the actor keeps beside the layout.
#[derive(Clone, Debug, Default)]
struct PaneState {
    session: Option<SessionId>,
    launch: Launch,
    cwd: Option<PathBuf>,
    exited: Option<ExitDoc>,
    hold: Option<String>,
    failed: bool,
    command_since_ms: Option<u64>,
    /// `program_running` as the last published document said it.
    running_sent: Option<bool>,
    program: String,
    integrated: bool,
    title: String,
    /// The row where the command line began (OSC 133 `B`).
    cmd_start: Option<crabitty_vt_core::grid::RowId>,
    /// The pane's command records (session-control spec 2).
    records: commands::PaneRecords,
}

struct ClipRead {
    pane: PaneId,
    engine_id: crabitty_vt_core::event::ClipboardRequestId,
    since: Instant,
}

/// The actor (one thread).
pub(crate) struct Actor {
    h: ActorHandle,
    cfg: ActorConfig,
    ports: Ports,
    factory: Box<dyn PaneFactory>,
    wake: Arc<WakeQueue>,
    pub(crate) sessions: BTreeMap<SessionId, Session>,
    pub(crate) clients: BTreeMap<ClientId, ClientSlot>,
    attached: HashMap<ConnId, ClientId>,
    accepted: BTreeSet<ConnId>,
    panes: HashMap<PaneId, PaneState>,
    focus: HashMap<SessionId, FocusReports>,
    resize_due: BTreeMap<SessionId, Instant>,
    idle_since: Option<Instant>,
    recent: u64,
    clip_reads: HashMap<u64, ClipRead>,
    next_clip: u64,
    stop: Option<ShutdownReason>,
    /// Dormant sessions (spec 5.10).
    dormant: BTreeMap<SessionId, crate::persist::DormantSession>,
    /// `events tail` subscribers.
    event_subs: HashMap<ConnId, crate::events::TailFilter>,
    /// Control attachments: programs that read and type into the panes of
    /// a session without being a client of it.
    ctl: control::Controls,
    /// The last scrollback save (`persist_scrollback`).
    last_scrollback: Instant,
    /// A `kill-session` is ending its session (the exit reason).
    killing: bool,
    /// The last tray-preview pass (spec 5.7).
    last_preview: Instant,
    /// Panes that printed in the last output pass: the next pass reads
    /// whether a program runs in them once more (`running`).
    running_watch: BTreeSet<PaneId>,
    /// Tests only: output passes run, and the last one that found output.
    #[cfg(test)]
    test_passes: (u64, u64),
    /// The relay requests' workers and refusals, the watchers'
    /// diagnostic (15).
    pub(crate) relay: relay_glue::RelayGlue,
    /// Phase 6 request workers (`phase6`).
    pub(crate) phase6: phase6::Phase6Glue,
    /// Adopted tmux sessions (spec 11.1), with the tmux name asked for.
    tmux: BTreeMap<SessionId, (crate::tmux::adopt::Adoption, String)>,
    /// Adoptions that are not attached yet, with the connection to answer.
    tmux_waiting: BTreeMap<SessionId, Option<ConnId>>,
    /// Intents handed to an adoption: our id to the client's.
    tmux_intents: HashMap<u64, (ConnId, crabitty_session_proto::ids::IntentId, SessionId)>,
    next_tmux_intent: u64,
    /// What is held for a window that is handing over (window-handover 4):
    /// its name and ids count as taken until it is bound or released.
    adopt_hold: Option<AdoptHeld>,
    /// The folders saved for the panes, and when they are read again.
    folders: folders::Folders,
    /// Sharing with other accounts: the list in force, the shared socket,
    /// the guests' connections.
    share: sharing::Share,
    /// Who is attached to each session, as its clients were last told.
    roster: roster::Rosters,
    /// The overview's state: when guests' peeks were last logged.
    ov: overview::Overview,
    /// Closes with a grace that wait for their panes' processes.
    manage: manage::Manage,
    /// Windows that are sessions: the environments of connections and
    /// sessions (`winproto`).
    win: winproto::WinProto,
    /// The screens connections follow (`ScreenWatch`).
    sw: screen_watch::Watches,
    /// A move is ending the session it emptied (the exit reason).
    merging: bool,
    /// Where each client said it is shown (`shown`).
    shown: shown::Shown,
    /// The subscriptions to the machine's figures and their sampler
    /// thread (`stats`).
    stats: stats::Stats,
    /// The connection server, told of a reload (what it reads when a
    /// connection starts).
    server: Arc<dyn ConnServer>,
    /// Why the configuration in force is not the file's (a reload that
    /// could not be used, or a start with the defaults); `None` when it
    /// is. Told to the connections in `config_watch`.
    config_problem: Option<String>,
    /// The connections that asked to be told `config_problem`
    /// (`ConfigWatch`).
    config_watch: BTreeSet<ConnId>,
    /// `sessiond.dormant_days` in force: the start's (from the layout
    /// files), then each reload's. `u32::MAX` without the files.
    dormant_days: u32,
    /// When the dormant sessions were last looked at for their age.
    last_expiry: Instant,
    /// The connection the pane the next spawn starts makes, for the one
    /// request that asked for it (`IntentSsh`, a daemon plugin's ssh
    /// open; `commands`). Cleared when that request is done.
    spawn_remote: Option<Box<crabitty_core::remote_launch::RemoteLaunch>>,
    /// The connections of the panes of the session layout a connection
    /// sends next (`LayoutRemotes`), until that request or another one of
    /// the same connection.
    layout_remotes: Option<(
        ConnId,
        Vec<(u32, crabitty_session_proto::remote::RemoteSpawn)>,
    )>,
    /// The connections of the panes of the session layout being built, by
    /// pane, each without command marks; taken by their spawns.
    pane_remotes: BTreeMap<PaneId, Box<crabitty_core::remote_launch::RemoteLaunch>>,
}

/// See `Actor::adopt_hold`.
#[derive(Debug)]
struct AdoptHeld {
    hold: crate::msg::AdoptHold,
    name: String,
}

/// An adoption's events into the actor's queue; its panes wake the pump.
struct TmuxSink {
    h: ActorHandle,
    wake: Arc<WakeQueue>,
}

impl crate::tmux::adopt::AdoptSink for TmuxSink {
    fn event(&self, s: SessionId, e: crate::tmux::adopt::AdoptEvent) {
        let _ = self.h.post(ActorMsg::Tmux(s, e));
    }
    fn waker(&self, p: PaneId) -> Arc<dyn crabitty_core::Waker> {
        self.wake.waker(p)
    }
}

// ------------------------------------------------------------- conversions

pub(crate) fn core_pane(p: PaneId) -> CorePane {
    CorePane(p.0)
}
pub(crate) fn wire_pane(p: CorePane) -> PaneId {
    PaneId(p.0)
}

fn exit_doc(s: Option<crabitty_core::ExitStatus>) -> ExitDoc {
    ExitDoc {
        code: s.and_then(|s| s.code),
        signal: s.and_then(|s| s.signal),
    }
}

fn exit_text(e: &ExitDoc) -> String {
    match (e.code, e.signal) {
        (Some(c), _) => format!("The program exited with code {c}"),
        (None, Some(s)) => format!("The program was ended by signal {s}"),
        (None, None) => "The program ended".into(),
    }
}

impl Actor {
    pub(crate) fn new(
        h: ActorHandle,
        cfg: ActorConfig,
        ports: Ports,
        factory: Box<dyn PaneFactory>,
        wake: Arc<WakeQueue>,
        server: Arc<dyn ConnServer>,
    ) -> Self {
        let stats = stats::Stats::new(cfg.status_commands.clone());
        let dormant_days = ports.files.as_ref().map_or(u32::MAX, |f| f.dormant_days());
        let config_problem = (!factory.config_ok()).then(|| CONFIG_UNREADABLE_AT_START.to_owned());
        Self {
            h,
            cfg,
            ports,
            factory,
            wake,
            sessions: BTreeMap::new(),
            clients: BTreeMap::new(),
            attached: HashMap::new(),
            accepted: BTreeSet::new(),
            panes: HashMap::new(),
            focus: HashMap::new(),
            resize_due: BTreeMap::new(),
            idle_since: None,
            recent: 0,
            clip_reads: HashMap::new(),
            next_clip: 1,
            stop: None,
            dormant: BTreeMap::new(),
            event_subs: HashMap::new(),
            ctl: control::Controls::default(),
            last_scrollback: Instant::now(),
            killing: false,
            last_preview: Instant::now(),
            running_watch: BTreeSet::new(),
            #[cfg(test)]
            test_passes: (0, 0),
            relay: relay_glue::RelayGlue::default(),
            phase6: phase6::Phase6Glue::default(),
            tmux: BTreeMap::new(),
            tmux_waiting: BTreeMap::new(),
            tmux_intents: HashMap::new(),
            next_tmux_intent: 1,
            adopt_hold: None,
            folders: folders::Folders::default(),
            share: sharing::Share::default(),
            roster: roster::Rosters::default(),
            ov: overview::Overview::default(),
            manage: manage::Manage::default(),
            win: winproto::WinProto::default(),
            sw: screen_watch::Watches::default(),
            merging: false,
            shown: shown::Shown::default(),
            stats,
            server,
            config_problem,
            config_watch: BTreeSet::new(),
            dormant_days,
            last_expiry: Instant::now(),
            spawn_remote: None,
            layout_remotes: None,
            pane_remotes: BTreeMap::new(),
        }
    }

    /// Runs until a `Shutdown` or idle exit; ends every pane on the way
    /// out (as `kill-server`).
    pub(crate) fn run(&mut self, rx: &Receiver<ActorMsg>) -> ShutdownReason {
        self.adopt_configured();
        self.wire_phase6();
        loop {
            // Event-driven (spec 22 idle budget): a message, or the
            // nearest deadline; `tick` is only a backstop.
            let now = Instant::now();
            let wait = self.next_deadline(now).map_or(self.cfg.tick, |d| {
                d.saturating_duration_since(now).min(self.cfg.tick)
            });
            match rx.recv_timeout(wait) {
                Ok(m) => self.handle(m),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.stop.get_or_insert(ShutdownReason::Signal);
                }
            }
            // Take what is queued before timers, so one burst is one pass.
            while self.stop.is_none() {
                match rx.try_recv() {
                    Ok(m) => self.handle(m),
                    Err(_) => break,
                }
            }
            self.timers(Instant::now());
            if let Some(r) = self.stop.clone() {
                self.shutdown(&r);
                return r;
            }
        }
    }

    /// The nearest deadline of [`Actor::timers`]: debounced resizes,
    /// resume graces, clipboard-read timeouts, the output work (activity
    /// markers, tray previews) when output arrived or a preview is owed,
    /// the scrollback save when it is on, a folder save that is owed, and
    /// the idle exit.
    fn next_deadline(&self, _now: Instant) -> Option<Instant> {
        let mut d: Vec<Instant> = self.resize_due.values().copied().collect();
        d.extend(
            self.clients
                .values()
                .filter_map(|c| c.dropped_at.map(|t| t + RESUME_GRACE)),
        );
        d.extend(
            self.clip_reads
                .values()
                .map(|r| r.since + CLIPBOARD_READ_TIMEOUT),
        );
        if self.h.0.nudged.load(Ordering::Acquire) || self.preview_owed() || self.running_owed() {
            d.push(self.last_preview + crabitty_core::park::PREVIEW_INTERVAL);
        }
        if self
            .ports
            .files
            .as_ref()
            .is_some_and(|f| f.persists_scrollback())
        {
            d.push(self.last_scrollback + crate::persist::SCROLLBACK_INTERVAL);
        }
        d.extend(self.folders.deadline());
        d.extend(self.control_deadline());
        d.extend(self.share_deadline());
        d.extend(self.roster_deadline());
        d.extend(self.elevation_deadline());
        d.extend(self.manage_deadline());
        d.extend(self.screen_watch_deadline());
        d.extend(self.expiry_deadline());
        if let (Some(after), Some(since)) = (self.cfg.exit_when_idle, self.idle_since) {
            d.push(since + after);
        }
        d.into_iter().min()
    }

    /// A parked pane's preview is owed to a client with its tray band
    /// expanded (spec 5.7).
    fn preview_owed(&self) -> bool {
        self.sessions.values().any(|s| {
            !s.layout.tray().is_empty()
                && s.clients
                    .iter()
                    .filter_map(|c| self.clients.get(c))
                    .any(|c| c.presence.tray_expanded)
                && s.layout.tray().iter().any(|card| {
                    self.h
                        .panes()
                        .get(wire_pane(card.pane()))
                        .is_some_and(|h| h.preview_pending())
                })
        })
    }

    pub(crate) fn handle(&mut self, m: ActorMsg) {
        match m {
            ActorMsg::Accepted(conn, peer) => self.accepted(conn, &peer),
            ActorMsg::Control(conn, c) => self.control(conn, c),
            ActorMsg::ConnClosed(conn, why) => self.conn_closed(conn, &why),
            ActorMsg::Pane(p, ev) => self.pane_event(p, ev),
            ActorMsg::Events(m) => self.events_msg(m),
            ActorMsg::Relay(m) => self.relay_msg(m),
            ActorMsg::Timer(id) => {
                // The actor's own timers are deadlines it keeps itself;
                // this one is set by input, which never passes here.
                if id == folders::INPUT_SEEN {
                    self.input_seen(Instant::now());
                }
            }
            ActorMsg::Plugin(m) => self.plugin_msg(m),
            ActorMsg::ConfigReloaded(config) => self.config_reloaded(&config),
            ActorMsg::ConfigRefused(problem) => self.set_config_problem(Some(problem)),
            ActorMsg::ControlSettings(s) => self.control_settings(s),
            ActorMsg::TokenStore(d) => self.token_store_done(d),
            ActorMsg::StatusCommands(t) => self.stats_commands(t),
            ActorMsg::Sharing(u) => self.share_update(u),
            ActorMsg::GuestRefused(conn, kind) => self.share_refusal(conn, kind),
            ActorMsg::Tmux(sid, e) => self.tmux_event(sid, e),
            ActorMsg::Hook(call, reply) => {
                // A hook may decide for a program (spec 16.3): never from a
                // peer whose ceiling is read-only (spec 7.3), and never
                // from a connection that asked to control a session.
                let may = self
                    .h
                    .port(call.conn)
                    .is_some_and(|i| i.peer.role_ceiling == Role::ReadWrite)
                    && self.attachment_role(call.conn) != Some(Role::ReadOnly)
                    && !self.on_control_side(call.conn);
                match (&self.ports.plugins, may) {
                    (Some(p), true) => p.hook(call, reply),
                    _ => reply.send(None),
                }
            }
            ActorMsg::Import { ids, reply } => {
                let failed = ids
                    .into_iter()
                    .filter_map(|id| self.resurrect_as(id, false).err().map(|m| (id, m)))
                    .collect();
                let _ = reply.send(failed);
            }
            ActorMsg::AdoptReserve {
                name,
                tabs,
                panes,
                parked,
                free_name,
                reply,
            } => {
                let _ = reply.send(self.adopt_reserve(&name, tabs, panes, parked, free_name));
            }
            ActorMsg::AdoptRelease(sid) => {
                if self
                    .adopt_hold
                    .as_ref()
                    .is_some_and(|h| h.hold.session == sid)
                {
                    self.adopt_hold = None;
                }
            }
            ActorMsg::Adopt {
                saved,
                pid,
                uid,
                reply,
            } => {
                let _ = reply.send(self.adopt(*saved, pid, uid));
            }
            ActorMsg::AdoptQuery { session, reply } => {
                let _ = reply.send(self.sessions.contains_key(&session));
            }
            ActorMsg::DeviceRevoked { key_id, done } => self.device_revoked(key_id, &done),
            ActorMsg::DaemonRotationAnnounce(m) => self.announce_rotation(&m),
            ActorMsg::Shutdown(r) => {
                self.stop.get_or_insert(r);
            }
            #[cfg(test)]
            ActorMsg::TestRole(conn, role) => {
                if let Some(slot) = self
                    .attached
                    .get(&conn)
                    .and_then(|c| self.clients.get_mut(c))
                {
                    slot.role = role;
                }
            }
            #[cfg(test)]
            ActorMsg::TestPasses(reply) => {
                let _ = reply.send(self.test_passes);
            }
            #[cfg(test)]
            ActorMsg::TestStats(reply) => {
                let _ = reply.send(self.stats_counts());
            }
            #[cfg(test)]
            ActorMsg::TestProbe(p) => (p.0)(self),
        }
    }

    fn plugin_msg(&mut self, m: crate::msg::PluginMsg) {
        match m {
            crate::msg::PluginMsg::ToClient { conn, msg } => {
                self.send_msg(conn, Message::Plugin(msg));
            }
            crate::msg::PluginMsg::RequestsReady => self.plugin_requests(),
            crate::msg::PluginMsg::HostStopped(why) => eprintln!(
                "{}: the plugin host stopped: {}",
                crabitty_brand::SESSION_BINARY_NAME,
                text::sanitize(&why, text::MESSAGE_MAX)
            ),
        }
    }

    // ---------------------------------------------------------- sending

    pub(crate) fn send_msg(&self, conn: ConnId, m: Message) -> bool {
        self.h.port(conn).is_some_and(|c| c.port.send(m))
    }

    pub(crate) fn send(&self, conn: ConnId, m: ControlMsg) -> bool {
        self.send_msg(conn, Message::Control(m))
    }

    pub(crate) fn error(&self, conn: ConnId, code: ErrorCode, message: &str, about: ErrorAbout) {
        self.send(
            conn,
            ControlMsg::Error {
                code,
                message: text::sanitize(message, text::MESSAGE_MAX),
                about,
            },
        );
    }

    fn close_conn(&self, conn: ConnId) {
        if let Some(c) = self.h.port(conn) {
            c.port.close();
        }
    }

    fn bye(&self, conn: ConnId, reason: ByeReason) {
        self.send(conn, ControlMsg::Bye { reason });
        self.close_conn(conn);
    }

    pub(crate) fn stream(&self, conn: ConnId, c: StreamCmd) {
        if let Some(i) = self.h.port(conn) {
            i.port.stream(c);
        }
    }

    fn conn_info(&self, conn: ConnId) -> Option<ConnInfo> {
        self.h.port(conn)
    }

    /// A running session, or a window that is handing over, has the name.
    pub(crate) fn name_in_use(&self, name: &str) -> bool {
        self.sessions.values().any(|s| s.name == name) || self.name_held(name)
    }

    /// A window that is handing over holds the name.
    pub(crate) fn name_held(&self, name: &str) -> bool {
        self.adopt_hold.as_ref().is_some_and(|h| h.name == name)
    }

    /// Sessions that count against the limit: the running ones and the
    /// one held for a window that is handing over.
    fn session_count(&self) -> usize {
        self.sessions.len() + usize::from(self.adopt_hold.is_some())
    }

    pub(crate) fn access(
        &self,
        conn: Option<ConnId>,
        action: AccessAction,
        session: Option<SessionId>,
        detail: Option<String>,
    ) {
        self.access_more(conn, action, session, detail, None);
    }

    /// [`Self::access`], with what a record about a control attachment
    /// carries.
    pub(crate) fn access_more(
        &self,
        conn: Option<ConnId>,
        action: AccessAction,
        session: Option<SessionId>,
        detail: Option<String>,
        control: Option<Box<crate::msg::ControlAccess>>,
    ) {
        let Some(p) = &self.ports.persist else { return };
        let info = conn.and_then(|c| self.conn_info(c));
        let role = conn
            .and_then(|c| self.attached.get(&c))
            .and_then(|id| self.clients.get(id))
            .map(|s| s.role);
        let peer = info.as_ref().map(|i| &i.peer);
        p.access(AccessRecord {
            time_ms: now_ms(),
            action,
            session,
            client_kind: info.as_ref().map(|i| i.kind),
            role,
            transport: peer.map_or(crabitty_session_transport::PeerKind::Local, |p| p.kind),
            pid: peer.and_then(|p| p.pid),
            uid: peer.and_then(|p| p.uid),
            bridge_addr: peer.and_then(|p| p.bridge_addr.clone()),
            detail,
            control,
        });
    }

    // ---------------------------------------------------- connections

    fn accepted(&mut self, conn: ConnId, peer: &PeerInfo) {
        if self.h.port(conn).is_none() {
            // A connection served by `crate::conn`: its handle is in the
            // registry from before its hello completed.
            let Some(c) = self.h.connections().get(conn) else {
                return;
            };
            let Some(hello) = c.hello() else { return };
            lock(&self.h.0.conns).insert(
                conn,
                ConnInfo {
                    port: Arc::new(c),
                    kind: hello.client_kind,
                    features: hello.features,
                    conformance_rev: hello.conformance_rev,
                    saved_state_version: hello.saved_state_version,
                    peer: peer.clone().normalized(),
                    // Phase 6: set by the listener or the broker link.
                    exporter: lock(&self.h.0.exporters).get(&conn).cloned(),
                },
            );
        }
        // Another account's connection has limits of its own and takes
        // none of the owner's places; it does not wake an idle daemon.
        if self.is_guest(conn) {
            let _ = self.share_accepted(conn);
            return;
        }
        // Clients and control attachments have a pool each. A connection
        // that has not said which it is counts as a client.
        if let Err(e) = self.cfg.limits.check_connection(self.client_places()) {
            if self.control_may_wait(conn) {
                // No client place is free, but a program may still open a
                // control attachment: it comes in for that and nothing else.
                self.control_wait(conn);
            } else {
                self.error(conn, ErrorCode::Limit, &e.to_string(), ErrorAbout::Request);
                self.access(
                    Some(conn),
                    AccessAction::Refused,
                    None,
                    Some("client limit".into()),
                );
                self.close_conn(conn);
                lock(&self.h.0.conns).remove(&conn);
                return;
            }
        }
        let _ = peer;
        self.accepted.insert(conn);
        self.idle_since = None;
        self.rotation_on_connect(conn);
    }

    fn conn_closed(&mut self, conn: ConnId, why: &CloseReason) {
        self.accepted.remove(&conn);
        self.share_conn_closed(conn);
        self.roster_conn_closed(conn);
        self.conn_gone_from_services(conn);
        self.set_route(conn, None);
        self.control_conn_closed(conn);
        self.win_conn_closed(conn);
        self.screen_watch_conn_closed(conn);
        self.stats_unsubscribe(conn);
        self.config_watch.remove(&conn);
        lock(&self.h.0.conns).remove(&conn);
        let Some(id) = self.attached.remove(&conn) else {
            return;
        };
        let detach = matches!(
            why,
            CloseReason::Bye(ByeReason::Detach) | CloseReason::Closed
        );
        let Some(slot) = self.clients.get_mut(&id) else {
            return;
        };
        let sid = slot.session;
        if detach {
            if let Some(slot) = self.clients.get(&id) {
                self.raise_detached(sid, slot, crate::events::DetachReason::Detach);
            }
            let why = match why {
                CloseReason::Closed => "closed by the daemon",
                _ => sharing::LEFT,
            };
            let guest = self.guest_gone(id, sid, why);
            self.remove_client(id);
            if !guest {
                self.access(None, AccessAction::Detach, Some(sid), None);
            }
        } else {
            // Keep the slot for a resume (spec 6.10); it no longer counts
            // for sizing.
            self.share_tag_lost(id, why);
            let Some(slot) = self.clients.get_mut(&id) else {
                return;
            };
            slot.conn = None;
            slot.dropped_at = Some(Instant::now());
            slot.streaming.clear();
        }
        self.schedule_resize(sid);
        self.update_focus(sid);
        self.facts(sid);
        self.roster_touch(sid);
    }

    /// Unbinds `old` from its slot for a resume on another connection
    /// (spec 6.10) and closes it with `Bye(ResumedElsewhere)`. The slot is
    /// kept; the old connection's own close, whenever it arrives, finds it
    /// attached to nothing and changes nothing.
    fn take_over(&mut self, old: ConnId) {
        let Some(id) = self.attached.remove(&old) else {
            return;
        };
        self.roster_conn_closed(old);
        self.set_route(old, None);
        if let Some(slot) = self.clients.get_mut(&id) {
            slot.conn = None;
            slot.dropped_at = Some(Instant::now());
            slot.streaming.clear();
        }
        self.bye(old, ByeReason::ResumedElsewhere);
    }

    fn remove_client(&mut self, id: ClientId) {
        // A guest's attachment that ends on a path that wrote no record of
        // its own still leaves one.
        if let Some(sid) = self.clients.get(&id).map(|s| s.session) {
            self.guest_gone(id, sid, "detached");
        }
        if let Some(slot) = self.clients.remove(&id) {
            if let Some(s) = self.sessions.get_mut(&slot.session) {
                s.clients.remove(&id);
                s.last_attached_ms = Some(now_ms());
            }
            if let Some(c) = slot.conn {
                self.attached.remove(&c);
                self.set_route(c, None);
            }
            self.roster_client_gone(id, slot.session);
            // A detach is activity: the layout file keeps its time.
            self.persist_layout(slot.session);
        }
    }

    /// Sets (or clears) a connection's input route, and publishes it to the
    /// connection's reader (spec 3.3: the reader checks role and pane
    /// against it without asking the actor).
    pub(crate) fn set_route(&self, conn: ConnId, route: Option<Route>) {
        let published = {
            let mut g = self
                .h
                .0
                .routes
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match route {
                Some(mut r) => {
                    // Keep the last input stamp across updates.
                    if let Some(o) = g.get(&conn) {
                        r.last_input = Arc::clone(&o.last_input);
                    }
                    let r = Arc::new(r);
                    g.insert(conn, Arc::clone(&r));
                    Some(r)
                }
                None => {
                    g.remove(&conn);
                    None
                }
            }
        };
        let Some(info) = self.h.port(conn) else {
            return;
        };
        let label = self.typed_label(&info.peer);
        let routes = match published {
            Some(r) => crate::conn::Routes {
                client: Some(r.client),
                role: r.role,
                panes: if r.role == Role::ReadWrite {
                    r.panes
                        .iter()
                        .filter_map(|p| {
                            let h = self.h.panes().get(*p)?;
                            let sink: Arc<dyn crate::stream::InputSink> = Arc::new(StampedInput {
                                inner: h.input_sink(),
                                last: Arc::clone(&r.last_input),
                                stamps: Arc::clone(&self.h.0.stamps),
                                nudge: self.h.clone(),
                                typed: self.typed_by_of(*p).map(|t| (t, Arc::clone(&label))),
                            });
                            Some((*p, sink))
                        })
                        .collect()
                } else {
                    // A read-only attachment gets no sink at all (spec 7.3).
                    std::collections::BTreeMap::new()
                },
            },
            None => crate::conn::Routes::detached(),
        };
        info.port.set_routes(routes);
    }

    fn route_input_stamp(&self, conn: ConnId) -> u64 {
        self.h
            .0
            .routes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&conn)
            .map_or(0, |r| r.last_input.load(Ordering::Relaxed))
    }

    /// Updates every route of a session's attached connections (its pane
    /// set changed).
    pub(crate) fn refresh_routes(&self, sid: SessionId) {
        let Some(s) = self.sessions.get(&sid) else {
            return;
        };
        let panes: BTreeSet<PaneId> = s.layout.pane_ids().into_iter().map(wire_pane).collect();
        for id in &s.clients {
            if let Some(slot) = self.clients.get(id)
                && let Some(conn) = slot.conn
            {
                self.set_route(
                    conn,
                    Some(Route {
                        client: slot.id,
                        role: slot.role,
                        session: sid,
                        panes: panes.clone(),
                        last_input: Arc::new(AtomicU64::new(0)),
                    }),
                );
            }
        }
    }

    // ---------------------------------------------------------- control

    fn attachment_role(&self, conn: ConnId) -> Option<Role> {
        self.attached
            .get(&conn)
            .and_then(|id| self.clients.get(id))
            .map(|s| s.role)
    }

    /// Whether `conn` may write: start a session, bring a dormant one
    /// back, subscribe to events, call hooks. Not a read-only attachment,
    /// and the peer's ceiling is read-write (spec 7.3).
    pub(crate) fn may_write(&self, conn: ConnId) -> bool {
        let ceiling_rw = self
            .conn_info(conn)
            .is_some_and(|i| i.peer.role_ceiling == Role::ReadWrite);
        ceiling_rw && self.attachment_role(conn) != Some(Role::ReadOnly)
    }

    /// Whether `conn` may manage sessions and the daemon: kill and rename
    /// a session, detach its other clients, set its size policy, stop the
    /// daemon. That takes an admin peer (the owner's own account, or a
    /// device paired as admin) that may also write. A device paired to
    /// read and write, and a peer from another account, may not.
    pub(crate) fn may_manage(&self, conn: ConnId) -> bool {
        self.peer_is_admin(conn) && self.may_write(conn)
    }

    /// [`Self::may_manage`], answering the refusal: a read-only client is
    /// told so first, then a client that is not an admin.
    fn manage_or_refuse(&self, conn: ConnId) -> bool {
        if !self.may_write(conn) {
            self.forbidden(conn);
            return false;
        }
        if !self.may_manage(conn) {
            self.forbidden_admin(conn);
            return false;
        }
        true
    }

    /// The connection is a peer from another account.
    pub(crate) fn is_guest(&self, conn: ConnId) -> bool {
        self.conn_info(conn)
            .is_some_and(|i| i.peer.kind == PeerKind::Shared)
    }

    /// The sessions a peer from another account may see and attach to;
    /// `None` for every other peer, which sees all of them. A guest's
    /// scope is its entry's in the owner's list, which the actor sets on
    /// the connection's peer when it comes in and on every change of the
    /// list (`Scope::All` for an entry without session names); a guest is
    /// never let in without an entry.
    fn guest_scope(&self, conn: ConnId) -> Option<Scope> {
        let peer = self.conn_info(conn)?.peer;
        (peer.kind == PeerKind::Shared).then_some(peer.scope)
    }

    /// Whether a live session is inside a guest's scope. A session that
    /// mirrors a tmux server never is, whatever the scope (an entry for
    /// every session included).
    fn in_guest_scope(&self, scope: &Scope, s: &Session) -> bool {
        let tmux = self.tmux.contains_key(&s.id);
        !tmux && sessions::in_scope(scope, &s.name, false, tmux)
    }

    /// Resolves a target among the sessions `conn` may see: all of them,
    /// or for a peer from another account the ones in its scope. The
    /// sessions outside the scope take no part, so a guest's prefix is
    /// matched against, and an ambiguity names, only what it may see.
    fn resolve(
        &self,
        conn: ConnId,
        target: &SessionTarget,
    ) -> Result<SessionId, sessions::TargetError> {
        let scope = self.guest_scope(conn);
        let all: Vec<sessions::Candidate<'_>> = self
            .sessions
            .values()
            .filter(|s| {
                scope
                    .as_ref()
                    .is_none_or(|scope| self.in_guest_scope(scope, s))
            })
            .map(Session::candidate)
            .collect();
        sessions::resolve(&all, target)
    }

    fn resolve_or_error(&mut self, conn: ConnId, target: &SessionTarget) -> Option<SessionId> {
        match self.resolve(conn, target) {
            Ok(s) => Some(s),
            Err(e) => {
                // A guest that names a session it may not see is noted in
                // the owner's log (at most a line a minute); the answer is
                // the one for a session that does not exist.
                if matches!(e, sessions::TargetError::NotFound) && self.is_guest(conn) {
                    let all: Vec<sessions::Candidate<'_>> =
                        self.sessions.values().map(Session::candidate).collect();
                    if sessions::resolve(&all, target).is_ok() {
                        self.share_refusal(conn, sharing::OUT_OF_SCOPE);
                    }
                }
                // A guest gets one answer for a session that does not
                // exist and for one outside its scope, whatever the form
                // of the target: the text must not tell the two apart.
                let message = match &e {
                    sessions::TargetError::NotFound if self.is_guest(conn) => {
                        sessions::NO_SUCH_SESSION.to_owned()
                    }
                    _ => e.message(target),
                };
                self.error(conn, ErrorCode::NotFound, &message, ErrorAbout::Request);
                None
            }
        }
    }

    fn control(&mut self, conn: ConnId, c: ControlMsg) {
        if !self.accepted.contains(&conn) {
            return;
        }
        // The connection's reader already refused these for a peer from
        // another account; asked again here, so that no path to the actor
        // goes around the list.
        let guest = self.is_guest(conn);
        if guest && !crate::conn::guest_may_send_control(&c) {
            let (_, _, kind) =
                crabitty_session_proto::kind_of(&crabitty_session_proto::msg::Message::Control(c));
            self.share_refusal(conn, kind);
            self.error(
                conn,
                ErrorCode::Forbidden,
                crate::conn::GUEST_REFUSED,
                ErrorAbout::Request,
            );
            return;
        }
        // The same for a connection that asked to control a session.
        if !self.control_gate(conn, &c) {
            return;
        }
        // A request that needs the token table waits until it was read
        // (read the first time one is needed).
        let Some(c) = self.tokens_park(conn, c) else {
            return;
        };
        // The connections of a session layout go only with the layout that
        // follows them: any other request of the same connection drops
        // them.
        if !matches!(
            c,
            ControlMsg::LayoutRemotes { .. }
                | ControlMsg::NewSessionLayout { .. }
                | ControlMsg::NewSessionLayout2 { .. }
        ) && self
            .layout_remotes
            .as_ref()
            .is_some_and(|(k, _)| *k == conn)
        {
            self.layout_remotes = None;
        }
        match c {
            ControlMsg::Ping { nonce } => {
                self.send(conn, ControlMsg::Pong { nonce });
            }
            ControlMsg::Pong { .. } => {}
            ControlMsg::Bye { reason } => {
                self.close_conn(conn);
                self.conn_closed(conn, &CloseReason::Bye(reason));
            }
            ControlMsg::ListSessions { dormant } => {
                // A guest's list holds the sessions in its scope and
                // nothing about the others, dormant ones included.
                let scope = self.guest_scope(conn);
                let mut sessions: Vec<_> = self
                    .sessions
                    .values()
                    .filter(|s| {
                        scope
                            .as_ref()
                            .is_none_or(|scope| self.in_guest_scope(scope, s))
                    })
                    .map(|s| {
                        let mut i = s.info(self.connected_clients(s.id));
                        i.tmux = self.tmux.contains_key(&s.id);
                        self.idle_facts(s.id, &mut i);
                        i
                    })
                    .collect();
                if dormant && scope.is_none() {
                    sessions.extend(self.dormant_infos());
                }
                self.send(conn, ControlMsg::SessionList { sessions });
            }
            // The panes of a session a connection asks for get its
            // environment (`winproto`).
            ControlMsg::NewSession {
                name,
                launch,
                size,
                attach,
            } => self.asked_by(conn, true, |a| {
                a.new_session(conn, name, launch, size, attach);
            }),
            ControlMsg::Attach { target, params } => {
                let sid = match self.resolve(conn, &target) {
                    Ok(sid) => Some(sid),
                    // A dormant session is resurrected first (spec 5.10);
                    // never for a guest, which is not told that one exists.
                    Err(_) if !guest && self.dormant_target(&target).is_some() => {
                        self.attach_dormant(conn, &target)
                    }
                    Err(_) => self.resolve_or_error(conn, &target),
                };
                if let Some(sid) = sid {
                    self.attach(conn, sid, params, false);
                }
            }
            ControlMsg::Detach => {
                if let Some(id) = self.attached.get(&conn).copied() {
                    let sid = self.clients.get(&id).map(|s| s.session);
                    if let (Some(sid), Some(slot)) = (sid, self.clients.get(&id)) {
                        self.raise_detached(sid, slot, crate::events::DetachReason::Detach);
                    }
                    let guest = sid.is_some_and(|sid| self.guest_gone(id, sid, sharing::LEFT));
                    self.remove_client(id);
                    if !guest {
                        self.access(Some(conn), AccessAction::Detach, sid, None);
                    }
                    if let Some(sid) = sid {
                        self.schedule_resize(sid);
                        self.update_focus(sid);
                        self.facts(sid);
                    }
                }
                self.bye(conn, ByeReason::Detach);
            }
            ControlMsg::DetachClients { target, all_but_me } => {
                if !self.manage_or_refuse(conn) {
                    return;
                }
                let Some(sid) = self.resolve_or_error(conn, &target) else {
                    return;
                };
                self.detach_clients(sid, all_but_me.then_some(conn));
                self.send(conn, ControlMsg::Done);
            }
            ControlMsg::KillSession { target } => {
                if !self.manage_or_refuse(conn) {
                    return;
                }
                let Some(sid) = self.resolve_or_error(conn, &target) else {
                    return;
                };
                self.access(Some(conn), AccessAction::Kill, Some(sid), None);
                self.send(conn, ControlMsg::Done);
                self.killing = true;
                self.end_session(sid, ByeReason::SessionEnded);
                self.killing = false;
            }
            ControlMsg::KillIdleSession { target } => self.kill_idle_session(conn, &target),
            ControlMsg::RenameSession { target, name } => {
                if !self.manage_or_refuse(conn) {
                    return;
                }
                let Some(sid) = self.resolve_or_error(conn, &target) else {
                    return;
                };
                match self.rename(sid, &name) {
                    Ok(()) => {
                        self.access(Some(conn), AccessAction::Rename, Some(sid), None);
                        self.send(conn, ControlMsg::Done);
                    }
                    Err((code, m)) => self.error(conn, code, &m, ErrorAbout::Session(sid)),
                }
            }
            ControlMsg::KillServer { confirm } => {
                if !self.manage_or_refuse(conn) {
                    return;
                }
                if !confirm {
                    self.error(
                        conn,
                        ErrorCode::Invalid,
                        "kill-server needs confirmation",
                        ErrorAbout::Request,
                    );
                    return;
                }
                self.access(Some(conn), AccessAction::KillServer, None, None);
                self.send(conn, ControlMsg::Done);
                self.stop.get_or_insert(ShutdownReason::KillServer);
            }
            ControlMsg::Resurrect { target } => self.resurrect_request(conn, &target),
            ControlMsg::SetSizePolicy { target, policy } => {
                if !self.manage_or_refuse(conn) {
                    return;
                }
                let Some(sid) = self.resolve_or_error(conn, &target) else {
                    return;
                };
                match self.set_policy(sid, policy) {
                    Ok(()) => {
                        self.send(conn, ControlMsg::Done);
                    }
                    Err(m) => self.error(conn, ErrorCode::Invalid, &m, ErrorAbout::Session(sid)),
                }
            }
            ControlMsg::ListProfiles => {
                let profiles = self.factory.profiles();
                self.send(conn, ControlMsg::Profiles { profiles });
            }
            // A respawn restarts a pane that exists: it keeps the
            // session's environment.
            ControlMsg::Intent { id, rev, intent } => {
                if matches!(intent, Intent::RespawnPane { .. }) {
                    self.intent(conn, id, rev, &intent);
                } else {
                    self.asked_by(conn, false, |a| a.intent(conn, id, rev, &intent));
                }
            }
            // A pane that is a connection (`commands`).
            ControlMsg::IntentSsh {
                id,
                rev,
                intent,
                remote,
            } => self.ssh_intent(conn, id, rev, &intent, &remote),
            ControlMsg::LayoutRemotes { remotes } => self.keep_layout_remotes(conn, remotes),
            ControlMsg::ClientArea {
                cols,
                rows,
                cell_px,
            } => self.client_area(conn, cols, rows, cell_px),
            ControlMsg::Presence(p) => self.presence(conn, p),
            ControlMsg::ViewMode(v) => self.view_mode(conn, v),
            ControlMsg::IndependentFocus { tab, pane } => self.independent_focus(conn, tab, pane),
            ControlMsg::Subscribe { panes, mode } => self.subscribe(conn, &panes, mode),
            ControlMsg::Unsubscribe { panes } => self.unsubscribe(conn, &panes),
            ControlMsg::ClipboardAnswer { id, data } => self.clipboard_answer(conn, id, data),
            ControlMsg::ConfirmAnswer { id, choice } => self.confirm_answer(conn, id, choice),
            ControlMsg::EventsSubscribe { filter } => self.events_subscribe(conn, &filter),
            ControlMsg::VerifyLog => self.verify_log_request(conn),
            ControlMsg::NotifyTest { channel } => self.notify_test(conn, channel),
            ControlMsg::SecretSet { name, value } => self.secret(conn, name, Some(value)),
            ControlMsg::SecretDelete { name } => self.secret(conn, name, None),
            // The connection reader routes hook calls itself (spec 16.3).
            ControlMsg::HookCall { .. } => self.error(
                conn,
                ErrorCode::Invalid,
                "a hook call is answered by the connection",
                ErrorAbout::Request,
            ),
            // Relay enrolment and watches (15.2).
            m @ (ControlMsg::IdentityRequest
            | ControlMsg::WatchRequest(_)
            | ControlMsg::WatchInstall { .. }
            | ControlMsg::Unwatch { .. }
            | ControlMsg::UnwatchHost { .. }
            | ControlMsg::RelayEnroll { .. }
            | ControlMsg::RelayStatus) => self.relay_request(conn, m),
            // tmux adoption (spec 11.1).
            ControlMsg::TmuxAdopt { target } => self.tmux_adopt(Some(conn), target),
            ControlMsg::TmuxPane { pane } => self.tmux_pane(conn, pane),
            // Which pane the asking process runs in (window hand-over).
            ControlMsg::WhereAmI => self.where_am_i(conn),
            // Command records (session-control spec 2.10).
            ControlMsg::CommandsRequest {
                call,
                pane,
                after,
                max,
            } => self.commands_request(conn, call, pane, after, max),
            // Programs that control a session.
            ControlMsg::ControlOpen {
                session,
                token,
                want,
                label,
            } => self.control_open(
                conn,
                &session,
                token.as_ref().map(TokenValue::bytes),
                want,
                &label,
            ),
            ControlMsg::PaneSend {
                call,
                pane,
                mode,
                bytes,
            } => self.pane_send(conn, call, pane, mode, bytes),
            ControlMsg::PaneCapture {
                call,
                pane,
                what,
                max_rows,
                max_bytes,
            } => self.pane_capture(conn, call, pane, what, max_rows, max_bytes),
            ControlMsg::PaneRead {
                call,
                pane,
                cursor,
                start,
                max_rows,
                max_bytes,
                wait_ms,
            } => self.pane_read(
                conn, call, pane, cursor, start, max_rows, max_bytes, wait_ms,
            ),
            ControlMsg::PaneWait {
                call,
                pane,
                until,
                timeout_ms,
            } => self.pane_wait(conn, call, pane, until, timeout_ms),
            ControlMsg::PaneRun {
                call,
                pane,
                command,
                timeout_ms,
                max_output,
            } => self.pane_run(conn, call, pane, &command, timeout_ms, max_output),
            ControlMsg::CallCancel { call } => self.call_cancel(conn, call),
            ControlMsg::ControlKick { control } => self.control_kick(conn, control),
            // Tokens (session-control 6.2).
            ControlMsg::TokenMint {
                name,
                rights,
                session,
                life_s,
            } => self.token_mint(conn, name, rights, session, life_s),
            ControlMsg::TokenList => self.token_list(conn),
            ControlMsg::TokenRevoke { name } => self.token_revoke(conn, &name),
            // Sharing with other accounts: the owner's status.
            ControlMsg::SharingStatusRequest => self.share_status(conn),
            // The overview: the tree of sessions and a peek at a pane.
            ControlMsg::TreeRequest { dormant } => self.tree_request(conn, dormant),
            ControlMsg::PanePeek {
                call,
                session,
                pane,
            } => self.pane_peek(conn, call, session, pane),
            // Programs that drive sessions: managing (`manage.rs`), the
            // tree with process facts (`facts.rs`), the capture with colours
            // and the typing of keys (`capture2.rs`), the screen stream
            // (`screen_watch.rs`).
            ControlMsg::ManageLayout { session, op } => {
                self.asked_by(conn, false, |a| a.manage_layout(conn, session, op));
            }
            ControlMsg::NewSession2 {
                name,
                launch,
                size,
                on_exit,
            } => self.asked_by(conn, true, |a| {
                a.new_session2(conn, name, launch, size, on_exit);
            }),
            ControlMsg::ForgetDormant { target } => self.forget_dormant(conn, &target),
            ControlMsg::TreeRequest2 { dormant } => self.tree_request2(conn, dormant),
            ControlMsg::PaneCapture2 {
                call,
                pane,
                what,
                max_rows,
                max_bytes,
                styled,
            } => self.pane_capture2(conn, call, pane, what, max_rows, max_bytes, styled),
            ControlMsg::PaneInput { call, pane, items } => self.pane_input(conn, call, pane, items),
            ControlMsg::PanePaste { call, pane, text } => self.pane_paste(conn, call, pane, text),
            ControlMsg::ScreenWatch {
                watch,
                panes,
                styled,
                history,
                interval_ms,
            } => self.screen_watch(conn, watch, panes, styled, history, interval_ms),
            ControlMsg::ScreenAck { watch, pane, seq } => self.screen_ack(conn, watch, pane, seq),
            ControlMsg::ScreenUnwatch { watch, panes } => self.screen_unwatch(conn, watch, panes),
            // A window that is a session (`winproto.rs`).
            ControlMsg::ClientEnv { vars } => self.client_env(conn, vars),
            ControlMsg::NewSessionLayout {
                layout,
                name,
                free_name,
                launches,
            } => self.new_session_layout(conn, layout, name, free_name, launches, None),
            ControlMsg::NewSessionLayout2 {
                layout,
                name,
                free_name,
                launches,
                preludes,
            } => self.new_session_layout(conn, layout, name, free_name, launches, Some(preludes)),
            ControlMsg::BreakTab {
                tab,
                name,
                free_name,
            } => self.break_tab(conn, tab, name, free_name),
            ControlMsg::BreakPane {
                call,
                pane,
                name,
                free_name,
            } => self.break_pane(conn, call, pane, name, free_name),
            // Bring here (`movein.rs`).
            ControlMsg::MoveIn {
                call,
                into,
                what,
                select,
                confirmed,
            } => self.move_in(conn, call, into, what, select, confirmed),
            // Who shows a session (`shown.rs`).
            ControlMsg::ClientPlace {
                process,
                window,
                raise,
            } => self.client_place(conn, process, window, raise),
            ControlMsg::RaiseView {
                call,
                session,
                client,
                token,
                focus,
            } => self.raise_view(conn, call, session, client, token, focus),
            // The figures of the machine (`stats.rs`).
            ControlMsg::StatsSubscribe {
                every_ms,
                what,
                disks,
                commands,
            } => self.stats_subscribe(conn, every_ms, what, disks, commands),
            ControlMsg::StatsUnsubscribe => self.stats_unsubscribe(conn),
            // Whether the daemon could read its config file (a guest and a
            // control connection never get here).
            ControlMsg::ConfigWatch => {
                self.config_watch.insert(conn);
                let problem = self.config_problem.clone();
                self.send(conn, ControlMsg::ConfigState { problem });
            }
            // Stream-lane requests are WP-STREAM's; they never need the
            // actor.
            ControlMsg::Ack { .. }
            | ControlMsg::HistoryRequest { .. }
            | ControlMsg::ResyncRequest { .. }
            | ControlMsg::BlobRequest { .. } => {}
            // Phase 6 (supporter-services spec 6.4): the ports of
            // `crate::msg`, after the transport and role rules.
            m if m.phase6_feature() != 0 => self.phase6_request(conn, m),
            // Daemon-to-client kinds sent by a client: a protocol error.
            _ => {
                self.error(
                    conn,
                    ErrorCode::Protocol,
                    "a daemon-to-client message from a client",
                    ErrorAbout::Request,
                );
                self.close_conn(conn);
            }
        }
    }

    fn forbidden(&self, conn: ConnId) {
        self.error(
            conn,
            ErrorCode::Forbidden,
            "not allowed for a read-only client",
            ErrorAbout::Request,
        );
    }

    /// The answer to a client that may write but is not an admin, for an
    /// operation that takes one.
    fn forbidden_admin(&self, conn: ConnId) {
        self.error(
            conn,
            ErrorCode::Forbidden,
            FORBIDDEN_ADMIN,
            ErrorAbout::Request,
        );
    }

    fn connected_clients(&self, sid: SessionId) -> usize {
        self.connected_clients_besides(sid, None)
    }

    /// The connected clients of `sid`, not counting `besides` (the client
    /// that asks, when it shows `sid` itself).
    fn connected_clients_besides(&self, sid: SessionId, besides: Option<ClientId>) -> usize {
        self.sessions.get(&sid).map_or(0, |s| {
            s.clients
                .iter()
                .filter(|c| Some(**c) != besides)
                .filter(|c| self.clients.get(c).is_some_and(ClientSlot::connected))
                .count()
        })
    }

    // -------------------------------------------------------- sessions

    fn new_session(
        &mut self,
        conn: ConnId,
        name: Option<String>,
        launch: Launch,
        size: Option<crabitty_session_proto::msg::Area>,
        attach: Option<AttachParams>,
    ) {
        if !self.may_write(conn) {
            self.forbidden(conn);
            return;
        }
        if attach.is_some() && self.attached.contains_key(&conn) {
            self.error(
                conn,
                ErrorCode::Invalid,
                "this connection is already attached",
                ErrorAbout::Request,
            );
            return;
        }
        let Some((sid, name)) = self.start_session(conn, name, launch, size, attach.as_ref())
        else {
            return;
        };
        match attach {
            Some(p) => self.attach(conn, sid, p, true),
            None => {
                self.send(conn, ControlMsg::Created { session: sid, name });
            }
        }
    }

    /// Starts a session for `new_session` and `NewSession2`: the name is
    /// checked or picked, the limits are checked, the first pane starts,
    /// the session is saved, announced and written to the access log. A
    /// refusal is answered on `conn` (`None`); else its id and name.
    pub(crate) fn start_session(
        &mut self,
        conn: ConnId,
        name: Option<String>,
        launch: Launch,
        size: Option<crabitty_session_proto::msg::Area>,
        attach: Option<&AttachParams>,
    ) -> Option<(SessionId, String)> {
        let name = match name {
            Some(n) => {
                if let Err(m) = sessions::validate_name(&n) {
                    self.error(conn, ErrorCode::Invalid, &m, ErrorAbout::Request);
                    return None;
                }
                if self.name_in_use(&n) {
                    self.error(
                        conn,
                        ErrorCode::Exists,
                        &format!("a session named {n:?} exists"),
                        ErrorAbout::Request,
                    );
                    return None;
                }
                n
            }
            None => sessions::pick_name(&|n| self.name_in_use(n)),
        };
        if let Err(e) = self
            .cfg
            .limits
            .check_new_session(self.session_count(), self.pane_count())
        {
            self.error(conn, ErrorCode::Limit, &e.to_string(), ErrorAbout::Request);
            return None;
        }
        let area = size.or_else(|| attach.map(|a| a.area)).map(clamp_area);
        let policy = self.cfg.policy;
        let mut ssize = sizing::DEFAULT_SIZE;
        if let Some(a) = area {
            ssize.cols = a.cols;
            ssize.rows = a.rows;
        }
        if let SizePolicy::Fixed { cols, rows } = policy {
            ssize.cols = cols.clamp(1, 4096);
            ssize.rows = rows.clamp(1, 4096);
        }
        if let Some(a) = attach {
            ssize.cell_px = a.cell_px;
        }
        let (mut layout, fx) = SessionLayout::start(launch, ssize.cols, ssize.rows);
        layout.set_rules(self.cfg.limits.layout_rules(self.cfg.rules));
        let sid = SessionId(WindowId::next().0);
        self.recent += 1;
        self.sessions.insert(
            sid,
            Session {
                id: sid,
                name: name.clone(),
                created_ms: now_ms(),
                last_attached_ms: None,
                active_ms: Some(now_ms()),
                pane_floor_ms: 0,
                recent: self.recent,
                layout,
                policy,
                size: ssize,
                rev: 0,
                clients: BTreeSet::new(),
                on_exit: None,
            },
        );
        self.idle_since = None;
        let mut failed = None;
        if let Effect::Spawn { pane, spec, .. } = fx
            && let Err(m) = self.spawn(
                sid,
                pane,
                &spec.launch,
                spec.inherit_cwd_from,
                spec.size,
                false,
            )
        {
            failed = Some(m);
        }
        if let Some(m) = failed {
            self.end_session(sid, ByeReason::SessionEnded);
            self.error(
                conn,
                ErrorCode::Failed,
                &format!("the session's program could not start: {m}"),
                ErrorAbout::Request,
            );
            return None;
        }
        if let Some(s) = self.sessions.get_mut(&sid) {
            s.rev = 1;
        }
        self.persist_layout(sid);
        self.publish_view();
        self.raise_session_created(sid, false);
        self.access(Some(conn), AccessAction::New, Some(sid), None);
        Some((sid, name))
    }

    fn rename(&mut self, sid: SessionId, name: &str) -> Result<(), (ErrorCode, String)> {
        sessions::validate_name(name).map_err(|m| (ErrorCode::Invalid, m))?;
        if self
            .sessions
            .values()
            .any(|s| s.name == name && s.id != sid)
            || self.name_held(name)
        {
            return Err((
                ErrorCode::Exists,
                format!("a session named {name:?} exists"),
            ));
        }
        if let Some(s) = self.sessions.get_mut(&sid)
            && s.name != name
        {
            s.name = name.to_owned();
            // Before the new name is published: a guest that may not see
            // it is gone first.
            self.drop_guests_out_of_scope(sid);
            self.publish(sid);
            self.session_services_changed(sid);
        }
        Ok(())
    }

    /// After a rename: a guest attached to the session whose scope does
    /// not hold the new name is detached at once. The owner's list names
    /// sessions, and it is not rewritten to follow a rename. A guest's
    /// slot that waits for its client to come back goes too, so the old
    /// name's token cannot be used to return.
    pub(crate) fn drop_guests_out_of_scope(&mut self, sid: SessionId) {
        // Another account's programs on the session go the same way.
        self.control_guests_out_of_scope(sid);
        let Some(s) = self.sessions.get(&sid) else {
            return;
        };
        let out: Vec<(ClientId, Option<ConnId>)> = s
            .clients
            .iter()
            .filter_map(|id| self.clients.get(id))
            .filter(|slot| slot.guest)
            .filter(|slot| match slot.conn.and_then(|c| self.guest_scope(c)) {
                Some(scope) => !self.in_guest_scope(&scope, s),
                // No connection to ask: the scope is not known, so the
                // slot does not stay.
                None => true,
            })
            .map(|slot| (slot.id, slot.conn))
            .collect();
        if out.is_empty() {
            return;
        }
        for (id, conn) in out {
            if let Some(slot) = self.clients.get(&id) {
                self.raise_detached(sid, slot, crate::events::DetachReason::Kicked);
            }
            if !self.guest_gone(id, sid, sharing::RENAMED)
                && let Some(c) = conn
            {
                self.access(
                    Some(c),
                    AccessAction::Detach,
                    Some(sid),
                    Some(sharing::RENAMED.into()),
                );
            }
            self.remove_client(id);
            if let Some(c) = conn {
                self.bye(c, ByeReason::Kicked);
            }
        }
        self.schedule_resize(sid);
        self.update_focus(sid);
        self.facts(sid);
    }

    pub(crate) fn set_policy(&mut self, sid: SessionId, policy: SizePolicy) -> Result<(), String> {
        if let SizePolicy::Fixed { cols, rows } = policy
            && !((1..=4096).contains(&cols) && (1..=4096).contains(&rows))
        {
            return Err("a fixed size is 1 to 4096 columns and rows".into());
        }
        let Some(s) = self.sessions.get_mut(&sid) else {
            return Err("no such session".into());
        };
        if s.policy != policy {
            s.policy = policy;
            self.schedule_resize(sid);
            self.publish(sid);
        }
        Ok(())
    }

    fn detach_clients(&mut self, sid: SessionId, except: Option<ConnId>) {
        let ids: Vec<ClientId> = self
            .sessions
            .get(&sid)
            .map(|s| s.clients.iter().copied().collect())
            .unwrap_or_default();
        for id in ids {
            let conn = self.clients.get(&id).and_then(|c| c.conn);
            if conn.is_some() && conn == except {
                continue;
            }
            if let Some(slot) = self.clients.get(&id) {
                self.raise_detached(sid, slot, crate::events::DetachReason::Kicked);
            }
            self.guest_gone(id, sid, sharing::KICKED);
            self.remove_client(id);
            if let Some(c) = conn {
                self.bye(c, ByeReason::Kicked);
            }
        }
        self.schedule_resize(sid);
        self.update_focus(sid);
        self.facts(sid);
    }

    /// Ends a session: its panes' programs, its clients' attachments.
    pub(crate) fn end_session(&mut self, sid: SessionId, reason: ByeReason) {
        use crate::events::SessionExitReason as Why;
        if !self.sessions.contains_key(&sid) {
            return;
        }
        let why = match reason {
            ByeReason::ServerExit | ByeReason::Upgrade => Why::ServerExit,
            _ if self.merging => Why::Merged,
            _ if self.killing => Why::Killed,
            _ => Why::Exited,
        };
        self.raise_session_exited(sid, why);
        // A daemon stopping for another reason than kill-server keeps its
        // sessions' files: they are dormant at the next start (5.10).
        let gone_for_good = why != Why::ServerExit || self.stop == Some(ShutdownReason::KillServer);
        if gone_for_good && let Some(p) = &self.ports.persist {
            p.session_ended(sid);
        }
        let Some(s) = self.sessions.remove(&sid) else {
            return;
        };
        self.win_session_ended(sid);
        // Ending an adopted session detaches from tmux; the tmux session
        // goes on (spec 11.1).
        if let Some((a, _)) = self.tmux.remove(&sid) {
            a.detach();
        }
        self.screen_watch_session_ended(sid);
        for p in s.layout.pane_ids() {
            self.drop_pane(wire_pane(p));
        }
        let gone = match reason {
            ByeReason::ServerExit => "the daemon stopped",
            ByeReason::Upgrade => "the daemon was upgraded",
            _ => "the session ended",
        };
        for id in &s.clients {
            self.guest_gone(*id, sid, gone);
            if let Some(slot) = self.clients.remove(id)
                && let Some(c) = slot.conn
            {
                self.attached.remove(&c);
                self.set_route(c, None);
                self.bye(c, reason);
            }
        }
        self.control_session_ended(sid, reason);
        self.roster_session_ended(sid, &s.clients);
        self.focus.remove(&sid);
        self.resize_due.remove(&sid);
        self.folders.forget(sid);
        self.publish_view();
    }

    // ------------------------------------------------------------ tmux (spec 11.1)

    /// `[tmux] adopt` at start: the named sessions that exist, or all.
    fn adopt_configured(&mut self) {
        if self.cfg.tmux.adopt.is_empty() {
            return;
        }
        let Ok(names) = self.cfg.tmux.list_sessions() else {
            return;
        };
        for n in crate::tmux::adopt::adopt_targets(&self.cfg.tmux.adopt, &names) {
            self.tmux_adopt(None, Some(n));
        }
    }

    /// `TmuxAdopt`: starts an adoption; `Done` once it is attached (or an
    /// error when it ends first).
    fn tmux_adopt(&mut self, conn: Option<ConnId>, target: Option<String>) {
        use crate::tmux::adopt::{AdoptOptions, Adoption};
        // An admin request, as relay and secret requests are (6.4): an
        // admin peer with a read-write ceiling, not attached read-only.
        // Adoption at start from `[tmux] adopt` has no connection.
        if let Some(c) = conn
            && !self.relay_admin(c)
        {
            // Counted and logged as relay refusals are.
            self.admin_refused(c, "tmux adopt");
            return;
        }
        // A root service adopts no tmux session (`[tmux] adopt` is
        // refused at configuration time).
        if self.cfg.root {
            if let Some(c) = conn {
                self.error(
                    c,
                    ErrorCode::Unsupported,
                    crate::root::TMUX_RUNTIME,
                    ErrorAbout::Request,
                );
            }
            return;
        }
        if conn.is_some()
            && let Some(line) = self.relay.end_run()
        {
            eprintln!("{}: {line}", crabitty_brand::SESSION_BINARY_NAME);
        }
        let fail = |me: &Self, code: ErrorCode, m: &str| {
            if let Some(c) = conn {
                me.error(c, code, m, ErrorAbout::Request);
            }
        };
        let Some(name) =
            target.filter(|n| crabitty_config::remote::tmux_name_error(n).is_none() && n != "*")
        else {
            return fail(
                self,
                ErrorCode::Invalid,
                "name the tmux session to adopt (-t NAME)",
            );
        };
        if self.tmux.values().any(|(_, n)| *n == name) {
            return fail(
                self,
                ErrorCode::Exists,
                "that tmux session is already adopted",
            );
        }
        if let Err(e) = self.cfg.limits.check_new_session(
            self.session_count() + self.tmux_waiting.len(),
            self.pane_count(),
        ) {
            return fail(self, ErrorCode::Limit, &e.to_string());
        }
        let io = match self.cfg.tmux.open() {
            Ok(io) => io,
            Err(m) => return fail(self, ErrorCode::Failed, &m),
        };
        let sid = SessionId(WindowId::next().0);
        let sink = Arc::new(TmuxSink {
            h: self.h.clone(),
            wake: Arc::clone(&self.wake),
        });
        let size = sizing::DEFAULT_SIZE;
        let o = AdoptOptions {
            tmux_session: name.clone(),
            session: sid,
            pause_after_s: self.cfg.tmux.pause_after_s.max(1),
            engine: self.factory.engine(None, (size.cols, size.rows)),
            ring: RingConfig {
                bytes: usize::try_from(self.cfg.limits.output_ring).unwrap_or(usize::MAX),
            },
            size: None,
        };
        match Adoption::start(o, io, sink) {
            Ok(a) => {
                self.tmux.insert(sid, (a, name));
                self.tmux_waiting.insert(sid, conn);
            }
            Err(m) => fail(self, ErrorCode::Failed, &m),
        }
    }

    /// An intent of an adopted session goes to tmux (spec 11.2); `true`
    /// when `sid` is one.
    pub(crate) fn tmux_intent(
        &mut self,
        conn: ConnId,
        id: crabitty_session_proto::ids::IntentId,
        sid: SessionId,
        intent: &Intent,
    ) -> bool {
        let Some((a, _)) = self.tmux.get(&sid) else {
            return false;
        };
        let n = self.next_tmux_intent;
        self.next_tmux_intent += 1;
        if a.intent(n, intent.clone()) {
            self.tmux_intents.insert(n, (conn, id, sid));
        } else {
            self.send(
                conn,
                ControlMsg::IntentResult {
                    id,
                    outcome: crabitty_session_proto::intent::IntentOutcome::Failed(
                        "tmux is busy; try again".into(),
                    ),
                },
            );
        }
        true
    }

    /// `TmuxPane` (`hook-env`, spec 17.6): the daemon pane that shows tmux
    /// pane `%pane`. Answered for any authenticated peer, read-only ones
    /// included: it only maps a tmux pane number to ids every client
    /// already sees in `ListSessions` and `Attached`, and changes nothing.
    fn tmux_pane(&self, conn: ConnId, pane: u32) {
        // `TMUX_PANE` names a pane of whichever tmux server the caller runs
        // under, and another server numbers its panes the same way: the
        // answer names a pane only when the caller runs inside it (its
        // parent chain reaches that tmux pane's process, `pane_pid`, as
        // hook verification checks, 16.3). Elsewhere (no `/proc`) it never
        // names one.
        let caller = self.h.port(conn).and_then(|i| i.peer.pid);
        let found = self.tmux.iter().find_map(|(sid, (a, _))| {
            let p = a.pane_of_tmux(pane)?;
            // Only a pane the actor has taken in (its `PaneAdded` applied).
            self.panes.contains_key(&p).then_some((*sid, p))
        });
        let found = found.filter(|(_, p)| {
            let shell = self.h.panes().get(*p).and_then(|h| h.pid());
            match (caller, shell) {
                (Some(c), Some(s)) => {
                    crate::plugins::verify::descends_from(&crate::plugins::verify::ProcFs, c, s)
                }
                _ => false,
            }
        });
        self.send(
            conn,
            ControlMsg::TmuxPaneIs {
                session: found.map(|f| f.0),
                pane: found.map(|f| f.1),
            },
        );
    }

    fn tmux_event(&mut self, sid: SessionId, e: crate::tmux::adopt::AdoptEvent) {
        use crate::tmux::adopt::AdoptEvent as E;
        if !self.tmux.contains_key(&sid) {
            return;
        }
        match e {
            E::PaneAdded { pane, handle } => {
                // tmux decides how many panes the session has; the daemon's
                // limits (spec 4.3) still hold: past them the adoption ends.
                let in_session = self
                    .panes
                    .values()
                    .filter(|p| p.session == Some(sid))
                    .count();
                if let Err(e) = self
                    .cfg
                    .limits
                    .check_new_panes(in_session, self.pane_count(), 1)
                {
                    handle.terminate();
                    let reason = format!("the tmux session is too large to adopt: {e}");
                    return self.tmux_event(sid, E::Ended { reason });
                }
                self.h.panes().insert(handle);
                self.panes.insert(
                    pane,
                    PaneState {
                        session: Some(sid),
                        program: "tmux".into(),
                        ..PaneState::default()
                    },
                );
                self.pane_started(pane);
                self.wake.kick(pane);
            }
            E::Layout(doc) => {
                let Ok(mut layout) =
                    SessionLayout::from_doc(&doc, &mut crabitty_core::session_layout::IdentityIds)
                else {
                    return;
                };
                layout.set_rules(self.cfg.limits.layout_rules(self.cfg.rules));
                let new: Vec<PaneId> = layout
                    .pane_ids()
                    .into_iter()
                    .map(wire_pane)
                    .filter(|p| {
                        self.sessions
                            .get(&sid)
                            .is_none_or(|s| !s.layout.pane_ids().contains(&core_pane(*p)))
                    })
                    .collect();
                if let Some(s) = self.sessions.get_mut(&sid) {
                    s.layout = layout;
                    s.size.cols = doc.cols;
                    s.size.rows = doc.rows;
                } else {
                    let tmux_name = self
                        .tmux
                        .get(&sid)
                        .map(|(_, n)| n.clone())
                        .unwrap_or_default();
                    let name = crate::tmux::adopt::unique_session_name(&tmux_name, &|n| {
                        self.name_in_use(n)
                    });
                    self.recent += 1;
                    let mut size = sizing::DEFAULT_SIZE;
                    size.cols = doc.cols;
                    size.rows = doc.rows;
                    self.sessions.insert(
                        sid,
                        Session {
                            id: sid,
                            name,
                            created_ms: now_ms(),
                            last_attached_ms: None,
                            active_ms: Some(now_ms()),
                            pane_floor_ms: 0,
                            recent: self.recent,
                            layout,
                            policy: self.cfg.policy,
                            size,
                            rev: 0,
                            clients: BTreeSet::new(),
                            on_exit: None,
                        },
                    );
                    self.idle_since = None;
                    self.raise_session_created(sid, false);
                }
                self.after_change(sid, &new);
            }
            E::PaneGone { pane } => {
                self.drop_pane(pane);
                self.sync_session_streams(sid);
            }
            E::Hold { pane, text } => {
                if let Some(st) = self.panes.get_mut(&pane) {
                    st.hold = text;
                }
                self.send_pane_meta(pane);
            }
            E::IntentDone { id, outcome } => {
                if let Some((conn, iid, _)) = self.tmux_intents.remove(&id) {
                    self.send(conn, ControlMsg::IntentResult { id: iid, outcome });
                }
            }
            E::Notice(_) => {}
            E::Ready => {
                if let Some(Some(c)) = self.tmux_waiting.remove(&sid) {
                    self.send(c, ControlMsg::Done);
                }
            }
            E::Ended { reason } => {
                // Dropping the adoption detaches from tmux (if it is not
                // over already).
                self.tmux.remove(&sid);
                if let Some(Some(c)) = self.tmux_waiting.remove(&sid) {
                    self.error(c, ErrorCode::Failed, &reason, ErrorAbout::Request);
                }
                // Intents tmux will never answer now.
                let open: Vec<u64> = self
                    .tmux_intents
                    .iter()
                    .filter(|(_, (.., s))| *s == sid)
                    .map(|(n, _)| *n)
                    .collect();
                for n in open {
                    if let Some((conn, iid, _)) = self.tmux_intents.remove(&n) {
                        self.send(
                            conn,
                            ControlMsg::IntentResult {
                                id: iid,
                                outcome: crabitty_session_proto::intent::IntentOutcome::Failed(
                                    "the tmux session ended".into(),
                                ),
                            },
                        );
                    }
                }
                self.end_session(sid, ByeReason::SessionEnded);
                // Panes added before the first layout belong to no session
                // layout: end them too.
                let orphans: Vec<PaneId> = self
                    .panes
                    .iter()
                    .filter(|(_, st)| st.session == Some(sid))
                    .map(|(p, _)| *p)
                    .collect();
                for p in orphans {
                    self.drop_pane(p);
                }
            }
        }
    }

    fn drop_pane(&mut self, p: PaneId) {
        self.screen_watch_pane_gone(p);
        self.control_pane_gone(p);
        if let Some(h) = self.h.panes().remove(p) {
            h.terminate();
        }
        self.pane_gone_from_bus(p);
        if self.stop.is_none()
            && let (Some(per), Some(sid)) = (
                &self.ports.persist,
                self.panes.get(&p).and_then(|s| s.session),
            )
        {
            per.pane_closed(sid, p);
        }
        if let Some(sid) = self.panes.remove(&p).and_then(|s| s.session)
            && let Some(f) = self.focus.get_mut(&sid)
        {
            f.forget(p);
        }
    }

    /// Ends a pane the layout dropped (its streams end at the next
    /// `sync_streams`, with `Closed`).
    pub(crate) fn end_pane(&mut self, p: PaneId) {
        self.drop_pane(p);
    }

    pub(crate) fn attached_client(&self, conn: ConnId) -> Option<ClientId> {
        self.attached.get(&conn).copied()
    }

    pub(crate) fn cfg_limits(&self) -> DaemonLimits {
        self.cfg.limits
    }

    /// Panes that count against the daemon's limit: the running ones and
    /// those held for a window that is handing over.
    pub(crate) fn pane_count(&self) -> usize {
        self.h.panes().len() + self.adopt_hold.as_ref().map_or(0, |h| h.hold.panes.len())
    }

    pub(crate) fn pane_handle(&self, p: PaneId) -> Option<PaneHandle> {
        self.h.panes().get(p)
    }

    pub(crate) fn pane_launch(&self, p: PaneId) -> Launch {
        self.panes
            .get(&p)
            .map(|s| s.launch.clone())
            .unwrap_or_default()
    }

    pub(crate) fn pane_exited_now(&self, p: PaneId) -> bool {
        self.panes.get(&p).is_some_and(|s| s.exited.is_some())
    }

    // -------------------------------------------------------- attaching

    /// Attaches `conn` to `sid`; `created`: the session was just made for
    /// this client (`NewSession` with `attach`), which is no reattach
    /// (spec 12.2: `client.reattached` is for an existing session).
    fn attach(&mut self, conn: ConnId, sid: SessionId, params: AttachParams, created: bool) {
        if self.attached.contains_key(&conn) {
            self.error(
                conn,
                ErrorCode::Invalid,
                "this connection is already attached",
                ErrorAbout::Request,
            );
            return;
        }
        let Some(info) = self.conn_info(conn) else {
            return;
        };
        // A resume (spec 6.10) names its slot by client id; the token is
        // the only proof, compared in constant time and never logged. A
        // slot still bound to another connection is taken over: a client
        // that reconnects (over SSH, say) before the daemon noticed its
        // old transport died resumes instead of attaching afresh. The old
        // connection learns why and is closed.
        let mut taken_from = None;
        let resumed_slot = params.resume.as_ref().and_then(|r| {
            let slot = self.clients.get(&r.client)?;
            // A slot is resumed only by the kind of peer that made it: a
            // guest never takes the owner's slot, nor the owner a guest's.
            let ok = r.daemon_epoch == self.cfg.info.epoch
                && slot.session == sid
                && slot.guest == (info.peer.kind == PeerKind::Shared)
                && crate::clients::token_eq(&slot.resume_token, &params.resume_token);
            if ok {
                taken_from = slot.conn;
            }
            ok.then_some(r.client)
        });
        if let Some(old) = taken_from {
            self.take_over(old);
        }
        if resumed_slot.is_none()
            && let Err(e) = self.share_attach_check(conn, sid)
        {
            self.error(
                conn,
                ErrorCode::Limit,
                &e.to_string(),
                ErrorAbout::Session(sid),
            );
            self.access(
                Some(conn),
                AccessAction::Refused,
                Some(sid),
                Some("client limit".into()),
            );
            return;
        }
        let role = effective_role(params.role, info.peer.role_ceiling);
        let view = if info.features & features::INDEPENDENT_VIEW == 0 {
            ViewMode::Follow
        } else {
            params.view
        };
        let stamp = self.h.stamp();
        let area = clamp_area(params.area);
        let mut presence = params.presence.clone();
        presence.visible_panes.truncate(1024);
        let id = match resumed_slot {
            Some(id) => {
                if let Some(slot) = self.clients.get_mut(&id) {
                    slot.conn = Some(conn);
                    slot.dropped_at = None;
                    // The new transport's ceiling holds for the resumed
                    // slot too (a token never raises a role).
                    slot.role = effective_role(slot.role, info.peer.role_ceiling);
                    slot.area = area;
                    slot.cell_px = params.cell_px;
                    slot.presence = presence;
                    slot.subscription = params.subscribe;
                    slot.streaming.clear();
                }
                id
            }
            None => {
                // Mobile spec 18.1: a connection that opened plugin
                // channels before attaching keeps its channel-only slot's
                // client id.
                let id = self
                    .h
                    .connections()
                    .get(conn)
                    .and_then(|c| c.channel_client())
                    .unwrap_or_else(|| ClientId(WindowId::next().0));
                self.clients.insert(
                    id,
                    ClientSlot {
                        id,
                        conn: Some(conn),
                        session: sid,
                        role,
                        view,
                        area,
                        cell_px: params.cell_px,
                        presence,
                        last_active: stamp,
                        resume_token: params.resume_token,
                        independent: None,
                        subscription: params.subscribe,
                        streaming: BTreeSet::new(),
                        intents: RateLimiter::new(INTENTS_PER_SEC),
                        dropped_at: None,
                        kind: info.kind,
                        guest: info.peer.kind == PeerKind::Shared,
                    },
                );
                id
            }
        };
        self.attached.insert(conn, id);
        self.share_attached(conn);
        self.recent += 1;
        let recent = self.recent;
        let Some(s) = self.sessions.get_mut(&sid) else {
            return;
        };
        s.clients.insert(id);
        s.last_attached_ms = Some(now_ms());
        s.recent = recent;
        self.refresh_routes(sid);
        // An attach is activity: the layout file keeps its time.
        self.persist_layout(sid);
        let doc = self.doc(sid);
        let headers = self.pane_headers(sid);
        let Some(doc) = doc else { return };
        self.send(
            conn,
            ControlMsg::Attached {
                session: sid,
                client_id: id,
                layout: doc,
                panes: headers,
                resumed: resumed_slot.is_some(),
            },
        );
        for p in self.session_panes(sid) {
            let meta = self.pane_meta(p);
            self.send(conn, ControlMsg::PaneMeta { pane: p, meta });
        }
        self.sync_streams(id, params.resume.as_ref());
        self.schedule_resize(sid);
        self.update_focus(sid);
        self.facts(sid);
        self.relay_banner(conn, sid);
        let action = if resumed_slot.is_some() {
            AccessAction::Resume
        } else {
            if let Some(slot) = self.clients.get(&id).filter(|_| !created) {
                self.raise_reattached(sid, slot);
            }
            AccessAction::Attach
        };
        // A guest's record names its account; who it is is kept for the
        // record of its end.
        self.share_tag(conn, id);
        let label = self.guest_label(conn);
        self.access(Some(conn), action, Some(sid), label);
        self.control_notice_to(conn, sid);
        self.roster_attached(conn, id, sid);
        let _ = info.kind == ClientKind::Ctl;
    }

    fn pane_headers(&self, sid: SessionId) -> Vec<PaneHeader> {
        self.session_panes(sid)
            .into_iter()
            .filter_map(|p| {
                let h = self.h.panes().get(p)?;
                let (cols, rows) = h.size();
                Some(PaneHeader {
                    pane: p,
                    instance: h.instance(),
                    cols,
                    rows,
                })
            })
            .collect()
    }

    pub(crate) fn session_panes(&self, sid: SessionId) -> Vec<PaneId> {
        self.sessions.get(&sid).map_or_else(Vec::new, |s| {
            s.layout.pane_ids().into_iter().map(wire_pane).collect()
        })
    }

    /// Brings a client's streams in line with its subscription and the
    /// layout: `All` streams every tab pane (not parked ones, spec 5.7),
    /// `Visible` the panes its presence lists, `None` nothing; explicit
    /// `Subscribe`s add to that.
    pub(crate) fn sync_streams(
        &mut self,
        id: ClientId,
        resume: Option<&crabitty_session_proto::msg::Resume>,
    ) {
        let Some(slot) = self.clients.get(&id) else {
            return;
        };
        let Some(conn) = slot.conn else { return };
        let Some(s) = self.sessions.get(&slot.session) else {
            return;
        };
        let in_tabs: BTreeSet<PaneId> = s
            .layout
            .tabs()
            .iter()
            .flat_map(|t| t.tree().panes())
            .map(wire_pane)
            .collect();
        let all: BTreeSet<PaneId> = s.layout.pane_ids().into_iter().map(wire_pane).collect();
        let parked: BTreeSet<PaneId> = all.difference(&in_tabs).copied().collect();
        let mut want: BTreeSet<PaneId> = match slot.subscription {
            Subscription::All => in_tabs.clone(),
            Subscription::Visible => slot
                .presence
                .visible_panes
                .iter()
                .filter(|p| all.contains(p))
                .copied()
                .collect(),
            Subscription::None => BTreeSet::new(),
        };
        // Explicit subscriptions stay while the pane exists.
        want.extend(slot.streaming.iter().filter(|p| {
            all.contains(p) && !(slot.subscription == Subscription::All && parked.contains(p))
        }));
        let stop: Vec<(PaneId, GoneReason)> = slot
            .streaming
            .difference(&want)
            .map(|p| {
                let r = if !all.contains(p) {
                    GoneReason::Closed
                } else if parked.contains(p) {
                    GoneReason::Parked
                } else {
                    GoneReason::Unsubscribed
                };
                (*p, r)
            })
            .collect();
        let start: Vec<PaneId> = want.difference(&slot.streaming).copied().collect();
        for (p, reason) in stop {
            self.stream(conn, StreamCmd::Stop { pane: p, reason });
        }
        for p in start {
            if let Some(h) = self.h.panes().get(p) {
                let resume = resume.and_then(|r| r.panes.iter().find(|x| x.pane == p).copied());
                self.stream(
                    conn,
                    StreamCmd::Start {
                        pane: h,
                        mode: crabitty_session_proto::msg::SubscribeMode::Auto,
                        resume,
                    },
                );
            } else {
                want.remove(&p);
            }
        }
        if let Some(slot) = self.clients.get_mut(&id) {
            slot.streaming = want;
        }
    }

    pub(crate) fn sync_session_streams(&mut self, sid: SessionId) {
        let ids: Vec<ClientId> = self
            .sessions
            .get(&sid)
            .map(|s| s.clients.iter().copied().collect())
            .unwrap_or_default();
        for id in ids {
            self.sync_streams(id, None);
        }
    }

    fn client_of(&self, conn: ConnId) -> Option<ClientId> {
        self.attached.get(&conn).copied()
    }

    fn subscribe(
        &mut self,
        conn: ConnId,
        panes: &[PaneId],
        mode: crabitty_session_proto::msg::SubscribeMode,
    ) {
        let Some(id) = self.client_of(conn) else {
            return;
        };
        let Some(sid) = self.clients.get(&id).map(|s| s.session) else {
            return;
        };
        let all: BTreeSet<PaneId> = self.session_panes(sid).into_iter().collect();
        for p in panes.iter().take(1024) {
            if !all.contains(p) {
                self.error(
                    conn,
                    ErrorCode::NotFound,
                    "no such pane",
                    ErrorAbout::Pane(*p),
                );
                continue;
            }
            let fresh = self
                .clients
                .get_mut(&id)
                .is_some_and(|s| s.streaming.insert(*p));
            if fresh && let Some(h) = self.h.panes().get(*p) {
                self.stream(
                    conn,
                    StreamCmd::Start {
                        pane: h,
                        mode,
                        resume: None,
                    },
                );
            }
        }
    }

    fn unsubscribe(&mut self, conn: ConnId, panes: &[PaneId]) {
        let Some(id) = self.client_of(conn) else {
            return;
        };
        for p in panes.iter().take(1024) {
            let had = self
                .clients
                .get_mut(&id)
                .is_some_and(|s| s.streaming.remove(p));
            if had {
                self.stream(
                    conn,
                    StreamCmd::Stop {
                        pane: *p,
                        reason: GoneReason::Unsubscribed,
                    },
                );
            }
        }
    }

    // ------------------------------------------------- client reports

    fn client_area(&mut self, conn: ConnId, cols: u16, rows: u16, cell_px: (u16, u16)) {
        let Some(id) = self.client_of(conn) else {
            return;
        };
        if let Some(s) = self.clients.get_mut(&id) {
            s.area = clamp_area(crabitty_session_proto::msg::Area { cols, rows });
            s.cell_px = cell_px;
            let sid = s.session;
            self.schedule_resize(sid);
        }
    }

    fn presence(&mut self, conn: ConnId, mut p: crabitty_session_proto::msg::Presence) {
        let Some(id) = self.client_of(conn) else {
            return;
        };
        p.visible_panes.truncate(1024);
        let stamp = self.h.stamp();
        let Some(s) = self.clients.get_mut(&id) else {
            return;
        };
        let gained = p.focused && !s.presence.focused;
        let tray_opened = p.tray_expanded && !s.presence.tray_expanded;
        let visible_changed = s.presence.visible_panes != p.visible_panes;
        if gained {
            s.last_active = stamp;
        }
        s.presence = p;
        let sid = s.session;
        let sub = s.subscription;
        if gained {
            self.schedule_resize(sid);
        }
        if visible_changed && sub == Subscription::Visible {
            self.sync_streams(id, None);
        }
        self.update_focus(sid);
        self.facts(sid);
        if tray_opened {
            // A tray expanded after the previews were last sent (to
            // another client, or before any output): this client gets the
            // current lines now, not only after the next output.
            self.tray_previews_for(sid, conn);
        }
    }

    fn view_mode(&mut self, conn: ConnId, v: ViewMode) {
        let Some(id) = self.client_of(conn) else {
            return;
        };
        if let Some(s) = self.clients.get_mut(&id) {
            s.view = v;
            if v == ViewMode::Follow {
                s.independent = None;
            }
            let sid = s.session;
            self.schedule_resize(sid);
            self.update_focus(sid);
        }
    }

    fn independent_focus(
        &mut self,
        conn: ConnId,
        tab: crabitty_session_proto::ids::TabId,
        pane: PaneId,
    ) {
        let Some(id) = self.client_of(conn) else {
            return;
        };
        let Some(slot) = self.clients.get(&id) else {
            return;
        };
        if slot.view != ViewMode::Independent {
            return;
        }
        let ok = self.sessions.get(&slot.session).is_some_and(|s| {
            s.layout
                .tab(CoreTab(tab.0))
                .is_some_and(|t| t.tree().contains(core_pane(pane)))
        });
        if !ok {
            self.error(
                conn,
                ErrorCode::NotFound,
                "no such tab or pane",
                ErrorAbout::Pane(pane),
            );
            return;
        }
        if let Some(s) = self.clients.get_mut(&id) {
            s.independent = Some((tab, pane));
        }
    }

    /// Sends the presence facts of a session to the bus (spec 12.4).
    fn facts(&self, sid: SessionId) {
        let Some(bus) = &self.ports.bus else { return };
        let Some(s) = self.sessions.get(&sid) else {
            return;
        };
        let slots: Vec<&ClientSlot> = s
            .clients
            .iter()
            .filter_map(|c| self.clients.get(c))
            .filter(|c| c.connected())
            .collect();
        let mut focused = BTreeSet::new();
        let mut visible = BTreeSet::new();
        for c in &slots {
            visible.extend(c.presence.visible_panes.iter().copied());
            if c.read_write() && c.following() && c.presence.focused {
                focused.extend(c.presence.visible_panes.iter().copied());
            }
        }
        let idle = slots
            .iter()
            .map(|c| u32::try_from(c.presence.idle_ms / 60_000).unwrap_or(u32::MAX))
            .min();
        bus.facts(FactsUpdate {
            session: Some(sid),
            focused_panes: focused.into_iter().collect(),
            visible_panes: visible.into_iter().collect(),
            client_attached: !slots.is_empty(),
            app_running: !self.accepted.is_empty(),
            idle_minutes: idle,
        });
    }

    // ---------------------------------------------------------- sizing

    pub(crate) fn schedule_resize(&mut self, sid: SessionId) {
        if self.sessions.contains_key(&sid) {
            self.resize_due
                .entry(sid)
                .or_insert_with(|| Instant::now() + sizing::DEBOUNCE);
        }
    }

    fn refresh_input_stamps(&mut self, sid: SessionId) {
        let Some(s) = self.sessions.get(&sid) else {
            return;
        };
        let ids: Vec<ClientId> = s.clients.iter().copied().collect();
        for id in ids {
            let stamp = self
                .clients
                .get(&id)
                .and_then(|c| c.conn)
                .map(|c| self.route_input_stamp(c));
            if let (Some(st), Some(slot)) = (stamp, self.clients.get_mut(&id))
                && st > slot.last_active
                && slot.read_write()
            {
                slot.last_active = st;
            }
        }
    }

    /// Applies the size policy now (spec 5.4): one recorded resize per
    /// pane in tree order, then `SessionSize` and the new document.
    pub(crate) fn apply_size(&mut self, sid: SessionId) {
        self.refresh_input_stamps(sid);
        let Some(s) = self.sessions.get(&sid) else {
            return;
        };
        let slots: Vec<&ClientSlot> = s
            .clients
            .iter()
            .filter_map(|c| self.clients.get(c))
            .collect();
        let new = sizing::compute(s.policy, slots, s.size);
        // tmux decides an adopted session's sizes: ask it for the size
        // the policy chose; the next layout carries what tmux did
        // (spec 11.2).
        if let Some((a, _)) = self.tmux.get(&sid) {
            a.resize(new.cols, new.rows);
            return;
        }
        if new == s.size {
            return;
        }
        let resizes = s.layout.resize_all(new.cols, new.rows);
        let policy = s.policy;
        if let Some(s) = self.sessions.get_mut(&sid) {
            s.size = new;
        }
        for fx in resizes {
            if let Effect::Resize { pane, cols, rows } = fx
                && let Some(h) = self.h.panes().get(wire_pane(pane))
            {
                h.resize(cols, rows, new.cell_px);
            }
        }
        // The `Resized` records are in the rings: the schedulers do not
        // poll them.
        self.h.connections().wake_all();
        self.broadcast(
            sid,
            &ControlMsg::SessionSize {
                cols: new.cols,
                rows: new.rows,
                policy,
            },
        );
        self.publish(sid);
    }

    // ------------------------------------------------------------ focus

    /// Sends focus reports (mode 1004) when the pane focused for its
    /// program changed (spec 5.5).
    pub(crate) fn update_focus(&mut self, sid: SessionId) {
        let Some(s) = self.sessions.get(&sid) else {
            return;
        };
        let focused = sizing::session_focused(s.clients.iter().filter_map(|c| self.clients.get(c)));
        let target = sizing::focus_target(s.layout.focused_pane().map(wire_pane), focused);
        let reports = self.focus.entry(sid).or_default().update(target);
        for (p, on) in reports {
            if let Some(h) = self.h.panes().get(p) {
                let mut out = Vec::new();
                let wrote = {
                    let pane = h.pane();
                    let t = pane.lock();
                    t.encode_focus(on, &mut out)
                };
                if wrote && !out.is_empty() {
                    h.write(out);
                }
            }
        }
    }

    // ------------------------------------------------------- documents

    pub(crate) fn facts_of(&self, p: CorePane) -> PaneFacts {
        let w = wire_pane(p);
        let st = self.panes.get(&w);
        let h = self.h.panes().get(w);
        PaneFacts {
            pane: w,
            instance: h.as_ref().map(PaneHandle::instance).unwrap_or_default(),
            profile: None,
            program: st.map_or_else(String::new, |s| text::sanitize(&s.program, text::NAME_MAX)),
            integrated: st.is_some_and(|s| s.integrated),
            exited: st.and_then(|s| s.exited),
            command_since_ms: st.and_then(|s| s.command_since_ms),
            program_running: match (st, &h) {
                (Some(s), _) if s.exited.is_some() => Some(false),
                (_, Some(h)) => h.program_running(),
                _ => None,
            },
            monitor_activity: false,
            monitor_silence_s: 0,
        }
    }

    pub(crate) fn doc(&self, sid: SessionId) -> Option<crabitty_session_proto::layout::LayoutDoc> {
        let s = self.sessions.get(&sid)?;
        Some(s.doc(now_ms(), &|p| self.facts_of(p)))
    }

    fn pane_meta(&self, p: PaneId) -> PaneMetaDoc {
        let st = self.panes.get(&p);
        let sid = st.and_then(|s| s.session);
        let jobs = sid
            .and_then(|sid| self.sessions.get(&sid))
            .and_then(|s| s.layout.jobs(core_pane(p)))
            .map(|j| {
                j.live()
                    .take(64)
                    .map(|job| crabitty_session_proto::layout::JobDoc {
                        number: job.number,
                        state: match job.state {
                            crabitty_core::jobs::JobState::Running => {
                                crabitty_session_proto::layout::JobStateDoc::Running
                            }
                            crabitty_core::jobs::JobState::Stopped => {
                                crabitty_session_proto::layout::JobStateDoc::Stopped
                            }
                            crabitty_core::jobs::JobState::Done => {
                                crabitty_session_proto::layout::JobStateDoc::Done
                            }
                        },
                        command: text::sanitize(&job.command, text::TITLE_MAX),
                    })
                    .collect()
            })
            .unwrap_or_default();
        PaneMetaDoc {
            hold_text: st.and_then(|s| s.hold.clone()),
            jobs,
        }
    }

    pub(crate) fn send_pane_meta(&self, p: PaneId) {
        let Some(sid) = self.panes.get(&p).and_then(|s| s.session) else {
            return;
        };
        let meta = self.pane_meta(p);
        self.broadcast(sid, &ControlMsg::PaneMeta { pane: p, meta });
    }

    /// Sends a message to every connected client of a session.
    pub(crate) fn broadcast(&self, sid: SessionId, m: &ControlMsg) {
        let Some(s) = self.sessions.get(&sid) else {
            return;
        };
        for id in &s.clients {
            if let Some(c) = self.clients.get(id).and_then(|c| c.conn) {
                self.send(c, m.clone());
            }
        }
    }

    /// A new revision of a session's document: broadcast it (spec 5.6),
    /// hand it to persistence, refresh routes. A session whose last tab
    /// closed has ended.
    pub(crate) fn publish(&mut self, sid: SessionId) {
        let ended = self.sessions.get(&sid).is_some_and(|s| s.layout.is_empty());
        if ended {
            self.end_session(sid, ByeReason::SessionEnded);
            return;
        }
        let Some(s) = self.sessions.get_mut(&sid) else {
            return;
        };
        s.rev += 1;
        if let Some(doc) = self.doc(sid) {
            self.running_published(&doc);
            self.broadcast(sid, &ControlMsg::LayoutUpdate { doc });
        }
        self.persist_layout(sid);
        self.refresh_routes(sid);
        for p in self.session_panes(sid) {
            self.bus_pane(p);
        }
        self.publish_view();
    }

    fn persist_layout(&mut self, sid: SessionId) {
        if let Some(folders) = self.session_folders(sid) {
            self.persist_with(sid, folders);
        }
    }

    /// Hands a session's document and launch facts to persistence, with
    /// these folders ([`Actor::session_folders`]), and remembers them.
    fn persist_with(&mut self, sid: SessionId, folders: Vec<(PaneId, Option<PathBuf>)>) {
        let Some(p) = &self.ports.persist else { return };
        let Some(doc) = self.doc(sid) else { return };
        let launch: Vec<LaunchFacts> = folders
            .iter()
            .map(|(pane, cwd)| {
                let st = self.panes.get(pane).cloned().unwrap_or_default();
                LaunchFacts {
                    pane: *pane,
                    profile: st.launch.profile.clone(),
                    argv: st.launch.argv.clone().unwrap_or_default(),
                    cwd: cwd.clone(),
                    title: st.title.clone(),
                }
            })
            .collect();
        self.note_active_for_save(sid);
        p.layout_changed(sid, &doc, &launch);
        self.folders.saved(sid, folders);
    }

    // ---------------------------------------------------------- panes

    /// Starts a pane of a session (spec 5.11 environment). A program that
    /// cannot start leaves a message pane in its place, held, as a local
    /// window does; `strict` returns the error instead (a new session's
    /// first pane).
    pub(crate) fn spawn(
        &mut self,
        sid: SessionId,
        pane: CorePane,
        launch: &Launch,
        inherit: Option<CorePane>,
        size: (u16, u16),
        replace: bool,
    ) -> Result<(), String> {
        self.spawn_with(sid, pane, launch, inherit, size, replace, Vec::new())
    }

    /// [`spawn`](Self::spawn) whose engine first parses and records
    /// `prelude`, before any output of the program (a resurrected pane's
    /// saved scrollback, spec 5.10).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_with(
        &mut self,
        sid: SessionId,
        pane: CorePane,
        launch: &Launch,
        inherit: Option<CorePane>,
        size: (u16, u16),
        replace: bool,
        prelude: Vec<u8>,
    ) -> Result<(), String> {
        let w = wire_pane(pane);
        // Without a folder of its own a new pane starts where the pane it
        // inherits from is now (`Actor::pane_folder`).
        let cwd = launch
            .cwd
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| self.pane_folder(wire_pane(inherit?)));
        let cell_px = self.sessions.get(&sid).map_or((0, 0), |s| s.size.cell_px);
        let req = crate::panes::SpawnRequest {
            pane: w,
            session: sid,
            launch: launch.clone(),
            cwd: cwd.clone(),
            size,
            cell_px,
            session_env: crabitty_core::env::SessionEnv {
                socket: self.cfg.socket.clone(),
                session: sid.0,
                epoch: self.cfg.info.epoch,
            },
            ring: RingConfig {
                bytes: usize::try_from(self.cfg.limits.output_ring).unwrap_or(usize::MAX),
            },
            prelude,
            env: self.pane_env(sid),
            remote: self.remote_for_spawn(w, replace),
        };
        let waker = self.wake.waker(w);
        let mut st = PaneState {
            session: Some(sid),
            launch: launch.clone(),
            cwd,
            ..PaneState::default()
        };
        let pane_obj = match self.factory.spawn(&req, Arc::clone(&waker)) {
            Ok(p) => {
                let l = p.launch().clone();
                st.program = l.program.clone();
                st.integrated = l.integrated;
                let (activity, silence) = self.factory.monitor(l.profile.as_deref());
                if let Some(s) = self.sessions.get_mut(&sid) {
                    // The profile's monitors, unless the pane has its own
                    // (a respawned or resurrected pane keeps them).
                    let unset = s
                        .layout
                        .pane_record(pane)
                        .is_some_and(|r| !r.monitor_activity && r.monitor_silence_s == 0);
                    if unset && (activity || silence > 0) {
                        s.layout.set_monitor(pane, activity, silence);
                    }
                    s.layout.set_profile(pane, l.profile.clone());
                    s.layout.set_jobs(
                        pane,
                        crabitty_core::jobs::PaneJobs::with_token(l.jobs_token.clone()),
                    );
                }
                p
            }
            Err(e) => {
                if !replace && self.sessions.get(&sid).is_some_and(|s| s.rev == 0) {
                    return Err(e);
                }
                let engine = self.factory.engine(launch.profile.as_deref(), size);
                let p = crate::panes::message_pane(
                    &format!("Cannot start the program: {e}"),
                    engine,
                    Arc::clone(&waker),
                    req.ring,
                );
                st.exited = Some(ExitDoc {
                    code: None,
                    signal: None,
                });
                st.hold = Some(text::sanitize(&e, text::MESSAGE_MAX));
                p
            }
        };
        let handle = PaneHandle::new(w, pane_obj, req.win_size());
        self.h.panes().insert(handle);
        self.panes.insert(w, st);
        // A connection's fact, from the pane's launch (`commands`).
        self.via_opened(w);
        self.pane_started(w);
        // Events or output that arrived before the pane was in the table.
        self.wake.kick(w);
        Ok(())
    }

    fn pane_event(&mut self, p: PaneId, ev: PaneEvent) {
        let Some(sid) = self.panes.get(&p).and_then(|s| s.session) else {
            return;
        };
        if !self.sessions.contains_key(&sid) {
            return;
        }
        // A pane a live upgrade handed over after its program had exited
        // reports that exit again: held again, but the bus heard it once
        // (from the old daemon).
        let handed_exit = matches!(ev, PaneEvent::Exited(_)) && self.factory.handed_exit(p);
        // The services hear the pane's own marks only, never those of an
        // entry under its running command (`commands::mark_route`, kept
        // for the records of the same mark).
        let own = match &ev {
            PaneEvent::Engine(Event::PromptMark { kind, signed, .. }) => {
                self.mark_route(p, *kind, *signed) == crabitty_core::capture::MarkRoute::Own
            }
            _ => true,
        };
        if !handed_exit && own {
            self.pane_event_to_services(p, &ev);
        }
        if matches!(ev, PaneEvent::Exited(_) | PaneEvent::Failed(_)) {
            // A command that ran when the program ended has its record
            // closed (session-control spec 2.3).
            self.record_exit(p);
        }
        let ended = matches!(ev, PaneEvent::Exited(_) | PaneEvent::Failed(_));
        if let PaneEvent::Exited(status) = &ev {
            self.screen_watch_pane_exited(p, Some(exit_doc(*status)));
        } else if ended {
            self.screen_watch_pane_exited(p, None);
        }
        match ev {
            PaneEvent::Engine(e) => self.engine_event(sid, p, e),
            PaneEvent::Exited(status) => self.pane_exited(sid, p, exit_doc(status)),
            PaneEvent::Failed(msg) => self.pane_failed(sid, p, &msg),
        }
        if ended {
            // The control calls that wait on the pane are answered, with
            // the exit known (a pane closed on exit had them answered as
            // it went).
            self.calls_pane_ended(p, false);
        }
    }

    fn parked(&self, sid: SessionId, p: PaneId) -> bool {
        self.sessions
            .get(&sid)
            .is_some_and(|s| s.layout.tray_card(core_pane(p)).is_some())
    }

    fn pane_exited(&mut self, sid: SessionId, p: PaneId, e: ExitDoc) {
        if self.panes.get(&p).is_some_and(|s| s.failed) {
            return;
        }
        if self.parked(sid, p) {
            // Held while parked (background-tasks 4.3).
            if let Some(st) = self.panes.get_mut(&p) {
                st.exited = Some(e);
            }
            if let Some(s) = self.sessions.get_mut(&sid) {
                s.layout.set_task_state(
                    core_pane(p),
                    crabitty_session_proto::layout::TaskStateDoc::Ended {
                        code: e.code,
                        signal: e.signal,
                    },
                    None,
                );
            }
            self.publish(sid);
            return;
        }
        // The session's own choice first (a program that drives sessions
        // set it at the start), else `shell.on_exit`.
        let on_exit = self
            .sessions
            .get(&sid)
            .and_then(|s| s.on_exit)
            .map_or(self.cfg.on_exit, manage::config_on_exit);
        // A connection whose host refused the command marks holds with
        // the offer to connect without them (`commands`).
        let refused = self.via_failed_fast(p, e.code, e.signal);
        let close = !refused
            && match on_exit {
                OnExit::Close => true,
                OnExit::Hold => false,
                OnExit::HoldOnError => e.code == Some(0),
            };
        if let Some(st) = self.panes.get_mut(&p) {
            st.exited = Some(e);
            st.command_since_ms = None;
            if refused {
                st.hold = Some(crabitty_core::instance::marks_refused_banner());
            } else if !close {
                st.hold = Some(exit_text(&e));
            }
        }
        if close {
            // The exit reaches the clients before the session ends.
            self.announce_last_exit(sid);
            self.apply_internal(
                sid,
                &Intent::ClosePane {
                    pane: p,
                    confirmed: true,
                },
            );
        } else {
            self.send_pane_meta(p);
            self.publish(sid);
        }
    }

    /// A panic on the pane's thread (spec 4.3): this pane only ends; it is
    /// held with "internal error" and its streams end with `Failed`.
    fn pane_failed(&mut self, sid: SessionId, p: PaneId, msg: &str) {
        let _ = msg; // Not shown: it may carry program output.
        if let Some(st) = self.panes.get_mut(&p) {
            if st.failed {
                return;
            }
            st.failed = true;
            st.exited = Some(ExitDoc {
                code: None,
                signal: None,
            });
            st.command_since_ms = None;
            st.hold = Some("internal error".into());
        }
        if let Some(h) = self.h.panes().get(p) {
            h.terminate();
        }
        let ids: Vec<ClientId> = self
            .sessions
            .get(&sid)
            .map(|s| s.clients.iter().copied().collect())
            .unwrap_or_default();
        for id in ids {
            let conn = self.clients.get(&id).and_then(|c| c.conn);
            let had = self
                .clients
                .get_mut(&id)
                .is_some_and(|s| s.streaming.remove(&p));
            if had && let Some(c) = conn {
                self.stream(
                    c,
                    StreamCmd::Stop {
                        pane: p,
                        reason: GoneReason::Failed,
                    },
                );
            }
        }
        if self.parked(sid, p)
            && let Some(s) = self.sessions.get_mut(&sid)
        {
            s.layout.set_task_state(
                core_pane(p),
                crabitty_session_proto::layout::TaskStateDoc::Ended {
                    code: None,
                    signal: None,
                },
                None,
            );
        }
        self.send_pane_meta(p);
        self.publish(sid);
    }

    fn engine_event(&mut self, sid: SessionId, p: PaneId, e: Event) {
        let cp = core_pane(p);
        match e {
            Event::Bell => {
                let changed = self
                    .sessions
                    .get_mut(&sid)
                    .is_some_and(|s| s.layout.note_bell(cp));
                if changed {
                    self.publish(sid);
                }
            }
            Event::Progress { state, percent } => {
                use crabitty_session_proto::layout::Progress;
                use crabitty_vt_core::event::ProgressState as S;
                let v = percent.unwrap_or(0);
                let prog = match state {
                    S::Hidden => Progress::None,
                    S::Normal => Progress::Normal(v),
                    S::Error => Progress::Error(v),
                    S::Indeterminate => Progress::Indeterminate,
                    S::Paused => Progress::Paused(v),
                };
                let changed = self.sessions.get_mut(&sid).is_some_and(|s| {
                    let Some(tab) = s.layout.tab_of(cp) else {
                        return false;
                    };
                    let focused = s.layout.tab(tab).is_some_and(|t| t.tree().focused() == cp);
                    focused && s.layout.set_tab_progress(tab, prog)
                });
                if changed {
                    self.publish(sid);
                }
            }
            Event::TitleChanged => {
                let title = self
                    .h
                    .panes()
                    .get(p)
                    .map(|h| h.pane().lock().title().to_owned())
                    .unwrap_or_default();
                if let Some(st) = self.panes.get_mut(&p) {
                    st.title = text::sanitize(&title, text::TITLE_MAX);
                }
                self.bus_pane(p);
                let changed = self
                    .sessions
                    .get_mut(&sid)
                    .is_some_and(|s| s.layout.set_task_title(cp, &title));
                if changed {
                    self.publish(sid);
                }
            }
            Event::WorkingDirectoryChanged => {
                self.record_folder_host(p);
                let cwd = self.h.panes().get(p).and_then(|h| {
                    let pane = h.pane();
                    let t = pane.lock();
                    commands::reported_cwd(t.working_directory()?)
                });
                if let (Some(st), Some(c)) = (self.panes.get_mut(&p), cwd) {
                    // Only a report of another folder owes a save.
                    let moved = st.cwd.as_ref() != Some(&c);
                    st.cwd = Some(c);
                    self.bus_pane(p);
                    if moved {
                        self.folder_reported(sid, Instant::now());
                    }
                }
            }
            Event::PromptMark {
                kind,
                row,
                exit_code,
                signed,
            } => self.prompt_mark(sid, p, (kind, row), exit_code, signed),
            Event::ShellJobs(payload) => {
                let ok = self
                    .sessions
                    .get_mut(&sid)
                    .and_then(|s| s.layout.jobs_mut(cp))
                    .is_some_and(|j| j.report(&payload).is_ok());
                if ok {
                    self.send_pane_meta(p);
                }
            }
            Event::SizeChanged { .. } => {
                // The program resized the engine itself (DECCOLM): the
                // session decides sizes, so size it back, recorded.
                if let Some(h) = self.h.panes().get(p) {
                    let (cols, rows) = h.size();
                    let cell = self.sessions.get(&sid).map_or((0, 0), |s| s.size.cell_px);
                    let size = crabitty_pty::WinSize {
                        cols,
                        rows,
                        pixel_width: cols.saturating_mul(cell.0),
                        pixel_height: rows.saturating_mul(cell.1),
                    };
                    h.resize_tracked(size);
                    self.h.connections().wake_all();
                }
            }
            Event::ClipboardWrite { targets, data } => {
                self.clipboard_write(sid, p, targets, data);
            }
            Event::ClipboardReadRequest { id, targets } => {
                self.clipboard_read(sid, p, id, targets);
            }
            Event::ScreenChanged => self.record_screen(p),
            Event::Reset => self.control_reset(p),
            _ => {}
        }
    }

    fn prompt_mark(
        &mut self,
        sid: SessionId,
        p: PaneId,
        (kind, row): (
            crabitty_vt_core::grid::PromptKind,
            crabitty_vt_core::grid::RowId,
        ),
        exit_code: Option<i32>,
        signed: bool,
    ) {
        use crabitty_session_proto::layout::TaskStateDoc;
        use crabitty_vt_core::grid::PromptKind;
        // An entry under the running command, or a mark that is not the
        // shell's: only its records follow it (`commands::entry_route`).
        if self.entry_route(sid, p, (kind, row), exit_code, signed) {
            return;
        }
        let cp = core_pane(p);
        let input_at = if kind == PromptKind::CommandStart {
            self.h.panes().get(p).and_then(|h| {
                let pane = h.pane();
                let t = pane.lock();
                let col = t.grid().row_by_id(row).and_then(|r| {
                    r.row()
                        .prompt_marks()
                        .iter()
                        .rev()
                        .find(|m| m.kind == PromptKind::CommandStart)
                        .map(|m| m.col)
                })?;
                Some((row.0, col))
            })
        } else {
            None
        };
        let now = now_ms();
        let mut changed = false;
        if let Some(s) = self.sessions.get_mut(&sid) {
            if let Some(j) = s.layout.jobs_mut(cp) {
                j.mark(kind, input_at);
            }
            match kind {
                PromptKind::OutputStart => {
                    changed |= s
                        .layout
                        .set_task_state(cp, TaskStateDoc::Running, Some(now));
                }
                PromptKind::CommandEnd => {
                    changed |=
                        s.layout
                            .set_task_state(cp, TaskStateDoc::Done { exit: exit_code }, None);
                }
                _ => {}
            }
        }
        if let Some(st) = self.panes.get_mut(&p) {
            let before = st.command_since_ms;
            match kind {
                PromptKind::OutputStart => st.command_since_ms = Some(now),
                PromptKind::CommandEnd | PromptKind::PromptStart => st.command_since_ms = None,
                _ => {}
            }
            changed |= before != st.command_since_ms;
        }
        if changed {
            self.publish(sid);
        }
        self.record_mark(sid, p, kind, row, exit_code);
        self.control_mark(p, kind);
    }

    /// The connected client of a session that most recently sent input or
    /// gained focus (spec 5.8's "active" client); read-write only when
    /// `rw`. Never a guest: this chooses whose clipboard a program in the
    /// session writes and reads, and that is the owner's, not the
    /// clipboard of another account.
    fn active_client(&mut self, sid: SessionId, rw: bool) -> Option<ConnId> {
        self.refresh_input_stamps(sid);
        let s = self.sessions.get(&sid)?;
        s.clients
            .iter()
            .filter_map(|c| self.clients.get(c))
            .filter(|c| c.connected() && !c.guest && (!rw || c.read_write()))
            .max_by_key(|c| c.last_active)
            .and_then(|c| c.conn)
    }

    fn clipboard_write(
        &mut self,
        sid: SessionId,
        p: PaneId,
        targets: crabitty_vt_core::event::ClipboardTargets,
        mut data: Vec<u8>,
    ) {
        use crabitty_session_proto::msg::ClipboardKind;
        let kind = if targets.clipboard || !(targets.primary || targets.select) {
            ClipboardKind::Clipboard
        } else {
            ClipboardKind::Primary
        };
        data.truncate(1 << 20);
        if let Some(c) = self.active_client(sid, false) {
            self.send(
                c,
                ControlMsg::ClipboardWrite {
                    pane: p,
                    kind,
                    data,
                },
            );
        }
    }

    fn clipboard_read(
        &mut self,
        sid: SessionId,
        p: PaneId,
        engine_id: crabitty_vt_core::event::ClipboardRequestId,
        targets: crabitty_vt_core::event::ClipboardTargets,
    ) {
        use crabitty_session_proto::msg::ClipboardKind;
        let busy = !self.clip_reads.is_empty();
        let target = self.active_client(sid, true);
        let (Some(c), false) = (target, busy) else {
            // One read at a time, and none without a read-write client.
            self.answer_engine_read(p, engine_id, None);
            return;
        };
        let id = self.next_clip;
        self.next_clip += 1;
        self.clip_reads.insert(
            id,
            ClipRead {
                pane: p,
                engine_id,
                since: Instant::now(),
            },
        );
        let kind = if targets.primary || targets.select {
            ClipboardKind::Primary
        } else {
            ClipboardKind::Clipboard
        };
        self.send(c, ControlMsg::ClipboardRead { id, pane: p, kind });
    }

    fn clipboard_answer(&mut self, conn: ConnId, id: u64, data: Option<Vec<u8>>) {
        if self.attachment_role(conn) != Some(Role::ReadWrite) {
            return;
        }
        if let Some(r) = self.clip_reads.remove(&id) {
            self.answer_engine_read(r.pane, r.engine_id, data.as_deref());
        }
    }

    /// Answers an OSC 52 read: the engine encodes the reply (no screen
    /// change), and the reply bytes go to the program.
    fn answer_engine_read(
        &self,
        p: PaneId,
        id: crabitty_vt_core::event::ClipboardRequestId,
        data: Option<&[u8]>,
    ) {
        if let Some(h) = self.h.panes().get(p) {
            let mut out = Vec::new();
            {
                let pane = h.pane();
                let mut t = pane.lock();
                t.answer_clipboard_read(id, data);
                t.take_replies(&mut out);
            }
            if !out.is_empty() {
                h.write(out);
            }
        }
    }

    // ---------------------------------------------------------- timers

    pub(crate) fn timers(&mut self, now: Instant) {
        self.control_timers(now);
        self.screen_watch_due(now);
        self.share_timers(now);
        self.roster_timers(now);
        self.elevation_timers(now);
        self.manage_timers(now);
        let due: Vec<SessionId> = self
            .resize_due
            .iter()
            .filter(|(_, t)| **t <= now)
            .map(|(s, _)| *s)
            .collect();
        for sid in due {
            self.resize_due.remove(&sid);
            self.apply_size(sid);
        }
        // The `active` policy follows input, which the readers note.
        let active: Vec<SessionId> = self
            .sessions
            .values()
            .filter(|s| s.policy == SizePolicy::Active)
            .map(|s| s.id)
            .collect();
        for sid in active {
            self.apply_size(sid);
        }
        // Resume grace (spec 6.10).
        let expired: Vec<ClientId> = self
            .clients
            .values()
            .filter(|c| {
                c.dropped_at
                    .is_some_and(|t| now.duration_since(t) >= RESUME_GRACE)
            })
            .map(|c| c.id)
            .collect();
        for id in expired {
            let sid = self.clients.get(&id).map(|c| c.session);
            if let (Some(sid), Some(slot)) = (sid, self.clients.get(&id)) {
                self.raise_detached(sid, slot, crate::events::DetachReason::Lost);
            }
            let guest = sid.is_some_and(|sid| self.guest_gone(id, sid, sharing::LOST));
            self.remove_client(id);
            if let Some(sid) = sid
                && !guest
            {
                self.access(
                    None,
                    AccessAction::Detach,
                    Some(sid),
                    Some("resume grace ended".into()),
                );
            }
        }
        // Clipboard reads time out (spec 5.8).
        let late: Vec<u64> = self
            .clip_reads
            .iter()
            .filter(|(_, r)| now.duration_since(r.since) >= CLIPBOARD_READ_TIMEOUT)
            .map(|(id, _)| *id)
            .collect();
        for id in late {
            if let Some(r) = self.clip_reads.remove(&id) {
                self.answer_engine_read(r.pane, r.engine_id, None);
            }
        }
        // The output work (activity markers, tray previews), at most every
        // PREVIEW_INTERVAL; the pump nudges again on the next output.
        if now.duration_since(self.last_preview) >= crabitty_core::park::PREVIEW_INTERVAL {
            self.last_preview = now;
            self.h.0.nudged.store(false, Ordering::Release);
            let mut marked = BTreeSet::new();
            let mut printed = BTreeSet::new();
            for (p, st) in &self.panes {
                let Some(sid) = st.session else { continue };
                if !self.h.panes().get(*p).is_some_and(|h| h.take_output()) {
                    continue;
                }
                printed.insert(*p);
                if let Some(s) = self.sessions.get_mut(&sid)
                    && s.layout.note_activity(core_pane(*p), now_ms())
                {
                    marked.insert(sid);
                }
            }
            #[cfg(test)]
            {
                self.test_passes.0 += 1;
                if !printed.is_empty() {
                    self.test_passes.1 = self.test_passes.0;
                }
            }
            marked.extend(self.running_changed(printed));
            for sid in marked {
                self.publish(sid);
            }
            self.tray_previews();
        }
        if now.duration_since(self.last_scrollback) >= crate::persist::SCROLLBACK_INTERVAL {
            self.last_scrollback = now;
            self.save_scrollback();
        }
        self.folder_timers(now);
        if self.expiry_deadline().is_some_and(|d| now >= d) {
            self.expire_dormant(now);
        }
        self.idle(now);
    }

    fn idle(&mut self, now: Instant) {
        let Some(after) = self.cfg.exit_when_idle else {
            return;
        };
        let relay_busy = self.ports.relay.as_ref().is_some_and(|r| {
            let s = r.status();
            s.enrollment.is_some() || !s.watching.is_empty()
        });
        // Another account's connection does not keep the daemon running.
        let idle = self.sessions.is_empty()
            && self.accepted.len() == self.guest_count()
            && self.clients.values().all(|c| c.guest)
            && !relay_busy;
        if !idle {
            self.idle_since = None;
            return;
        }
        let since = *self.idle_since.get_or_insert(now);
        if now.duration_since(since) >= after {
            self.stop.get_or_insert(ShutdownReason::Idle);
        }
    }

    /// Ends everything (spec 4.3 `kill-server`): `Bye` to every
    /// connection, every pane's program ended.
    pub(crate) fn shutdown(&mut self, reason: &ShutdownReason) {
        self.h.0.stopping.store(true, Ordering::Release);
        // Control calls that wait are answered before their connections
        // are told goodbye.
        self.calls_stopping();
        let bye = match reason {
            ShutdownReason::Upgrade => ByeReason::Upgrade,
            _ => ByeReason::ServerExit,
        };
        if *reason != ShutdownReason::KillServer {
            // Their last state, for the dormant sessions of the next start.
            self.save_scrollback();
            // Every session's last activity first; the folders that moved
            // are written with it, so the folder pass finds none left.
            self.save_activity();
            self.save_moved_folders();
        }
        let conns: Vec<ConnId> = self.accepted.iter().copied().collect();
        for c in conns {
            self.bye(c, bye);
        }
        // Every guest was told; the shared socket and its folder go.
        self.share_shutdown();
        let sids: Vec<SessionId> = self.sessions.keys().copied().collect();
        for sid in sids {
            self.end_session(sid, bye);
        }
        for h in self.h.panes().all() {
            h.terminate();
            self.h.panes().remove(h.id());
        }
        if let Some(p) = &self.ports.persist {
            p.flush();
        }
        self.stop_phase6();
        // The handle outlives the actor (services and their threads keep
        // clones): the connections' ports go now, so nothing but their own
        // threads holds a connection after the stop (`Running::join`).
        lock(&self.h.0.conns).clear();
    }
}

// ------------------------------------------------------------- the daemon

/// Accepts connections and runs them (the reader and scheduler threads of
/// spec 3.3): [`crate::conn::StreamServer`].
pub trait ConnServer: Send + Sync {
    /// Runs one accepted connection (on its own threads; returns at once).
    fn serve(
        &self,
        conn: ConnId,
        t: Box<dyn crabitty_session_transport::Transport>,
        h: ActorHandle,
    );

    /// The daemon applied a reloaded configuration: what the server reads
    /// when a connection starts follows it. Default: nothing.
    fn config_reloaded(&self, config: &crabitty_config::Config) {
        let _ = config;
    }
}

/// How long a stopping daemon waits for its connections' threads to end
/// (a reader notices the shutdown at once on Unix, within a quarter of a
/// second on a Windows pipe; one waiting for a plugin hook's reply may
/// take longer and is left behind).
const CONN_CLOSE_WAIT: Duration = Duration::from_secs(5);

/// What a running daemon gives back: its handle and how to stop it.
pub struct Running {
    /// The way into the actor.
    pub handle: ActorHandle,
    stopper: Option<crabitty_session_transport::ListenerStopper>,
    actor: Option<std::thread::JoinHandle<ShutdownReason>>,
    accept: Option<std::thread::JoinHandle<()>>,
    pump: Option<std::thread::JoinHandle<()>>,
    wake: Arc<WakeQueue>,
}

impl std::fmt::Debug for Running {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Running")
    }
}

impl Running {
    /// Asks the daemon to stop (as `kill-server` without the access
    /// record) and waits for it.
    pub fn stop(mut self) -> ShutdownReason {
        self.handle.post(ActorMsg::Shutdown(ShutdownReason::Signal));
        self.join()
    }

    /// Waits until the daemon stops by itself (idle, `kill-server`).
    pub fn wait(mut self) -> ShutdownReason {
        self.join()
    }

    fn join(&mut self) -> ShutdownReason {
        let r = self
            .actor
            .take()
            .and_then(|a| a.join().ok())
            .unwrap_or(ShutdownReason::Signal);
        if let Some(s) = self.stopper.take() {
            s.stop();
        }
        if let Some(a) = self.accept.take() {
            let _ = a.join();
        }
        // Every connection ends and lets its transport go before the
        // daemon counts as stopped: on Windows an open pipe instance keeps
        // the pipe's name from the next daemon.
        if !self
            .handle
            .connections()
            .close_all(Instant::now() + CONN_CLOSE_WAIT)
        {
            eprintln!(
                "{}: connections still open {} s after the stop",
                crabitty_brand::SESSION_BINARY_NAME,
                CONN_CLOSE_WAIT.as_secs()
            );
        }
        self.wake.stop();
        if let Some(p) = self.pump.take() {
            let _ = p.join();
        }
        r
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.actor.is_some() {
            self.handle.post(ActorMsg::Shutdown(ShutdownReason::Signal));
            self.join();
        }
    }
}

/// `sessiond.limits.image_budget` (spec 4.5): the decoded bytes all images
/// of the daemon may hold at once, the budget of the process-wide decoder
/// its panes decode with. A decode beyond it fails (the image draws as a
/// failed one); each engine's own memory cap is at most the budget too
/// ([`crate::panes::daemon_engine_config`]), so a pane evicts first.
fn configure_images(budget: u64) {
    let applied = crabitty_image::Decoder::configure_global(crabitty_image::DecoderOptions {
        process_max_bytes: budget,
        ..crabitty_image::DecoderOptions::default()
    });
    if !applied {
        // Only a second daemon in one process (tests) gets here.
        eprintln!(
            "{}: the image budget of an earlier start stays in force",
            crabitty_brand::SESSION_BINARY_NAME
        );
    }
}

/// Starts the actor, the pump and (with a listener) the accept loop.
pub fn start(
    cfg: ActorConfig,
    ports: Ports,
    factory: Box<dyn PaneFactory>,
    listener: Option<crabitty_session_transport::Listener>,
    server: Arc<dyn ConnServer>,
) -> std::io::Result<Running> {
    configure_images(cfg.limits.image_budget);
    let (tx, rx) = std::sync::mpsc::channel();
    let table = Arc::new(PaneTable::default());
    let shared = Arc::new(Shared {
        tx: tx.clone(),
        info: RwLock::new(cfg.info.clone()),
        conns: Mutex::new(HashMap::new()),
        panes: Arc::clone(&table),
        routes: RwLock::new(HashMap::new()),
        registry: crate::conn::Connections::default(),
        next_conn: AtomicU64::new(1),
        stamps: Arc::new(AtomicU64::new(0)),
        stopping: AtomicBool::new(false),
        nudged: Arc::new(AtomicBool::new(false)),
        typed: AtomicBool::new(false),
        control_off: AtomicBool::new(!cfg.control.enabled),
        exporters: Mutex::new(HashMap::new()),
    });
    let handle = ActorHandle(shared);
    let wake = Arc::new(WakeQueue::default());
    let registry = handle.connections().clone();
    let (nudged, nudge_tx) = (Arc::clone(&handle.0.nudged), tx.clone());
    let pump = crate::panes::spawn_pump(
        Arc::clone(&wake),
        Arc::clone(&table),
        tx,
        Arc::new(move || {
            registry.wake_all();
            nudge(&nudged, &nudge_tx);
        }),
    )?;
    let actor_handle = handle.clone();
    let actor_wake = Arc::clone(&wake);
    let actor_server = Arc::clone(&server);
    let actor = std::thread::Builder::new()
        .name("sessiond-actor".into())
        .spawn(move || {
            let panes = Arc::clone(actor_handle.panes());
            let mut a = Actor::new(actor_handle, cfg, ports, factory, actor_wake, actor_server);
            a.start_services();
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| a.run(&rx))) {
                Ok(r) => r,
                Err(_) => {
                    // A panic on the actor ends the daemon; every pane's
                    // program is ended as at kill-server (spec 4.3).
                    for h in panes.all() {
                        h.terminate();
                    }
                    ShutdownReason::Signal
                }
            }
        })?;
    let (stopper, accept) = match listener {
        Some(mut l) => {
            let stopper = l.stopper();
            let h = handle.clone();
            let accept = std::thread::Builder::new()
                .name("sessiond-accept".into())
                .spawn(move || {
                    loop {
                        match l.accept() {
                            Ok(t) => {
                                if h.stopping() {
                                    continue;
                                }
                                let id = h.next_conn_id();
                                server.serve(id, t, h.clone());
                            }
                            Err(crabitty_session_transport::TransportError::Io(e))
                                if e.kind() == std::io::ErrorKind::ConnectionAborted =>
                            {
                                return;
                            }
                            Err(_) => {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                        }
                    }
                })?;
            (Some(stopper), Some(accept))
        }
        None => (None, None),
    };
    Ok(Running {
        handle,
        stopper,
        actor: Some(actor),
        accept,
        pump: Some(pump),
        wake,
    })
}

/// The daemon's start-up and life (spec 4.2, 4.3), after the session
/// executable's `setsid` under `--detach`: the uid rule and, as root, the
/// checks of `root::preflight`; process hardening;
/// bind the endpoint **before any other side effect** (the losing daemon
/// of a start race touches nothing, 4.2 item 4); then the directory
/// checks, the configuration, the key store (its active backend and
/// warning logged), and the threads. Returns when the daemon stops.
///
/// The integration owner's `crate::run` is meant to call this (see the
/// package report).
pub fn run_daemon(o: crate::DaemonOptions) -> Result<(), crate::DaemonError> {
    crate::hardening::check_uids()?;
    crate::root::preflight(&o)?;
    for s in crate::hardening::harden_process() {
        if let Err(e) = s.result {
            eprintln!(
                "{}: hardening step {} failed: {e}",
                crabitty_brand::SESSION_BINARY_NAME,
                s.what
            );
        }
    }
    let listener =
        crabitty_session_transport::Listener::bind(&o.endpoint).map_err(|e| match e {
            crabitty_session_transport::TransportError::Io(ref io)
                if io.kind() == std::io::ErrorKind::AddrInUse =>
            {
                crate::DaemonError::AlreadyRunning
            }
            crabitty_session_transport::TransportError::Unsafe(p) => {
                crate::DaemonError::UnsafePath(p)
            }
            other => crate::DaemonError::Transport(other),
        })?;
    // ---- everything below is after the bind ----
    if !o.foreground {
        crate::hardening::quiet_standard_streams();
    }
    crate::hardening::check_daemon_dirs(&o.dirs.state)?;
    let mut sources = crabitty_config::Sources::platform_default(o.config.clone());
    sources.overrides = Vec::new();
    let mut startup = crabitty_core::Startup::load_from(sources.clone(), None);
    for d in &startup.diagnostics {
        eprintln!("{}: config: {d}", crabitty_brand::SESSION_BINARY_NAME);
    }
    root_config(&mut startup, &sources)?;
    // The configuration snapshot the sharing list of the start comes from:
    // a reload seen later has a later number.
    let share_seq = crate::sharing::next_seq();
    let key_store: Arc<dyn crabitty_crypto::KeyStore> = Arc::new(open_key_store(&o.dirs.state));
    let mut cfg = actor_config(&startup.config, &o, random_epoch());
    // The identity's key id from the relay state file (the `ServerHello`
    // and the events' `host.id`): a file read, never the key store (a
    // locked keyring would hold the start, 18.3).
    cfg.info.key_id = crate::relay::cached_key_id(&o.dirs.state.join(crate::persist::SESSIOND_DIR));
    let late = Arc::new(std::sync::OnceLock::new());
    let (mut ports, services) = daemon_ports(
        &o.dirs,
        &startup.config,
        &cfg,
        Some(key_store),
        &late,
        &PortOptions {
            sources: Some(sources.clone()),
            ..PortOptions::default()
        },
    )?;
    let server: Arc<dyn ConnServer> = Arc::new({
        let mut s = conn_server(&cfg, &startup.config, ports.plugins.clone());
        s.dial = ports.dial.clone();
        s
    });
    ports.share = share_port(&startup.config, &server);
    let share = ports.share.clone().map(crate::sharing::ShareWatch::new);
    let control_watch = crate::control::ControlWatch::default();
    let watcher = watch_config(
        sources,
        startup.config.clone(),
        ports.events.clone(),
        ports.relay.clone(),
        ports.services.clone(),
        &late,
        &services.phase6,
        share.clone(),
        control_watch.clone(),
    );
    let startup_listen = startup.config.sessiond.listen.clone();
    let startup_config = startup.config.clone();
    let listen_devices = ports.devices.clone();
    let listen_access: Option<crate::listen::AccessSink> = ports.persist.clone().map(|p| {
        let sink: crate::listen::AccessSink = Arc::new(move |r| p.access(r));
        sink
    });
    let listen_alert = auth_failed_alert(ports.events.clone(), "tls");
    let factory = Box::new(crate::panes::ConfigFactory::new(startup));
    let running = start(cfg, ports, factory, Some(listener), Arc::clone(&server))
        .map_err(|e| crate::DaemonError::Failed(e.to_string()))?;
    let _ = late.set(running.handle.clone());
    control_watch.started(&running.handle);
    if let Some(s) = &share {
        s.started(
            &running.handle,
            share_seq,
            startup_config.sharing.accounts.clone(),
        );
    }
    // Phase 6 (supporter-services 6.1): the TLS listener, off unless
    // `[sessiond.listen]` turns it on; its key is the daemon identity's
    // one loader (13.4), loaded on its own thread when first needed.
    let listen = Arc::new(crate::listen::ListenService::start(
        services.phase6.key_loader(),
        crate::listen::ServiceDeps {
            devices: listen_devices,
            sink: Arc::new(crate::listen::ActorSink {
                handle: running.handle.clone(),
                server: Arc::clone(&server),
            }),
            access: listen_access,
            alert: listen_alert,
            log: Arc::new(|l: &str| eprintln!("{}: {l}", crabitty_brand::SESSION_BINARY_NAME)),
        },
        &startup_listen,
    ));
    services.phase6.set_listen(&listen);
    // Phase 6 (supporter-services 8.3): the broker link, off unless
    // `[broker]` and `[services] tunnel` turn it on; its data sockets go to
    // the same connection layer as the listener's (the exporter reaches
    // `ConnInfo.exporter` through `ActorSink`).
    if let Some(b) = &services.phase6.broker {
        b.attach(
            Arc::new(crate::listen::ActorSink {
                handle: running.handle.clone(),
                server: Arc::clone(&server),
            }),
            &startup_config,
        );
    }
    #[cfg(unix)]
    let signals = stop_on_signals(running.handle.clone());
    let reason = running.wait();
    listen.stop();
    // `bye` on a clean stop (15.4); a live upgrade keeps heartbeating
    // from the new daemon.
    services.stop_relay(reason != ShutdownReason::Upgrade);
    drop(watcher);
    #[cfg(unix)]
    if let Some(s) = signals {
        s.close();
    }
    services.shutdown();
    match reason {
        ShutdownReason::KillServer
        | ShutdownReason::Idle
        | ShutdownReason::Signal
        | ShutdownReason::Upgrade => Ok(()),
    }
}

/// As root: the refused features stop the start (the preflight saw the
/// same files; this is the configuration actually used), and plugins are
/// off. Not root: nothing changes.
pub fn root_config(
    startup: &mut crabitty_core::Startup,
    sources: &crabitty_config::Sources,
) -> Result<(), crate::DaemonError> {
    if !crate::root::is_root() {
        return Ok(());
    }
    let no = crate::root::refusals(&startup.config, crate::root::written_plugins(sources));
    if !no.is_empty() {
        return Err(crate::DaemonError::Privilege(crate::root::refused(&no)));
    }
    startup.config = crate::root::effective(std::mem::take(&mut startup.config));
    Ok(())
}

/// `SIGTERM` (the user unit stopping), `SIGHUP` and `SIGINT` stop the
/// daemon as [`ShutdownReason::Signal`] (spec 4.3, 5.10): the actor ends
/// the panes, the writers flush and the sessions stay dormant. Without
/// this the default action killed the daemon before any of that. A second
/// signal while stopping takes the default action, so a stuck stop can
/// still be ended.
#[cfg(unix)]
fn stop_on_signals(h: ActorHandle) -> Option<signal_hook::iterator::Handle> {
    use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};
    let name = crabitty_brand::SESSION_BINARY_NAME;
    let mut signals = match signal_hook::iterator::Signals::new([SIGTERM, SIGHUP, SIGINT]) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{name}: cannot handle signals: {e}");
            return None;
        }
    };
    let handle = signals.handle();
    let spawned = std::thread::Builder::new()
        .name("sessiond-signals".into())
        .spawn(move || {
            let mut stopping = false;
            for sig in signals.forever() {
                if stopping {
                    let _ = signal_hook::low_level::emulate_default_handler(sig);
                }
                stopping = true;
                h.post(ActorMsg::Shutdown(ShutdownReason::Signal));
            }
        });
    if let Err(e) = spawned {
        eprintln!("{name}: cannot handle signals: {e}");
        return None;
    }
    Some(handle)
}

/// The services a daemon runs beside the actor, for stopping them after
/// it.
#[derive(Debug, Default)]
pub struct Services {
    events: Option<Arc<crate::events::Events>>,
    files: Option<Arc<crate::persist::FilePersist>>,
    plugins: Option<Arc<crate::plugins::DaemonPlugins>>,
    relay: Option<Arc<crate::relay::RelayService>>,
    /// Phase 6: the device registry, the identity loader and the listener.
    pub phase6: Phase6Wiring,
}

/// What the Phase 6 daemon services share (supporter-services 13.4, 6.1,
/// 7.7; J2): one loader of the daemon identity for the relay agent, the
/// device registry and the TLS listener, the registry itself, and the
/// listener once it runs (for `DaemonInfo`, invitations and a key switch).
#[derive(Clone, Default)]
pub struct Phase6Wiring {
    /// The device registry (`None` without a key store).
    pub devices: Option<Arc<crate::devices::DeviceService>>,
    /// The daemon identity's one loader.
    pub keys: Option<Arc<dyn crate::devices::DaemonKeys>>,
    /// The listener as the registry sees it (`DaemonInfo`, invitations).
    pub listen_info: crate::listen::LateListen,
    /// The listener service once `run_daemon` started it.
    pub listen: Arc<std::sync::OnceLock<Arc<crate::listen::ListenService>>>,
    /// The broker link (WP-BROKERD): built with the registry, started by
    /// [`crate::broker::BrokerService::attach`] once the actor runs.
    pub broker: Option<Arc<crate::broker::BrokerService>>,
    /// The dialler (WP-DIAL; its `broker.allow_plain_private` is live).
    pub dial: Option<Arc<crate::dial::DialService>>,
    /// The sync agent (WP-SYNCD; `None` without configuration sources).
    pub sync: Option<Arc<crate::sync::SyncService>>,
    /// The managed notification rules (WP-SYNCD).
    pub managed: Option<Arc<crate::managed::ManagedService>>,
    /// The configuration files (for the managed rules' explicit host
    /// scalars at a reload).
    pub sources: Option<crabitty_config::Sources>,
    /// The headless plugin host, for `[plugins]` and `[plugin."<id>"]` at
    /// a reload.
    pub plugins: Option<Arc<crate::plugins::DaemonPlugins>>,
}

impl std::fmt::Debug for Phase6Wiring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Phase6Wiring")
            .field("devices", &self.devices.is_some())
            .field("listen", &self.listen.get().is_some())
            .field("broker", &self.broker.is_some())
            .field("sync", &self.sync.is_some())
            .field("managed", &self.managed.is_some())
            .finish_non_exhaustive()
    }
}

impl Phase6Wiring {
    /// The listener's key loader: the daemon identity (created at first
    /// need, 4.1).
    #[must_use]
    pub fn key_loader(&self) -> crate::listen::KeyLoader {
        let keys = self.keys.clone();
        Arc::new(move || {
            let k = keys
                .as_ref()
                .ok_or("this daemon has no key store for its identity")?
                .current(true)?;
            let k: Arc<dyn crabitty_crypto::KeySigner> = k;
            Ok(k)
        })
    }

    /// Records the running listener (for `DaemonInfo`, invitations and a
    /// daemon key switch).
    pub fn set_listen(&self, l: &Arc<crate::listen::ListenService>) {
        let _ = self.listen.set(Arc::clone(l));
        let info: Arc<dyn crate::devices::ListenInfo> = l.clone();
        let _ = self.listen_info.0.set(info);
    }
}

impl Services {
    /// Stops the relay agent and watchers; `clean` sends `bye` (15.4).
    /// Idempotent: only the first call acts.
    pub fn stop_relay(&self, clean: bool) {
        if let Some(r) = &self.relay {
            r.stop(clean);
        }
    }

    /// Stops the relay threads (without `bye` unless [`Self::stop_relay`]
    /// ran first), the plugin host, the bus (pending deliveries stay
    /// journalled) and the writers (pending layouts written), logging what
    /// the writers could not do.
    pub fn shutdown(&self) {
        self.stop_relay(false);
        if let Some(p) = &self.plugins {
            p.shutdown();
        }
        if let Some(e) = &self.events {
            e.shutdown();
        }
        if let Some(f) = &self.files {
            f.shutdown();
            for e in f.take_errors() {
                eprintln!("{}: persistence: {e}", crabitty_brand::SESSION_BINARY_NAME);
            }
        }
    }
}

/// How long a reload waits for the bus to install the new rules before
/// the actor re-checks the trigger taps.
const RELOAD_SYNC: Duration = Duration::from_secs(2);

/// Hot reload (owner spec 5.4, remote-sessions spec 13.2): watches the
/// configuration files; on every valid change the bus reloads `[notify]`
/// and `[notifications]` (rules with invalid entries keep the previous
/// set; the problems are logged), then the actor takes the configuration
/// ([`ActorMsg::ConfigReloaded`]: its own settings, new panes, the
/// colours of running panes, the trigger taps; [`DAEMON_KEYS`] says what
/// waits for a restart). The relay agent takes `[relay]`
/// (`RelayPort::reconfigure`); the plugin host takes `[plugins]` and
/// `[plugin."<id>"]` (`DaemonPlugins::reconfigure`). Runs on the watcher's
/// thread, so the actor never waits for the bus. A change the daemon
/// cannot use (the files do not parse, or as root a refused setting) keeps
/// everything as it was and is told to the windows that asked
/// ([`ActorMsg::ConfigRefused`]).
/// `None` (logged) when the files cannot be watched.
#[allow(clippy::too_many_arguments)] // the services a reload reaches, one each
pub fn watch_config(
    sources: crabitty_config::Sources,
    current: crabitty_config::Config,
    events: Option<Arc<crate::events::Events>>,
    relay: Option<Arc<dyn RelayPort>>,
    services: Option<Arc<dyn crate::msg::ServicesPort>>,
    late: &Arc<std::sync::OnceLock<ActorHandle>>,
    phase6: &Phase6Wiring,
    share: Option<crate::sharing::ShareWatch>,
    control: crate::control::ControlWatch,
) -> Option<crabitty_config::Watcher> {
    let name = crabitty_brand::SESSION_BINARY_NAME;
    let late = Arc::clone(late);
    let broker = phase6.broker.clone();
    let dial = phase6.dial.clone();
    let listen = Arc::clone(&phase6.listen);
    let sync = phase6.sync.clone();
    let managed = phase6.managed.clone();
    let managed_sources = sources.clone();
    let plugins = phase6.plugins.clone();
    let root = crate::root::is_root();
    let on_event = Box::new(move |ev: crabitty_config::ReloadEvent| match ev {
        crabitty_config::ReloadEvent::Applied { config, .. } => {
            // As root a reload that turns on a refused feature
            // is not applied; otherwise plugins stay off.
            let config = if root {
                let no =
                    crate::root::refusals(&config, crate::root::written_plugins(&managed_sources));
                if !no.is_empty() {
                    for line in no {
                        eprintln!("{name}: config (not reloaded): {line}");
                    }
                    if let Some(h) = late.get() {
                        h.post(ActorMsg::ConfigRefused(CONFIG_REFUSED_AS_ROOT.into()));
                    }
                    return;
                }
                Box::new(crate::root::effective(*config))
            } else {
                config
            };
            if let Some(r) = &relay {
                r.reconfigure(&config.relay);
            }
            // `[broker]` and `[services] tunnel` are live (19): the broker
            // link starts, moves or stops on its own thread.
            if let Some(b) = &broker {
                crate::msg::BrokerPort::reconfigure(b.as_ref(), &config);
            }
            if let Some(d) = &dial {
                d.reconfigure(&config);
            }
            // `[relay] url` and `[services]` (supporter-services 9.5, 19).
            if let Some(s) = &services {
                s.reconfigure(&config);
            }
            // `[sessiond.listen]` is live (supporter-services 6.1): bind,
            // rebind or close.
            if let Some(l) = listen.get() {
                l.reconfigure(&config.sessiond.listen);
            }
            // Managed rules follow the host's own (supporter-services 12).
            let notify = match &managed {
                Some(m) => {
                    m.set_host(
                        &config.notify,
                        crate::managed::host_set_scalars(&managed_sources),
                    );
                    m.effective()
                }
                None => config.notify.clone(),
            };
            if let Some(s) = &sync {
                crate::msg::SyncPort::config_changed(s.as_ref());
            }
            if let Some(e) = &events {
                let outcome = e.reload(&notify, &config.notifications);
                for d in &outcome.diagnostics {
                    eprintln!(
                        "{name}: config: [notify] {}: {}",
                        d.item.as_deref().unwrap_or("-"),
                        d.message
                    );
                }
                if !outcome.applied {
                    eprintln!(
                        "{name}: config: {} invalid [notify] entries: the previous rules stay in use",
                        outcome.rejected
                    );
                }
                let _ = e.sync(RELOAD_SYNC);
            }
            // The sharing list: applied by the actor in one turn, or
            // kept for the daemon's start when there is no actor yet.
            if let Some(s) = &share {
                s.reloaded(&late, config.sharing.accounts.clone());
            }
            // The control settings: posted, or kept for the daemon's start.
            control.reloaded(
                &late,
                crate::control::ControlSettings::from_config(&config.sessiond.control),
            );
            // `[plugins]` and `[plugin."<id>"]` are live: plugins switched
            // on and off, settings handed over; stopping the whole host
            // waits here, not in the actor.
            if let Some(p) = &plugins {
                p.reconfigure(crate::plugins::config_of(&config));
            }
            if let Some(h) = late.get() {
                // The machine's status bar commands apply to the next run.
                h.post(ActorMsg::StatusCommands(
                    config.sessiond.status_command.clone(),
                ));
                h.post(ActorMsg::ConfigReloaded(config));
            }
        }
        crabitty_config::ReloadEvent::Rejected { diagnostics } => {
            for d in &diagnostics {
                eprintln!("{name}: config (not reloaded): {d}");
            }
            if let Some(h) = late.get() {
                h.post(ActorMsg::ConfigRefused(CONFIG_UNREADABLE.into()));
            }
        }
    });
    match crabitty_config::Watcher::spawn(sources, current, on_event) {
        Ok(w) => Some(w),
        Err(e) => {
            eprintln!("{name}: config changes need a restart: {e}");
            None
        }
    }
}

/// The shared socket's service for the daemon (Linux and macOS): the base
/// is `/tmp` (macOS: `/private/tmp`) unless `<ENV_PREFIX>_SHARE_BASE`
/// names another (tests), the owner is this process's uid, names are
/// looked up on this machine. On Windows the shared pipe of this
/// process's account. Elsewhere `None`, and a list in the configuration is
/// said to be ignored.
#[must_use]
pub fn share_port(
    config: &crabitty_config::Config,
    server: &Arc<dyn ConnServer>,
) -> Option<Arc<dyn crate::sharing::SharePort>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let _ = config;
        // Root's sessions are never shared.
        if crate::root::is_root() {
            return None;
        }
        let owner = crate::hardening::current_euid()?;
        Some(Arc::new(crate::sharing::ShareService::new(
            crabitty_session_transport::share::base(),
            owner,
            Arc::clone(server),
            crate::sharing::system_resolver(),
        )))
    }
    // Windows: the shared pipe; never for an elevated window's own daemon,
    // whose sessions are not shared, as root's are not.
    #[cfg(windows)]
    {
        let _ = config;
        let own = crabitty_session_transport::share::own_token().ok()?;
        if own.admin && own.integrity >= crabitty_session_transport::Integrity::High {
            return None;
        }
        Some(Arc::new(crate::sharing::PipeShareService::new(
            own.sid,
            Arc::clone(server),
            crate::sharing::system_resolver(),
        )))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = server;
        if !config.sharing.accounts.is_empty() {
            eprintln!(
                "{}: [sharing] is ignored: sharing sessions with other accounts is not available on this system",
                crabitty_brand::SESSION_BINARY_NAME
            );
        }
        None
    }
}

/// Choices of [`daemon_ports`] tests make.
#[derive(Clone, Default)]
pub struct PortOptions {
    /// The plugin tool for desktop notifications without a client
    /// (`None`: the one beside this executable).
    pub helper: Option<PathBuf>,
    /// The `test` channel kind (`None`: from the environment, spec 14.1).
    pub test_channels: Option<bool>,
    /// Compiles plugin components ahead of time (`None`: the plugin tool
    /// beside this executable, as in the daemon; tests compile in process).
    pub plugin_compiler: Option<Arc<dyn crabitty_plugin_host::seams::Compiler>>,
    /// The plugin tool for plugins (compiler, service sandbox launcher;
    /// `None`: the one beside this executable).
    pub plugin_tool: Option<PathBuf>,
    /// `~` of service plugins (`None`: `HOME`); with it brokered programs
    /// get no agent socket and a runtime directory below it.
    pub plugin_service_home: Option<PathBuf>,
    /// The device identity this daemon holds for its device
    /// (supporter-services 13.2; `None`: from the key store).
    pub device_key: Option<Arc<dyn crabitty_crypto::KeySigner>>,
    /// The configuration files (supporter-services 11.5: the synced user
    /// file and themes; 12: the host's explicit `[notify]` scalars).
    /// `None`: no sync agent.
    pub sources: Option<crabitty_config::Sources>,
    /// The sync agent's network (`None`: the `net-fetch` helper beside
    /// this executable; tests pass in-process exchanges).
    pub sync_exchanges: Option<Arc<dyn crate::relay::exchange::Exchanges>>,
    /// The grant agent's network (`None`: the relay agent's exchanges,
    /// the `net-fetch` helper; tests pass in-process exchanges so the
    /// agent requests and deny-lists against the Go services, 9.6, 4.4).
    pub service_exchanges: Option<Arc<dyn crate::relay::exchange::Exchanges>>,
    /// The device's sync grant (WP-SERVICES' grant agent; `None`: requests
    /// carry no grant, as under the `none` authorizer).
    pub sync_grants: Option<Arc<dyn crate::sync::SyncGrants>>,
    /// The brokered path's bounds (supporter-services 6.3; `None`: the
    /// specification's; tests that connect often through one broker relax
    /// them).
    pub net_limits: Option<crate::listen::NetLimits>,
    /// The plugin host's factory (`None`: the platform's; tests pass a
    /// scripted host to drive grant prompts, 13.3).
    pub plugin_factory: Option<Arc<dyn crabitty_core::plugins::BridgeFactory>>,
    /// The device registry's wall clock (`None`: the system clock; tests
    /// move a manual one past the daemon key rotation window, 7.7).
    pub device_clock: Option<crate::devices::WallClock>,
}

impl std::fmt::Debug for PortOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PortOptions")
            .field("helper", &self.helper)
            .field("test_channels", &self.test_channels)
            .field("plugin_compiler", &self.plugin_compiler.is_some())
            .field("plugin_tool", &self.plugin_tool)
            .field("plugin_service_home", &self.plugin_service_home)
            .field("device_key", &self.device_key.is_some())
            .field("net_limits", &self.net_limits)
            .field("sources", &self.sources)
            .field("sync_exchanges", &self.sync_exchanges.is_some())
            .field("service_exchanges", &self.service_exchanges.is_some())
            .field("sync_grants", &self.sync_grants.is_some())
            .field("plugin_factory", &self.plugin_factory.is_some())
            .field("device_clock", &self.device_clock.is_some())
            .finish()
    }
}

/// Builds the daemon's services after the endpoint is bound (spec 4.2):
/// the layout files and access log with the dormant sessions they hold
/// (5.10, 16.5), the event bus (12 to 14) and the headless plugin host
/// (16), joined to each other and, through `late` (set once the actor
/// runs), to the actor.
pub fn daemon_ports(
    dirs: &crabitty_config::dirs::AppDirs,
    config: &crabitty_config::Config,
    cfg: &ActorConfig,
    key_store: Option<Arc<dyn crabitty_crypto::KeyStore>>,
    late: &Arc<std::sync::OnceLock<ActorHandle>>,
    o: &PortOptions,
) -> Result<(Ports, Services), crate::DaemonError> {
    let name = crabitty_brand::SESSION_BINARY_NAME;
    let sc = &config.sessiond;
    let (files, scan) = crate::persist::FilePersist::open(crate::persist::PersistOptions {
        state_dir: dirs.state.clone(),
        persist_scrollback: sc.persist_scrollback,
        resurrect: sc.resurrect,
        dormant_days: sc.dormant_days,
        key_store: key_store.clone(),
    })
    .map_err(|e| crate::DaemonError::Failed(format!("persistence: {e}")))?;
    for (p, why) in &scan.refused {
        eprintln!("{name}: refused {}: {why}", p.display());
    }
    let files = Arc::new(files);
    let sessiond_dir = dirs.state.join(crate::persist::SESSIOND_DIR);
    let host = crate::events::host_ref(
        &sessiond_dir,
        cfg.info.key_id,
        &cfg.info.host_label,
        &sc.host_tags,
    )
    .map_err(crate::DaemonError::Failed)?;
    let helper = o.helper.clone().or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|e| Some(e.parent()?.join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME)))
            .filter(|p| p.is_file())
    });
    let to_actor: Arc<dyn Fn(crate::msg::EventsMsg) + Send + Sync> = {
        let late = Arc::clone(late);
        Arc::new(move |m| {
            if let Some(h) = late.get() {
                h.post(ActorMsg::Events(m));
            }
        })
    };
    let relay_dir = sessiond_dir.clone();
    let relay_tool = helper.clone();
    let sync_tool = helper.clone();
    // Managed notification rules (supporter-services 12): evaluated after
    // the host's own, so the bus starts with the merged `[notify]`.
    let managed_events = Arc::new(std::sync::OnceLock::<Arc<crate::events::Events>>::new());
    let managed = {
        let ev = Arc::clone(&managed_events);
        let sources = o.sources.clone();
        let start_notifications = config.notifications.clone();
        let persist = files.clone() as Arc<dyn Persist>;
        crate::managed::ManagedService::start(crate::managed::ManagedOptions {
            sessiond_dir: sessiond_dir.clone(),
            key_store: key_store.clone(),
            host: config.notify.clone(),
            host_set: o
                .sources
                .as_ref()
                .map(crate::managed::host_set_scalars)
                .unwrap_or_default(),
            on_change: Some(Arc::new(move |n: &crabitty_config::model::Notify| {
                if let Some(e) = ev.get() {
                    let notifications = sources
                        .as_ref()
                        .and_then(|s| crabitty_config::load(s).ok())
                        .map_or_else(|| start_notifications.clone(), |l| l.config.notifications);
                    let _ = e.reload(n, &notifications);
                }
            })),
            audit: Some(Arc::new(move |a: &crate::managed::ManagedAudit| {
                let hex: String = a.sha256.iter().map(|b| format!("{b:02x}")).collect();
                persist.access(AccessRecord {
                    time_ms: now_ms(),
                    action: AccessAction::ManagedApply,
                    session: None,
                    client_kind: None,
                    role: None,
                    transport: crabitty_session_transport::PeerKind::Local,
                    pid: None,
                    uid: None,
                    bridge_addr: None,
                    detail: Some(if a.removed {
                        format!("removed sha256 {hex}")
                    } else {
                        format!("sha256 {hex}")
                    }),
                    control: None,
                });
            })),
        })
    };
    if let Some(why) = managed.refused() {
        eprintln!("{name}: managed notification rules refused: {why}");
    }
    let mut events_config = config.clone();
    events_config.notify = managed.effective();
    // A root service never starts the desktop-notification program: with
    // no client attached such a notification is dropped.
    let helper = if crate::root::is_root() { None } else { helper };
    let mut events_cfg =
        crate::events::EventsConfig::new(sessiond_dir, host.clone(), &events_config, helper);
    if let Some(t) = o.test_channels {
        events_cfg.test_channels = t;
    }
    let events = match crate::events::Events::start(events_cfg, to_actor) {
        Ok(e) => Some(e),
        Err(e) => {
            eprintln!("{name}: the event bus did not start: {e}");
            None
        }
    };
    if let Some(e) = &events {
        let _ = managed_events.set(Arc::clone(e));
    }
    // The relay agent and watchers (15): never the key store or the
    // network on this thread; a damaged state file leaves the relay off.
    let relay = {
        let mut ro = crate::relay::RelayOptions::new(
            relay_dir,
            key_store.clone(),
            host.clone(),
            config.relay.clone(),
        );
        ro.tool = relay_tool;
        ro.bus = events.clone().map(|e| e as Arc<dyn Bus>);
        ro.to_actor = {
            let late = Arc::clone(late);
            Arc::new(move |m| {
                if let Some(h) = late.get() {
                    h.post(ActorMsg::Relay(m));
                }
            })
        };
        match crate::relay::RelayService::start(ro) {
            Ok(r) => Some(r),
            Err(e) => {
                eprintln!("{name}: the relay agent did not start: {e}");
                None
            }
        }
    };
    let panes_view = Arc::new(DaemonPanes::new(&cfg.info.host_label));
    let plugins = Arc::new(crate::plugins::DaemonPlugins::new(
        crate::plugins::DaemonPluginsOptions {
            factory: if let Some(f) = &o.plugin_factory {
                Arc::clone(f)
            } else {
                let mut f = crabitty_plugin_host::platform::PlatformFactory::daemon(
                    dirs.clone(),
                    &dirs.state,
                )
                .with_run(cfg.info.epoch);
                if let Some(c) = &o.plugin_compiler {
                    f = f.with_compiler(c.clone());
                }
                if let Some(t) = &o.plugin_tool {
                    f = f.with_tool(t.clone());
                }
                match &o.plugin_service_home {
                    Some(home) => Arc::new(crate::plugins::PrivateHomeFactory {
                        inner: f,
                        layout: crabitty_plugin_package::store::Layout::from_dirs(dirs.clone()),
                        home: home.clone(),
                    }),
                    None => Arc::new(f),
                }
            },
            config: crate::plugins::config_of(config),
            panes: panes_view.clone(),
            commands: Arc::new(crabitty_core::events::CommandLog::new()),
            waker: Arc::new(services::PluginWaker(Arc::clone(late))),
            host,
        },
    ));
    // Mobile spec 18.3: a channel open carries its connection's
    // `PeerInfo.admin` to the plugin. The connection registry has the peer
    // from before the hello completed (a channel may open right after it);
    // the actor's table covers connections served elsewhere.
    plugins.set_peer_admin({
        let late = Arc::clone(late);
        Arc::new(move |conn| {
            late.get().is_some_and(|h| {
                h.connections()
                    .get(conn)
                    .map(|c| c.peer().admin)
                    .or_else(|| h.port(conn).map(|i| i.peer.admin))
                    .unwrap_or(false)
            })
        })
    });
    // A served channel's `peers`: the connection's transport kind, from the
    // same places.
    plugins.set_peer_kind({
        let late = Arc::clone(late);
        Arc::new(move |conn| {
            late.get().and_then(|h| {
                h.connections()
                    .get(conn)
                    .map(|c| c.peer().kind)
                    .or_else(|| h.port(conn).map(|i| i.peer.kind))
            })
        })
    });
    if let Some(e) = &events {
        e.set_plugins(plugins.clone());
        e.set_plugin_channels(Arc::new(services::PluginChannels {
            plugins: Arc::clone(&plugins),
            events: Arc::downgrade(e),
            key_store: key_store.clone(),
        }));
    }
    // Phase 6: the device registry (WP-DEVICES), the only owner of
    // `devices.json` (supporter-services 27.4). A refused file is reported
    // here and keeps the TLS listener and the broker link off (4.2).
    // One loader of the daemon identity (13.4, J2): the relay agent's when
    // it runs, so the relay, the registry and the listener use one key and
    // a key switch (7.7) reloads it once.
    let (keys, reload): (
        Arc<dyn crate::devices::DaemonKeys>,
        Arc<dyn Fn() + Send + Sync>,
    ) = match &relay {
        Some(r) => {
            let ids = r.identities();
            (ids.clone(), Arc::new(move || ids.reload()))
        }
        None => {
            let k = Arc::new(crate::devices::StoreKeys::new(key_store.clone()));
            (k.clone(), Arc::new(move || k.reload()))
        }
    };
    let mut phase6 = Phase6Wiring {
        keys: Some(Arc::clone(&keys)),
        plugins: Some(Arc::clone(&plugins)),
        ..Phase6Wiring::default()
    };
    let service_keys = Arc::clone(&keys);
    let devices = {
        let mut d = crate::devices::DeviceOptions::new(
            dirs.state.join(crate::persist::SESSIOND_DIR),
            key_store.clone(),
        );
        d.daemon_keys = keys;
        d.daemon_name = cfg.info.host_label.clone();
        d.app_version = cfg.info.app_version.clone();
        d.device_key = o.device_key.clone();
        d.listen = Some(Arc::new(phase6.listen_info.clone()));
        if let Some(c) = &o.device_clock {
            d.clock = Arc::clone(c);
        }
        d.log = Some(Arc::new(crate::devices::PersistLog(
            files.clone() as Arc<dyn Persist>
        )));
        crate::devices::DeviceService::start(d)
    };
    if let Some(why) = devices.refused() {
        eprintln!(
            "{name}: the device registry was refused ({why}); the network listener and the broker link stay off"
        );
    }
    // The broker link (WP-BROKERD; 8.3 to 8.5): tickets for `Paired`,
    // invitations and `TicketRenew`, the deny list on revocation. Off until
    // `run_daemon` attaches the connection layer, and then while `[broker]`
    // is off.
    let broker = {
        let mut b = crate::broker::BrokerOptions::new(
            phase6.key_loader(),
            Some(Arc::clone(&devices) as Arc<dyn crate::msg::DevicesPort>),
            Some(Arc::clone(&devices) as Arc<dyn crate::broker::RoutingIds>),
            Arc::new(|l: &str| eprintln!("{}: {l}", crabitty_brand::SESSION_BINARY_NAME)),
        );
        b.alert = auth_failed_alert(events.clone(), "broker");
        b.access = {
            let p = files.clone() as Arc<dyn Persist>;
            let sink: crate::listen::AccessSink = Arc::new(move |r| p.access(r));
            Some(sink)
        };
        if let Some(l) = o.net_limits {
            b.limits = l;
        }
        crate::broker::BrokerService::new(b)
    };
    devices.set_broker(Arc::clone(&broker) as Arc<dyn crate::msg::BrokerPort>);
    {
        // After a daemon key switch: the identity is read again, the
        // listener presents the new key and the broker link registers it
        // (7.7).
        let listen = Arc::clone(&phase6.listen);
        let broker = Arc::downgrade(&broker);
        devices.on_daemon_switch(Arc::new(move || {
            reload();
            if let Some(l) = listen.get() {
                l.reload_key();
            }
            if let Some(b) = broker.upgrade() {
                b.daemon_switched();
            }
        }));
    }
    phase6.devices = Some(Arc::clone(&devices));
    // `device.paired` (supporter-services 15): admin clients' pairing
    // dialogs close on it.
    if let Some(bus) = events.clone() {
        devices.on_paired(Arc::new(move |e: &crabitty_pairing::DeviceEntry| {
            let mut data = serde_json::Map::new();
            data.insert("name".into(), e.name.clone().into());
            data.insert(
                "platform".into(),
                format!("{:?}", e.platform).to_lowercase().into(),
            );
            data.insert("role".into(), crate::devices::role_word(e.role).into());
            bus.raise(crate::events::host_event(
                bus.host(),
                crabitty_notify::EventKind::DevicePaired,
                data,
                now_ms(),
            ));
        }));
    }
    // Mobile spec 18.3: the `K_notify` epoch a device is sealed with
    // changed; the watch granted to it is re-sealed with that epoch's key.
    if let Some(r) = relay.clone() {
        devices.on_notify_epoch(Arc::new(move |e: &crabitty_pairing::DeviceEntry| {
            r.reseal_on_epoch(e);
        }));
    }
    // A failed re-seal is tried again after the relay's next successful
    // heartbeat, with the device's entry as the registry gives it then.
    if let Some(r) = relay.as_ref() {
        let d = Arc::downgrade(&devices);
        r.set_device_lookup(Arc::new(move |id: &crabitty_crypto::KeyId| {
            d.upgrade()?.registry().lookup(id).cloned()
        }));
    }
    // `device.revoked` (15): a revocation or an expiry.
    if let Some(bus) = events.clone() {
        devices.on_revoked(Arc::new(
            move |e: &crabitty_pairing::DeviceEntry, cause: crate::devices::RevokeCause| {
                bus.raise(device_revoked_event(bus.host(), e, cause, now_ms()));
            },
        ));
    }
    // The dialler (WP-DIAL): the device identity, `<state>/device`, the
    // access log's `dial` records.
    let dial = {
        let mut d = crate::dial::DialOptions::new(&dirs.state, key_store.clone());
        d.device_key = o.device_key.clone();
        d.allow_plain_private = config.broker.allow_plain_private;
        let log = files.clone() as Arc<dyn Persist>;
        d.log = Some(Arc::new(move |r: crate::dial::DialLogRecord| {
            let detail = r.detail();
            log.access(crate::msg::AccessRecord {
                time_ms: r.time_ms,
                action: crate::msg::AccessAction::Dial,
                session: None,
                client_kind: None,
                role: Some(r.peer.role_ceiling),
                transport: r.peer.kind,
                pid: r.peer.pid,
                uid: r.peer.uid,
                bridge_addr: None,
                detail: Some(detail),
                control: None,
            });
        }));
        crate::dial::DialService::start(d)
    };
    phase6.broker = Some(Arc::clone(&broker));
    // Phase 6: the grant agent and the push channel (WP-SERVICES; spec
    // 9.6, 10.2, 10.3). Grant requests use the relay's exchanges (the
    // `net-fetch` helper under its address policy); without a relay agent
    // grants arrive only by deposit and nothing is pushed.
    let services = {
        let mut so = crate::services::ServicesOptions::new(
            dirs.state.join(crate::persist::SESSIOND_DIR),
            key_store.clone(),
            service_keys,
        );
        so.devices = Some(devices.clone() as Arc<dyn crate::services::DeviceDirectory>);
        so.relay = relay.clone().map(|r| r as Arc<dyn crate::push::RelayLink>);
        so.exchanges = o
            .service_exchanges
            .clone()
            .or_else(|| relay.as_ref().map(|r| r.exchanges()));
        so.persist = Some(files.clone() as Arc<dyn Persist>);
        so.config = crate::services::ConfiguredUrls::of(config);
        if let Some(k) = &o.device_key {
            let k = Arc::clone(k);
            so.device_key = Some(Arc::new(move || Some(Arc::clone(&k))));
        }
        // `service.ending` and `service.grant_failed` (spec 15) on the
        // bus; without one they reach clients as the relay's diagnostics
        // do.
        so.events = Some({
            let late = Arc::clone(late);
            let bus = events.clone();
            Arc::new(move |e: crate::services::ServiceEvent| {
                if let Some(b) = &bus {
                    let mut data = serde_json::Map::new();
                    let kind = match &e {
                        crate::services::ServiceEvent::Ending { service, ends_ms } => {
                            data.insert("service".into(), service.as_str().into());
                            data.insert("ends_ms".into(), (*ends_ms).into());
                            crabitty_notify::EventKind::ServiceEnding
                        }
                        crate::services::ServiceEvent::GrantFailed { service, reason } => {
                            data.insert("service".into(), service.as_str().into());
                            data.insert("reason".into(), reason.clone().into());
                            crabitty_notify::EventKind::ServiceGrantFailed
                        }
                    };
                    b.raise(crate::events::host_event(b.host(), kind, data, now_ms()));
                    return;
                }
                let m = match e {
                    crate::services::ServiceEvent::Ending { service, ends_ms } => format!(
                        "the hosted {} service refused this host; what it granted ends {}",
                        service.as_str(),
                        if ends_ms == 0 {
                            "now".to_owned()
                        } else {
                            format!("on {} (UTC)", crabitty_notify::format_rfc3339(ends_ms))
                        }
                    ),
                    crate::services::ServiceEvent::GrantFailed { service, reason } => {
                        format!("the hosted {} service: {reason}", service.as_str())
                    }
                };
                if let Some(h) = late.get() {
                    h.post(ActorMsg::Relay(crate::msg::RelayMsg::Diagnostic(m)));
                }
            })
        });
        crate::services::ServicesService::start(so)
    };
    {
        let weak = Arc::downgrade(&services);
        crate::msg::DevicesPort::on_revoke(
            &*devices,
            Box::new(move |id| {
                if let Some(s) = weak.upgrade() {
                    s.on_revoke(id);
                }
            }),
        );
    }
    let push = match (&relay, &key_store) {
        (Some(r), Some(ks)) => {
            let weak = Arc::downgrade(&services);
            Some(Arc::new(crate::push::PushService::new(
                crate::push::PushOptions {
                    key_store: Arc::clone(ks),
                    devices: devices.clone() as Arc<dyn crate::services::DeviceDirectory>,
                    relay: r.clone() as Arc<dyn crate::push::RelayLink>,
                    renew: Some(Arc::new(move || {
                        weak.upgrade().is_some_and(|s| s.present_relay_grant())
                    })),
                },
            )))
        }
        _ => None,
    };
    if let (Some(e), Some(p)) = (&events, &push) {
        e.set_push(p.clone() as Arc<dyn crate::msg::PushPort>);
    }
    // The broker link's tunnel grant comes from the grant agent (8.3, 9.6).
    broker.set_services(services.clone() as Arc<dyn crate::msg::ServicesPort>);
    // The sync agent (supporter-services 11): only with configuration
    // sources (a daemon started without them has no synced files). Its
    // stop also cancels a request in flight (the helper is killed), so a
    // round does not outlive the daemon by its 30 s request timeout.
    let sync_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sync = o.sources.clone().map(|sources| {
        let mut so = crate::sync::SyncOptions::new(
            dirs.state.clone(),
            sources,
            config.clone(),
            key_store.clone(),
        );
        so.device_key = o.device_key.clone();
        so.exchanges = o.sync_exchanges.clone().or_else(|| {
            sync_tool.map(|tool| {
                Arc::new(crate::relay::exchange::HelperExchanges {
                    tool,
                    allow_http_private: config.relay.allow_http_private,
                    resolver: Arc::new(crate::relay::exchange::SystemResolver),
                    cancel: Arc::clone(&sync_cancel),
                }) as Arc<dyn crate::relay::exchange::Exchanges>
            })
        });
        // The device's sync grant from the grant agent (9.6, 11.4).
        so.grants = o.sync_grants.clone().or_else(|| {
            Some(Arc::new(ServicesSyncGrants(
                services.clone() as Arc<dyn crate::msg::ServicesPort>
            )) as Arc<dyn crate::sync::SyncGrants>)
        });
        // `sync.conflict` (spec 15) on the bus and in the daemon log;
        // `SyncStatus` counts it.
        let bus = events.clone();
        so.on_conflict = Some(Arc::new(move |logical: &str, copy: &std::path::Path| {
            eprintln!(
                "{}: sync: {logical}: changed here and on another device; this device's version was kept as {}",
                crabitty_brand::SESSION_BINARY_NAME,
                copy.display()
            );
            if let Some(b) = &bus {
                let mut data = serde_json::Map::new();
                data.insert("file".into(), logical.into());
                data.insert("copy".into(), copy.display().to_string().into());
                b.raise(crate::events::host_event(
                    b.host(),
                    crabitty_notify::EventKind::SyncConflict,
                    data,
                    now_ms(),
                ));
            }
        }));
        crate::sync::SyncService::start(so)
    });
    phase6.sync = sync.clone();
    phase6.managed = Some(Arc::clone(&managed));
    phase6.sources = o.sources.clone();
    // Join at pairing (7.5, 11.3; J3): this machine's invitations with
    // `join` carry its sync key's wrap, and a pairing through `PairVia`
    // with `&j=` hands the fetched wrap to the sync agent.
    if let Some(s) = &sync {
        devices.set_join_source(Arc::clone(s) as Arc<dyn crate::devices::JoinSource>);
        let s = Arc::downgrade(s);
        dial.set_join_sink(Arc::new(
            move |j: &[u8; 32], inv: &[u8; 16], wrap: &[u8]| {
                s.upgrade()
                    .ok_or_else(|| "the sync agent stopped".to_owned())?
                    .adopt_join_wrap(j, inv, wrap)
            },
        ));
    }
    phase6.dial = Some(Arc::clone(&dial));
    let ports = Ports {
        bus: events.clone().map(|e| e as Arc<dyn Bus>),
        persist: Some(files.clone() as Arc<dyn Persist>),
        plugins: Some(plugins.clone() as Arc<dyn PluginsPort>),
        relay: relay.clone().map(|r| r as Arc<dyn RelayPort>),
        events: events.clone(),
        files: Some(files.clone()),
        dormant: scan.dormant,
        host: Some(plugins.clone()),
        panes_view: Some(panes_view),
        key_store,
        // Phase 6: each package's port joins here at its integration pass
        // (spec 27.4).
        devices: Some(devices as Arc<dyn crate::msg::DevicesPort>),
        services: Some(services as Arc<dyn crate::msg::ServicesPort>),
        sync: sync.map(|sync| {
            Arc::new(SyncStop {
                sync,
                cancel: sync_cancel,
            }) as Arc<dyn crate::msg::SyncPort>
        }),
        dial: Some(dial as Arc<dyn crate::msg::DialPort>),
        broker: Some(broker as Arc<dyn crate::msg::BrokerPort>),
        push: push.map(|p| p as Arc<dyn crate::msg::PushPort>),
        managed: Some(managed as Arc<dyn crate::msg::ManagedPort>),
        // The shared socket needs the connection layer, which is made from
        // these ports: `run_daemon` adds it after.
        share: None,
    };
    Ok((
        ports,
        Services {
            events,
            files: Some(files),
            plugins: Some(plugins),
            relay,
            phase6,
        },
    ))
}

/// The sync agent as the daemon's port: its stop also cancels the
/// exchanges the daemon gave it (a request in flight ends at once, its
/// helper killed).
struct SyncStop {
    sync: Arc<crate::sync::SyncService>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
}

impl crate::msg::SyncPort for SyncStop {
    fn answer(&self, peer: &PeerInfo, c: ControlMsg) -> ControlMsg {
        self.sync.answer(peer, c)
    }

    fn config_changed(&self) {
        self.sync.config_changed();
    }

    fn stop(&self) {
        self.cancel.store(true, Ordering::Release);
        crate::msg::SyncPort::stop(&*self.sync);
    }
}

/// The sync agent's grants from the grant agent (WP-SERVICES holds the
/// device subject's sync grant; 9.6, 11.4).
struct ServicesSyncGrants(Arc<dyn crate::msg::ServicesPort>);

impl crate::sync::SyncGrants for ServicesSyncGrants {
    fn current(&self) -> Option<crabitty_grant::Grant> {
        self.0.sync_grant()
    }

    fn renew(&self) -> crate::sync::Renewal {
        self.0.renew_sync_grant()
    }
}

/// The connection server of a daemon with these settings: pending
/// connections (4.5), the snapshot history (`session.snapshot_history_rows`)
/// and the plugin host's channels (6.12).
#[must_use]
pub fn conn_server(
    cfg: &ActorConfig,
    c: &crabitty_config::Config,
    plugins: Option<Arc<dyn PluginsPort>>,
) -> crate::conn::StreamServer {
    let mut server = crate::conn::StreamServer::new(
        usize::try_from(cfg.limits.pending_connections).unwrap_or(usize::MAX),
    );
    ConnServer::config_reloaded(&server, c);
    server.channels = plugins.map(|p| {
        let port: crate::conn::ChannelPort = Arc::new(move |m| p.channel(m));
        port
    });
    server
}

/// The key store of spec 18.3 (`KeychainStore` over the headless chain,
/// the plugin tool beside this executable). Its active backend, and the
/// backend's warning if any, are logged at start.
pub fn open_key_store(state: &std::path::Path) -> crabitty_crypto::KeychainStore {
    // As root the store has no Secret Service member (the plugin tool
    // would talk to whichever session bus the environment names); the
    // checked state folder holds root's secrets.
    let tool = std::env::current_exe()
        .ok()
        .and_then(|e| Some(e.parent()?.join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME)))
        .filter(|p| p.is_file() && !crate::root::is_root());
    let chain = crabitty_keychain::HeadlessChain::new(state, tool.as_deref());
    match chain.active() {
        Ok(b) => {
            eprintln!(
                "{}: secrets: {}",
                crabitty_brand::SESSION_BINARY_NAME,
                b.name()
            );
            if let Some(w) = b.warning() {
                eprintln!("{}: warning: {w}", crabitty_brand::SESSION_BINARY_NAME);
            }
        }
        Err(e) => eprintln!(
            "{}: secrets unavailable: {e}",
            crabitty_brand::SESSION_BINARY_NAME
        ),
    }
    crabitty_crypto::KeychainStore::new(crabitty_keychain::headless_chain(state, tool.as_deref()))
}

/// A random daemon epoch (spec 3.4).
#[must_use]
pub fn random_epoch() -> u64 {
    let mut b = [0u8; 8];
    if getrandom::getrandom(&mut b).is_err() {
        // No randomness: still unique per start, which is all resume needs.
        return now_ms() ^ u64::from(std::process::id());
    }
    u64::from_le_bytes(b)
}

/// The actor's settings from the configuration.
#[must_use]
pub fn actor_config(
    c: &crabitty_config::Config,
    o: &crate::DaemonOptions,
    epoch: u64,
) -> ActorConfig {
    let limits = DaemonLimits::from_config(&c.sessiond.limits, c.sessiond.output_ring.as_bytes());
    let label = if c.sessiond.host_label.is_empty() {
        host_name()
    } else {
        c.sessiond.host_label.clone()
    };
    ActorConfig {
        limits,
        policy: sizing::configured_policy(c.sessiond.size_policy),
        exit_when_idle: (!c.sessiond.exit_when_idle.is_zero())
            .then(|| c.sessiond.exit_when_idle.as_std()),
        tick: o.tick,
        folder_check: FOLDER_CHECK,
        rules: LayoutRules::default(),
        on_exit: c.shell.on_exit,
        resurrect: c.sessiond.resurrect,
        tmux: crate::tmux::adopt::TmuxSettings::from_config(
            &c.tmux,
            std::env::var_os("PATH").as_deref(),
        ),
        control: crate::control::ControlSettings::from_config(&c.sessiond.control),
        owner: roster::owner_label(),
        root: crate::root::is_root(),
        status_commands: c.sessiond.status_command.clone(),
        socket: o.endpoint.path.clone(),
        info: DaemonInfo {
            epoch,
            // The build stamp, by which a window tells a daemon an install
            // left running from the program installed since.
            app_version: crabitty_brand::VERSION_TEXT.into(),
            host_label: text::sanitize(&label, 255),
            key_id: None,
            limits: limits.summary(),
        },
    }
}

fn host_name() -> String {
    #[cfg(unix)]
    {
        rustix::system::uname()
            .nodename()
            .to_string_lossy()
            .into_owned()
    }
    // Windows: the system's name for this machine (what PowerShell's
    // folder reports carry), whatever environment the service has; the
    // variable where the system does not say.
    #[cfg(windows)]
    {
        crabitty_pty::winprocess::machine_name()
            .or_else(|| std::env::var("COMPUTERNAME").ok())
            .unwrap_or_default()
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
}

/// `device.auth_failed` (supporter-services 15; mobile spec 18.3) from the
/// access-log failure summary of `path` (`tls`: the listener, `broker`:
/// the broker link's data sockets): one event per summary with failed
/// authentications, never one per attempt (6.3). `None` without a bus.
pub(crate) fn auth_failed_alert(
    bus: Option<Arc<crate::events::Events>>,
    path: &'static str,
) -> Option<crate::listen::AlertSink> {
    let bus = bus?;
    Some(Arc::new(move |f: crate::listen::FailureSummary| {
        if let Some(e) = auth_failed_event(bus.host(), path, f, now_ms()) {
            bus.raise(e);
        }
    }))
}

/// The `device.auth_failed` event of one summary: `count` failed
/// authentications in `window_s`; `None` when the summary has none (it
/// was only rate-limit hits or unpaired closes).
pub(crate) fn auth_failed_event(
    host: &crabitty_notify::HostRef,
    path: &str,
    f: crate::listen::FailureSummary,
    now_ms: u64,
) -> Option<crabitty_notify::Event> {
    if f.auth_failures == 0 {
        return None;
    }
    let mut data = serde_json::Map::new();
    data.insert("path".into(), path.into());
    data.insert("count".into(), f.auth_failures.into());
    data.insert("window_s".into(), f.window.as_secs().into());
    Some(crate::events::host_event(
        host,
        crabitty_notify::EventKind::DeviceAuthFailed,
        data,
        now_ms,
    ))
}

/// The `device.revoked` event of a removed entry (15; mobile spec 18.3:
/// `key_id`, `name`, `by`).
pub(crate) fn device_revoked_event(
    host: &crabitty_notify::HostRef,
    e: &crabitty_pairing::DeviceEntry,
    cause: crate::devices::RevokeCause,
    now_ms: u64,
) -> crabitty_notify::Event {
    let mut data = serde_json::Map::new();
    data.insert("key_id".into(), e.key_id().hex().into());
    data.insert("name".into(), e.name.clone().into());
    data.insert("by".into(), cause.word().into());
    crate::events::host_event(
        host,
        crabitty_notify::EventKind::DeviceRevoked,
        data,
        now_ms,
    )
}

// What a reload of the configuration changes in a running daemon.
#[cfg(test)]
#[path = "reload_tests.rs"]
mod reload_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn test_host() -> crabitty_notify::HostRef {
        crabitty_notify::HostRef {
            id: "3f9c0a1e5b7d2c48".into(),
            label: "prod1".into(),
            tags: Vec::new(),
        }
    }

    /// `device.auth_failed` and `device.revoked` (supporter-services 15)
    /// as the daemon raises them: the kind's schema, and the device name
    /// marked untrusted.
    #[test]
    fn device_events_carry_their_schema_and_untrusted_name() {
        let l = crabitty_notify::EventLimits::default();
        let summary = |auth_failures| crate::listen::FailureSummary {
            auth_failures,
            rate_limited: 4,
            unpaired_closed: 5,
            span: Duration::from_secs(601),
            window: Duration::from_secs(600),
        };
        let e = auth_failed_event(&test_host(), "tls", summary(3), 1_700_000_000_000)
            .expect("failures");
        assert_eq!(e.kind, crabitty_notify::EventKind::DeviceAuthFailed);
        assert_eq!(e.data["path"], "tls");
        assert_eq!(e.data["count"], 3);
        assert_eq!(e.data["window_s"], 600);
        assert_eq!(e.data.len(), 3);
        assert!(e.untrusted.is_empty());
        assert!(crabitty_notify::Event::from_json(&e.to_json(), &l).is_ok());
        // Rate-limit hits alone are no failed authentication.
        assert!(auth_failed_event(&test_host(), "broker", summary(0), 1).is_none());

        let key = crabitty_crypto::Identity::generate().unwrap();
        let entry = crabitty_pairing::DeviceEntry {
            key: key.public(),
            name: "phone\u{1b}[31m".into(),
            platform: crabitty_pairing::Platform::Android,
            role: crabitty_pairing::Role::ReadWrite,
            added_by: "local".into(),
            added_ms: 1,
            expires_ms: None,
            last_seen_ms: None,
            install_id: [0; 16],
            notify_epoch: 1,
            epoch_started_ms: 1,
            epoch_unacked: false,
            push: None,
            next_key: None,
        };
        let e = device_revoked_event(
            &test_host(),
            &entry,
            crate::devices::RevokeCause::Revoked,
            1_700_000_000_000,
        );
        assert_eq!(e.kind, crabitty_notify::EventKind::DeviceRevoked);
        assert_eq!(e.data["key_id"], entry.key_id().hex());
        assert_eq!(e.data["by"], "admin");
        assert_eq!(e.data.len(), 3);
        assert_eq!(e.untrusted, vec!["data.name".to_owned()]);
        let back = crabitty_notify::Event::from_json(&e.to_json(), &l).unwrap();
        assert!(!back.data["name"].as_str().unwrap().contains('\u{1b}'));
    }

    /// Spec 4.2 item 4: a daemon that loses the start race (the endpoint is
    /// held) exits having touched nothing: no state directory, no config,
    /// no key store. Run in a child process, because `run_daemon` applies
    /// the process hardening (umask, dump flag) to its own process.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_endpoint_is_bound_before_any_other_side_effect() {
        const MARK: &str = "SESSIOND_BIND_ORDER_CHILD";
        let name = "actor::tests::the_endpoint_is_bound_before_any_other_side_effect";
        if let Some(root) = std::env::var_os(MARK) {
            let root = PathBuf::from(root);
            let endpoint = crabitty_session_transport::Endpoint {
                path: root.join("ep").join("sessiond.sock"),
            };
            let _held = crabitty_session_transport::Listener::bind(&endpoint).unwrap();
            let state = root.join("state");
            let o = crate::DaemonOptions {
                endpoint,
                dirs: crabitty_config::dirs::AppDirs {
                    data: root.join("data"),
                    state: state.clone(),
                    cache: root.join("cache"),
                    config: root.join("config"),
                    bundled: None,
                    runtime: None,
                },
                config: Some(root.join("config").join("config.toml")),
                foreground: true,
                take_over: false,
                tick: Duration::from_millis(10),
            };
            match run_daemon(o) {
                Err(crate::DaemonError::AlreadyRunning) => {}
                // A container that runs tests as root may refuse in the
                // root checks before the bind, which touches nothing either.
                Err(crate::DaemonError::Privilege(_))
                    if crate::hardening::current_euid() == Some(0) => {}
                other => panic!("{other:?}"),
            }
            assert!(
                !state.exists(),
                "the losing daemon created its state directory"
            );
            let mut left: Vec<String> = std::fs::read_dir(&root)
                .unwrap()
                .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
                .collect();
            left.sort();
            assert_eq!(left, ["ep"]);
            return;
        }
        let mut b = [0u8; 4];
        getrandom::getrandom(&mut b).unwrap();
        let root = PathBuf::from("/tmp").join(format!("sdb-{:08x}", u32::from_le_bytes(b)));
        {
            use std::os::unix::fs::DirBuilderExt as _;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&root)
                .unwrap();
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(MARK, &root)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn the_configuration_sets_the_actor() {
        let mut c = crabitty_config::Config::default();
        c.sessiond.host_label = "box\u{7}".into();
        c.sessiond.exit_when_idle = crabitty_config::units::Duration::from_secs(0);
        c.sessiond.size_policy = crabitty_config::remote::SizePolicy::Largest;
        let o = crate::DaemonOptions {
            endpoint: crabitty_session_transport::Endpoint {
                path: "/run/x/sessiond.sock".into(),
            },
            dirs: crabitty_config::dirs::AppDirs {
                data: "/d".into(),
                state: "/s".into(),
                cache: "/c".into(),
                config: "/f".into(),
                bundled: None,
                runtime: None,
            },
            config: None,
            foreground: true,
            take_over: false,
            tick: Duration::from_millis(250),
        };
        let a = actor_config(&c, &o, 42);
        assert_eq!(a.exit_when_idle, None);
        assert_eq!(a.folder_check, Duration::from_secs(60));
        assert_eq!(a.policy, SizePolicy::Largest);
        assert_eq!(a.info.host_label, "box");
        assert_eq!(a.info.epoch, 42);
        assert_eq!(a.info.limits.sessions, 64);
        assert_eq!(a.socket, PathBuf::from("/run/x/sessiond.sock"));
        c.sessiond.exit_when_idle = crabitty_config::units::Duration::from_secs(60);
        assert_eq!(
            actor_config(&c, &o, 1).exit_when_idle,
            Some(Duration::from_secs(60))
        );
    }
}
