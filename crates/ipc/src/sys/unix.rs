//! Linux: a Unix stream socket in a private directory (spec 10.2). No
//! `unsafe`: `std::os::unix::net` plus rustix's safe wrappers for
//! `SO_PEERCRED`, `geteuid`, `flock` and a non-blocking `connect`.
//!
//! Access control:
//! - `$XDG_RUNTIME_DIR` must be absolute, owned by us, and not writable by
//!   group or others (the XDG Base Directory specification requires 0700);
//!   otherwise there is no single-instance mode (silently: it is the
//!   environment, not an attack we can report usefully).
//! - `<runtime>/<DIR_NAME>` is created 0700 and then checked with
//!   `lstat`: a real directory (not a symlink), owned by us, no group or
//!   other permission bits. Anything else is `Untrusted` on both sides.
//! - Server: an exclusive, non-blocking `flock` on `instance-<key>.lock`
//!   (opened `O_NOFOLLOW`, checked to be our regular file) is held for the
//!   server's lifetime. Holding it proves no other server of this protocol
//!   is alive, so a socket found then is stale; it is removed only after a
//!   connect to it was refused (spec 10.4). Launches racing at start-up
//!   serialise on the lock: exactly one binds.
//! - Every accepted connection: `SO_PEERCRED` uid must equal ours, else it
//!   is closed without a byte read.
//! - Client: the same directory check before connecting, a non-blocking
//!   connect (a full backlog is "unresponsive", never a hang), then
//!   `SO_PEERCRED` on the server's side: its uid must equal ours.
//! - No abstract-namespace socket (anyone in the network namespace could
//!   bind the name first).

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rustix::fs::FlockOperation;
use rustix::io::Errno;
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

use crate::IpcError;

/// Our uid: the effective one, which the kernel stamps on the files and
/// sockets we make and reports to a peer through `SO_PEERCRED` (every
/// program of the product refuses to run when it differs from the real
/// one, so for them the two are equal).
pub(crate) fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

pub(crate) fn endpoint_from(env: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf, IpcError> {
    let runtime = env("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or(IpcError::Unsupported)?;
    let display = env("WAYLAND_DISPLAY")
        .filter(|v| !v.is_empty())
        .or_else(|| env("DISPLAY").filter(|v| !v.is_empty()))
        .unwrap_or_default();
    let key = crate::display_key(display.as_encoded_bytes());
    Ok(runtime
        .join(crabitty_brand::DIR_NAME)
        .join(format!("instance-{key}.sock")))
}

/// The runtime directory (the endpoint directory's parent): ours and not
/// writable by anyone else, else no single-instance mode.
pub(crate) fn check_runtime_dir(dir: &Path, uid: u32) -> Result<(), IpcError> {
    let m = fs::metadata(dir).map_err(|_| IpcError::Unsupported)?;
    if !m.is_dir() || m.uid() != uid || m.mode() & 0o022 != 0 {
        return Err(IpcError::Unsupported);
    }
    Ok(())
}

/// The endpoint directory: a real directory owned by `uid`, mode without
/// group or other bits. A missing directory is `NoInstance`.
pub(crate) fn check_endpoint_dir(dir: &Path, uid: u32) -> Result<(), IpcError> {
    let m = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(IpcError::NoInstance),
        Err(e) => return Err(IpcError::Io(e)),
    };
    let what = dir.display();
    if m.file_type().is_symlink() {
        return Err(IpcError::Untrusted(format!("{what} is a symbolic link")));
    }
    if !m.is_dir() {
        return Err(IpcError::Untrusted(format!("{what} is not a directory")));
    }
    if m.uid() != uid {
        return Err(IpcError::Untrusted(format!(
            "{what} is owned by uid {}",
            m.uid()
        )));
    }
    if m.mode() & 0o077 != 0 {
        return Err(IpcError::Untrusted(format!(
            "{what} has mode {:o}, expected 700",
            m.mode() & 0o7777
        )));
    }
    Ok(())
}

/// A connecting peer is accepted only when it runs as us.
pub(crate) fn peer_allowed(peer_uid: u32, our_uid: u32) -> bool {
    peer_uid == our_uid
}

/// The rule of the session listener alone: a peer that runs as us, or as
/// root.
pub(crate) fn peer_or_root(peer_uid: u32, our_uid: u32) -> bool {
    peer_uid == our_uid || peer_uid == 0
}

/// A connected peer's uid and pid as the kernel recorded them when it
/// connected (`SO_PEERCRED`).
pub(crate) fn peer_cred(s: &UnixStream) -> io::Result<(u32, Option<u32>)> {
    let c = rustix::net::sockopt::socket_peercred(s).map_err(io::Error::from)?;
    Ok((
        c.uid.as_raw(),
        u32::try_from(c.pid.as_raw_nonzero().get()).ok(),
    ))
}

fn endpoint_dir(endpoint: &Path) -> Result<&Path, IpcError> {
    endpoint
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or(IpcError::Unsupported)
}

/// The bound server endpoint.
#[derive(Debug)]
pub(crate) struct SysListener {
    listener: UnixListener,
    path: PathBuf,
    /// Device and inode of the socket file we created: shutdown removes
    /// the file only if it is still ours.
    id: (u64, u64),
    uid: u32,
    stop: Arc<AtomicBool>,
    /// The exclusive `flock`, released when the file closes (after the
    /// socket is removed: fields drop in declaration order, but `Drop`
    /// below runs first).
    _lock: File,
}

/// Stops a [`SysListener`]'s accept loop from another thread.
#[derive(Debug)]
pub(crate) struct SysStopper {
    path: PathBuf,
    stop: Arc<AtomicBool>,
}

impl SysStopper {
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking `accept`: a connection that the loop drops at
        // once because the flag is set.
        let _ = UnixStream::connect(&self.path);
    }
}

fn lock_path(endpoint: &Path) -> PathBuf {
    endpoint.with_extension("lock")
}

impl SysListener {
    pub(crate) fn bind(path: &Path) -> Result<Self, IpcError> {
        let uid = uid();
        let dir = endpoint_dir(path)?;
        if let Some(runtime) = dir.parent() {
            check_runtime_dir(runtime, uid)?;
        }
        match DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(IpcError::Io(e)),
        }
        check_endpoint_dir(dir, uid)?;

        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(lock_path(path))
            .map_err(|e| match e.raw_os_error() {
                Some(code) if code == Errno::LOOP.raw_os_error() => {
                    IpcError::Untrusted("the lock file is a symbolic link".into())
                }
                _ => IpcError::Io(e),
            })?;
        let m = lock.metadata()?;
        if !m.is_file() || m.uid() != uid {
            return Err(IpcError::Untrusted(
                "the lock file is not this user's regular file".into(),
            ));
        }
        match rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(Errno::WOULDBLOCK) => return Err(IpcError::InstanceRunning),
            Err(e) => return Err(IpcError::Io(e.into())),
        }

        // We hold the lock: a socket here is stale unless it answers.
        if fs::symlink_metadata(path).is_ok() {
            match UnixStream::connect(path) {
                Ok(_) => return Err(IpcError::InstanceRunning),
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    match fs::remove_file(path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(IpcError::Io(e)),
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(IpcError::Io(e)),
            }
        }
        let listener = UnixListener::bind(path).map_err(|e| match e.kind() {
            io::ErrorKind::AddrInUse => IpcError::InstanceRunning,
            _ => IpcError::Io(e),
        })?;
        let m = fs::symlink_metadata(path)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
            id: (m.dev(), m.ino()),
            uid,
            stop: Arc::new(AtomicBool::new(false)),
            _lock: lock,
        })
    }

    pub(crate) fn stopper(&self) -> SysStopper {
        SysStopper {
            path: self.path.clone(),
            stop: Arc::clone(&self.stop),
        }
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// The next connection from a peer running as us. `Ok(None)` once
    /// stopped. Peers of another uid are closed and skipped.
    pub(crate) fn accept(&mut self) -> io::Result<Option<(SysConn, Option<u32>)>> {
        loop {
            let (stream, _) = self.listener.accept()?;
            if self.stopped() {
                return Ok(None);
            }
            let cred = match rustix::net::sockopt::socket_peercred(&stream) {
                Ok(c) => c,
                Err(_) => continue,
            };
            if !peer_allowed(cred.uid.as_raw(), self.uid) {
                continue;
            }
            let pid = u32::try_from(cred.pid.as_raw_nonzero().get()).ok();
            return Ok(Some((SysConn::new(stream), pid)));
        }
    }
}

impl SysListener {
    /// The next connection whose peer `rule(peer_uid, our_uid)` admits,
    /// with the peer's pid and uid as `cred` reads them (`SO_PEERCRED` in
    /// the product; a test stands in another uid). `Ok(None)` once
    /// stopped. A peer the rule refuses, or whose credentials cannot be
    /// read, is closed before a byte is read and skipped.
    pub(crate) fn accept_by(
        &mut self,
        rule: &dyn Fn(u32, u32) -> bool,
        cred: &crate::endpoint::PeerCred<'_>,
    ) -> io::Result<Option<(SysConn, Option<u32>, u32)>> {
        loop {
            let (stream, _) = self.listener.accept()?;
            if self.stopped() {
                return Ok(None);
            }
            let Ok((uid, pid)) = cred(&stream) else {
                continue;
            };
            if !rule(uid, self.uid) {
                continue;
            }
            return Ok(Some((SysConn::new(stream), pid, uid)));
        }
    }
}

impl Drop for SysListener {
    fn drop(&mut self) {
        // Remove the socket only if the file at the path is still the one
        // we bound (never someone else's), while we still hold the lock.
        if let Ok(m) = fs::symlink_metadata(&self.path)
            && (m.dev(), m.ino()) == self.id
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// A connection with an overall deadline per phase: each read or write
/// waits at most until the deadline.
#[derive(Debug)]
pub(crate) struct SysConn {
    pub(crate) stream: UnixStream,
    deadline: Option<Instant>,
}

impl SysConn {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            deadline: None,
        }
    }

    pub(crate) fn set_deadline(&mut self, at: Instant) {
        self.deadline = Some(at);
    }

    /// The server's hello was accepted (Linux: the activation token in the
    /// request carries focus; nothing to do here).
    pub(crate) fn server_accepted(&mut self, _pid: u32) -> Result<(), IpcError> {
        Ok(())
    }

    fn remaining(&self) -> io::Result<Option<std::time::Duration>> {
        match self.deadline {
            None => Ok(None),
            Some(d) => {
                let left = d.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    Err(io::Error::from(io::ErrorKind::TimedOut))
                } else {
                    Ok(Some(left))
                }
            }
        }
    }
}

impl Read for SysConn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.remaining()?;
        self.stream.set_read_timeout(left)?;
        self.stream.read(buf)
    }
}

impl Write for SysConn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let left = self.remaining()?;
        self.stream.set_write_timeout(left)?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn connect(path: &Path, _deadline: Instant) -> Result<SysConn, IpcError> {
    let uid = uid();
    check_endpoint_dir(endpoint_dir(path)?, uid)?;
    let addr = SocketAddrUnix::new(path).map_err(|_| IpcError::Unsupported)?;
    let fd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .map_err(io::Error::from)?;
    match rustix::net::connect(&fd, &addr) {
        Ok(()) => {}
        Err(Errno::NOENT | Errno::CONNREFUSED) => return Err(IpcError::NoInstance),
        // A full backlog (EAGAIN): the server is not accepting.
        Err(Errno::AGAIN | Errno::INPROGRESS) => return Err(IpcError::Unresponsive),
        Err(e) => return Err(IpcError::Io(e.into())),
    }
    rustix::io::ioctl_fionbio(fd.as_fd(), false).map_err(io::Error::from)?;
    let stream = UnixStream::from(fd);
    let cred = rustix::net::sockopt::socket_peercred(&stream).map_err(io::Error::from)?;
    if !peer_allowed(cred.uid.as_raw(), uid) {
        return Err(IpcError::Untrusted(format!(
            "the endpoint's server runs as uid {}",
            cred.uid.as_raw()
        )));
    }
    Ok(SysConn::new(stream))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_needs_an_absolute_runtime_dir() {
        let env = |pairs: Vec<(&'static str, &'static str)>| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        assert!(matches!(
            endpoint_from(&env(vec![])),
            Err(IpcError::Unsupported)
        ));
        assert!(matches!(
            endpoint_from(&env(vec![("XDG_RUNTIME_DIR", "relative")])),
            Err(IpcError::Unsupported)
        ));
        let p = endpoint_from(&env(vec![
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("DISPLAY", ":0"),
        ]))
        .unwrap();
        let key = crate::display_key(b"wayland-1");
        assert_eq!(
            p,
            Path::new("/run/user/1000")
                .join(crabitty_brand::DIR_NAME)
                .join(format!("instance-{key}.sock"))
        );
        // X11 only: DISPLAY; empty WAYLAND_DISPLAY counts as unset.
        let x = endpoint_from(&env(vec![
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("WAYLAND_DISPLAY", ""),
            ("DISPLAY", ":1"),
        ]))
        .unwrap();
        assert!(
            x.to_string_lossy()
                .ends_with(&format!("instance-{}.sock", crate::display_key(b":1")))
        );
        assert_ne!(p, x);
    }

    #[test]
    fn peer_uid_must_match() {
        assert!(peer_allowed(1000, 1000));
        assert!(!peer_allowed(0, 1000));
        assert!(!peer_allowed(1001, 1000));
    }

    #[test]
    fn the_session_listeners_rule_adds_root_and_nobody_else() {
        assert!(peer_or_root(1000, 1000));
        assert!(peer_or_root(0, 1000));
        assert!(peer_or_root(0, 0));
        assert!(!peer_or_root(1001, 1000));
        assert!(!peer_or_root(u32::MAX, 1000));
    }

    /// A private runtime folder for one test (0700), removed when dropped.
    struct Runtime(PathBuf);

    impl Runtime {
        fn new() -> Self {
            use std::sync::atomic::AtomicUsize;
            static N: AtomicUsize = AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "ipa-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            DirBuilder::new().mode(0o700).create(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for Runtime {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The second accept entry, with the peer's credentials stood in: a
    /// refused uid and an unreadable credential are closed unread and
    /// skipped; the admitted peer comes back with its uid and pid.
    #[test]
    fn accept_by_returns_the_admitted_peers_uid_and_closes_the_rest_unread() {
        use std::cell::RefCell;
        /// What the stand-in credentials say, last first.
        type Said = RefCell<Vec<io::Result<(u32, Option<u32>)>>>;
        let rt = Runtime::new();
        let path = rt.0.join("d").join("s.sock");
        let mut l = SysListener::bind(&path).unwrap();
        let ours = l.uid;
        let other = ours.wrapping_add(1);
        // In order: another uid, a failed read, root.
        let mut refused = UnixStream::connect(&path).unwrap();
        let mut unread = UnixStream::connect(&path).unwrap();
        let _root = UnixStream::connect(&path).unwrap();
        let said: Said = RefCell::new(vec![
            Ok((0, Some(7))),
            Err(io::Error::other("no credentials")),
            Ok((other, Some(5))),
        ]);
        let cred = |_: &UnixStream| said.borrow_mut().pop().unwrap();
        let (_, pid, uid) = l.accept_by(&peer_or_root, &cred).unwrap().unwrap();
        assert_eq!((uid, pid), (0, Some(7)));
        for s in [&mut refused, &mut unread] {
            s.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut got = Vec::new();
            s.read_to_end(&mut got).unwrap();
            assert!(got.is_empty());
        }
        // The owner's own rule through the same entry.
        let _again = UnixStream::connect(&path).unwrap();
        let _mine = UnixStream::connect(&path).unwrap();
        let said: Said = RefCell::new(vec![Ok((ours, Some(9))), Ok((other, Some(8)))]);
        let cred = |_: &UnixStream| said.borrow_mut().pop().unwrap();
        let (_, pid, uid) = l.accept_by(&peer_allowed, &cred).unwrap().unwrap();
        assert_eq!((uid, pid), (ours, Some(9)));
        // The real credentials: this process.
        let _real = UnixStream::connect(&path).unwrap();
        let (_, pid, uid) = l.accept_by(&peer_allowed, &peer_cred).unwrap().unwrap();
        assert_eq!((uid, pid), (ours, Some(std::process::id())));
        // Stopped: `None`.
        let stop = l.stopper();
        stop.stop();
        assert!(l.accept_by(&peer_or_root, &peer_cred).unwrap().is_none());
    }
}
