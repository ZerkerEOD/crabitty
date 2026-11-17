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
//! Until WP-STREAM's connection module replaces it, the socket is served
//! by the temporary control-lane shim (`clients::shim`): no pane output
//! is streamed over the socket.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hermitty_core::{Pane, PaneEvent, PaneInput, PaneLaunch, PaneSource, Waker};
use hermitty_pty::WinSize;
use hermitty_session_proto::features;
use hermitty_session_proto::ids::PaneId;
use hermitty_session_proto::intent::SizePolicy;
use hermitty_session_proto::msg::{ClientKind, ControlMsg, Message, Role};
use hermitty_session_transport::{Endpoint, PeerInfo, PeerKind};

use crate::DaemonError;
use crate::actor::{ActorConfig, ActorHandle, InputRefusal, Ports, Running};
use crate::clients::{ConnInfo, ConnPort, DaemonInfo, StreamCmd};
use crate::limits::DaemonLimits;
use crate::msg::{ActorMsg, CloseReason, ConnId, ShutdownReason};
use crate::panes::{PaneFactory, SpawnRequest};

/// How long the helpers wait for an answer by default.
pub const WAIT: Duration = Duration::from_secs(10);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Options of a test daemon.
#[derive(Clone)]
pub struct TestOptions {
    /// Scripted panes instead of processes.
    pub scripted: bool,
    /// Serve the private socket.
    pub listen: bool,
    /// Extra configuration (TOML), appended to the test defaults.
    pub config_toml: String,
    /// Limits (`None`: the defaults of spec 4.5).
    pub limits: Option<DaemonLimits>,
    /// Size policy of new sessions (`None`: `smallest`).
    pub policy: Option<SizePolicy>,
    /// Idle exit (`None`: never).
    pub exit_when_idle: Option<Duration>,
    /// Timer granularity.
    pub tick: Duration,
    /// The other packages' services.
    pub ports: Ports,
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
            tick: Duration::from_millis(20),
            ports: Ports::default(),
        }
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
}

fn private_root() -> std::io::Result<PathBuf> {
    static N: AtomicUsize = AtomicUsize::new(0);
    let mut b = [0u8; 4];
    getrandom::getrandom(&mut b).map_err(|e| std::io::Error::other(e.to_string()))?;
    // Short: a socket address holds at most 107 bytes.
    let base = if cfg!(unix) {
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
    let mut d = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        d.mode(0o700);
    }
    d.create(&p)?;
    Ok(p)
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
        let root = private_root().map_err(|e| DaemonError::Failed(e.to_string()))?;
        let state = root.join("state");
        crate::hardening::check_daemon_dirs(&state)?;
        let config_path = root.join("config.toml");
        let toml = format!(
            "[shell]\nprogram = \"/bin/sh\"\n\n[shell_integration]\nenabled = false\n\n{}\n",
            o.config_toml
        );
        std::fs::write(&config_path, toml).map_err(|e| DaemonError::Failed(e.to_string()))?;
        let sources = hermitty_config::Sources {
            user: Some(config_path),
            ..hermitty_config::Sources::default()
        };
        let startup = hermitty_core::Startup::load_from(sources, None);
        if !startup.load_ok {
            return Err(DaemonError::Failed(format!(
                "test config: {:?}",
                startup.diagnostics
            )));
        }
        let socket = root
            .join(hermitty_brand::DIR_NAME)
            .join(format!("{}.sock", hermitty_brand::SESSION_SOCKET_NAME));
        let endpoint = Endpoint {
            path: socket.clone(),
        };
        let listener = if o.listen {
            Some(hermitty_session_transport::Listener::bind(&endpoint).map_err(DaemonError::Transport)?)
        } else {
            None
        };
        let limits = o.limits.unwrap_or_default();
        let cfg = ActorConfig {
            limits,
            policy: o.policy.unwrap_or(SizePolicy::Smallest),
            exit_when_idle: o.exit_when_idle,
            tick: o.tick,
            rules: hermitty_core::session_layout::LayoutRules::default(),
            on_exit: startup.config.shell.on_exit,
            socket: socket.clone(),
            info: DaemonInfo {
                epoch: crate::actor::random_epoch(),
                app_version: env!("CARGO_PKG_VERSION").into(),
                host_label: "test-host".into(),
                key_id: None,
                limits: limits.summary(),
            },
        };
        let scripts = ScriptPanes::default();
        let factory: Box<dyn PaneFactory> = if o.scripted {
            Box::new(ScriptFactory {
                panes: scripts.clone(),
            })
        } else {
            Box::new(crate::panes::ConfigFactory::new(startup))
        };
        let running = crate::actor::start(
            cfg,
            o.ports,
            factory,
            listener,
            Arc::new(crate::clients::shim::ShimConnServer),
        )
        .map_err(|e| DaemonError::Failed(e.to_string()))?;
        let handle = running.handle.clone();
        Ok(Self {
            socket,
            root,
            running: Some(running),
            handle,
            scripts,
        })
    }

    /// The private endpoint.
    #[must_use]
    pub fn endpoint(&self) -> Endpoint {
        Endpoint {
            path: self.socket.clone(),
        }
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
        let (tx, rx) = channel();
        let port = Arc::new(TestPort {
            tx: Mutex::new(tx),
            closed: AtomicBool::new(false),
        });
        let id = self.handle.next_conn_id();
        self.handle.register(
            id,
            ConnInfo {
                port: port.clone(),
                kind,
                features,
                conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
                saved_state_version: hermitty_vt_core::snapshot::SAVED_STATE_VERSION,
                peer: PeerInfo {
                    kind: PeerKind::Local,
                    admin: true,
                    pid: Some(std::process::id()),
                    uid: crate::hardening::current_euid(),
                    bridge_addr: None,
                    device: None,
                    role_ceiling: ceiling,
                },
            },
        );
        TestConn {
            id,
            h: self.handle.clone(),
            rx,
            port,
        }
    }

    /// Stops the daemon and waits for it.
    pub fn stop(mut self) -> ShutdownReason {
        self.running
            .take()
            .map_or(ShutdownReason::Signal, Running::stop)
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
        if let Some(r) = self.running.take() {
            r.stop();
        }
        let _ = std::fs::remove_dir_all(&self.root);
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
}

impl ConnPort for TestPort {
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
            CloseReason::Bye(hermitty_session_proto::msg::ByeReason::Detach),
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
    fn engine_role(&self) -> hermitty_vt_core::config::EngineRole {
        hermitty_vt_core::config::EngineRole::Owner
    }
    fn program_running(&self) -> Option<bool> {
        *lock(&self.running)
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
        i.post(PaneEvent::Exited(Some(hermitty_core::ExitStatus {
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

    /// The next spawn fails with this message.
    pub fn fail_next_spawn(&self, why: &str) {
        *lock(&self.fail_next) = Some(why.into());
    }
}

/// The factory of scripted panes.
struct ScriptFactory {
    panes: ScriptPanes,
}

impl PaneFactory for ScriptFactory {
    fn spawn(&mut self, r: &SpawnRequest, waker: Arc<dyn Waker>) -> Result<Pane, String> {
        if let Some(why) = lock(&self.panes.fail_next).take() {
            return Err(why);
        }
        let source = Arc::new(ScriptSource::default());
        let engine = self.engine(r.launch.profile.as_deref(), r.size);
        let (mut pane, input) = Pane::from_source_streamed(
            hermitty_vt_core::Terminal::new(engine),
            source.clone(),
            waker,
            r.ring,
        );
        pane.set_launch(PaneLaunch {
            profile: r.launch.profile.clone(),
            program: "script".into(),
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

    fn engine(&self, _profile: Option<&str>, size: (u16, u16)) -> hermitty_vt_core::Config {
        hermitty_vt_core::Config {
            size: hermitty_vt_core::Size::new(size.0.max(1), size.1.max(1)),
            ..hermitty_vt_core::Config::default()
        }
    }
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
