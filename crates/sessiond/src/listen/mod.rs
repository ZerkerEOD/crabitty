//! The TLS listener (supporter-services spec 6.1 to 6.3): the bind
//! policy, the endpoint's live reload, the pre-authentication and
//! unpaired rate limits, the bounded handshake pool and the failure
//! summaries; accepted connections are handed to the connection layer
//! with their `PeerInfo` and exporter.
//!
//! - **Off by default.** [`Listen::reconfigure`] with
//!   [`ListenConfig::from_config`] of `[sessiond.listen]` binds, rebinds
//!   or closes. Enabling binds (after `check_bind`, 6.1); a changed
//!   address binds the new one first and only then stops the old accept
//!   thread, so a failed rebind keeps the old listener (and says why) and
//!   established connections stay; disabling closes the listener and every
//!   connection it accepted. A configuration that makes the current
//!   address refused by the bind policy closes it too.
//! - **Accept** runs on one thread per bound address. It never reads from
//!   a socket: each one passes the per-source and global handshake buckets
//!   and takes a place in the handshake pool (at most 32 at once) or is
//!   closed at once. The handshake (`TlsTransport::accept_with`, with the
//!   10 s deadline and the 8 KiB ClientHello cap inside it) runs on the
//!   pool; the place is released when it ends.
//! - **After the handshake** the client key is looked up in the registry
//!   (`DevicesPort::lookup`). A paired key gets its `PeerInfo` (kind
//!   `Tls`, `admin` and `role_ceiling` from the registry, `bridge_addr`
//!   the remote `ip:port`, `device` its key id), at most 8 live
//!   connections per key. An unknown key takes the unpaired path
//!   (`unpaired`): per-source 5 a minute, at most 8 at once, 10 s for the
//!   hello and one `PairRequest`.
//! - **Counters and summaries**: failed handshakes and proofs, rate-limit
//!   hits and closed unpaired connections are counted
//!   ([`Listen::counters`]) and summarised every 10 minutes when non-zero;
//!   nothing is logged per connection.
//!
//! Everything before authentication is hostile: deadlines on every wait,
//! bounded queues (none: a refused socket is closed), bounded tables
//! (source tables capped with eviction), no panics on peer input, and every
//! socket closed on every path (dropping it closes it).

mod limits;
mod netconn;
mod summary;
mod timer;
mod unpaired;

pub mod testkit;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crabitty_crypto::{KeyId, KeySigner, PublicKey};
use crabitty_session_proto::msg::DaemonCounters;
use crabitty_session_tls::{Accepted, ConnPolicy, Duplex, ExporterHandle, TlsError, TlsTransport};
use crabitty_session_transport::{
    DeviceRef, PeerInfo, PeerKind, Role, ShutdownHandle, Transport, check_bind,
};

pub use limits::{NetLimits, Rate};
pub use summary::{AccessSink, AlertSink, FailureSummary};

use crate::actor::{ActorHandle, ConnServer};
use crate::conn::{LogSink, ServerInfo};
use crate::msg::{ConnId, DevicesPort, ExporterSource};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ------------------------------------------------------------ seams

/// Where accepted connections go: the daemon's connection layer.
pub trait ConnSink: Send + Sync {
    /// A new connection id (the unpaired path answers `PairRequest` under
    /// the id the connection keeps afterwards).
    fn next_id(&self) -> ConnId;
    /// The `ServerHello` contents (the unpaired path answers the hello
    /// itself).
    fn server_info(&self) -> ServerInfo;
    /// The daemon is stopping: new connections are closed.
    fn stopping(&self) -> bool;
    /// Serves one connection whose handshake and registry lookup are done,
    /// with its TLS exporter (for `ConnInfo.exporter`).
    fn serve(&self, conn: ConnId, t: Box<dyn Transport>, exporter: Arc<dyn ExporterSource>);
}

/// The daemon's connection layer as a [`ConnSink`]: the actor's handle and
/// its `ConnServer`. The exporter reaches `ConnInfo.exporter` through
/// [`ActorHandle::set_exporter`] and is forgotten when the connection layer
/// drops the transport.
#[derive(Clone)]
pub struct ActorSink {
    /// The actor.
    pub handle: ActorHandle,
    /// The connection server (`conn::StreamServer`).
    pub server: Arc<dyn ConnServer>,
}

impl std::fmt::Debug for ActorSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ActorSink")
    }
}

impl ConnSink for ActorSink {
    fn next_id(&self) -> ConnId {
        self.handle.next_conn_id()
    }

    fn server_info(&self) -> ServerInfo {
        crate::conn::StreamServer::server_info(&self.handle.info())
    }

    fn stopping(&self) -> bool {
        self.handle.stopping()
    }

    fn serve(&self, conn: ConnId, t: Box<dyn Transport>, exporter: Arc<dyn ExporterSource>) {
        self.handle.set_exporter(conn, exporter);
        let t = Box::new(ClearExporter {
            t,
            handle: self.handle.clone(),
            conn,
        });
        self.server.serve(conn, t, self.handle.clone());
    }
}

/// Clears the actor's exporter entry when the connection layer drops the
/// transport.
struct ClearExporter {
    t: Box<dyn Transport>,
    handle: ActorHandle,
    conn: ConnId,
}

impl Drop for ClearExporter {
    fn drop(&mut self) {
        self.handle.clear_exporter(self.conn);
    }
}

impl std::io::Read for ClearExporter {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.t.read(b)
    }
}

impl std::io::Write for ClearExporter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.t.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.t.flush()
    }
}

impl Transport for ClearExporter {
    fn split_writer(&self) -> std::io::Result<Box<dyn std::io::Write + Send>> {
        self.t.split_writer()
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

/// A TLS connection's exporter as the daemon's [`ExporterSource`].
#[derive(Clone, Debug)]
pub struct TlsExporter(pub ExporterHandle);

impl ExporterSource for TlsExporter {
    fn exporter(&self, label_suffix: &str, context: Option<&[u8]>) -> Option<[u8; 32]> {
        self.0.exporter(label_suffix, context).ok()
    }
}

// ------------------------------------------------------------ configuration

/// What `[sessiond.listen]` asks for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListenConfig {
    /// The address to listen on; `None`: off.
    pub address: Option<SocketAddr>,
    /// `allow_public_bind = "i-understand"`.
    pub allow_public: bool,
}

impl ListenConfig {
    /// From the configuration: off unless `enabled` with an address. An
    /// enabled listener with an empty or unusable address is an error (the
    /// listener is then off).
    pub fn from_config(c: &crabitty_config::services::SessiondListen) -> Result<Self, String> {
        let allow_public = c.allow_public_bind.allowed();
        if !c.enabled {
            return Ok(Self {
                address: None,
                allow_public,
            });
        }
        if c.address.is_empty() {
            return Err("sessiond.listen is enabled without an address".into());
        }
        if let Some(e) = crabitty_config::services::listen_address_error(&c.address) {
            return Err(e);
        }
        let address = c
            .address
            .parse::<SocketAddr>()
            .map_err(|_| "sessiond.listen.address is not an IP address and a port".to_owned())?;
        Ok(Self {
            address: Some(address),
            allow_public,
        })
    }
}

/// What the listener needs from the daemon.
pub struct ListenDeps {
    /// The daemon identity (the TLS server key, 5.1).
    pub daemon_key: Arc<dyn KeySigner>,
    /// The device registry (lookup after every handshake; `PairRequest`).
    pub devices: Arc<dyn DevicesPort>,
    /// The connection layer.
    pub sink: Arc<dyn ConnSink>,
    /// The access log (summaries only).
    pub access: Option<AccessSink>,
    /// The summaries as events (`device.auth_failed`, 15).
    pub alert: Option<AlertSink>,
    /// The daemon's log.
    pub log: LogSink,
    /// The bounds (6.3).
    pub limits: NetLimits,
    /// The clock of the rate buckets (`Instant::now`; tests hold it).
    pub clock: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl std::fmt::Debug for ListenDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListenDeps")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

/// Where an accepted TLS connection came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// A TCP peer of the listener (its address goes to `bridge_addr`, 6.2).
    Tcp(SocketAddr),
    /// A data socket of the broker link (8; no address: the daemon sees
    /// only the broker, so every broker connection is one source for the
    /// per-address limits, 6.3).
    Broker,
}

impl Origin {
    const fn kind(self) -> PeerKind {
        match self {
            Self::Tcp(_) => PeerKind::Tls,
            Self::Broker => PeerKind::Broker,
        }
    }

    fn addr_text(self) -> Option<String> {
        match self {
            Self::Tcp(a) => Some(a.to_string()),
            Self::Broker => None,
        }
    }

    /// The key of the per-source tables.
    const fn source(self) -> IpAddr {
        match self {
            Self::Tcp(a) => a.ip(),
            Self::Broker => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        }
    }
}

// ------------------------------------------------------------ the service

type AcceptFn = Box<dyn Fn(Duplex, Instant) -> Result<Accepted, TlsError> + Send + Sync>;

/// How long [`Listen::stop`] waits for the threads of the connections it
/// closed (a handshake or unpaired connection ends at once; one the
/// connection layer serves ends when its reader does).
pub const LISTEN_STOP_WAIT: Duration = Duration::from_secs(5);

struct Limiters {
    per_addr: limits::AddrTable,
    global: limits::Global,
    unpaired: limits::AddrTable,
}

struct Bound {
    /// The address asked for (the configuration's).
    asked: SocketAddr,
    /// The address bound.
    local: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct State {
    current: Option<Bound>,
    error: Option<String>,
    stopped: bool,
}

struct Inner {
    devices: Arc<dyn DevicesPort>,
    sink: Arc<dyn ConnSink>,
    log: LogSink,
    limits: NetLimits,
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    accept: AcceptFn,
    state: Mutex<State>,
    limiters: Mutex<Limiters>,
    handshakes: limits::Gate,
    unpaired: limits::Gate,
    per_device: Mutex<HashMap<KeyId, usize>>,
    /// Every connection this listener accepted and has not seen end (from
    /// its handshake on), for closing them when the listener is disabled
    /// or stopped.
    live: Mutex<HashMap<u64, ShutdownHandle>>,
    next_live: AtomicU64,
    /// Entries of `live` still held by their threads (a closed one stays
    /// counted until its thread lets go): what [`Listen::stop`] waits for.
    held: AtomicUsize,
    /// [`Listen::stop`] ran: a connection registered afterwards is shut
    /// down at once.
    stopped: AtomicBool,
    /// Bumped when the listener is disabled: a handshake that started
    /// before is not handed on.
    epoch: AtomicU64,
    timer: timer::Timer,
    summary: summary::Summary,
    /// The last accept error logged (ms since the service started).
    last_error_log: AtomicU64,
    started: Instant,
}

/// The daemon's TLS listener service. Dropping it stops it.
pub struct Listen {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Listen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listen")
            .field("local_addr", &self.local_addr())
            .finish_non_exhaustive()
    }
}

impl Listen {
    /// A listener service, not listening yet ([`Listen::reconfigure`]
    /// binds).
    pub fn new(d: ListenDeps) -> Result<Self, String> {
        let cfg = crabitty_session_tls::server_config(d.daemon_key)
            .map_err(|e| format!("TLS server configuration: {e}"))?;
        let accept: AcceptFn = Box::new(move |io, deadline| {
            TlsTransport::accept_with(
                io,
                Arc::clone(&cfg),
                PeerKind::Tls,
                deadline,
                ConnPolicy::default(),
            )
        });
        let now = (d.clock)();
        let l = d.limits;
        let timer = timer::Timer::start().map_err(|e| format!("listener timer: {e}"))?;
        let summary =
            summary::Summary::start(l.summary_every, d.access, d.alert, Arc::clone(&d.log))
                .map_err(|e| format!("listener summary: {e}"))?;
        Ok(Self {
            inner: Arc::new(Inner {
                devices: d.devices,
                sink: d.sink,
                log: d.log,
                limits: l,
                clock: d.clock,
                accept,
                state: Mutex::new(State::default()),
                limiters: Mutex::new(Limiters {
                    per_addr: limits::AddrTable::new(l.per_addr_handshakes, l.addr_table),
                    global: limits::Global::new(l.global_handshakes, now),
                    unpaired: limits::AddrTable::new(l.per_addr_unpaired, l.addr_table),
                }),
                handshakes: limits::Gate::new(l.max_handshakes),
                unpaired: limits::Gate::new(l.max_unpaired),
                per_device: Mutex::new(HashMap::new()),
                live: Mutex::new(HashMap::new()),
                next_live: AtomicU64::new(0),
                held: AtomicUsize::new(0),
                stopped: AtomicBool::new(false),
                epoch: AtomicU64::new(0),
                timer,
                summary,
                last_error_log: AtomicU64::new(0),
                started: Instant::now(),
            }),
        })
    }

    /// Applies `[sessiond.listen]` (live, 6.1): off closes the listener and
    /// its connections; an address binds (or rebinds, keeping established
    /// connections). On error the previous listener stays when the policy
    /// still allows its address; the error is returned, logged and kept
    /// for [`Listen::last_error`].
    pub fn reconfigure(&self, c: &ListenConfig) -> Result<(), String> {
        self.inner.reconfigure(c)
    }

    /// The bound address, if listening.
    #[must_use]
    pub fn local_addr(&self) -> Option<SocketAddr> {
        lock(&self.inner.state).current.as_ref().map(|b| b.local)
    }

    /// Why the last reconfiguration failed, if it did.
    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        lock(&self.inner.state).error.clone()
    }

    /// The failure counters since start (6.3; `DaemonInfo`, `doctor`).
    #[must_use]
    pub fn counters(&self) -> DaemonCounters {
        self.inner.summary.counters()
    }

    /// Connections this listener accepted that are still open.
    #[must_use]
    pub fn live_connections(&self) -> usize {
        lock(&self.inner.live).len()
    }

    /// Serves a connection whose server handshake someone else ran (the
    /// broker link's data sockets, WP-BROKERD: `TlsTransport::accept_with`
    /// over the data socket with `PeerKind::Broker`): the registry lookup,
    /// then the connection layer or the unpaired path with its limits
    /// (6.3: per-source limits count the broker as one source; the
    /// per-device and unpaired limits apply). Blocks for the unpaired
    /// path (at most its lifetime, 10 s). Works whether or not this
    /// listener is bound.
    pub fn serve_accepted(&self, a: Accepted, from: Origin) {
        self.inner.after_handshake(a, from);
    }

    /// Handshakes running now.
    #[must_use]
    pub fn handshakes_running(&self) -> usize {
        self.inner.handshakes.used()
    }

    /// Stops listening, closes every accepted connection (handshakes and
    /// unpaired connections in progress too), waits until their threads
    /// let go of them ([`LISTEN_STOP_WAIT`] at most; a connection the
    /// connection layer serves ends with it), writes the last summary.
    /// Idempotent.
    pub fn stop(&self) {
        let bound = {
            let mut s = lock(&self.inner.state);
            if s.stopped {
                return;
            }
            s.stopped = true;
            s.current.take()
        };
        self.inner.stopped.store(true, Ordering::SeqCst);
        // A handshake finishing now is not handed on.
        self.inner.epoch.fetch_add(1, Ordering::SeqCst);
        if let Some(b) = bound {
            stop_bound(b, &self.inner.log);
        }
        self.inner.close_all();
        let until = Instant::now() + LISTEN_STOP_WAIT;
        while self.inner.held.load(Ordering::SeqCst) > 0 {
            if Instant::now() >= until {
                (self.inner.log)(&format!(
                    "network listener: connections still open {} s after the stop",
                    LISTEN_STOP_WAIT.as_secs()
                ));
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.inner.timer.stop();
        self.inner.summary.stop();
    }

    /// Counts a connection whose handshake runs outside the listener (the
    /// broker link's data sockets) among its live ones until the guard
    /// drops: the stop shuts it down and waits for it. Shut down at once
    /// when the listener is stopped.
    pub(crate) fn track(&self, h: ShutdownHandle) -> LiveGuard {
        self.inner.live_guard(h)
    }
}

impl Drop for Listen {
    fn drop(&mut self) {
        self.stop();
    }
}

// ------------------------------------------------------------ the daemon's service

/// Loads the daemon identity (from the key store; may block for a locked
/// keyring, so it runs on the service's own thread, never on the actor or
/// the start-up path). Called again after a daemon key switch
/// ([`ListenService::reload_key`]).
pub type KeyLoader = Arc<dyn Fn() -> Result<Arc<dyn KeySigner>, String> + Send + Sync>;

/// Everything [`ListenService::start`] needs but the key.
#[derive(Clone)]
pub struct ServiceDeps {
    /// The device registry; `None` (no registry, or a refused
    /// `devices.json`, 27.3 DEVICES) keeps the listener off.
    pub devices: Option<Arc<dyn DevicesPort>>,
    /// The connection layer.
    pub sink: Arc<dyn ConnSink>,
    /// The access log (summaries only).
    pub access: Option<AccessSink>,
    /// The summaries as events (`device.auth_failed`, 15).
    pub alert: Option<AlertSink>,
    /// The daemon's log.
    pub log: LogSink,
}

impl std::fmt::Debug for ServiceDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceDeps")
            .field("devices", &self.devices.is_some())
            .finish_non_exhaustive()
    }
}

enum Phase {
    /// Off and never wanted: nothing loaded.
    Idle,
    /// The key is loading on the start thread.
    Starting,
    /// Running.
    Ready(Listen),
    /// Cannot run (no registry, no key): why.
    Failed(String),
    Stopped,
}

struct ServiceState {
    phase: Phase,
    /// The configuration last asked for.
    wanted: ListenConfig,
    /// How to build the listener (kept: a key switch builds it again).
    key: KeyLoader,
    deps: ServiceDeps,
}

/// The listener as the daemon runs it (6.1): nothing happens while
/// `[sessiond.listen]` is off; the first time it is on, the daemon
/// identity is loaded on a thread of its own and the [`Listen`] is built,
/// then every configuration change is applied live
/// ([`ListenService::reconfigure`], from the configuration watcher).
pub struct ListenService {
    state: Arc<Mutex<ServiceState>>,
    log: LogSink,
    /// Ends the retry thread (dropped at the stop).
    retry_stop: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl std::fmt::Debug for ListenService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListenService")
            .field("local_addr", &self.local_addr())
            .finish_non_exhaustive()
    }
}

/// How often a listener that could not start (its key did not load, its
/// address was taken) tries again on its own.
pub const LISTEN_RETRY: Duration = Duration::from_secs(30);

impl ListenService {
    /// The service with the configuration at start.
    #[must_use]
    pub fn start(
        key: KeyLoader,
        deps: ServiceDeps,
        initial: &crabitty_config::services::SessiondListen,
    ) -> Self {
        Self::start_with_retry(key, deps, initial, LISTEN_RETRY)
    }

    /// [`ListenService::start`] with the retry interval (tests).
    #[must_use]
    pub fn start_with_retry(
        key: KeyLoader,
        deps: ServiceDeps,
        initial: &crabitty_config::services::SessiondListen,
        retry: Duration,
    ) -> Self {
        let log = Arc::clone(&deps.log);
        let s = Self {
            state: Arc::new(Mutex::new(ServiceState {
                phase: Phase::Idle,
                wanted: ListenConfig::default(),
                key,
                deps,
            })),
            log,
            retry_stop: Mutex::new(None),
        };
        s.reconfigure(initial);
        s.spawn_retry(retry);
        s
    }

    /// Tries again every `every` while the listener is wanted but not
    /// listening: a key that did not load (a locked key store at start)
    /// is loaded again, an address that was taken (a live-upgraded daemon
    /// whose predecessor still holds the port) is bound again. Ends with
    /// the service.
    fn spawn_retry(&self, every: Duration) {
        let weak = Arc::downgrade(&self.state);
        let log = Arc::clone(&self.log);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        *lock(&self.retry_stop) = Some(tx);
        let _ = std::thread::Builder::new()
            .name("listen-retry".into())
            .spawn(move || {
                // One wake-up per interval (the idle budget), and at once
                // at the stop (the sender is dropped).
                loop {
                    match rx.recv_timeout(every) {
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        _ => return,
                    }
                    let Some(state) = weak.upgrade() else {
                        return;
                    };
                    if matches!(lock(&state).phase, Phase::Stopped) {
                        return;
                    }
                    let mut s = lock(&state);
                    let wanted = s.wanted;
                    if wanted.address.is_none() {
                        continue;
                    }
                    match &s.phase {
                        Phase::Failed(_) => {
                            s.phase = Phase::Starting;
                            let (key, deps) = (Arc::clone(&s.key), s.deps.clone());
                            drop(s);
                            spawn_start_on(&state, &log, key, deps);
                        }
                        // A taken address, not one the policy refuses
                        // (that needs a configuration change).
                        Phase::Ready(l)
                            if l.local_addr().is_none()
                                && wanted.address.is_some_and(|a| {
                                    check_bind(a, wanted.allow_public).is_ok()
                                }) =>
                        {
                            let _ = l.reconfigure(&wanted);
                        }
                        _ => {}
                    }
                }
            });
    }

    /// Applies `[sessiond.listen]` (live). Errors are logged and kept
    /// ([`ListenService::status`]).
    pub fn reconfigure(&self, c: &crabitty_config::services::SessiondListen) {
        let wanted = match ListenConfig::from_config(c) {
            Ok(w) => w,
            Err(e) => {
                (self.log)(&format!("network listener: {e}; it is off"));
                ListenConfig::default()
            }
        };
        let mut s = lock(&self.state);
        s.wanted = wanted;
        let start = match &mut s.phase {
            Phase::Ready(l) => {
                let _ = l.reconfigure(&wanted);
                false
            }
            Phase::Idle => wanted.address.is_some(),
            Phase::Starting | Phase::Failed(_) | Phase::Stopped => false,
        };
        if start {
            s.phase = Phase::Starting;
            let (key, deps) = (Arc::clone(&s.key), s.deps.clone());
            drop(s);
            self.spawn_start(key, deps);
        }
    }

    /// After a daemon key switch (supporter-services 7.7): the listener
    /// presents only the new key. A running listener is stopped (its
    /// connections close; devices reconnect and verify the new key against
    /// the pin their `RotationAck` stored) and built again with the key
    /// the loader returns now; an idle or failed one picks the key up when
    /// it next starts.
    pub fn reload_key(&self) {
        let old = {
            let mut s = lock(&self.state);
            match s.phase {
                Phase::Ready(_) | Phase::Failed(_) => std::mem::replace(&mut s.phase, Phase::Idle),
                Phase::Idle | Phase::Starting | Phase::Stopped => return,
            }
        };
        if let Phase::Ready(l) = old {
            l.stop();
        }
        let wanted = lock(&self.state).wanted;
        if wanted.address.is_some() {
            let (key, deps) = {
                let mut s = lock(&self.state);
                if !matches!(s.phase, Phase::Idle) {
                    return;
                }
                s.phase = Phase::Starting;
                (Arc::clone(&s.key), s.deps.clone())
            };
            self.spawn_start(key, deps);
        }
    }

    fn spawn_start(&self, key: KeyLoader, deps: ServiceDeps) {
        spawn_start_on(&self.state, &self.log, key, deps);
    }

    /// The bound address (`DaemonInfoReply.listen`).
    #[must_use]
    pub fn local_addr(&self) -> Option<SocketAddr> {
        match &lock(&self.state).phase {
            Phase::Ready(l) => l.local_addr(),
            _ => None,
        }
    }

    /// Why the listener is not listening as configured, if it is not.
    #[must_use]
    pub fn status(&self) -> Option<String> {
        match &lock(&self.state).phase {
            Phase::Ready(l) => l.last_error(),
            Phase::Failed(e) => Some(e.clone()),
            Phase::Starting => Some("starting".into()),
            Phase::Idle | Phase::Stopped => None,
        }
    }

    /// The failure counters (`DaemonInfoReply.counters`, `doctor`).
    #[must_use]
    pub fn counters(&self) -> DaemonCounters {
        match &lock(&self.state).phase {
            Phase::Ready(l) => l.counters(),
            _ => DaemonCounters::default(),
        }
    }

    /// Stops the listener and closes its connections. Idempotent.
    pub fn stop(&self) {
        lock(&self.retry_stop).take();
        let old = std::mem::replace(&mut lock(&self.state).phase, Phase::Stopped);
        if let Phase::Ready(l) = old {
            l.stop();
        }
    }
}

/// Builds the listener on a thread of its own (the key may wait on a
/// keyring) and records the outcome in `state`.
fn spawn_start_on(
    state: &Arc<Mutex<ServiceState>>,
    log: &LogSink,
    key: KeyLoader,
    deps: ServiceDeps,
) {
    let st = Arc::clone(state);
    let lg = Arc::clone(log);
    let run = move || {
        let state = st;
        let log = lg;

        let made = deps
            .devices
            .ok_or_else(|| "no device registry; it stays off".to_owned())
            .and_then(|devices| match devices.refused() {
                // 4.2: a refused `devices.json` keeps the listener off.
                Some(why) => Err(format!(
                    "the device registry was refused ({why}); it stays off"
                )),
                None => Ok(devices),
            })
            .and_then(|devices| {
                let daemon_key = key()?;
                Listen::new(ListenDeps {
                    daemon_key,
                    devices,
                    sink: deps.sink,
                    access: deps.access,
                    alert: deps.alert,
                    log: Arc::clone(&deps.log),
                    limits: NetLimits::default(),
                    clock: Arc::new(Instant::now),
                })
            });
        let mut s = lock(&state);
        if matches!(s.phase, Phase::Stopped) {
            return;
        }
        match made {
            Ok(l) => {
                let _ = l.reconfigure(&s.wanted);
                s.phase = Phase::Ready(l);
            }
            Err(e) => {
                log(&format!("network listener: {e}"));
                s.phase = Phase::Failed(e);
            }
        }
    };
    let spawned = std::thread::Builder::new()
        .name("listen-start".into())
        .spawn(run);
    if let Err(e) = spawned {
        let why = format!("cannot start: {e}");
        log(&format!("network listener: {why}"));
        lock(state).phase = Phase::Failed(why);
    }
}

impl Drop for ListenService {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `DaemonInfoReply.listen` and `.counters` and the endpoints an
/// invitation offers (supporter-services 6.4, 7.1; J2).
impl crate::devices::ListenInfo for ListenService {
    fn address(&self) -> Option<String> {
        self.local_addr().map(|a| a.to_string())
    }

    /// The bound address when it names one interface; a wildcard bind
    /// (allowed only with the public opt-in, 6.1) offers none, because the
    /// daemon does not know which of its addresses a device can reach.
    fn endpoints(&self) -> Vec<String> {
        self.local_addr()
            .filter(|a| !a.ip().is_unspecified())
            .map(|a| vec![a.to_string()])
            .unwrap_or_default()
    }

    fn counters(&self) -> DaemonCounters {
        ListenService::counters(self)
    }
}

/// A [`crate::devices::ListenInfo`] for a listener built after the device
/// registry (the daemon starts the listener once the actor runs).
#[derive(Clone, Default)]
pub struct LateListen(pub Arc<std::sync::OnceLock<Arc<dyn crate::devices::ListenInfo>>>);

impl std::fmt::Debug for LateListen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LateListen")
    }
}

impl crate::devices::ListenInfo for LateListen {
    fn address(&self) -> Option<String> {
        self.0.get().and_then(|l| l.address())
    }
    fn endpoints(&self) -> Vec<String> {
        self.0.get().map(|l| l.endpoints()).unwrap_or_default()
    }
    fn counters(&self) -> DaemonCounters {
        self.0.get().map(|l| l.counters()).unwrap_or_default()
    }
}

/// [`crate::devices::ListenInfo`] of a bare [`Listen`] (tests build one
/// directly, 23.3).
impl crate::devices::ListenInfo for Listen {
    fn address(&self) -> Option<String> {
        self.local_addr().map(|a| a.to_string())
    }
    fn endpoints(&self) -> Vec<String> {
        self.local_addr()
            .filter(|a| !a.ip().is_unspecified())
            .map(|a| vec![a.to_string()])
            .unwrap_or_default()
    }
    fn counters(&self) -> DaemonCounters {
        Listen::counters(self)
    }
}

/// The address that reaches a listener bound to `a` from this host.
fn wake_addr(a: SocketAddr) -> SocketAddr {
    let mut w = a;
    if a.ip().is_unspecified() {
        w.set_ip(match a.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    w
}

/// Stops an accept thread: sets its flag, wakes its blocked `accept` with
/// a connection of our own, joins it. If the wake-up cannot connect, the
/// thread is left to end at its next accepted connection.
fn stop_bound(mut b: Bound, log: &LogSink) {
    b.stop.store(true, Ordering::SeqCst);
    match TcpStream::connect_timeout(&wake_addr(b.local), Duration::from_secs(1)) {
        Ok(s) => {
            drop(s);
            if let Some(t) = b.thread.take() {
                let _ = t.join();
            }
        }
        Err(e) => log(&format!(
            "network listener: stopping {} without a wake-up ({e})",
            b.local
        )),
    }
}

impl Inner {
    fn reconfigure(self: &Arc<Self>, c: &ListenConfig) -> Result<(), String> {
        let mut s = lock(&self.state);
        if s.stopped {
            return Err("the listener is stopped".into());
        }
        let Some(addr) = c.address else {
            let old = s.current.take();
            s.error = None;
            drop(s);
            if let Some(b) = old {
                let local = b.local;
                stop_bound(b, &self.log);
                self.epoch.fetch_add(1, Ordering::SeqCst);
                self.close_all();
                (self.log)(&format!("network listener: stopped listening on {local}"));
            }
            return Ok(());
        };
        if let Err(e) = check_bind(addr, c.allow_public) {
            let msg = e.to_string();
            // The policy now refusing the current address too ends it.
            let refused_now = s
                .current
                .as_ref()
                .is_some_and(|b| check_bind(b.asked, c.allow_public).is_err());
            let old = if refused_now { s.current.take() } else { None };
            s.error = Some(msg.clone());
            drop(s);
            if let Some(b) = old {
                stop_bound(b, &self.log);
                self.epoch.fetch_add(1, Ordering::SeqCst);
                self.close_all();
            }
            (self.log)(&format!("network listener: {msg}"));
            return Err(msg);
        }
        if s.current.as_ref().is_some_and(|b| b.asked == addr) {
            s.error = None;
            return Ok(());
        }
        let listener = match TcpListener::bind(addr) {
            Ok(l) => l,
            Err(e) => {
                let msg = match &s.current {
                    Some(b) => format!(
                        "cannot listen on {addr}: {e}; still listening on {}",
                        b.local
                    ),
                    None => format!("cannot listen on {addr}: {e}"),
                };
                s.error = Some(msg.clone());
                drop(s);
                (self.log)(&format!("network listener: {msg}"));
                return Err(msg);
            }
        };
        let local = listener.local_addr().map_err(|e| e.to_string())?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let inner = Arc::clone(self);
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("listen-accept".into())
                .spawn(move || inner.accept_loop(&listener, &stop))
                .map_err(|e| format!("cannot start the accept thread: {e}"))?
        };
        let old = s.current.replace(Bound {
            asked: addr,
            local,
            stop,
            thread: Some(thread),
        });
        s.error = None;
        drop(s);
        if let Some(b) = old {
            // A rebind: the old address stops accepting, its connections
            // stay.
            stop_bound(b, &self.log);
        }
        (self.log)(&format!("network listener: listening on {local}"));
        Ok(())
    }

    fn close_all(&self) {
        let all: Vec<ShutdownHandle> = lock(&self.live).drain().map(|(_, h)| h).collect();
        for h in all {
            h.shutdown();
        }
    }

    fn accept_loop(self: &Arc<Self>, l: &TcpListener, stop: &AtomicBool) {
        loop {
            match l.accept() {
                Ok((sock, from)) => {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    self.on_accept(sock, from);
                }
                Err(e) => {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    // Out of descriptors and the like: back off, log at
                    // most once a minute.
                    self.log_limited(&format!("network listener: accept failed: {e}"));
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    fn log_limited(&self, line: &str) {
        let now = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let last = self.last_error_log.load(Ordering::Relaxed);
        if (last == 0 || now.saturating_sub(last) >= 60_000)
            && self
                .last_error_log
                .compare_exchange(last, now.max(1), Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            (self.log)(line);
        }
    }

    /// The pre-authentication gates; the socket is closed (dropped) when
    /// one says no.
    fn on_accept(self: &Arc<Self>, sock: TcpStream, from: SocketAddr) {
        if self.sink.stopping() {
            return;
        }
        let now = (self.clock)();
        let allowed = {
            let mut l = lock(&self.limiters);
            l.per_addr.take(from.ip(), now) && l.global.take(now)
        };
        if !allowed {
            self.summary.note(summary::Event::RateLimited);
            return;
        }
        let Some(slot) = self.handshakes.enter() else {
            self.summary.note(summary::Event::RateLimited);
            return;
        };
        let epoch = self.epoch.load(Ordering::SeqCst);
        let inner = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("listen-handshake".into())
            .spawn(move || inner.handshake(sock, from, slot, epoch));
        if spawned.is_err() {
            self.summary.note(summary::Event::RateLimited);
        }
    }

    fn handshake(
        self: &Arc<Self>,
        sock: TcpStream,
        from: SocketAddr,
        slot: limits::Slot,
        epoch: u64,
    ) {
        let _ = sock.set_nodelay(true);
        let io = match Duplex::tcp(sock) {
            Ok(io) => io,
            Err(_) => {
                drop(slot);
                self.summary.note(summary::Event::AuthFailure);
                return;
            }
        };
        // Live from the handshake on, until the connection is handed on:
        // the stop ends a handshake in progress and waits for it.
        let _live = self.live_guard(io.shutdown.clone());
        let accepted = (self.accept)(io, Instant::now() + self.limits.handshake_timeout);
        drop(slot);
        let a = match accepted {
            Ok(a) => a,
            Err(_) => {
                self.summary.note(summary::Event::AuthFailure);
                return;
            }
        };
        if self.epoch.load(Ordering::SeqCst) != epoch {
            a.transport.shutdown();
            return;
        }
        self.after_handshake(a, Origin::Tcp(from));
    }

    /// The registry lookup and what follows it (5.1): a paired key is
    /// handed on, an unknown one takes the unpaired path on this thread.
    fn after_handshake(self: &Arc<Self>, a: Accepted, from: Origin) {
        if self.sink.stopping() || self.stopped.load(Ordering::SeqCst) {
            a.transport.shutdown();
            return;
        }
        let exporter: Arc<dyn ExporterSource> =
            Arc::new(TlsExporter(a.transport.exporter_handle()));
        match self.devices.lookup(&a.client_key) {
            Some((role, admin)) => {
                let conn = self.sink.next_id();
                self.hand_on(
                    a.transport,
                    &a.client_key,
                    from,
                    role,
                    admin,
                    conn,
                    exporter,
                    None,
                );
            }
            None => self.unpaired(a, from, exporter),
        }
    }

    fn peer(from: Origin, key: &PublicKey, role: Role, admin: bool) -> PeerInfo {
        PeerInfo {
            kind: from.kind(),
            admin,
            pid: None,
            uid: None,
            bridge_addr: from.addr_text(),
            device: Some(DeviceRef {
                key_id: key.key_id().hex(),
            }),
            role_ceiling: role,
            scope: crabitty_session_transport::Scope::All,
            account: None,
            account_id: None,
            integrity: None,
        }
    }

    /// Hands a paired connection to the connection layer.
    #[allow(clippy::too_many_arguments)]
    fn hand_on(
        self: &Arc<Self>,
        mut t: TlsTransport,
        key: &PublicKey,
        from: Origin,
        role: Role,
        admin: bool,
        conn: ConnId,
        exporter: Arc<dyn ExporterSource>,
        hello: Option<Vec<u8>>,
    ) {
        let Some(device) = self.device_slot(key.key_id()) else {
            self.summary.note(summary::Event::RateLimited);
            t.shutdown();
            return;
        };
        t.set_peer(Self::peer(from, key, role, admin));
        let live = self.live_guard(t.shutdown_handle());
        let c = netconn::NetConn::new(t, hello, vec![Box::new(device), Box::new(live)]);
        self.sink.serve(conn, Box::new(c), exporter);
    }

    fn unpaired(self: &Arc<Self>, a: Accepted, from: Origin, exporter: Arc<dyn ExporterSource>) {
        let Accepted {
            transport: mut t,
            client_key: key,
        } = a;
        let now = (self.clock)();
        let allowed = lock(&self.limiters).unpaired.take(from.source(), now);
        let slot = if allowed { self.unpaired.enter() } else { None };
        let Some(slot) = slot else {
            self.summary.note(summary::Event::RateLimited);
            self.summary.note(summary::Event::UnpairedClosed);
            t.shutdown();
            return;
        };
        let peer = Self::peer(from, &key, Role::ReadOnly, false);
        t.set_peer(peer.clone());
        let conn = self.sink.next_id();
        let armed = self.timer.arm(
            Instant::now() + self.limits.unpaired_lifetime,
            t.shutdown_handle(),
        );
        let live = self.live_guard(t.shutdown_handle());
        let server = self.sink.server_info();
        let outcome = unpaired::run(
            &mut t,
            &key,
            &server,
            &peer,
            self.devices.as_ref(),
            exporter.as_ref(),
        );
        drop(armed);
        drop(live);
        drop(slot);
        match outcome {
            unpaired::Outcome::Paired { hello, peer } => {
                // The registry's answer for this connection (7.3 step 4):
                // the role it was paired with.
                let (role, admin) = (peer.role_ceiling, peer.admin);
                self.hand_on(t, &key, from, role, admin, conn, exporter, Some(hello));
            }
            unpaired::Outcome::Refused => {
                self.summary.note(summary::Event::AuthFailure);
                self.summary.note(summary::Event::UnpairedClosed);
                t.shutdown();
            }
            unpaired::Outcome::Closed(_) => {
                self.summary.note(summary::Event::UnpairedClosed);
                t.shutdown();
            }
        }
    }

    fn device_slot(self: &Arc<Self>, k: KeyId) -> Option<DeviceSlot> {
        let mut m = lock(&self.per_device);
        let n = m.entry(k).or_insert(0);
        if *n >= self.limits.per_device {
            if *n == 0 {
                m.remove(&k);
            }
            return None;
        }
        *n += 1;
        Some(DeviceSlot {
            inner: Arc::clone(self),
            key: k,
        })
    }

    fn live_guard(self: &Arc<Self>, h: ShutdownHandle) -> LiveGuard {
        let id = self.next_live.fetch_add(1, Ordering::Relaxed);
        self.held.fetch_add(1, Ordering::SeqCst);
        lock(&self.live).insert(id, h.clone());
        // Registered after the stop drained the list: closed here.
        if self.stopped.load(Ordering::SeqCst) {
            lock(&self.live).remove(&id);
            h.shutdown();
        }
        LiveGuard {
            inner: Arc::clone(self),
            id,
        }
    }
}

/// A place among a device key's live connections.
struct DeviceSlot {
    inner: Arc<Inner>,
    key: KeyId,
}

impl Drop for DeviceSlot {
    fn drop(&mut self) {
        let mut m = lock(&self.inner.per_device);
        if let Some(n) = m.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(&self.key);
            }
        }
    }
}

/// An entry in the listener's live list.
pub(crate) struct LiveGuard {
    inner: Arc<Inner>,
    id: u64,
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        lock(&self.inner.live).remove(&self.id);
        self.inner.held.fetch_sub(1, Ordering::SeqCst);
    }
}
