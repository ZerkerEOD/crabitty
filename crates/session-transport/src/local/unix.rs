//! Linux and macOS: a Unix stream socket in a private directory (spec
//! 4.1), built on `crabitty_ipc::endpoint` (the single-instance endpoint's
//! checks, lock, stale-socket rule and peer credentials). No `unsafe`: std,
//! rustix's safe wrappers and the pty crate's peer credentials.
//!
//! What differs between the two sits in small functions: the service
//! manager's start (`manager_start`: systemd on Linux, launchd on macOS;
//! a service of root on macOS is started detached, [`detached_only`]) and
//! the longest socket path (`crabitty_ipc::endpoint::check_path_fits`).
//! Both admit root into another account's service as a guest
//! ([`session_rule`]).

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

fn invalid(m: impl Into<String>) -> TransportError {
    TransportError::Io(io::Error::new(io::ErrorKind::InvalidInput, m.into()))
}

/// The host name for the `run-<h>` fallback directory (the
/// single-instance endpoint's too).
fn hostname() -> Vec<u8> {
    crabitty_ipc::host_name()
}

/// `<runtime>/sessiond.sock`, else `<state>/run-<h>/sessiond.sock`.
pub(crate) fn for_user(dirs: &AppDirs) -> Result<Endpoint, TransportError> {
    Ok(Endpoint {
        path: endpoint_dir_for(dirs, &hostname()).join(socket_file_name()),
    })
}

pub(super) fn endpoint_dir_for(dirs: &AppDirs, host: &[u8]) -> PathBuf {
    match &dirs.runtime {
        Some(r) => r.clone(),
        None => crabitty_ipc::state_run_dir(&dirs.state, host),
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
    } else if fs::symlink_metadata(runtime).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        // Nothing was ever started here: the folder that holds the
        // endpoint's (the state folder when there is no runtime folder) is
        // made by the first start. A folder that exists is checked below.
        return Err(TransportError::NotRunning);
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
        fits(path)?;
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

    pub(crate) fn lock_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.inner.lock_fd()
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
            let Some((stream, pid, uid)) = self.inner.accept_by(&session_rule)? else {
                return Err(stopped());
            };
            if let Some(peer) = session_peer(uid, pid, self.uid) {
                return Ok(Box::new(LocalStream::new(stream, peer)));
            }
        }
    }
}

/// The session listener's rule, on Linux and macOS alike: a peer that runs
/// as us or as root ([`ipc::peer_or_root`]). The system decides what root
/// may reach; root comes in as a guest ([`session_peer`]), never as an
/// admin of another account's service.
fn session_rule(peer_uid: u32, our_uid: u32) -> bool {
    ipc::peer_or_root(peer_uid, our_uid)
}

/// A socket path the system cannot take is refused before anything is
/// made or tried (macOS: with a sentence that names the folder; Linux:
/// nothing changes here).
fn fits(path: &Path) -> Result<(), TransportError> {
    ipc::check_path_fits(path).map_err(|e| match e {
        IpcError::Io(e) => TransportError::Io(e),
        other => TransportError::Io(io::Error::other(other.to_string())),
    })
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
    fits(path)?;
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
    let pid = crabitty_pty::peer_cred(&stream).ok().map(|c| c.pid);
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
/// tried in order: on Linux the installed user unit, else a transient user
/// unit (both only for the default endpoint with a user manager); on macOS
/// the installed launchd agent, else a launchd job of its own (both never
/// for an endpoint the socket variable names); then the detached spawn.
fn autostart(
    path: &Path,
    session_binary: &Path,
) -> Result<(UnixStream, Option<u32>, Started), TransportError> {
    if !session_binary.is_absolute() {
        return Err(invalid("the session executable must be an absolute path"));
    }
    let root = crabitty_privilege::uid::is_root();
    if let Some(m) = crate::root_service_refusal(std::env::consts::OS)
        && root
    {
        return Err(TransportError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            m,
        )));
    }
    check_dirs(path, true)?;
    let _lock = start_lock(path)?;
    match try_connect(path) {
        Err(TransportError::NotRunning) => {}
        r => return r.map(|(stream, pid)| (stream, pid, Started::AlreadyRunning)),
    }
    if !detached_only(std::env::consts::OS, root)
        && let Some((how, (stream, pid))) = manager_start(path, session_binary, &mut || {
            wait_for_daemon(path, None).ok()
        })
    {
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

/// Whether the start on `os` skips the service manager and spawns the
/// service detached at once: root's own service on macOS. Root has no
/// login session there, and a job in launchd's system domain is a daemon
/// of the machine, which root's service is not; the detached service
/// (`setsid` first) outlives the starter as on Linux.
fn detached_only(os: &str, root: bool) -> bool {
    root && os == "macos"
}

/// The service manager's start, tried before the detached spawn: systemd's
/// user manager on Linux ([`super::systemd::start`]).
#[cfg(target_os = "linux")]
use super::systemd::start as manager_start;

/// The service manager's start, tried before the detached spawn: launchd
/// on macOS ([`super::launchd::start`]).
#[cfg(target_os = "macos")]
use super::launchd::start as manager_start;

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
    use std::ffi::OsString;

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
                account_id: Some(crate::AccountId::Uid(0)),
                integrity: None,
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

    /// Root is let into another account's service (as a guest, by
    /// `session_peer`) on Linux and macOS alike. Broken, this would show
    /// root shut out on one of them, or another ordinary account let in.
    #[test]
    fn the_listener_admits_the_owner_and_root_and_nobody_else() {
        assert!(session_rule(1000, 1000));
        assert!(!session_rule(1001, 1000));
        assert!(session_rule(0, 1000));
        assert!(session_rule(0, 0));
        assert!(!session_rule(1000, 0));
    }

    /// A service of root on macOS is started detached, never as a launchd
    /// job. Broken, this would show root's start going to launchd on
    /// macOS, or another account's (or Linux's) start losing its service
    /// manager.
    #[test]
    fn only_roots_start_on_macos_skips_the_service_manager() {
        assert!(detached_only("macos", true));
        assert!(!detached_only("macos", false));
        assert!(!detached_only("linux", true));
        assert!(!detached_only("linux", false));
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

    /// The folder that holds the endpoint's folder (the state folder when
    /// there is no runtime folder) does not exist before the first start:
    /// a look finds no service there and makes nothing; a start makes it
    /// private; once it exists it is checked as before.
    #[test]
    fn a_missing_holder_folder_means_no_service_and_a_start_makes_it_private() {
        if crabitty_privilege::uid::is_root() {
            eprintln!("skipped: root takes the chain check instead");
            return;
        }
        let base = std::env::temp_dir().join(format!("st-holder-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let holder = base.join("state").join("app");
        let path = holder.join("run-1").join("s.sock");
        assert!(matches!(
            check_dirs(&path, false),
            Err(TransportError::NotRunning)
        ));
        assert!(!base.join("state").exists(), "a look makes nothing");
        check_dirs(&path, true).unwrap();
        let mode = fs::metadata(&holder).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        // Others may write in it now: refused, as before.
        fs::set_permissions(&holder, fs::Permissions::from_mode(0o777)).unwrap();
        match check_dirs(&path, false) {
            Err(TransportError::Unsafe(p)) => assert_eq!(p, holder),
            other => panic!("{other:?}"),
        }
        let _ = fs::remove_dir_all(&base);
    }
}
