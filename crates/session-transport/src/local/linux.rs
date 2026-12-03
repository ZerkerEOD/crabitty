//! Linux: a Unix stream socket in a private directory (spec 4.1), built on
//! `crabitty_ipc::endpoint` (the single-instance endpoint's checks, lock,
//! stale-socket rule and `SO_PEERCRED`). No `unsafe`: std and rustix's
//! safe wrappers.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{
    DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _,
    PermissionsExt as _,
};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crabitty_config::dirs::AppDirs;
use crabitty_ipc::IpcError;
use crabitty_ipc::endpoint as ipc;
use rustix::fs::FlockOperation;
use rustix::io::Errno;

use super::{Halves, START_WAIT, socket_file_name};
use crate::{
    Autostart, Endpoint, PeerInfo, PeerKind, ShutdownHandle, Started, Transport, TransportError,
};

/// How long a starter waits for another starter's `sessiond.start.lock`.
const START_LOCK_WAIT: Duration = Duration::from_secs(5);
/// How long `systemctl --user start` or `systemd-run --user` may take.
const UNIT_START_WAIT: Duration = Duration::from_secs(5);

fn invalid(m: impl Into<String>) -> TransportError {
    TransportError::Io(io::Error::new(io::ErrorKind::InvalidInput, m.into()))
}

/// The host name for the `run-<h>` fallback directory.
fn hostname() -> Vec<u8> {
    rustix::system::uname().nodename().to_bytes().to_vec()
}

/// `<runtime>/sessiond.sock`, else `<state>/run-<h>/sessiond.sock`.
pub(crate) fn for_user(dirs: &AppDirs) -> Result<Endpoint, TransportError> {
    Ok(Endpoint {
        path: endpoint_dir_for(dirs, &hostname()).join(socket_file_name()),
    })
}

fn endpoint_dir_for(dirs: &AppDirs, host: &[u8]) -> PathBuf {
    match &dirs.runtime {
        Some(r) => r.clone(),
        None => dirs
            .state
            .join(format!("run-{}", crabitty_ipc::display_key(host))),
    }
}

/// `<P>_SESSIOND_SOCKET`: absolute; an existing directory checked now.
pub(crate) fn check_override(path: PathBuf) -> Result<PathBuf, TransportError> {
    if !path.is_absolute() {
        return Err(invalid(format!(
            "{} must be an absolute path",
            Endpoint::env_var()
        )));
    }
    let (dir, _) = dirs_of(&path)?;
    if fs::symlink_metadata(dir).is_err() {
        return Ok(path);
    }
    match check_dirs(&path, false) {
        Ok(()) | Err(TransportError::NotRunning) => Ok(path),
        Err(e) => Err(e),
    }
}

/// The endpoint directory and the directory that holds it.
fn dirs_of(path: &Path) -> Result<(&Path, &Path), TransportError> {
    let nonempty = |p: &&Path| !p.as_os_str().is_empty();
    let dir = path
        .parent()
        .filter(nonempty)
        .ok_or_else(|| invalid("the endpoint has no directory"))?;
    let runtime = dir
        .parent()
        .filter(nonempty)
        .ok_or_else(|| TransportError::Unsafe(dir.to_path_buf()))?;
    Ok((dir, runtime))
}

/// The directory checks of spec 4.1 (daily-driver 10.2). `create`: make
/// the missing directories 0700 first (the runtime directory's own
/// parents included). A missing endpoint directory without `create` is
/// [`TransportError::NotRunning`].
///
/// As root every folder from `/` down to the endpoint directory passes the
/// chain check first ([`root_chain`]), and missing ones are made only
/// after the existing part passed, one at a time.
fn check_dirs(path: &Path, create: bool) -> Result<(), TransportError> {
    let (dir, runtime) = dirs_of(path)?;
    if crabitty_privilege::uid::is_root() {
        root_chain(dir, create, &crabitty_privilege::chain::Policy::root())?;
    } else if create {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(runtime)?;
    }
    ipc::check_runtime_dir(runtime).map_err(|_| TransportError::Unsafe(runtime.to_path_buf()))?;
    if create {
        match DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    match ipc::check_endpoint_dir(dir) {
        Ok(()) => Ok(()),
        Err(IpcError::NoInstance) => Err(TransportError::NotRunning),
        Err(_) => Err(TransportError::Unsafe(dir.to_path_buf())),
    }
}

/// The chain check of a root process for the endpoint directory `dir`
/// under `policy` (root's; tests pass their own): `create` makes the
/// missing folders after the existing part passed; without it a missing
/// folder is [`TransportError::NotRunning`]. A failure names the first
/// component that failed.
fn root_chain(
    dir: &Path,
    create: bool,
    policy: &crabitty_privilege::chain::Policy,
) -> Result<(), TransportError> {
    use crabitty_privilege::chain;
    let whole = if create {
        chain::ensure_dir_chain(dir, policy).map(|()| true)
    } else {
        chain::check_existing_chain(dir, policy)
    };
    match whole {
        Ok(true) => Ok(()),
        Ok(false) => Err(TransportError::NotRunning),
        Err(e) => Err(TransportError::Unsafe(e.path)),
    }
}

/// Whether a socket of ours is at `path`; anything else there is unsafe.
fn check_socket(path: &Path) -> Result<bool, TransportError> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_socket() && m.uid() == ipc::current_uid() => Ok(true),
        Ok(_) => Err(TransportError::Unsafe(path.to_path_buf())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// A lock file beside the socket, if present, must be our regular file.
fn check_lock_file(lock: &Path) -> Result<(), TransportError> {
    match fs::symlink_metadata(lock) {
        Ok(m) if m.file_type().is_file() && m.uid() == ipc::current_uid() => Ok(()),
        Ok(_) => Err(TransportError::Unsafe(lock.to_path_buf())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// The daemon's socket listener.
#[derive(Debug)]
pub(crate) struct SysListener {
    inner: ipc::SocketListener,
    stopped: Arc<AtomicBool>,
    uid: u32,
}

/// Stops [`SysListener::accept`].
#[derive(Debug)]
pub(crate) struct SysStopper {
    inner: ipc::SocketStopper,
    stopped: Arc<AtomicBool>,
}

impl SysStopper {
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.inner.stop();
    }
}

impl SysListener {
    pub(crate) fn bind(path: &Path) -> Result<Self, TransportError> {
        check_dirs(path, true)?;
        let lock = path.with_extension("lock");
        check_lock_file(&lock)?;
        let (dir, runtime) = dirs_of(path)?;
        let inner = ipc::SocketListener::bind(path).map_err(|e| match e {
            IpcError::InstanceRunning => TransportError::Io(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!(
                    "another background session service holds {}",
                    lock.display()
                ),
            )),
            IpcError::Unsupported => TransportError::Unsafe(runtime.to_path_buf()),
            IpcError::Untrusted(m) if m.contains("lock file") => TransportError::Unsafe(lock),
            IpcError::Untrusted(_) => TransportError::Unsafe(dir.to_path_buf()),
            IpcError::Io(e) => TransportError::Io(e),
            other => TransportError::Io(io::Error::other(other.to_string())),
        })?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            inner,
            stopped: Arc::new(AtomicBool::new(false)),
            uid: ipc::current_uid(),
        })
    }

    pub(crate) fn stopper(&self) -> SysStopper {
        SysStopper {
            inner: self.inner.stopper(),
            stopped: Arc::clone(&self.stopped),
        }
    }

    pub(crate) fn accept(&mut self) -> Result<Box<dyn Transport>, TransportError> {
        let stopped = || {
            TransportError::Io(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the listener was stopped",
            ))
        };
        if self.stopped.load(Ordering::SeqCst) {
            return Err(stopped());
        }
        loop {
            let Some((stream, pid, uid)) = self.inner.accept_by(&ipc::peer_or_root)? else {
                return Err(stopped());
            };
            if let Some(peer) = session_peer(uid, pid, self.uid) {
                return Ok(Box::new(LocalStream::new(stream, peer)));
            }
        }
    }
}

/// Who an admitted peer of the session listener is: our own uid is the
/// owner (an admin); uid 0, when we are not root, is root as a guest
/// ([`PeerInfo::root_guest`]). Any other uid is nobody (closed unread).
fn session_peer(peer_uid: u32, pid: Option<u32>, own: u32) -> Option<PeerInfo> {
    if peer_uid == own {
        Some(PeerInfo::admin(PeerKind::Local, pid, Some(own)))
    } else if peer_uid == 0 {
        Some(PeerInfo::root_guest(pid))
    } else {
        None
    }
}

/// A connection on the local socket (either side).
pub(crate) struct LocalStream {
    /// Shared with the shutdown handles: `shutdown(2)` with `SHUT_RDWR`
    /// wakes a reader or writer blocked on this socket in another thread
    /// (end of file, `EPIPE`), and works on every descriptor of it.
    stream: Arc<UnixStream>,
    peer: PeerInfo,
}

impl LocalStream {
    pub(crate) fn new(stream: UnixStream, peer: PeerInfo) -> Self {
        Self {
            stream: Arc::new(stream),
            peer,
        }
    }
}

impl Read for LocalStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self.stream).read(buf)
    }
}

impl Write for LocalStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.stream).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Transport for LocalStream {
    fn split_writer(&self) -> io::Result<Box<dyn Write + Send>> {
        Ok(Box::new(self.stream.try_clone()?))
    }

    fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn shutdown_handle(&self) -> ShutdownHandle {
        let s = Arc::clone(&self.stream);
        ShutdownHandle::new(move || {
            let _ = s.shutdown(Shutdown::Both);
        })
    }

    fn peer(&self) -> &PeerInfo {
        &self.peer
    }
}

/// One connect attempt with every check; no daemon is `NotRunning`.
fn try_connect(path: &Path) -> Result<(UnixStream, Option<u32>), TransportError> {
    check_dirs(path, false)?;
    if !check_socket(path)? {
        return Err(TransportError::NotRunning);
    }
    let stream = ipc::connect(path).map_err(|e| match e {
        IpcError::NoInstance => TransportError::NotRunning,
        IpcError::Unresponsive => TransportError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "the background session service does not accept connections",
        )),
        IpcError::Untrusted(m) => TransportError::Peer(m),
        IpcError::Unsupported => invalid(format!("unusable socket path {}", path.display())),
        IpcError::Io(e) => TransportError::Io(e),
        other => TransportError::Io(io::Error::other(other.to_string())),
    })?;
    let pid = rustix::net::sockopt::socket_peercred(&stream)
        .ok()
        .and_then(|c| u32::try_from(c.pid.as_raw_nonzero().get()).ok());
    Ok((stream, pid))
}

fn connect_stream(
    path: &Path,
    start: &Autostart,
) -> Result<(UnixStream, Option<u32>), TransportError> {
    match (try_connect(path), start) {
        (Err(TransportError::NotRunning), Autostart::Spawn { session_binary }) => {
            autostart(path, session_binary).map(|(stream, pid, _)| (stream, pid))
        }
        (r, _) => r,
    }
}

fn local_stream(stream: UnixStream, pid: Option<u32>) -> Box<dyn Transport> {
    Box::new(LocalStream::new(
        stream,
        PeerInfo::admin(PeerKind::Local, pid, Some(ipc::current_uid())),
    ))
}

pub(crate) fn connect(
    path: &Path,
    start: &Autostart,
) -> Result<Box<dyn Transport>, TransportError> {
    let (stream, pid) = connect_stream(path, start)?;
    Ok(local_stream(stream, pid))
}

/// `crate::start_local`: connects, starting the daemon when it does not
/// answer, and says how.
pub(crate) fn start(
    path: &Path,
    session_binary: &Path,
) -> Result<(Box<dyn Transport>, Started), TransportError> {
    let (stream, pid, how) = match try_connect(path) {
        Err(TransportError::NotRunning) => autostart(path, session_binary)?,
        r => {
            let (stream, pid) = r?;
            (stream, pid, Started::AlreadyRunning)
        }
    };
    Ok((local_stream(stream, pid), how))
}

pub(crate) fn connect_halves(path: &Path, start: &Autostart) -> Result<Halves, TransportError> {
    let (stream, _) = connect_stream(path, start)?;
    halves(stream)
}

pub(crate) fn halves(stream: UnixStream) -> Result<Halves, TransportError> {
    let reader = stream.try_clone()?;
    let shut = stream.try_clone()?;
    Ok(Halves {
        reader: Box::new(reader),
        writer: Box::new(stream),
        shutdown: ShutdownHandle::new(move || {
            let _ = shut.shutdown(Shutdown::Both);
        }),
    })
}

/// `sessiond.start.lock`, held exclusively (waiting for another starter).
fn start_lock(path: &Path) -> Result<File, TransportError> {
    let lock_path = path.with_extension("start.lock");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&lock_path)
        .map_err(|e| match e.raw_os_error() {
            Some(c) if c == Errno::LOOP.raw_os_error() => TransportError::Unsafe(lock_path.clone()),
            _ => TransportError::Io(e),
        })?;
    let m = lock.metadata()?;
    if !m.is_file() || m.uid() != ipc::current_uid() {
        return Err(TransportError::Unsafe(lock_path));
    }
    let deadline = Instant::now() + START_LOCK_WAIT;
    loop {
        match rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(lock),
            Err(Errno::WOULDBLOCK | Errno::INTR) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(Errno::WOULDBLOCK) => {
                return Err(TransportError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("another starter holds {}", lock_path.display()),
                )));
            }
            Err(e) => return Err(TransportError::Io(e.into())),
        }
    }
}

/// Lock, retry, start, wait. The ways to start are
/// tried in order: the installed user unit, else a transient user unit
/// (both only for the default endpoint with a user manager), else the
/// detached spawn.
fn autostart(
    path: &Path,
    session_binary: &Path,
) -> Result<(UnixStream, Option<u32>, Started), TransportError> {
    if !session_binary.is_absolute() {
        return Err(invalid("the session executable must be an absolute path"));
    }
    check_dirs(path, true)?;
    let _lock = start_lock(path)?;
    match try_connect(path) {
        Err(TransportError::NotRunning) => {}
        r => return r.map(|(stream, pid)| (stream, pid, Started::AlreadyRunning)),
    }
    let env = |k: &str| std::env::var_os(k);
    // As root: root's own user manager only.
    let root_home = crabitty_privilege::uid::is_root().then(|| {
        use crabitty_config::account::Host as _;
        crabitty_config::account::ThisHost
            .account(0)
            .map(|a| a.home)
    });
    let exists = |p: &Path| p.exists();
    let plan = match &root_home {
        Some(home) => root_plan(path, home.as_deref(), &exists),
        None => user_plan(path, &env, &exists),
    };
    let calls = systemd_calls(
        plan,
        session_binary,
        root_home.as_ref().map(Option::as_deref),
        &|p| p.is_file(),
    );
    if let Some((how, (stream, pid))) = start_order(&calls, &mut run_call, &mut || {
        wait_for_daemon(path, None).ok()
    }) {
        return Ok((stream, pid, how));
    }
    // Standard error is a pipe: a service that stops before it serves
    // says why there, and the error below carries its last line. The
    // service points its standard streams at `/dev/null` as the first
    // thing after its bind, so it never writes to the pipe once a connect
    // can succeed.
    let mut child = Command::new(session_binary)
        .args(["daemon", "--detach"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .current_dir("/")
        .spawn()?;
    let r = wait_for_daemon(path, Some(&mut child));
    drop(child.stderr.take());
    // The daemon stays this process's child (no fork): reap it whenever it
    // exits so it never lingers as a zombie.
    let _ = std::thread::Builder::new()
        .name("sessiond-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    r.map(|(stream, pid)| (stream, pid, Started::Detached))
}

/// Tries each systemd start in order: `run` runs the command (whether it
/// exited 0), `up` waits for the daemon's socket after a start that
/// succeeded. The first start whose daemon answers wins; `None` when none
/// did (the caller then spawns the daemon itself).
fn start_order<T>(
    calls: &[(Started, SystemdCall)],
    run: &mut dyn FnMut(&SystemdCall) -> bool,
    up: &mut dyn FnMut() -> Option<T>,
) -> Option<(Started, T)> {
    for (how, call) in calls {
        if run(call)
            && let Some(c) = up()
        {
            return Some((*how, c));
        }
    }
    None
}

/// Polls for the socket for [`START_WAIT`]; a child that exits first ends
/// the wait.
fn wait_for_daemon(
    path: &Path,
    mut child: Option<&mut Child>,
) -> Result<(UnixStream, Option<u32>), TransportError> {
    let deadline = Instant::now() + START_WAIT;
    loop {
        match try_connect(path) {
            Err(TransportError::NotRunning) => {}
            r => return r,
        }
        if let Some(c) = child.as_deref_mut()
            && let Ok(Some(st)) = c.try_wait()
        {
            let said = c.stderr.as_mut().and_then(last_said);
            return Err(TransportError::Io(io::Error::other(match said {
                Some(line) => {
                    format!("the background session service stopped while starting ({st}): {line}")
                }
                None => format!("the background session service stopped while starting ({st})"),
            })));
        }
        if Instant::now() >= deadline {
            return Err(TransportError::NotRunning);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The most read of a stopped service's standard error.
const SAID_MAX: u64 = 4096;

/// The last line a service that stopped while starting wrote on its
/// standard error (the pipe is read without waiting, at most
/// [`SAID_MAX`] bytes), cleaned for showing: control characters removed
/// and the session executable's own name in front of it dropped.
fn last_said(err: &mut std::process::ChildStderr) -> Option<String> {
    let _ = rustix::io::ioctl_fionbio(&*err, true);
    let mut buf = Vec::new();
    let _ = Read::by_ref(err).take(SAID_MAX).read_to_end(&mut buf);
    said_line(&buf)
}

/// [`last_said`]'s choice of line from the bytes read.
fn said_line(buf: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(buf);
    let line = text.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    let prefix = format!("{}: ", crabitty_brand::SESSION_BINARY_NAME);
    let line = line.strip_prefix(&prefix).unwrap_or(line);
    let clean: String = line.chars().filter(|c| !c.is_control()).collect();
    (!clean.is_empty()).then_some(clean)
}

/// Which systemd start applies to an endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnitPlan {
    /// No user manager for this endpoint: the detached spawn only.
    Spawn,
    /// The unit file is installed: `systemctl --user start`.
    Installed,
    /// A user manager but no unit file: a transient unit.
    Transient,
}

/// Root's plan: the endpoint is the one under `/run/user/0` and root's
/// user manager is there; the unit file counts as installed when it is in
/// one of root's user unit folders (from `home`, root's home in the
/// account database, never from `XDG_*`).
pub(crate) fn root_plan(
    path: &Path,
    home: Option<&Path>,
    exists: &dyn Fn(&Path) -> bool,
) -> UnitPlan {
    let run = Path::new(crabitty_config::account::ROOT_RUNTIME);
    if path != run.join(crabitty_brand::DIR_NAME).join(socket_file_name()) {
        return UnitPlan::Spawn;
    }
    if !exists(&run.join("systemd").join("private")) {
        return UnitPlan::Spawn;
    }
    let none = |_: &str| -> Option<OsString> { None };
    let env = crabitty_config::account::root_env(&none, home);
    if crate::user_unit_installed(&env, exists) {
        UnitPlan::Installed
    } else {
        UnitPlan::Transient
    }
}

/// Whether a root client starts root's installed user unit.
#[cfg(test)]
pub(crate) fn root_unit_applies(
    path: &Path,
    home: Option<&Path>,
    exists: &dyn Fn(&Path) -> bool,
) -> bool {
    root_plan(path, home, exists) == UnitPlan::Installed
}

/// An ordinary account's plan: no socket override, the
/// endpoint is the default one under an absolute `XDG_RUNTIME_DIR` (the
/// unit's daemon binds exactly that) and the user manager's socket
/// exists; then the unit file installed in one of the user unit
/// directories, or a transient unit.
pub(crate) fn user_plan(
    path: &Path,
    env: &dyn Fn(&str) -> Option<OsString>,
    exists: &dyn Fn(&Path) -> bool,
) -> UnitPlan {
    let abs = |k: &str| {
        env(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    if env(&Endpoint::env_var()).is_some_and(|v| !v.is_empty()) {
        return UnitPlan::Spawn;
    }
    let Some(xdg) = abs("XDG_RUNTIME_DIR") else {
        return UnitPlan::Spawn;
    };
    if path != xdg.join(crabitty_brand::DIR_NAME).join(socket_file_name()) {
        return UnitPlan::Spawn;
    }
    if !exists(&xdg.join("systemd").join("private")) {
        return UnitPlan::Spawn;
    }
    if crate::user_unit_installed(env, exists) {
        UnitPlan::Installed
    } else {
        UnitPlan::Transient
    }
}

/// Whether the client starts the installed user unit.
#[cfg(test)]
pub(crate) fn unit_applies(
    path: &Path,
    env: &dyn Fn(&str) -> Option<OsString>,
    exists: &dyn Fn(&Path) -> bool,
) -> bool {
    user_plan(path, env, exists) == UnitPlan::Installed
}

/// Where a root client looks for `systemctl`, in order.
const ROOT_SYSTEMCTL: &[&str] = &["/usr/bin/systemctl", "/bin/systemctl"];
/// Where a root client looks for `systemd-run`, in order.
const ROOT_SYSTEMD_RUN: &[&str] = &["/usr/bin/systemd-run", "/bin/systemd-run"];

/// One systemd command a starter runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SystemdCall {
    /// `systemctl` or `systemd-run`: a bare name (found on `PATH`) for an
    /// ordinary account, an absolute path for root.
    pub(crate) program: PathBuf,
    /// The arguments.
    pub(crate) args: Vec<OsString>,
    /// `Some`: the environment is cleared and holds only these (root);
    /// `None`: inherited.
    pub(crate) env: Option<Vec<(OsString, OsString)>>,
}

/// The transient unit's name: the installed unit's without `.service`.
fn transient_unit_name() -> &'static str {
    crabitty_brand::SESSIOND_UNIT_NAME
        .strip_suffix(".service")
        .unwrap_or(crabitty_brand::SESSIOND_UNIT_NAME)
}

/// The variable the shipped unit sets beside `ExitType=cgroup`
/// (`<P>_SESSIOND_EXIT_TYPE`, read by the daemon before a live upgrade).
fn exit_type_variable() -> String {
    format!("{}_SESSIOND_EXIT_TYPE", crabitty_brand::ENV_PREFIX)
}

/// The arguments of `systemd-run` that start the daemon as a transient
/// user unit: named as the installed unit without `.service`, unloaded
/// once it ends even when it failed (`--collect`, so a failed run never
/// blocks the next start), with the installed unit's `ExitType=cgroup`
/// and the variable that goes with it (live upgrade), running
/// `<session_binary> daemon --foreground`.
#[must_use]
pub fn transient_unit_args(session_binary: &Path) -> Vec<OsString> {
    let mut a: Vec<OsString> = vec![
        "--user".into(),
        format!("--unit={}", transient_unit_name()).into(),
        "--collect".into(),
        "--quiet".into(),
        "-p".into(),
        "ExitType=cgroup".into(),
        format!("--setenv={}=cgroup", exit_type_variable()).into(),
        "--".into(),
        session_binary.as_os_str().to_owned(),
    ];
    a.extend(["daemon", "--foreground"].map(OsString::from));
    a
}

/// The systemd starts to try for `plan`, in order. `root`:
/// `Some(root's home)` for a root client, which runs the commands from a
/// fixed place (the first of the candidates `is_file` finds; none: no
/// systemd start) with an empty environment plus root's runtime folder,
/// home and a fixed `PATH`, so they reach root's user manager and nobody
/// else's.
pub(crate) fn systemd_calls(
    plan: UnitPlan,
    session_binary: &Path,
    root: Option<Option<&Path>>,
    is_file: &dyn Fn(&Path) -> bool,
) -> Vec<(Started, SystemdCall)> {
    let (how, name, candidates, args): (_, _, _, Vec<OsString>) = match plan {
        UnitPlan::Spawn => return Vec::new(),
        UnitPlan::Installed => (
            Started::Unit,
            "systemctl",
            ROOT_SYSTEMCTL,
            ["--user", "start", "--", crabitty_brand::SESSIOND_UNIT_NAME]
                .iter()
                .map(OsString::from)
                .collect(),
        ),
        UnitPlan::Transient => (
            Started::TransientUnit,
            "systemd-run",
            ROOT_SYSTEMD_RUN,
            transient_unit_args(session_binary),
        ),
    };
    let call = match root {
        None => SystemdCall {
            program: name.into(),
            args,
            env: None,
        },
        Some(home) => {
            let Some(program) = candidates.iter().map(Path::new).find(|p| is_file(p)) else {
                return Vec::new();
            };
            let mut env: Vec<(OsString, OsString)> = vec![
                (
                    "XDG_RUNTIME_DIR".into(),
                    crabitty_config::account::ROOT_RUNTIME.into(),
                ),
                (
                    "PATH".into(),
                    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
                ),
            ];
            if let Some(h) = home {
                env.push(("HOME".into(), h.as_os_str().to_owned()));
            }
            SystemdCall {
                program: program.to_path_buf(),
                args,
                env: Some(env),
            }
        }
    };
    vec![(how, call)]
}

/// Runs one systemd command with null standard streams, bounded by
/// [`UNIT_START_WAIT`]; whether it exited 0.
fn run_call(call: &SystemdCall) -> bool {
    let mut cmd = Command::new(&call.program);
    if let Some(env) = &call.env {
        cmd.env_clear().envs(env.clone());
    }
    let Ok(mut child) = cmd
        .args(&call.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir("/")
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + UNIT_START_WAIT;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// The daemon's first act under `--detach` (spec 4.2): `setsid`, so it
/// has no controlling terminal and its own process group. A freshly
/// spawned child is never a process-group leader, so this succeeds there.
pub fn detach() -> io::Result<()> {
    rustix::process::setsid()
        .map(|_| ())
        .map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(runtime: Option<&str>) -> AppDirs {
        AppDirs {
            data: "/home/u/.local/share/x".into(),
            state: "/home/u/.local/state/x".into(),
            cache: "/home/u/.cache/x".into(),
            config: "/home/u/.config/x".into(),
            bundled: None,
            runtime: runtime.map(PathBuf::from),
        }
    }

    #[test]
    fn endpoint_paths() {
        let d = dirs(Some("/run/user/1000/app"));
        assert_eq!(
            for_user(&d).unwrap().path,
            Path::new("/run/user/1000/app/sessiond.sock")
        );
        // No runtime directory: per host under the state directory.
        let d = dirs(None);
        let a = endpoint_dir_for(&d, b"alpha");
        let b = endpoint_dir_for(&d, b"beta");
        assert_ne!(a, b);
        assert_eq!(
            a,
            Path::new("/home/u/.local/state/x")
                .join(format!("run-{}", crabitty_ipc::display_key(b"alpha")))
        );
        assert_eq!(a.file_name().unwrap().len(), "run-".len() + 16);
        let p = for_user(&d).unwrap().path;
        assert!(p.starts_with("/home/u/.local/state/x"));
        assert!(!p.starts_with("/tmp"));
        assert_eq!(p.file_name().unwrap(), "sessiond.sock");
    }

    #[test]
    fn the_session_listener_makes_root_a_guest_and_the_owner_an_admin() {
        let owner = session_peer(1000, Some(5), 1000).unwrap();
        assert_eq!(owner.kind, PeerKind::Local);
        assert!(owner.admin);
        assert_eq!((owner.uid, owner.account), (Some(1000), None));
        let root = session_peer(0, Some(6), 1000).unwrap();
        assert_eq!(
            root,
            crate::PeerInfo {
                kind: PeerKind::Shared,
                admin: false,
                pid: Some(6),
                uid: Some(0),
                bridge_addr: None,
                device: None,
                role_ceiling: crate::Role::ReadWrite,
                scope: crate::Scope::All,
                account: Some("root".into()),
            }
        );
        // What a daemon relies on keeps it a guest.
        assert!(!root.clone().normalized().admin);
        // A service that runs as root: uid 0 is its owner.
        let own_root = session_peer(0, None, 0).unwrap();
        assert!(own_root.admin && own_root.kind == PeerKind::Local);
        // Nobody else.
        assert_eq!(session_peer(1001, None, 1000), None);
        assert_eq!(session_peer(1000, None, 0), None);
    }

    #[test]
    fn override_must_be_absolute() {
        let env =
            |v: &'static str| move |k: &str| (k == Endpoint::env_var()).then(|| OsString::from(v));
        let d = dirs(Some("/run/user/1000/app"));
        assert!(matches!(
            Endpoint::from_lookup(&d, &env("relative.sock")),
            Err(TransportError::Io(_))
        ));
        // A directory that does not exist yet is checked at bind.
        let p = "/nonexistent-dir-for-test/x/s.sock";
        assert_eq!(
            Endpoint::from_lookup(&d, &env(p)).unwrap().path,
            Path::new(p)
        );
        // Empty means unset.
        assert_eq!(
            Endpoint::from_lookup(&d, &env("")).unwrap().path,
            Path::new("/run/user/1000/app/sessiond.sock")
        );
        // `/tmp` itself as the endpoint directory: its parent is `/`, ours
        // only for root, and `/tmp` is not a private directory.
        assert!(matches!(
            Endpoint::from_lookup(&d, &env("/tmp/sessiond.sock")),
            Err(TransportError::Unsafe(_))
        ));
    }

    #[test]
    fn root_starts_only_its_own_unit_through_its_own_user_manager() {
        let run = Path::new("/run/user/0");
        let own = run.join(crabitty_brand::DIR_NAME).join("sessiond.sock");
        let unit = Path::new("/root/.config/systemd/user").join(crabitty_brand::SESSIOND_UNIT_NAME);
        let manager = run.join("systemd").join("private");
        let all = |p: &Path| p == manager || p == unit;
        assert!(root_unit_applies(&own, Some(Path::new("/root")), &all));
        // No user manager of root's.
        assert!(!root_unit_applies(
            &own,
            Some(Path::new("/root")),
            &|p: &Path| p == unit
        ));
        // Not installed in root's folders (another account's home has it).
        let elsewhere =
            Path::new("/home/dana/.config/systemd/user").join(crabitty_brand::SESSIOND_UNIT_NAME);
        assert!(!root_unit_applies(
            &own,
            Some(Path::new("/root")),
            &|p: &Path| { p == manager || p == elsewhere }
        ));
        // A system unit folder counts.
        let packaged = Path::new("/usr/lib/systemd/user").join(crabitty_brand::SESSIOND_UNIT_NAME);
        assert!(root_unit_applies(&own, None, &|p: &Path| p == manager || p == packaged));
        // Any other endpoint (another account's runtime folder, the state
        // fallback): never the unit.
        let other = Path::new("/run/user/1000")
            .join(crabitty_brand::DIR_NAME)
            .join("sessiond.sock");
        assert!(!root_unit_applies(&other, Some(Path::new("/root")), &all));
        assert!(!root_unit_applies(
            Path::new("/root/.local/state/x/run-1/sessiond.sock"),
            Some(Path::new("/root")),
            &all
        ));
    }

    #[test]
    fn the_last_line_a_stopped_service_said_is_carried_cleaned() {
        let name = crabitty_brand::SESSION_BINARY_NAME;
        let said = format!(
            "{name}: config: something\n{name}: The background session service does not run plugins as root.\n\n"
        );
        assert_eq!(
            said_line(said.as_bytes()).as_deref(),
            Some("The background session service does not run plugins as root.")
        );
        assert_eq!(said_line(b"  \n\n"), None);
        assert_eq!(said_line(b""), None);
        assert_eq!(
            said_line(b"odd \x1b[31mred\x07").as_deref(),
            Some("odd [31mred")
        );
    }

    /// The root chain on a tree this test owns, with "trusted = me" (a
    /// folder of another account cannot be made without privilege).
    #[test]
    fn the_root_chain_makes_missing_folders_only_below_good_ones() {
        use crabitty_privilege::chain::Policy;
        let me = ipc::current_uid();
        let policy = Policy::executable(me);
        let base = std::env::temp_dir().join(format!("st-root-chain-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        if crabitty_privilege::chain::check_dir_chain(&base, &policy).is_err() {
            eprintln!("skipped: the temporary folder's chain does not pass here");
            return;
        }
        let dir = base.join("state").join("run-1");
        // Without `create` a missing folder means no service.
        assert!(matches!(
            root_chain(&dir, false, &policy),
            Err(TransportError::NotRunning)
        ));
        root_chain(&dir, true, &policy).unwrap();
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        root_chain(&dir, false, &policy).unwrap();
        // A folder others can write on the way: named, nothing made below.
        fs::set_permissions(base.join("state"), fs::Permissions::from_mode(0o777)).unwrap();
        let below = base.join("state").join("run-2");
        match root_chain(&below, true, &policy) {
            Err(TransportError::Unsafe(p)) => assert_eq!(p, base.join("state")),
            other => panic!("{other:?}"),
        }
        assert!(!below.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn unit_only_for_the_default_endpoint_with_a_user_manager() {
        let base = |k: &str| match k {
            "XDG_RUNTIME_DIR" => Some(OsString::from("/run/user/1000")),
            "HOME" => Some(OsString::from("/home/u")),
            _ => None,
        };
        let default = Path::new("/run/user/1000")
            .join(crabitty_brand::DIR_NAME)
            .join("sessiond.sock");
        let unit = format!(
            "/home/u/.config/systemd/user/{}",
            crabitty_brand::SESSIOND_UNIT_NAME
        );
        let all =
            |p: &Path| p == Path::new("/run/user/1000/systemd/private") || p == Path::new(&unit);
        assert!(unit_applies(&default, &base, &all));
        // Not installed.
        assert!(!unit_applies(&default, &base, &|p: &Path| p
            == Path::new("/run/user/1000/systemd/private")));
        // No user manager.
        assert!(!unit_applies(&default, &base, &|p: &Path| p == Path::new(&unit)));
        // A private endpoint (tests, overrides) never starts the unit.
        assert!(!unit_applies(Path::new("/x/y/sessiond.sock"), &base, &all));
        let with_override = |k: &str| {
            if k == Endpoint::env_var() {
                Some(OsString::from(default.clone()))
            } else {
                base(k)
            }
        };
        assert!(!unit_applies(&default, &with_override, &all));
        let no_runtime = |k: &str| {
            if k == "XDG_RUNTIME_DIR" {
                None
            } else {
                base(k)
            }
        };
        assert!(!unit_applies(&default, &no_runtime, &all));
        let packaged = format!(
            "/usr/lib/systemd/user/{}",
            crabitty_brand::SESSIOND_UNIT_NAME
        );
        assert!(unit_applies(&default, &base, &|p: &Path| p
            == Path::new("/run/user/1000/systemd/private")
            || p == Path::new(&packaged)));
    }

    #[test]
    fn the_plan_is_the_unit_when_installed_else_a_transient_unit_else_the_spawn() {
        let base = |k: &str| match k {
            "XDG_RUNTIME_DIR" => Some(OsString::from("/run/user/1000")),
            "HOME" => Some(OsString::from("/home/u")),
            _ => None,
        };
        let default = Path::new("/run/user/1000")
            .join(crabitty_brand::DIR_NAME)
            .join("sessiond.sock");
        let manager = Path::new("/run/user/1000/systemd/private");
        let unit =
            Path::new("/home/u/.config/systemd/user").join(crabitty_brand::SESSIOND_UNIT_NAME);
        let all = |p: &Path| p == manager || p == unit;
        assert_eq!(user_plan(&default, &base, &all), UnitPlan::Installed);
        // A user manager without the unit file: a transient unit.
        assert_eq!(
            user_plan(&default, &base, &|p: &Path| p == manager),
            UnitPlan::Transient
        );
        // No user manager (containers, other init systems): the spawn,
        // installed or not.
        assert_eq!(
            user_plan(&default, &base, &|p: &Path| p == unit),
            UnitPlan::Spawn
        );
        assert_eq!(user_plan(&default, &base, &|_| false), UnitPlan::Spawn);
        // A socket override or another endpoint never uses a unit name
        // shared with the real service, transient or not.
        let with_override = |k: &str| {
            if k == Endpoint::env_var() {
                Some(OsString::from(default.clone()))
            } else {
                base(k)
            }
        };
        assert_eq!(
            user_plan(&default, &with_override, &|p: &Path| p == manager),
            UnitPlan::Spawn
        );
        assert_eq!(
            user_plan(Path::new("/x/y/sessiond.sock"), &base, &|p: &Path| p
                == manager),
            UnitPlan::Spawn
        );
        // Root: its own manager only; a transient unit when root has no
        // unit file.
        let run0 = Path::new("/run/user/0");
        let own = run0.join(crabitty_brand::DIR_NAME).join("sessiond.sock");
        let manager0 = run0.join("systemd").join("private");
        assert_eq!(
            root_plan(&own, Some(Path::new("/root")), &|p: &Path| p == manager0),
            UnitPlan::Transient
        );
        assert_eq!(
            root_plan(&own, Some(Path::new("/root")), &|_| false),
            UnitPlan::Spawn
        );
        assert_eq!(
            root_plan(&default, Some(Path::new("/root")), &|p: &Path| p
                == manager0
                || p == manager),
            UnitPlan::Spawn
        );
    }

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_systemd_commands_are_exactly_these() {
        let bin = Path::new("/opt/x/lib/session");
        let stem = crabitty_brand::SESSIOND_UNIT_NAME
            .strip_suffix(".service")
            .unwrap();
        let var = format!("{}_SESSIOND_EXIT_TYPE", crabitty_brand::ENV_PREFIX);
        assert!(systemd_calls(UnitPlan::Spawn, bin, None, &|_| true).is_empty());
        assert_eq!(
            systemd_calls(UnitPlan::Installed, bin, None, &|_| true),
            [(
                Started::Unit,
                SystemdCall {
                    program: "systemctl".into(),
                    args: os(&["--user", "start", "--", crabitty_brand::SESSIOND_UNIT_NAME]),
                    env: None,
                }
            )]
        );
        let transient = os(&[
            "--user",
            &format!("--unit={stem}"),
            "--collect",
            "--quiet",
            "-p",
            "ExitType=cgroup",
            &format!("--setenv={var}=cgroup"),
            "--",
            "/opt/x/lib/session",
            "daemon",
            "--foreground",
        ]);
        assert_eq!(
            systemd_calls(UnitPlan::Transient, bin, None, &|_| true),
            [(
                Started::TransientUnit,
                SystemdCall {
                    program: "systemd-run".into(),
                    args: transient.clone(),
                    env: None,
                }
            )]
        );
        // Root: from a fixed place, with only the fixed environment.
        let root = systemd_calls(
            UnitPlan::Transient,
            bin,
            Some(Some(Path::new("/root"))),
            &|p: &Path| p == Path::new("/bin/systemd-run"),
        );
        assert_eq!(root.len(), 1);
        let (how, call) = &root[0];
        assert_eq!(*how, Started::TransientUnit);
        assert_eq!(call.program, Path::new("/bin/systemd-run"));
        assert_eq!(call.args, transient);
        let env = call.env.clone().expect("a cleared environment");
        let keys: Vec<&OsString> = env.iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["XDG_RUNTIME_DIR", "PATH", "HOME"]);
        assert_eq!(env[0].1, "/run/user/0");
        assert_eq!(env[2].1, "/root");
        let root_unit = systemd_calls(UnitPlan::Installed, bin, Some(None), &|p: &Path| {
            p == Path::new("/usr/bin/systemctl")
        });
        assert_eq!(root_unit[0].1.program, Path::new("/usr/bin/systemctl"));
        assert_eq!(root_unit[0].1.env.as_ref().map(Vec::len), Some(2));
        // Root without the program: no systemd start.
        assert!(systemd_calls(UnitPlan::Transient, bin, Some(None), &|_| false).is_empty());
    }

    #[test]
    fn the_start_order_falls_through_a_refusal_or_a_service_that_never_answers() {
        let call = |how: Started| {
            (
                how,
                SystemdCall {
                    program: how.word().into(),
                    args: Vec::new(),
                    env: None,
                },
            )
        };
        let calls = [call(Started::TransientUnit)];
        // systemd-run refuses (an older systemd that does not know
        // ExitType=, a unit of that name already loaded): no wait, the
        // caller spawns.
        let mut ran = Vec::new();
        let mut waited = 0;
        let r: Option<(Started, ())> = start_order(
            &calls,
            &mut |c| {
                ran.push(c.program.clone());
                false
            },
            &mut || {
                waited += 1;
                Some(())
            },
        );
        assert_eq!(r, None);
        assert_eq!(ran, [PathBuf::from("transient-unit")]);
        assert_eq!(waited, 0);
        // Started, but the service never answers: the caller spawns.
        let r: Option<(Started, ())> = start_order(&calls, &mut |_| true, &mut || None);
        assert_eq!(r, None);
        // Started and answering.
        assert_eq!(
            start_order(&calls, &mut |_| true, &mut || Some(7)),
            Some((Started::TransientUnit, 7))
        );
        // Nothing to try: straight to the spawn.
        let r: Option<(Started, ())> =
            start_order(&[], &mut |_| panic!("nothing runs"), &mut || Some(()));
        assert_eq!(r, None);
    }
}
