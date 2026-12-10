//! The daemon of a Linux, macOS or Windows host, able to hand over to a
//! new one (spec 4.2, 4.4): the start-up of `actor::run_daemon`, step for
//! step, plus what a live upgrade needs around the actor:
//!
//! - panes from [`UpgradeFactory`] (gated, releasable; `pane.rs`);
//! - the persistence port wrapped by [`CapturePersist`], which keeps every
//!   session's latest layout document and launch facts in memory (the
//!   files are debounced; the hand-over must not be);
//! - the accept loop run here, not by `actor::start`, so the listener can
//!   be dropped at the commit point and bound again if the new daemon fails;
//!   it keeps every accepted transport's shutdown handle, so the clients
//!   can be disconnected before the panes are quiesced (they resume against
//!   whichever daemon serves next, 6.10);
//! - the upgrade request endpoint ([`super::request_path`]): on Unix a
//!   socket beside the daemon's, in the same checked private directory,
//!   mode 0600, peers of our uid only; on Windows the upgrade pipe
//!   (`super::win`). `sessiond --upgrade` connects to it.
//!
//! The old side's steps are `upgrade` (Unix; `super::win::upgrade` on
//! Windows) and [`hand_over`]; the new side's `take_over` (Unix;
//! `super::win::take_over`). The module comment of `super::wire` gives the
//! message order and the commit point.
//!
//! Where the systems differ (each place is marked in the code):
//!
//! - Linux starts the new daemon from the checked executable's open
//!   descriptor (`/proc/self/fd/N`); macOS from its checked path, and the
//!   hello counts only if the path still names the checked file
//!   (`binary::same_file`). Windows starts nothing: the new launcher's
//!   `sessiond --upgrade` starts its own version's daemon.
//! - The new daemon's proof that its parent holds the endpoint: Linux reads
//!   the lock's holder from `/proc/locks`; macOS is passed the lock's open
//!   description as descriptor 4 and checks it
//!   (`crabitty_pty::handover::lock_proof`); on Windows both ends of the
//!   upgrade pipe check the other's account and integrity level, and the
//!   old daemon takes only the process the request named.
//! - A live pane travels as `Pane` with its master and pidfd (Linux), as
//!   `PaneAt` with its master and the program's start time (macOS), or as
//!   `PaneHosted` with a claim on its pane host (Windows), which the new
//!   daemon takes only once the hand-over commits.
//! - Commit: on Unix the old daemon stops listening and passes the start
//!   lock; on Windows it keeps its pipe instance (refusing every client)
//!   until the new daemon bound a further instance of the same name, so the
//!   endpoint is never without one.

use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::{ClientKind, ControlMsg, Message, Role, SessionInfo};
use crabitty_session_transport::{
    Endpoint, Listener, ListenerStopper, PeerInfo, PeerKind, ShutdownHandle, TransportError,
};

use super::pane::{Adopted, Adoptions, Live, Registry, UpgradeFactory};
use super::wire::{self, Channel, Msg, RecvFd};
use crate::actor::{ActorHandle, ConnServer, Ports, Services};
use crate::msg::{
    AccessRecord, ActorMsg, CloseReason, ConnId, ConnInfo, ConnPort, LaunchFacts, Persist,
    ShutdownReason, StreamCmd,
};
use crate::{DaemonError, DaemonOptions};

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn log(m: &str) {
    eprintln!("{}: upgrade: {m}", crabitty_brand::SESSION_BINARY_NAME);
}

/// How long the old daemon waits for the new one's hello.
pub(super) const HELLO_WAIT: Duration = Duration::from_secs(20);
/// How long the old daemon waits for `Ready` after the last pane.
pub(super) const READY_WAIT: Duration = Duration::from_secs(60);
/// How long the new daemon waits for each frame before `Ready`, and the
/// old one for `Bound`.
pub(super) const STEP_WAIT: Duration = Duration::from_secs(30);
/// How long the new daemon waits for the old one's services to stop.
pub(super) const RELEASE_WAIT: Duration = Duration::from_secs(30);
/// How long the old daemon waits for its connections to close.
const DISCONNECT_WAIT: Duration = Duration::from_secs(3);
/// How long a take-over waits for the endpoint's lock.
#[cfg(unix)]
const BIND_WAIT: Duration = Duration::from_secs(3);

// ------------------------------------------------------------ test hooks

/// Failure injection for tests (debug builds only): when the file named by
/// `<ENV_PREFIX>_TEST_UPGRADE_FAIL_FILE` holds `step`, that step fails
/// (both daemons read it; a test empties the file to let the next attempt
/// through). When it holds `stall-<step>`, the process writes its id to
/// the same file name with `.pid` added and waits there for two minutes
/// (a test kills it in the middle of the hand-over).
pub(super) fn fail_point(step: &str) -> Result<(), String> {
    if !cfg!(debug_assertions) {
        return Ok(());
    }
    let var = format!("{}_TEST_UPGRADE_FAIL_FILE", crabitty_brand::ENV_PREFIX);
    let Some(p) = std::env::var_os(var) else {
        return Ok(());
    };
    match std::fs::read_to_string(&p) {
        Ok(s) if s.trim() == step => Err(format!("injected failure at {step}")),
        Ok(s) if s.trim().strip_prefix("stall-") == Some(step) => {
            let mut pid_file = p;
            pid_file.push(".pid");
            let _ = std::fs::write(pid_file, std::process::id().to_string());
            std::thread::sleep(Duration::from_secs(120));
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The conformance revision the old daemon reports for its engines: this
/// build's, or (debug builds only, tests of a revision change, spec 4.4)
/// `<ENV_PREFIX>_TEST_UPGRADE_REV`.
fn reported_rev() -> u32 {
    let own = crabitty_vt_core::CONFORMANCE_REV;
    if !cfg!(debug_assertions) {
        return own;
    }
    std::env::var(format!("{}_TEST_UPGRADE_REV", crabitty_brand::ENV_PREFIX))
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(own)
}

/// Debug builds: writes this process's open descriptors (Linux: `readlink`
/// of `/proc/self/fd/*`; macOS: the kind of each `/dev/fd/N`, as `stat`
/// says it) to the file `<ENV_PREFIX>_TEST_UPGRADE_FDS` names (the
/// descriptor leak test; the daemon is not dumpable, so the test cannot
/// read them itself). Windows: nothing.
fn report_fds() {
    #[cfg(unix)]
    {
        if !cfg!(debug_assertions) {
            return;
        }
        let var = format!("{}_TEST_UPGRADE_FDS", crabitty_brand::ENV_PREFIX);
        let Some(p) = std::env::var_os(var) else {
            return;
        };
        let mut out = String::new();
        #[cfg(target_os = "macos")]
        for n in crate::hardening::inherited_fds() {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let kind = match std::fs::metadata(format!("/dev/fd/{n}")) {
                Ok(m) if m.file_type().is_socket() => "socket:".to_owned(),
                Ok(m) if m.file_type().is_fifo() => "pipe:".to_owned(),
                Ok(m) if m.file_type().is_char_device() => format!("chr:{:x}", m.rdev()),
                Ok(m) if m.is_file() => format!("file:{}", m.ino()),
                Ok(m) if m.is_dir() => "dir:".to_owned(),
                Ok(_) => "other:".to_owned(),
                Err(e) => format!("<{e}>"),
            };
            out.push_str(&format!("{n} {kind}\n"));
        }
        #[cfg(target_os = "linux")]
        if let Ok(rd) = std::fs::read_dir("/proc/self/fd") {
            let mut v: Vec<(i32, String)> = rd
                .filter_map(|e| {
                    let e = e.ok()?;
                    let n: i32 = e.file_name().to_str()?.parse().ok()?;
                    let t = std::fs::read_link(e.path()).ok()?;
                    Some((n, t.to_string_lossy().into_owned()))
                })
                .collect();
            v.sort();
            for (n, t) in v {
                out.push_str(&format!("{n} {t}\n"));
            }
        }
        let _ = std::fs::write(p, out);
    }
}

// ------------------------------------------------------- layout capture

/// The persistence port with every session's latest layout kept in memory
/// (the hand-over sends them, spec 4.4).
pub struct CapturePersist {
    inner: Option<Arc<dyn Persist>>,
    latest: Mutex<BTreeMap<SessionId, (LayoutDoc, Vec<LaunchFacts>)>>,
}

impl CapturePersist {
    fn new(inner: Option<Arc<dyn Persist>>) -> Self {
        Self {
            inner,
            latest: Mutex::new(BTreeMap::new()),
        }
    }

    fn get(&self, s: SessionId) -> Option<(LayoutDoc, Vec<LaunchFacts>)> {
        lock(&self.latest).get(&s).cloned()
    }
}

impl Persist for CapturePersist {
    fn layout_changed(&self, s: SessionId, doc: &LayoutDoc, launch: &[LaunchFacts]) {
        lock(&self.latest).insert(s, (doc.clone(), launch.to_vec()));
        if let Some(p) = &self.inner {
            p.layout_changed(s, doc, launch);
        }
    }
    fn access(&self, r: AccessRecord) {
        if let Some(p) = &self.inner {
            p.access(r);
        }
    }
    fn access_try(&self, r: AccessRecord) -> crate::msg::Handed {
        match &self.inner {
            Some(p) => p.access_try(r),
            None => crate::msg::Handed::Closed,
        }
    }
    fn session_ended(&self, s: SessionId) {
        lock(&self.latest).remove(&s);
        if let Some(p) = &self.inner {
            p.session_ended(s);
        }
    }
    fn pane_closed(&self, s: SessionId, pane: PaneId) {
        if let Some(p) = &self.inner {
            p.pane_closed(s, pane);
        }
    }
    fn flush(&self) {
        if let Some(p) = &self.inner {
            p.flush();
        }
    }
}

// --------------------------------------------- in-process control client

struct LocalPort {
    tx: Mutex<Sender<ControlMsg>>,
}

impl ConnPort for LocalPort {
    fn send(&self, m: Message) -> bool {
        match m {
            Message::Control(c) => lock(&self.tx).send(c).is_ok(),
            _ => true,
        }
    }
    fn stream(&self, _: StreamCmd) {}
    fn close(&self) {}
}

/// An in-process control connection of this daemon's own user (a
/// read-write admin peer, as a local `ctl` command is).
struct ControlConn {
    id: ConnId,
    h: ActorHandle,
    rx: Receiver<ControlMsg>,
}

impl ControlConn {
    fn open(h: &ActorHandle) -> Self {
        let (tx, rx) = channel();
        let id = h.next_conn_id();
        h.register(
            id,
            ConnInfo {
                port: Arc::new(LocalPort { tx: Mutex::new(tx) }),
                kind: ClientKind::Ctl,
                features: 0,
                conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
                saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
                peer: PeerInfo {
                    kind: PeerKind::Local,
                    admin: true,
                    pid: Some(std::process::id()),
                    uid: crate::hardening::current_euid(),
                    bridge_addr: None,
                    device: None,
                    role_ceiling: Role::ReadWrite,
                    scope: crabitty_session_transport::Scope::All,
                    account: None,
                    account_id: crate::hardening::current_euid()
                        .map(crabitty_session_transport::AccountId::Uid),
                    integrity: None,
                },
                exporter: None,
            },
        );
        Self {
            id,
            h: h.clone(),
            rx,
        }
    }

    /// Sends `c` and waits for the first control answer.
    fn ask(&self, c: ControlMsg, wait: Duration) -> Option<ControlMsg> {
        while self.rx.try_recv().is_ok() {}
        self.h.post(ActorMsg::Control(self.id, c));
        self.rx.recv_timeout(wait).ok()
    }
}

impl Drop for ControlConn {
    fn drop(&mut self) {
        self.h
            .post(ActorMsg::ConnClosed(self.id, CloseReason::Closed));
    }
}

// ------------------------------------------------------------ accept loop

#[derive(Default)]
struct AcceptShared {
    /// Refuse new connections (an upgrade is disconnecting the clients).
    refusing: AtomicBool,
    /// Accepted transports' shutdown handles.
    conns: Mutex<Vec<(ConnId, ShutdownHandle, Instant)>>,
}

struct Accept {
    stopper: ListenerStopper,
    thread: Option<std::thread::JoinHandle<()>>,
    /// macOS: a copy of the endpoint lock's open description (the
    /// listener's), passed to a new daemon as descriptor 4 to prove that its
    /// parent holds the endpoint. It goes with the listener in
    /// [`Accept::stop`], so the lock is released at the commit point as
    /// before.
    #[cfg(target_os = "macos")]
    lock: Option<std::os::fd::OwnedFd>,
}

impl Accept {
    fn start(
        mut l: Listener,
        server: Arc<dyn ConnServer>,
        h: ActorHandle,
        shared: Arc<AcceptShared>,
    ) -> std::io::Result<Self> {
        let stopper = l.stopper();
        #[cfg(target_os = "macos")]
        let lock_copy = l.lock_fd().try_clone_to_owned().ok();
        let thread = std::thread::Builder::new()
            .name("sessiond-accept".into())
            .spawn(move || {
                loop {
                    match l.accept() {
                        Ok(t) => {
                            if h.stopping() || shared.refusing.load(Ordering::Acquire) {
                                t.shutdown();
                                continue;
                            }
                            let id = h.next_conn_id();
                            {
                                let mut c = lock(&shared.conns);
                                // Forget closed connections (not registered
                                // any more, and past any handshake).
                                let reg = h.connections();
                                c.retain(|(i, _, at)| {
                                    reg.get(*i).is_some() || at.elapsed() < Duration::from_secs(60)
                                });
                                c.push((id, t.shutdown_handle(), Instant::now()));
                            }
                            server.serve(id, t, h.clone());
                        }
                        Err(TransportError::Io(e))
                            if e.kind() == std::io::ErrorKind::ConnectionAborted =>
                        {
                            return;
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
            })?;
        Ok(Self {
            stopper,
            thread: Some(thread),
            #[cfg(target_os = "macos")]
            lock: lock_copy,
        })
    }

    /// Stops accepting and drops the listener (the socket file goes, the
    /// endpoint's lock is released; on Windows the pipe instance closes).
    fn stop(&mut self) {
        self.stopper.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        #[cfg(target_os = "macos")]
        {
            self.lock = None;
        }
    }
}

impl Drop for Accept {
    fn drop(&mut self) {
        self.stop();
    }
}

fn disconnect_all(shared: &AcceptShared) {
    for (_, s, _) in lock(&shared.conns).drain(..) {
        s.shutdown();
    }
}

/// Binds the endpoint, retrying while another daemon still holds its lock
/// (the old daemon releasing it at the commit point).
pub(super) fn bind(e: &Endpoint, wait: Duration) -> Result<Listener, DaemonError> {
    let until = Instant::now() + wait;
    loop {
        match Listener::bind(e) {
            Ok(l) => return Ok(l),
            Err(TransportError::Io(io))
                if io.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < until =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(TransportError::Io(io)) if io.kind() == std::io::ErrorKind::AddrInUse => {
                return Err(DaemonError::AlreadyRunning);
            }
            Err(TransportError::Unsafe(p)) => return Err(DaemonError::UnsafePath(p)),
            Err(other) => return Err(DaemonError::Transport(other)),
        }
    }
}

// -------------------------------------------------------- request endpoint

/// First bytes of an upgrade request.
pub const REQUEST_MAGIC: [u8; 8] = *b"CRBTUPR\0";

#[cfg(unix)]
struct RequestServer {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl RequestServer {
    fn start(
        path: PathBuf,
        serve: Arc<dyn Fn() -> Result<String, String> + Send + Sync>,
    ) -> std::io::Result<Self> {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        // Only the endpoint's lock holder gets here, so a leftover socket
        // is a crashed daemon's: removed (and only a socket).
        if let Ok(m) = std::fs::symlink_metadata(&path) {
            if !m.file_type().is_socket() {
                return Err(std::io::Error::other(format!(
                    "{} exists and is not a socket",
                    path.display()
                )));
            }
            std::fs::remove_file(&path)?;
        }
        let l = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let stop = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&stop);
        let me = rustix::process::geteuid().as_raw();
        let thread = std::thread::Builder::new()
            .name("sessiond-upgrade".into())
            .spawn(move || {
                for c in l.incoming() {
                    if s.load(Ordering::Acquire) {
                        return;
                    }
                    let Ok(mut c) = c else { continue };
                    // Our uid only (the directory is private as well).
                    let ok = crabitty_pty::handover::peer_cred(&c).is_ok_and(|p| p.uid == me);
                    if !ok {
                        continue;
                    }
                    let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut req = [0u8; 12];
                    if c.read_exact(&mut req).is_err()
                        || req[..8] != REQUEST_MAGIC
                        || u32::from_le_bytes([req[8], req[9], req[10], req[11]]) != wire::VERSION
                    {
                        let _ = reply(&mut c, Err("not an upgrade request of this version".into()));
                        continue;
                    }
                    let _ = reply(&mut c, serve());
                }
            })?;
        Ok(Self {
            path,
            stop,
            thread: Some(thread),
        })
    }
}

#[cfg(unix)]
impl Drop for RequestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Wakes the accept.
        let _ = UnixStream::connect(&self.path);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
fn reply(c: &mut UnixStream, r: Result<String, String>) -> std::io::Result<()> {
    let (status, text) = match r {
        Ok(t) => (0u8, t),
        Err(t) => (1u8, t),
    };
    let mut b = vec![status];
    b.extend_from_slice(&text.as_bytes()[..text.len().min(wire::MAX_TEXT)]);
    c.write_all(&b)
}

/// The client side of an upgrade request: `Ok` with the daemon's answer
/// once the new daemon holds the endpoint, `Err` with why not (the old
/// daemon still serves).
#[cfg(unix)]
pub fn request(path: &Path, wait: Duration) -> Result<String, String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let me = rustix::process::geteuid().as_raw();
    let m = std::fs::symlink_metadata(path).map_err(|e| {
        format!(
            "no running daemon accepts upgrades ({}: {e})",
            path.display()
        )
    })?;
    if !m.file_type().is_socket() || m.uid() != me {
        return Err(format!("{}: not our daemon's socket", path.display()));
    }
    let mut c = UnixStream::connect(path).map_err(|e| format!("{}: {e}", path.display()))?;
    match crabitty_pty::handover::peer_cred(&c) {
        Ok(p) if p.uid == me => {}
        _ => return Err("the upgrade endpoint is not our daemon's".into()),
    }
    let mut req = REQUEST_MAGIC.to_vec();
    req.extend_from_slice(&wire::VERSION.to_le_bytes());
    // The time limit before the request: macOS refuses to set one once the
    // peer has closed, and a daemon that refuses answers and closes at once.
    c.set_read_timeout(Some(wait)).map_err(|e| e.to_string())?;
    c.write_all(&req).map_err(|e| e.to_string())?;
    let mut b = Vec::new();
    c.take(1 + wire::MAX_TEXT as u64)
        .read_to_end(&mut b)
        .map_err(|e| format!("no answer from the daemon: {e}"))?;
    let Some((&status, text)) = b.split_first() else {
        return Err("the daemon closed the request without an answer".into());
    };
    let text = String::from_utf8_lossy(text).into_owned();
    if status == 0 { Ok(text) } else { Err(text) }
}

// ------------------------------------------------------------- the daemon

/// The executable a Unix daemon starts again for an upgrade, and what its
/// start trusted on the way to it (`binary::record_start`).
#[cfg(unix)]
pub(super) struct Exe {
    binary: Option<PathBuf>,
    started: crabitty_privilege::chain::Started,
}

#[cfg(unix)]
impl Exe {
    fn record() -> Self {
        let binary = super::binary::own_executable();
        let started = binary
            .as_deref()
            .map(super::binary::record_start)
            .unwrap_or_default();
        Self { binary, started }
    }
}

/// Windows starts no executable for an upgrade (the new launcher starts
/// its own version's daemon).
#[cfg(windows)]
pub(super) struct Exe;

#[cfg(windows)]
impl Exe {
    fn record() -> Self {
        Self
    }
}

/// What a daemon taking over starts with: the hand-over channel
/// (descriptor 3) and, on macOS, the old daemon's endpoint lock as the
/// proof that the channel's other end holds the endpoint (descriptor 4).
#[cfg(unix)]
pub struct TakeOver {
    /// The hand-over channel.
    pub channel: UnixStream,
    /// The passed endpoint lock (macOS; `None` on Linux).
    pub lock: Option<std::fs::File>,
}

/// What a daemon taking over starts with on Windows: nothing yet (it
/// connects to the old daemon's upgrade pipe, `super::win::take_over`).
#[cfg(windows)]
pub struct TakeOver;

/// What a running upgradable daemon holds besides the actor.
pub(super) struct Ctx {
    pub(super) o: DaemonOptions,
    #[cfg_attr(windows, allow(dead_code))]
    exe: Exe,
    pub(super) handle: ActorHandle,
    registry: Arc<Registry>,
    capture: Arc<CapturePersist>,
    /// What a listener bound again serves (Unix: a failed commit).
    #[cfg_attr(windows, allow(dead_code))]
    server: Arc<dyn ConnServer>,
    accept_shared: Arc<AcceptShared>,
    accept: Mutex<Option<Accept>>,
    services: Arc<Services>,
    /// One upgrade at a time, and none while a window is handed over
    /// (`super::adopt`), which holds it as well.
    pub(super) busy: Arc<Mutex<()>>,
    /// After a successful hand-over: the channel on which the main thread
    /// says `Released` once the services stopped.
    released: Mutex<Option<Channel>>,
}

#[cfg(windows)]
impl Ctx {
    /// A hand-over went through: the new daemon holds the endpoint and
    /// this daemon is stopping.
    pub(super) fn handed_over(&self) -> bool {
        lock(&self.released).is_some()
    }
}

/// Run once the actor runs, before the endpoint is served (the take-over's
/// import).
pub(super) type AfterStart = Box<dyn FnOnce(&ActorHandle) + Send>;

/// How a daemon starts: fresh, or taking over.
pub(super) struct Start {
    pub(super) listener: Listener,
    pub(super) epoch: u64,
    pub(super) adopted: Adoptions,
    pub(super) dormant: Vec<crate::persist::DormantSession>,
}

/// The upgradable daemon's start-up (as `actor::run_daemon`, 4.2) and life.
pub fn run(o: DaemonOptions, take: Option<TakeOver>) -> Result<(), DaemonError> {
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
    let exe = Exe::record();
    let mut sources = crabitty_config::Sources::platform_default(o.config.clone());
    sources.overrides = Vec::new();
    match take {
        None => {
            let listener = bind(&o.endpoint, Duration::ZERO)?;
            // ---- everything below is after the bind ----
            if !o.foreground {
                crate::hardening::quiet_standard_streams();
            }
            crate::hardening::check_daemon_dirs(&o.dirs.state)?;
            let mut startup = crabitty_core::Startup::load_from(sources.clone(), None);
            for d in &startup.diagnostics {
                eprintln!("{}: config: {d}", crabitty_brand::SESSION_BINARY_NAME);
            }
            crate::actor::root_config(&mut startup, &sources)?;
            let start = Start {
                listener,
                epoch: crate::actor::random_epoch(),
                adopted: Adoptions::default(),
                dormant: Vec::new(),
            };
            serve(o, exe, sources, startup, start, None)
        }
        #[cfg(unix)]
        Some(t) => take_over(o, exe, sources, Channel::new(t.channel), t.lock),
        #[cfg(windows)]
        Some(TakeOver) => super::win::take_over(o, exe, sources),
    }
}

pub(super) fn serve(
    o: DaemonOptions,
    exe: Exe,
    sources: crabitty_config::Sources,
    startup: crabitty_core::Startup,
    start: Start,
    after_start: Option<AfterStart>,
) -> Result<(), DaemonError> {
    // The configuration snapshot the sharing list of the start comes from:
    // a reload seen later has a later number.
    let share_seq = crate::sharing::next_seq();
    let key_store: Arc<dyn crabitty_crypto::KeyStore> =
        Arc::new(crate::actor::open_key_store(&o.dirs.state));
    let mut cfg = crate::actor::actor_config(&startup.config, &o, start.epoch);
    cfg.info.key_id = crate::relay::cached_key_id(&o.dirs.state.join(crate::persist::SESSIOND_DIR));
    let late = Arc::new(OnceLock::new());
    let (mut ports, services): (Ports, Services) = crate::actor::daemon_ports(
        &o.dirs,
        &startup.config,
        &cfg,
        Some(key_store),
        &late,
        &crate::actor::PortOptions {
            sources: Some(sources.clone()),
            ..crate::actor::PortOptions::default()
        },
    )?;
    let handed: BTreeSet<SessionId> = start
        .dormant
        .iter()
        .map(crate::persist::DormantSession::id)
        .collect();
    ports.dormant.retain(|d| !handed.contains(&d.id()));
    ports.dormant.extend(start.dormant);
    let capture = Arc::new(CapturePersist::new(ports.persist.take()));
    ports.persist = Some(Arc::clone(&capture) as Arc<dyn Persist>);
    let server: Arc<dyn ConnServer> = Arc::new({
        let mut s = crate::actor::conn_server(&cfg, &startup.config, ports.plugins.clone());
        s.dial = ports.dial.clone();
        s
    });
    ports.share = crate::actor::share_port(&startup.config, &server);
    let share = ports.share.clone().map(crate::sharing::ShareWatch::new);
    let share_accounts = startup.config.sharing.accounts.clone();
    let control_watch = crate::control::ControlWatch::default();
    let watcher = crate::actor::watch_config(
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
    let broker_config = startup.config.clone();
    // Phase 6 (supporter-services 6.1): the TLS listener, as
    // `actor::run_daemon` starts it. After a live upgrade the old process
    // holds the port until it released its services: the listener's bind
    // fails at first and is tried again on its timer (TLS connections are
    // not handed over; devices reconnect).
    let listen_config = startup.config.sessiond.listen.clone();
    let listen_devices = ports.devices.clone();
    let listen_alert = crate::actor::auth_failed_alert(ports.events.clone(), "tls");
    let listen_access: Option<crate::listen::AccessSink> = ports.persist.clone().map(|p| {
        let sink: crate::listen::AccessSink = Arc::new(move |r| p.access(r));
        sink
    });
    let registry = Arc::new(Registry::default());
    let adopt_startup = startup.clone();
    let factory = Box::new(UpgradeFactory::new(
        startup,
        Arc::clone(&registry),
        Arc::clone(&start.adopted),
    ));
    let running = crate::actor::start(cfg, ports, factory, None, Arc::clone(&server))
        .map_err(|e| DaemonError::Failed(e.to_string()))?;
    let handle = running.handle.clone();
    let _ = late.set(handle.clone());
    control_watch.started(&handle);
    if let Some(f) = after_start {
        f(&handle);
    }
    if let Some(s) = &share {
        s.started(&handle, share_seq, share_accounts);
    }
    let listen = Arc::new(crate::listen::ListenService::start(
        services.phase6.key_loader(),
        crate::listen::ServiceDeps {
            devices: listen_devices,
            sink: Arc::new(crate::listen::ActorSink {
                handle: handle.clone(),
                server: Arc::clone(&server),
            }),
            access: listen_access,
            alert: listen_alert,
            log: Arc::new(|l: &str| log(l)),
        },
        &listen_config,
    ));
    services.phase6.set_listen(&listen);
    // Phase 6: the broker link (8.3). Brokered connections are not handed
    // over (they end with the old process, and devices resume); the new
    // registration of the same key replaces the old one at the broker
    // (4409, which the old link does not fight).
    if let Some(b) = &services.phase6.broker {
        b.attach(
            Arc::new(crate::listen::ActorSink {
                handle: handle.clone(),
                server: Arc::clone(&server),
            }),
            &broker_config,
        );
    }
    // Panes the actor did not claim (their session did not come back).
    for (k, a) in lock(&start.adopted).drain() {
        log(&format!(
            "session {} pane {}: not restored; its program is ended",
            k.0.0, k.1.0
        ));
        a.terminate();
    }
    // Before any client connects: what this daemon holds by itself.
    report_fds();
    let accept_shared = Arc::new(AcceptShared::default());
    let accept = Accept::start(
        start.listener,
        Arc::clone(&server),
        handle.clone(),
        Arc::clone(&accept_shared),
    )
    .map_err(|e| DaemonError::Failed(e.to_string()))?;
    #[cfg(unix)]
    let signals = stop_on_signals(handle.clone());
    let services = Arc::new(services);
    let ctx = Arc::new(Ctx {
        exe,
        handle: handle.clone(),
        registry,
        capture,
        server,
        accept_shared,
        accept: Mutex::new(Some(accept)),
        services: Arc::clone(&services),
        busy: Arc::default(),
        released: Mutex::new(None),
        o,
    });
    #[cfg(unix)]
    let request = {
        let c = Arc::clone(&ctx);
        let serve: Arc<dyn Fn() -> Result<String, String> + Send + Sync> =
            Arc::new(move || upgrade(&c));
        match RequestServer::start(super::request_path(&ctx.o.endpoint), serve) {
            Ok(r) => Some(r),
            Err(e) => {
                log(&format!("live upgrades are off: {e}"));
                None
            }
        }
    };
    #[cfg(windows)]
    let request = match super::win::RequestServer::start(Arc::clone(&ctx)) {
        Ok(r) => Some(r),
        Err(e) => {
            log(&format!("live upgrades are off: {e}"));
            None
        }
    };
    // Windows of this user may hand themselves over (window-handover 4).
    // Started after the take-over's panes were claimed above: the table is
    // this endpoint's from here on.
    let adopt = match super::adopt::Server::start(
        super::adopt_path(&ctx.o.endpoint),
        super::adopt::Deps {
            handle: handle.clone(),
            adopted: Arc::clone(&start.adopted),
            startup: adopt_startup,
            gate: Arc::clone(&ctx.busy),
        },
    ) {
        Ok(a) => Some(a),
        Err(e) => {
            log(&format!("windows cannot be handed over: {e}"));
            None
        }
    };
    let reason = running.wait();
    // The port goes before `Released`, so a successor can bind it.
    listen.stop();
    drop(request);
    drop(adopt);
    if reason != ShutdownReason::Upgrade {
        // `bye` on a clean stop (15.4).
        services.stop_relay(true);
    }
    drop(watcher);
    #[cfg(unix)]
    if let Some(s) = signals {
        s.close();
    }
    if let Some(mut a) = lock(&ctx.accept).take() {
        a.stop();
    }
    services.shutdown();
    let released = lock(&ctx.released).take();
    if let Some(ch) = released {
        // The new daemon may start its own services now.
        let _ = ch.send(&Msg::Released, &[]);
        // Windows: closing the server's end of a pipe drops what the
        // client has not read yet ("DisconnectNamedPipe", Microsoft
        // Learn), so this daemon waits, a moment at most, for the new one
        // to read `Released` and close its end first.
        #[cfg(windows)]
        {
            let _ = ch.set_deadline(Some(Duration::from_secs(2)));
            let _ = ch.recv();
        }
    }
    Ok(())
}

/// `SIGTERM`, `SIGHUP` and `SIGINT` stop the daemon (as
/// `actor::run_daemon`'s, which is private there).
#[cfg(unix)]
fn stop_on_signals(h: ActorHandle) -> Option<signal_hook::iterator::Handle> {
    use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGHUP, SIGINT]).ok()?;
    let handle = signals.handle();
    std::thread::Builder::new()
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
        })
        .ok()?;
    Some(handle)
}

// ------------------------------------------------------------- old side

/// The panes of one hand-over, quiesced.
struct Quiesced(Vec<(PaneId, Arc<Live>, super::pane::Quiet)>);

impl Quiesced {
    fn resume(&self) {
        for (_, l, _) in &self.0 {
            l.resume();
        }
    }
}

/// The old daemon's side of a live upgrade (spec 4.4) on Unix, on the
/// request thread. `Ok` once the new daemon holds the endpoint; on any
/// failure the old daemon serves on, every pane reading again.
#[cfg(unix)]
fn upgrade(ctx: &Arc<Ctx>) -> Result<String, String> {
    let Ok(one) = ctx.busy.try_lock() else {
        return Err("an upgrade is in progress, or a window is becoming a session".into());
    };
    if ctx.handle.stopping() {
        return Err("the daemon is stopping".into());
    }
    // Linux only: systemd would stop the unit with the old process. On
    // macOS nothing like it is checked: the new daemon's `setsid` (its
    // first act under `--detach`) takes it out of the job's process group,
    // which is what launchd ends when the job's main process exits.
    #[cfg(target_os = "linux")]
    super::systemd_unit_allows_upgrade(ctx.o.foreground, &|k| std::env::var_os(k))?;
    let binary = ctx
        .exe
        .binary
        .clone()
        .ok_or("the daemon's own executable is unknown")?;
    fail_point("spawn")?;
    let me = rustix::process::geteuid().as_raw();
    let file = super::binary::verify(&binary, me, &ctx.exe.started)?;
    let (ours, theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
    // Linux runs the checked file itself; macOS cannot run a descriptor, so
    // it runs the checked path and asks after the hello whether the path
    // still names that file (`binary::same_file`).
    #[cfg(target_os = "linux")]
    let mut cmd = std::process::Command::new(format!(
        "/proc/self/fd/{}",
        std::os::fd::AsRawFd::as_raw_fd(&file)
    ));
    #[cfg(not(target_os = "linux"))]
    let mut cmd = std::process::Command::new(&binary);
    {
        use std::os::unix::process::CommandExt;
        cmd.arg0(&binary);
    }
    cmd.args(["daemon", "--detach", "--take-over"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .current_dir("/");
    let theirs: std::os::fd::OwnedFd = theirs.into();
    // macOS: the endpoint lock's description goes along as descriptor 4,
    // the new daemon's proof that its parent holds the endpoint (Linux
    // reads the holder from `/proc/locks` instead and passes nothing).
    #[cfg(target_os = "macos")]
    let spawned = {
        let accept = lock(&ctx.accept);
        let proof = accept.as_ref().and_then(|a| a.lock.as_ref());
        crabitty_pty::handover::spawn_with_channel(&mut cmd, &theirs, proof)
    };
    #[cfg(not(target_os = "macos"))]
    let spawned = crabitty_pty::handover::spawn_with_channel(&mut cmd, &theirs, None);
    let mut child = spawned.map_err(|e| format!("cannot start {}: {e}", binary.display()))?;
    drop(theirs);
    #[cfg(target_os = "linux")]
    drop(file);
    let pid = child.id();
    let ch = Channel::new(ours);
    #[cfg(target_os = "linux")]
    let r = hand_over(ctx, &ch, pid, None);
    #[cfg(not(target_os = "linux"))]
    let r = {
        let same: &dyn Fn() -> Result<(), String> = &|| super::binary::same_file(&binary, &file);
        hand_over(ctx, &ch, pid, Some(same))
    };
    // The new daemon is our child until we exit: reap it whatever happens.
    let reap = move || {
        let _ = child.wait();
    };
    match r {
        Ok(()) => {
            // This daemon is leaving: it takes no window any more.
            std::mem::forget(one);
            let _ = std::thread::Builder::new()
                .name("sessiond-reap".into())
                .spawn(reap);
            Ok(format!(
                "the session daemon was handed over to process {pid}"
            ))
        }
        Err(e) => {
            log(&format!("failed, this daemon serves on: {e}"));
            let _ = ch.send(&Msg::Failed(clip(&e)), &[]);
            drop(ch);
            // It exits on its own once the channel closes; it holds no pane
            // it could end (an unclaimed PTY is released, never signalled).
            let _ = std::thread::Builder::new()
                .name("sessiond-reap".into())
                .spawn(reap);
            Err(e)
        }
    }
}

pub(super) fn clip(s: &str) -> String {
    let mut s = s.to_owned();
    s.truncate(wire::MAX_TEXT);
    while !s.is_char_boundary(s.len()) {
        s.pop();
    }
    s
}

/// The hello must come from the child this daemon started, in this
/// version.
pub fn check_hello(m: &Msg, child: u32) -> Result<(), String> {
    match m {
        Msg::Hello(h) if h.version != wire::VERSION => Err(format!(
            "the new daemon speaks hand-over version {}, this one {}",
            h.version,
            wire::VERSION
        )),
        Msg::Hello(h) if h.pid != child => {
            Err("the hand-over peer is not the started daemon".into())
        }
        Msg::Hello(_) => Ok(()),
        Msg::Failed(e) => Err(format!("the new daemon refused: {e}")),
        _ => Err("the new daemon did not say hello".into()),
    }
}

/// The old daemon's steps once the new one is connected (every system):
/// its hello (from `child`, and whatever `after_hello` asks besides), the
/// clients disconnected, the panes quiesced and sent, the commit. `Ok` once
/// the new daemon holds the endpoint; on any failure every pane reads
/// again and this daemon serves on.
pub(super) fn hand_over(
    ctx: &Arc<Ctx>,
    ch: &Channel,
    child: u32,
    after_hello: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<(), String> {
    let h = &ctx.handle;
    ch.set_deadline(Some(HELLO_WAIT))
        .map_err(|e| e.to_string())?;
    let (hello, _) = ch.recv().map_err(|e| e.to_string())?;
    check_hello(&hello, child)?;
    if let Some(check) = after_hello {
        check()?;
    }
    if let Msg::Hello(x) = &hello {
        log(&format!(
            "process {child} ({} {}) takes over",
            crabitty_brand::SESSION_BINARY_NAME,
            x.app_version
        ));
    }

    // The sessions (from the actor) and their layouts (captured).
    let infos = {
        let c = ControlConn::open(h);
        match c.ask(ControlMsg::ListSessions { dormant: false }, STEP_WAIT) {
            Some(ControlMsg::SessionList { sessions }) => sessions,
            _ => return Err("the actor did not list its sessions".into()),
        }
    };
    let (sessions, tmux, panes) = collect(ctx, &infos)?;

    // Clients go first (they resume against whichever daemon serves next),
    // so no input arrives once the panes are quiet.
    ctx.accept_shared.refusing.store(true, Ordering::Release);
    let result = (|| {
        disconnect_all(&ctx.accept_shared);
        let until = Instant::now() + DISCONNECT_WAIT;
        while !h.connections().is_empty() {
            if Instant::now() >= until {
                return Err("clients did not disconnect".to_owned());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let quiet = quiesce(ctx, &panes)?;
        let r = send_all(ctx, ch, sessions, tmux, &panes, &quiet).and_then(|()| commit(ctx, ch));
        match r {
            Ok(()) => {
                for (_, l, _) in &quiet.0 {
                    l.handed();
                }
                Ok(())
            }
            Err(e) => {
                quiet.resume();
                Err(e)
            }
        }
    })();
    match result {
        Ok(()) => {
            // No `bye` and no gap: the new daemon heartbeats next (15.4).
            ctx.services.stop_relay(false);
            ch.set_deadline(None).ok();
            *lock(&ctx.released) = Some(ch.try_clone().map_err(|e| e.to_string())?);
            h.post(ActorMsg::Shutdown(ShutdownReason::Upgrade));
            Ok(())
        }
        Err(e) => {
            ctx.accept_shared.refusing.store(false, Ordering::Release);
            Err(e)
        }
    }
}

type PaneList = Vec<(SessionId, PaneId)>;

/// Layout files, tmux names and panes of one hand-over.
type Collected = (Vec<Vec<u8>>, Vec<String>, PaneList);

fn collect(ctx: &Ctx, infos: &[SessionInfo]) -> Result<Collected, String> {
    let now = crate::actor::now_ms();
    let mut sessions = Vec::new();
    let mut tmux = Vec::new();
    let mut panes = Vec::new();
    for i in infos {
        if i.tmux {
            // Re-adopted by name; tmux keeps it (11.1).
            tmux.push(i.name.clone());
            continue;
        }
        let Some((doc, launch)) = ctx.capture.get(i.id) else {
            return Err(format!("session {} has no layout to hand over", i.id.0));
        };
        for f in &doc.panes {
            panes.push((i.id, f.pane));
        }
        // The session's last activity goes with it (remote-sessions spec
        // 27.1).
        let saved = crate::persist::SavedSession::new(now, i.created_ms, doc, &launch)
            .with_last_active(i.last_active_ms);
        sessions.push(saved.encode());
    }
    if panes.len() > wire::MAX_PANES as usize || sessions.len() > wire::MAX_SESSIONS {
        return Err("too many panes or sessions for one hand-over".into());
    }
    Ok((sessions, tmux, panes))
}

/// Windows: why a pane whose program runs in this daemon (its pane host
/// did not start, or there is no host program) stops an upgrade. Its
/// program would end with this daemon, so nothing is handed over.
#[cfg(windows)]
fn not_hosted(p: PaneId) -> String {
    format!(
        "pane %{} runs inside the daemon, without the program that keeps panes for sessions, \
         so it cannot move to a new daemon; close that pane or restart the daemon instead",
        p.0
    )
}

fn quiesce(ctx: &Ctx, panes: &PaneList) -> Result<Quiesced, String> {
    let mut q = Quiesced(Vec::new());
    for &(_, p) in panes {
        let Some(l) = ctx.registry.get(p) else {
            continue;
        };
        #[cfg(windows)]
        if !l.movable() && l.exit().is_none() {
            q.resume();
            return Err(not_hosted(p));
        }
        match l.quiesce() {
            // Windows: a running program with nothing to give (a pane in
            // this process that was not marked so) is never sent as one
            // that ended: the old daemon would close it at the commit.
            #[cfg(windows)]
            Ok(quiet) if quiet.fds.is_none() && quiet.exit.is_none() && l.exit().is_none() => {
                drop(quiet);
                l.resume();
                q.resume();
                return Err(not_hosted(p));
            }
            Ok(quiet) => q.0.push((p, l, quiet)),
            Err(e) => {
                l.resume();
                q.resume();
                return Err(e);
            }
        }
    }
    if let Err(e) = fail_point("quiesce") {
        q.resume();
        return Err(e);
    }
    Ok(q)
}

fn send_all(
    ctx: &Ctx,
    ch: &Channel,
    sessions: Vec<Vec<u8>>,
    tmux: Vec<String>,
    panes: &PaneList,
    quiet: &Quiesced,
) -> Result<(), String> {
    let h = &ctx.handle;
    let rev = reported_rev();
    let n = u32::try_from(panes.len()).map_err(|_| "too many panes")?;
    ch.set_deadline(Some(STEP_WAIT))
        .map_err(|e| e.to_string())?;
    ch.send(
        &Msg::Manifest(wire::Manifest {
            epoch: h.info().epoch,
            conformance_rev: rev,
            sessions: sessions
                .into_iter()
                .map(|saved| wire::SessionMsg { saved })
                .collect(),
            tmux,
            panes: n,
            max_instance: h
                .panes()
                .all()
                .iter()
                .map(|p| p.instance().0)
                .max()
                .unwrap_or(0),
        }),
        &[],
    )
    .map_err(|e| e.to_string())?;
    for &(sid, p) in panes {
        let handle = h.panes().get(p);
        let q = quiet.0.iter().find(|(id, _, _)| *id == p);
        let (state, params, seq) = match &handle {
            Some(ph) => {
                ph.snapshot(&crabitty_vt_core::snapshot::SaveOptions { history_rows: None })
            }
            None => return Err(format!("pane {} is not in the pane table", p.0)),
        };
        let mut state = state;
        state.conformance_rev = if rev == crabitty_vt_core::CONFORMANCE_REV {
            state.conformance_rev
        } else {
            rev
        };
        let snap = crabitty_session_proto::snapshot::encode(
            &state,
            &params,
            &crabitty_session_proto::snapshot::EncodeOptions {
                history_rows: None,
                inline_images: true,
                seq,
                input_ack: 0,
            },
        )
        .map_err(|e| format!("pane {}: {e}", p.0))?;
        let launch = handle
            .as_ref()
            .map(|ph| ph.pane().launch().clone())
            .unwrap_or_default();
        let size = match q {
            Some((_, l, _)) => l.size(),
            None => {
                let (c, r) = handle.as_ref().map_or((80, 24), |ph| ph.size());
                crabitty_pty::WinSize {
                    cols: c,
                    rows: r,
                    pixel_width: 0,
                    pixel_height: 0,
                }
            }
        };
        let (live, pid, exited, pending) = match q {
            Some((_, l, quiet)) => (
                quiet.fds.is_some(),
                if quiet.fds.is_some() { l.pid() } else { 0 },
                quiet
                    .fds
                    .is_none()
                    .then(|| quiet.exit.map_or((None, None), |s| (s.code, s.signal))),
                quiet.pending.clone(),
            ),
            // A pane without a program (a failed start): its screen.
            None => (false, 0, Some((None, None)), Vec::new()),
        };
        let pane = wire::PaneMsg {
            session: sid.0,
            pane: p.0,
            size: [
                size.cols.max(1),
                size.rows.max(1),
                size.pixel_width,
                size.pixel_height,
            ],
            launch: wire::LaunchMsg {
                profile: launch.profile.clone(),
                integrated: launch.integrated,
                integration_error: launch.integration_error.clone(),
                warning: launch.warning.clone(),
                program: launch.program.clone(),
                jobs_token: launch.jobs_token.as_ref().map(|t| t.as_str().to_owned()),
            },
            pid,
            live,
            exited,
            pending_input: pending,
            snapshot: snap.bytes,
        };
        let (msg, fds) = pane_frame(pane, q.and_then(|(_, _, quiet)| quiet.fds.as_ref()));
        ch.send(&msg, &fds).map_err(|e| e.to_string())?;
        // The connection it makes, when it is one: its fact goes with it.
        if let Some(r) = &launch.remote {
            let m = Msg::PaneRemote(wire::PaneRemoteMsg {
                session: sid.0,
                pane: p.0,
                remote: crabitty_core::launch::remote_to_wire(r),
                // The old daemon's record of the marks is its actor's, not
                // the pane's: the new daemon reads the mode again from
                // the next mark.
                marked: false,
            });
            ch.send(&m, &[]).map_err(|e| e.to_string())?;
        }
    }
    ch.send(&Msg::End, &[]).map_err(|e| e.to_string())?;
    ch.set_deadline(Some(READY_WAIT))
        .map_err(|e| e.to_string())?;
    match ch.recv().map_err(|e| e.to_string())?.0 {
        Msg::Ready => Ok(()),
        Msg::Failed(e) => Err(format!("the new daemon failed: {e}")),
        _ => Err("the new daemon broke the hand-over order".into()),
    }
}

/// One pane's frame and what travels beside it: a live program on Linux as
/// `Pane` with its master and pidfd, on macOS as `PaneAt` with its master
/// and the program's start time (whichever the pty crate's hand-over
/// names); a pane without a program as `Pane` alone.
#[cfg(unix)]
fn pane_frame(
    p: wire::PaneMsg,
    h: Option<&crabitty_pty::handover::PtyHandover>,
) -> (Msg, Vec<wire::SendFd<'_>>) {
    match h {
        Some(h) => match h.started_us() {
            Some(t) => (Msg::PaneAt(p, t), h.fds()),
            None => (Msg::Pane(p), h.fds()),
        },
        None => (Msg::Pane(p), Vec::new()),
    }
}

/// One pane's frame on Windows: a live program as `PaneHosted` with the
/// claim its armed host gave; nothing travels beside it.
#[cfg(windows)]
fn pane_frame(
    p: wire::PaneMsg,
    h: Option<&crabitty_pty::handover::PtyHandover>,
) -> (Msg, Vec<wire::SendFd<'_>>) {
    match h {
        Some(h) => (Msg::PaneHosted(p, h.claim.clone()), Vec::new()),
        None => (Msg::Pane(p), Vec::new()),
    }
}

/// The commit point on Windows: this daemon keeps its pipe instance of the
/// endpoint, refusing every client (it has since the clients were
/// disconnected), while the new daemon binds a further instance of the
/// same name and says `Bound`; only then is this instance closed. The
/// endpoint is never without an instance, so no client starts a third
/// daemon. If the new daemon fails, nothing has to be bound again: this
/// daemon accepts again once `hand_over` stops refusing.
#[cfg(windows)]
fn commit(ctx: &Ctx, ch: &Channel) -> Result<(), String> {
    ch.send(&Msg::Commit, &[]).map_err(|e| e.to_string())?;
    ch.set_deadline(Some(STEP_WAIT))
        .map_err(|e| e.to_string())?;
    match ch.recv() {
        Ok((Msg::Bound, _)) => {}
        Ok((Msg::Failed(e), _)) => {
            return Err(format!("the new daemon could not take the endpoint: {e}"));
        }
        Ok(_) => return Err("the new daemon broke the hand-over order".into()),
        Err(e) => return Err(e.to_string()),
    }
    if let Some(mut a) = lock(&ctx.accept).take() {
        a.stop();
    }
    Ok(())
}

/// The commit point: the old daemon stops listening (the new one binds);
/// if the new one cannot, this one binds again and serves on.
#[cfg(unix)]
fn commit(ctx: &Ctx, ch: &Channel) -> Result<(), String> {
    let start_lock = start_lock(&ctx.o.endpoint)?;
    if let Some(mut a) = lock(&ctx.accept).take() {
        a.stop();
    }
    let rebind = |why: String| -> Result<(), String> {
        match bind(&ctx.o.endpoint, BIND_WAIT) {
            Ok(l) => match Accept::start(
                l,
                Arc::clone(&ctx.server),
                ctx.handle.clone(),
                Arc::clone(&ctx.accept_shared),
            ) {
                Ok(a) => {
                    *lock(&ctx.accept) = Some(a);
                    Err(why)
                }
                Err(e) => Err(format!("{why}; and listening again failed: {e}")),
            },
            Err(e) => Err(format!("{why}; and binding the endpoint again failed: {e}")),
        }
    };
    if let Err(e) = ch.send(&Msg::Commit, &[start_lock.as_fd()]) {
        return rebind(e.to_string());
    }
    ch.set_deadline(Some(STEP_WAIT))
        .map_err(|e| e.to_string())?;
    let r = match ch.recv() {
        Ok((Msg::Bound, _)) => Ok(()),
        Ok((Msg::Failed(e), _)) => Err(format!("the new daemon could not take the endpoint: {e}")),
        Ok(_) => Err("the new daemon broke the hand-over order".into()),
        Err(e) => Err(e.to_string()),
    };
    drop(start_lock);
    match r {
        Ok(()) => Ok(()),
        Err(why) => rebind(why),
    }
}

/// The endpoint's start lock (spec 4.2 item 1), held across the commit so
/// a client that finds no socket waits instead of starting a third daemon.
#[cfg(unix)]
fn start_lock(e: &Endpoint) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = e.path.with_extension("start.lock");
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let until = Instant::now() + BIND_WAIT;
    loop {
        match rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(f),
            Err(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
}

// ------------------------------------------------------------- new side

/// The pid of the process holding the endpoint's lock (`flock`, from
/// `/proc/locks`; Linux); `None` when it cannot be told.
#[cfg(target_os = "linux")]
pub(crate) fn lock_holder(e: &Endpoint) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(e.path.with_extension("lock")).ok()?;
    let locks = std::fs::read_to_string("/proc/locks").ok()?;
    for l in locks.lines() {
        // "1: FLOCK  ADVISORY  WRITE 1234 00:1a:5678 0 EOF"
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() < 6 || f[1] != "FLOCK" {
            continue;
        }
        let ino = f[5].rsplit(':').next()?.parse::<u64>().ok()?;
        if ino == m.ino() {
            return f[4].parse().ok();
        }
    }
    None
}

/// Who may hand over to this process: the hand-over channel was made by
/// our parent (`SO_PEERCRED` of a socketpair names its creator), of our
/// uid, and our parent holds the endpoint's lock (it is the running
/// daemon of this endpoint). Anything else is refused before a byte is
/// read. Linux reads the lock's holder from `/proc/locks`.
#[cfg(target_os = "linux")]
fn check_peer(
    o: &DaemonOptions,
    ch: &Channel,
    _proof: Option<&std::fs::File>,
) -> Result<(), String> {
    let parent = rustix::process::getppid()
        .map(|p| p.as_raw_nonzero().get().unsigned_abs())
        .ok_or("no parent process")?;
    let me = rustix::process::geteuid().as_raw();
    let peer = crabitty_pty::handover::peer_cred(ch.socket()).map_err(|e| e.to_string())?;
    // A pid the system could not tell is not our parent's: refused.
    if peer.uid != me || peer.pid != Some(parent) {
        return Err("the hand-over channel is not our parent's".into());
    }
    match lock_holder(&o.endpoint) {
        Some(p) if p == parent => Ok(()),
        Some(_) => Err("our parent is not the daemon of this endpoint".into()),
        None => Err("no daemon holds this endpoint".into()),
    }
}

/// [`check_peer`] on macOS, which tells no lock's holder and whose socket
/// peer pid names the last process that used the other end (so it decides
/// nothing): the channel's other end is of our uid, and `proof` (descriptor
/// 4, passed by whoever started us) is the open description that holds the
/// endpoint's lock: the same file as `<endpoint>.lock`, a fresh open of
/// that file cannot lock it, and `proof` itself can
/// (`crabitty_pty::handover::lock_proof`). Only the daemon holding the
/// endpoint has that description to pass. The caller closes `proof` right
/// after, without unlocking it.
#[cfg(target_os = "macos")]
fn check_peer(
    o: &DaemonOptions,
    ch: &Channel,
    proof: Option<&std::fs::File>,
) -> Result<(), String> {
    let me = rustix::process::geteuid().as_raw();
    let peer = crabitty_pty::handover::peer_cred(ch.socket()).map_err(|e| e.to_string())?;
    if peer.uid != me {
        return Err("the hand-over channel is not our user's".into());
    }
    let proof = proof.ok_or("no proof that our parent holds this endpoint")?;
    crabitty_pty::handover::lock_proof(proof, &o.endpoint.path.with_extension("lock"))
        .map_err(|e| format!("our parent is not the daemon of this endpoint: {e}"))
}

#[cfg(unix)]
fn take_over(
    o: DaemonOptions,
    exe: Exe,
    sources: crabitty_config::Sources,
    ch: Channel,
    proof: Option<std::fs::File>,
) -> Result<(), DaemonError> {
    let refuse = |m: String| DaemonError::Failed(format!("take-over refused: {m}"));
    let checked = check_peer(&o, &ch, proof.as_ref());
    // Closed at once (never unlocked: the lock is the old daemon's).
    drop(proof);
    checked.map_err(refuse)?;
    crate::hardening::check_daemon_dirs(&o.dirs.state)?;
    let mut startup = crabitty_core::Startup::load_from(sources.clone(), None);
    crate::actor::root_config(&mut startup, &sources)?;
    let fail = |ch: &Channel, m: String| {
        let _ = ch.send(&Msg::Failed(clip(&m)), &[]);
        DaemonError::Failed(format!("take-over failed: {m}"))
    };
    fail_point("hello").map_err(|e| fail(&ch, e))?;
    ch.set_deadline(Some(STEP_WAIT))
        .map_err(|e| fail(&ch, e.to_string()))?;
    ch.send(
        &Msg::Hello(wire::Hello {
            magic: wire::MAGIC,
            version: wire::VERSION,
            pid: std::process::id(),
            app_version: crabitty_brand::VERSION_TEXT.into(),
            conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
            saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
        }),
        &[],
    )
    .map_err(|e| DaemonError::Failed(e.to_string()))?;
    let received = receive(&ch, &startup).map_err(|e| fail(&ch, e))?;
    let Received {
        epoch,
        dormant,
        tmux,
        adopted,
        display,
    } = received;
    if display > 0 {
        log(&format!(
            "{display} pane(s) came from another engine revision: restored in display mode, \
             parsing resumed"
        ));
    }
    if let Err(e) = fail_point("ready") {
        // `adopted` drops here: released, never signalled.
        return Err(fail(&ch, e));
    }
    ch.send(&Msg::Ready, &[])
        .map_err(|e| DaemonError::Failed(e.to_string()))?;
    // The commit (with the start lock), or the old daemon gave up.
    ch.set_deadline(Some(READY_WAIT)).ok();
    let start_lock = match ch.recv() {
        Ok((Msg::Commit, mut fds)) => fds.pop(),
        Ok((Msg::Failed(e), _)) => {
            return Err(DaemonError::Failed(format!(
                "the running daemon stopped the hand-over: {e}"
            )));
        }
        Ok(_) => return Err(fail(&ch, "out of order".into())),
        Err(e) => return Err(DaemonError::Failed(format!("hand-over: {e}"))),
    };
    if let Err(e) = fail_point("commit") {
        // A crash right after the commit: the old daemon binds again.
        return Err(DaemonError::Failed(e));
    }
    let listener = match fail_point("bind")
        .map_err(DaemonError::Failed)
        .and_then(|()| bind(&o.endpoint, BIND_WAIT))
    {
        Ok(l) => l,
        Err(e) => return Err(fail(&ch, e.to_string())),
    };
    ch.send(&Msg::Bound, &[])
        .map_err(|e| DaemonError::Failed(e.to_string()))?;
    // ---- from here this daemon owns the endpoint and the panes ----
    ch.set_deadline(Some(RELEASE_WAIT)).ok();
    match ch.recv() {
        Ok((Msg::Released, _)) => {}
        Ok(_) => log("the old daemon broke the hand-over order after the commit; going on"),
        // Gone (exited): its services are stopped too.
        Err(wire::WireError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {}
        Err(e) => log(&format!("no word from the old daemon ({e}); going on")),
    }
    drop(ch);
    let ids: Vec<SessionId> = dormant
        .iter()
        .map(crate::persist::DormantSession::id)
        .collect();
    let start = Start {
        listener,
        epoch,
        adopted,
        dormant,
    };
    let after: AfterStart = Box::new(move |h: &ActorHandle| {
        import(h, &ids, &tmux);
        drop(start_lock);
    });
    serve(o, exe, sources, startup, start, Some(after))
}

/// Brings the handed sessions back through the actor (their saved layout,
/// with the taken-over panes the factory hands out by id) and re-adopts
/// the tmux sessions.
pub(super) fn import(h: &ActorHandle, ids: &[SessionId], tmux: &[String]) {
    // The actor's import (no `session.created`, no access-log record,
    // whatever `sessiond.resurrect` says: the sessions never ended).
    let (tx, rx) = std::sync::mpsc::channel();
    h.post(ActorMsg::Import {
        ids: ids.to_vec(),
        reply: tx,
    });
    match rx.recv_timeout(STEP_WAIT) {
        Ok(failed) => {
            for (id, why) in failed {
                log(&format!("session {}: not restored: {why}", id.0));
            }
        }
        Err(_) => log("the handed sessions were not restored in time"),
    }
    let c = ControlConn::open(h);
    for t in tmux {
        // Answered once tmux attached (or with why not); not waited for
        // long: tmux keeps the session either way.
        let _ = c.ask(
            ControlMsg::TmuxAdopt {
                target: Some(t.clone()),
            },
            Duration::from_secs(2),
        );
    }
}

pub(super) struct Received {
    pub(super) epoch: u64,
    pub(super) dormant: Vec<crate::persist::DormantSession>,
    pub(super) tmux: Vec<String>,
    pub(super) adopted: Adoptions,
    pub(super) display: usize,
}

pub(super) fn receive(ch: &Channel, startup: &crabitty_core::Startup) -> Result<Received, String> {
    let manifest = match ch.recv().map_err(|e| e.to_string())? {
        (Msg::Manifest(m), _) => m,
        (Msg::Failed(e), _) => return Err(format!("the running daemon stopped: {e}")),
        _ => return Err("out of order: no manifest".into()),
    };
    fail_point("manifest")?;
    // Instances above every one the old daemon gave out (`Manifest`).
    while crate::panes::next_instance().0 <= manifest.max_instance {}
    let mut dormant = Vec::new();
    let mut handed: BTreeSet<SessionId> = BTreeSet::new();
    for s in &manifest.sessions {
        let saved = crate::persist::SavedSession::decode(&s.saved, None)
            .map_err(|e| format!("a handed session: {e}"))?;
        handed.insert(saved.doc.session);
        dormant.push(crate::persist::DormantSession {
            saved,
            scrollback: Vec::new(),
        });
    }
    let adopted = Adoptions::default();
    let mut display = 0;
    let mut got = 0;
    while got < manifest.panes {
        let (m, mut fds) = ch.recv().map_err(|e| e.to_string())?;
        // A pane's connection, after that pane's frame.
        if let Msg::PaneRemote(r) = m {
            pane_remote(&adopted, &r)?;
            continue;
        }
        got += 1;
        let Some((mut p, how)) = Handed::split(m) else {
            return Err("out of order: a pane was expected".into());
        };
        let sid = SessionId(p.session);
        if !handed.contains(&sid) {
            return Err("a pane of a session that was not handed over".into());
        }
        fail_point("pane")?;
        let (a, via_display) = adopt_pane(startup, &mut p, how, &mut fds)?;
        display += usize::from(via_display);
        lock(&adopted).insert((sid, PaneId(p.pane)), a);
    }
    loop {
        match ch.recv().map_err(|e| e.to_string())?.0 {
            Msg::End => break,
            Msg::PaneRemote(r) => pane_remote(&adopted, &r)?,
            _ => return Err("out of order: no end".into()),
        }
    }
    Ok(Received {
        epoch: manifest.epoch,
        dormant,
        tmux: manifest.tmux,
        adopted,
        display,
    })
}

/// A handed pane's connection (`PaneRemote`): checked again as a window's
/// is (`IntentSsh`), kept with the pane that came before it.
fn pane_remote(adopted: &Adoptions, r: &wire::PaneRemoteMsg) -> Result<(), String> {
    let mut table = lock(adopted);
    let a = table
        .get_mut(&(SessionId(r.session), PaneId(r.pane)))
        .ok_or("out of order: a connection of a pane that was not sent")?;
    handed_remote(a, r)
}

/// Gives the handed pane `a` the connection of its `PaneRemote` frame (a
/// live upgrade's or a window's), checked again as a window's is
/// (`IntentSsh`), and whether a mark had come on it.
pub(super) fn handed_remote(a: &mut Adopted, r: &wire::PaneRemoteMsg) -> Result<(), String> {
    let launch = crabitty_core::launch::remote_from_wire(&r.remote)
        .map_err(|e| format!("pane {}: {e}", r.pane))?;
    a.launch.remote = Some(launch);
    a.via_marked = r.marked;
    Ok(())
}

/// How a pane's running program was handed over (the kind of its frame).
pub(super) enum Handed {
    /// `Pane`: its master and pidfd came beside the frame (Linux).
    Fds,
    /// `PaneAt`: its master came beside the frame and the program is named
    /// by its start time (macOS).
    #[cfg_attr(windows, allow(dead_code))]
    Started(u64),
    /// `PaneHosted`: a claim on its pane host (Windows).
    #[cfg_attr(unix, allow(dead_code))]
    Hosted(wire::HostClaim),
}

impl Handed {
    /// The pane of a pane frame of the upgrade channel, and how it came.
    pub(super) fn split(m: Msg) -> Option<(wire::PaneMsg, Self)> {
        match m {
            Msg::Pane(p) => Some((p, Self::Fds)),
            Msg::PaneAt(p, t) => Some((p, Self::Started(t))),
            Msg::PaneHosted(p, c) => Some((p, Self::Hosted(c))),
            _ => None,
        }
    }
}

/// One handed pane (a live upgrade's or a window's, window-handover 4):
/// its engine restored from the saved state and, when its program runs,
/// its PTY adopted: on Linux from the two descriptors that came with a
/// `Pane` frame (the master, then the pidfd), on macOS from the master
/// that came with a `PaneAt` frame and the program's start time in it.
/// A live `Pane` frame is refused on macOS: it would need two descriptors
/// where one is the most a pane may carry there. On Windows the claim of a
/// `PaneHosted` frame is kept, not taken ([`Adopted::take_claim`] when the
/// hand-over commits). Nothing is read from the PTY here. The flag says
/// the engine was restored in display mode.
pub(super) fn adopt_pane(
    startup: &crabitty_core::Startup,
    p: &mut wire::PaneMsg,
    how: Handed,
    fds: &mut Vec<RecvFd>,
) -> Result<(Adopted, bool), String> {
    let limits = crabitty_session_proto::Limits {
        snapshot_bytes: wire::MAX_FRAME,
        ..crabitty_session_proto::Limits::default()
    };
    let snap = crabitty_session_proto::snapshot::decode(&p.snapshot, &limits)
        .map_err(|e| format!("pane {}: {e}", p.pane))?;
    if !snap.blobs.is_empty() {
        return Err(format!("pane {}: the snapshot refers to blobs", p.pane));
    }
    let config = super::pane::restore_config(
        startup,
        p.launch.profile.as_deref(),
        (p.size[0], p.size[1]),
        &snap.params,
    );
    let (terminal, via_display) = super::pane::restore_engine(&snap.state, config)
        .map_err(|e| format!("pane {}: {e}", p.pane))?;
    #[cfg(windows)]
    let mut claim = None;
    let pty = if p.live {
        let pane = p.pane;
        let refused = |what: &str| format!("pane {pane}: {what} is not accepted on this system");
        match how {
            #[cfg(target_os = "linux")]
            Handed::Fds => {
                let pidfd = fds.pop().ok_or("no pidfd")?;
                let master = fds.pop().ok_or("no master")?;
                Some(
                    super::pane::adopt_pty(crabitty_pty::handover::PtyHandover {
                        master,
                        proc: crabitty_pty::handover::ProcRef::Pidfd(pidfd),
                        pid: p.pid,
                    })
                    .map_err(|e| format!("pane {pane}: {e}"))?,
                )
            }
            #[cfg(not(target_os = "linux"))]
            Handed::Fds => return Err(refused("a pane with two descriptors")),
            #[cfg(unix)]
            Handed::Started(started) => {
                let master = fds.pop().ok_or("no master")?;
                Some(
                    super::pane::adopt_pty(crabitty_pty::handover::PtyHandover {
                        master,
                        proc: crabitty_pty::handover::ProcRef::Started(started),
                        pid: p.pid,
                    })
                    .map_err(|e| format!("pane {pane}: {e}"))?,
                )
            }
            #[cfg(windows)]
            Handed::Started(_) => return Err(refused("a pane named by its start time")),
            #[cfg(unix)]
            Handed::Hosted(_) => return Err(refused("a pane kept by a pane host")),
            #[cfg(windows)]
            Handed::Hosted(c) => {
                claim = Some(crabitty_pty::handover::PtyHandover {
                    claim: c,
                    pid: p.pid,
                });
                None
            }
        }
    } else {
        None
    };
    #[cfg(windows)]
    let _ = fds;
    let launch = crabitty_core::PaneLaunch {
        profile: p.launch.profile.take(),
        integrated: p.launch.integrated,
        integration_error: p.launch.integration_error.take(),
        warning: p.launch.warning.take(),
        program: std::mem::take(&mut p.launch.program),
        jobs_token: p
            .launch
            .jobs_token
            .as_deref()
            .and_then(crabitty_core::jobs::JobsToken::from_text),
        // A connection's fact comes in its own frame (`PaneRemote`).
        remote: None,
    };
    let a = Adopted {
        pty,
        #[cfg(windows)]
        claim,
        refused: None,
        terminal,
        launch,
        pending: std::mem::take(&mut p.pending_input),
        exit: p
            .exited
            .map(|(code, signal)| crabitty_pty::ExitStatus { code, signal }),
        size: crabitty_pty::WinSize {
            cols: p.size[0],
            rows: p.size[1],
            pixel_width: p.size[2],
            pixel_height: p.size[3],
        },
        via_marked: false,
    };
    Ok((a, via_display))
}

#[cfg(test)]
mod pane_remote_tests {
    use super::*;

    fn adopted() -> Adopted {
        Adopted {
            pty: None,
            #[cfg(windows)]
            claim: None,
            refused: None,
            terminal: crabitty_vt_core::Terminal::new(crabitty_vt_core::Config::default()),
            launch: crabitty_core::PaneLaunch::default(),
            pending: Vec::new(),
            exit: None,
            size: crabitty_pty::WinSize::default(),
            via_marked: false,
        }
    }

    fn frame(pane: u64, alias: &str) -> wire::PaneRemoteMsg {
        wire::PaneRemoteMsg {
            session: 1,
            pane,
            remote: crabitty_session_proto::remote::RemoteSpawn {
                alias: alias.into(),
                wsl_distro: None,
                marks: crabitty_session_proto::remote::SshMarks::Posix,
                target: None,
                jump: None,
                group: Some("Clients".into()),
                source: "dev.example.ssh".into(),
            },
            marked: true,
        }
    }

    /// Broken, this shows a pane taken over in a live upgrade losing the
    /// connection it makes (its later commands would carry no label, and a
    /// respawn would run a plain shell), a connection attached to a pane
    /// that was not sent, or one the new daemon would not accept from a
    /// window taken without the same checks.
    #[test]
    fn a_handed_panes_connection_stays_with_it() {
        let table = Adoptions::default();
        lock(&table).insert((SessionId(1), PaneId(2)), adopted());
        pane_remote(&table, &frame(2, "web")).unwrap();
        let got = lock(&table)
            .get(&(SessionId(1), PaneId(2)))
            .and_then(|a| a.launch.remote.clone())
            .expect("the fact");
        assert_eq!(got.alias, "web");
        assert_eq!(got.marks, crabitty_core::remote_launch::RemoteMarks::Posix);
        assert_eq!(got.group.as_deref(), Some("Clients"));
        assert!(
            lock(&table)
                .get(&(SessionId(1), PaneId(2)))
                .is_some_and(|a| a.via_marked),
            "the marks mode goes with it"
        );
        assert!(pane_remote(&table, &frame(3, "web")).is_err(), "not sent");
        assert!(
            pane_remote(&table, &frame(2, "-oProxyCommand=sh")).is_err(),
            "checked again"
        );
    }

    struct NoWake;

    impl crabitty_core::Waker for NoWake {
        fn wake(&self) {}
    }

    /// Broken, this shows a pane handed over with its connection (a live
    /// upgrade, a window that became a session) started by the factory
    /// without it, or the daemon not told that it was taken over running
    /// with a mark seen (it would read it as a new connection:
    /// `fallback-enter` until the next mark, and an end soon after taken
    /// for a refusal of the marks).
    #[test]
    fn the_factory_starts_a_handed_connection_with_its_fact_and_mode() {
        use crate::panes::PaneFactory as _;
        let table = Adoptions::default();
        lock(&table).insert((SessionId(1), PaneId(2)), adopted());
        pane_remote(&table, &frame(2, "web")).unwrap();
        let startup = crabitty_core::Startup {
            config: crabitty_config::Config::default(),
            sources: crabitty_config::Sources::default(),
            fingerprint: 0,
            from_cache: false,
            load_ok: true,
            diagnostics: Vec::new(),
            primary_face: None,
            cache_path: None,
        };
        let mut f = super::super::pane::UpgradeFactory::new(
            startup,
            Arc::new(super::super::pane::Registry::default()),
            Arc::clone(&table),
        );
        let request = crate::panes::SpawnRequest {
            pane: PaneId(2),
            session: SessionId(1),
            launch: crabitty_session_proto::intent::Launch::default(),
            cwd: None,
            size: (80, 24),
            cell_px: (0, 0),
            session_env: crabitty_core::env::SessionEnv {
                socket: std::path::PathBuf::from("/run/test/sessiond.sock"),
                session: 1,
                epoch: 1,
            },
            ring: crabitty_core::stream::RingConfig { bytes: 1 << 16 },
            prelude: Vec::new(),
            env: None,
            remote: None,
        };
        let pane = f.spawn(&request, Arc::new(NoWake)).expect("started");
        let fact = pane.launch().remote.clone().expect("the fact");
        assert_eq!(fact.alias, "web");
        assert_eq!(f.handed_via(PaneId(2)), Some(true));
        assert_eq!(f.handed_via(PaneId(2)), None, "asked once");
    }
}
