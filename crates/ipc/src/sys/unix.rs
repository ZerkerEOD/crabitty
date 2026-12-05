//! Linux and macOS: a Unix stream socket in a private directory (spec
//! 10.2). No `unsafe`: `std::os::unix::net`, rustix's safe wrappers for
//! `geteuid`, `flock` and a non-blocking `connect`, and the pty crate's
//! peer credentials ([`crabitty_pty::peer_cred`]: `SO_PEERCRED` on Linux,
//! `getpeereid` and `LOCAL_PEERPID` on macOS).
//!
//! What differs between the two sits in small functions: the peer's
//! credentials ([`peer_cred`]), the socket a client opens
//! ([`client_socket`]) and the longest socket path ([`check_path_fits`]).
//! The macOS side is written and type-checked, and has not run on a Mac.
//!
//! Access control:
//! - `$XDG_RUNTIME_DIR` must be absolute, owned by us, and not writable by
//!   group or others (the XDG Base Directory specification requires 0700);
//!   otherwise there is no single-instance mode (silently: it is the
//!   environment, not an attack we can report usefully).
//! - Without an absolute `$XDG_RUNTIME_DIR` (macOS has none) the endpoint
//!   is in the background session service's folder
//!   `<state>/run-<host key>/`, the state folder taking the place of the
//!   runtime folder in every check; the server makes a missing state folder
//!   0700, as the service's first start does. Without a home folder there
//!   is no single-instance mode.
//! - `<runtime>/<DIR_NAME>` is created 0700 and then checked with
//!   `lstat`: a real directory (not a symlink), owned by us, no group or
//!   other permission bits. Anything else is `Untrusted` on both sides.
//! - Server: an exclusive, non-blocking `flock` on `instance-<key>.lock`
//!   (opened `O_NOFOLLOW`, checked to be our regular file) is held for the
//!   server's lifetime. Holding it proves no other server of this protocol
//!   is alive, so a socket found then is stale; it is removed only after a
//!   connect to it was refused (spec 10.4). Launches racing at start-up
//!   serialise on the lock: exactly one binds.
//! - Every accepted connection: the peer's uid must equal ours, else it is
//!   closed without a byte read.
//! - Client: the same directory check before connecting, a non-blocking
//!   connect (a full backlog is "unresponsive", never a hang), then the
//!   server's uid must equal ours.
//! - macOS: a socket path longer than the system allows is refused with a
//!   sentence that names the folder, never shortened.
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

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::fs::FlockOperation;
use rustix::io::Errno;
use rustix::net::{AddressFamily, RecvFlags, SendFlags, SocketAddrUnix, SocketFlags, SocketType};

use crate::IpcError;

/// Our uid: the effective one, which the kernel stamps on the files and
/// sockets we make and reports to a peer through `SO_PEERCRED` (every
/// program of the product refuses to run when it differs from the real
/// one, so for them the two are equal).
pub(crate) fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

pub(crate) fn endpoint_from(env: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf, IpcError> {
    endpoint_on(env, &host_name())
}

/// [`endpoint_from`] on the host named `host` (tests).
pub(crate) fn endpoint_on(
    env: &dyn Fn(&str) -> Option<OsString>,
    host: &[u8],
) -> Result<PathBuf, IpcError> {
    let abs = |name: &str| {
        env(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let display = env("WAYLAND_DISPLAY")
        .filter(|v| !v.is_empty())
        .or_else(|| env("DISPLAY").filter(|v| !v.is_empty()))
        .unwrap_or_default();
    let key = crate::display_key(display.as_encoded_bytes());
    let file = format!("instance-{key}.sock");
    if let Some(runtime) = abs("XDG_RUNTIME_DIR") {
        return Ok(runtime.join(crabitty_brand::DIR_NAME).join(file));
    }
    // No runtime folder (macOS has none): the background session service's
    // folder under the state folder, as the configuration crate places the
    // state folder (`AppDirs::resolve`).
    let state = abs("XDG_STATE_HOME")
        .or_else(|| abs("HOME").map(|h| h.join(".local").join("state")))
        .ok_or(IpcError::Unsupported)?
        .join(crabitty_brand::DIR_NAME);
    Ok(crate::state_run_dir(&state, host).join(file))
}

/// This host's name, which names the `run-<key>` folder under the state
/// folder.
pub(crate) fn host_name() -> Vec<u8> {
    rustix::system::uname().nodename().to_bytes().to_vec()
}

/// The folder that holds `dir`, when the server may make it: the state
/// folder above a `run-<key>` endpoint folder (the background session
/// service makes it the same way). A runtime folder is never made.
fn made_on_bind(dir: &Path) -> Option<&Path> {
    let run = dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(crate::RUN_PREFIX));
    if run { dir.parent() } else { None }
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

/// A connected peer's uid and pid as the kernel recorded them
/// ([`crabitty_pty::peer_cred`]).
pub(crate) fn peer_cred(s: &UnixStream) -> io::Result<(u32, Option<u32>)> {
    let c = crabitty_pty::peer_cred(s)?;
    Ok((c.uid, Some(c.pid)))
}

/// The longest socket path macOS takes, in bytes: `sun_path` in
/// `<sys/un.h>` is 104 bytes, and the terminating NUL that std and rustix
/// write needs one of them.
#[cfg(any(target_os = "macos", test))]
pub(crate) const MACOS_PATH_MAX: usize = 103;

/// The socket path must fit the system's socket address (macOS: at most
/// [`MACOS_PATH_MAX`] bytes): a longer one is refused with a sentence that
/// names the folder. Linux keeps its own handling (the bind or connect
/// fails), unchanged.
pub(crate) fn check_path_fits(path: &Path) -> Result<(), IpcError> {
    #[cfg(target_os = "macos")]
    {
        path_fits(path, MACOS_PATH_MAX, "macOS")
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Ok(())
    }
}

/// [`check_path_fits`] for a system named `system` that takes at most
/// `max` bytes.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn path_fits(path: &Path, max: usize, system: &str) -> Result<(), IpcError> {
    let len = path.as_os_str().len();
    if len <= max {
        return Ok(());
    }
    let folder = path
        .parent()
        .map_or_else(|| path.display().to_string(), |p| p.display().to_string());
    Err(IpcError::Io(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "The socket cannot be made in the folder {folder}: its path would be {len} bytes long, \
             and {system} allows at most {max}. Use a folder with a shorter path."
        ),
    )))
}

/// The socket a client connects with: close-on-exec and non-blocking. On
/// Linux both flags come with the socket; macOS has no `SOCK_CLOEXEC` or
/// `SOCK_NONBLOCK`, so they are set right after it is made (another
/// thread's `fork` and `exec` in between could inherit it, as with any
/// socket std makes there).
fn client_socket() -> io::Result<std::os::fd::OwnedFd> {
    #[cfg(target_os = "linux")]
    {
        rustix::net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )
        .map_err(io::Error::from)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let fd = rustix::net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::empty(),
            None,
        )?;
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
        rustix::io::ioctl_fionbio(&fd, true)?;
        Ok(fd)
    }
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
    lock: File,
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
        check_path_fits(path)?;
        let uid = uid();
        let dir = endpoint_dir(path)?;
        if let Some(state) = made_on_bind(dir)
            && fs::symlink_metadata(state).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(state)
                .map_err(IpcError::Io)?;
        }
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
            lock,
        })
    }

    /// The endpoint lock's file, whose exclusive `flock` this listener
    /// holds for as long as it lives.
    pub(crate) fn lock_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.lock.as_fd()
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
            let Ok((peer_uid, pid)) = peer_cred(&stream) else {
                continue;
            };
            if !peer_allowed(peer_uid, self.uid) {
                continue;
            }
            return Ok(Some((SysConn::new(stream), pid)));
        }
    }
}

impl SysListener {
    /// The next connection whose peer `rule(peer_uid, our_uid)` admits,
    /// with the peer's pid and uid as `cred` reads them ([`peer_cred`] in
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

impl SysConn {
    /// Waits until the socket is ready for `events` or the deadline has
    /// passed (`WouldBlock`, what a socket timeout reported before). The
    /// wait is `poll(2)`: the socket's own timeouts are never set, because
    /// macOS refuses `setsockopt` with `EINVAL` once the peer has closed
    /// its end, even while its last bytes are still to be read.
    fn ready(&self, events: PollFlags) -> io::Result<()> {
        loop {
            let timeout = match self.remaining()? {
                None => None,
                Some(left) => Some(Timespec::try_from(left).map_err(io::Error::other)?),
            };
            let mut fds = [PollFd::new(&self.stream, events)];
            match rustix::event::poll(&mut fds, timeout.as_ref()) {
                Ok(0) => return Err(io::ErrorKind::WouldBlock.into()),
                Ok(_) => return Ok(()),
                Err(Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl Read for SysConn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            self.ready(PollFlags::IN)?;
            match rustix::net::recv(&self.stream, &mut *buf, RecvFlags::DONTWAIT) {
                Ok((n, _)) => return Ok(n),
                Err(Errno::AGAIN | Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl Write for SysConn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            self.ready(PollFlags::OUT)?;
            match rustix::net::send(&self.stream, buf, SendFlags::DONTWAIT) {
                Ok(n) => return Ok(n),
                Err(Errno::AGAIN | Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn connect(path: &Path, _deadline: Instant) -> Result<SysConn, IpcError> {
    check_path_fits(path)?;
    let uid = uid();
    check_endpoint_dir(endpoint_dir(path)?, uid)?;
    let addr = SocketAddrUnix::new(path).map_err(|_| IpcError::Unsupported)?;
    let fd = client_socket()?;
    match rustix::net::connect(&fd, &addr) {
        Ok(()) => {}
        Err(Errno::NOENT | Errno::CONNREFUSED) => return Err(IpcError::NoInstance),
        // A full backlog (EAGAIN): the server is not accepting.
        Err(Errno::AGAIN | Errno::INPROGRESS) => return Err(IpcError::Unresponsive),
        Err(e) => return Err(IpcError::Io(e.into())),
    }
    rustix::io::ioctl_fionbio(fd.as_fd(), false).map_err(io::Error::from)?;
    let stream = UnixStream::from(fd);
    let (server_uid, _) = peer_cred(&stream)?;
    if !peer_allowed(server_uid, uid) {
        return Err(IpcError::Untrusted(format!(
            "the endpoint's server runs as uid {server_uid}"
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
        // Neither a runtime folder nor a home: nowhere.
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

    /// Without an absolute runtime folder (macOS, or a Linux session
    /// without one) the endpoint is in the background session service's
    /// `run-<host key>` folder under the state folder; with one, nothing
    /// changes.
    #[test]
    fn without_a_runtime_folder_the_endpoint_is_under_the_state_folder() {
        let env = |pairs: Vec<(&'static str, &'static str)>| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let dir = crabitty_brand::DIR_NAME;
        let file = format!("instance-{}.sock", crate::display_key(b""));
        let run = format!("run-{}", crate::display_key(b"alpha"));
        let home = endpoint_on(&env(vec![("HOME", "/Users/a")]), b"alpha").unwrap();
        assert_eq!(
            home,
            Path::new("/Users/a/.local/state")
                .join(dir)
                .join(&run)
                .join(&file)
        );
        let state = endpoint_on(
            &env(vec![
                ("HOME", "/Users/a"),
                ("XDG_STATE_HOME", "/s"),
                ("XDG_RUNTIME_DIR", "relative"),
            ]),
            b"alpha",
        )
        .unwrap();
        assert_eq!(state, Path::new("/s").join(dir).join(&run).join(&file));
        // A relative state folder counts as unset.
        let rel = endpoint_on(
            &env(vec![("HOME", "/Users/a"), ("XDG_STATE_HOME", "s")]),
            b"alpha",
        )
        .unwrap();
        assert_eq!(rel, home);
        // Another host, another folder.
        let other = endpoint_on(&env(vec![("HOME", "/Users/a")]), b"beta").unwrap();
        assert_ne!(other, home);
        // With a runtime folder: exactly as before.
        let runtime = endpoint_on(
            &env(vec![("HOME", "/h"), ("XDG_RUNTIME_DIR", "/run/user/1000")]),
            b"alpha",
        )
        .unwrap();
        assert_eq!(runtime, Path::new("/run/user/1000").join(dir).join(&file));
    }

    /// The server makes the state folder above a `run-` folder (0700), never
    /// a runtime folder, and binds there; a client finds it.
    #[test]
    fn a_server_without_a_runtime_folder_makes_the_state_folder_and_binds() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = PathBuf::from(format!("/tmp/ipc-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
        let state = base.join("state").join(crabitty_brand::DIR_NAME);
        let path = crate::state_run_dir(&state, b"alpha").join("instance-0.sock");
        assert_eq!(made_on_bind(path.parent().unwrap()), Some(state.as_path()));
        assert_eq!(made_on_bind(&base.join(crabitty_brand::DIR_NAME)), None);
        // A client before any server: nothing runs.
        assert!(matches!(
            connect(&path, Instant::now()),
            Err(IpcError::NoInstance)
        ));
        let server = SysListener::bind(&path).unwrap();
        let m = fs::metadata(&state).unwrap();
        assert_eq!(m.mode() & 0o777, 0o700);
        assert!(connect(&path, Instant::now()).is_ok());
        drop(server);
        // A missing runtime folder is still never made.
        let runtime = base
            .join("no-runtime")
            .join(crabitty_brand::DIR_NAME)
            .join("i.sock");
        assert!(SysListener::bind(&runtime).is_err());
        assert!(fs::symlink_metadata(base.join("no-runtime")).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    /// The macOS limit, checked on every system: at the limit the path
    /// passes; one byte over, the sentence names the folder and both
    /// lengths, and nothing is shortened.
    #[test]
    fn a_socket_path_over_the_limit_is_refused_with_a_sentence() {
        let folder = format!("/Users/someone/{}", "f".repeat(80));
        let fits = format!("{folder}/{}", "s".repeat(MACOS_PATH_MAX - folder.len() - 1));
        assert_eq!(fits.len(), MACOS_PATH_MAX);
        assert!(path_fits(Path::new(&fits), MACOS_PATH_MAX, "macOS").is_ok());
        let over = format!("{fits}x");
        match path_fits(Path::new(&over), MACOS_PATH_MAX, "macOS") {
            Err(IpcError::Io(e)) => {
                assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
                assert_eq!(
                    e.to_string(),
                    format!(
                        "The socket cannot be made in the folder {folder}: its path would be \
                         104 bytes long, and macOS allows at most 103. Use a folder with a \
                         shorter path."
                    )
                );
            }
            other => panic!("{other:?}"),
        }
        // This system's own check: Linux keeps its handling (nothing
        // refused here); macOS refuses the same path.
        let here = check_path_fits(Path::new(&over));
        assert_eq!(here.is_err(), cfg!(target_os = "macos"), "{here:?}");
    }

    /// macOS: binding and connecting refuse an over-long path before any
    /// folder is made (Linux fails these in `bind` and `connect` instead,
    /// as before).
    #[cfg(target_os = "macos")]
    #[test]
    fn bind_and_connect_refuse_an_over_long_path_on_macos() {
        let rt = Runtime::new();
        let dir = rt.0.join("d".repeat(MACOS_PATH_MAX));
        let path = dir.join("s.sock");
        for r in [
            SysListener::bind(&path).map(|_| ()),
            connect(&path, Instant::now()).map(|_| ()),
        ] {
            match r {
                Err(IpcError::Io(e)) => {
                    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
                    assert!(e.to_string().contains(&dir.display().to_string()), "{e}");
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(!dir.exists(), "nothing made");
    }

    /// A client's socket is close-on-exec and non-blocking on every
    /// system (macOS sets both after making it).
    #[test]
    fn the_client_socket_is_close_on_exec_and_non_blocking() {
        let fd = client_socket().unwrap();
        let fd_flags = rustix::io::fcntl_getfd(&fd).unwrap();
        assert!(fd_flags.contains(rustix::io::FdFlags::CLOEXEC));
        let fl = rustix::fs::fcntl_getfl(&fd).unwrap();
        assert!(fl.contains(rustix::fs::OFlags::NONBLOCK));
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
        // Set while the listener still holds the other ends: macOS refuses
        // a socket option with `EINVAL` once the peer has closed.
        for s in [&refused, &unread] {
            s.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
        }
        let said: Said = RefCell::new(vec![
            Ok((0, Some(7))),
            Err(io::Error::other("no credentials")),
            Ok((other, Some(5))),
        ]);
        let cred = |_: &UnixStream| said.borrow_mut().pop().unwrap();
        let (_, pid, uid) = l.accept_by(&peer_or_root, &cred).unwrap().unwrap();
        assert_eq!((uid, pid), (0, Some(7)));
        for s in [&mut refused, &mut unread] {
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

    /// What the peer wrote before it closed is read whole under a
    /// deadline, a byte at a time, then the end; a silent peer meets the
    /// deadline. macOS refuses a socket timeout once the peer has closed
    /// (`EINVAL`), so the deadline never sets one.
    #[test]
    fn a_closed_peers_last_bytes_are_read_under_a_deadline() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut c = SysConn::new(a);
        c.set_deadline(Instant::now() + std::time::Duration::from_secs(5));
        (&b).write_all(b"xy").unwrap();
        drop(b);
        let mut one = [0u8; 1];
        assert_eq!(c.read(&mut one).unwrap(), 1);
        assert_eq!(c.read(&mut one).unwrap(), 1);
        assert_eq!(one, *b"y");
        assert_eq!(c.read(&mut one).unwrap(), 0);
        assert_eq!(c.write(b"z").unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        let (a, _b) = UnixStream::pair().unwrap();
        let mut c = SysConn::new(a);
        let t = Instant::now();
        c.set_deadline(t + std::time::Duration::from_millis(100));
        let e = c.read(&mut one).unwrap_err();
        assert!(
            matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
            "{e:?}"
        );
        assert!(t.elapsed() >= std::time::Duration::from_millis(90));
    }
}
