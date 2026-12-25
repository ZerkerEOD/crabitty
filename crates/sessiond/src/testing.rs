//! An in-process daemon for tests (spec 23.3): a private socket in a
//! temporary directory (`<P>_SESSIOND_SOCKET`), private config, state and
//! secrets directories, the `test` channel enabled, fixture programs in
//! panes. Never the user's runtime directory, bus or keyring.
//!
//! Owner: WP-DAEMON (spec 26.3).
//!
//! # The API (kept small and stable for the packages that build on it)
//!
//! - [`TestDaemon::start`]: real panes (`/bin/sh` with shell integration
//!   off) and a socket. [`TestDaemon::scripted`]: scripted panes (no
//!   processes; the test writes their output and ends them through
//!   [`TestDaemon::scripts`]) and a socket. [`TestDaemon::start_with`]
//!   takes [`TestOptions`].
//! - [`TestDaemon::socket`] is the private endpoint (connect with
//!   `session_transport::connect_local(&td.endpoint(), Autostart::Never)`
//!   or `session-client`); [`TestDaemon::connect`] is an in-process
//!   connection that skips the transport and the hello ([`TestConn`]):
//!   control messages go straight to the actor, and what the actor sends
//!   (messages and stream instructions) comes back on a channel.
//! - [`TestDaemon::handle`] is the daemon's [`ActorHandle`] (pane table,
//!   input routing), [`TestDaemon::stop`] stops it, and dropping it does
//!   too and removes its directories.
//!
//! The socket is served by the daemon's own connection code
//! ([`crate::conn::StreamServer`]): the bridge preamble, the hello, input
//! routed past the actor, pane streams within credits, keepalives and the
//! hostile-peer caps, exactly as in the daemon.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::{Pane, PaneEvent, PaneInput, PaneLaunch, PaneSource, Waker};
use crabitty_pty::WinSize;
use crabitty_session_proto::features;
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::msg::{ClientKind, ControlMsg, Message, Role};
use crabitty_session_transport::{Endpoint, PeerInfo, PeerKind};

use crate::DaemonError;
use crate::actor::{ActorConfig, ActorHandle, InputRefusal, Ports, Running};
use crate::clients::DaemonInfo;
use crate::limits::DaemonLimits;
use crate::msg::{ActorMsg, CloseReason, ConnId, ShutdownReason};
use crate::msg::{ConnInfo, ConnPort, StreamCmd};
use crate::panes::{PaneFactory, SpawnRequest};

/// How long the helpers wait for an answer by default.
pub const WAIT: Duration = Duration::from_secs(10);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The variable naming the skip log (`scripts/phase5/gate-skips.sh`).
#[must_use]
pub fn skip_log_variable() -> String {
    format!("{}_TEST_SKIP_LOG", crabitty_brand::ENV_PREFIX)
}

/// Says why `test` skips (a line starting `skipping:` on standard error,
/// which `scripts/phase5/exit.sh` reports as a skip) and records
/// `<test>\t<why>` in the skip log when `<ENV_PREFIX>_TEST_SKIP_LOG` names
/// one, so the gate lists every skipped test at its end
/// (`scripts/phase5/gate-skips.sh`).
pub fn skip(test: &str, why: &str) {
    eprintln!("skipping: {test}: {why}");
    if let Some(p) = std::env::var_os(skip_log_variable()) {
        use std::io::Write as _;
        let line = format!("{test}\t{}\n", why.replace(['\n', '\t'], " "));
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

/// Options of a test daemon.
#[derive(Clone)]
pub struct TestOptions {
    /// Scripted panes instead of processes.
    pub scripted: bool,
    /// Serve the private socket.
    pub listen: bool,
    /// Extra configuration (TOML), appended to the test defaults, which
    /// set `shell.program` and `shell_integration.enabled` as dotted keys
    /// (so add `shell.*` keys the same way, not as a `[shell]` table).
    pub config_toml: String,
    /// Limits (`None`: the defaults of spec 4.5).
    pub limits: Option<DaemonLimits>,
    /// Size policy of new sessions (`None`: `smallest`).
    pub policy: Option<SizePolicy>,
    /// Idle exit (`None`: never).
    pub exit_when_idle: Option<Duration>,
    /// Timer granularity.
    pub tick: Duration,
    /// How long after input the panes' folders are read again (`None`:
    /// the daemon's interval, a minute).
    pub folder_check: Option<Duration>,
    /// The other packages' services.
    pub ports: Ports,
    /// Run the daemon's own services instead of `ports` (the event bus
    /// with `test` channels, the layout files and access log, dormant
    /// sessions, the plugin host), as `run_daemon` builds them, with an
    /// in-memory key store.
    pub services: bool,
    /// Reuse this root (config, state, socket) instead of a fresh one; it
    /// is left in place when the daemon stops (a restart test).
    pub root: Option<PathBuf>,
    /// With [`services`](Self::services): the plugin tool (sandbox
    /// launcher of service plugins, compiler) instead of the one beside
    /// the executable, which a test binary does not have; see
    /// [`built_binary`].
    pub plugin_tool: Option<PathBuf>,
    /// With [`services`](Self::services): `~` of service plugins (never
    /// the user's home in a test); brokered programs get no agent socket.
    pub plugin_service_home: Option<PathBuf>,
    /// With [`services`](Self::services): the bundled plugin directory
    /// (`<dir>/<plugin id>/plugin.toml`, as the staging script lays it
    /// out beside the executables).
    pub plugin_bundled: Option<PathBuf>,
    /// With [`services`](Self::services): compiles plugin components
    /// ahead of time instead of the plugin tool beside the executable
    /// (a test builds no workspace binaries; it compiles in process).
    /// Install plugins under `<root>/data/plugins` before starting.
    pub plugin_compiler: Option<Arc<dyn crabitty_plugin_host::seams::Compiler>>,
    /// `[tmux]` for adoption (spec 11.1); tests set a spawner serving the
    /// scripted fake (`tmux::fake`).
    pub tmux: crate::tmux::adopt::TmuxSettings,
    /// Phase 6 (supporter-services spec 23.3): a loopback TLS endpoint
    /// (`127.0.0.1:0` picks a port). Named `tls_listen` because `listen`
    /// is the private socket's switch (spec 27.2.1 amended).
    pub tls_listen: Option<std::net::SocketAddr>,
    /// Phase 6: a broker to register with (a local Go broker in tests).
    pub broker_url: Option<String>,
    /// Phase 6: a pre-filled device registry.
    pub devices: Vec<crabitty_pairing::DeviceEntry>,
    /// Phase 6: the device identity the local daemon holds (13.2).
    pub device_key: Option<Arc<dyn crabitty_crypto::KeySigner>>,
    /// Phase 6: the listener's bounds with [`tls_listen`](Self::tls_listen)
    /// (`None`: spec 6.3's; a test that pairs more than 5 times a minute
    /// from loopback raises the unpaired rate).
    pub net_limits: Option<crate::listen::NetLimits>,
    /// Phase 6 (EXIT6), with [`services`](Self::services): the plugin
    /// tool whose `net-fetch` helper makes the relay agent's, the grant
    /// agent's and (without [`sync_exchanges`](Self::sync_exchanges)) the
    /// sync agent's exchanges, as in the daemon; see [`built_binary`].
    /// `None`: no helper (no exchange reaches the network). The same tool
    /// shows desktop notifications without a client, so a test that sets it
    /// turns the default rules off (`notify.default_rules = false`).
    pub helper: Option<PathBuf>,
    /// Phase 6 (EXIT6): the sync agent's network (in-process exchanges, or
    /// a loopback HTTP client for a Go sync server); `None`: the helper's.
    pub sync_exchanges: Option<Arc<dyn crate::relay::exchange::Exchanges>>,
    /// Phase 6 (EXIT6): the sync agent's grants; `None`: the grant
    /// agent's device-subject sync grant, as in the daemon.
    pub sync_grants: Option<Arc<dyn crate::sync::SyncGrants>>,
    /// Phase 6: the grant agent's network (`None`: the relay agent's
    /// exchanges, so the [`helper`](Self::helper)'s or none; exit tests pass
    /// in-process exchanges to the Go services).
    pub service_exchanges: Option<Arc<dyn crate::relay::exchange::Exchanges>>,
    /// With [`services`](Self::services): the plugin host's factory
    /// instead of the platform's (a scripted host that asks for grants,
    /// supporter-services 13.3).
    pub plugin_factory: Option<Arc<dyn crabitty_core::plugins::BridgeFactory>>,
    /// With [`services`](Self::services): the device registry's wall clock
    /// (Unix ms) instead of the system's, so a test can let the daemon key
    /// rotation window (7.7, 30 days) run out.
    pub device_clock: Option<crate::devices::WallClock>,
    /// Linux, macOS and Windows, with real panes (not
    /// [`scripted`](Self::scripted)): serve the window hand-over endpoint
    /// beside the private socket (`upgrade::adopt_path`; a pipe on
    /// Windows) and start panes that can take over a window's programs, as
    /// `run_daemon` does. Ignored elsewhere.
    pub handover: bool,
    /// A shorter wait of the control calls for the access log. Only the
    /// tests of this crate have it.
    #[cfg(test)]
    pub(crate) control_waits: Option<crate::control::TestWaits>,
    /// Linux: serve the shared socket for other accounts under this base
    /// folder (never the real `/tmp`), with `share_resolver` for the names
    /// (`None`: every name is unknown). Without it the daemon has no
    /// shared socket; [`TestDaemon::connect_guest`] works either way.
    pub share_base: Option<PathBuf>,
    /// How the sharing list's names are resolved with `share_base`.
    pub share_resolver: Option<crate::sharing::Resolver>,
    /// The actor's run-time rules of a root service (tmux adoption and
    /// relay requests refused), without being root. Nothing else of a root service changes.
    pub as_root: bool,
    /// The build stamp the daemon says in its greeting instead of this
    /// build's (`crabitty_brand::VERSION_TEXT`): a client's test of an
    /// older, newer or other build.
    pub app_version: Option<String>,
}

impl Default for TestOptions {
    fn default() -> Self {
        Self {
            scripted: false,
            listen: true,
            config_toml: String::new(),
            limits: None,
            policy: None,
            exit_when_idle: None,
            // Long, so a timer that needs the tick (not an event or its
            // deadline) shows up as a slow test (spec 22 idle budget).
            tick: Duration::from_secs(5),
            folder_check: None,
            ports: Ports::default(),
            services: false,
            root: None,
            plugin_tool: None,
            plugin_service_home: None,
            plugin_bundled: None,
            plugin_compiler: None,
            tmux: crate::tmux::adopt::TmuxSettings::default(),
            tls_listen: None,
            broker_url: None,
            devices: Vec::new(),
            device_key: None,
            net_limits: None,
            helper: None,
            sync_exchanges: None,
            sync_grants: None,
            service_exchanges: None,
            plugin_factory: None,
            device_clock: None,
            handover: false,
            #[cfg(test)]
            control_waits: None,
            share_base: None,
            share_resolver: None,
            as_root: false,
            app_version: None,
        }
    }
}

/// A scripted device (supporter-services spec 23.3: `client_kind = Mobile`
/// or `Gui`) with its own key store and device identity, to pair, dial,
/// attach, register pushes and run sync against a [`TestDaemon`]. WP-0
/// gives it its identity and key store; WP-DEVICES and the later packages
/// add the operations.
pub struct TestDevice {
    /// The client kind it says in its hellos.
    pub kind: crabitty_session_proto::msg::ClientKind,
    /// Its device identity.
    pub key: Arc<crabitty_crypto::Identity>,
    /// Its own key store.
    pub store: Arc<crabitty_crypto::MemoryKeyStore>,
}

impl TestDevice {
    /// A device with a fresh identity and an empty key store.
    pub fn new(kind: crabitty_session_proto::msg::ClientKind) -> Result<Self, String> {
        Ok(Self {
            kind,
            key: Arc::new(crabitty_crypto::Identity::generate().map_err(|e| e.to_string())?),
            store: Arc::new(crabitty_crypto::MemoryKeyStore::default()),
        })
    }
}

impl std::fmt::Debug for TestDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestDevice")
            .field("kind", &self.kind)
            .field("key_id", &self.key.key_id().hex())
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for TestOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestOptions")
            .field("scripted", &self.scripted)
            .field("listen", &self.listen)
            .finish_non_exhaustive()
    }
}

/// A running test daemon; dropping it stops the daemon and removes its
/// directories.
#[derive(Debug)]
pub struct TestDaemon {
    /// The daemon's socket.
    pub socket: PathBuf,
    /// The temporary root (config, state, secrets, runtime).
    pub root: PathBuf,
    running: Option<Running>,
    handle: ActorHandle,
    scripts: ScriptPanes,
    services: Option<crate::actor::Services>,
    ports: Ports,
    keep_root: bool,
    /// The configuration watcher (with `services`).
    watcher: Option<crabitty_config::Watcher>,
    /// Phase 6: the loopback TLS listener and the key it presents (with
    /// [`TestOptions::tls_listen`]).
    tls: Option<TlsEndpoint>,
    /// The window hand-over endpoint (with [`TestOptions::handover`]).
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    adopt: Option<crate::upgrade::adopt::Server>,
    /// The shared socket's service (with [`TestOptions::share_base`]).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    share: Option<Arc<crate::sharing::ShareService>>,
    /// The entries [`TestDaemon::connect_guest`] added to the sharing list,
    /// and the next uid it gives out.
    guests: Mutex<(Vec<crabitty_config::sharing::ResolvedAccount>, u32)>,
}

/// The loopback TLS listener of a test daemon and the key it presents.
struct TlsEndpoint(
    Arc<crate::listen::Listen>,
    Arc<dyn crabitty_crypto::KeySigner>,
);

impl std::fmt::Debug for TlsEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TlsEndpoint")
            .field(&self.0)
            .finish_non_exhaustive()
    }
}

/// A fresh private directory for a test daemon (mode 0700, short enough
/// for a socket path); [`TestOptions::root`] takes one.
pub fn private_root() -> std::io::Result<PathBuf> {
    static N: AtomicUsize = AtomicUsize::new(0);
    let mut b = [0u8; 4];
    getrandom::getrandom(&mut b).map_err(|e| std::io::Error::other(e.to_string()))?;
    // Short: a socket address holds at most 107 bytes (103 on macOS).
    // Root: a daemon started as root refuses a folder that other accounts
    // can change or that is reached through a link, which rules out the
    // temporary folder on every system (two runs on macOS showed both
    // refusals). Root's own home is neither, so the folder is made there.
    let base = if cfg!(unix) && crate::hardening::current_euid() == Some(0) {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .and_then(|h| h.canonicalize().ok())
            .unwrap_or_else(|| {
                PathBuf::from(if cfg!(target_os = "macos") {
                    "/private/var/root"
                } else {
                    "/root"
                })
            })
    } else if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let p = base.join(format!(
        "sdt-{}-{}-{:08x}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed),
        u32::from_le_bytes(b)
    ));
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut d = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        d.mode(0o700);
    }
    d.create(&p)?;
    Ok(p)
}

/// The private endpoint of a test root: a socket inside it (Unix), or a
/// pipe named after it (Windows, where an endpoint is a pipe name under
/// `\\.\pipe\`, never a file path; spec 4.1).
fn test_endpoint_path(root: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let unique = root
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        PathBuf::from(format!(
            r"\\.\pipe\{}-{}-{unique}",
            crabitty_brand::DIR_NAME,
            crabitty_brand::SESSION_SOCKET_NAME
        ))
    }
    #[cfg(not(windows))]
    {
        root.join(crabitty_brand::DIR_NAME)
            .join(format!("{}.sock", crabitty_brand::SESSION_SOCKET_NAME))
    }
}

impl TestDaemon {
    /// Starts a daemon with real panes (`/bin/sh`, shell integration off)
    /// in a fresh temporary directory.
    pub fn start() -> Result<Self, DaemonError> {
        Self::start_with(TestOptions::default())
    }

    /// Starts a daemon with scripted panes (see [`ScriptPanes`]).
    pub fn scripted() -> Result<Self, DaemonError> {
        Self::start_with(TestOptions {
            scripted: true,
            ..TestOptions::default()
        })
    }

    /// Starts a daemon with these options.
    pub fn start_with(o: TestOptions) -> Result<Self, DaemonError> {
        let keep_root = o.root.is_some();
        let root = match o.root.clone() {
            Some(r) => r,
            None => private_root().map_err(|e| DaemonError::Failed(e.to_string()))?,
        };
        let state = root.join("state");
        crate::hardening::check_daemon_dirs(&state)?;
        let config_path = root.join("config.toml");
        // Dotted keys, so `config_toml` may add `shell.*` keys of its own.
        let toml = format!(
            "shell.program = \"/bin/sh\"\nshell_integration.enabled = false\n{}\n",
            o.config_toml
        );
        std::fs::write(&config_path, toml).map_err(|e| DaemonError::Failed(e.to_string()))?;
        let sources = crabitty_config::Sources {
            user: Some(config_path),
            ..crabitty_config::Sources::default()
        };
        let startup = crabitty_core::Startup::load_from(sources.clone(), None);
        if !startup.load_ok {
            return Err(DaemonError::Failed(format!(
                "test config: {:?}",
                startup.diagnostics
            )));
        }
        let socket = test_endpoint_path(&root);
        let endpoint = Endpoint {
            path: socket.clone(),
        };
        let listener = if o.listen {
            Some(
                crabitty_session_transport::Listener::bind(&endpoint)
                    .map_err(DaemonError::Transport)?,
            )
        } else {
            None
        };
        // As `run_daemon`: the configuration's `[sessiond.limits]`.
        let limits = o.limits.unwrap_or_else(|| {
            DaemonLimits::from_config(
                &startup.config.sessiond.limits,
                startup.config.sessiond.output_ring.as_bytes(),
            )
        });
        let control =
            crate::control::ControlSettings::from_config(&startup.config.sessiond.control);
        #[cfg(test)]
        let control = crate::control::ControlSettings {
            test_waits: o.control_waits,
            ..control
        };
        let cfg = ActorConfig {
            limits,
            policy: o.policy.unwrap_or(SizePolicy::Smallest),
            exit_when_idle: o.exit_when_idle,
            tick: o.tick,
            folder_check: o.folder_check.unwrap_or(crate::actor::FOLDER_CHECK),
            rules: crabitty_core::session_layout::LayoutRules::default(),
            on_exit: startup.config.shell.on_exit,
            resurrect: startup.config.sessiond.resurrect,
            tmux: o.tmux.clone(),
            control,
            owner: "alex".into(),
            root: o.as_root,
            status_commands: startup.config.sessiond.status_command.clone(),
            socket: socket.clone(),
            info: DaemonInfo {
                epoch: crate::actor::random_epoch(),
                app_version: o
                    .app_version
                    .clone()
                    .unwrap_or_else(|| crabitty_brand::VERSION_TEXT.into()),
                host_label: "test-host".into(),
                // As `run_daemon`: the identity's key id the relay state
                // file records.
                key_id: crate::relay::cached_key_id(&state.join(crate::persist::SESSIOND_DIR)),
                limits: limits.summary(),
            },
        };
        let scripts = ScriptPanes::default();
        let startup_config = startup.config.clone();
        let late = Arc::new(std::sync::OnceLock::new());
        let (ports, services) = if o.services {
            let dirs = crabitty_config::dirs::AppDirs {
                data: root.join("data"),
                state: state.clone(),
                cache: root.join("cache"),
                config: root.clone(),
                bundled: o.plugin_bundled.clone(),
                runtime: None,
            };
            let key_store: Arc<dyn crabitty_crypto::KeyStore> =
                Arc::new(crabitty_crypto::MemoryKeyStore::default());
            // Phase 6 (23.3): a pre-filled device registry.
            if !o.devices.is_empty() {
                let reg = crabitty_pairing::Registry {
                    devices: o.devices.clone(),
                    ..crabitty_pairing::Registry::default()
                };
                let dir = state.join(crate::persist::SESSIOND_DIR);
                crate::persist::ensure_private_dir(&dir)
                    .map_err(|e| DaemonError::Failed(e.to_string()))?;
                reg.save(&dir.join(crate::devices::DEVICES_FILE))
                    .map_err(|e| DaemonError::Failed(e.to_string()))?;
            }
            let (p, s) = crate::actor::daemon_ports(
                &dirs,
                &startup_config,
                &cfg,
                Some(key_store),
                &late,
                &crate::actor::PortOptions {
                    helper: o.helper.clone(),
                    test_channels: Some(true),
                    plugin_compiler: o.plugin_compiler.clone(),
                    plugin_tool: o.plugin_tool.clone(),
                    plugin_service_home: o.plugin_service_home.clone(),
                    device_key: o.device_key.clone(),
                    net_limits: o.net_limits,
                    // The test's own private config file: the sync agent
                    // and the managed rules read it (sync stays off unless
                    // the test's config enables it).
                    sources: Some(sources.clone()),
                    sync_exchanges: o.sync_exchanges.clone(),
                    sync_grants: o.sync_grants.clone(),
                    service_exchanges: o.service_exchanges.clone(),
                    plugin_factory: o.plugin_factory.clone(),
                    device_clock: o.device_clock.clone(),
                },
            )?;
            (p, Some(s))
        } else {
            (o.ports, None)
        };
        let kept = ports.clone();
        // The window hand-over endpoint (real panes): the factory
        // `run_daemon` uses, whose table the endpoint fills.
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let handover = (o.handover && !o.scripted)
            .then(|| (startup.clone(), crate::upgrade::pane::Adoptions::default()));
        let factory: Box<dyn PaneFactory> = if o.scripted {
            Box::new(ScriptFactory {
                image_budget: limits.image_budget,
                panes: scripts.clone(),
                monitors: startup_config
                    .profile
                    .iter()
                    .map(|(n, p)| (n.clone(), (p.monitor.activity, p.monitor.silence)))
                    .collect(),
            })
        } else {
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            let real: Box<dyn PaneFactory> = match &handover {
                Some((startup, adopted)) => Box::new(crate::upgrade::pane::UpgradeFactory::new(
                    startup.clone(),
                    Arc::new(crate::upgrade::pane::Registry::default()),
                    Arc::clone(adopted),
                )),
                None => Box::new(crate::panes::ConfigFactory::new(startup)),
            };
            #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
            let real: Box<dyn PaneFactory> = Box::new(crate::panes::ConfigFactory::new(startup));
            real
        };
        let server: Arc<dyn crate::actor::ConnServer> = Arc::new({
            let mut s = crate::actor::conn_server(&cfg, &startup_config, ports.plugins.clone());
            s.dial = ports.dial.clone();
            s
        });
        #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(unused_mut))]
        let mut ports = ports;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let share = o.share_base.clone().map(|base| {
            let resolver = o.share_resolver.clone().unwrap_or_else(|| {
                Arc::new(|a: &[crabitty_config::sharing::SharedAccount]| {
                    crabitty_config::sharing::resolve_list(a, u32::MAX, &mut |_| Ok(None))
                })
            });
            Arc::new(crate::sharing::ShareService::new(
                base,
                crate::hardening::current_euid().unwrap_or(u32::MAX),
                Arc::clone(&server),
                resolver,
            ))
        });
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(s) = &share {
            ports.share = Some(Arc::clone(s) as Arc<dyn crate::sharing::SharePort>);
        }
        let share_watch = ports.share.clone().map(crate::sharing::ShareWatch::new);
        let control_watch = crate::control::ControlWatch::default();
        // As `run_daemon`: hot reload of the services' configuration.
        let late_phase6 = services
            .as_ref()
            .map_or_else(crate::actor::Phase6Wiring::default, |s| s.phase6.clone());
        let watcher = if o.services {
            crate::actor::watch_config(
                sources,
                startup_config.clone(),
                ports.events.clone(),
                ports.relay.clone(),
                ports.services.clone(),
                &late,
                &late_phase6,
                share_watch,
                control_watch.clone(),
            )
        } else {
            None
        };
        let running = crate::actor::start(cfg, ports, factory, listener, Arc::clone(&server))
            .map_err(|e| DaemonError::Failed(e.to_string()))?;
        let handle = running.handle.clone();
        let _ = late.set(handle.clone());
        control_watch.started(&handle);
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let adopt = match handover {
            Some((startup, adopted)) => Some(
                crate::upgrade::adopt::Server::start(
                    crate::upgrade::adopt_path(&endpoint),
                    crate::upgrade::adopt::Deps {
                        handle: handle.clone(),
                        adopted,
                        startup,
                        gate: Arc::new(Mutex::new(())),
                    },
                )
                .map_err(|e| DaemonError::Failed(e.to_string()))?,
            ),
            None => None,
        };
        // Phase 6 (23.3): a loopback TLS endpoint, built directly (the
        // configuration cannot name port 0), with the daemon's registry and
        // its one identity loader.
        // Phase 6 (23.3): the broker link, registering with `broker_url`
        // (a local Go broker in tests) as `[broker]` with that tunnel URL
        // would.
        if let Some(b) = services.as_ref().and_then(|s| s.phase6.broker.clone()) {
            let mut c = startup_config.clone();
            if let Some(u) = &o.broker_url {
                c.broker.enabled = true;
                c.broker.allow_plain_private = true;
                c.services.tunnel = u.clone();
            }
            b.attach(
                Arc::new(crate::listen::ActorSink {
                    handle: handle.clone(),
                    server: Arc::clone(&server),
                }),
                &c,
            );
        }
        let tls = match o.tls_listen {
            Some(addr) => Some(Self::tls_listener(
                addr,
                &kept,
                services.as_ref(),
                &handle,
                &server,
                o.net_limits.unwrap_or_default(),
            )?),
            None => None,
        };
        Ok(Self {
            socket,
            root,
            running: Some(running),
            handle,
            scripts,
            services,
            ports: kept,
            keep_root,
            watcher,
            tls,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            adopt,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            share,
            guests: Mutex::new((Vec::new(), 60_001)),
        })
    }

    fn tls_listener(
        addr: std::net::SocketAddr,
        ports: &Ports,
        services: Option<&crate::actor::Services>,
        handle: &ActorHandle,
        server: &Arc<dyn crate::actor::ConnServer>,
        limits: crate::listen::NetLimits,
    ) -> Result<TlsEndpoint, DaemonError> {
        let devices = ports.devices.clone().ok_or_else(|| {
            DaemonError::Failed("tls_listen needs a device registry (services or ports)".into())
        })?;
        let key: Arc<dyn crabitty_crypto::KeySigner> =
            match services.and_then(|s| s.phase6.keys.clone()) {
                Some(k) => k.current(true).map_err(DaemonError::Failed)?,
                None => Arc::new(
                    crabitty_crypto::Identity::generate()
                        .map_err(|e| DaemonError::Failed(e.to_string()))?,
                ),
            };
        let access = ports.persist.clone().map(|p| {
            let sink: crate::listen::AccessSink = Arc::new(move |r| p.access(r));
            sink
        });
        let l = Arc::new(
            crate::listen::Listen::new(crate::listen::ListenDeps {
                daemon_key: Arc::clone(&key),
                devices,
                sink: Arc::new(crate::listen::ActorSink {
                    handle: handle.clone(),
                    server: Arc::clone(server),
                }),
                access,
                alert: crate::actor::auth_failed_alert(ports.events.clone(), "tls"),
                log: Arc::new(|_: &str| {}),
                limits,
                clock: Arc::new(std::time::Instant::now),
            })
            .map_err(DaemonError::Failed)?,
        );
        l.reconfigure(&crate::listen::ListenConfig {
            address: Some(addr),
            allow_public: false,
        })
        .map_err(DaemonError::Failed)?;
        if let Some(s) = services {
            let info: Arc<dyn crate::devices::ListenInfo> = l.clone();
            let _ = s.phase6.listen_info.0.set(info);
        }
        Ok(TlsEndpoint(l, key))
    }

    /// Phase 6: the loopback TLS listener's address (with
    /// [`TestOptions::tls_listen`]).
    #[must_use]
    pub fn tls_addr(&self) -> Option<std::net::SocketAddr> {
        self.tls.as_ref().and_then(|t| t.0.local_addr())
    }

    /// Phase 6: the daemon key the TLS listener presents.
    #[must_use]
    pub fn tls_key(&self) -> Option<crabitty_crypto::PublicKey> {
        self.tls.as_ref().map(|t| t.1.public())
    }

    /// Phase 6: the TLS listener (counters, live connections).
    #[must_use]
    pub fn tls_listener_ref(&self) -> Option<&crate::listen::Listen> {
        self.tls.as_ref().map(|t| &*t.0)
    }

    /// Phase 6: the device registry the daemon runs (with
    /// [`TestOptions::services`]).
    #[must_use]
    pub fn device_service(&self) -> Option<Arc<crate::devices::DeviceService>> {
        self.services
            .as_ref()
            .and_then(|s| s.phase6.devices.clone())
    }

    /// Phase 6: the daemon's wiring (its one identity loader, the broker
    /// link, the sync agent; with [`TestOptions::services`]).
    #[must_use]
    pub fn phase6(&self) -> Option<&crate::actor::Phase6Wiring> {
        self.services.as_ref().map(|s| &s.phase6)
    }

    /// The private endpoint.
    #[must_use]
    pub fn endpoint(&self) -> Endpoint {
        Endpoint {
            path: self.socket.clone(),
        }
    }

    /// The shared socket's service (with [`TestOptions::share_base`]).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[must_use]
    pub fn share(&self) -> Option<&Arc<crate::sharing::ShareService>> {
        self.share.as_ref()
    }

    /// The daemon's handle (pane table, input routing, posting messages).
    #[must_use]
    pub fn handle(&self) -> &ActorHandle {
        &self.handle
    }

    /// The scripted panes (empty for a daemon with real panes).
    #[must_use]
    pub fn scripts(&self) -> &ScriptPanes {
        &self.scripts
    }

    /// The state directory.
    #[must_use]
    pub fn state_dir(&self) -> PathBuf {
        self.root.join("state")
    }

    /// The services the daemon runs (with [`TestOptions::services`]: the
    /// event bus, the files, the plugin host).
    #[must_use]
    pub fn ports(&self) -> &Ports {
        &self.ports
    }

    /// An in-process connection of a test client (read-write ceiling, every
    /// feature).
    #[must_use]
    pub fn connect(&self) -> TestConn {
        self.connect_as(ClientKind::Test, features::OFFERED, Role::ReadWrite)
    }

    /// An in-process connection with this kind, these features and this
    /// role ceiling.
    #[must_use]
    pub fn connect_as(&self, kind: ClientKind, features: u64, ceiling: Role) -> TestConn {
        self.connect_peer(kind, features, ceiling, true)
    }

    /// [`connect_as`](Self::connect_as) with the peer's admin flag (a
    /// non-admin is a peer of another user that a bridge admitted, 6.4).
    #[must_use]
    pub fn connect_peer(
        &self,
        kind: ClientKind,
        features: u64,
        ceiling: Role,
        admin: bool,
    ) -> TestConn {
        self.connect_with(
            kind,
            features,
            PeerInfo {
                kind: PeerKind::Local,
                admin,
                pid: Some(std::process::id()),
                uid: crate::hardening::current_euid(),
                bridge_addr: None,
                device: None,
                role_ceiling: ceiling,
                scope: crabitty_session_transport::Scope::All,
                account: None,
                account_id: crate::hardening::current_euid()
                    .map(crabitty_session_transport::AccountId::Uid),
                integrity: None,
            },
        )
    }

    /// An in-process connection of a peer from another account
    /// (`PeerKind::Shared`): never an admin, with this role ceiling, and
    /// with these session names as its scope. It has the features a
    /// guest's hello ends with. Like every in-process connection it
    /// talks to the actor directly, so the checks of the connection's
    /// reader and writer are not in its path.
    ///
    /// The guest gets an account of its own (a uid from 60001 up), and an
    /// entry for it with that ceiling and those sessions is added to the
    /// sharing list in force before it comes in, as the owner's list would
    /// have it.
    #[must_use]
    pub fn connect_guest(&self, kind: ClientKind, ceiling: Role, sessions: &[&str]) -> TestConn {
        let uid = {
            let mut g = lock(&self.guests);
            let uid = g.1;
            g.1 += 1;
            g.0.push(crabitty_config::sharing::ResolvedAccount {
                user: "guest".into(),
                uid: Some(uid),
                id: Some(crabitty_config::sharing::AccountId::Uid(uid)),
                role: match ceiling {
                    Role::ReadOnly => crabitty_config::sharing::ShareRole::ReadOnly,
                    Role::ReadWrite => crabitty_config::sharing::ShareRole::ReadWrite,
                },
                sessions: Some(sessions.iter().map(|s| (*s).to_owned()).collect()),
                state: crabitty_config::sharing::AccountState::Active,
            });
            self.handle
                .post(crate::msg::ActorMsg::Sharing(crate::sharing::ListUpdate {
                    seq: crate::sharing::next_seq(),
                    refresh: false,
                    accounts: Vec::new(),
                    resolved: g.0.clone(),
                }));
            uid
        };
        self.connect_with(
            kind,
            features::OFFERED & crate::conn::GUEST_FEATURES,
            PeerInfo {
                kind: PeerKind::Shared,
                admin: false,
                pid: Some(std::process::id()),
                uid: Some(uid),
                bridge_addr: None,
                device: None,
                role_ceiling: ceiling,
                scope: crabitty_session_transport::Scope::Sessions(
                    sessions.iter().map(|s| (*s).to_owned()).collect(),
                ),
                account: Some("guest".into()),
                account_id: Some(crabitty_session_transport::AccountId::Uid(uid)),
                integrity: None,
            },
        )
    }

    /// An in-process connection of this peer.
    #[must_use]
    pub fn connect_with(&self, kind: ClientKind, features: u64, peer: PeerInfo) -> TestConn {
        let (tx, rx) = channel();
        let port = Arc::new(TestPort {
            tx: Mutex::new(tx),
            closed: AtomicBool::new(false),
            routes: Mutex::new(None),
        });
        let id = self.handle.next_conn_id();
        self.handle.register(
            id,
            ConnInfo {
                port: port.clone(),
                kind,
                features,
                conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
                saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
                peer: peer.normalized(),
                exporter: None,
            },
        );
        TestConn {
            id,
            h: self.handle.clone(),
            rx,
            port,
        }
    }

    /// Stops the daemon (as a signal does) and waits for it and its
    /// services.
    pub fn stop(mut self) -> ShutdownReason {
        drop(self.watcher.take());
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        drop(self.adopt.take());
        if let Some(TlsEndpoint(l, _)) = self.tls.take() {
            l.stop();
        }
        let r = self
            .running
            .take()
            .map_or(ShutdownReason::Signal, Running::stop);
        if let Some(s) = self.services.take() {
            // As `run_daemon`: a clean stop says `bye` to the relay.
            s.stop_relay(r != ShutdownReason::Upgrade);
            s.shutdown();
        }
        r
    }

    /// Waits until the daemon stops by itself (idle exit, `kill-server`),
    /// at most `timeout`; `None` when it did not.
    pub fn wait_stopped(&mut self, timeout: Duration) -> Option<ShutdownReason> {
        let until = Instant::now() + timeout;
        while Instant::now() < until {
            if self.handle.stopping() {
                return self.running.take().map(Running::wait);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        drop(self.watcher.take());
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        drop(self.adopt.take());
        if let Some(TlsEndpoint(l, _)) = self.tls.take() {
            l.stop();
        }
        if let Some(r) = self.running.take() {
            r.stop();
        }
        if let Some(s) = self.services.take() {
            s.shutdown();
        }
        if !self.keep_root {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

// ------------------------------------------------------- in-process client

/// What a [`TestConn`] receives.
#[derive(Clone, Debug)]
pub enum TestEvent {
    /// A message for the client.
    Msg(Message),
    /// A stream instruction for the connection's scheduler.
    Stream(StreamCmd),
    /// The actor closed the connection.
    Closed,
}

struct TestPort {
    tx: Mutex<Sender<TestEvent>>,
    closed: AtomicBool,
    /// The input routes the actor gave this connection.
    routes: Mutex<Option<crate::conn::Routes>>,
}

impl ConnPort for TestPort {
    fn set_routes(&self, r: crate::conn::Routes) {
        *lock(&self.routes) = Some(r);
    }
    fn send(&self, m: Message) -> bool {
        !self.closed.load(Ordering::Acquire) && lock(&self.tx).send(TestEvent::Msg(m)).is_ok()
    }
    fn stream(&self, c: StreamCmd) {
        if !self.closed.load(Ordering::Acquire) {
            let _ = lock(&self.tx).send(TestEvent::Stream(c));
        }
    }
    fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = lock(&self.tx).send(TestEvent::Closed);
        }
    }
}

/// An in-process connection: what a connection reader would post, without
/// a transport.
pub struct TestConn {
    /// Its connection id.
    pub id: ConnId,
    h: ActorHandle,
    rx: Receiver<TestEvent>,
    port: Arc<TestPort>,
}

impl std::fmt::Debug for TestConn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestConn").field("id", &self.id).finish()
    }
}

impl TestConn {
    /// Sends a control message to the actor.
    pub fn send(&self, c: ControlMsg) {
        self.h.post(ActorMsg::Control(self.id, c));
    }

    /// Input for a pane, routed as a connection reader routes it (spec
    /// 3.3): refused for read-only attachments and foreign panes.
    pub fn input(&self, pane: PaneId, bytes: &[u8]) -> Result<(), InputRefusal> {
        let p = self.h.input_target(self.id, pane)?;
        self.h.note_input(self.id);
        p.write(bytes.to_vec());
        Ok(())
    }

    /// Input for a pane through the sink the actor routed to this
    /// connection, as a connection's reader writes it; `false` when it has
    /// none for the pane (not attached, read-only, another session).
    pub fn type_in(&self, pane: PaneId, bytes: &[u8]) -> bool {
        let sink = lock(&self.port.routes)
            .as_ref()
            .and_then(|r| r.panes.get(&pane).cloned());
        match sink {
            Some(s) => {
                s.write(bytes.to_vec());
                true
            }
            None => false,
        }
    }

    /// The next event, waiting at most `timeout`.
    #[must_use]
    pub fn recv(&self, timeout: Duration) -> Option<TestEvent> {
        self.rx.recv_timeout(timeout).ok()
    }

    /// The next control message (stream instructions skipped), waiting at
    /// most `timeout`.
    #[must_use]
    pub fn recv_control(&self, timeout: Duration) -> Option<ControlMsg> {
        let until = Instant::now() + timeout;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left).ok()? {
                TestEvent::Msg(Message::Control(c)) => return Some(c),
                TestEvent::Closed => return None,
                _ => {}
            }
        }
    }

    /// The first control message matching `f` within [`WAIT`]; panics
    /// (listing what came) otherwise.
    pub fn expect(&self, what: &str, f: impl Fn(&ControlMsg) -> bool) -> ControlMsg {
        let until = Instant::now() + WAIT;
        let mut seen = Vec::new();
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(TestEvent::Msg(Message::Control(c))) => {
                    if f(&c) {
                        return c;
                    }
                    seen.push(format!("{c:?}"));
                }
                Ok(TestEvent::Closed) => panic!("closed while waiting for {what}; saw {seen:#?}"),
                Ok(_) => {}
                Err(_) => panic!("no {what} within {WAIT:?}; saw {seen:#?}"),
            }
        }
    }

    /// Everything received until nothing came for `quiet`.
    #[must_use]
    pub fn drain(&self, quiet: Duration) -> Vec<TestEvent> {
        let mut out = Vec::new();
        while let Ok(e) = self.rx.recv_timeout(quiet) {
            out.push(e);
        }
        out
    }

    /// The actor closed this connection (a `Closed` event arrives within
    /// `timeout`, after whatever came before it).
    #[must_use]
    pub fn closed_within(&self, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(TestEvent::Closed) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    }

    /// The transport dropped (no `Bye`): the slot stays for a resume.
    pub fn drop_transport(self) {
        self.port.closed.store(true, Ordering::Release);
        self.h.post(ActorMsg::ConnClosed(
            self.id,
            CloseReason::Io("test transport dropped".into()),
        ));
    }

    /// The client closed after `Bye { Detach }`.
    pub fn close(self) {
        self.port.closed.store(true, Ordering::Release);
        self.h.post(ActorMsg::ConnClosed(
            self.id,
            CloseReason::Bye(crabitty_session_proto::msg::ByeReason::Detach),
        ));
    }
}

// ---------------------------------------------------------- scripted panes

/// A scripted pane's program side: what was written to it, and whether it
/// was ended.
#[derive(Debug, Default)]
pub struct ScriptSource {
    written: Mutex<Vec<u8>>,
    terminated: AtomicBool,
    running: Mutex<Option<bool>>,
    sizes: Mutex<Vec<WinSize>>,
    folder: Mutex<Option<PathBuf>>,
}

impl PaneSource for ScriptSource {
    fn write(&self, bytes: Vec<u8>) {
        lock(&self.written).extend_from_slice(&bytes);
    }
    fn resize(&self, size: WinSize) {
        lock(&self.sizes).push(size);
    }
    fn terminate(&self) {
        self.terminated.store(true, Ordering::Release);
    }
    fn engine_role(&self) -> crabitty_vt_core::config::EngineRole {
        crabitty_vt_core::config::EngineRole::Owner
    }
    fn program_running(&self) -> Option<bool> {
        *lock(&self.running)
    }
    fn process_cwd(&self) -> Option<PathBuf> {
        lock(&self.folder).clone()
    }
}

struct ScriptPane {
    input: Mutex<PaneInput>,
    source: Arc<ScriptSource>,
    request: SpawnRequest,
}

/// The scripted panes of a test daemon, by pane id.
#[derive(Clone, Default)]
pub struct ScriptPanes {
    panes: Arc<Mutex<HashMap<PaneId, Arc<ScriptPane>>>>,
    order: Arc<Mutex<Vec<PaneId>>>,
    fail_next: Arc<Mutex<Option<String>>>,
    /// The next spawn gets a jobs secret, and the panes that got one.
    jobs_next: Arc<Mutex<bool>>,
    jobs: Arc<Mutex<HashMap<PaneId, String>>>,
}

impl std::fmt::Debug for ScriptPanes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptPanes")
            .field("panes", &lock(&self.order).len())
            .finish()
    }
}

impl ScriptPanes {
    fn get(&self, p: PaneId) -> Arc<ScriptPane> {
        lock(&self.panes)
            .get(&p)
            .cloned()
            .unwrap_or_else(|| panic!("no scripted pane {p:?}"))
    }

    /// Every pane started, in order (respawns included again).
    #[must_use]
    pub fn started(&self) -> Vec<PaneId> {
        lock(&self.order).clone()
    }

    /// What the daemon asked for when it started `p`.
    #[must_use]
    pub fn request(&self, p: PaneId) -> SpawnRequest {
        self.get(p).request.clone()
    }

    /// The program prints `bytes`.
    pub fn output(&self, p: PaneId, bytes: &[u8]) {
        lock(&self.get(p).input).feed(bytes);
    }

    /// The program exits with `code`.
    pub fn exit(&self, p: PaneId, code: i32) {
        let pane = self.get(p);
        let mut i = lock(&pane.input);
        i.end_of_output();
        i.post(PaneEvent::Exited(Some(crabitty_core::ExitStatus {
            code: Some(code),
            signal: None,
        })));
    }

    /// The pane's threads report a failure (what a caught panic in the
    /// engine posts, spec 4.3).
    pub fn fail(&self, p: PaneId, why: &str) {
        lock(&self.get(p).input).post(PaneEvent::Failed(why.into()));
    }

    /// Bytes written to the program (client input, replies, job text,
    /// focus reports).
    #[must_use]
    pub fn written(&self, p: PaneId) -> Vec<u8> {
        lock(&self.get(p).source.written).clone()
    }

    /// The PTY sizes the pane was given, in order.
    #[must_use]
    pub fn sizes(&self, p: PaneId) -> Vec<(u16, u16)> {
        lock(&self.get(p).source.sizes)
            .iter()
            .map(|s| (s.cols, s.rows))
            .collect()
    }

    /// The program was ended.
    #[must_use]
    pub fn terminated(&self, p: PaneId) -> bool {
        self.get(p).source.terminated.load(Ordering::Acquire)
    }

    /// What `program_running` answers for `p` (`None`: unknown).
    pub fn set_program_running(&self, p: PaneId, v: Option<bool>) {
        *lock(&self.get(p).source.running) = v;
    }

    /// The folder the operating system tells for `p`'s program (`None`:
    /// it cannot be read, as on a platform that does not tell).
    pub fn set_process_cwd(&self, p: PaneId, v: Option<PathBuf>) {
        *lock(&self.get(p).source.folder) = v;
    }

    /// The next spawn fails with this message.
    pub fn fail_next_spawn(&self, why: &str) {
        *lock(&self.fail_next) = Some(why.into());
    }

    /// The next pane started has a jobs secret, as a shell started with the
    /// bundled integration and the jobs report has.
    pub fn jobs_next_spawn(&self) {
        *lock(&self.jobs_next) = true;
    }

    /// The jobs report a shell in `p` would print: the secret and no job.
    #[must_use]
    pub fn jobs_report(&self, p: PaneId) -> Option<String> {
        lock(&self.jobs)
            .get(&p)
            .map(|t| format!("\x1b]6133;jobs;{t};\x07"))
    }
}

/// The factory of scripted panes.
struct ScriptFactory {
    /// `sessiond.limits.image_budget`, as the daemon caps its engines.
    image_budget: u64,
    panes: ScriptPanes,
    /// The configuration's profile `monitor` tables.
    monitors: BTreeMap<String, (bool, u32)>,
}

impl PaneFactory for ScriptFactory {
    fn monitor(&self, profile: Option<&str>) -> (bool, u32) {
        profile
            .and_then(|p| self.monitors.get(p).copied())
            .unwrap_or((false, 0))
    }

    fn spawn(&mut self, r: &SpawnRequest, waker: Arc<dyn Waker>) -> Result<Pane, String> {
        if let Some(why) = lock(&self.panes.fail_next).take() {
            return Err(why);
        }
        let source = Arc::new(ScriptSource::default());
        let engine = self.engine(r.launch.profile.as_deref(), r.size);
        let (mut pane, mut input) = Pane::from_source_streamed(
            crabitty_vt_core::Terminal::new(engine),
            source.clone(),
            waker,
            r.ring,
        );
        input.feed_prelude(&r.prelude);
        let jobs_token = std::mem::take(&mut *lock(&self.panes.jobs_next))
            .then(crabitty_core::jobs::JobsToken::generate)
            .flatten();
        if let Some(t) = &jobs_token {
            lock(&self.panes.jobs).insert(r.pane, t.as_str().to_owned());
        }
        pane.set_launch(PaneLaunch {
            profile: r.launch.profile.clone(),
            program: "script".into(),
            jobs_token,
            remote: r.remote.as_deref().cloned(),
            ..PaneLaunch::default()
        });
        lock(&self.panes.panes).insert(
            r.pane,
            Arc::new(ScriptPane {
                input: Mutex::new(input),
                source,
                request: r.clone(),
            }),
        );
        lock(&self.panes.order).push(r.pane);
        Ok(pane)
    }

    fn engine(&self, _profile: Option<&str>, size: (u16, u16)) -> crabitty_vt_core::Config {
        let mut e = crabitty_vt_core::Config {
            size: crabitty_vt_core::Size::new(size.0.max(1), size.1.max(1)),
            ..crabitty_vt_core::Config::default()
        };
        crate::panes::cap_images(&mut e, self.image_budget);
        e
    }
}

/// A folder written the Unix way (`/srv/app`) as an absolute folder of
/// the system the test runs on: itself on Linux and macOS, on drive `C:`
/// on Windows, written as Windows writes folders (`C:\srv\app`; a path
/// without a drive is not absolute there, and the service gives a
/// reported folder in that form). For made-up folders that are never
/// opened.
#[must_use]
pub fn abs(unix: &str) -> String {
    if cfg!(windows) {
        format!("C:{}", unix.replace('/', "\\"))
    } else {
        unix.to_owned()
    }
}

/// [`abs`] as a path.
#[must_use]
pub fn abs_path(unix: &str) -> PathBuf {
    PathBuf::from(abs(unix))
}

/// The folder report (OSC 7, no host) a shell on this system sends for
/// [`abs`]`(unix)`: `file:///srv/app`, on Windows `file:///C:/srv/app`.
#[must_use]
pub fn folder_report(unix: &str) -> String {
    format!(
        "\x1b]7;file://{}\x07",
        if cfg!(windows) {
            format!("/C:{unix}")
        } else {
            unix.to_owned()
        }
    )
}

/// Polls `f` until it is true or [`WAIT`] passes.
pub fn eventually(what: &str, f: impl Fn() -> bool) {
    let until = Instant::now() + WAIT;
    while Instant::now() < until {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("not within {WAIT:?}: {what}");
}

/// Whether a directory is gone (dropping a [`TestDaemon`] removes its
/// root).
#[must_use]
pub fn gone(p: &Path) -> bool {
    !p.exists()
}

/// A workspace executable cargo built (`name` without the platform's
/// suffix), for tests of another package (`CARGO_BIN_EXE_*` names only the
/// test's own package): the directory `<ENV_PREFIX>_TEST_BIN_DIR` names,
/// else the profile directory this test runs from (`target/<profile>/`,
/// above `deps/`), where `cargo build --workspace --bins` (`just test`)
/// puts them. `None` when it is not built: the test skips with a message.
#[must_use]
pub fn built_binary(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let var = format!("{}_TEST_BIN_DIR", crabitty_brand::ENV_PREFIX);
    if let Some(d) = std::env::var_os(var) {
        let p = PathBuf::from(d).join(&file);
        return p.is_file().then_some(p);
    }
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .skip(1)
        .take(3)
        .map(|d| d.join(&file))
        .find(|p| p.is_file())
}

/// Attach parameters of a read-write, following client of this area that
/// streams every pane (tests).
#[must_use]
pub fn attach_params(cols: u16, rows: u16) -> crabitty_session_proto::msg::AttachParams {
    use crabitty_session_proto::msg::{Area, AttachParams, Presence, Subscription, ViewMode};
    let mut token = [0u8; 16];
    let _ = getrandom::getrandom(&mut token);
    AttachParams {
        role: Role::ReadWrite,
        view: ViewMode::Follow,
        area: Area { cols, rows },
        cell_px: (8, 16),
        subscribe: Subscription::All,
        presence: Presence::default(),
        resume_token: token,
        resume: None,
    }
}

/// Every daemon process of one private endpoint, stopped when the guard
/// is dropped (also when the test fails). A daemon is found through the
/// endpoint ([`endpoint_holder`]) or told to the guard by pid
/// ([`DaemonGuard::track`]: the test's own child, the pid a live upgrade
/// names); on Linux a pid is remembered with its start time, so a reused
/// pid is never signalled (macOS: by pid alone, see [`proc_start_time`]).
/// Never found by name.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub struct DaemonGuard {
    endpoint: Endpoint,
    known: Mutex<Vec<(u32, u64)>>,
    /// When and how each known process was first learnt, with what
    /// `/proc` said of it then (printed when a check fails).
    learnt: Mutex<Vec<String>>,
    born: Instant,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl DaemonGuard {
    /// A guard for the daemons of `endpoint`.
    #[must_use]
    pub fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            known: Mutex::new(Vec::new()),
            learnt: Mutex::new(Vec::new()),
            born: Instant::now(),
        }
    }

    /// The process holding the endpoint (its daemon), remembered.
    pub fn holder(&self) -> Option<u32> {
        let p = endpoint_holder(&self.endpoint)?;
        self.learn(p, "holds the lock");
        Some(p)
    }

    /// Remembers a daemon process of this endpoint.
    pub fn track(&self, pid: u32) {
        self.learn(pid, "told");
    }

    fn learn(&self, pid: u32, how: &str) {
        if let Some(start) = proc_start_time(pid) {
            let mut k = lock(&self.known);
            if !k.contains(&(pid, start)) {
                k.push((pid, start));
                lock(&self.learnt).push(format!(
                    "{:?}: {how}: {}",
                    self.born.elapsed(),
                    proc_describe(pid)
                ));
            }
        }
    }

    /// What the guard learnt and what `/proc` says now of `left`, for a
    /// failed check.
    fn report(&self, left: &[u32]) -> String {
        let mut s = String::new();
        for p in left {
            s.push_str(&format!("\n  now: {}", proc_describe(*p)));
        }
        for l in lock(&self.learnt).iter() {
            s.push_str(&format!("\n  learnt at {l}"));
        }
        s.push_str(&format!(
            "\n  lock lines now: {:?}",
            lock_lines(&self.endpoint)
        ));
        s
    }

    /// The daemons of this endpoint still running (zombies are not).
    #[must_use]
    pub fn running(&self) -> Vec<u32> {
        let _ = self.holder();
        lock(&self.known)
            .iter()
            .filter(|(p, s)| proc_running_since(*p) == Some(*s))
            .map(|(p, _)| *p)
            .collect()
    }

    /// Stops every running daemon: `SIGTERM`, then `SIGKILL` for those
    /// still running after `grace`. Returns the pids that needed
    /// `SIGKILL`; on return none is left (as far as signals reach).
    pub fn stop(&self, grace: Duration) -> Vec<u32> {
        let signal = |p: u32, s: rustix::process::Signal| {
            if let Some(pid) = rustix::process::Pid::from_raw(p.cast_signed()) {
                let _ = rustix::process::kill_process(pid, s);
            }
        };
        let wait_gone = |until: Instant| loop {
            let left = self.running();
            if left.is_empty() || Instant::now() >= until {
                return left;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        for p in self.running() {
            signal(p, rustix::process::Signal::TERM);
        }
        let killed = wait_gone(Instant::now() + grace);
        for &p in &killed {
            signal(p, rustix::process::Signal::KILL);
        }
        let _ = wait_gone(Instant::now() + Duration::from_secs(5));
        killed
    }

    /// Stops every daemon and asserts that `SIGTERM` stopped each within
    /// `grace` and that none is left (the end of a test).
    pub fn assert_all_stop(&self, grace: Duration) {
        let killed = self.stop(grace);
        assert!(
            killed.is_empty(),
            "daemons {killed:?} ignored SIGTERM for {grace:?}{}",
            self.report(&killed)
        );
        let left = self.running();
        assert!(
            left.is_empty(),
            "daemons {left:?} are still running{}",
            self.report(&left)
        );
        assert_eq!(
            endpoint_holder(&self.endpoint),
            None,
            "the endpoint is still held"
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let killed = self.stop(Duration::from_secs(5));
        if !killed.is_empty() {
            eprintln!("daemons {killed:?} needed SIGKILL");
        }
    }
}

/// The process holding the endpoint `e`, its daemon: on Linux the holder
/// of its lock (`/proc/locks`); macOS names no lock's holder, so there it
/// is the process at the other end of a connection to the endpoint's
/// socket (`None` when nothing listens).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[must_use]
pub fn endpoint_holder(e: &Endpoint) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        crate::upgrade::run::lock_holder(e)
    }
    #[cfg(target_os = "macos")]
    {
        let s = std::os::unix::net::UnixStream::connect(&e.path).ok()?;
        crabitty_pty::handover::peer_cred(&s)
            .ok()
            .and_then(|p| p.pid)
            .filter(|&p| p > 0)
    }
}

/// macOS: whether `pid` runs (not ended), with a start time of 0: the
/// process facts the pty crate reads carry no start time, so a pid is
/// remembered alone (pids count up to 99999 there; a reuse within one test
/// is not expected).
#[cfg(target_os = "macos")]
fn proc_start_time(pid: u32) -> Option<u64> {
    crabitty_pty::process::facts(pid)
        .ok()
        .flatten()
        .filter(|f| !f.ended)
        .map(|_| 0)
}

/// macOS: as [`proc_start_time`] (a zombie cannot be read there at all).
#[cfg(target_os = "macos")]
fn proc_running_since(pid: u32) -> Option<u64> {
    proc_start_time(pid)
}

/// macOS: what the process facts say of `pid`.
#[cfg(target_os = "macos")]
fn proc_describe(pid: u32) -> String {
    match crabitty_pty::process::facts(pid) {
        Ok(Some(f)) => format!(
            "pid {pid} ended {} name {:?} parent {}",
            f.ended, f.name, f.ppid
        ),
        Ok(None) => format!("pid {pid}: no such process"),
        Err(e) => format!("pid {pid}: {e}"),
    }
}

/// macOS lists no lock's holder.
#[cfg(target_os = "macos")]
fn lock_lines(_e: &Endpoint) -> Vec<String> {
    vec!["no lock listing on this system".into()]
}

/// `/proc/<pid>/stat` after the command name.
#[cfg(target_os = "linux")]
fn proc_stat_tail(pid: u32) -> Option<String> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(s.rsplit_once(')')?.1.to_owned())
}

/// A process's start time (field 22 of `/proc/<pid>/stat`).
#[cfg(target_os = "linux")]
fn proc_start_time(pid: u32) -> Option<u64> {
    // Fields after the name start at field 3 (state).
    proc_stat_tail(pid)?
        .split_whitespace()
        .nth(22 - 3)?
        .parse()
        .ok()
}

/// The lines of `/proc/locks` about the endpoint's lock file.
#[cfg(target_os = "linux")]
fn lock_lines(e: &Endpoint) -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
    let Ok(m) = std::fs::metadata(e.path.with_extension("lock")) else {
        return vec!["no lock file".into()];
    };
    let tail = format!(":{} ", m.ino());
    std::fs::read_to_string("/proc/locks")
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(&tail))
        .map(str::to_owned)
        .collect()
}

/// A process as `/proc` shows it: pid, state, parent, start time, the
/// command line, and the parent's command line.
#[cfg(target_os = "linux")]
fn proc_describe(pid: u32) -> String {
    let cmdline = |p: &str| {
        std::fs::read(format!("/proc/{p}/cmdline")).map_or_else(
            |e| format!("<{e}>"),
            |b| {
                String::from_utf8_lossy(&b)
                    .replace('\0', " ")
                    .trim()
                    .to_owned()
            },
        )
    };
    let tail = proc_stat_tail(pid).unwrap_or_default();
    let f: Vec<&str> = tail.split_whitespace().collect();
    let (state, ppid, start) = (
        f.first().copied().unwrap_or("?"),
        f.get(1).copied().unwrap_or("?"),
        f.get(22 - 3).copied().unwrap_or("?"),
    );
    format!(
        "pid {pid} state {state} start {start} [{}] parent {ppid} [{}]",
        cmdline(&pid.to_string()),
        cmdline(ppid)
    )
}

/// The start time of a process that runs (not a zombie), from one read
/// of `/proc/<pid>/stat`. Its state and start time are never read apart: a
/// zombie reaped between two reads (a daemon whose parent ended is reaped
/// by whoever adopted it, at any moment) was once counted as running.
#[cfg(target_os = "linux")]
fn proc_running_since(pid: u32) -> Option<u64> {
    let tail = proc_stat_tail(pid)?;
    if tail.trim_start().starts_with(['Z', 'X']) {
        return None;
    }
    tail.split_whitespace().nth(22 - 3)?.parse().ok()
}

/// The daemon's behaviour, end to end through the actor (spec 23.3; the
/// tests of WP-DAEMON's row in 26.3).
#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_session_proto::ids::{ClientId, SessionId, TabId};
    use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch};
    use crabitty_session_proto::layout::LayoutDoc;
    use crabitty_session_proto::msg::{
        Area, ByeReason, ErrorCode, GoneReason, Presence, Resume, SessionTarget, ViewMode,
    };

    const Q: Duration = Duration::from_millis(150);

    fn scripted() -> TestDaemon {
        TestDaemon::scripted().unwrap()
    }

    fn with(o: TestOptions) -> TestDaemon {
        TestDaemon::start_with(TestOptions {
            scripted: true,
            listen: false,
            ..o
        })
        .unwrap()
    }

    fn new_detached(c: &TestConn, name: Option<&str>) -> (SessionId, String) {
        c.send(ControlMsg::NewSession {
            name: name.map(str::to_owned),
            launch: Launch::default(),
            size: Some(Area { cols: 80, rows: 24 }),
            attach: None,
        });
        match c.expect("Created", |m| {
            matches!(m, ControlMsg::Created { .. } | ControlMsg::Error { .. })
        }) {
            ControlMsg::Created { session, name } => (session, name),
            other => panic!("{other:?}"),
        }
    }

    struct Attached {
        session: SessionId,
        client: ClientId,
        doc: LayoutDoc,
    }

    fn attached(c: &TestConn) -> Attached {
        match c.expect("Attached", |m| {
            matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
        }) {
            ControlMsg::Attached {
                session,
                client_id,
                layout,
                ..
            } => Attached {
                session,
                client: client_id,
                doc: layout,
            },
            other => panic!("{other:?}"),
        }
    }

    fn attach(
        c: &TestConn,
        target: &str,
        p: crabitty_session_proto::msg::AttachParams,
    ) -> Attached {
        c.send(ControlMsg::Attach {
            target: SessionTarget::Name(target.into()),
            params: p,
        });
        attached(c)
    }

    fn new_attached(c: &TestConn, name: &str, cols: u16, rows: u16) -> Attached {
        c.send(ControlMsg::NewSession {
            name: Some(name.into()),
            launch: Launch::default(),
            size: None,
            attach: Some(attach_params(cols, rows)),
        });
        attached(c)
    }

    fn first_pane(d: &LayoutDoc) -> PaneId {
        d.panes[0].pane
    }

    fn intent(c: &TestConn, id: u64, i: Intent) -> IntentOutcome {
        c.send(ControlMsg::Intent {
            id,
            rev: 0,
            intent: i,
        });
        match c.expect(
            "IntentResult",
            |m| matches!(m, ControlMsg::IntentResult { id: x, .. } if *x == id),
        ) {
            ControlMsg::IntentResult { outcome, .. } => outcome,
            _ => unreachable!(),
        }
    }

    fn layout_update(c: &TestConn) -> LayoutDoc {
        match c.expect("LayoutUpdate", |m| {
            matches!(m, ControlMsg::LayoutUpdate { .. })
        }) {
            ControlMsg::LayoutUpdate { doc } => doc,
            _ => unreachable!(),
        }
    }

    fn list(c: &TestConn) -> Vec<crabitty_session_proto::msg::SessionInfo> {
        c.send(ControlMsg::ListSessions { dormant: false });
        match c.expect("SessionList", |m| {
            matches!(m, ControlMsg::SessionList { .. })
        }) {
            ControlMsg::SessionList { sessions } => sessions,
            _ => unreachable!(),
        }
    }

    fn error_code(c: &TestConn) -> ErrorCode {
        match c.expect("Error", |m| matches!(m, ControlMsg::Error { .. })) {
            ControlMsg::Error { code, .. } => code,
            _ => unreachable!(),
        }
    }

    #[test]
    fn sessions_names_and_targets() {
        let td = scripted();
        let c = td.connect();
        assert_eq!(new_detached(&c, None).1, "0");
        assert_eq!(new_detached(&c, None).1, "1");
        let (work, _) = new_detached(&c, Some("work"));
        new_detached(&c, Some("workshop"));
        // A name in use; a bad name.
        c.send(ControlMsg::NewSession {
            name: Some("work".into()),
            launch: Launch::default(),
            size: None,
            attach: None,
        });
        assert_eq!(error_code(&c), ErrorCode::Exists);
        c.send(ControlMsg::NewSession {
            name: Some("a b".into()),
            launch: Launch::default(),
            size: None,
            attach: None,
        });
        assert_eq!(error_code(&c), ErrorCode::Invalid);
        let names: Vec<String> = list(&c).into_iter().map(|s| s.name).collect();
        assert_eq!(names.len(), 4);
        for n in ["0", "1", "work", "workshop"] {
            assert!(names.contains(&n.to_string()), "{names:?}");
        }
        // Exact name; unique prefix; ambiguous prefix lists candidates.
        let a = attach(&c, "work", attach_params(80, 24));
        assert_eq!(a.session, work);
        let c2 = td.connect();
        assert!(attach(&c2, "works", attach_params(80, 24)).doc.name == "workshop");
        let c3 = td.connect();
        c3.send(ControlMsg::Attach {
            target: SessionTarget::Name("wo".into()),
            params: attach_params(80, 24),
        });
        match c3.expect("Error", |m| matches!(m, ControlMsg::Error { .. })) {
            ControlMsg::Error { code, message, .. } => {
                assert_eq!(code, ErrorCode::NotFound);
                assert!(message.contains("work, workshop"), "{message}");
            }
            _ => unreachable!(),
        }
        // Most recent: the last attached.
        c3.send(ControlMsg::Attach {
            target: SessionTarget::MostRecent,
            params: attach_params(80, 24),
        });
        assert_eq!(attached(&c3).doc.name, "workshop");
        // Rename, then kill.
        c.send(ControlMsg::RenameSession {
            target: SessionTarget::Name("0".into()),
            name: "zero".into(),
        });
        c.expect("Done", |m| matches!(m, ControlMsg::Done));
        let c4 = td.connect();
        c4.send(ControlMsg::KillSession {
            target: SessionTarget::Name("zero".into()),
        });
        c4.expect("Done", |m| matches!(m, ControlMsg::Done));
        assert!(!list(&c4).iter().any(|s| s.name == "zero"));
    }

    #[test]
    fn panes_get_the_session_environment() {
        let td = scripted();
        let c = td.connect();
        let a = new_attached(&c, "env", 100, 30);
        let p = first_pane(&a.doc);
        let r = td.scripts().request(p);
        assert_eq!(r.session, a.session);
        assert_eq!(r.session_env.socket, td.socket);
        assert_eq!(r.session_env.session, a.session.0);
        assert_eq!(r.session_env.epoch, td.handle().info().epoch);
        assert_eq!(r.pane, p);
        assert_eq!(r.size, (100, 30));
    }

    #[test]
    fn intents_are_applied_and_broadcast() {
        let td = scripted();
        let a_conn = td.connect();
        let a = new_attached(&a_conn, "s", 80, 24);
        let b_conn = td.connect();
        attach(&b_conn, "s", attach_params(80, 24));
        let p = first_pane(&a.doc);
        let out = intent(
            &a_conn,
            1,
            Intent::Split {
                pane: p,
                axis: Axis::Horizontal,
                launch: Launch::default(),
            },
        );
        let IntentOutcome::Applied { rev } = out else {
            panic!("{out:?}")
        };
        let doc = layout_update(&a_conn);
        assert_eq!(doc.rev, rev);
        assert_eq!(doc.panes.len(), 2);
        // The other client gets the same document.
        let doc_b = layout_update(&b_conn);
        assert_eq!(doc_b.rev, rev);
        assert_eq!(doc_b.tabs, doc.tabs);
        // Metadata and a stream for the new pane.
        let new = doc.panes.iter().map(|f| f.pane).find(|x| *x != p).unwrap();
        a_conn.expect(
            "PaneMeta",
            |m| matches!(m, ControlMsg::PaneMeta { pane, .. } if *pane == new),
        );
        // Stale ids are refused.
        assert_eq!(
            intent(
                &a_conn,
                2,
                Intent::FocusPane {
                    pane: PaneId(u64::MAX)
                }
            ),
            IntentOutcome::Stale
        );
        // Closing the new pane ends it.
        let out = intent(
            &a_conn,
            3,
            Intent::ClosePane {
                pane: new,
                confirmed: true,
            },
        );
        assert!(matches!(out, IntentOutcome::Applied { .. }), "{out:?}");
        eventually("closed pane ended", || td.scripts().terminated(new));
        // A running program needs confirmation.
        td.scripts().set_program_running(p, Some(true));
        let out = intent(
            &a_conn,
            4,
            Intent::ClosePane {
                pane: p,
                confirmed: false,
            },
        );
        assert!(matches!(out, IntentOutcome::NeedsConfirm(_)), "{out:?}");
        // Renaming the session through an intent.
        assert!(matches!(
            intent(&a_conn, 5, Intent::RenameSession { name: "t".into() }),
            IntentOutcome::Applied { .. }
        ));
        b_conn.expect(
            "renamed document",
            |m| matches!(m, ControlMsg::LayoutUpdate { doc } if doc.name == "t"),
        );
    }

    /// Whether a drained stream holds a layout document.
    fn has_layout_update(events: &[TestEvent]) -> bool {
        events.iter().any(|e| {
            matches!(
                e,
                TestEvent::Msg(Message::Control(ControlMsg::LayoutUpdate { .. }))
            )
        })
    }

    #[test]
    fn a_navigation_that_changes_nothing_sends_no_document() {
        // Broken, this shows a window that follows the pointer making the
        // session daemon publish a new revision (to every client, to disk,
        // with focus reports) each time it focuses the pane that already
        // has the focus, or a real focus change no longer published.
        let td = scripted();
        let a_conn = td.connect();
        let a = new_attached(&a_conn, "s", 80, 24);
        let b_conn = td.connect();
        attach(&b_conn, "s", attach_params(80, 24));
        let p = first_pane(&a.doc);
        let out = intent(
            &a_conn,
            1,
            Intent::Split {
                pane: p,
                axis: Axis::Horizontal,
                launch: Launch::default(),
            },
        );
        let IntentOutcome::Applied { rev } = out else {
            panic!("{out:?}")
        };
        let doc = layout_update(&a_conn);
        assert_eq!(doc.rev, rev);
        assert_eq!(layout_update(&b_conn).rev, rev);
        let _ = a_conn.drain(Q);
        let _ = b_conn.drain(Q);
        let tab = doc.active_tab;
        let focused = doc
            .tabs
            .iter()
            .find(|t| t.id == tab)
            .map(|t| t.focused)
            .expect("the active tab");
        assert_ne!(focused, p, "the split focuses the new pane");

        // The focused pane focused again: the current revision, no document.
        assert_eq!(
            intent(&a_conn, 2, Intent::FocusPane { pane: focused }),
            IntentOutcome::Applied { rev }
        );
        assert!(!has_layout_update(&a_conn.drain(Q)), "a: FocusPane");
        assert!(!has_layout_update(&b_conn.drain(Q)), "b: FocusPane");
        // The active tab chosen again: the same.
        assert_eq!(
            intent(&a_conn, 3, Intent::GotoTab { tab }),
            IntentOutcome::Applied { rev }
        );
        assert!(!has_layout_update(&a_conn.drain(Q)), "a: GotoTab");
        assert!(!has_layout_update(&b_conn.drain(Q)), "b: GotoTab");

        // A real focus change: the next revision, and its document on both.
        assert_eq!(
            intent(&a_conn, 4, Intent::FocusPane { pane: p }),
            IntentOutcome::Applied { rev: rev + 1 }
        );
        for (c, w) in [(&a_conn, "a"), (&b_conn, "b")] {
            let d = layout_update(c);
            assert_eq!(d.rev, rev + 1, "{w}");
            assert_eq!(
                d.tabs.iter().find(|t| t.id == tab).map(|t| t.focused),
                Some(p),
                "{w}"
            );
        }
    }

    #[test]
    fn new_panes_stream_and_parked_panes_stop() {
        use crabitty_session_proto::intent::ParkReason;
        let td = scripted();
        let c = td.connect();
        let a = new_attached(&c, "s", 80, 24);
        let p = first_pane(&a.doc);
        let mut started = Vec::new();
        let mut stopped = Vec::new();
        let collect = |started: &mut Vec<PaneId>, stopped: &mut Vec<(PaneId, GoneReason)>| {
            for e in c.drain(Q) {
                match e {
                    TestEvent::Stream(StreamCmd::Start { pane, .. }) => started.push(pane.id()),
                    TestEvent::Stream(StreamCmd::Stop { pane, reason }) => {
                        stopped.push((pane, reason))
                    }
                    _ => {}
                }
            }
        };
        collect(&mut started, &mut stopped);
        assert_eq!(started, [p]);
        c.send(ControlMsg::Intent {
            id: 1,
            rev: 0,
            intent: Intent::Park {
                pane: p,
                reason: ParkReason::User,
            },
        });
        started.clear();
        collect(&mut started, &mut stopped);
        assert_eq!(stopped, [(p, GoneReason::Parked)]);
        assert_eq!(started.len(), 1, "the replacement shell streams");
        assert_ne!(started[0], p);
    }

    /// Restoring beside the focused pane splits along its longer side as
    /// the clients see it: the session's cell size in pixels decides, and
    /// an unknown size counts as cells twice as tall as wide. Parking a
    /// pane of a split tab closes its slot and starts no shell.
    #[test]
    fn restore_beside_uses_the_sessions_cell_aspect() {
        use crabitty_session_proto::intent::{ParkReason, RestoreHow, TaskSelector};
        use crabitty_session_proto::layout::Node;
        let td = scripted();
        // 40 × 40 cells: square in cells, not on screen.
        for (cell_px, want) in [
            ((8, 16), Axis::Vertical),
            ((20, 10), Axis::Horizontal),
            ((0, 0), Axis::Vertical),
        ] {
            let c = td.connect();
            let mut params = attach_params(40, 40);
            params.cell_px = cell_px;
            c.send(ControlMsg::NewSession {
                name: None,
                launch: Launch::default(),
                size: None,
                attach: Some(params),
            });
            let a = attached(&c);
            let first = first_pane(&a.doc);
            let out = intent(
                &c,
                1,
                Intent::Split {
                    pane: first,
                    axis: Axis::Horizontal,
                    launch: Launch::default(),
                },
            );
            assert!(matches!(out, IntentOutcome::Applied { .. }), "{out:?}");
            let doc = layout_update(&c);
            let second = doc
                .panes
                .iter()
                .map(|f| f.pane)
                .find(|p| *p != first)
                .unwrap();
            let before = td.scripts().started().len();
            let out = intent(
                &c,
                2,
                Intent::Park {
                    pane: second,
                    reason: ParkReason::User,
                },
            );
            assert!(matches!(out, IntentOutcome::Applied { .. }), "{out:?}");
            let doc = layout_update(&c);
            assert_eq!(doc.tabs.len(), 1);
            assert_eq!(doc.tabs[0].root, Node::Leaf(first), "{cell_px:?}");
            assert_eq!(doc.tray.len(), 1);
            assert_eq!(doc.tray[0].pane, second);
            assert_eq!(td.scripts().started().len(), before, "no shell started");
            let out = intent(
                &c,
                3,
                Intent::RestoreParked {
                    selector: TaskSelector::Last,
                    how: RestoreHow::Split,
                },
            );
            assert!(matches!(out, IntentOutcome::Applied { .. }), "{out:?}");
            let doc = layout_update(&c);
            assert!(doc.tray.is_empty());
            match &doc.tabs[0].root {
                Node::Split {
                    axis,
                    first: left,
                    second: right,
                    ..
                } => {
                    assert_eq!(*axis, want, "{cell_px:?}");
                    assert_eq!(**left, Node::Leaf(first));
                    assert_eq!(**right, Node::Leaf(second));
                }
                other => panic!("{cell_px:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn read_only_clients_cannot_change_the_session() {
        let td = scripted();
        let rw = td.connect();
        let a = new_attached(&rw, "s", 80, 24);
        let p = first_pane(&a.doc);
        let ro = td.connect();
        let mut params = attach_params(80, 24);
        params.role = Role::ReadOnly;
        attach(&ro, "s", params);
        assert_eq!(
            intent(
                &ro,
                1,
                Intent::ToggleZoom {
                    tab: a.doc.tabs[0].id
                }
            ),
            IntentOutcome::Forbidden
        );
        assert_eq!(ro.input(p, b"x"), Err(InputRefusal::ReadOnly));
        ro.send(ControlMsg::RenameSession {
            target: SessionTarget::Name("s".into()),
            name: "x".into(),
        });
        assert_eq!(error_code(&ro), ErrorCode::Forbidden);
        ro.send(ControlMsg::KillSession {
            target: SessionTarget::Name("s".into()),
        });
        assert_eq!(error_code(&ro), ErrorCode::Forbidden);
        // A read-write client types; an unattached one cannot.
        rw.input(p, b"ls\r").unwrap();
        eventually("input written", || {
            td.scripts().written(p).ends_with(b"ls\r")
        });
        assert_eq!(td.connect().input(p, b"x"), Err(InputRefusal::NotAttached));
        assert_eq!(
            rw.input(PaneId(u64::MAX), b"x"),
            Err(InputRefusal::NoSuchPane)
        );
        // A peer whose ceiling is read-only attaches read-only.
        let low = td.connect_as(ClientKind::Gui, features::OFFERED, Role::ReadOnly);
        attach(&low, "s", attach_params(80, 24));
        assert_eq!(low.input(p, b"x"), Err(InputRefusal::ReadOnly));
        assert_eq!(
            intent(&low, 2, Intent::ToggleTraySeen),
            IntentOutcome::Forbidden
        );
    }

    #[test]
    fn intents_are_rate_limited() {
        let td = scripted();
        let c = td.connect();
        new_attached(&c, "s", 80, 24);
        for i in 0..60 {
            c.send(ControlMsg::Intent {
                id: i,
                rev: 0,
                intent: Intent::ToggleTraySeen,
            });
        }
        let mut limited = 0;
        let mut applied = 0;
        for e in c.drain(Q) {
            if let TestEvent::Msg(Message::Control(ControlMsg::IntentResult { outcome, .. })) = e {
                match outcome {
                    IntentOutcome::Limited => limited += 1,
                    IntentOutcome::Applied { .. } => applied += 1,
                    o => panic!("{o:?}"),
                }
            }
        }
        assert_eq!(applied, 50);
        assert_eq!(limited, 10);
    }

    fn session_size(c: &TestConn) -> (u16, u16) {
        match c.expect("SessionSize", |m| {
            matches!(m, ControlMsg::SessionSize { .. })
        }) {
            ControlMsg::SessionSize { cols, rows, .. } => (cols, rows),
            _ => unreachable!(),
        }
    }

    #[test]
    fn sizing_policies_follow_the_clients() {
        let td = scripted();
        let a_conn = td.connect();
        let a = new_attached(&a_conn, "s", 120, 40);
        let p = first_pane(&a.doc);
        let b_conn = td.connect();
        attach(&b_conn, "s", attach_params(100, 50));
        // smallest: the minimum of each dimension over the following
        // read-write clients.
        assert_eq!(session_size(&a_conn), (100, 40));
        eventually("pane resized", || {
            td.scripts().sizes(p).last() == Some(&(100, 40))
        });
        // A read-only client does not count.
        let ro = td.connect();
        let mut params = attach_params(30, 10);
        params.role = Role::ReadOnly;
        attach(&ro, "s", params);
        // An independent one neither.
        let ind = td.connect();
        let mut params = attach_params(20, 8);
        params.view = ViewMode::Independent;
        attach(&ind, "s", params);
        assert!(
            !a_conn.drain(Q).iter().any(|e| matches!(
                e,
                TestEvent::Msg(Message::Control(ControlMsg::SessionSize { .. }))
            )),
            "read-only and independent clients changed the size"
        );
        // The smaller client leaves: the session grows.
        b_conn.send(ControlMsg::Detach);
        assert!(b_conn.closed_within(WAIT));
        assert_eq!(session_size(&a_conn), (120, 40));
        // A client's area changes.
        a_conn.send(ControlMsg::ClientArea {
            cols: 90,
            rows: 30,
            cell_px: (9, 18),
        });
        assert_eq!(session_size(&a_conn), (90, 30));
        // fixed.
        a_conn.send(ControlMsg::SetSizePolicy {
            target: SessionTarget::Name("s".into()),
            policy: SizePolicy::Fixed { cols: 50, rows: 20 },
        });
        assert_eq!(session_size(&a_conn), (50, 20));
        eventually("fixed size applied", || {
            td.scripts().sizes(p).last() == Some(&(50, 20))
        });
        a_conn.send(ControlMsg::SetSizePolicy {
            target: SessionTarget::Name("s".into()),
            policy: SizePolicy::Fixed { cols: 0, rows: 20 },
        });
        assert_eq!(error_code(&a_conn), ErrorCode::Invalid);
    }

    #[test]
    fn active_policy_follows_input() {
        let td = with(TestOptions {
            policy: Some(SizePolicy::Active),
            ..TestOptions::default()
        });
        let a_conn = td.connect();
        let a = new_attached(&a_conn, "s", 120, 40);
        let p = first_pane(&a.doc);
        let b_conn = td.connect();
        attach(&b_conn, "s", attach_params(100, 50));
        assert_eq!(session_size(&a_conn), (100, 50));
        a_conn.input(p, b"x").unwrap();
        assert_eq!(session_size(&a_conn), (120, 40));
    }

    #[test]
    fn focus_reports_come_from_following_clients_only() {
        let td = scripted();
        let ind = td.connect();
        let a = new_attached(&ind, "s", 80, 24);
        let p = first_pane(&a.doc);
        // The program asks for focus reports (mode 1004).
        td.scripts().output(p, b"\x1b[?1004h");
        eventually("mode applied", || {
            td.handle().panes().get(p).is_some_and(|h| {
                let mut v = Vec::new();
                h.pane().lock().encode_focus(true, &mut v)
            })
        });
        ind.send(ControlMsg::ViewMode(ViewMode::Independent));
        ind.send(ControlMsg::Presence(Presence {
            focused: true,
            ..Presence::default()
        }));
        let _ = ind.drain(Q);
        assert!(
            td.scripts().written(p).is_empty(),
            "independent focus reported"
        );
        let fol = td.connect();
        let mut params = attach_params(80, 24);
        params.presence.focused = true;
        attach(&fol, "s", params);
        eventually("focus in", || td.scripts().written(p) == b"\x1b[I");
        fol.send(ControlMsg::Presence(Presence::default()));
        eventually("focus out", || td.scripts().written(p) == b"\x1b[I\x1b[O");
    }

    #[test]
    fn limits_refuse_new_items() {
        let td = with(TestOptions {
            limits: Some(DaemonLimits {
                sessions: 2,
                panes: 4,
                tabs_per_session: 2,
                clients_per_session: 1,
                ..DaemonLimits::default()
            }),
            ..TestOptions::default()
        });
        let c = td.connect();
        let a = new_attached(&c, "a", 80, 24);
        new_detached(&c, Some("b"));
        c.send(ControlMsg::NewSession {
            name: Some("c".into()),
            launch: Launch::default(),
            size: None,
            attach: None,
        });
        assert_eq!(error_code(&c), ErrorCode::Limit);
        // Tabs per session: the layout refuses the third tab.
        assert!(matches!(
            intent(&c, 1, Intent::NewTab(Launch::default())),
            IntentOutcome::Applied { .. }
        ));
        let out = intent(&c, 2, Intent::NewTab(Launch::default()));
        assert!(matches!(out, IntentOutcome::Failed(_)), "{out:?}");
        // Panes per daemon: 3 exist (a: 2, b: 1); one more fits.
        let split = |id| {
            intent(
                &c,
                id,
                Intent::Split {
                    pane: first_pane(&a.doc),
                    axis: Axis::Vertical,
                    launch: Launch::default(),
                },
            )
        };
        assert!(matches!(split(3), IntentOutcome::Applied { .. }));
        match split(4) {
            IntentOutcome::Failed(m) => assert!(m.contains("4 panes"), "{m}"),
            o => panic!("{o:?}"),
        }
        // Clients per session.
        let d = td.connect();
        d.send(ControlMsg::Attach {
            target: SessionTarget::Name("a".into()),
            params: attach_params(80, 24),
        });
        assert_eq!(error_code(&d), ErrorCode::Limit);
        // Nothing existing was evicted.
        assert_eq!(list(&c).len(), 2);
    }

    #[test]
    fn a_failed_pane_ends_alone() {
        let td = scripted();
        let c = td.connect();
        let a = new_attached(&c, "s", 80, 24);
        let p = first_pane(&a.doc);
        assert!(matches!(
            intent(
                &c,
                1,
                Intent::Split {
                    pane: p,
                    axis: Axis::Horizontal,
                    launch: Launch::default(),
                },
            ),
            IntentOutcome::Applied { .. }
        ));
        let doc = layout_update(&c);
        let q = doc.panes.iter().map(|f| f.pane).find(|x| *x != p).unwrap();
        let _ = c.drain(Q);
        // What the pane threads post after catching a panic in the engine.
        td.scripts().fail(p, "engine panicked");
        let mut gone = false;
        let mut held = false;
        let mut exited = false;
        for e in c.drain(Q * 2) {
            match e {
                TestEvent::Stream(StreamCmd::Stop {
                    pane,
                    reason: GoneReason::Failed,
                }) if pane == p => gone = true,
                TestEvent::Msg(Message::Control(ControlMsg::PaneMeta { pane, meta }))
                    if pane == p =>
                {
                    held = meta.hold_text.as_deref() == Some("internal error");
                }
                TestEvent::Msg(Message::Control(ControlMsg::LayoutUpdate { doc })) => {
                    exited = doc.panes.iter().any(|f| {
                        f.pane == p
                            && f.exited
                                .is_some_and(|e| e.code.is_none() && e.signal.is_none())
                    });
                }
                _ => {}
            }
        }
        assert!(gone && held && exited, "{gone} {held} {exited}");
        assert!(td.scripts().terminated(p));
        // The other pane and the daemon carry on.
        assert!(!td.scripts().terminated(q));
        c.input(q, b"ok").unwrap();
        eventually("other pane typed", || td.scripts().written(q) == b"ok");
        assert_eq!(list(&td.connect()).len(), 1);
    }

    #[test]
    fn an_exited_program_closes_its_pane_and_the_last_ends_the_session() {
        let td = scripted();
        let c = td.connect();
        let a = new_attached(&c, "s", 80, 24);
        let p = first_pane(&a.doc);
        td.scripts().exit(p, 0);
        match c.expect("Bye", |m| matches!(m, ControlMsg::Bye { .. })) {
            ControlMsg::Bye { reason } => assert_eq!(reason, ByeReason::SessionEnded),
            _ => unreachable!(),
        }
        assert!(list(&td.connect()).is_empty());
    }

    #[test]
    fn hold_keeps_an_exited_pane() {
        let td = with(TestOptions {
            config_toml: "shell.on_exit = \"hold\"\n".into(),
            ..TestOptions::default()
        });
        let c = td.connect();
        let a = new_attached(&c, "s", 80, 24);
        let p = first_pane(&a.doc);
        let _ = c.drain(Q);
        td.scripts().exit(p, 3);
        match c.expect(
            "PaneMeta",
            |m| matches!(m, ControlMsg::PaneMeta { pane, .. } if *pane == p),
        ) {
            ControlMsg::PaneMeta { meta, .. } => {
                assert_eq!(
                    meta.hold_text.as_deref(),
                    Some("The program exited with code 3")
                );
            }
            _ => unreachable!(),
        }
        let doc = layout_update(&c);
        assert_eq!(doc.panes[0].exited.and_then(|e| e.code), Some(3));
        assert_eq!(doc.panes[0].program_running, Some(false));
        // A held, ended pane respawns in place with a new instance.
        let before = doc.panes[0].instance;
        assert!(matches!(
            intent(&c, 1, Intent::RespawnPane { pane: p }),
            IntentOutcome::Applied { .. }
        ));
        let doc = layout_update(&c);
        assert_ne!(doc.panes[0].instance, before);
        assert!(doc.panes[0].exited.is_none(), "{:?}", doc.panes[0]);
    }

    #[test]
    fn a_failed_spawn_holds_a_message_pane() {
        let td = scripted();
        let c = td.connect();
        let a = new_attached(&c, "s", 80, 24);
        td.scripts().fail_next_spawn("no such program");
        let out = intent(&c, 1, Intent::NewTab(Launch::default()));
        assert!(matches!(out, IntentOutcome::Applied { .. }), "{out:?}");
        let doc = layout_update(&c);
        let p = first_pane(&a.doc);
        let new = doc.panes.iter().find(|f| f.pane != p).unwrap();
        assert!(new.exited.is_some());
        match c.expect(
            "PaneMeta",
            |m| matches!(m, ControlMsg::PaneMeta { pane, .. } if *pane == new.pane),
        ) {
            ControlMsg::PaneMeta { meta, .. } => {
                assert_eq!(meta.hold_text.as_deref(), Some("no such program"));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn idle_exit() {
        let mut td = with(TestOptions {
            exit_when_idle: Some(Duration::from_millis(100)),
            ..TestOptions::default()
        });
        // A session keeps the daemon.
        let c = td.connect();
        new_detached(&c, Some("s"));
        c.close();
        std::thread::sleep(Duration::from_millis(300));
        assert!(!td.handle().stopping());
        let c = td.connect();
        c.send(ControlMsg::KillSession {
            target: SessionTarget::Name("s".into()),
        });
        c.expect("Done", |m| matches!(m, ControlMsg::Done));
        // A connected client keeps it too.
        std::thread::sleep(Duration::from_millis(300));
        assert!(!td.handle().stopping());
        c.close();
        assert_eq!(td.wait_stopped(WAIT), Some(ShutdownReason::Idle));
    }

    #[test]
    fn kill_server_ends_everything() {
        let td = scripted();
        let c = td.connect();
        let a = new_attached(&c, "s", 80, 24);
        let p = first_pane(&a.doc);
        let k = td.connect();
        k.send(ControlMsg::KillServer { confirm: false });
        assert_eq!(error_code(&k), ErrorCode::Invalid);
        k.send(ControlMsg::KillServer { confirm: true });
        k.expect("Done", |m| matches!(m, ControlMsg::Done));
        match c.expect("Bye", |m| matches!(m, ControlMsg::Bye { .. })) {
            ControlMsg::Bye { reason } => assert_eq!(reason, ByeReason::ServerExit),
            _ => unreachable!(),
        }
        eventually("pane ended", || td.scripts().terminated(p));
        assert!(td.handle().stopping());
    }

    #[test]
    fn detach_and_resume() {
        let td = scripted();
        let c = td.connect();
        let params = attach_params(80, 24);
        let token = params.resume_token;
        c.send(ControlMsg::NewSession {
            name: Some("s".into()),
            launch: Launch::default(),
            size: None,
            attach: Some(params),
        });
        let a = attached(&c);
        c.drop_transport();
        // Resume within the grace: the same client id, `resumed`.
        let c2 = td.connect();
        let mut p = attach_params(80, 24);
        p.resume_token = token;
        p.resume = Some(Resume {
            daemon_epoch: td.handle().info().epoch,
            client: a.client,
            panes: Vec::new(),
            input_seq: 0,
        });
        c2.send(ControlMsg::Attach {
            target: SessionTarget::Id(a.session),
            params: p.clone(),
        });
        match c2.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. })) {
            ControlMsg::Attached {
                client_id, resumed, ..
            } => {
                assert_eq!(client_id, a.client);
                assert!(resumed);
            }
            _ => unreachable!(),
        }
        // A wrong token or epoch is a new attachment.
        c2.drop_transport();
        let c3 = td.connect();
        p.resume_token = [9; 16];
        c3.send(ControlMsg::Attach {
            target: SessionTarget::Id(a.session),
            params: p,
        });
        match c3.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. })) {
            ControlMsg::Attached {
                client_id, resumed, ..
            } => {
                assert_ne!(client_id, a.client);
                assert!(!resumed);
            }
            _ => unreachable!(),
        }
        // Detach: Bye, then the connection closes; detach others.
        let c4 = td.connect();
        attach(&c4, "s", attach_params(80, 24));
        c4.send(ControlMsg::DetachClients {
            target: SessionTarget::Name("s".into()),
            all_but_me: true,
        });
        c4.expect("Done", |m| matches!(m, ControlMsg::Done));
        match c3.expect("Bye", |m| matches!(m, ControlMsg::Bye { .. })) {
            ControlMsg::Bye { reason } => assert_eq!(reason, ByeReason::Kicked),
            _ => unreachable!(),
        }
        c4.send(ControlMsg::Detach);
        match c4.expect("Bye", |m| matches!(m, ControlMsg::Bye { .. })) {
            ControlMsg::Bye { reason } => assert_eq!(reason, ByeReason::Detach),
            _ => unreachable!(),
        }
        assert!(c4.closed_within(WAIT));
        let info = list(&td.connect());
        assert_eq!(info[0].clients, 0);
    }

    /// A new session attached on `c`; its token and attachment.
    fn resumable(c: &TestConn) -> ([u8; 16], Attached) {
        let params = attach_params(80, 24);
        let token = params.resume_token;
        c.send(ControlMsg::NewSession {
            name: Some("s".into()),
            launch: Launch::default(),
            size: None,
            attach: Some(params),
        });
        (token, attached(c))
    }

    fn resume_of(
        td: &TestDaemon,
        a: &Attached,
        token: [u8; 16],
    ) -> crabitty_session_proto::msg::AttachParams {
        let mut p = attach_params(80, 24);
        p.resume_token = token;
        p.resume = Some(Resume {
            daemon_epoch: td.handle().info().epoch,
            client: a.client,
            panes: Vec::new(),
            input_seq: 0,
        });
        p
    }

    /// `Attached`'s client id and `resumed`.
    fn attached_as(c: &TestConn) -> (ClientId, bool) {
        match c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. })) {
            ControlMsg::Attached {
                client_id, resumed, ..
            } => (client_id, resumed),
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_resume_takes_over_a_slot_whose_connection_is_alive_but_silent() {
        let td = scripted();
        let old = td.connect();
        let (token, a) = resumable(&old);
        let p = first_pane(&a.doc);
        // The old connection never says another word; the daemon has not
        // noticed anything wrong with it.
        let new = td.connect();
        new.send(ControlMsg::Attach {
            target: SessionTarget::Id(a.session),
            params: resume_of(&td, &a, token),
        });
        assert_eq!(attached_as(&new), (a.client, true));
        match old.expect("Bye", |m| matches!(m, ControlMsg::Bye { .. })) {
            ControlMsg::Bye { reason } => assert_eq!(reason, ByeReason::ResumedElsewhere),
            _ => unreachable!(),
        }
        assert!(old.closed_within(WAIT));
        // One client, on the new connection: its input reaches the pane,
        // the old one's does not.
        assert_eq!(list(&td.connect())[0].clients, 1);
        assert!(old.input(p, b"old\r").is_err());
        new.input(p, b"new\r").unwrap();
        eventually("the input", || td.scripts().written(p).ends_with(b"new\r"));
        // The old connection's own close, arriving late, changes nothing.
        old.drop_transport();
        assert_eq!(list(&td.connect())[0].clients, 1);
        new.input(p, b"again\r").unwrap();
        eventually("more input", || {
            td.scripts().written(p).ends_with(b"again\r")
        });
    }

    #[test]
    fn a_wrong_token_never_touches_a_live_slot() {
        let td = scripted();
        let old = td.connect();
        let (token, a) = resumable(&old);
        let p = first_pane(&a.doc);
        let mut bad = token;
        bad[15] ^= 1;
        let other = td.connect();
        other.send(ControlMsg::Attach {
            target: SessionTarget::Id(a.session),
            params: resume_of(&td, &a, bad),
        });
        // A fresh attachment, not the slot.
        let (id, resumed) = attached_as(&other);
        assert_ne!(id, a.client);
        assert!(!resumed);
        assert_eq!(list(&td.connect())[0].clients, 2);
        // The old connection is untouched: no Bye, still attached, still
        // writing.
        old.input(p, b"still\r").unwrap();
        eventually("the old input", || {
            td.scripts().written(p).ends_with(b"still\r")
        });
        old.send(ControlMsg::ListSessions { dormant: false });
        let seen = old.drain(Duration::from_millis(200));
        assert!(
            !seen.iter().any(|e| matches!(
                e,
                TestEvent::Closed | TestEvent::Msg(Message::Control(ControlMsg::Bye { .. }))
            )),
            "{seen:?}"
        );
        // Another epoch or another session is no resume either.
        let mut p2 = resume_of(&td, &a, token);
        if let Some(r) = p2.resume.as_mut() {
            r.daemon_epoch ^= 1;
        }
        let third = td.connect();
        third.send(ControlMsg::Attach {
            target: SessionTarget::Id(a.session),
            params: p2,
        });
        assert_ne!(attached_as(&third).0, a.client);
        old.input(p, b"and still\r").unwrap();
        eventually("more old input", || {
            td.scripts().written(p).ends_with(b"and still\r")
        });
    }

    #[test]
    fn a_takeover_racing_the_old_connections_close() {
        // The actor sees the two in either order; both end with the slot
        // resumed on the new connection and one client.
        for close_first in [true, false] {
            let td = scripted();
            let old = td.connect();
            let (token, a) = resumable(&old);
            let p = first_pane(&a.doc);
            let new = td.connect();
            if close_first {
                old.drop_transport();
                new.send(ControlMsg::Attach {
                    target: SessionTarget::Id(a.session),
                    params: resume_of(&td, &a, token),
                });
            } else {
                new.send(ControlMsg::Attach {
                    target: SessionTarget::Id(a.session),
                    params: resume_of(&td, &a, token),
                });
                old.drop_transport();
            }
            assert_eq!(attached_as(&new), (a.client, true), "{close_first}");
            assert_eq!(list(&td.connect())[0].clients, 1, "{close_first}");
            new.input(p, b"x\r").unwrap();
            eventually("the input", || td.scripts().written(p).ends_with(b"x\r"));
            // The slot is bound: the new connection's drop keeps it for a
            // resume as any drop does.
            new.drop_transport();
            let again = td.connect();
            again.send(ControlMsg::Attach {
                target: SessionTarget::Id(a.session),
                params: resume_of(&td, &a, token),
            });
            assert_eq!(attached_as(&again), (a.client, true), "{close_first}");
        }
    }

    #[test]
    fn attach_params_never_show_the_resume_token() {
        let mut p = attach_params(80, 24);
        p.resume_token = [0xab; 16];
        let shown = format!("{p:?}");
        assert!(!shown.contains("171"), "{shown}");
        assert!(crate::clients::token_eq(&[7; 16], &[7; 16]));
        let mut q = [7; 16];
        q[0] = 6;
        assert!(!crate::clients::token_eq(&[7; 16], &q));
    }

    #[test]
    fn independent_focus_is_checked() {
        let td = scripted();
        let c = td.connect();
        let mut params = attach_params(80, 24);
        params.view = ViewMode::Independent;
        c.send(ControlMsg::NewSession {
            name: Some("s".into()),
            launch: Launch::default(),
            size: None,
            attach: Some(params),
        });
        let a = attached(&c);
        assert_eq!(
            intent(
                &c,
                1,
                Intent::GotoTab {
                    tab: a.doc.tabs[0].id
                }
            ),
            IntentOutcome::Forbidden
        );
        c.send(ControlMsg::IndependentFocus {
            tab: TabId(u64::MAX),
            pane: first_pane(&a.doc),
        });
        assert_eq!(error_code(&c), ErrorCode::NotFound);
    }

    #[test]
    fn hello_over_the_socket() {
        use crabitty_session_proto::{Decoder, Encoder, Limits};
        use std::io::{Read, Write};
        let td = scripted();
        let mut t = crabitty_session_transport::connect_local(
            &td.endpoint(),
            crabitty_session_transport::Autostart::Never,
        )
        .unwrap();
        let mut enc = Encoder::new(crabitty_session_proto::DEFAULT_MAX_FRAME, false);
        let mut dec = Decoder::new(Limits::default());
        let mut send = |t: &mut Box<dyn crabitty_session_transport::Transport>, m: ControlMsg| {
            let mut out = Vec::new();
            enc.encode(&Message::Control(m), &mut out).unwrap();
            t.write_all(&out).unwrap();
        };
        let mut recv = |t: &mut Box<dyn crabitty_session_transport::Transport>| -> ControlMsg {
            let mut buf = [0u8; 4096];
            loop {
                if let Some(Message::Control(c)) = dec.next().unwrap() {
                    return c;
                }
                let n = t.read(&mut buf).unwrap();
                assert!(n > 0, "closed");
                dec.push(&buf[..n]).unwrap();
            }
        };
        send(
            &mut t,
            ControlMsg::ClientHello {
                magic: crabitty_brand::SESSION_PROTO_MAGIC,
                versions: [1, 1],
                app_version: "test".into(),
                client_kind: ClientKind::Ctl,
                features: 0,
                conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
                saved_state_versions: vec![crabitty_vt_core::snapshot::SAVED_STATE_VERSION],
                max_frame: crabitty_session_proto::DEFAULT_MAX_FRAME,
                resume: false,
            },
        );
        match recv(&mut t) {
            ControlMsg::ServerHello {
                daemon_epoch,
                admin,
                ..
            } => {
                assert_eq!(daemon_epoch, td.handle().info().epoch);
                assert!(admin);
            }
            other => panic!("{other:?}"),
        }
        send(
            &mut t,
            ControlMsg::NewSession {
                name: Some("sock".into()),
                launch: Launch::default(),
                size: None,
                attach: None,
            },
        );
        assert!(matches!(recv(&mut t), ControlMsg::Created { .. }));
        send(&mut t, ControlMsg::ListSessions { dormant: false });
        match recv(&mut t) {
            ControlMsg::SessionList { sessions } => assert_eq!(sessions[0].name, "sock"),
            other => panic!("{other:?}"),
        }
        // A client of another major version is refused with both named.
        let mut t2 = crabitty_session_transport::connect_local(
            &td.endpoint(),
            crabitty_session_transport::Autostart::Never,
        )
        .unwrap();
        let mut enc2 = Encoder::new(crabitty_session_proto::DEFAULT_MAX_FRAME, false);
        let mut out = Vec::new();
        enc2.encode(
            &Message::Control(ControlMsg::ClientHello {
                magic: crabitty_brand::SESSION_PROTO_MAGIC,
                versions: [7, 9],
                app_version: "future".into(),
                client_kind: ClientKind::Ctl,
                features: 0,
                conformance_rev: 0,
                saved_state_versions: vec![6],
                max_frame: crabitty_session_proto::DEFAULT_MAX_FRAME,
                resume: false,
            }),
            &mut out,
        )
        .unwrap();
        t2.write_all(&out).unwrap();
        let mut dec2 = Decoder::new(Limits::default());
        let mut buf = [0u8; 4096];
        let refused = loop {
            if let Some(Message::Control(c)) = dec2.next().unwrap() {
                break c;
            }
            let n = t2.read(&mut buf).unwrap();
            assert!(n > 0, "closed without an answer");
            dec2.push(&buf[..n]).unwrap();
        };
        assert!(
            matches!(
                refused,
                ControlMsg::Refused {
                    reason: crabitty_session_proto::msg::RefuseReason::Version,
                    daemon_versions: [1, 1],
                    ..
                }
            ),
            "{refused:?}"
        );
    }

    /// A real shell: the pane environment of spec 5.11 reaches it, and its
    /// exit ends the session.
    #[cfg(unix)]
    #[test]
    fn a_real_shell_gets_the_pane_environment() {
        let td = TestDaemon::start_with(TestOptions {
            listen: false,
            ..TestOptions::default()
        })
        .unwrap();
        let c = td.connect();
        let a = new_attached(&c, "real", 80, 24);
        let p = first_pane(&a.doc);
        let out = td.root.join("env.out");
        let cmd = format!(
            "printf '%s|%s' \"${}\" \"${}\" > {}; exit 3\n",
            crabitty_core::env::session_variable(),
            crabitty_core::env::pane_variable(),
            out.display()
        );
        c.input(p, cmd.as_bytes()).unwrap();
        match c.expect("Bye", |m| matches!(m, ControlMsg::Bye { .. })) {
            ControlMsg::Bye { reason } => assert_eq!(reason, ByeReason::SessionEnded),
            _ => unreachable!(),
        }
        let got = std::fs::read_to_string(&out).unwrap();
        let want_session = crabitty_core::env::SessionEnv {
            socket: td.socket.clone(),
            session: a.session.0,
            epoch: td.handle().info().epoch,
        };
        assert_eq!(
            got,
            format!("{}|{}", want_session.value().to_string_lossy(), p.0)
        );
    }

    /// Killing a session takes the terminal of its programs away: a shell
    /// that ignores the hang-up signal finds the end of its input and
    /// ends, as it does when a terminal window closes.
    #[cfg(target_os = "linux")]
    #[test]
    fn killing_a_session_ends_a_shell_that_ignores_the_hang_up() {
        let td = TestDaemon::start_with(TestOptions {
            listen: false,
            // No history file: the line typed below stays out of it.
            config_toml: "shell.env.HISTFILE = \"/dev/null\"\n".into(),
            ..TestOptions::default()
        })
        .unwrap();
        let c = td.connect();
        let a = new_attached(&c, "deaf", 80, 24);
        let p = first_pane(&a.doc);
        // Written by the command after the trap is set, so the shell is
        // deaf to the signal once its process id can be read.
        let out = td.root.join("deaf.pid");
        let cmd = format!("trap '' HUP; echo $$ > {}\n", out.display());
        c.input(p, cmd.as_bytes()).unwrap();
        let pid = || -> Option<u32> { std::fs::read_to_string(&out).ok()?.trim().parse().ok() };
        eventually("the shell to ignore the hang-up", || pid().is_some());
        let pid = pid().expect("the shell's process id");
        // Neither gone nor waiting to be reaped.
        let runs = || {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                let state = stat.rsplit(')').next().unwrap_or_default().trim_start();
                !state.is_empty() && !state.starts_with(['Z', 'X'])
            })
        };
        assert!(runs());
        c.send(ControlMsg::KillSession {
            target: SessionTarget::Id(a.session),
        });
        c.expect("Done", |m| matches!(m, ControlMsg::Done));
        let deadline = Instant::now() + Duration::from_secs(10);
        while runs() {
            assert!(
                Instant::now() < deadline,
                "the shell of a killed session still runs"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
