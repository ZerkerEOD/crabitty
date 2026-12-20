//! The GUI's session connector (`docs/specs/remote-sessions.md` 3.1, 7.2,
//! 10.1): connects to the local daemon (its socket, started on demand) or
//! to a remote one over `ssh`, and attaches with `session-client`.
//!
//! [`SessionConnector::attach`] must return at once, but connecting and
//! attaching block (a socket, `ssh` with its prompts, the hello). So the
//! returned link is a [`PendingLink`]: it reports `Connecting` until a
//! thread has attached, buffers the window's area, presence and view for
//! the real link, and then forwards everything to the `AttachedSession`
//! (which reconnects by itself, spec 6.10, 6.11). A failure becomes
//! `Connection(Closed(why))`.
//!
//! SSH prompts (spec 7.2): one askpass endpoint
//! (`session_transport::askpass::AskpassServer`) per attachment serves
//! every `ssh` run of it, reconnects included; its prompts go to the
//! core's broker (`crabitty_core::instance::askpass_ask`), which shows them
//! in a window, and the dialer holds the hello timer while one is open and
//! for [`AFTER_ANSWER`] after. The helper `ssh` runs is the session
//! executable (its helper mode). Without a runtime directory, a helper or
//! on Windows, `ssh` runs in batch mode (keys and known hosts only).

// The pages' executor, a sibling module here and in the Windows shell.
use super::manage;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_core::Waker;
use crabitty_core::instance::AskpassKind;
use crabitty_core::layout::{PaneId, TabId};
use crabitty_core::plugins::ReachKind;
use crabitty_core::session::{
    AttachTarget, CallRefused, ChannelCloseCause, ChannelId, ChannelLink, ChannelUpdate,
    ClientAnswer, ConnectionState, EndAll, IntentId, Presence, Role, SessionConnector, SessionInfo,
    SessionInfoView, SessionLink, SessionSummary, SessionUpdate, StatsSpec, ViewMode,
};
use crabitty_core::session::{OverviewLink, OverviewTarget};
use crabitty_session_client::{
    AttachKind, AttachRequest, BlobCache, ClientError, Connection, Dialer, HelloOptions, Timing,
};
use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::intent::{Intent, IntentOutcome};
use crabitty_session_proto::move_in::{MoveInto, MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::{Area, AttachParams, ClientKind, SessionTarget, Subscription};
use crabitty_session_transport::askpass::{AskKind, AskRequest, AskpassServer, AskpassUi};
use crabitty_session_transport::{
    AskpassEnv, Autostart, Endpoint, SshOptions, SshTarget, Transport, TransportError,
};

/// Most prompts one attachment's askpass endpoint serves.
pub const MAX_PROMPTS: usize = 4096;

/// How long after a prompt closed the hello timer is still held (spec
/// 7.2): `ssh` finishes authenticating and the remote bridge starts.
pub const AFTER_ANSWER: Duration = Duration::from_secs(5);

/// The area a new attachment announces before the window reported its
/// own.
const FIRST_AREA: Area = Area { cols: 80, rows: 24 };

/// How long [`SessionConnector::session_summaries`] waits for each answer
/// of the daemon (the hello keeps its own 5 s): a window that is closing
/// asks, and must not wait the minute an ordinary request may take.
pub const SUMMARY_WAIT: Duration = Duration::from_secs(5);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The session executable next to this executable, else in
/// `<prefix>/lib/<DIR_NAME>/` (spec 3.1).
fn session_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let name = format!(
        "{}{}",
        crabitty_brand::SESSION_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    );
    let dir = exe.parent()?;
    let next = dir.join(&name);
    if next.is_file() {
        return Some(next);
    }
    let lib = dir
        .parent()?
        .join("lib")
        .join(crabitty_brand::DIR_NAME)
        .join(&name);
    lib.is_file().then_some(lib)
}

// ------------------------------------------------------------- askpass

/// Whether one of an endpoint's prompts is open, and when the last closed.
#[derive(Debug, Default)]
struct Prompts {
    open: AtomicUsize,
    closed: Mutex<Option<Instant>>,
}

impl Prompts {
    fn awaiting(&self) -> bool {
        self.open.load(Ordering::SeqCst) > 0
            || lock(&self.closed).is_some_and(|t| t.elapsed() < AFTER_ANSWER)
    }
}

/// `ssh`'s prompts through the core's broker (a window shows them).
struct BrokerUi {
    prompts: Arc<Prompts>,
}

impl AskpassUi for BrokerUi {
    fn ask(&self, r: &AskRequest) -> Option<String> {
        self.prompts.open.fetch_add(1, Ordering::SeqCst);
        let kind = match r.kind {
            // A host-key question is answered by typing yes, no or the
            // fingerprint: shown, never auto-accepted (ADR 0105).
            AskKind::Text => AskpassKind::Text {
                secret: !r.is_host_key(),
            },
            AskKind::Confirm => AskpassKind::Confirm,
            AskKind::Notice => AskpassKind::Notice,
        };
        let answer = crabitty_core::instance::askpass_ask(&r.text, kind);
        *lock(&self.prompts.closed) = Some(Instant::now());
        self.prompts.open.fetch_sub(1, Ordering::SeqCst);
        answer
    }
}

/// Dials the local daemon (spec 7.1), starting it when `autostart`.
struct LocalDialer {
    endpoint: Endpoint,
    autostart: Option<PathBuf>,
}

impl Dialer for LocalDialer {
    fn dial(&self) -> Result<Box<dyn Transport>, TransportError> {
        let start = match &self.autostart {
            Some(b) => Autostart::Spawn {
                session_binary: b.clone(),
            },
            None => Autostart::Never,
        };
        crabitty_session_transport::connect_local(&self.endpoint, start)
    }
}

/// Dials a remote daemon over `ssh` (spec 7.2), for the first connect and
/// every reconnect; holds the askpass endpoint.
struct SshDialer {
    target: SshTarget,
    options: SshOptions,
    prompts: Option<Arc<Prompts>>,
}

impl Dialer for SshDialer {
    fn dial(&self) -> Result<Box<dyn Transport>, TransportError> {
        crabitty_session_transport::connect_ssh_with(&self.target, &self.options)
    }
    fn alias(&self) -> Option<String> {
        Some(self.target.alias.clone())
    }
    fn awaiting_user(&self) -> bool {
        self.prompts.as_ref().is_some_and(|p| p.awaiting())
    }
}

// ----------------------------------------------------------- connector

/// One attachment the connecting thread carries out.
struct Open {
    target: AttachTarget,
    role: Role,
    view: ViewMode,
}

/// The environment a window sends the local service for the panes it asks
/// for: this process's own, or what a test gives.
type WindowEnv = Arc<Vec<(std::ffi::OsString, std::ffi::OsString)>>;

/// The GUI's [`SessionConnector`].
pub struct Connector {
    /// The configuration (engine policies for the mirrors, `[session]`):
    /// given, or loaded on first use from `launch`, off the UI thread
    /// (nothing of it before the first frame), then replaced by every
    /// reload ([`SessionConnector::configure`]). Each attach and each dial
    /// reads the one in force then.
    config: Arc<RwLock<Option<Arc<Config>>>>,
    /// Where the configuration comes from (`--config`, `-o`).
    launch: Option<crabitty_core::LaunchOptions>,
    /// One blob cache per process (spec 6.7).
    blobs: Arc<BlobCache>,
    /// The local daemon's endpoint (`None`: from the environment).
    endpoint: Option<Endpoint>,
    /// The session executable: the local daemon's autostart and `ssh`'s
    /// askpass helper.
    session_binary: Option<PathBuf>,
    /// Where other accounts' shared sockets are and how account names are
    /// looked up (`None`: the system's, `share::base()` and `/etc/passwd`;
    /// tests give their own).
    share: Option<Arc<Share>>,
    /// The connections that carry channels to a host, one per host.
    hosts: Arc<HostConns>,
    /// How `ssh` runs (tests give a stand-in program).
    ssh: SshOptions,
    /// The overview's connections, one per daemon, shared by its links.
    overviews: Arc<Mutex<Overviews>>,
    /// The environment sent to the local service (`None`: this process's
    /// own, read when a connection is made; tests give their own).
    env: Option<WindowEnv>,
    /// Where `ssh`'s askpass endpoints are made and the helper `ssh` runs
    /// (`None`: the runtime directory and the session executable; tests
    /// give their own).
    askpass_at: Option<Arc<(PathBuf, PathBuf)>>,
}

/// Other accounts' sockets and names as a test gives them.
struct Share {
    base: PathBuf,
    lookup: crabitty_config::sharing::Lookup,
    reach: Option<crabitty_session_client::guest::Reach>,
}

impl std::fmt::Debug for Connector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connector")
            .field("endpoint", &self.endpoint)
            .field("session_binary", &self.session_binary)
            .finish_non_exhaustive()
    }
}

/// Where every connection of this process reports `transport.lost` and
/// `transport.restored` (remote-sessions spec 12.2, 12.3: the client raises
/// them and evaluates them with its own `[notify]` rules): the GUI's local
/// event bus, set by the executable at start ([`set_transport_events`]).
static TRANSPORT_EVENTS: Mutex<Option<Arc<dyn crabitty_session_client::TransportEvents>>> =
    Mutex::new(None);

/// Sets (or with `None` clears) the process's transport event sink, used
/// by connections made afterwards.
pub fn set_transport_events(e: Option<Arc<dyn crabitty_session_client::TransportEvents>>) {
    *TRANSPORT_EVENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = e;
}

/// What a connection is for, which decides what its hello offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Purpose {
    /// A session window of the account's own sessions (local, over SSH,
    /// paired): it shows the programs that control its session.
    Window,
    /// Another account's session: never offers the control calls
    /// (session-sharing; session-control 4.1).
    Guest,
    /// Lists, pages, the hand-over's first look: no window to show them.
    Other,
}

fn transport_events() -> Option<Arc<dyn crabitty_session_client::TransportEvents>> {
    TRANSPORT_EVENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Installs a [`Connector`] as the core's session connector; its
/// configuration is loaded as `launch` loads it, on first use.
pub fn install(launch: &crabitty_core::LaunchOptions) {
    // The program file as it is at start: a window tells an install that
    // replaced it later (macOS and Windows compare with this note).
    crabitty_core::session::program_file::note_start();
    crabitty_core::instance::set_session_connector(Some(Arc::new(Connector::lazy(launch))));
}

impl Connector {
    /// A connector with the GUI's configuration.
    pub fn new(config: &Config) -> Self {
        Self {
            config: Arc::new(RwLock::new(Some(Arc::new(config.clone())))),
            launch: None,
            blobs: BlobCache::shared(),
            endpoint: None,
            session_binary: session_binary(),
            share: None,
            hosts: Arc::default(),
            ssh: SshOptions::default(),
            overviews: Arc::default(),
            env: None,
            askpass_at: None,
        }
    }

    /// A connector whose configuration loads on first use as `launch`
    /// loads it.
    pub fn lazy(launch: &crabitty_core::LaunchOptions) -> Self {
        Self {
            config: Arc::new(RwLock::new(None)),
            launch: Some(crabitty_core::LaunchOptions {
                config: launch.config.clone(),
                overrides: launch.overrides.clone(),
                ..crabitty_core::LaunchOptions::default()
            }),
            blobs: BlobCache::shared(),
            endpoint: None,
            session_binary: session_binary(),
            share: None,
            hosts: Arc::default(),
            ssh: SshOptions::default(),
            overviews: Arc::default(),
            env: None,
            askpass_at: None,
        }
    }

    /// The same connector for another thread (one configuration, blob
    /// cache and set of host connections).
    fn twin(&self) -> Connector {
        Connector {
            config: self.config.clone(),
            launch: self.launch.clone(),
            blobs: self.blobs.clone(),
            endpoint: self.endpoint.clone(),
            session_binary: self.session_binary.clone(),
            share: self.share.clone(),
            hosts: self.hosts.clone(),
            ssh: self.ssh.clone(),
            overviews: self.overviews.clone(),
            env: self.env.clone(),
            askpass_at: self.askpass_at.clone(),
        }
    }

    /// The configuration in force now: the last reload's, else loaded
    /// once as `launch` loads it.
    fn config(&self) -> Arc<Config> {
        if let Some(c) = self
            .config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return c;
        }
        let loaded = Arc::new(match &self.launch {
            Some(l) => crabitty_core::Startup::load(l).config,
            None => Config::default(),
        });
        // A reload that came meanwhile wins.
        self.config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert(loaded)
            .clone()
    }

    /// How a connection made now waits and pings: `session.lost_after` of
    /// the configuration in force ([`timing_of`]).
    fn timing(&self) -> Timing {
        timing_of(&self.config())
    }

    /// The local daemon at `endpoint`, never started by the connector
    /// (tests against a `TestDaemon`).
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: Endpoint) -> Self {
        self.endpoint = Some(endpoint);
        self.session_binary = None;
        self
    }

    /// The environment the window sends the local service instead of this
    /// process's own (tests).
    #[doc(hidden)]
    #[must_use]
    pub fn with_window_env(mut self, vars: Vec<(std::ffi::OsString, std::ffi::OsString)>) -> Self {
        self.env = Some(Arc::new(vars));
        self
    }

    /// Sends the window's environment on a new connection to the local
    /// service, once, right after the hello, when the service has the
    /// feature (`ClientEnv`): the panes this connection asks for get it,
    /// as an ordinary window's shells get the window's. What the service
    /// never takes is left out (`window_env`), and so is the name of an
    /// ordinary window (`<P>_WINDOW`), which a pane of a session never
    /// carries. A refusal (a service that runs as root, a list over a
    /// limit) is not an error: the panes then get the service's own
    /// environment.
    fn send_env(&self, conn: &mut Connection) {
        use crabitty_session_client::window_session::window_env;
        if conn.server().features & crabitty_session_proto::features::CLIENT_ENV == 0 {
            return;
        }
        let window = crabitty_core::env::window_variable();
        let own = |vars: Vec<(std::ffi::OsString, std::ffi::OsString)>| {
            window_env(
                vars.into_iter()
                    .filter(|(k, _)| k.as_os_str() != window.as_str()),
            )
        };
        let vars = match &self.env {
            Some(e) => own(e.as_ref().clone()),
            None => own(std::env::vars_os().collect()),
        };
        if let Some(vars) = vars {
            let _ = conn.send_window_env(vars);
        }
    }

    /// `ssh` is `program` instead of the system's (tests: a stand-in that
    /// fails as `ssh` would, so no test reaches a real host).
    #[doc(hidden)]
    #[must_use]
    pub fn with_ssh_program(mut self, program: PathBuf) -> Self {
        self.ssh.program = Some(program);
        self
    }

    /// `ssh`'s askpass endpoints are made in the private folder `runtime`
    /// and name `helper` as the program `ssh` runs (tests: the questions
    /// of an ordinary connection are possible without the process's
    /// runtime directory or a built session executable).
    #[doc(hidden)]
    #[must_use]
    pub fn with_askpass_at(mut self, runtime: PathBuf, helper: PathBuf) -> Self {
        self.askpass_at = Some(Arc::new((runtime, helper)));
        self
    }

    /// Other accounts' shared sockets under `base`, their names looked up
    /// with `lookup`, reached through `reach` when given (tests).
    #[must_use]
    pub fn with_share(
        mut self,
        base: PathBuf,
        lookup: crabitty_config::sharing::Lookup,
        reach: Option<crabitty_session_client::guest::Reach>,
    ) -> Self {
        self.share = Some(Arc::new(Share {
            base,
            lookup,
            reach,
        }));
        self
    }

    /// A connection to the sessions the account `owner` (a name, or `#N`)
    /// shares with this one: the path every client of another account's
    /// sessions takes (`session_client::guest`: the name's form, the
    /// account's uid, the owner's folder, the server's uid; never a
    /// daemon started). Its attachments reconnect through the same checks.
    /// Every failure before a hello is one sentence.
    fn guest_connection(&self, owner: &str) -> Result<Connection, String> {
        use crabitty_session_client::guest;
        if let Some(m) = root_refusal(crabitty_config::sharing::own_euid(), owner) {
            return Err(m);
        }
        let dialer = match &self.share {
            Some(s) => {
                let d = guest::GuestDialer::new(owner, s.base.clone(), &s.lookup)?;
                match &s.reach {
                    Some(r) => d.with_reach(r.clone()),
                    None => d,
                }
            }
            None => guest::GuestDialer::new(
                owner,
                crabitty_session_transport::share::base(),
                &crabitty_config::sharing::Lookup::system(),
            )?,
        };
        let conn = guest::connect(Arc::new(dialer), self.hello(Purpose::Guest), self.timing())?;
        Ok(self.prepared(conn))
    }

    /// The local daemon's endpoint (the hand-over endpoint lies next to
    /// it).
    pub(crate) fn local_endpoint(&self) -> Result<Endpoint, String> {
        if let Some(e) = &self.endpoint {
            return Ok(e.clone());
        }
        let dirs = crabitty_config::dirs::AppDirs::from_env()
            .ok_or("no home directory to find the session daemon in")?;
        Endpoint::from_env_or(&dirs).map_err(|e| e.to_string())
    }

    /// The dialer for a host (`None`: the local daemon; `start`: start it
    /// when it does not run).
    fn dialer(&self, alias: Option<&str>, start: bool) -> Result<Arc<dyn Dialer>, String> {
        let Some(alias) = alias else {
            return Ok(Arc::new(LocalDialer {
                endpoint: self.local_endpoint()?,
                autostart: if start {
                    self.session_binary.clone()
                } else {
                    None
                },
            }));
        };
        self.ssh_dialer(alias, false)
    }

    /// The dialer for the host with this SSH alias. `quiet`: a connection
    /// that never asks the person anything ([`quiet_target`]): no askpass
    /// endpoint, so batch mode on every system, and a connect timeout.
    fn ssh_dialer(&self, alias: &str, quiet: bool) -> Result<Arc<dyn Dialer>, String> {
        crabitty_session_transport::validate_alias(alias)
            .map_err(|e| format!("not an SSH alias: {e:?}"))?;
        let remote_command = self
            .config()
            .session
            .host
            .get(alias)
            .and_then(|h| h.remote_command.clone());
        if quiet {
            return Ok(Arc::new(SshDialer {
                target: quiet_target(alias, remote_command),
                options: self.ssh.clone(),
                prompts: None,
            }));
        }
        let (askpass, tool, prompts) = match self.askpass() {
            Some((env, tool, p)) => (Some(env), tool, Some(p)),
            None => (None, PathBuf::new(), None),
        };
        Ok(Arc::new(SshDialer {
            target: SshTarget {
                alias: alias.to_owned(),
                remote_command,
                askpass,
                tool,
                extra: Vec::new(),
                connect_timeout: None,
            },
            options: self.ssh.clone(),
            prompts,
        }))
    }

    /// An askpass endpoint for one attachment: under the runtime
    /// directory, the session executable as the helper. `None` (no runtime
    /// directory or helper, Windows): `ssh` runs in batch mode.
    #[allow(clippy::type_complexity)]
    fn askpass(&self) -> Option<(Arc<dyn AskpassEnv>, PathBuf, Arc<Prompts>)> {
        let (runtime, tool) = match &self.askpass_at {
            Some(at) => (at.0.clone(), at.1.clone()),
            None => (
                crabitty_config::dirs::AppDirs::from_env()?.runtime?,
                self.session_binary.clone().or_else(session_binary)?,
            ),
        };
        let prompts = Arc::new(Prompts::default());
        let server = AskpassServer::start_with_limit(
            &runtime,
            "ssh",
            Arc::new(BrokerUi {
                prompts: prompts.clone(),
            }),
            MAX_PROMPTS,
        )
        .ok()?;
        Some((Arc::new(server), tool, prompts))
    }

    /// The hello of a connection for `purpose` ([`hello_for`]).
    fn hello(&self, purpose: Purpose) -> HelloOptions {
        hello_for(purpose)
    }

    /// A control connection to a host's daemon for the Phase 6 pages
    /// (`docs/specs/supporter-services.md` 15; `None`: the local daemon,
    /// started when it does not run; an SSH alias otherwise). Blocks: call
    /// it on a worker thread.
    pub fn admin_connection(&self, alias: Option<&str>) -> Result<Connection, String> {
        self.connection(alias, alias.is_none())
    }

    /// A dialer for a paired daemon reached through the local daemon
    /// (`Dial`, supporter-services spec 6.5), never starting it.
    pub fn paired_dialer(
        &self,
        target: crabitty_session_proto::msg::DialTarget,
    ) -> Result<Arc<dyn Dialer>, String> {
        Ok(Arc::new(crabitty_session_client::DialDialer {
            local: self.local_endpoint()?,
            target,
        }))
    }

    /// The local daemon's known daemons (`KnownDaemons`, never starting
    /// it) joined with their pins from its file.
    fn known(&self) -> Result<Vec<manage::Paired>, String> {
        let mut c = self.connection(None, false)?;
        let infos = c.known_daemons().map_err(|e| e.to_string())?;
        let pins = manage::known_daemons_path()
            .map(|p| manage::read_known_pins(&p))
            .transpose()?
            .unwrap_or_default();
        Ok(manage::join_paired(infos, &pins))
    }

    /// The dial target of the paired daemon `daemon` names (its key id in
    /// 32 hex digits, else its name, which must be unique) by `via`
    /// (`None`: direct when it has an endpoint, else hosted), as `attach
    /// -D` resolves it. A daemon whose key changed is refused here, with
    /// both fingerprints (7.7).
    fn paired_target(
        &self,
        daemon: &str,
        via: Option<crabitty_core::launch::PairedVia>,
    ) -> Result<(crabitty_session_proto::msg::DialTarget, String), String> {
        resolve_paired(&self.known()?, daemon, via)
    }

    fn connection(&self, alias: Option<&str>, start: bool) -> Result<Connection, String> {
        self.connection_with(self.dialer(alias, start)?)
    }

    /// A connection to a host's daemon with `timing` that never starts the
    /// local daemon: `None` when the local daemon does not run (it has no
    /// sessions; over SSH the host's own bridge decides, as for a list).
    fn running_connection(
        &self,
        alias: Option<&str>,
        timing: Timing,
    ) -> Result<Option<Connection>, String> {
        let dialer = self.dialer(alias, false)?;
        match Connection::dial(dialer, self.hello(Purpose::Other), timing) {
            Ok(c) => Ok(Some(self.prepared(c))),
            Err(ClientError::Transport(TransportError::NotRunning)) if alias.is_none() => Ok(None),
            Err(e) => Err(text(&e)),
        }
    }

    fn connection_with(&self, dialer: Arc<dyn Dialer>) -> Result<Connection, String> {
        self.dial(dialer, Purpose::Other)
    }

    /// A connection for a session window of the account's own sessions.
    fn window_connection(&self, dialer: Arc<dyn Dialer>) -> Result<Connection, String> {
        self.dial(dialer, Purpose::Window)
    }

    fn dial(&self, dialer: Arc<dyn Dialer>, purpose: Purpose) -> Result<Connection, String> {
        let conn =
            Connection::dial(dialer, self.hello(purpose), self.timing()).map_err(|e| text(&e))?;
        Ok(self.prepared(conn))
    }

    /// A new connection with this process's engine policies (a guest's
    /// keep their clipboard refused), blob cache and transport events.
    fn prepared(&self, mut conn: Connection) -> Connection {
        let size = crabitty_vt_core::Size::new(80, 24);
        conn.set_engine_config(crabitty_core::apply::engine_config(&self.config(), size));
        conn.set_blob_cache(self.blobs.clone());
        if let Some(e) = transport_events() {
            conn.set_transport_events(e);
        }
        conn
    }

    /// Connects and attaches (on the pending link's thread).
    fn connect(
        &self,
        o: &Open,
        area: Option<(u16, u16, (u16, u16))>,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn SessionLink>, String> {
        let local = matches!(o.target, AttachTarget::Local { .. });
        let (mut conn, session, new, launch) = match &o.target {
            AttachTarget::Local {
                session,
                new,
                launch,
            } => (
                self.window_connection(self.dialer(None, true)?)?,
                session.clone(),
                *new,
                launch.clone(),
            ),
            AttachTarget::Ssh {
                alias,
                session,
                new,
                launch,
            } => (
                self.window_connection(self.dialer(Some(alias), true)?)?,
                session.clone(),
                *new,
                launch.clone(),
            ),
            // Through the local daemon's `Dial` (supporter-services 6.5);
            // the local daemon is not started for it.
            AttachTarget::Paired {
                target,
                session,
                new,
                launch,
                ..
            } => (
                self.window_connection(self.paired_dialer(target.clone())?)?,
                session.clone(),
                *new,
                launch.clone(),
            ),
            AttachTarget::PairedByName {
                daemon,
                via,
                session,
                new,
                launch,
            } => {
                let (target, _) = self.paired_target(daemon, *via)?;
                (
                    self.window_connection(self.paired_dialer(target)?)?,
                    session.clone(),
                    *new,
                    launch.clone(),
                )
            }
            AttachTarget::Tmux { alias, session } => {
                return self.tmux(alias.as_deref(), session.as_deref());
            }
            // Another account's session: an existing one, never new.
            AttachTarget::Guest { owner, session } => {
                (self.guest_connection(owner)?, session.clone(), false, None)
            }
        };
        // The window's environment goes with every connection of a window
        // to this computer's service.
        if local {
            self.send_env(&mut conn);
        }
        // A new session's name ending in `-` is a stem to number (spec
        // 10.2).
        let stem = session
            .as_deref()
            .filter(|s| new && s.len() > 1 && s.ends_with('-'))
            .map(|s| s[..s.len() - 1].to_owned());
        let (cols, rows, cell_px) = area.unwrap_or((FIRST_AREA.cols, FIRST_AREA.rows, (0, 0)));
        let free_names = conn.server().features & crabitty_session_proto::features::CLIENT_ENV != 0;
        let kind = match (&stem, new) {
            // The local service picks the free name itself, so that two
            // windows opened at once never ask for the same one: the
            // session is made (`NewSessionLayout` with `free_name`), then
            // attached by its id, and ended again when that attach fails.
            (Some(stem), true) if local && free_names => {
                let launch = launch.unwrap_or_default();
                let layout =
                    crabitty_core::session::one_pane_layout(cols, rows, launch.profile.clone());
                let argv = launch.argv.clone();
                let built = conn
                    .new_session_layout(layout, Some(format!("{stem}-1")), true, vec![launch])
                    .map_err(|e| text(&e))?;
                let started = started_of(&built.panes, &[argv]);
                return self.attach_made(
                    conn,
                    built.session,
                    started,
                    (o.role, o.view),
                    (cols, rows, cell_px),
                    waker,
                    true,
                );
            }
            // Another host, or an older service: the first counter its
            // list does not have.
            (Some(stem), true) => {
                let taken: Vec<String> = conn
                    .list(true)
                    .map_err(|e| text(&e))?
                    .into_iter()
                    .map(|s| s.name)
                    .collect();
                AttachKind::New {
                    name: (1..=999)
                        .map(|i| format!("{stem}-{i}"))
                        .find(|n| !taken.contains(n)),
                    launch: launch.unwrap_or_default(),
                    size: Some(Area { cols, rows }),
                }
            }
            (_, true) => AttachKind::New {
                name: session.clone(),
                launch: launch.unwrap_or_default(),
                size: Some(Area { cols, rows }),
            },
            // `$ID` is the session with that id, a saved one too (a
            // restored window's own session is reached by its id alone).
            (_, false) => AttachKind::Existing(match session.as_deref() {
                None => SessionTarget::MostRecent,
                Some(s) => match crabitty_core::launch::SessionSel::parse(s) {
                    Some(crabitty_core::launch::SessionSel::Id(id)) => {
                        SessionTarget::Id(SessionId(id))
                    }
                    _ => SessionTarget::Name(s.to_owned()),
                },
            }),
        };
        self.attach_on(
            conn,
            kind,
            (o.role, o.view),
            (cols, rows, cell_px),
            waker,
            local,
        )
    }

    /// Attaches on `conn` as `kind` says, with the window's area. `local`:
    /// the connection is to this account's own daemon on this machine.
    fn attach_on(
        &self,
        conn: Connection,
        kind: AttachKind,
        (role, view): (Role, ViewMode),
        area: (u16, u16, (u16, u16)),
        waker: Arc<dyn Waker>,
        local: bool,
    ) -> Result<Box<dyn SessionLink>, String> {
        let session = self.attach_session(conn, kind, (role, view), area, waker, local)?;
        Ok(Box::new(session))
    }

    /// Attaches on `conn` to the session `made` that this connector has
    /// just made for the window. When the attach fails, the session is
    /// ended again (on a new connection: the one that made it went with
    /// the attach), so that no session is left in the service without the
    /// window it was made for. `started`: the command lines its panes were
    /// started with, for a layout saved from the window.
    #[allow(clippy::too_many_arguments)]
    fn attach_made(
        &self,
        conn: Connection,
        made: SessionId,
        started: Vec<(crabitty_session_proto::ids::PaneId, Vec<String>)>,
        (role, view): (Role, ViewMode),
        area: (u16, u16, (u16, u16)),
        waker: Arc<dyn Waker>,
        local: bool,
    ) -> Result<Box<dyn SessionLink>, String> {
        let session = attach_or_end(
            made,
            || {
                self.attach_session(
                    conn,
                    AttachKind::Existing(SessionTarget::Id(made)),
                    (role, view),
                    area,
                    waker,
                    local,
                )
            },
            |id| self.end_made(id),
        )?;
        session.set_started(started);
        Ok(Box::new(session))
    }

    /// Ends the session `id` this connector made for a window that could
    /// not attach to it. Best effort: a service that is gone ended it
    /// already.
    fn end_made(&self, id: SessionId) {
        if let Ok(mut c) = self.connection(None, false) {
            let _ = c.control(crabitty_session_proto::msg::ControlMsg::KillSession {
                target: SessionTarget::Id(id),
            });
        }
    }

    /// Attaches on `conn` as `kind` says, with the window's area. On a
    /// connection to this account's own daemon on this machine (`local`)
    /// the link asks to be told whether the daemon could read the config
    /// file (`watch_config`; a daemon without the feature is asked
    /// nothing).
    fn attach_session(
        &self,
        conn: Connection,
        kind: AttachKind,
        (role, view): (Role, ViewMode),
        (cols, rows, cell_px): (u16, u16, (u16, u16)),
        waker: Arc<dyn Waker>,
        local: bool,
    ) -> Result<crabitty_session_client::AttachedSession, String> {
        let params = AttachParams {
            role,
            view,
            area: Area { cols, rows },
            cell_px,
            subscribe: match self.config().session.subscribe {
                crabitty_config::remote::Subscribe::All => Subscription::All,
                crabitty_config::remote::Subscribe::Visible => Subscription::Visible,
            },
            presence: crabitty_session_proto::msg::Presence {
                focused: true,
                ..Default::default()
            },
            // Replaced by a random token (spec 3.4).
            resume_token: [0; 16],
            resume: None,
        };
        let session = conn
            .attach(
                AttachRequest {
                    kind,
                    params,
                    detach_others: false,
                },
                waker,
            )
            .map_err(|e| text(&e))?;
        if local {
            session.watch_config();
        }
        Ok(session)
    }

    /// Makes a session of the local service from a whole layout and
    /// attaches to it (on the pending link's thread): the window's
    /// environment first, then `NewSessionLayout` (`NewSessionLayout2`
    /// with what the panes show first, for a restored window), then
    /// `Attach` by the session's id; the session is ended again when that
    /// attach fails. A service without the feature is too old for it; one
    /// that cannot show a restored window's kept text is not asked for
    /// such a window, which stays an ordinary window.
    fn connect_layout(
        &self,
        l: &crabitty_core::session::LayoutSession,
        area: Option<(u16, u16, (u16, u16))>,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn SessionLink>, String> {
        use crabitty_session_client::window_session::Prelude;
        let mut conn = self.window_connection(self.dialer(None, true)?)?;
        self.send_env(&mut conn);
        let prelude = if l.kept_text {
            Prelude::KeptText(l.preludes.clone())
        } else if l.preludes.iter().any(|p| !p.is_empty()) {
            Prelude::Lines(l.preludes.clone())
        } else {
            Prelude::None
        };
        // The panes that are connections go right before the layout, to a
        // service that offers the bit (`send_call` sends nothing to one
        // without it, which runs the launches as they are).
        if !l.remotes.is_empty() {
            let _ = conn.send_call(crabitty_session_proto::msg::ControlMsg::LayoutRemotes {
                remotes: l.remotes.clone(),
            });
        }
        let built = conn
            .new_session_layout_with(
                l.layout.clone(),
                l.name.clone(),
                l.free_name,
                l.launches.clone(),
                prelude,
            )
            .map_err(|e| text(&e))?;
        let argv: Vec<Option<Vec<String>>> = l.launches.iter().map(|x| x.argv.clone()).collect();
        let started = started_of(&built.panes, &argv);
        let area = area.unwrap_or((FIRST_AREA.cols, FIRST_AREA.rows, (0, 0)));
        self.attach_made(
            conn,
            built.session,
            started,
            (Role::ReadWrite, ViewMode::Follow),
            area,
            waker,
            true,
        )
    }

    /// A tmux server through control mode (spec 11.1; WP-TMUXI).
    fn tmux(
        &self,
        alias: Option<&str>,
        session: Option<&str>,
    ) -> Result<Box<dyn SessionLink>, String> {
        let Some(alias) = alias else {
            // No direct local transport (spec 11.1, 11.3): the session
            // daemon adopts a local tmux server.
            return Err(format!(
                "tmux on this host is attached through the session daemon: run `{0} tmux adopt -t NAME`, then `{0} attach -t tmux:NAME --window`; a host alias attaches a remote tmux server",
                crabitty_brand::BINARY_NAME
            ));
        };
        crabitty_session_transport::validate_alias(alias)
            .map_err(|e| format!("not an SSH alias: {e:?}"))?;
        let (askpass, tool) = match self.askpass() {
            Some((env, tool, _)) => (Some(env), tool),
            None => (None, PathBuf::new()),
        };
        let target = SshTarget {
            alias: alias.to_owned(),
            remote_command: None,
            askpass,
            tool,
            extra: Vec::new(),
            connect_timeout: None,
        };
        crabitty_session_client::tmux::attach_tmux(&target, session)
    }
}

/// `attach()`; when it fails, `end(made)` first: the session made for the
/// attach is not left without its window.
fn attach_or_end<T>(
    made: SessionId,
    attach: impl FnOnce() -> Result<T, String>,
    end: impl FnOnce(SessionId),
) -> Result<T, String> {
    attach().inspect_err(|_| end(made))
}

/// The command lines of the panes `panes` (the service's ids, in the order
/// of the request) that were started with one: `argv[i]` for `panes[i]`.
fn started_of(
    panes: &[crabitty_session_proto::ids::PaneId],
    argv: &[Option<Vec<String>>],
) -> Vec<(crabitty_session_proto::ids::PaneId, Vec<String>)> {
    panes
        .iter()
        .zip(argv)
        .filter_map(|(p, a)| Some((*p, a.clone()?)))
        .collect()
}

/// The hello of a connection for `purpose`. A session window of the
/// account's own sessions offers the control calls, and so receives the
/// list of programs that control its session (`ControlNotice`) and can
/// disconnect one. No other connection offers them: not a guest's, not a
/// page's or a picker's, and not a window of the Win32 shell, which shows
/// no such list.
/// Why the window does not open the sessions of `owner` when it runs as
/// the effective uid `euid`: as root it opens no other account's sessions
/// (the terminal client does).
fn root_refusal(euid: Option<u32>, owner: &str) -> Option<String> {
    (euid == Some(0)).then(|| {
        format!(
            "The window cannot open another account's sessions while it runs as root. Use \
             `{} attach --of {}` in a terminal instead.",
            crabitty_brand::BINARY_NAME,
            crabitty_session_proto::text::sanitize(owner, 64)
        )
    })
}

/// The timing of a connection made with `config`: `session.lost_after`
/// (within its range, 5 to 300 s), the rest as the session client's.
fn timing_of(config: &Config) -> Timing {
    Timing {
        lost_after: config
            .session
            .lost_after
            .as_std()
            .clamp(Duration::from_secs(5), Duration::from_secs(300)),
        ..Timing::default()
    }
}

fn hello_for(purpose: Purpose) -> HelloOptions {
    // The build stamp (at most 64 bytes, the field's limit): the daemon's
    // list of clients tells builds apart.
    let mut h = HelloOptions::new(ClientKind::Gui, crabitty_brand::VERSION_TEXT);
    if purpose != Purpose::Window || cfg!(windows) {
        h.features &= !crabitty_session_proto::features::CONTROL;
    }
    h
}

/// Whether `s` is a key id as the picker names a daemon (32 hex digits).
fn is_key_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// What a paired session window shows as its host: the name, or a short
/// form of a key id.
fn paired_label(daemon: &str) -> String {
    if is_key_id(daemon) {
        format!("paired host {}", &daemon[..8])
    } else {
        daemon.to_owned()
    }
}

/// The dial target and name of the paired daemon `daemon` names in
/// `known` (its key id, else its unique name) by `via` (`None`: direct
/// when it has an endpoint, else hosted). A daemon whose key changed is
/// refused with both fingerprints (7.7): it must be paired again.
pub fn resolve_paired(
    known: &[manage::Paired],
    daemon: &str,
    via: Option<crabitty_core::launch::PairedVia>,
) -> Result<(crabitty_session_proto::msg::DialTarget, String), String> {
    use crabitty_core::launch::PairedVia;
    let d = if is_key_id(daemon) {
        let id = daemon.to_ascii_lowercase();
        known.iter().find(|k| {
            k.info
                .key_id
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
                == id
        })
    } else {
        let mut hits = known.iter().filter(|k| k.info.name == daemon);
        let first = hits.next();
        if hits.next().is_some() {
            return Err(format!("more than one paired host is named {daemon:?}"));
        }
        first
    }
    .ok_or_else(|| format!("no paired host is named {daemon:?} (pair with it first)"))?;
    let name = &d.info.name;
    if d.info.key_changed {
        let presented = d.pins.as_ref().and_then(|p| p.presented);
        return Err(format!(
            "the key of {} changed (known key {}, presented key {}): check the host's fingerprint on the host itself, then pair again",
            name,
            crabitty_session_client::fingerprint(&d.info.key_id),
            presented.map_or_else(
                || "not reported".to_owned(),
                |p| crabitty_session_client::fingerprint(&p)
            ),
        ));
    }
    let target = match via {
        Some(PairedVia::Direct) => d
            .direct()
            .ok_or_else(|| format!("{name:?} has no direct address"))?,
        Some(PairedVia::Hosted) => d
            .hosted()
            .ok_or_else(|| format!("{name:?} has no Tunnel service route"))?,
        None => d.direct().or_else(|| d.hosted()).ok_or_else(|| {
            format!("{name:?} has neither a direct address nor a Tunnel service route")
        })?,
    };
    Ok((target, name.clone()))
}

#[cfg(test)]
mod paired_tests {
    use super::*;
    use crabitty_core::launch::PairedVia;
    use crabitty_session_proto::msg::{DeviceRole, DialTarget};

    fn known(name: &str, b: u8, direct: bool, hosted: bool) -> manage::Paired {
        let mut key = [b; 65];
        key[0] = 4;
        let key_id = crabitty_session_client::key_id(&key);
        manage::Paired {
            info: crabitty_session_proto::msg::KnownDaemonInfo {
                key_id,
                name: name.into(),
                endpoints: if direct {
                    vec!["192.0.2.1:7420".into()]
                } else {
                    Vec::new()
                },
                broker_url: hosted.then(|| "https://broker.example".to_owned()),
                role: DeviceRole::ReadWrite,
                notify_epoch: 0,
                rotating: false,
                key_changed: false,
                ticket_exp_ms: None,
            },
            pins: Some(manage::KnownPins {
                key_id,
                key: key.to_vec(),
                routing_id: hosted.then_some([b; 16]),
                presented: None,
            }),
        }
    }

    #[test]
    fn paired_daemons_resolve_by_name_or_key_id_and_path() {
        let k = vec![
            known("build", 1, true, true),
            known("phone-only", 2, false, true),
            known("twin", 3, true, false),
            known("twin", 5, true, false),
        ];
        let (t, name) = resolve_paired(&k, "build", None).unwrap();
        assert!(matches!(t, DialTarget::Tls { .. }) && name == "build");
        assert!(matches!(
            resolve_paired(&k, "build", Some(PairedVia::Hosted)).unwrap().0,
            DialTarget::Broker { ref ticket, .. } if ticket.is_empty()
        ));
        assert!(matches!(
            resolve_paired(&k, "phone-only", None).unwrap().0,
            DialTarget::Broker { .. }
        ));
        assert!(resolve_paired(&k, "phone-only", Some(PairedVia::Direct)).is_err());
        assert!(resolve_paired(&k, "twin", None).is_err());
        let id: String = k[3]
            .info
            .key_id
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(resolve_paired(&k, &id, None).unwrap().1, "twin");
        assert!(resolve_paired(&k, "nobody", None).is_err());
        assert_eq!(paired_label(&id), format!("paired host {}", &id[..8]));
    }

    #[test]
    fn a_key_changed_daemon_is_not_dialled() {
        let mut d = known("box", 1, true, true);
        d.info.key_changed = true;
        if let Some(p) = d.pins.as_mut() {
            p.presented = Some([9; 16]);
        }
        let e = resolve_paired(&[d.clone()], "box", None).unwrap_err();
        assert!(e.contains("changed") && e.contains("pair again"), "{e}");
        assert!(e.contains(&crabitty_session_client::fingerprint(&d.info.key_id)));
        assert!(e.contains(&crabitty_session_client::fingerprint(&[9; 16])));
    }
}

/// A client error as the window shows it.
fn text(e: &ClientError) -> String {
    match e {
        ClientError::Transport(TransportError::NotRunning) => {
            "the session daemon is not running".into()
        }
        // The window shows ssh's questions, so a password may have been
        // asked: the in-terminal client's hint ("passwords cannot be asked
        // here") would be wrong in a window.
        ClientError::Transport(TransportError::Ssh(
            crabitty_session_transport::SshFailure::PermissionDenied,
        )) => "ssh failed: permission denied (no key or password was accepted)".into(),
        other => other.to_string(),
    }
}

// ------------------------------------------------------------ overview

/// Least time between two tree requests on one connection (the daemon
/// answers at most 2 a second).
const TREE_SPACING: Duration = Duration::from_millis(500);

/// Least time between two peeks on one connection (the daemon answers at
/// most 10 a second).
const PEEK_SPACING: Duration = Duration::from_millis(100);

/// The overview's connections: one per daemon, while a link to it lives.
#[derive(Default)]
pub(crate) struct Overviews {
    by_target: std::collections::HashMap<OverviewTarget, std::sync::Weak<OvShared>>,
}

/// One daemon's connection as its links and its thread share it.
#[derive(Default)]
pub(crate) struct OvShared {
    st: Mutex<OvState>,
    cv: std::sync::Condvar,
}

#[derive(Default)]
struct OvState {
    /// Each link's waiting requests and answers.
    links: std::collections::BTreeMap<u64, OvLink>,
    next: u64,
    /// The number of the last raise asked on this connection.
    call: u32,
    /// The last link was dropped: the thread ends and the connection
    /// closes.
    gone: bool,
}

struct OvLink {
    tree: Option<bool>,
    peek: Option<(
        crabitty_session_proto::ids::SessionId,
        crabitty_session_proto::ids::PaneId,
    )>,
    raise: Option<Raise>,
    answers: Vec<crabitty_core::session::OverviewAnswer>,
    waker: Arc<dyn Waker>,
}

/// A raise a link asked for ([`OverviewLink::raise_view`]). No `Debug`:
/// the activation token is the desktop's.
#[derive(Clone)]
struct Raise {
    call: u32,
    session: crabitty_session_proto::ids::SessionId,
    client: crabitty_session_proto::ids::ClientId,
    token: Option<String>,
    focus: Option<(
        crabitty_session_proto::ids::TabId,
        crabitty_session_proto::ids::PaneId,
    )>,
}

/// A request the thread carries out for link `.0`.
enum OvJob {
    Tree(u64, bool),
    Peek(
        u64,
        crabitty_session_proto::ids::SessionId,
        crabitty_session_proto::ids::PaneId,
    ),
    Raise(u64, Raise),
}

impl OvState {
    /// The next request: raises first (a person waits for the window, and
    /// an activation token does not keep), then trees, then peeks, oldest
    /// link first.
    fn take(&mut self) -> Option<OvJob> {
        for (id, l) in &mut self.links {
            if let Some(r) = l.raise.take() {
                return Some(OvJob::Raise(*id, r));
            }
        }
        for (id, l) in &mut self.links {
            if let Some(d) = l.tree.take() {
                return Some(OvJob::Tree(*id, d));
            }
        }
        for (id, l) in &mut self.links {
            if let Some((s, p)) = l.peek.take() {
                return Some(OvJob::Peek(*id, s, p));
            }
        }
        None
    }

    fn answer(&mut self, link: u64, a: crabitty_core::session::OverviewAnswer) {
        use crabitty_core::session::OverviewAnswer as A;
        // A link dropped meanwhile gets nothing.
        if let Some(l) = self.links.get_mut(&link) {
            // The newest answer of a kind stands for the older ones a window
            // has not taken (a peek holds a whole screen): at most one tree
            // and one peek wait, however long the window stays away.
            // Who shows the sessions goes with its tree, the newest too.
            // Every raise is answered: those are never replaced.
            l.answers.retain(|old| {
                !matches!(
                    (old, &a),
                    (A::Tree(_), A::Tree(_))
                        | (A::Peek { .. }, A::Peek { .. })
                        | (A::Shown(_), A::Shown(_))
                )
            });
            l.answers.push(a);
            l.waker.wake();
        }
    }
}

/// The overview's link to one daemon ([`SessionConnector::overview`]).
pub struct OverviewHandle {
    shared: Arc<OvShared>,
    id: u64,
}

impl std::fmt::Debug for OverviewHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverviewHandle")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl OverviewHandle {
    fn with<R>(&self, f: impl FnOnce(&mut OvState) -> R) -> R {
        let r = f(&mut lock(&self.shared.st));
        self.shared.cv.notify_all();
        r
    }
}

impl OverviewLink for OverviewHandle {
    fn ask_tree(&mut self, dormant: bool) {
        let id = self.id;
        self.with(|st| {
            if let Some(l) = st.links.get_mut(&id) {
                l.tree = Some(dormant);
            }
        });
    }

    fn ask_peek(
        &mut self,
        session: crabitty_session_proto::ids::SessionId,
        pane: crabitty_session_proto::ids::PaneId,
    ) {
        let id = self.id;
        self.with(|st| {
            if let Some(l) = st.links.get_mut(&id) {
                l.peek = Some((session, pane));
            }
        });
    }

    fn take_answers(&mut self) -> Vec<crabitty_core::session::OverviewAnswer> {
        let id = self.id;
        let mut st = lock(&self.shared.st);
        st.links
            .get_mut(&id)
            .map(|l| std::mem::take(&mut l.answers))
            .unwrap_or_default()
    }

    /// Whether the daemon has the feature is known only on the thread's
    /// connection: a daemon without it answers `Err(Unsupported)` there.
    fn raise_view(
        &mut self,
        session: crabitty_session_proto::ids::SessionId,
        client: crabitty_session_proto::ids::ClientId,
        token: Option<String>,
        focus: Option<(
            crabitty_session_proto::ids::TabId,
            crabitty_session_proto::ids::PaneId,
        )>,
    ) -> Result<u32, CallRefused> {
        use crabitty_core::session::OverviewAnswer;
        let id = self.id;
        self.with(|st| {
            if st.gone || !st.links.contains_key(&id) {
                return Err(CallRefused::NotConnected);
            }
            st.call = st.call.wrapping_add(1).max(1);
            let call = st.call;
            let token = token.filter(|t| crabitty_session_proto::shown::activation_token_ok(t));
            let raise = Raise {
                call,
                session,
                client,
                token,
                focus,
            };
            let replaced = st.links.get_mut(&id).and_then(|l| l.raise.replace(raise));
            if let Some(old) = replaced {
                st.answer(
                    id,
                    OverviewAnswer::RaiseDone {
                        call: old.call,
                        result: Ok(false),
                    },
                );
            }
            Ok(call)
        })
    }
}

impl Drop for OverviewHandle {
    fn drop(&mut self) {
        let id = self.id;
        self.with(|st| {
            st.links.remove(&id);
            if st.links.is_empty() {
                st.gone = true;
            }
        });
    }
}

/// Why a tree or a peek failed, as the overview says it: the session
/// picker's sentences for the same failures.
fn overview_text(target: &OverviewTarget, e: &ClientError) -> String {
    match (target, e) {
        (OverviewTarget::Local, ClientError::Transport(TransportError::NotRunning)) => {
            crabitty_core::session::OVERVIEW_NOT_RUNNING.to_owned()
        }
        (OverviewTarget::Account(owner), _) => crabitty_session_client::guest::refusal(owner),
        _ => format!("Cannot list sessions: {}", text(e)),
    }
}

/// Whether the connection is still worth using after `e`.
fn overview_keeps(e: &ClientError) -> bool {
    matches!(e, ClientError::Daemon { .. } | ClientError::Unsupported(_))
}

impl Connector {
    /// [`SessionConnector::overview`]: a new link on the daemon's shared
    /// connection, made (with its thread) when no link to it lives.
    fn overview_link(
        &self,
        target: OverviewTarget,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn OverviewLink>, String> {
        if let OverviewTarget::Ssh(a) = &target {
            crabitty_session_transport::validate_alias(a)
                .map_err(|e| format!("not an SSH alias: {e:?}"))?;
            crabitty_core::instance::set_askpass_waker(waker.clone());
        }
        // Joined under the state's lock, so that the last link cannot end
        // the connection between the look and the join.
        let join = |shared: Arc<OvShared>, waker: Arc<dyn Waker>| {
            let mut st = lock(&shared.st);
            if st.gone {
                return Err(waker);
            }
            st.next += 1;
            let id = st.next;
            st.links.insert(
                id,
                OvLink {
                    tree: None,
                    peek: None,
                    raise: None,
                    answers: Vec::new(),
                    waker,
                },
            );
            drop(st);
            Ok(Box::new(OverviewHandle { shared, id }) as Box<dyn OverviewLink>)
        };
        let mut all = lock(&self.overviews);
        let live = all
            .by_target
            .get(&target)
            .and_then(std::sync::Weak::upgrade);
        let waker = match live.map(|s| join(s, waker.clone())) {
            Some(Ok(link)) => return Ok(link),
            Some(Err(w)) => w,
            None => waker,
        };
        let s = Arc::new(OvShared::default());
        let me = self.twin();
        let (t, run) = (target.clone(), s.clone());
        std::thread::Builder::new()
            .name("session-overview".into())
            .spawn(move || me.overview_run(&t, &run))
            .map_err(|e| e.to_string())?;
        all.by_target.retain(|_, w| w.strong_count() > 0);
        all.by_target.insert(target, Arc::downgrade(&s));
        join(s, waker).map_err(|_| "the overview's connection ended".to_owned())
    }

    /// An unattached connection to `target`'s daemon; the local daemon is
    /// never started for it.
    fn overview_connection(&self, target: &OverviewTarget) -> Result<Connection, String> {
        let dial = |d: Result<Arc<dyn Dialer>, String>| -> Result<Connection, String> {
            Connection::dial(d?, self.hello(Purpose::Other), self.timing())
                .map(|c| self.prepared(c))
                .map_err(|e| overview_text(target, &e))
        };
        match target {
            OverviewTarget::Local => dial(self.dialer(None, false)),
            OverviewTarget::Ssh(a) => dial(self.dialer(Some(a), false)),
            OverviewTarget::Paired { sel, via, .. } => {
                let (t, _) = self.paired_target(sel, *via)?;
                dial(self.paired_dialer(t))
            }
            OverviewTarget::Account(owner) => self.guest_connection(owner),
        }
    }

    /// The thread of one daemon's overview connection: connects on the
    /// first request, carries the requests out one at a time within the
    /// daemon's rates, and ends (closing the connection) when the last
    /// link is dropped.
    fn overview_run(&self, target: &OverviewTarget, shared: &OvShared) {
        use crabitty_core::session::{OverviewAnswer, OverviewPeek, OverviewTree};
        use crabitty_session_client::TreeAnswer;
        let mut conn: Option<Connection> = None;
        let mut last_tree: Option<Instant> = None;
        let mut last_peek: Option<Instant> = None;
        // A guest never sees dormant sessions.
        let guest = matches!(target, OverviewTarget::Account(_));
        loop {
            let job = {
                let mut st = lock(&shared.st);
                loop {
                    if st.gone {
                        return;
                    }
                    if let Some(j) = st.take() {
                        break j;
                    }
                    st = shared
                        .cv
                        .wait(st)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            };
            if conn.is_none() {
                match self.overview_connection(target) {
                    Ok(c) => conn = Some(c),
                    Err(why) => {
                        // Every request waiting now fails with it; the next
                        // one connects again.
                        let why = crabitty_core::notify::sanitize(&why, 256);
                        let mut st = lock(&shared.st);
                        let mut first = Some(job);
                        while let Some(j) = first.take().or_else(|| st.take()) {
                            let (link, a) = match j {
                                OvJob::Tree(l, _) => (l, OverviewAnswer::Tree(Err(why.clone()))),
                                OvJob::Peek(l, session, pane) => (
                                    l,
                                    OverviewAnswer::Peek {
                                        session,
                                        pane,
                                        result: Err(why.clone()),
                                    },
                                ),
                                OvJob::Raise(l, r) => (
                                    l,
                                    OverviewAnswer::RaiseDone {
                                        call: r.call,
                                        result: Err(CallRefused::NotConnected),
                                    },
                                ),
                            };
                            st.answer(link, a);
                        }
                        continue;
                    }
                }
            }
            let Some(c) = conn.as_mut() else {
                continue;
            };
            let (link, answers, keep) = match job {
                OvJob::Tree(link, dormant) => {
                    pace(&mut last_tree, TREE_SPACING);
                    // Who shows the sessions comes right after the tree from
                    // a daemon with the feature, and goes with it.
                    let r = c.tree_and_shown(dormant && !guest);
                    let keep = r.as_ref().err().is_none_or(overview_keeps);
                    let (tree, shown) = match r {
                        Ok((t, shown)) => (
                            Ok(match t {
                                TreeAnswer::Tree(sessions, truncated) => OverviewTree::Tree {
                                    sessions,
                                    truncated,
                                },
                                TreeAnswer::Flat(list) => OverviewTree::Flat(list),
                            }),
                            shown,
                        ),
                        Err(e) => (Err(overview_text(target, &e)), None),
                    };
                    let mut answers = vec![OverviewAnswer::Tree(tree)];
                    answers.extend(shown.map(OverviewAnswer::Shown));
                    (link, answers, keep)
                }
                OvJob::Raise(link, r) => {
                    let got = c.raise_view(r.session, r.client, r.token, r.focus);
                    let keep = got.as_ref().err().is_none_or(overview_keeps);
                    let result = match got {
                        Ok(sent) => Ok(sent),
                        Err(ClientError::Unsupported(_)) => Err(CallRefused::Unsupported),
                        // The daemon refused it: not passed on.
                        Err(ClientError::Daemon { .. }) => Ok(false),
                        Err(_) => Err(CallRefused::NotConnected),
                    };
                    (
                        link,
                        vec![OverviewAnswer::RaiseDone {
                            call: r.call,
                            result,
                        }],
                        keep,
                    )
                }
                OvJob::Peek(link, session, pane) => {
                    pace(&mut last_peek, PEEK_SPACING);
                    let r = c.peek(session, pane);
                    let keep = r.as_ref().err().is_none_or(overview_keeps);
                    let result = match r {
                        Ok(p) => crabitty_session_client::mirror::preview_terminal(
                            &p.container,
                            c.engine_config(),
                            &crabitty_session_proto::Limits::default(),
                        )
                        .map(|terminal| OverviewPeek {
                            cols: p.cols,
                            rows: p.rows,
                            terminal: Box::new(terminal),
                        })
                        .map_err(|e| format!("No preview: {e}")),
                        Err(ClientError::Unsupported(_)) => {
                            Err(crabitty_core::overview_model::NO_PREVIEW_OLDER.to_owned())
                        }
                        Err(ClientError::Daemon { message, .. }) => {
                            Err(format!("No preview: {message}"))
                        }
                        Err(e) => Err(format!("No preview: {}", text(&e))),
                    };
                    (
                        link,
                        vec![OverviewAnswer::Peek {
                            session,
                            pane,
                            result: result.map_err(|e| crabitty_core::notify::sanitize(&e, 256)),
                        }],
                        keep,
                    )
                }
            };
            if !keep {
                conn = None;
            }
            // One lock for a tree and its views: a window takes them in the
            // same batch.
            let mut st = lock(&shared.st);
            for a in answers {
                st.answer(link, a);
            }
        }
    }
}

/// Waits until `spacing` has passed since `last`, then marks now.
fn pace(last: &mut Option<Instant>, spacing: Duration) {
    if let Some(t) = *last {
        let since = t.elapsed();
        if since < spacing {
            std::thread::sleep(spacing - since);
        }
    }
    *last = Some(Instant::now());
}

impl SessionConnector for Connector {
    fn list(&self, host: Option<&str>) -> Result<Vec<SessionInfo>, String> {
        let mut conn = self.connection(host, false)?;
        conn.list(true).map_err(|e| text(&e))
    }

    fn list_starting(&self) -> Result<Vec<SessionInfo>, String> {
        let mut conn = self.connection(None, true)?;
        conn.list(true).map_err(|e| text(&e))
    }

    fn known_daemons(&self) -> Result<Vec<crabitty_core::session_picker::KnownDaemon>, String> {
        Ok(self.known()?.iter().map(manage::picker_daemon).collect())
    }

    fn list_paired(
        &self,
        daemon: &str,
        via: Option<crabitty_core::launch::PairedVia>,
    ) -> Result<Vec<SessionInfo>, String> {
        let (target, _) = self.paired_target(daemon, via)?;
        let mut conn = self.connection_with(self.paired_dialer(target)?)?;
        conn.list(true).map_err(|e| text(&e))
    }

    /// Never dormant sessions (a guest cannot see or wake one); a failure
    /// after the hello is the refusal sentence too.
    fn list_of(&self, owner: &str) -> Result<Vec<SessionInfo>, String> {
        let mut conn = self.guest_connection(owner)?;
        conn.list(false)
            .map_err(|_| crabitty_session_client::guest::refusal(owner))
    }

    fn overview(
        &self,
        target: OverviewTarget,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn OverviewLink>, String> {
        self.overview_link(target, waker)
    }

    fn kill_idle(
        &self,
        host: Option<&str>,
        sessions: &[crabitty_session_proto::ids::SessionId],
    ) -> Result<Vec<Result<(), String>>, String> {
        use crabitty_session_proto::msg::{ControlMsg, ErrorCode};
        let mut conn = self.connection(host, false)?;
        let mut out = Vec::with_capacity(sessions.len());
        for id in sessions {
            let r = conn.control(ControlMsg::KillIdleSession {
                target: SessionTarget::Id(*id),
            });
            out.push(match r {
                Ok(_) => Ok(()),
                // Kept: the daemon's reason (sanitised by the client).
                Err(ClientError::Daemon {
                    code: ErrorCode::Invalid,
                    message,
                }) => Err(message),
                Err(ClientError::Daemon {
                    code: ErrorCode::NotFound,
                    ..
                }) => Err("it has ended already".into()),
                // Anything else stops the run: the rest is not tried.
                Err(e) => {
                    out.push(Err(text(&e)));
                    break;
                }
            });
        }
        Ok(out)
    }

    /// On the daemon's own list and `KillSession`
    /// ([`Connection::end_all`]); a local daemon that does not run is never
    /// started and has nothing to end.
    fn kill_all(&self, host: Option<&str>) -> Result<EndAll, String> {
        let Some(mut conn) = self.running_connection(host, self.timing())? else {
            return Ok(EndAll::default());
        };
        conn.end_all().map_err(|e| text(&e))
    }

    /// Blocks at most for the connection (over SSH, as long as `ssh` takes
    /// to connect and any question it asks is answered), the hello (5 s),
    /// the tree ([`SUMMARY_WAIT`]) and who shows the sessions
    /// (`session_client::SHOWN_WAIT`, 1 s): about 11 s for the local
    /// daemon when it answers nothing. A local daemon that does not run is
    /// never started: an empty list.
    fn session_summaries(&self, host: Option<&str>) -> Result<Vec<SessionSummary>, String> {
        let timing = Timing {
            request: SUMMARY_WAIT,
            ..self.timing()
        };
        let Some(mut conn) = self.running_connection(host, timing)? else {
            return Ok(Vec::new());
        };
        conn.summaries().map_err(|e| text(&e))
    }

    /// A local daemon that does not run is never started: it has no
    /// session to end.
    fn end_session(&self, host: Option<&str>, session: SessionId) -> Result<(), String> {
        let mut conn = self.connection(host, false)?;
        conn.control(crabitty_session_proto::msg::ControlMsg::KillSession {
            target: SessionTarget::Id(session),
        })
        .map(|_| ())
        .map_err(|e| text(&e))
    }

    /// A local daemon that does not run is never started for it.
    fn rename_session(
        &self,
        host: Option<&str>,
        session: SessionId,
        name: &str,
    ) -> Result<(), String> {
        let mut conn = self.connection(host, false)?;
        conn.control(crabitty_session_proto::msg::ControlMsg::RenameSession {
            target: SessionTarget::Id(session),
            name: name.to_owned(),
        })
        .map(|_| ())
        .map_err(|e| text(&e))
    }

    /// What moved becomes the target's active tab and focused pane.
    fn move_in(
        &self,
        host: Option<&str>,
        into: SessionId,
        what: MoveWhat,
        confirmed: bool,
    ) -> Result<MoveOutcome, String> {
        let mut conn = self.connection(host, false)?;
        match conn.move_in(MoveInto::Session(into), what, true, confirmed) {
            Ok(o) => Ok(o),
            Err(ClientError::Unsupported(m)) if m == crabitty_session_client::NO_MOVE_IN => {
                Err(crabitty_core::session::move_in_older())
            }
            Err(e) => Err(text(&e)),
        }
    }

    fn attach(
        &self,
        target: AttachTarget,
        role: Role,
        view: ViewMode,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn SessionLink>, String> {
        let o = Open { target, role, view };
        // What needs no network is refused at once (spec 7.2's alias rule).
        let alias = match &o.target {
            AttachTarget::Local { .. }
            | AttachTarget::Paired { .. }
            | AttachTarget::PairedByName { .. }
            | AttachTarget::Guest { .. } => None,
            AttachTarget::Ssh { alias, .. } => Some(alias.as_str()),
            AttachTarget::Tmux { alias, .. } => alias.as_deref(),
        };
        if let Some(a) = alias {
            crabitty_session_transport::validate_alias(a)
                .map_err(|e| format!("not an SSH alias: {e:?}"))?;
        }
        crabitty_core::instance::set_askpass_waker(waker.clone());
        let name = match &o.target {
            AttachTarget::Local { session, .. }
            | AttachTarget::Ssh { session, .. }
            | AttachTarget::Paired { session, .. }
            | AttachTarget::PairedByName { session, .. }
            | AttachTarget::Tmux { session, .. }
            | AttachTarget::Guest { session, .. } => session.clone().unwrap_or_default(),
        };
        let host = match &o.target {
            AttachTarget::Paired { name, .. } => name.clone(),
            AttachTarget::PairedByName { daemon, .. } => paired_label(daemon),
            _ => alias.unwrap_or("").to_owned(),
        };
        let guest_of = match &o.target {
            AttachTarget::Guest { owner, .. } => Some(owner.clone()),
            _ => None,
        };
        let pending = PendingLink::new(SessionInfoView {
            name,
            host,
            alias: alias.map(str::to_owned),
            role: o.role,
            view: o.view,
            state: ConnectionState::Connecting,
            tmux: matches!(o.target, AttachTarget::Tmux { .. }),
        });
        {
            let mut st = lock(&pending.shared);
            st.guest_of = guest_of;
            // Only this account's own daemon on this machine tells the
            // window its build and its word on the config file.
            st.local = matches!(o.target, AttachTarget::Local { .. });
        }
        let shared = pending.shared.clone();
        let me = self.twin();
        std::thread::Builder::new()
            .name("session-connect".into())
            .spawn(move || {
                let area = lock(&shared).area;
                let r = me.connect(&o, area, waker.clone());
                PendingLink::connected(&shared, r);
                waker.wake();
            })
            .map_err(|e| e.to_string())?;
        Ok(Box::new(pending))
    }

    fn open_channel(
        &self,
        host: Option<&str>,
        plugin: &str,
        name: &str,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn ChannelLink>, String> {
        self.open_host_channel(host, plugin, name, waker, None)
    }

    /// The quiet open (`channels4.open-host-quiet`): a connection to `host`
    /// that is up is used whichever kind made it; otherwise a quiet dial
    /// of its own (batch mode on every system, a connect timeout of
    /// [`QUIET_CONNECT_TIMEOUT`] seconds, no askpass endpoint, the
    /// questions pointed nowhere), never an ordinary dial that may be
    /// waiting on the person. No `Opened` within `timeout_ms` closes it as
    /// `offline`.
    fn open_channel_quiet(
        &self,
        host: &str,
        plugin: &str,
        name: &str,
        timeout_ms: u32,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn ChannelLink>, String> {
        self.open_host_channel(Some(host), plugin, name, waker, Some(timeout_ms))
    }

    fn attach_layout(
        &self,
        session: crabitty_core::session::LayoutSession,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn SessionLink>, String> {
        crabitty_core::instance::set_askpass_waker(waker.clone());
        let pending = PendingLink::new(SessionInfoView {
            name: session.name.clone().unwrap_or_default(),
            host: String::new(),
            alias: None,
            role: Role::ReadWrite,
            view: ViewMode::Follow,
            state: ConnectionState::Connecting,
            tmux: false,
        });
        // A session made from a layout is always the local daemon's.
        lock(&pending.shared).local = true;
        let shared = pending.shared.clone();
        let me = self.twin();
        std::thread::Builder::new()
            .name("session-connect".into())
            .spawn(move || {
                let area = lock(&shared).area;
                let r = me.connect_layout(&session, area, waker.clone());
                PendingLink::connected(&shared, r);
                waker.wake();
            })
            .map_err(|e| e.to_string())?;
        Ok(Box::new(pending))
    }

    /// Runs this program's own session program with the fixed update
    /// arguments ([`update_command`]); nothing a daemon said reaches it.
    fn update_daemon(&self) -> Result<String, String> {
        let cmd = update_command(self.session_binary.as_deref())?;
        run_update(update_process(&cmd))
    }

    fn configure(&self, config: &Config) {
        *self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(config.clone()));
    }
}

// ------------------------------------------------------------- update

/// The arguments of the session program that update the running daemon
/// on Linux and macOS (`daemon --upgrade`).
pub const UNIX_UPDATE_ARGS: [&str; 2] = ["daemon", "--upgrade"];

/// The arguments of this program that update the running daemon on
/// Windows (`sessiond --upgrade`).
pub const WINDOWS_UPDATE_ARGS: [&str; 2] = ["sessiond", "--upgrade"];

/// The most bytes of the update's output read.
const UPDATE_OUTPUT_MAX: usize = 4096;

/// The most characters of the update's answer or refusal kept (its
/// refusals are whole sentences that name a path and what to do).
pub const UPDATE_SENTENCE_MAX: usize = 1000;

/// The program and arguments that update this account's own daemon: on
/// Linux and macOS the session program this connector already resolved
/// (beside this program, or in `<prefix>/lib/<DIR_NAME>/`) with
/// [`UNIX_UPDATE_ARGS`]; on Windows this program itself (the launcher an
/// install replaced; never a build found through `helper_candidates`,
/// which may be the build this window was compiled from) with
/// [`WINDOWS_UPDATE_ARGS`]. Built from this program's own knowledge only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateCommand {
    /// The program.
    pub program: PathBuf,
    /// Its arguments, fixed.
    pub args: [&'static str; 2],
}

/// The update's command (see [`UpdateCommand`]); `Err` with the sentence a
/// window shows when the program is not known.
pub fn update_command(session_binary: Option<&std::path::Path>) -> Result<UpdateCommand, String> {
    #[cfg(windows)]
    {
        let _ = session_binary;
        let program = std::env::current_exe()
            .map_err(|_| crabitty_core::session::UPDATE_NO_PROGRAM.to_owned())?;
        Ok(UpdateCommand {
            program,
            args: WINDOWS_UPDATE_ARGS,
        })
    }
    #[cfg(not(windows))]
    {
        session_binary
            .map(|p| UpdateCommand {
                program: p.to_path_buf(),
                args: UNIX_UPDATE_ARGS,
            })
            .ok_or_else(|| crabitty_core::session::UPDATE_NO_PROGRAM.to_owned())
    }
}

/// The process of `cmd`: no input, its output and errors read back, and
/// on Windows no console window.
pub fn update_process(cmd: &UpdateCommand) -> std::process::Command {
    let mut c = std::process::Command::new(&cmd.program);
    c.args(cmd.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        /// `CREATE_NO_WINDOW` (process creation flags).
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// Runs the update and waits for it ([`update_outcome`]).
pub fn run_update(mut c: std::process::Command) -> Result<String, String> {
    let out = c.output().map_err(|e| {
        format!(
            "The session program could not be started ({}), so the session daemon was not \
             updated.",
            crabitty_core::notify::sanitize(&e.to_string(), UPDATE_SENTENCE_MAX)
        )
    })?;
    update_outcome(
        out.status.success(),
        &out.stdout,
        &out.stderr,
        out.status.code(),
    )
}

/// What the update said: exit 0, its answer on the output stream; else
/// its refusal on the error stream, after the program's name and
/// "upgrade: " (taken off). Both are shown as text only: cleaned of
/// control and direction characters, at most [`UPDATE_SENTENCE_MAX`] characters
/// of the first [`UPDATE_OUTPUT_MAX`] bytes.
pub fn update_outcome(
    ok: bool,
    stdout: &[u8],
    stderr: &[u8],
    code: Option<i32>,
) -> Result<String, String> {
    let read =
        |b: &[u8]| String::from_utf8_lossy(&b[..b.len().min(UPDATE_OUTPUT_MAX)]).into_owned();
    let said = |b: &[u8]| {
        crabitty_core::notify::sanitize(without_name(read(b).trim()), UPDATE_SENTENCE_MAX)
    };
    if ok {
        return Ok(said(stdout));
    }
    let why = said(stderr);
    if why.is_empty() {
        return Err(match code {
            Some(c) => format!("The update stopped without saying why (exit status {c})."),
            None => "The update stopped without saying why.".to_owned(),
        });
    }
    Err(why)
}

/// `text` without the program's name and "upgrade: " in front (the
/// session program says `<name>: upgrade: <refusal>`, this program
/// `<name>: <refusal>`).
fn without_name(text: &str) -> &str {
    for name in [
        crabitty_brand::SESSION_BINARY_NAME,
        crabitty_brand::BINARY_NAME,
    ] {
        if let Some(rest) = text.strip_prefix(name).and_then(|r| r.strip_prefix(": ")) {
            return rest.strip_prefix("upgrade: ").unwrap_or(rest);
        }
    }
    text
}

// ------------------------------------------------- channels to a host

/// How soon a host connection's thread looks at its channels again after
/// traffic, and at most how long it waits while they are quiet (our
/// choice, remote-sessions spec 29.2: the channel handle has no waker).
const POLL_BUSY: Duration = Duration::from_millis(5);
const POLL_QUIET: Duration = Duration::from_millis(250);

/// Longest failure sentence (characters).
const MAX_SENTENCE: usize = 256;

/// Most bytes of one channel's data that wait for the window (four times
/// what may be in flight on a channel).
const MAX_QUEUED: usize = 1024 * 1024;

/// The connect timeout of a quiet connection, in seconds (`ssh`'s
/// `ConnectTimeout`).
pub const QUIET_CONNECT_TIMEOUT: u16 = 4;

/// The bounds of a quiet open's deadline (milliseconds), as the plugin
/// API gives them.
const QUIET_DEADLINE_MIN: u32 = 1000;
const QUIET_DEADLINE_MAX: u32 = 30_000;

/// The target of a connection that never asks the person anything: no
/// askpass endpoint (so `BatchMode=yes` on Linux, macOS and Windows, and
/// `ssh` loses the inherited askpass and display variables) and a connect
/// timeout of [`QUIET_CONNECT_TIMEOUT`].
fn quiet_target(alias: &str, remote_command: Option<String>) -> SshTarget {
    SshTarget {
        alias: alias.to_owned(),
        remote_command,
        askpass: None,
        tool: PathBuf::new(),
        extra: Vec::new(),
        connect_timeout: Some(QUIET_CONNECT_TIMEOUT),
    }
}

/// Which connection to a host carries a channel: the alias exactly as
/// given (`None`: the local daemon) and whether it was dialled quietly. A
/// quiet dial never asks, an ordinary one may be waiting on a question,
/// so the two are never confused.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct HostKey {
    host: Option<String>,
    quiet: bool,
}

/// One host connection's thread as the map knows it.
struct HostEntry {
    tx: std::sync::mpsc::Sender<HostOp>,
    /// The connection is made (its hello done) and not known to be lost:
    /// set by the thread. Only such a connection is shared across kinds.
    up: Arc<std::sync::atomic::AtomicBool>,
}

/// The connections that carry channels to a host: at most one ordinary
/// and one quiet per host, each served by its own thread. An open is sent
/// to a thread only while this map is locked, and a thread leaves the map
/// (under the same lock) only when it has no channel and nothing queued,
/// so no open is ever lost.
///
/// Which one an open takes: an ordinary open its own kind's connection,
/// else a quiet one that is up, else a new ordinary dial. A quiet open an
/// ordinary connection that is up (one a sign-in made), else its own
/// kind's (a quiet dial in progress never asks, so waiting on it is safe),
/// else a new quiet dial: never an ordinary dial in progress, which may be
/// waiting on a question to the person.
#[derive(Default)]
struct HostConns {
    map: Mutex<std::collections::HashMap<HostKey, HostEntry>>,
}

/// The keys an open may use, in order, and whether each must be up.
fn host_candidates(host: Option<&str>, quiet: bool) -> [(HostKey, bool); 2] {
    let key = |quiet| HostKey {
        host: host.map(str::to_owned),
        quiet,
    };
    if quiet {
        [(key(false), true), (key(true), false)]
    } else {
        [(key(false), false), (key(true), true)]
    }
}

/// What a host connection's thread is asked to do.
enum HostOp {
    Open {
        key: u64,
        plugin: String,
        name: String,
        link: Arc<LinkShared>,
    },
    Data {
        key: u64,
        bytes: Vec<u8>,
    },
    Close {
        key: u64,
    },
}

/// What a [`HostLink`] and its connection's thread share.
struct LinkShared {
    updates: Mutex<Vec<ChannelUpdate>>,
    /// Bytes of data waiting in `updates` for the window.
    queued: std::sync::atomic::AtomicUsize,
    /// The window closed it: nothing more is reported or opened.
    closed: std::sync::atomic::AtomicBool,
    /// `Opened` was reported (set under `updates`' lock).
    opened: std::sync::atomic::AtomicBool,
    /// `Closed` was reported: nothing follows (set under `updates`' lock).
    ended: std::sync::atomic::AtomicBool,
    waker: Arc<dyn Waker>,
}

impl LinkShared {
    fn new(waker: Arc<dyn Waker>) -> Self {
        Self {
            updates: Mutex::new(Vec::new()),
            queued: std::sync::atomic::AtomicUsize::new(0),
            closed: std::sync::atomic::AtomicBool::new(false),
            opened: std::sync::atomic::AtomicBool::new(false),
            ended: std::sync::atomic::AtomicBool::new(false),
            waker,
        }
    }

    /// Reports `u`, unless the window closed the link or a close was
    /// reported already (a deadline that passed first): nothing follows a
    /// `Closed`.
    fn push(&self, u: ChannelUpdate) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let mut q = lock(&self.updates);
        if self.ended.load(Ordering::SeqCst) {
            return;
        }
        match &u {
            ChannelUpdate::Data(b) => {
                self.queued.fetch_add(b.len(), Ordering::SeqCst);
            }
            ChannelUpdate::Opened => self.opened.store(true, Ordering::SeqCst),
            ChannelUpdate::Closed { .. } => self.ended.store(true, Ordering::SeqCst),
        }
        q.push(u);
    }

    /// Whether the channel is still wanted: neither closed by the window
    /// nor ended (a quiet open whose deadline passed).
    fn wanted(&self) -> bool {
        !self.closed.load(Ordering::SeqCst) && !self.ended.load(Ordering::SeqCst)
    }

    /// A quiet open's deadline passed: when the channel has not opened
    /// (and nothing ended it), it closes as `offline` with `reason`.
    /// Whatever the connection's thread reports later is dropped; the
    /// window's close of the link then tells the thread.
    fn expire(&self, reason: String) -> bool {
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        let mut q = lock(&self.updates);
        if self.opened.load(Ordering::SeqCst) || self.ended.load(Ordering::SeqCst) {
            return false;
        }
        self.ended.store(true, Ordering::SeqCst);
        q.push(ChannelUpdate::Closed {
            cause: ChannelCloseCause::Error,
            reason,
            kind: Some(ReachKind::Offline),
        });
        drop(q);
        self.waker.wake();
        true
    }

    /// Whether more data may be read for the window: what the other side
    /// sent waits here until the window takes it, and a window that does
    /// not must not let a host fill this process's memory. While there is
    /// no room the channel is not read, so the sender runs out of credit.
    fn has_room(&self) -> bool {
        self.queued.load(Ordering::SeqCst) < MAX_QUEUED
    }

    fn take(&self) -> Vec<ChannelUpdate> {
        let mut q = lock(&self.updates);
        self.queued.store(0, Ordering::SeqCst);
        std::mem::take(&mut *q)
    }

    fn fail(&self, cause: ChannelCloseCause, reason: String, kind: ReachKind) {
        self.push(ChannelUpdate::Closed {
            cause,
            reason,
            kind: Some(kind),
        });
        self.waker.wake();
    }
}

/// A channel to a host ([`SessionConnector::open_channel`]).
struct HostLink {
    key: u64,
    tx: std::sync::mpsc::Sender<HostOp>,
    shared: Arc<LinkShared>,
}

impl ChannelLink for HostLink {
    fn take_updates(&self) -> Vec<ChannelUpdate> {
        self.shared.take()
    }

    fn send(&self, bytes: Vec<u8>) {
        if !self.shared.closed.load(Ordering::SeqCst) {
            let _ = self.tx.send(HostOp::Data {
                key: self.key,
                bytes,
            });
        }
    }

    fn close(&self) {
        if !self.shared.closed.swap(true, Ordering::SeqCst) {
            drop(self.shared.take());
            let _ = self.tx.send(HostOp::Close { key: self.key });
        }
    }
}

impl Drop for HostLink {
    fn drop(&mut self) {
        self.close();
    }
}

/// Who a failure sentence names: the alias as typed (cleaned), or the
/// local daemon.
fn host_words(host: Option<&str>) -> Option<String> {
    host.map(|h| crabitty_core::notify::sanitize(h, 255))
}

/// One sentence, cleaned and bounded, ending with a full stop.
fn sentence(s: &str) -> String {
    let mut s = crabitty_core::notify::sanitize(s, MAX_SENTENCE);
    if !s.ends_with(['.', '!', '?']) {
        s.push('.');
    }
    s
}

/// A connection that could not be made, in words a person can act on
/// (remote-sessions spec 29.3).
fn dial_failure(host: Option<&str>, e: &ClientError) -> String {
    use crabitty_session_transport::SshFailure;
    let product = crabitty_brand::PRODUCT_NAME;
    match (host_words(host), e) {
        (None, ClientError::Transport(TransportError::NotRunning)) => {
            "The session daemon is not running.".into()
        }
        (Some(h), ClientError::Transport(TransportError::Ssh(SshFailure::CommandNotFound))) => {
            format!("{h} has no {product} session daemon.")
        }
        // An `ssh` failure: the session picker's text for that host.
        (Some(_), ClientError::Transport(TransportError::Ssh(_))) => sentence(&text(e)),
        (None, e) => sentence(&format!(
            "The session daemon could not be reached: {}",
            text(e)
        )),
        (Some(h), e) => sentence(&format!("{h} could not be reached: {}", text(e))),
    }
}

/// The daemon there does not offer channels without an attachment.
fn too_old(host: Option<&str>) -> String {
    match host_words(host) {
        // Locally the window is the newer side: the running service
        // predates it.
        None => "The session daemon is older than this window; restart it.".into(),
        Some(h) => format!(
            "{} on {h} is too old for this; update it.",
            crabitty_brand::PRODUCT_NAME
        ),
    }
}

/// The daemon refused the channel, with its reason.
fn not_accepted(host: Option<&str>, reason: &str) -> String {
    let who = host_words(host).unwrap_or_else(|| "The session daemon".into());
    sentence(&format!("{who} did not accept the connection: {reason}"))
}

/// What an open that failed after the hello means.
fn open_failure(host: Option<&str>, e: &ClientError) -> String {
    match e {
        ClientError::Daemon { message, .. } => not_accepted(host, message),
        ClientError::Unsupported(why) => not_accepted(host, why),
        ClientError::Timeout => not_accepted(host, "it did not answer in time"),
        other => dial_failure(host, other),
    }
}

/// The text the session client gives a channel that closed (its handle
/// reports closes as text only).
const CLOSED_PREFIX: &str = "the channel is closed: ";

/// Why an open channel ended: the daemon's close reasons by the session
/// client's words for them; anything else is the connection ending.
fn close_cause(e: &ClientError) -> ChannelCloseCause {
    let t = e.to_string();
    match t.strip_prefix(CLOSED_PREFIX) {
        Some("the plugin stopped") => ChannelCloseCause::PluginGone,
        Some("a channel limit was exceeded") => ChannelCloseCause::Limit,
        Some("detached") => ChannelCloseCause::Detached,
        Some(_) => ChannelCloseCause::Normal,
        None => ChannelCloseCause::LinkEnded,
    }
}

/// The sentence of an open channel's end.
fn close_reason(host: Option<&str>, cause: ChannelCloseCause, e: &ClientError) -> String {
    match cause {
        ChannelCloseCause::LinkEnded => {
            let who = host_words(host).unwrap_or_else(|| "the session daemon".to_owned());
            sentence(&format!("The connection to {who} was lost: {}", text(e)))
        }
        _ => sentence(&e.to_string()),
    }
}

/// What a failed send means for the channel: `None` when the message
/// was over the daemon's cap for one message (it is dropped, as the
/// window drops one over the plugin API's cap, and the channel stays);
/// else why the channel ended.
fn send_failure(e: &ClientError) -> Option<ChannelCloseCause> {
    match e {
        ClientError::Protocol(crabitty_session_proto::ProtoError::TooLarge { .. }) => None,
        e => Some(close_cause(e)),
    }
}

// ------------------------------------------- why a channel closed, as a kind

/// The session transport's kind as the plugin host's: the same nine
/// names, converted by name (the two crates do not depend on each other).
fn reach_kind(k: crabitty_session_transport::ReachKind) -> ReachKind {
    ReachKind::parse(k.as_str()).unwrap_or(ReachKind::Other)
}

/// Why a connection could not be made (or was lost before an open was
/// answered), as a kind.
fn dial_kind(e: &ClientError) -> ReachKind {
    use crabitty_session_proto::msg::RefuseReason;
    match e {
        ClientError::Transport(TransportError::Ssh(f)) => {
            reach_kind(crabitty_session_transport::ReachKind::from(f))
        }
        // No daemon there, the connection broke, or the hello never came.
        ClientError::Transport(TransportError::NotRunning | TransportError::Io(_))
        | ClientError::Timeout => ReachKind::Offline,
        ClientError::Transport(TransportError::Peer(_)) => ReachKind::Refused,
        ClientError::Refused {
            reason: RefuseReason::Version,
            ..
        } => ReachKind::TooOld,
        ClientError::Refused {
            reason: RefuseReason::Forbidden,
            ..
        } => ReachKind::Refused,
        _ => ReachKind::Other,
    }
}

/// The daemon's reasons for refusing a channel, by its words (the
/// session client hands them on as text): the plugin or channel is not
/// there or plugins do not run there, or this connection may not open it.
const NO_PLUGIN_WORDS: [&str; 5] = [
    "the plugin is not running",
    "no such plugin",
    "the plugin serves no such channel",
    "plugins are not running",
    "plugin channels are not available",
];
const REFUSED_WORDS: [&str; 4] = [
    "read-only clients cannot open this channel",
    "not attached",
    "the plugin refused the channel",
    "No connection can open this.",
];

/// Why an open failed after the connection was made, as a kind.
fn open_kind(e: &ClientError) -> ReachKind {
    match e {
        ClientError::Daemon { message, .. } => {
            let m = message.trim();
            if NO_PLUGIN_WORDS.contains(&m) {
                ReachKind::NoPlugin
            } else if REFUSED_WORDS.contains(&m)
                // The channel's rule on who may open it (the manifest's
                // `peers`): "Only a connection … can open this."
                || (m.starts_with("Only a connection ") && m.ends_with(" can open this."))
            {
                ReachKind::Refused
            } else {
                ReachKind::Other
            }
        }
        // Not paired, too many channels, no answer to the open.
        ClientError::Unsupported(_) | ClientError::Timeout => ReachKind::Other,
        other => dial_kind(other),
    }
}

/// Why an open channel ended, as a kind: the connection lost after it was
/// up is `offline`, the plugin there stopping `no-plugin`, anything else
/// (a close by either side, a limit) `other`.
fn close_kind(cause: ChannelCloseCause) -> ReachKind {
    match cause {
        ChannelCloseCause::LinkEnded => ReachKind::Offline,
        ChannelCloseCause::PluginGone => ReachKind::NoPlugin,
        _ => ReachKind::Other,
    }
}

/// The sentence of a quiet open whose deadline passed.
fn no_answer(host: &str) -> String {
    sentence(&format!(
        "{} did not answer in time",
        crabitty_core::notify::sanitize(host, 255)
    ))
}

impl Connector {
    /// `SessionConnector::open_channel` (remote-sessions spec 29.2) and its
    /// quiet form (`quiet`: the deadline in milliseconds; a host is given).
    /// A quiet open is never sent to an ordinary dial in progress (see
    /// [`HostConns`]), and closes as `offline` when it has not opened by
    /// its deadline, whatever the connection's thread is still waiting on.
    fn open_host_channel(
        &self,
        host: Option<&str>,
        plugin: &str,
        name: &str,
        waker: Arc<dyn Waker>,
        quiet: Option<u32>,
    ) -> Result<Box<dyn ChannelLink>, String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        // What needs no network is refused at once (spec 7.2's alias rule).
        if let Some(h) = host {
            crabitty_session_transport::validate_alias(h)
                .map_err(|_| "This is not an SSH alias.".to_owned())?;
        }
        let key = NEXT.fetch_add(1, Ordering::Relaxed);
        let shared = Arc::new(LinkShared::new(waker));
        let quiet = quiet.filter(|_| host.is_some());
        if let (Some(ms), Some(h)) = (quiet, host) {
            // The deadline runs from now, whichever connection carries it.
            let after =
                Duration::from_millis(u64::from(ms.clamp(QUIET_DEADLINE_MIN, QUIET_DEADLINE_MAX)));
            let link = Arc::downgrade(&shared);
            let reason = no_answer(h);
            std::thread::Builder::new()
                .name("host-channel-deadline".into())
                .spawn(move || {
                    std::thread::sleep(after);
                    if let Some(l) = link.upgrade() {
                        l.expire(reason);
                    }
                })
                .map_err(|e| e.to_string())?;
        }
        let mut map = lock(&self.hosts.map);
        let mut op = HostOp::Open {
            key,
            plugin: plugin.to_owned(),
            name: name.to_owned(),
            link: shared.clone(),
        };
        for (k, must_be_up) in host_candidates(host, quiet.is_some()) {
            let Some(e) = map.get(&k) else { continue };
            if must_be_up && !e.up.load(Ordering::SeqCst) {
                continue;
            }
            match e.tx.send(op) {
                Ok(()) => {
                    return Ok(Box::new(HostLink {
                        key,
                        tx: e.tx.clone(),
                        shared,
                    }));
                }
                // A thread that is gone without leaving the map: replaced
                // when it is of this open's kind.
                Err(std::sync::mpsc::SendError(back)) => op = back,
            }
        }
        let own = HostKey {
            host: host.map(str::to_owned),
            quiet: quiet.is_some(),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = tx.send(op);
        let up = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let me = self.twin();
        let thread_key = own.clone();
        let thread_up = up.clone();
        let asker = shared.waker.clone();
        std::thread::Builder::new()
            .name("host-channels".into())
            .spawn(move || me.serve_host(thread_key, thread_up, asker, rx))
            .map_err(|e| e.to_string())?;
        map.insert(own, HostEntry { tx: tx.clone(), up });
        drop(map);
        Ok(Box::new(HostLink { key, tx, shared }))
    }

    /// The thread of one host's connection: dials (locally never starting
    /// the daemon; over ssh as listing that host's sessions does, which may
    /// start the daemon there), then opens, feeds and reads its channels
    /// until the last one closed or the connection ended, and leaves the
    /// map. On an ordinary connection `ssh`'s questions (a password, a
    /// passphrase, a host key) are asked in the window `asker` wakes, as
    /// for an attachment; a quiet one asks nothing and does not point the
    /// questions anywhere. Every close carries its kind.
    fn serve_host(
        self,
        key: HostKey,
        up: Arc<std::sync::atomic::AtomicBool>,
        asker: Arc<dyn Waker>,
        rx: std::sync::mpsc::Receiver<HostOp>,
    ) {
        let h = key.host.as_deref();
        if h.is_some() && !key.quiet {
            crabitty_core::instance::set_askpass_waker(asker);
        }
        let dialer = match h {
            Some(alias) if key.quiet => self.ssh_dialer(alias, true),
            _ => self.dialer(h, false),
        };
        let dialed = match dialer {
            Ok(d) => Connection::dial(d, self.hello(Purpose::Other), self.timing())
                .map(|c| self.prepared(c))
                .map_err(|e| (dial_failure(h, &e), dial_kind(&e))),
            Err(why) => Err((sentence(&why), ReachKind::Other)),
        };
        let mut conn = match dialed {
            Ok(c) => c,
            Err((why, kind)) => return self.leave_host(&key, &rx, Some((why.as_str(), kind))),
        };
        up.store(true, Ordering::SeqCst);
        let need = crabitty_session_proto::features::PLUGIN_CHANNELS
            | crabitty_session_proto::features::CHANNELS_UNATTACHED;
        let old = conn.server().features & need != need;
        let mut chans: std::collections::HashMap<
            u64,
            (crabitty_session_client::UnattachedChannel, Arc<LinkShared>),
        > = std::collections::HashMap::new();
        let mut wait = POLL_BUSY;
        loop {
            let op = if chans.is_empty() {
                // Nothing open: leave unless something is queued (checked
                // under the map's lock, so no open slips past).
                let mut map = lock(&self.hosts.map);
                match rx.try_recv() {
                    Ok(op) => Some(op),
                    Err(_) => {
                        map.remove(&key);
                        return;
                    }
                }
            } else {
                match rx.recv_timeout(wait) {
                    Ok(op) => Some(op),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                    // Every link and the map let go: nothing more comes.
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        return self.leave_host(&key, &rx, None);
                    }
                }
            };
            let mut busy = op.is_some();
            match op {
                Some(HostOp::Open {
                    key: chan,
                    plugin,
                    name,
                    link,
                }) => {
                    if !link.wanted() {
                        // Closed, or its deadline passed, before it was
                        // opened.
                    } else if old {
                        link.fail(ChannelCloseCause::Refused, too_old(h), ReachKind::TooOld);
                    } else {
                        match conn.open_channel(&plugin, &name) {
                            Ok(c) => {
                                link.push(ChannelUpdate::Opened);
                                link.waker.wake();
                                chans.insert(chan, (c, link));
                            }
                            Err(e) => {
                                let cause = match e {
                                    ClientError::Daemon { .. } => ChannelCloseCause::Refused,
                                    _ => ChannelCloseCause::Error,
                                };
                                link.fail(cause, open_failure(h, &e), open_kind(&e));
                            }
                        }
                    }
                }
                Some(HostOp::Data { key: chan, bytes }) => {
                    if let Some((c, link)) = chans.get_mut(&chan)
                        && let Err(e) = c.send(&bytes)
                        && let Some(cause) = send_failure(&e)
                    {
                        link.fail(cause, close_reason(h, cause, &e), close_kind(cause));
                        if cause == ChannelCloseCause::LinkEnded {
                            up.store(false, Ordering::SeqCst);
                        }
                        chans.remove(&chan);
                    }
                }
                // Dropping the handle tells the daemon's plugin.
                Some(HostOp::Close { key: chan }) => {
                    chans.remove(&chan);
                }
                None => {}
            }
            // What arrived, and what ended.
            let mut ended = Vec::new();
            for (chan, (c, link)) in &mut chans {
                let mut got = false;
                while link.has_room() {
                    match c.recv(Duration::ZERO) {
                        Ok(Some(b)) => {
                            link.push(ChannelUpdate::Data(b));
                            got = true;
                        }
                        Ok(None) => break,
                        Err(e) => {
                            let cause = close_cause(&e);
                            if cause == ChannelCloseCause::LinkEnded {
                                // Not shared with an open of the other kind
                                // any more.
                                up.store(false, Ordering::SeqCst);
                            }
                            link.push(ChannelUpdate::Closed {
                                cause,
                                reason: close_reason(h, cause, &e),
                                kind: Some(close_kind(cause)),
                            });
                            got = true;
                            ended.push(*chan);
                            break;
                        }
                    }
                }
                if got {
                    link.waker.wake();
                    busy = true;
                }
            }
            for chan in ended {
                chans.remove(&chan);
            }
            wait = if busy {
                POLL_BUSY
            } else {
                (wait * 2).min(POLL_QUIET)
            };
        }
    }

    /// Leaves the map; every open still queued fails with `why` and its
    /// kind (the connection was never made), or is dropped.
    fn leave_host(
        &self,
        key: &HostKey,
        rx: &std::sync::mpsc::Receiver<HostOp>,
        why: Option<(&str, ReachKind)>,
    ) {
        let mut map = lock(&self.hosts.map);
        map.remove(key);
        drop(map);
        while let Ok(op) = rx.try_recv() {
            if let (HostOp::Open { link, .. }, Some((why, kind))) = (op, why) {
                link.fail(ChannelCloseCause::Error, why.to_owned(), kind);
            }
        }
    }

    /// The hosts that have a connection for channels now (tests).
    pub fn host_connections(&self) -> usize {
        lock(&self.hosts.map).len()
    }
}

// --------------------------------------------------------- pending link

#[derive(Default)]
struct PendingState {
    link: Option<Box<dyn SessionLink>>,
    updates: Vec<SessionUpdate>,
    info: Option<SessionInfoView>,
    area: Option<(u16, u16, (u16, u16))>,
    presence: Option<Presence>,
    view: Option<ViewMode>,
    detached: bool,
    next_id: u64,
    /// Another account's session: its name as asked for, known before the
    /// connection is (the window shows whose session it is from the
    /// start).
    guest_of: Option<String>,
    /// Where the window said it shows the session, for the real link.
    place: Option<(u64, bool)>,
    /// The subscription to the machine's figures, for the real link.
    stats: Option<StatsSpec>,
    /// The link is to this account's own daemon on this machine
    /// ([`AttachTarget::Local`], a session made from a layout): only such a
    /// link says the daemon's build and config state
    /// ([`SessionLink::local_daemon`]), whatever the link below says.
    local: bool,
}

/// A link that connects on a thread (see the module documentation).
pub struct PendingLink {
    shared: Arc<Mutex<PendingState>>,
}

impl std::fmt::Debug for PendingLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingLink").finish_non_exhaustive()
    }
}

impl PendingLink {
    fn new(info: SessionInfoView) -> Self {
        let st = PendingState {
            updates: vec![SessionUpdate::Connection(ConnectionState::Connecting)],
            info: Some(info),
            next_id: 1 << 62,
            ..PendingState::default()
        };
        Self {
            shared: Arc::new(Mutex::new(st)),
        }
    }

    /// The thread's outcome: the real link takes over (with the area,
    /// presence and view the window gave meanwhile), or the failure is a
    /// closed connection.
    fn connected(shared: &Mutex<PendingState>, r: Result<Box<dyn SessionLink>, String>) {
        let mut st = lock(shared);
        match r {
            Ok(link) if st.detached => link.detach(),
            Ok(link) => {
                if let Some((c, r, px)) = st.area {
                    link.report_area(c, r, px);
                }
                if let Some(p) = st.presence.clone() {
                    link.presence(p);
                }
                if let Some(v) = st.view {
                    link.set_view(v);
                }
                // The real link says which window it is and subscribes;
                // the window reads its features to tell an older daemon.
                if let Some((window, raise)) = st.place {
                    let _ = link.client_place(window, raise);
                }
                if let Some(spec) = st.stats.clone() {
                    let _ = link.stats_subscribe(spec);
                }
                st.link = Some(link);
            }
            Err(why) => {
                let why = crabitty_core::notify::sanitize(&why, 256);
                if let Some(i) = st.info.as_mut() {
                    i.state = ConnectionState::Closed(why.clone());
                }
                st.updates
                    .push(SessionUpdate::Connection(ConnectionState::Closed(why)));
            }
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut PendingState) -> R) -> R {
        f(&mut lock(&self.shared))
    }
}

impl SessionLink for PendingLink {
    fn info(&self) -> SessionInfoView {
        self.with(|s| match &s.link {
            Some(l) => l.info(),
            None => s.info.clone().unwrap_or(SessionInfoView {
                name: String::new(),
                host: String::new(),
                alias: None,
                role: Role::ReadWrite,
                view: ViewMode::Follow,
                state: ConnectionState::Connecting,
                tmux: false,
            }),
        })
    }

    fn admin(&self) -> bool {
        // Not known before the connection is made; nothing can be asked
        // of the daemon until then either. Another account's connection is
        // never an admin's.
        self.with(|s| s.guest_of.is_none() && s.link.as_ref().is_none_or(|l| l.admin()))
    }

    fn guest_of(&self) -> Option<String> {
        self.with(|s| s.guest_of.clone())
    }

    fn send_intent(&self, i: Intent) -> IntentId {
        self.with(|s| match &s.link {
            Some(l) => l.send_intent(i),
            None => {
                s.next_id += 1;
                let id = IntentId(s.next_id);
                s.updates.push(SessionUpdate::IntentResult {
                    id,
                    outcome: IntentOutcome::Failed("not connected yet".into()),
                });
                id
            }
        })
    }

    fn take_updates(&self) -> Vec<SessionUpdate> {
        self.with(|s| {
            let mut out = std::mem::take(&mut s.updates);
            if let Some(l) = &s.link {
                out.extend(l.take_updates());
            }
            out
        })
    }

    fn report_area(&self, cols: u16, rows: u16, cell_px: (u16, u16)) {
        self.with(|s| {
            s.area = Some((cols, rows, cell_px));
            if let Some(l) = &s.link {
                l.report_area(cols, rows, cell_px);
            }
        });
    }

    fn presence(&self, p: Presence) {
        self.with(|s| match &s.link {
            Some(l) => l.presence(p),
            None => s.presence = Some(p),
        });
    }

    fn answer(&self, a: ClientAnswer) {
        self.with(|s| {
            if let Some(l) = &s.link {
                l.answer(a);
            }
        });
    }

    fn set_view(&self, v: ViewMode) {
        self.with(|s| match &s.link {
            Some(l) => l.set_view(v),
            None => s.view = Some(v),
        });
    }

    fn open_channel(&self, plugin: &str, name: &str) -> Result<ChannelId, String> {
        self.with(|s| match &s.link {
            Some(l) => l.open_channel(plugin, name),
            None => Err("not connected yet".into()),
        })
    }

    fn channel_send(&self, c: ChannelId, bytes: Vec<u8>) {
        self.with(|s| {
            if let Some(l) = &s.link {
                l.channel_send(c, bytes);
            }
        });
    }

    fn close_channel(&self, c: ChannelId) {
        self.with(|s| {
            if let Some(l) = &s.link {
                l.close_channel(c);
            }
        });
    }

    fn detach(&self) {
        self.with(|s| {
            s.detached = true;
            if let Some(l) = s.link.take() {
                l.detach();
            }
        });
    }

    fn want_history(&self, pane: PaneId, view_top_row: u64) {
        self.with(|s| {
            if let Some(l) = &s.link {
                l.want_history(pane, view_top_row);
            }
        });
    }

    fn independent_focus(&self, tab: TabId, pane: PaneId) {
        self.with(|s| {
            if let Some(l) = &s.link {
                l.independent_focus(tab, pane);
            }
        });
    }

    fn list_sessions(&self) {
        self.with(|s| {
            if let Some(l) = &s.link {
                l.list_sessions();
            }
        });
    }

    fn control_kick(&self, control: u64) -> bool {
        // Nothing to ask before the connection is made.
        self.with(|s| s.link.as_ref().is_some_and(|l| l.control_kick(control)))
    }

    fn break_tab(&self, tab: TabId, stem: &str) -> bool {
        // Nothing to ask before the connection is made.
        self.with(|s| s.link.as_ref().is_some_and(|l| l.break_tab(tab, stem)))
    }

    fn features(&self) -> u64 {
        self.with(|s| s.link.as_ref().map_or(0, |l| l.features()))
    }

    fn send_intent_ssh(
        &self,
        i: Intent,
        remote: crabitty_session_proto::remote::RemoteSpawn,
    ) -> Option<IntentId> {
        self.with(|s| s.link.as_ref().and_then(|l| l.send_intent_ssh(i, remote)))
    }

    fn move_in(&self, what: MoveWhat, select: bool, confirmed: bool) -> Result<u32, CallRefused> {
        // Nothing to ask before the connection is made.
        self.with(|s| match &s.link {
            Some(l) => l.move_in(what, select, confirmed),
            None => Err(CallRefused::NotConnected),
        })
    }

    fn break_pane(
        &self,
        pane: PaneId,
        name: Option<&str>,
        free_name: bool,
    ) -> Result<u32, CallRefused> {
        self.with(|s| match &s.link {
            Some(l) => l.break_pane(pane, name, free_name),
            None => Err(CallRefused::NotConnected),
        })
    }

    fn move_to(
        &self,
        into: crabitty_session_proto::ids::SessionId,
        what: MoveWhat,
        select: bool,
        confirmed: bool,
    ) -> Result<u32, CallRefused> {
        // Nothing to ask before the connection is made.
        self.with(|s| match &s.link {
            Some(l) => l.move_to(into, what, select, confirmed),
            None => Err(CallRefused::NotConnected),
        })
    }

    /// Not before the connection is made: whether the daemon can is not
    /// known until its hello.
    fn pane_moves(&self) -> bool {
        self.with(|s| s.link.as_ref().is_some_and(|l| l.pane_moves()))
    }

    fn daemon_session(&self) -> Option<crabitty_session_proto::ids::SessionId> {
        self.with(|s| s.link.as_ref().and_then(|l| l.daemon_session()))
    }

    fn daemon_tab(&self, tab: TabId) -> Option<crabitty_session_proto::ids::TabId> {
        self.with(|s| s.link.as_ref().and_then(|l| l.daemon_tab(tab)))
    }

    fn daemon_pane(&self, pane: PaneId) -> Option<crabitty_session_proto::ids::PaneId> {
        self.with(|s| s.link.as_ref().and_then(|l| l.daemon_pane(pane)))
    }

    /// Kept for the real link before the connection is made; another
    /// account's session is never told.
    fn client_place(&self, window: u64, raise: bool) -> Result<(), CallRefused> {
        self.with(|s| {
            if s.guest_of.is_some() {
                return Err(CallRefused::Unsupported);
            }
            s.place = Some((window, raise));
            s.link
                .as_ref()
                .map_or(Ok(()), |l| l.client_place(window, raise))
        })
    }

    /// Kept for the real link before the connection is made (whether the
    /// daemon has the feature is known then: [`SessionLink::features`]).
    fn stats_subscribe(&self, spec: StatsSpec) -> Result<(), CallRefused> {
        self.with(|s| {
            s.stats = Some(spec.clone());
            s.link.as_ref().map_or(Ok(()), |l| l.stats_subscribe(spec))
        })
    }

    fn stats_unsubscribe(&self) {
        self.with(|s| {
            s.stats = None;
            if let Some(l) = &s.link {
                l.stats_unsubscribe();
            }
        });
    }

    fn made(&self) -> Option<crabitty_core::window_registry::SessionStamp> {
        self.with(|s| s.link.as_ref().and_then(|l| l.made()))
    }

    /// Only for a link this connector made to this account's own daemon
    /// on this machine; never for one over SSH, a pairing or another
    /// account's socket.
    fn local_daemon(&self) -> Option<crabitty_core::session::LocalDaemon> {
        self.with(|s| {
            if !s.local || s.guest_of.is_some() {
                return None;
            }
            s.link.as_ref().and_then(|l| l.local_daemon())
        })
    }

    fn started_with(&self, pane: PaneId) -> Option<Vec<String>> {
        self.with(|s| s.link.as_ref().and_then(|l| l.started_with(pane)))
    }

    fn pid_probe(&self, pane: PaneId) -> crabitty_core::session::PidProbe {
        // The link of the moment, asked at each read: none before the
        // connection is made. The lock is let go before the read, which
        // may wait for the service.
        let shared = Arc::downgrade(&self.shared);
        crabitty_core::session::PidProbe::new(move || {
            let shared = shared.upgrade()?;
            let probe = lock(&shared).link.as_ref()?.pid_probe(pane);
            probe.read()
        })
    }

    fn folder_probe(&self, pane: PaneId) -> crabitty_core::window_registry::FolderProbe {
        // The link of the moment, asked at each read: none before the
        // connection is made. The lock is let go before the read, which
        // may wait for the service.
        let shared = Arc::downgrade(&self.shared);
        crabitty_core::window_registry::FolderProbe::new(move || {
            let shared = shared.upgrade()?;
            let probe = lock(&shared).link.as_ref()?.folder_probe(pane);
            probe.read()
        })
    }

    fn service_place(&self) -> Option<Arc<dyn crabitty_core::plugins::ServicePlace>> {
        // The link of the moment, asked at each question: none before the
        // connection is made. The lock is let go before the link answers.
        Some(Arc::new(ConnectorPlace(Arc::downgrade(&self.shared))))
    }
}

/// The session window's `service_place` before and after its connection is
/// made: asks the link of the moment.
struct ConnectorPlace(std::sync::Weak<Mutex<PendingState>>);

impl crabitty_core::plugins::ServicePlace for ConnectorPlace {
    fn place(&self, pane: PaneId) -> Option<(crabitty_core::plugins::ServiceLink, u64, u64)> {
        let shared = self.0.upgrade()?;
        let inner = lock(&shared).link.as_ref()?.service_place()?;
        inner.place(pane)
    }
}

#[cfg(test)]
mod overview_answer_tests {
    use super::*;
    use crabitty_core::session::OverviewAnswer;
    use crabitty_session_proto::ids::{PaneId, SessionId};

    struct Quiet;
    impl Waker for Quiet {
        fn wake(&self) {}
    }

    /// A window that stays away is kept at most one tree and one peek.
    #[test]
    fn the_newest_answer_of_a_kind_replaces_the_one_not_taken() {
        let mut st = OvState::default();
        st.links.insert(
            1,
            OvLink {
                tree: None,
                peek: None,
                raise: None,
                answers: Vec::new(),
                waker: Arc::new(Quiet),
            },
        );
        for n in 0..50u64 {
            st.answer(1, OverviewAnswer::Tree(Err(format!("tree {n}"))));
            st.answer(
                1,
                OverviewAnswer::Peek {
                    session: SessionId(1),
                    pane: PaneId(n),
                    result: Err(format!("peek {n}")),
                },
            );
        }
        let got = &st.links[&1].answers;
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(matches!(&got[0], OverviewAnswer::Tree(Err(t)) if t == "tree 49"));
        assert!(
            matches!(&got[1], OverviewAnswer::Peek { pane, .. } if *pane == PaneId(49)),
            "{got:?}"
        );
        // A link that is gone gets nothing.
        st.answer(2, OverviewAnswer::Tree(Err("x".into())));
    }

    /// Broken, this shows a raise lost when a newer one replaced it (the
    /// window would wait for its answer for ever), a raise behind a tree
    /// or a peek (the activation token would go stale while the person
    /// waits), two lists of who shows the sessions kept, or one raise's
    /// answer replacing another's.
    #[test]
    fn a_replaced_raise_is_answered_and_raises_go_first() {
        use crabitty_core::session::CallRefused;
        use crabitty_session_proto::ids::{ClientId, TabId};
        let shared = Arc::new(OvShared::default());
        lock(&shared.st).links.insert(
            1,
            OvLink {
                tree: Some(false),
                peek: Some((SessionId(1), PaneId(2))),
                raise: None,
                answers: Vec::new(),
                waker: Arc::new(Quiet),
            },
        );
        let mut h = OverviewHandle {
            shared: shared.clone(),
            id: 1,
        };
        let first = h
            .raise_view(SessionId(1), ClientId(4), Some("tok".into()), None)
            .unwrap();
        let second = h
            .raise_view(
                SessionId(1),
                ClientId(5),
                Some("bad\u{7}".into()),
                Some((TabId(1), PaneId(2))),
            )
            .unwrap();
        assert_ne!(first, second);
        let got = h.take_answers();
        assert!(
            matches!(
                got.as_slice(),
                [OverviewAnswer::RaiseDone { call, result: Ok(false) }] if *call == first
            ),
            "{got:?}"
        );
        {
            let mut st = lock(&shared.st);
            match st.take() {
                Some(OvJob::Raise(1, r)) => {
                    assert_eq!(r.call, second);
                    assert_eq!(r.client, ClientId(5));
                    // A token that is not printable ASCII is left out.
                    assert_eq!(r.token, None);
                }
                _ => panic!("the raise was not first"),
            }
            assert!(matches!(st.take(), Some(OvJob::Tree(1, false))));
            assert!(matches!(st.take(), Some(OvJob::Peek(1, ..))));
            // Two lists of who shows: the newest stays; raises' answers all
            // stay.
            st.answer(1, OverviewAnswer::Shown(Vec::new()));
            st.answer(
                1,
                OverviewAnswer::RaiseDone {
                    call: 7,
                    result: Err(CallRefused::Unsupported),
                },
            );
            st.answer(
                1,
                OverviewAnswer::RaiseDone {
                    call: 8,
                    result: Ok(true),
                },
            );
            st.answer(1, OverviewAnswer::Shown(Vec::new()));
        }
        let got = h.take_answers();
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(matches!(got[2], OverviewAnswer::Shown(_)));
        // A dropped link asks nothing more.
        drop(h);
        let mut h = OverviewHandle { shared, id: 1 };
        assert_eq!(
            h.raise_view(SessionId(1), ClientId(4), None, None),
            Err(CallRefused::NotConnected)
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod close_list_tests {
    use super::*;

    /// Broken, this shows the close question's list or "end all" starting
    /// a daemon that was not running (a closing window would start one to
    /// say it has no sessions), or a daemon that is not running reported
    /// as an error instead of as having no sessions.
    #[test]
    fn a_stopped_daemon_has_no_sessions_and_is_not_started() {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        let dir = std::env::temp_dir().join(format!("closelist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let marker = dir.join("started");
        let starter = dir.join("starter");
        std::fs::write(
            &starter,
            format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&starter, std::fs::Permissions::from_mode(0o700)).unwrap();
        let app = dir.join("app");
        std::fs::DirBuilder::new().mode(0o700).create(&app).unwrap();
        let mut c = Connector::new(&Config::default()).with_endpoint(Endpoint {
            path: app.join("sessiond.sock"),
        });
        // A connector that could start a daemon for an attach.
        c.session_binary = Some(starter);
        let started = Instant::now();
        assert_eq!(c.session_summaries(None), Ok(Vec::new()));
        assert_eq!(c.kill_all(None), Ok(EndAll::default()));
        // A move has no daemon to ask: one sentence.
        assert!(
            c.move_in(None, SessionId(1), MoveWhat::Session(SessionId(2)), false)
                .is_err()
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!marker.exists(), "a daemon was started");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hello_tests {
    use super::*;
    use crabitty_session_proto::features::CONTROL;

    #[test]
    fn an_own_session_window_always_offers_the_control_calls_and_nothing_else_does() {
        // The list of programs reaches a window only through the control
        // calls: an owner's window offers them with no switch to set.
        // The Win32 shell shows no list and offers none.
        let window = hello_for(Purpose::Window).features & CONTROL;
        assert_eq!(window == 0, cfg!(windows));
        for purpose in [Purpose::Guest, Purpose::Other] {
            assert_eq!(hello_for(purpose).features & CONTROL, 0, "{purpose:?}");
        }
        // Nothing else is taken away.
        let all = HelloOptions::new(ClientKind::Gui, "").features;
        assert_eq!(hello_for(Purpose::Guest).features, all & !CONTROL);
        assert_eq!(
            hello_for(Purpose::Window).features,
            (all & !CONTROL) | window
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod guest_tests {
    use std::io::Read as _;
    use std::os::unix::fs::DirBuilderExt as _;
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crabitty_session_client::guest::refusal;
    use crabitty_session_transport::share::{PeerCred, SharedSocket, connect_shared_with};

    struct Wake;
    impl Waker for Wake {
        fn wake(&self) {}
    }

    fn private() -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "gwn-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&p).unwrap();
        p
    }

    fn lookup(dir: &std::path::Path) -> crabitty_config::sharing::Lookup {
        let passwd = dir.join("passwd");
        std::fs::write(&passwd, "dana:x:1001:1001::/home/dana:/bin/sh\n").unwrap();
        crabitty_config::sharing::Lookup {
            passwd,
            getent: Vec::new(),
            loginctl: Vec::new(),
            deadline: Duration::from_secs(2),
        }
    }

    fn me() -> u32 {
        crabitty_config::sharing::own_uid().unwrap()
    }

    /// The window's link until it closed; the reason.
    fn closed(link: &dyn SessionLink) -> String {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            for u in link.take_updates() {
                if let SessionUpdate::Connection(ConnectionState::Closed(why)) = u {
                    return why;
                }
            }
            assert!(Instant::now() < end, "the link never closed");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn guest(owner: &str) -> AttachTarget {
        AttachTarget::Guest {
            owner: owner.into(),
            session: Some("build".into()),
        }
    }

    #[test]
    fn a_window_as_a_guest_says_whose_session_and_refuses_in_one_sentence() {
        let dir = private();
        let base = dir.join("base");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        let c = Connector::new(&Config::default()).with_share(base.clone(), lookup(&dir), None);
        // Nothing of dana's there: the one sentence, for the list and the
        // window alike.
        assert_eq!(c.list_of("dana"), Err(refusal("dana")));
        let link = c
            .attach(
                guest("dana"),
                Role::ReadOnly,
                ViewMode::Follow,
                Arc::new(Wake),
            )
            .unwrap();
        assert_eq!(link.guest_of().as_deref(), Some("dana"));
        assert!(!link.admin(), "a guest is never an admin");
        assert_eq!(closed(&*link), refusal("dana"));
        assert_eq!(link.guest_of().as_deref(), Some("dana"));
        // A name that is not an account's is refused for its form, and an
        // unknown one by name; neither reaches a socket.
        assert!(c.list_of("1001").is_err_and(|e| e != refusal("1001")));
        assert_eq!(c.list_of("kim"), Err("no account named kim".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// session-sharing 4.6 step 3 through the window's own path: the
    /// owner's folder and a server in it, but the server runs as another
    /// uid (a squatter's daemon). The window shows the one sentence and
    /// the server never reads a byte: no hello, nothing typed.
    #[test]
    fn a_window_refuses_a_server_that_is_not_the_owner() {
        let dir = private();
        let base = dir.join("base");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        let socket = SharedSocket::create(&base, me()).unwrap();
        let squatter = me().wrapping_add(1);
        let reach: crabitty_session_client::guest::Reach = Arc::new(move |base, uid| {
            connect_shared_with(base, uid, &|_| {
                Ok(PeerCred {
                    uid: squatter,
                    pid: None,
                })
            })
        });
        let c = Connector::new(&Config::default()).with_share(base, lookup(&dir), Some(reach));
        let who = format!("#{}", me());
        let link = c
            .attach(
                guest(&who),
                Role::ReadWrite,
                ViewMode::Follow,
                Arc::new(Wake),
            )
            .unwrap();
        assert_eq!(closed(&*link), refusal(&who));
        assert_eq!(c.list_of(&who), Err(refusal(&who)));
        for _ in 0..2 {
            let (mut srv, _) = socket.accept().unwrap().unwrap();
            let mut got = Vec::new();
            srv.read_to_end(&mut got).unwrap();
            assert!(got.is_empty(), "the server read {} bytes", got.len());
        }
        drop(socket);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// As root the window opens no other account's sessions, with a
    /// sentence that names the terminal client; as anyone else it goes on.
    #[test]
    fn as_root_the_window_sends_to_the_terminal_client() {
        let said = root_refusal(Some(0), "dana").unwrap();
        assert_eq!(
            said,
            format!(
                "The window cannot open another account's sessions while it runs as root. Use \
                 `{} attach --of dana` in a terminal instead.",
                crabitty_brand::BINARY_NAME
            )
        );
        assert!(
            !root_refusal(Some(0), "da\u{1b}[2Jna")
                .unwrap()
                .contains('\u{1b}')
        );
        assert_eq!(root_refusal(Some(1000), "dana"), None);
        assert_eq!(root_refusal(None, "dana"), None);
    }

    /// The guest path's own hello, as the server reads it: a connection to
    /// another account's sessions never offers the control calls, images or
    /// anything else outside what a guest is offered.
    #[test]
    fn a_guest_connection_never_offers_the_control_calls_or_images() {
        use crabitty_session_proto::msg::ControlMsg;
        use crabitty_session_proto::{Decoder, Limits, Message, features};
        let dir = private();
        let base = dir.join("base");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        let socket = SharedSocket::create(&base, me()).unwrap();
        let reach: crabitty_session_client::guest::Reach = Arc::new(move |base, uid| {
            connect_shared_with(base, uid, &|_| {
                Ok(PeerCred {
                    uid: me(),
                    pid: None,
                })
            })
        });
        let c = Connector::new(&Config::default()).with_share(base, lookup(&dir), Some(reach));
        let server = std::thread::spawn(move || {
            let (mut srv, _) = socket.accept().unwrap().unwrap();
            srv.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut dec = Decoder::new(Limits::default());
            let mut buf = [0u8; 4096];
            loop {
                let n = srv.read(&mut buf).unwrap();
                assert!(n > 0, "the connection closed before its hello");
                dec.push(&buf[..n]).unwrap();
                if let Some(m) = dec.next().unwrap() {
                    return m;
                }
            }
        });
        let who = format!("#{}", me());
        // The server answers nothing: the list fails after the hello.
        assert!(c.list_of(&who).is_err());
        let Message::Control(ControlMsg::ClientHello {
            features: offered, ..
        }) = server.join().unwrap()
        else {
            panic!("the first message was not a hello")
        };
        assert_eq!(offered & features::CONTROL, 0);
        assert_eq!(offered & features::IMAGES, 0);
        assert_eq!(offered & !crabitty_session_client::FOREIGN_OFFER, 0);
        assert_ne!(offered & features::OVERVIEW, 0, "the hello is the guest's");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod host_channel_tests {
    use super::*;
    use crabitty_session_proto::msg::ErrorCode;
    use crabitty_session_transport::SshFailure;

    struct Wake;
    impl Waker for Wake {
        fn wake(&self) {}
    }

    fn product() -> &'static str {
        crabitty_brand::PRODUCT_NAME
    }

    /// The hello of a channel connection offers channels without an
    /// attachment (and every other offered bit but the control calls).
    #[test]
    fn a_host_connection_offers_channels_without_an_attachment() {
        use crabitty_session_proto::features;
        let f = hello_for(Purpose::Other).features;
        let need = features::PLUGIN_CHANNELS | features::CHANNELS_UNATTACHED;
        assert_eq!(f & need, need);
    }

    /// What a host sends waits for the window up to a bound; beyond it the
    /// channel is not read until the window took what waits.
    #[test]
    fn data_waiting_for_the_window_is_bounded() {
        let l = LinkShared::new(Arc::new(Wake));
        let mut pushed = 0;
        while l.has_room() {
            l.push(ChannelUpdate::Data(vec![0; 64 * 1024]));
            pushed += 64 * 1024;
            assert!(pushed <= MAX_QUEUED + 64 * 1024);
        }
        assert_eq!(pushed, MAX_QUEUED);
        // A close is still reported while data waits.
        l.push(ChannelUpdate::Closed {
            cause: ChannelCloseCause::Normal,
            reason: String::new(),
            kind: None,
        });
        assert_eq!(l.take().len(), 17);
        assert!(l.has_room());
    }

    /// An alias is checked as the session picker checks it, before any
    /// connection: nothing is dialled or kept for a bad one.
    #[test]
    fn a_bad_alias_is_refused_before_any_connection() {
        let c = Connector::new(&Config::default());
        for bad in ["-oProxyCommand=sh", "", "a b", "host\nname"] {
            let r = c.open_channel(Some(bad), "dev.example.d", "audit", Arc::new(Wake));
            assert_eq!(
                r.err().as_deref(),
                Some("This is not an SSH alias."),
                "{bad:?}"
            );
        }
        let long = "x".repeat(256);
        assert!(
            c.open_channel(Some(&long), "p", "n", Arc::new(Wake))
                .is_err()
        );
        assert_eq!(c.host_connections(), 0);
    }

    #[test]
    fn failures_are_one_sentence_each() {
        let p = product();
        assert_eq!(
            dial_failure(None, &ClientError::Transport(TransportError::NotRunning)),
            "The session daemon is not running."
        );
        assert_eq!(
            dial_failure(
                Some("prox1"),
                &ClientError::Transport(TransportError::Ssh(SshFailure::CommandNotFound))
            ),
            format!("prox1 has no {p} session daemon.")
        );
        // An `ssh` failure: the picker's text for that host.
        let e = ClientError::Transport(TransportError::Ssh(SshFailure::PermissionDenied));
        assert_eq!(dial_failure(Some("prox1"), &e), sentence(&text(&e)));
        assert_eq!(
            dial_failure(Some("prox1"), &e),
            "ssh failed: permission denied (no key or password was accepted)."
        );
        // The overview's host row says the picker's words.
        assert_eq!(
            overview_text(&OverviewTarget::Ssh("prox1".into()), &e),
            "Cannot list sessions: ssh failed: permission denied (no key or password was accepted)"
        );
        assert_eq!(
            open_failure(
                Some("prox1"),
                &ClientError::Daemon {
                    code: ErrorCode::Failed,
                    message: "no such plugin".into(),
                }
            ),
            "prox1 did not accept the connection: no such plugin."
        );
        assert_eq!(
            open_failure(
                None,
                &ClientError::Daemon {
                    code: ErrorCode::Failed,
                    message: "the plugin serves no such channel".into(),
                }
            ),
            "The session daemon did not accept the connection: the plugin serves no such channel."
        );
        // Cleaned: a hostile alias or reason cannot add lines.
        let s = not_accepted(Some("h\u{1b}[2Jx"), "a\nb\u{202e}c");
        assert!(
            !s.chars().any(|c| c.is_control() || c == '\u{202e}'),
            "{s:?}"
        );
        assert!(s.chars().count() <= MAX_SENTENCE + 1);
    }

    /// What a window that falls back to an ordinary window says is mapped
    /// from the text this connector gives for each failure the client can
    /// report: the client's own error types and words (the detail of a
    /// refused hello and of a start that stopped are spelled here, as the
    /// client writes them).
    #[test]
    fn the_fallback_notice_knows_each_reason_the_client_gives() {
        use crabitty_core::{FellBack, fell_back_reason};
        use crabitty_session_proto::msg::RefuseReason;
        let reason = |e: ClientError| fell_back_reason(&text(&e));
        assert_eq!(
            reason(ClientError::Transport(TransportError::NotRunning)),
            FellBack::NotStarted
        );
        assert_eq!(
            reason(ClientError::Transport(TransportError::Io(
                std::io::Error::other(
                    "the session daemon stopped while starting (exit status: 1): \
                     cannot bind"
                )
            ))),
            FellBack::NotStarted
        );
        assert_eq!(
            reason(ClientError::Unsupported(
                crabitty_session_client::window_session::NO_WINDOW_SESSIONS
            )),
            FellBack::Older
        );
        assert_eq!(
            reason(ClientError::Refused {
                reason: RefuseReason::Version,
                message: "no common protocol version (the session daemon speaks 1 \
                          to 1)"
                    .into(),
            }),
            FellBack::OtherVersion
        );
        assert_eq!(
            reason(ClientError::Refused {
                reason: RefuseReason::SavedState,
                message: "the saved-state version of the session daemon is newer: \
                          update this program"
                    .into(),
            }),
            FellBack::OtherVersion
        );
        assert_eq!(
            reason(ClientError::Refused {
                reason: RefuseReason::Forbidden,
                message: "not allowed on this transport".into(),
            }),
            FellBack::Refused
        );
        assert_eq!(
            reason(ClientError::Daemon {
                code: ErrorCode::Forbidden,
                message: "this connection may not send a window's environment".into(),
            }),
            FellBack::Refused
        );
        assert_eq!(
            reason(ClientError::Transport(TransportError::Unsafe(
                "/run/user/1000/x".into()
            ))),
            FellBack::Unsafe("/run/user/1000/x".into())
        );
        // Anything else keeps the client's words.
        assert_eq!(
            reason(ClientError::Timeout),
            FellBack::Other("the session daemon did not answer in time".into())
        );
        // A service too old to show a restored window's kept text leaves
        // the window ordinary without a notice; no other reason does.
        assert!(crabitty_core::fell_back_quietly(&text(
            &ClientError::Unsupported(crabitty_session_client::window_session::NO_KEPT_TEXT)
        )));
        assert!(!crabitty_core::fell_back_quietly(&text(
            &ClientError::Unsupported(crabitty_session_client::window_session::NO_WINDOW_SESSIONS)
        )));
    }

    /// The test daemon offers every bit, so the sentence for one without
    /// channels on unattached connections is pinned here.
    #[test]
    fn an_old_daemon_without_the_feature_gives_the_update_sentence() {
        assert_eq!(
            too_old(Some("prox1")),
            format!("{} on prox1 is too old for this; update it.", product())
        );
        assert_eq!(
            too_old(None),
            "The session daemon is older than this window; restart it."
        );
    }

    #[test]
    fn the_session_clients_close_words_map_to_causes() {
        let closed = |why: &str| {
            ClientError::Transport(TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                format!("{CLOSED_PREFIX}{why}"),
            )))
        };
        assert_eq!(close_cause(&closed("closed")), ChannelCloseCause::Normal);
        assert_eq!(
            close_cause(&closed("the plugin stopped")),
            ChannelCloseCause::PluginGone
        );
        assert_eq!(
            close_cause(&closed("a channel limit was exceeded")),
            ChannelCloseCause::Limit
        );
        assert_eq!(
            close_cause(&closed("detached")),
            ChannelCloseCause::Detached
        );
        let lost = ClientError::Transport(TransportError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "the session daemon stopped answering",
        )));
        assert_eq!(close_cause(&lost), ChannelCloseCause::LinkEnded);
        assert_eq!(
            close_reason(None, ChannelCloseCause::LinkEnded, &lost),
            "The connection to the session daemon was lost: the session daemon stopped answering."
        );
    }

    /// If the conversion were broken, a kind the transport gives would
    /// reach the plugin as another kind (or as `other`): every one of the
    /// nine keeps its name, and both sides have exactly nine.
    #[test]
    fn the_transports_kinds_reach_the_plugin_host_by_name() {
        assert_eq!(
            crabitty_session_transport::ReachKind::ALL.len(),
            ReachKind::ALL.len()
        );
        for t in crabitty_session_transport::ReachKind::ALL {
            assert_eq!(reach_kind(t).as_str(), t.as_str(), "{t:?}");
        }
    }

    /// If a failure lost its kind, a quiet search would show a host that
    /// wants a password, lacks the program or is switched off as the same
    /// thing: each way a channel to a host fails or ends has the kind the
    /// plugin API names for it, and the sentences stay as they were.
    #[test]
    fn every_way_a_host_channel_fails_or_ends_has_its_kind() {
        use crabitty_session_proto::msg::RefuseReason;
        let ssh = |f: SshFailure| ClientError::Transport(TransportError::Ssh(f));
        // `ssh` failures, through the transport's own mapping.
        for (f, k) in [
            (SshFailure::Refused, ReachKind::Offline),
            (SshFailure::TimedOut, ReachKind::Offline),
            (SshFailure::NameNotResolved, ReachKind::Offline),
            (SshFailure::PermissionDenied, ReachKind::NeedsSignIn),
            (SshFailure::HostKeyUnknown, ReachKind::HostKeyUnknown),
            (SshFailure::HostKeyChanged, ReachKind::HostKeyChanged),
            (SshFailure::CommandNotFound, ReachKind::NoProgram),
            (
                SshFailure::Other {
                    message: "x".into(),
                    exit: Some(1),
                },
                ReachKind::Other,
            ),
        ] {
            assert_eq!(dial_kind(&ssh(f.clone())), k, "{f:?}");
            // The same failure seen when an open finds the connection
            // gone keeps its kind.
            assert_eq!(open_kind(&ssh(f.clone())), k, "{f:?}");
        }
        // No daemon, a broken connection, no hello in time.
        assert_eq!(
            dial_kind(&ClientError::Transport(TransportError::NotRunning)),
            ReachKind::Offline
        );
        assert_eq!(
            dial_kind(&ClientError::Transport(TransportError::Io(
                std::io::Error::other("broken pipe")
            ))),
            ReachKind::Offline
        );
        assert_eq!(dial_kind(&ClientError::Timeout), ReachKind::Offline);
        // The daemon there too old, or refusing this peer.
        let refused = |reason| ClientError::Refused {
            reason,
            message: "m".into(),
        };
        assert_eq!(
            dial_kind(&refused(RefuseReason::Version)),
            ReachKind::TooOld
        );
        assert_eq!(
            dial_kind(&refused(RefuseReason::Forbidden)),
            ReachKind::Refused
        );
        assert_eq!(dial_kind(&refused(RefuseReason::Limit)), ReachKind::Other);
        assert_eq!(
            dial_kind(&ClientError::Transport(TransportError::Peer("uid".into()))),
            ReachKind::Refused
        );
        // The daemon's refusals of a channel, by its words.
        let daemon = |m: &str| ClientError::Daemon {
            code: ErrorCode::Failed,
            message: m.into(),
        };
        for m in NO_PLUGIN_WORDS {
            assert_eq!(open_kind(&daemon(m)), ReachKind::NoPlugin, "{m}");
        }
        for m in REFUSED_WORDS {
            assert_eq!(open_kind(&daemon(m)), ReachKind::Refused, "{m}");
        }
        assert_eq!(
            open_kind(&daemon(
                "Only a connection from this machine or over ssh can open this."
            )),
            ReachKind::Refused
        );
        assert_eq!(open_kind(&daemon("too many channels")), ReachKind::Other);
        assert_eq!(open_kind(&ClientError::Timeout), ReachKind::Other);
        // An open channel's end.
        assert_eq!(close_kind(ChannelCloseCause::LinkEnded), ReachKind::Offline);
        assert_eq!(
            close_kind(ChannelCloseCause::PluginGone),
            ReachKind::NoPlugin
        );
        for c in [
            ChannelCloseCause::Normal,
            ChannelCloseCause::Limit,
            ChannelCloseCause::Detached,
        ] {
            assert_eq!(close_kind(c), ReachKind::Other, "{c:?}");
        }
        // The sentence of the deadline names the host, cleaned.
        assert_eq!(no_answer("prox1"), "prox1 did not answer in time.");
        assert!(!no_answer("a\u{1b}[2Jb\nc").chars().any(char::is_control));
    }

    /// If a quiet dial were built as an ordinary one, it could open a
    /// password, passphrase or host-key window, or wait as long as `ssh`
    /// likes: on Linux, macOS and Windows alike it runs in batch mode with
    /// a connect timeout of four seconds, without an askpass endpoint, and
    /// loses the inherited askpass and display variables.
    #[test]
    fn a_quiet_dial_never_asks_and_gives_up_after_four_seconds() {
        let t = quiet_target("prox1", None);
        assert!(t.askpass.is_none());
        assert_eq!(t.connect_timeout, Some(4));
        for windows in [false, true] {
            let args: Vec<String> =
                crabitty_session_transport::ssh_args(&t, &SshOptions::default(), windows)
                    .unwrap()
                    .into_iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
            assert!(args.iter().any(|a| a == "BatchMode=yes"), "{args:?}");
            assert!(args.iter().any(|a| a == "ConnectTimeout=4"), "{args:?}");
            assert!(
                crabitty_session_transport::ssh_env(&t, windows)
                    .unwrap()
                    .is_empty()
            );
            assert!(!crabitty_session_transport::ssh_env_removed(&t, windows).is_empty());
        }
    }

    /// If a quiet open could be queued behind an ordinary dial in
    /// progress, it would wait on a password question it may not ask: a
    /// quiet open takes an ordinary connection only when it is up, and an
    /// ordinary open a quiet one only when it is up.
    #[test]
    fn a_quiet_open_never_waits_on_an_ordinary_dial() {
        let key = |quiet| HostKey {
            host: Some("prox1".into()),
            quiet,
        };
        assert_eq!(
            host_candidates(Some("prox1"), true),
            [(key(false), true), (key(true), false)]
        );
        assert_eq!(
            host_candidates(Some("prox1"), false),
            [(key(false), false), (key(true), true)]
        );
    }

    /// If the deadline did not close an unopened channel, or a late answer
    /// followed it, a quiet search would wait on a host that does not
    /// answer, or see a channel open after it was told it closed: the
    /// deadline closes it as `offline` once, nothing follows, and an
    /// opened channel is left alone.
    #[test]
    fn the_deadline_closes_an_unopened_channel_as_offline_and_nothing_follows() {
        let l = LinkShared::new(Arc::new(Wake));
        assert!(l.wanted());
        assert!(l.expire("prox1 did not answer in time.".into()));
        assert!(!l.wanted());
        assert!(!l.expire("again".into()), "closed twice");
        l.push(ChannelUpdate::Opened);
        l.push(ChannelUpdate::Data(b"late".to_vec()));
        let u = l.take();
        assert_eq!(u.len(), 1, "something followed the close");
        assert!(matches!(
            &u[0],
            ChannelUpdate::Closed {
                cause: ChannelCloseCause::Error,
                kind: Some(ReachKind::Offline),
                reason,
            } if reason == "prox1 did not answer in time."
        ));
        // Opened before the deadline: the deadline does nothing.
        let l = LinkShared::new(Arc::new(Wake));
        l.push(ChannelUpdate::Opened);
        assert!(!l.expire("late".into()));
        assert!(l.wanted());
        assert_eq!(l.take().len(), 1);
    }

    /// If a message over the daemon's own cap for one message ended the
    /// channel, the plugin would be told the connection was lost when it
    /// was not: such a message is dropped and the channel stays, as the
    /// window drops one over the plugin API's cap; real ends keep their
    /// causes.
    #[test]
    fn a_message_over_the_daemons_cap_is_dropped_and_the_channel_stays() {
        let big = ClientError::Protocol(crabitty_session_proto::ProtoError::TooLarge {
            what: "channel message",
            limit: 1024,
        });
        assert_eq!(send_failure(&big), None);
        let lost = ClientError::Transport(TransportError::Io(std::io::Error::other(
            "the session daemon stopped answering",
        )));
        assert_eq!(send_failure(&lost), Some(ChannelCloseCause::LinkEnded));
        let gone = ClientError::Transport(TransportError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            format!("{CLOSED_PREFIX}the plugin stopped"),
        )));
        assert_eq!(send_failure(&gone), Some(ChannelCloseCause::PluginGone));
    }

    #[cfg(target_os = "linux")]
    fn closed(link: &dyn ChannelLink) -> (ChannelCloseCause, String) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            for u in link.take_updates() {
                if let ChannelUpdate::Closed { cause, reason, .. } = u {
                    return (cause, reason);
                }
            }
            assert!(Instant::now() < end, "the channel never closed");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// No daemon runs: the channel fails with the one sentence, the
    /// executable that would start one is never run, and the connection's
    /// thread leaves.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_local_daemon_is_never_started_for_a_channel() {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        let dir = std::env::temp_dir().join(format!("hostch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let marker = dir.join("started");
        let starter = dir.join("starter");
        std::fs::write(
            &starter,
            format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&starter, std::fs::Permissions::from_mode(0o700)).unwrap();
        // The socket's folder and the one above it are private, as the
        // transport requires; no daemon serves the socket.
        let app = dir.join("app");
        std::fs::DirBuilder::new().mode(0o700).create(&app).unwrap();
        let mut c = Connector::new(&Config::default()).with_endpoint(Endpoint {
            path: app.join("sessiond.sock"),
        });
        // A connector that could start a daemon for an attach.
        c.session_binary = Some(starter);
        let link = c
            .open_channel(None, "dev.example.d", "audit", Arc::new(Wake))
            .unwrap();
        let (cause, reason) = closed(&*link);
        assert_eq!(reason, "The session daemon is not running.");
        assert_eq!(
            cause.plugin_end(false),
            crabitty_core::plugins::ChannelEnd::Refused
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(!marker.exists(), "a daemon was started");
        let end = Instant::now() + Duration::from_secs(10);
        while c.host_connections() != 0 {
            assert!(Instant::now() < end, "the connection's thread stayed");
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod made_tests {
    use super::*;
    use crabitty_session_proto::intent::Launch;
    use crabitty_sessiond::testing::TestDaemon;

    #[test]
    fn a_failed_attach_ends_the_session_made_for_it_and_only_then() {
        let ended = std::cell::Cell::new(None);
        let r: Result<(), String> = attach_or_end(
            SessionId(7),
            || Err("no".into()),
            |id| {
                ended.set(Some(id));
            },
        );
        assert_eq!(r, Err("no".into()));
        assert_eq!(ended.get(), Some(SessionId(7)));
        let ended = std::cell::Cell::new(None);
        let r = attach_or_end(SessionId(8), || Ok(5), |id| ended.set(Some(id)));
        assert_eq!(r, Ok(5));
        assert_eq!(ended.get(), None);
    }

    #[test]
    fn a_session_made_for_a_window_is_ended_when_it_is_not_used() {
        let td = TestDaemon::scripted().expect("test daemon");
        let connector = Connector::new(&Config::default()).with_endpoint(td.endpoint());
        let mut conn = connector.connection(None, false).expect("a connection");
        let layout = crabitty_core::session::one_pane_layout(80, 24, None);
        let built = conn
            .new_session_layout(layout, Some("made-1".into()), true, vec![Launch::default()])
            .expect("made");
        let other = conn
            .new_session_layout(
                crabitty_core::session::one_pane_layout(80, 24, None),
                Some("other-1".into()),
                true,
                vec![Launch::default()],
            )
            .expect("made");
        drop(conn);
        connector.end_made(built.session);
        let names: Vec<String> = connector
            .list(None)
            .expect("the list")
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, [other.name]);
    }

    #[test]
    fn the_command_lines_a_window_started_its_panes_with_are_kept_by_pane() {
        use crabitty_session_proto::ids::PaneId;
        let got = started_of(
            &[PaneId(1), PaneId(2), PaneId(3)],
            &[
                Some(vec!["htop".into()]),
                None,
                Some(vec!["make".into(), "run".into()]),
            ],
        );
        assert_eq!(
            got,
            vec![
                (PaneId(1), vec!["htop".to_owned()]),
                (PaneId(3), vec!["make".to_owned(), "run".to_owned()])
            ]
        );
    }
}

#[cfg(test)]
mod update_tests {
    //! The update button's command, how its answer is read, the timing of
    //! the next connection, the build stamp in the greeting, and what the
    //! window's link passes on of the daemon.

    use super::*;
    use crabitty_core::session::{LocalDaemon, PidProbe};

    /// Broken, this shows the update running another program than this
    /// program's own session program (on Windows: this program itself,
    /// never a build found elsewhere), with other arguments than the fixed
    /// ones, or with no window kept from popping up on Windows.
    #[test]
    fn the_update_runs_the_own_program_with_the_fixed_arguments() {
        let given = std::path::Path::new("/opt/app/lib/session-program");
        let cmd = update_command(Some(given)).expect("a command");
        #[cfg(not(windows))]
        {
            assert_eq!(cmd.program, given);
            assert_eq!(cmd.args, ["daemon", "--upgrade"]);
            assert_eq!(UNIX_UPDATE_ARGS, ["daemon", "--upgrade"]);
            assert_eq!(
                update_command(None),
                Err(crabitty_core::session::UPDATE_NO_PROGRAM.to_owned())
            );
        }
        #[cfg(windows)]
        {
            // The window's own program, whatever was found elsewhere.
            assert_eq!(cmd.program, std::env::current_exe().unwrap());
            assert_eq!(cmd.args, ["sessiond", "--upgrade"]);
            assert_eq!(WINDOWS_UPDATE_ARGS, ["sessiond", "--upgrade"]);
            assert_eq!(update_command(None).unwrap().program, cmd.program);
        }
        let p = update_process(&cmd);
        assert_eq!(p.get_program(), cmd.program.as_os_str());
        let args: Vec<&std::ffi::OsStr> = p.get_args().collect();
        assert_eq!(args, cmd.args.map(std::ffi::OsStr::new));
        // Nothing is added to the environment.
        assert_eq!(p.get_envs().count(), 0);
    }

    /// Broken, this shows a connector without its session program running
    /// something anyway, or saying nothing a person can act on.
    #[cfg(not(windows))]
    #[test]
    fn without_the_session_program_nothing_runs() {
        let c = Connector::new(&Config::default()).with_endpoint(Endpoint {
            path: std::env::temp_dir().join("no-such-socket"),
        });
        assert_eq!(
            c.update_daemon(),
            Err(crabitty_core::session::UPDATE_NO_PROGRAM.to_owned())
        );
    }

    /// Broken, this shows the update's answer or refusal shown with the
    /// program's name in front, a control or direction character reaching
    /// the window, a refusal without words, or no bound on what is read.
    #[test]
    fn the_answer_and_the_refusal_are_read_as_text() {
        let name = crabitty_brand::SESSION_BINARY_NAME;
        assert_eq!(
            update_outcome(
                true,
                format!("{name}: the session daemon was handed over to process 42\n").as_bytes(),
                b"",
                Some(0)
            ),
            Ok("the session daemon was handed over to process 42".to_owned())
        );
        // Windows' own program says it without a name.
        assert_eq!(
            update_outcome(
                true,
                b"the session daemon was handed over\r\n",
                b"",
                Some(0)
            ),
            Ok("the session daemon was handed over".to_owned())
        );
        let refusal = "The session daemon's program /opt/x is no longer there, so the session \
                       daemon cannot be updated while it runs.";
        assert_eq!(
            update_outcome(
                false,
                b"",
                format!("{name}: upgrade: {refusal}\n").as_bytes(),
                Some(1)
            ),
            Err(refusal.to_owned())
        );
        assert_eq!(
            update_outcome(
                false,
                b"",
                format!(
                    "{}: no running daemon accepts upgrades (x)\n",
                    crabitty_brand::BINARY_NAME
                )
                .as_bytes(),
                Some(1)
            ),
            Err("no running daemon accepts upgrades (x)".to_owned())
        );
        assert_eq!(
            update_outcome(false, b"", b"", Some(1)),
            Err("The update stopped without saying why (exit status 1).".to_owned())
        );
        let hostile = update_outcome(
            false,
            b"",
            format!("{name}: upgrade: a\u{1b}[2Jb\u{202e}c\nd\u{7}").as_bytes(),
            Some(1),
        )
        .unwrap_err();
        assert!(
            !hostile.chars().any(|c| c.is_control() || c == '\u{202e}'),
            "{hostile:?}"
        );
        let long = update_outcome(false, b"", &[b'x'; 100_000], Some(1)).unwrap_err();
        assert!(
            long.chars().count() <= UPDATE_SENTENCE_MAX,
            "{}",
            long.len()
        );
    }

    /// A private folder for a stand-in session program and its home and
    /// XDG folders.
    #[cfg(unix)]
    fn private(name: &str) -> PathBuf {
        use std::os::unix::fs::DirBuilderExt as _;
        let d = std::env::temp_dir().join(format!("upd-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&d)
            .unwrap();
        d
    }

    /// A stand-in session program (a shell script) in `dir` that writes
    /// its arguments to `args`, says `out` and `err` and exits with
    /// `code`.
    #[cfg(unix)]
    fn stand_in(dir: &std::path::Path, out: &str, err: &str, code: u8) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let p = dir.join("session-program");
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s' '{out}'\nprintf '%s' '{err}' >&2\nexit {code}\n",
                dir.join("args").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        p
    }

    /// The process of `cmd` with a private home and private XDG folders
    /// (a stand-in reads none, but a test never reaches the person's).
    #[cfg(unix)]
    fn isolated(cmd: &UpdateCommand, dir: &std::path::Path) -> std::process::Command {
        let mut p = update_process(cmd);
        p.env("HOME", dir);
        for v in [
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
            "XDG_RUNTIME_DIR",
        ] {
            p.env(v, dir.join(v));
        }
        p
    }

    /// Broken, this shows the stand-in session program run with other
    /// arguments than `daemon --upgrade`, its answer lost, or its refusal
    /// not passed on as it said it.
    #[cfg(unix)]
    #[test]
    fn a_stand_in_session_program_gets_exactly_the_update_arguments() {
        let name = crabitty_brand::SESSION_BINARY_NAME;
        let dir = private("ok");
        let program = stand_in(
            &dir,
            &format!("{name}: the session daemon was handed over to process 7"),
            "",
            0,
        );
        let cmd = update_command(Some(&program)).unwrap();
        assert_eq!(
            run_update(isolated(&cmd, &dir)),
            Ok("the session daemon was handed over to process 7".to_owned())
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("args")).unwrap(),
            "daemon\n--upgrade\n"
        );
        let _ = std::fs::remove_dir_all(&dir);

        let dir = private("refused");
        let refusal = "The session daemon was not updated, because it is busy. Try again.";
        let program = stand_in(&dir, "", &format!("{name}: upgrade: {refusal}"), 1);
        let cmd = update_command(Some(&program)).unwrap();
        assert_eq!(run_update(isolated(&cmd, &dir)), Err(refusal.to_owned()));
        let _ = std::fs::remove_dir_all(&dir);

        // A program that is not there: one sentence, nothing else.
        let cmd =
            update_command(Some(std::path::Path::new("/nonexistent/session-program"))).unwrap();
        let e = run_update(update_process(&cmd)).unwrap_err();
        assert!(e.contains("could not be started"), "{e}");
    }

    /// Broken, this shows `session.lost_after` read by nothing (a
    /// connection always waiting 15 s), a changed value not reaching the
    /// next connection, or a value outside its range taken as it is.
    #[test]
    fn a_changed_lost_after_reaches_the_next_connection() {
        let c = Connector::new(&Config::default());
        assert_eq!(c.timing().lost_after, Duration::from_secs(15));
        let mut changed = Config::default();
        changed.session.lost_after = crabitty_config::units::Duration::from_secs(7);
        SessionConnector::configure(&c, &changed);
        assert_eq!(c.timing().lost_after, Duration::from_secs(7));
        // The connector's other threads read the same configuration.
        assert_eq!(c.twin().timing().lost_after, Duration::from_secs(7));
        // The rest as before.
        let t = c.timing();
        let d = Timing::default();
        assert_eq!(
            (t.hello, t.request, t.ping_after),
            (d.hello, d.request, d.ping_after)
        );
        // Within the range the config file allows.
        changed.session.lost_after = crabitty_config::units::Duration::from_millis(10);
        assert_eq!(timing_of(&changed).lost_after, Duration::from_secs(5));
        changed.session.lost_after = crabitty_config::units::Duration::from_secs(9999);
        assert_eq!(timing_of(&changed).lost_after, Duration::from_secs(300));
        // A lazy connector takes a reload over what it would load.
        let lazy = Connector::lazy(&crabitty_core::LaunchOptions::default());
        changed.session.lost_after = crabitty_config::units::Duration::from_secs(42);
        SessionConnector::configure(&lazy, &changed);
        assert_eq!(lazy.timing().lost_after, Duration::from_secs(42));
        assert_eq!(
            lazy.config().session.subscribe,
            changed.session.subscribe,
            "the next attach reads the same configuration"
        );
    }

    /// Broken, this shows the window's greeting saying the bare package
    /// version (the daemon's list of clients cannot tell builds apart) or
    /// a stamp longer than the field takes.
    #[test]
    fn the_greeting_says_the_build_stamp() {
        for p in [Purpose::Window, Purpose::Guest, Purpose::Other] {
            assert_eq!(hello_for(p).app_version, crabitty_brand::VERSION_TEXT);
        }
        assert!(crabitty_brand::VERSION_TEXT.len() <= crabitty_session_proto::text::NAME_MAX);
    }

    /// What a link below the pending one says.
    struct Inner {
        daemon: Option<LocalDaemon>,
    }

    impl SessionLink for Inner {
        fn info(&self) -> SessionInfoView {
            SessionInfoView {
                name: "s".into(),
                host: String::new(),
                alias: None,
                role: Role::ReadWrite,
                view: ViewMode::Follow,
                state: ConnectionState::Connected { screen_mode: false },
                tmux: false,
            }
        }
        fn send_intent(&self, _: Intent) -> IntentId {
            IntentId(1)
        }
        fn take_updates(&self) -> Vec<SessionUpdate> {
            Vec::new()
        }
        fn report_area(&self, _: u16, _: u16, _: (u16, u16)) {}
        fn presence(&self, _: Presence) {}
        fn answer(&self, _: ClientAnswer) {}
        fn set_view(&self, _: ViewMode) {}
        fn open_channel(&self, _: &str, _: &str) -> Result<ChannelId, String> {
            Err("no".into())
        }
        fn channel_send(&self, _: ChannelId, _: Vec<u8>) {}
        fn detach(&self) {}
        fn local_daemon(&self) -> Option<LocalDaemon> {
            self.daemon.clone()
        }
        fn started_with(&self, pane: PaneId) -> Option<Vec<String>> {
            (pane == PaneId(3)).then(|| vec!["htop".to_owned()])
        }
        fn pid_probe(&self, pane: PaneId) -> PidProbe {
            PidProbe::new(move || (pane == PaneId(3)).then_some(4242))
        }
    }

    fn pending(local: bool, guest: bool) -> PendingLink {
        let p = PendingLink::new(SessionInfoView {
            name: "s".into(),
            host: String::new(),
            alias: None,
            role: Role::ReadWrite,
            view: ViewMode::Follow,
            state: ConnectionState::Connecting,
            tmux: false,
        });
        {
            let mut st = lock(&p.shared);
            st.local = local;
            st.guest_of = guest.then(|| "dana".to_owned());
        }
        p
    }

    fn said() -> LocalDaemon {
        LocalDaemon {
            epoch: 9,
            version: "0.0.0".into(),
            config_problem: Some("The session daemon could not read your config file.".into()),
        }
    }

    /// Broken, this shows a window told of a daemon over SSH, a pairing
    /// or another account's socket as if it were this account's own here
    /// (its notice's button updates the local daemon), the local daemon's
    /// state lost on the way, or a layout saved from a session window
    /// without the command lines and programs of its panes.
    #[test]
    fn the_pending_link_passes_on_only_the_local_daemon_and_the_pane_facts() {
        let p = pending(true, false);
        assert_eq!(p.local_daemon(), None, "nothing before the connection");
        assert_eq!(p.pid_probe(PaneId(3)).read(), None);
        PendingLink::connected(
            &p.shared,
            Ok(Box::new(Inner {
                daemon: Some(said()),
            })),
        );
        assert_eq!(p.local_daemon(), Some(said()));
        assert_eq!(p.started_with(PaneId(3)), Some(vec!["htop".to_owned()]));
        assert_eq!(p.started_with(PaneId(4)), None);
        assert_eq!(p.pid_probe(PaneId(3)).read(), Some(4242));
        for (local, guest) in [(false, false), (true, true), (false, true)] {
            let p = pending(local, guest);
            PendingLink::connected(
                &p.shared,
                Ok(Box::new(Inner {
                    daemon: Some(said()),
                })),
            );
            assert_eq!(p.local_daemon(), None, "local {local}, guest {guest}");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod stamp_tests {
    use super::*;
    use crabitty_sessiond::testing::{TestDaemon, TestOptions};

    struct Quiet;
    impl Waker for Quiet {
        fn wake(&self) {}
    }

    /// The window's link until it says the daemon, at most 10 s.
    fn daemon_of(link: &dyn SessionLink) -> crabitty_core::session::LocalDaemon {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let _ = link.take_updates();
            if let Some(d) = link.local_daemon() {
                return d;
            }
            assert!(Instant::now() < end, "the link never said its daemon");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Broken, this shows a session window of the local daemon not told the
    /// build the daemon says in its greeting (a test daemon says an older
    /// one here), so no window could offer the update.
    #[test]
    fn a_local_session_window_hears_the_daemons_build() {
        for (stamp, order) in [
            ("0.0.0", crabitty_brand::BuildOrder::TheirsOlder),
            (
                crabitty_brand::VERSION_TEXT,
                crabitty_brand::BuildOrder::Same,
            ),
        ] {
            let td = TestDaemon::start_with(TestOptions {
                scripted: true,
                app_version: Some(stamp.into()),
                ..TestOptions::default()
            })
            .expect("test daemon");
            let c = Connector::new(&Config::default()).with_endpoint(td.endpoint());
            let link = c
                .attach(
                    AttachTarget::Local {
                        session: Some("stamped".into()),
                        new: true,
                        launch: None,
                    },
                    Role::ReadWrite,
                    ViewMode::Follow,
                    Arc::new(Quiet),
                )
                .expect("a link");
            let d = daemon_of(&*link);
            assert_eq!(d.version, stamp);
            assert_eq!(
                crabitty_brand::compare_builds(crabitty_brand::VERSION_TEXT, &d.version),
                order
            );
            link.detach();
        }
    }
}
