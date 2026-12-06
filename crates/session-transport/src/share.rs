//! The shared socket: the one endpoint of the daemon that other accounts
//! of the same machine can reach, at `<base>/<DIR_NAME>-share-<uid>/s`.
//!
//! The base is `/tmp` (on macOS `/private/tmp`, the folder its `/tmp`
//! link names: the base itself must be no link), the one folder every
//! account can reach without root. That folder is shared and anyone may create names in it, so
//! nothing here is trusted because of a path or a file mode:
//!
//! - The daemon's side ([`SharedSocket::create`]) takes its folder step by
//!   step, never following a link: the base must be a sticky folder owned
//!   by root (or, for tests, a private folder of the caller's); the folder
//!   is made 0700, or an existing one must be a real folder of ours with no
//!   write bit for anyone else, checked by `lstat` and again on the opened
//!   descriptor; an exclusive `flock` is held on that descriptor for the
//!   socket's life (so `systemd-tmpfiles` does not age the folder away);
//!   only then is a stale socket of ours removed and the new one bound.
//!   A failed step ends the attempt with a reason; there is no other path.
//! - Who may come in is decided by the peer's uid as the kernel reports it
//!   ([`peer_cred`]: `SO_PEERCRED` on Linux, `getpeereid` on macOS), by
//!   the daemon, at accept time. The
//!   socket is 0666 and the folder 0711 so that every account can connect
//!   at all; the modes decide nothing.
//! - The other account's side ([`connect_shared`]) computes the path from
//!   the owner's uid alone, requires the folder to be the owner's and the
//!   server end of the connection to run as the owner, and never starts a
//!   daemon.
//!
//! Linux and macOS. Windows has a shared pipe instead,
//! `\\.\pipe\<DIR_NAME>-share-<owner SID>` ([`share_pipe_for`]): the
//! system decides who may open it from its access list, which the daemon
//! builds from the list's security identifiers and rebuilds when the list
//! changes; the daemon then identifies every client from its token
//! (impersonation after its first byte) and decides by its SID; the other
//! account's side requires the pipe's owner to be the account it asked for
//! before it writes a byte. Elsewhere every operation says it is not
//! available.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

/// The socket's file name inside the folder.
pub const SOCKET_NAME: &str = "s";

/// The base folder when nothing else is set: `/tmp`, on macOS the folder
/// its `/tmp` link names (the base is checked without following a link).
pub const DEFAULT_BASE: &str = if cfg!(target_os = "macos") {
    "/private/tmp"
} else {
    "/tmp"
};

/// `<ENV_PREFIX>_SHARE_BASE`: a folder that replaces `/tmp` on both sides
/// (tests only; nothing sets it otherwise). It must pass the same checks.
#[must_use]
pub fn base_env_var() -> String {
    format!("{}_SHARE_BASE", crabitty_brand::ENV_PREFIX)
}

/// The base folder: `<ENV_PREFIX>_SHARE_BASE` when it is set to an
/// absolute path, else [`DEFAULT_BASE`]. `TMPDIR` is not read: the other account
/// must find the same path from the owner's uid alone.
#[must_use]
pub fn base_from(env: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    env(&base_env_var())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(DEFAULT_BASE))
}

/// [`base_from`] with the process environment.
#[must_use]
pub fn base() -> PathBuf {
    base_from(&|k| std::env::var_os(k))
}

/// The folder of the owner `uid`: `<base>/<DIR_NAME>-share-<uid>`.
#[must_use]
pub fn dir_for(base: &Path, uid: u32) -> PathBuf {
    base.join(format!("{}-share-{uid}", crabitty_brand::DIR_NAME))
}

/// The socket of the owner `uid`.
#[must_use]
pub fn socket_for(base: &Path, uid: u32) -> PathBuf {
    dir_for(base, uid).join(SOCKET_NAME)
}

/// The peer of an accepted connection as the kernel reported it at
/// connect time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerCred {
    /// The peer's uid.
    pub uid: u32,
    /// The peer's pid (shown, never a decision input).
    pub pid: Option<u32>,
}

/// Why the shared socket could not be made: a sentence for the owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareError(pub String);

impl fmt::Display for ShareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ShareError {}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use unix::{
    ShareStopper, SharedSocket, connect_account, connect_account_with, connect_shared,
    connect_shared_with, guest_transport, peer_cred,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::unix::fs::{
        DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _,
        PermissionsExt as _,
    };
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use rustix::fs::{AtFlags, FileType, FlockOperation, Mode, OFlags};
    use rustix::io::Errno;

    use super::{PeerCred, SOCKET_NAME, ShareError, dir_for};
    use crate::local::LocalStream;
    use crate::{PeerInfo, PeerKind, Role, Scope, Transport, TransportError};

    /// The sticky bit (inode(7)).
    const STICKY: u32 = 0o1000;
    /// Write for group or others.
    const OTHERS_WRITE: u32 = 0o022;

    fn shown(p: &Path) -> String {
        p.display().to_string()
    }

    /// An I/O error as the end of a reason: what is wrong, in plain
    /// words where the kind is a common one, and without the system's
    /// error number.
    pub(super) fn why(e: &io::Error) -> String {
        match e.kind() {
            io::ErrorKind::PermissionDenied => "you are not allowed to change it".into(),
            io::ErrorKind::NotFound => "a folder on its path does not exist".into(),
            io::ErrorKind::ReadOnlyFilesystem => "it is on a read-only file system".into(),
            io::ErrorKind::StorageFull => "the disk is full".into(),
            io::ErrorKind::AddrInUse => "another program is listening there".into(),
            _ => {
                let text = e.to_string();
                match text.find(" (os error ") {
                    Some(i) => text[..i].to_lowercase(),
                    None => text.to_lowercase(),
                }
            }
        }
    }

    fn not_ours(p: &Path) -> ShareError {
        ShareError(format!(
            "{} exists and is not a private folder of yours",
            shown(p)
        ))
    }

    /// Step 1: the base is a real folder, and either sticky and root's (the
    /// system's `/tmp`) or `caller`'s own with no write bit for anyone else
    /// (a private base for tests).
    fn check_base(base: &Path, caller: u32) -> Result<(), ShareError> {
        let bad = || {
            ShareError(format!(
                "{} is not a folder owned by root with the sticky bit set, as /tmp is",
                shown(base)
            ))
        };
        let m = fs::symlink_metadata(base).map_err(|_| bad())?;
        if !m.file_type().is_dir() {
            return Err(bad());
        }
        let sticky_root = m.uid() == 0 && m.mode() & STICKY != 0;
        let private = m.uid() == caller && m.mode() & OTHERS_WRITE == 0;
        if sticky_root || private {
            Ok(())
        } else {
            Err(bad())
        }
    }

    /// The checks of step 3 on what `lstat` or `fstat` said: a folder of
    /// `uid` with no write bit for group or others.
    fn folder_ok(m: &fs::Metadata, uid: u32) -> bool {
        m.file_type().is_dir() && m.uid() == uid && m.mode() & OTHERS_WRITE == 0
    }

    /// The shared socket, listening. Dropping it removes the socket (only
    /// if it is still the one bound here) and the folder, then lets the
    /// folder's lock go.
    #[derive(Debug)]
    pub struct SharedSocket {
        /// Shared with the stoppers, which shut it down.
        listener: Arc<UnixListener>,
        /// The folder, opened without following a link and locked.
        dir: File,
        dir_path: PathBuf,
        path: PathBuf,
        /// Device and inode of the folder and of the socket.
        dir_id: (u64, u64),
        sock_id: (u64, u64),
        stop: Arc<AtomicBool>,
        /// macOS: the end of a pipe `accept` waits on beside the socket;
        /// a stopper writes to the other end.
        #[cfg(not(target_os = "linux"))]
        wake: std::io::PipeReader,
        #[cfg(not(target_os = "linux"))]
        waker: Arc<std::io::PipeWriter>,
    }

    /// Stops [`SharedSocket::accept`] from another thread.
    #[derive(Clone, Debug)]
    pub struct ShareStopper {
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        listener: Arc<UnixListener>,
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        path: PathBuf,
        stop: Arc<AtomicBool>,
        #[cfg(not(target_os = "linux"))]
        waker: Arc<std::io::PipeWriter>,
    }

    impl ShareStopper {
        /// Makes `accept` return `Ok(None)`, now and on every later call.
        pub fn stop(&self) {
            self.stop.store(true, Ordering::SeqCst);
            // macOS: `accept` waits on a pipe beside the socket (a
            // listening socket there may not wake when shut down, and its
            // name may be gone); one byte ends the wait.
            #[cfg(not(target_os = "linux"))]
            {
                use std::io::Write as _;
                let _ = (&*self.waker).write(&[1]);
            }
            // Linux: wake a blocked `accept` by shutting the listening
            // socket down: the call then returns with an error, at once and
            // every time after. This needs nothing of the socket's name,
            // which another process may have removed (a cleaner of the base
            // folder), so the thread that accepts always ends.
            #[cfg(target_os = "linux")]
            {
                let shut = rustix::net::shutdown(&*self.listener, rustix::net::Shutdown::Read);
                // If that was refused: a connection, which `accept` drops
                // at once because the flag is set.
                if shut.is_err() {
                    let _ = UnixStream::connect(&self.path);
                }
            }
        }
    }

    impl SharedSocket {
        /// Makes the folder and the socket of the owner `uid` under `base`,
        /// in the order of the module comment; the first step that fails
        /// ends it with its reason, and nothing it found is changed.
        /// `uid` is the account the folder must belong to: this process's
        /// in the daemon; a test passes another to see a folder that is
        /// not its own refused.
        pub fn create(base: &Path, uid: u32) -> Result<Self, ShareError> {
            let caller = rustix::process::geteuid().as_raw();
            // 1. The base.
            check_base(base, caller)?;
            let p = dir_for(base, uid);
            // 2. The folder, 0700. `mkdir` never follows a link at `p`.
            let existed = match fs::DirBuilder::new().mode(0o700).create(&p) {
                Ok(()) => false,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => true,
                Err(e) => {
                    return Err(ShareError(format!(
                        "the folder {} could not be made: {}",
                        shown(&p),
                        why(&e)
                    )));
                }
            };
            // 3. One that was there must be a real folder of ours.
            if existed {
                match fs::symlink_metadata(&p) {
                    Ok(m) if folder_ok(&m, uid) => {}
                    _ => return Err(not_ours(&p)),
                }
            }
            // 4. Open it without following a link, check again on the
            //    descriptor, lock it, then 0711.
            let dir = OpenOptions::new()
                .read(true)
                .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
                .open(&p)
                .map_err(|_| not_ours(&p))?;
            let dm = dir.metadata().map_err(|_| not_ours(&p))?;
            if !folder_ok(&dm, uid) {
                return Err(not_ours(&p));
            }
            match rustix::fs::flock(&dir, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {}
                Err(Errno::WOULDBLOCK) => {
                    return Err(ShareError(format!(
                        "the folder {} is locked by another process",
                        shown(&p)
                    )));
                }
                Err(e) => {
                    return Err(ShareError(format!(
                        "the folder {} could not be locked: {}",
                        shown(&p),
                        why(&io::Error::from(e))
                    )));
                }
            }
            dir.set_permissions(fs::Permissions::from_mode(0o711))
                .map_err(|e| {
                    ShareError(format!(
                        "the folder {} could not be opened to other accounts: {}",
                        shown(&p),
                        why(&e)
                    ))
                })?;
            let path = p.join(SOCKET_NAME);
            // 5. What is at `s`: nothing, a stale socket of ours (the
            //    private socket's lock says no other daemon of ours runs),
            //    or something that is left alone.
            match rustix::fs::statat(&dir, SOCKET_NAME, AtFlags::SYMLINK_NOFOLLOW) {
                Err(Errno::NOENT) => {}
                Ok(st)
                    if FileType::from_raw_mode(st.st_mode) == FileType::Socket
                        && st.st_uid == uid =>
                {
                    rustix::fs::unlinkat(&dir, SOCKET_NAME, AtFlags::empty()).map_err(|e| {
                        ShareError(format!(
                            "the old socket {} could not be removed: {}",
                            shown(&path),
                            why(&io::Error::from(e))
                        ))
                    })?;
                }
                _ => {
                    return Err(ShareError(format!(
                        "{} exists and is not a socket of yours",
                        shown(&path)
                    )));
                }
            }
            // 6. Bind, 0666, listen; remember what was bound.
            let listener = UnixListener::bind(&path).map_err(|e| {
                ShareError(format!(
                    "the socket {} could not be made: {}",
                    shown(&path),
                    why(&e)
                ))
            })?;
            let bound = rustix::fs::chmodat(
                &dir,
                SOCKET_NAME,
                Mode::from_raw_mode(0o666),
                AtFlags::empty(),
            )
            .and_then(|()| rustix::fs::statat(&dir, SOCKET_NAME, AtFlags::SYMLINK_NOFOLLOW));
            let st = match bound {
                Ok(st) => st,
                Err(e) => {
                    let _ = rustix::fs::unlinkat(&dir, SOCKET_NAME, AtFlags::empty());
                    return Err(ShareError(format!(
                        "the socket {} could not be opened to other accounts: {}",
                        shown(&path),
                        why(&io::Error::from(e))
                    )));
                }
            };
            #[cfg(not(target_os = "linux"))]
            let (wake, waker) = {
                let made = std::io::pipe().and_then(|(r, w)| {
                    // Never blocks the stopper; the listener is read only
                    // once `poll` says a connection waits.
                    rustix::io::ioctl_fionbio(&w, true)?;
                    listener.set_nonblocking(true)?;
                    Ok((r, w))
                });
                match made {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = rustix::fs::unlinkat(&dir, SOCKET_NAME, AtFlags::empty());
                        return Err(ShareError(format!(
                            "the socket {} cannot be served: {}",
                            shown(&path),
                            why(&e)
                        )));
                    }
                }
            };
            Ok(Self {
                listener: Arc::new(listener),
                dir,
                dir_path: p,
                path,
                dir_id: (dm.dev(), dm.ino()),
                sock_id: dev_ino(&st),
                stop: Arc::new(AtomicBool::new(false)),
                #[cfg(not(target_os = "linux"))]
                wake,
                #[cfg(not(target_os = "linux"))]
                waker: Arc::new(waker),
            })
        }

        /// Where the socket is.
        #[must_use]
        pub fn path(&self) -> &Path {
            &self.path
        }

        /// A handle that stops [`SharedSocket::accept`].
        #[must_use]
        pub fn stopper(&self) -> ShareStopper {
            ShareStopper {
                listener: Arc::clone(&self.listener),
                path: self.path.clone(),
                stop: Arc::clone(&self.stop),
                #[cfg(not(target_os = "linux"))]
                waker: Arc::clone(&self.waker),
            }
        }

        /// The next connection, with its peer as the kernel reports it (or
        /// why that could not be read). Reads nothing from the peer.
        /// `Ok(None)` once stopped.
        pub fn accept(&self) -> io::Result<Option<(UnixStream, io::Result<PeerCred>)>> {
            #[cfg(not(target_os = "linux"))]
            let accepted = self.wait_and_accept();
            #[cfg(target_os = "linux")]
            let accepted = self.listener.accept();
            // Stopped: whatever the call gave (the error of a listener
            // that was shut down, or a connection, which is dropped).
            if self.stop.load(Ordering::SeqCst) {
                return Ok(None);
            }
            let (stream, _) = accepted?;
            let cred = peer_cred(&stream);
            Ok(Some((stream, cred)))
        }
    }

    #[cfg(not(target_os = "linux"))]
    impl SharedSocket {
        /// macOS: waits in `poll` (no time limit, so an idle socket costs
        /// no wake-up) until a connection waits or a stopper wrote to the
        /// pipe, then accepts without blocking. An accepted socket takes
        /// the listener's non-blocking mode on macOS, so it is made
        /// blocking again.
        fn wait_and_accept(&self) -> io::Result<(UnixStream, std::os::unix::net::SocketAddr)> {
            use rustix::event::{PollFd, PollFlags, poll};
            loop {
                if self.stop.load(Ordering::SeqCst) {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "the shared socket was stopped",
                    ));
                }
                let mut fds = [
                    PollFd::new(&*self.listener, PollFlags::IN),
                    PollFd::new(&self.wake, PollFlags::IN),
                ];
                match poll(&mut fds, None) {
                    Ok(_) | Err(Errno::INTR) => {}
                    Err(e) => return Err(e.into()),
                }
                if !fds[0].revents().is_empty() {
                    match self.listener.accept() {
                        Ok((stream, addr)) => {
                            stream.set_nonblocking(false)?;
                            return Ok((stream, addr));
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }

    impl Drop for SharedSocket {
        fn drop(&mut self) {
            // The socket only if it is still the one bound here.
            let ours = rustix::fs::statat(&self.dir, SOCKET_NAME, AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|st| dev_ino(&st) == self.sock_id);
            if ours {
                let _ = rustix::fs::unlinkat(&self.dir, SOCKET_NAME, AtFlags::empty());
            }
            // The folder only if the name still holds the folder that was
            // locked (it cannot have changed: the base is sticky).
            if fs::symlink_metadata(&self.dir_path)
                .is_ok_and(|m| m.file_type().is_dir() && (m.dev(), m.ino()) == self.dir_id)
            {
                let _ = fs::remove_dir(&self.dir_path);
            }
            // The descriptor, and with it the lock, goes after this.
        }
    }

    /// Device and inode of a `stat`, as numbers to compare. The types
    /// differ by target (macOS's device is an `i32`): the device is taken
    /// bit for bit, which keeps it the same number for the comparison.
    #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
    fn dev_ino(st: &rustix::fs::Stat) -> (u64, u64) {
        (st.st_dev as u64, u64::from(st.st_ino))
    }

    /// A Unix stream socket, close-on-exec and non-blocking: on Linux both
    /// flags come with the socket; macOS has neither flag, so they are set
    /// right after it is made (another thread's `fork` and `exec` in between
    /// could inherit it, as with any socket std makes there).
    fn client_socket() -> io::Result<std::os::fd::OwnedFd> {
        #[cfg(target_os = "linux")]
        {
            rustix::net::socket_with(
                rustix::net::AddressFamily::UNIX,
                rustix::net::SocketType::STREAM,
                rustix::net::SocketFlags::CLOEXEC | rustix::net::SocketFlags::NONBLOCK,
                None,
            )
            .map_err(io::Error::from)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let fd = rustix::net::socket_with(
                rustix::net::AddressFamily::UNIX,
                rustix::net::SocketType::STREAM,
                rustix::net::SocketFlags::empty(),
                None,
            )?;
            rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
            rustix::io::ioctl_fionbio(&fd, true)?;
            Ok(fd)
        }
    }

    /// The peer of a connected Unix socket (`SO_PEERCRED`): the
    /// credentials the peer had when it connected, set by the kernel
    /// (unix(7)), read by the workspace's one peer-credentials function
    /// ([`crabitty_pty::peer_cred`]).
    pub fn peer_cred(s: &UnixStream) -> io::Result<PeerCred> {
        let c = crabitty_pty::peer_cred(s)?;
        Ok(PeerCred {
            uid: c.uid,
            pid: c.pid,
        })
    }

    /// An accepted connection of another account as a transport. The peer
    /// is always [`PeerKind::Shared`] and never an admin, whatever `peer`
    /// says.
    #[must_use]
    pub fn guest_transport(s: UnixStream, peer: PeerInfo) -> Box<dyn Transport> {
        let peer = PeerInfo {
            kind: PeerKind::Shared,
            admin: false,
            ..peer
        };
        Box::new(LocalStream::new(s, peer))
    }

    /// Connects to the shared socket of the owner `owner_uid` under `base`.
    ///
    /// The folder must be a real folder of the owner with no write bit for
    /// anyone else ([`TransportError::Unsafe`]); nothing there is the
    /// daemon's [`TransportError::NotRunning`]; the server end must run as
    /// the owner ([`TransportError::Peer`]). Never starts a daemon.
    pub fn connect_shared(
        base: &Path,
        owner_uid: u32,
    ) -> Result<Box<dyn Transport>, TransportError> {
        connect_shared_with(base, owner_uid, &peer_cred)
    }

    /// [`connect_shared`] with the server end's credentials read by
    /// `server_cred` instead of `SO_PEERCRED`: the seam through which a
    /// test of one account stands in a server of another uid. Every other
    /// step is the same, and nothing is written to the socket before the
    /// check.
    #[doc(hidden)]
    pub fn connect_shared_with(
        base: &Path,
        owner_uid: u32,
        server_cred: &dyn Fn(&UnixStream) -> io::Result<PeerCred>,
    ) -> Result<Box<dyn Transport>, TransportError> {
        let dir = dir_for(base, owner_uid);
        match fs::symlink_metadata(&dir) {
            Ok(m) if folder_ok(&m, owner_uid) => {}
            Ok(_) => return Err(TransportError::Unsafe(dir)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(TransportError::NotRunning);
            }
            Err(e) => return Err(TransportError::Io(e)),
        }
        let path = dir.join(SOCKET_NAME);
        let addr =
            rustix::net::SocketAddrUnix::new(&path).map_err(|e| TransportError::Io(e.into()))?;
        let fd = client_socket().map_err(TransportError::Io)?;
        match rustix::net::connect(&fd, &addr) {
            Ok(()) => {}
            Err(Errno::NOENT | Errno::CONNREFUSED) => return Err(TransportError::NotRunning),
            // A full backlog: not accepting now.
            Err(Errno::AGAIN | Errno::INPROGRESS) => {
                return Err(TransportError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the shared socket does not accept connections",
                )));
            }
            Err(e) => return Err(TransportError::Io(e.into())),
        }
        rustix::io::ioctl_fionbio(&fd, false).map_err(|e| TransportError::Io(e.into()))?;
        let stream = UnixStream::from(fd);
        let cred = server_cred(&stream)?;
        if cred.uid != owner_uid {
            return Err(TransportError::Peer(format!(
                "the shared socket's server runs as uid {}",
                cred.uid
            )));
        }
        Ok(Box::new(LocalStream::new(
            stream,
            PeerInfo {
                kind: PeerKind::Shared,
                admin: false,
                pid: cred.pid,
                uid: Some(cred.uid),
                bridge_addr: None,
                device: None,
                role_ceiling: Role::ReadOnly,
                scope: Scope::All,
                account: None,
                account_id: Some(crate::AccountId::Uid(cred.uid)),
                integrity: None,
            },
        )))
    }

    /// Connects, as root, to the private socket at `path` of the account
    /// `owner_uid` ([`connect_account_with`] with `SO_PEERCRED`).
    pub fn connect_account(
        path: &Path,
        owner_uid: u32,
    ) -> Result<Box<dyn Transport>, TransportError> {
        connect_account_with(path, owner_uid, &peer_cred)
    }

    /// Connects to the private socket at `path` of the account `owner_uid`
    /// (root reaching that account's sessions), with the server end's
    /// credentials read by `server_cred`.
    ///
    /// In order: the socket's folder, by `lstat`, must be a real folder of
    /// the account with no group or other bits, and the socket, by `lstat`,
    /// a socket of the account ([`TransportError::Unsafe`] naming the one
    /// that is not; nothing there is [`TransportError::NotRunning`]); the
    /// connect does not block (a full backlog is a timed-out
    /// [`TransportError::Io`]); then, before a byte is written, the server
    /// end must run as `owner_uid` ([`TransportError::Peer`]). The account
    /// owns the folder and can change what is in it between the checks and
    /// the connect: the last check is the one that decides. Never starts a
    /// daemon, never tries another socket.
    #[doc(hidden)]
    pub fn connect_account_with(
        path: &Path,
        owner_uid: u32,
        server_cred: &dyn Fn(&UnixStream) -> io::Result<PeerCred>,
    ) -> Result<Box<dyn Transport>, TransportError> {
        let dir = path
            .parent()
            .filter(|d| !d.as_os_str().is_empty() && path.is_absolute())
            .ok_or_else(|| TransportError::Unsafe(path.to_path_buf()))?;
        let private = |m: &fs::Metadata| {
            m.file_type().is_dir() && m.uid() == owner_uid && m.mode() & 0o077 == 0
        };
        match fs::symlink_metadata(dir) {
            Ok(m) if private(&m) => {}
            Ok(_) => return Err(TransportError::Unsafe(dir.to_path_buf())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(TransportError::NotRunning);
            }
            Err(e) => return Err(TransportError::Io(e)),
        }
        match fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_socket() && m.uid() == owner_uid => {}
            Ok(_) => return Err(TransportError::Unsafe(path.to_path_buf())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(TransportError::NotRunning);
            }
            Err(e) => return Err(TransportError::Io(e)),
        }
        let addr =
            rustix::net::SocketAddrUnix::new(path).map_err(|e| TransportError::Io(e.into()))?;
        let fd = client_socket().map_err(TransportError::Io)?;
        match rustix::net::connect(&fd, &addr) {
            Ok(()) => {}
            Err(Errno::NOENT | Errno::CONNREFUSED) => return Err(TransportError::NotRunning),
            Err(Errno::AGAIN | Errno::INPROGRESS) => {
                return Err(TransportError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the session daemon does not accept connections",
                )));
            }
            Err(e) => return Err(TransportError::Io(e.into())),
        }
        rustix::io::ioctl_fionbio(&fd, false).map_err(|e| TransportError::Io(e.into()))?;
        let stream = UnixStream::from(fd);
        let cred = server_cred(&stream)?;
        if cred.uid != owner_uid {
            return Err(TransportError::Peer(format!(
                "the socket's server runs as uid {}",
                cred.uid
            )));
        }
        Ok(Box::new(LocalStream::new(
            stream,
            PeerInfo {
                kind: PeerKind::Shared,
                admin: false,
                pid: cred.pid,
                uid: Some(cred.uid),
                bridge_addr: None,
                device: None,
                role_ceiling: Role::ReadOnly,
                scope: Scope::All,
                account: None,
                account_id: Some(crate::AccountId::Uid(cred.uid)),
                integrity: None,
            },
        )))
    }
}

/// The shared pipe of the owner whose security identifier is `owner_sid`
/// (Windows): `\\.\pipe\<DIR_NAME>-share-<SID>`, computed from the SID
/// alone.
#[must_use]
pub fn share_pipe_for(owner_sid: &str) -> PathBuf {
    PathBuf::from(format!(
        r"\\.\pipe\{}-share-{owner_sid}",
        crabitty_brand::DIR_NAME
    ))
}

#[cfg(windows)]
pub use win::{
    GuestAccess, PipeGuest, SharedPipe, SharedPipeStopper, WindowsAccounts, connect_account_sid,
    connect_shared_sid, list_pipes, own_token,
};

#[cfg(windows)]
mod win {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use crabitty_config::sharing::{AccountId, AccountIds};
    use crabitty_ipc::IpcError;
    use crabitty_ipc::endpoint as ipc;

    use super::{ShareError, share_pipe_for};
    use crate::local::{PipeTransport, facts, map};
    use crate::{
        Integrity, PeerInfo, PeerKind, Role, Scope, TokenFacts, Transport, TransportError,
    };

    /// How long a client waits while every instance of a pipe is busy.
    const BUSY_WAIT: Duration = Duration::from_secs(2);

    /// This process's token facts.
    ///
    /// # Errors
    /// The token could not be read.
    pub fn own_token() -> io::Result<TokenFacts> {
        Ok(facts(&ipc::our_token()?))
    }

    /// The names of the pipes of this machine, bounded. Every account
    /// chooses its own: hostile text, only ever a candidate.
    ///
    /// # Errors
    /// The list could not be read.
    pub fn list_pipes() -> io::Result<Vec<String>> {
        ipc::list_pipes(ipc::PIPES_MAX)
    }

    /// The system's account lookup (`LookupAccountNameW` and
    /// `LookupAccountSidW`): only user accounts resolve by name; a group or
    /// any other kind of name is "no such account". A security identifier
    /// resolves by its form, and [`AccountIds::is_person`] says what the
    /// system knows it to be, so that a group's entry is left out.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct WindowsAccounts;

    impl AccountIds for WindowsAccounts {
        fn resolve_id(&self, user: &str) -> io::Result<Option<AccountId>> {
            use crabitty_config::sharing::{AccountRef, account_ref_for};
            match account_ref_for(user, true) {
                Ok(AccountRef::Sid(s)) => Ok(AccountId::parse(s)),
                // A name the system knows as a group or another kind that
                // is not one person's account is said to be that
                // (`Unsupported`), not "no such account".
                Ok(AccountRef::Name(n) | AccountRef::Qualified(n)) => match ipc::lookup_name(n)? {
                    None => Ok(None),
                    Some((_, false)) => Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "the name is a group's or another kind of account's, not one person's",
                    )),
                    Some((sid, true)) => Ok(AccountId::parse(&sid)),
                },
                Ok(AccountRef::Uid(_)) | Err(_) => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not an account of this system",
                )),
            }
        }

        fn name_of_id(&self, id: &AccountId) -> Option<String> {
            let AccountId::Sid(sid) = id else {
                return None;
            };
            ipc::lookup_sid(sid).map(|(d, n)| if d.is_empty() { n } else { format!("{d}\\{n}") })
        }

        /// `LookupAccountSidW`'s use type: a user's account is one
        /// person's; a group, an alias, a well-known group, a computer or a
        /// deleted account is not; a SID the system does not know now (an
        /// account of a domain that cannot be reached) cannot be told.
        fn is_person(&self, id: &AccountId) -> Option<bool> {
            let AccountId::Sid(sid) = id else {
                return None;
            };
            ipc::sid_is_user(sid)
        }
    }

    /// Changes the shared pipe's access list from another thread.
    #[derive(Clone, Debug)]
    pub struct GuestAccess {
        owner: String,
        inner: ipc::PipeAccess,
    }

    impl GuestAccess {
        /// From now on the pipe admits the owner and the accounts `guests`
        /// (security identifiers) and nobody else.
        pub fn set_guests(&self, guests: &[String]) {
            if let Some(sddl) = ipc::share_pipe_sddl(&self.owner, guests) {
                self.inner.set(sddl);
            }
        }
    }

    /// Stops [`SharedPipe::accept`] from another thread.
    #[derive(Clone, Debug)]
    pub struct SharedPipeStopper(Arc<ipc::PipeStopper>);

    impl SharedPipeStopper {
        /// Makes `accept` return `Ok(None)`, now and on every later call.
        pub fn stop(&self) {
            self.0.stop();
        }
    }

    /// The shared pipe, listening. Dropping it closes its listening
    /// instance; connections already handed over live on.
    #[derive(Debug)]
    pub struct SharedPipe {
        pipe: ipc::SessionPipe,
        path: PathBuf,
        stopper: Arc<ipc::PipeStopper>,
    }

    /// An identified client of the shared pipe, not yet admitted.
    #[derive(Debug)]
    pub struct PipeGuest {
        conn: ipc::PipeConn,
        /// The client's account.
        pub sid: String,
        /// The client's integrity level.
        pub integrity: Integrity,
        /// The client's process id (shown, never a decision input).
        pub pid: Option<u32>,
    }

    impl PipeGuest {
        /// The admitted connection as a transport: always
        /// [`PeerKind::Shared`] and never an admin, whatever `peer` says.
        #[must_use]
        pub fn into_transport(self, peer: PeerInfo) -> Box<dyn Transport> {
            let peer = PeerInfo {
                kind: PeerKind::Shared,
                admin: false,
                integrity: Some(self.integrity),
                ..peer
            };
            Box::new(PipeTransport {
                conn: self.conn,
                peer,
            })
        }

        /// Closes the connection with nothing more read.
        pub fn close(self) {
            self.conn.shutdown();
        }
    }

    impl SharedPipe {
        /// Makes the shared pipe of `owner_sid` (this process's account)
        /// admitting `guests` (security identifiers). A pipe of that name
        /// that exists already was not made by this daemon (its private
        /// pipe keeps a second daemon of the account out), so it is
        /// refused, never joined.
        ///
        /// # Errors
        /// The sentence for the owner.
        pub fn create(owner_sid: &str, guests: &[String]) -> Result<Self, ShareError> {
            let path = share_pipe_for(owner_sid);
            let shown = path.display().to_string();
            let sddl = ipc::share_pipe_sddl(owner_sid, guests)
                .ok_or_else(|| ShareError("this account's identifier is not readable".into()))?;
            let pipe = ipc::SessionPipe::bind(&path, &sddl).map_err(|e| match e {
                IpcError::InstanceRunning => {
                    ShareError(format!("another program already holds the pipe {shown}"))
                }
                other => ShareError(format!("the pipe {shown} could not be made: {other}")),
            })?;
            let stopper = Arc::new(pipe.stopper());
            Ok(Self {
                pipe,
                path,
                stopper,
            })
        }

        /// The pipe's name.
        #[must_use]
        pub fn path(&self) -> &Path {
            &self.path
        }

        /// A handle that stops [`SharedPipe::accept`].
        #[must_use]
        pub fn stopper(&self) -> SharedPipeStopper {
            SharedPipeStopper(Arc::clone(&self.stopper))
        }

        /// A handle that changes who the pipe admits.
        #[must_use]
        pub fn access(&self, owner_sid: &str) -> GuestAccess {
            GuestAccess {
                owner: owner_sid.to_owned(),
                inner: self.pipe.access(),
            }
        }

        /// The next identified client (one byte read, its token read
        /// through impersonation; nothing else). `Ok(None)` once stopped.
        ///
        /// # Errors
        /// The pipe failed.
        pub fn accept(&mut self) -> io::Result<Option<PipeGuest>> {
            Ok(self.pipe.accept()?.map(|(conn, token, pid)| PipeGuest {
                conn,
                integrity: Integrity::from_rid(token.integrity),
                sid: token.sid,
                pid,
            }))
        }
    }

    /// Connects to the pipe `path` of the account `owner_sid` as a client of
    /// another account and checks its owner before anything is sent.
    fn connect_owned(path: &Path, owner_sid: &str) -> Result<Box<dyn Transport>, TransportError> {
        let conn = ipc::PipeConn::connect_guest(path, owner_sid, Instant::now() + BUSY_WAIT)
            .map_err(map)?;
        let pid = conn.server_pid();
        Ok(Box::new(PipeTransport {
            conn,
            peer: PeerInfo {
                kind: PeerKind::Shared,
                admin: false,
                pid,
                uid: None,
                bridge_addr: None,
                device: None,
                role_ceiling: Role::ReadOnly,
                scope: Scope::All,
                account: None,
                account_id: Some(AccountId::Sid(owner_sid.to_owned())),
                integrity: None,
            },
        }))
    }

    /// Connects to the shared pipe of the owner `owner_sid`, computed from
    /// the SID alone: opened with the guest rights only, and the pipe's
    /// owner must be `owner_sid` before a byte is written (a pipe that
    /// someone else made under that name is refused). Never starts a
    /// daemon.
    ///
    /// # Errors
    /// No pipe ([`TransportError::NotRunning`]); no access or another owner
    /// ([`TransportError::Peer`]).
    pub fn connect_shared_sid(owner_sid: &str) -> Result<Box<dyn Transport>, TransportError> {
        connect_owned(&share_pipe_for(owner_sid), owner_sid)
    }

    /// Connects, as an elevated administrator or SYSTEM, to the private
    /// pipe `path` of the account `owner_sid`, with the same checks as
    /// [`connect_shared_sid`]. Never starts a daemon.
    ///
    /// # Errors
    /// As [`connect_shared_sid`].
    pub fn connect_account_sid(
        path: &Path,
        owner_sid: &str,
    ) -> Result<Box<dyn Transport>, TransportError> {
        connect_owned(path, owner_sid)
    }
}

/// Not available on this system (no shared socket is built here).
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const UNAVAILABLE: &str = "sharing sessions with other accounts on this system";

/// The shared socket (not built on this system).
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[derive(Debug)]
pub struct SharedSocket(());

/// Stops [`SharedSocket::accept`] (not built on this system).
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[derive(Clone, Debug)]
pub struct ShareStopper(());

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl ShareStopper {
    /// Does nothing here.
    pub fn stop(&self) {}
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl SharedSocket {
    /// Always fails on this system.
    pub fn create(_base: &Path, _uid: u32) -> Result<Self, ShareError> {
        Err(ShareError(format!("{UNAVAILABLE} is not available")))
    }

    /// Never reached.
    #[must_use]
    pub fn path(&self) -> &Path {
        Path::new("")
    }

    /// Never reached.
    #[must_use]
    pub fn stopper(&self) -> ShareStopper {
        ShareStopper(())
    }
}

/// Not available on this system.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn connect_account(
    _path: &Path,
    _owner_uid: u32,
) -> Result<Box<dyn crate::Transport>, crate::TransportError> {
    Err(crate::TransportError::Unsupported(UNAVAILABLE))
}

/// Not available on this system.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn connect_shared(
    _base: &Path,
    _owner_uid: u32,
) -> Result<Box<dyn crate::Transport>, crate::TransportError> {
    Err(crate::TransportError::Unsupported(UNAVAILABLE))
}

#[cfg(test)]
mod pipe_name_tests {
    /// Broken, this shows the shared pipe's name taken from anything but
    /// the owner's SID, or the private pipe's name.
    #[test]
    fn the_shared_pipe_is_named_by_the_owners_sid_alone() {
        let sid = "S-1-5-21-1-2-3-1001";
        assert_eq!(
            super::share_pipe_for(sid).to_string_lossy(),
            format!(r"\\.\pipe\{}-share-{sid}", crabitty_brand::DIR_NAME)
        );
        assert_ne!(super::share_pipe_for(sid), crate::pipe_name(sid, false));
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::fs;
    use std::io::Read as _;
    use std::os::unix::fs::{
        DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, PermissionsExt as _,
    };
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::{PeerInfo, TransportError};

    fn me() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    /// A private base folder of this test (0700, short enough for a socket
    /// path), removed when dropped. Never the real `/tmp` itself.
    struct Base(PathBuf);

    impl Base {
        fn new() -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "sst-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&p).unwrap();
            Self(p)
        }

        fn dir(&self) -> PathBuf {
            dir_for(&self.0, me())
        }
    }

    impl Drop for Base {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn reason(r: Result<SharedSocket, ShareError>) -> String {
        match r {
            Ok(_) => panic!("made"),
            Err(e) => e.0,
        }
    }

    /// A failing step's error reads as plain words, without the system's
    /// error number.
    #[test]
    fn a_reason_ends_in_plain_words() {
        use std::io::{Error, ErrorKind};
        let why = super::unix::why;
        for (kind, said) in [
            (
                ErrorKind::PermissionDenied,
                "you are not allowed to change it",
            ),
            (ErrorKind::NotFound, "a folder on its path does not exist"),
            (
                ErrorKind::ReadOnlyFilesystem,
                "it is on a read-only file system",
            ),
            (ErrorKind::StorageFull, "the disk is full"),
            (ErrorKind::AddrInUse, "another program is listening there"),
        ] {
            assert_eq!(why(&Error::from(kind)), said);
        }
        assert_eq!(
            why(&Error::from_raw_os_error(
                rustix::io::Errno::NAMETOOLONG.raw_os_error()
            )),
            "file name too long"
        );
        assert_eq!(why(&Error::other("Odd")), "odd");
    }

    #[test]
    fn the_path_comes_from_the_owners_uid_alone() {
        // The system's `/tmp`; on macOS the folder its `/tmp` link names,
        // since the base must be no link.
        let default = if cfg!(target_os = "macos") {
            Path::new("/private/tmp")
        } else {
            Path::new("/tmp")
        };
        assert_eq!(DEFAULT_BASE, default.to_str().unwrap());
        let none = |_: &str| None;
        assert_eq!(base_from(&none), default);
        let set = |k: &str| (k == base_env_var()).then(|| OsString::from("/x/y"));
        assert_eq!(base_from(&set), Path::new("/x/y"));
        // Relative or empty: the default.
        let rel = |k: &str| (k == base_env_var()).then(|| OsString::from("rel"));
        assert_eq!(base_from(&rel), default);
        let empty = |k: &str| (k == base_env_var()).then(OsString::new);
        assert_eq!(base_from(&empty), default);
        // The default base passes the base check: a sticky folder of
        // root's, never a link.
        let m = fs::symlink_metadata(default).expect("the system's temporary folder");
        assert!(m.file_type().is_dir(), "{default:?} is no link");
        assert_eq!(
            socket_for(Path::new("/tmp"), 1000),
            PathBuf::from(format!("/tmp/{}-share-1000/s", crabitty_brand::DIR_NAME))
        );
        assert!(base_env_var().ends_with("_SHARE_BASE"));
    }

    #[test]
    fn it_is_made_with_its_modes_and_removed_again() {
        let b = Base::new();
        let s = SharedSocket::create(&b.0, me()).unwrap();
        let dir = fs::symlink_metadata(b.dir()).unwrap();
        assert!(dir.is_dir());
        assert_eq!(dir.mode() & 0o7777, 0o711);
        let sock = fs::symlink_metadata(s.path()).unwrap();
        assert!(sock.file_type().is_socket());
        assert_eq!(sock.mode() & 0o777, 0o666);
        assert_eq!(s.path(), socket_for(&b.0, me()));
        // A connection: the peer is this process, as the kernel says.
        let c = UnixStream::connect(s.path()).unwrap();
        let (_, cred) = s.accept().unwrap().unwrap();
        assert_eq!(cred.unwrap().uid, me());
        drop(c);
        // Stopped: `accept` ends.
        let stop = s.stopper();
        let t = std::thread::spawn(move || {
            let r = s.accept().unwrap().is_none();
            drop(s);
            r
        });
        stop.stop();
        assert!(t.join().unwrap());
        // Gone, socket and folder.
        assert!(fs::symlink_metadata(b.dir()).is_err());
    }

    #[test]
    fn it_stops_when_its_name_was_removed_by_another() {
        use std::sync::mpsc;
        use std::time::Duration;
        // Blocked in `accept` when the stop comes, and stopped before the
        // call: both end, with the socket's name gone either way.
        for wait in [Duration::from_millis(200), Duration::ZERO] {
            let b = Base::new();
            let s = SharedSocket::create(&b.0, me()).unwrap();
            let stop = s.stopper();
            fs::remove_file(s.path()).unwrap();
            let (tx, rx) = mpsc::channel();
            let t = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200).saturating_sub(wait));
                let first = matches!(s.accept(), Ok(None));
                let again = matches!(s.accept(), Ok(None));
                let _ = tx.send(first && again);
            });
            std::thread::sleep(wait);
            stop.stop();
            assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true));
            t.join().unwrap();
            // The folder goes with the socket's owner, though not the
            // name, which was not there any more.
            assert!(fs::symlink_metadata(b.dir()).is_err());
            // No connection reaches a stopped socket.
            assert!(UnixStream::connect(socket_for(&b.0, me())).is_err());
        }
    }

    #[test]
    fn a_base_that_is_not_sticky_or_private_is_refused() {
        let b = Base::new();
        fs::set_permissions(&b.0, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            reason(SharedSocket::create(&b.0, me()))
                .ends_with("is not a folder owned by root with the sticky bit set, as /tmp is")
        );
        assert!(fs::symlink_metadata(b.dir()).is_err(), "nothing made");
        // A link in place of the base.
        let b2 = Base::new();
        let link = b2.0.join("base");
        std::os::unix::fs::symlink(&b2.0, &link).unwrap();
        assert!(
            reason(SharedSocket::create(&link, me()))
                .ends_with("is not a folder owned by root with the sticky bit set, as /tmp is")
        );
        // Missing.
        assert!(
            reason(SharedSocket::create(&b2.0.join("none"), me()))
                .ends_with("is not a folder owned by root with the sticky bit set, as /tmp is")
        );
    }

    #[test]
    fn what_another_put_at_the_folders_name_is_refused_and_left_alone() {
        // A link to a folder of ours.
        let b = Base::new();
        let target = b.0.join("elsewhere");
        fs::DirBuilder::new().mode(0o700).create(&target).unwrap();
        std::os::unix::fs::symlink(&target, b.dir()).unwrap();
        assert!(
            reason(SharedSocket::create(&b.0, me()))
                .ends_with("exists and is not a private folder of yours")
        );
        assert!(
            fs::symlink_metadata(b.dir())
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::read_dir(&target).unwrap().next().is_none(),
            "nothing made there"
        );
        // A file.
        let b = Base::new();
        fs::write(b.dir(), b"x").unwrap();
        assert!(
            reason(SharedSocket::create(&b.0, me()))
                .ends_with("exists and is not a private folder of yours")
        );
        assert_eq!(fs::read(b.dir()).unwrap(), b"x");
        // A folder that others may write to.
        let b = Base::new();
        fs::DirBuilder::new().mode(0o700).create(b.dir()).unwrap();
        fs::set_permissions(b.dir(), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            reason(SharedSocket::create(&b.0, me()))
                .ends_with("exists and is not a private folder of yours")
        );
        assert_eq!(fs::symlink_metadata(b.dir()).unwrap().mode() & 0o777, 0o777);
        // A folder of another account: the test cannot own one, so it asks
        // for the folder of another uid, which this process's folder then
        // is not.
        let b = Base::new();
        let other = me().wrapping_add(1);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(dir_for(&b.0, other))
            .unwrap();
        assert!(
            reason(SharedSocket::create(&b.0, other))
                .ends_with("exists and is not a private folder of yours")
        );
    }

    #[test]
    fn what_is_at_the_sockets_name_decides_what_happens() {
        // A file of ours named `s`: left alone.
        let b = Base::new();
        fs::DirBuilder::new().mode(0o700).create(b.dir()).unwrap();
        fs::write(b.dir().join(SOCKET_NAME), b"keep").unwrap();
        assert!(
            reason(SharedSocket::create(&b.0, me()))
                .ends_with("exists and is not a socket of yours")
        );
        assert_eq!(fs::read(b.dir().join(SOCKET_NAME)).unwrap(), b"keep");
        // A link in place of the socket: left alone.
        let b = Base::new();
        fs::DirBuilder::new().mode(0o700).create(b.dir()).unwrap();
        let elsewhere = b.0.join("real");
        drop(UnixListener::bind(&elsewhere).unwrap());
        std::os::unix::fs::symlink(&elsewhere, b.dir().join(SOCKET_NAME)).unwrap();
        assert!(
            reason(SharedSocket::create(&b.0, me()))
                .ends_with("exists and is not a socket of yours")
        );
        assert!(
            fs::symlink_metadata(b.dir().join(SOCKET_NAME))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // A stale socket of ours after a crash: replaced; the folder kept.
        let b = Base::new();
        fs::DirBuilder::new().mode(0o711).create(b.dir()).unwrap();
        fs::set_permissions(b.dir(), fs::Permissions::from_mode(0o711)).unwrap();
        drop(UnixListener::bind(b.dir().join(SOCKET_NAME)).unwrap());
        let s = SharedSocket::create(&b.0, me()).unwrap();
        let c = UnixStream::connect(s.path()).unwrap();
        assert!(s.accept().unwrap().is_some());
        drop(c);
    }

    #[test]
    fn a_folder_held_by_another_process_is_refused() {
        let b = Base::new();
        fs::DirBuilder::new().mode(0o700).create(b.dir()).unwrap();
        let held = fs::File::open(b.dir()).unwrap();
        rustix::fs::flock(&held, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
        assert!(reason(SharedSocket::create(&b.0, me())).ends_with("is locked by another process"));
        drop(held);
        // And two sockets of one owner cannot be made at once.
        let first = SharedSocket::create(&b.0, me()).unwrap();
        assert!(reason(SharedSocket::create(&b.0, me())).ends_with("is locked by another process"));
        drop(first);
        assert!(fs::symlink_metadata(b.dir()).is_err());
    }

    #[test]
    fn the_other_account_checks_the_folder_and_never_starts_anything() {
        let b = Base::new();
        // Nothing there.
        assert!(matches!(
            connect_shared(&b.0, me()),
            Err(TransportError::NotRunning)
        ));
        // A folder that is not the owner's, or that others may write to.
        fs::DirBuilder::new().mode(0o700).create(b.dir()).unwrap();
        assert!(matches!(
            connect_shared(&b.0, me().wrapping_add(1)),
            Err(TransportError::NotRunning)
        ));
        fs::set_permissions(b.dir(), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(
            connect_shared(&b.0, me()),
            Err(TransportError::Unsafe(_))
        ));
        fs::remove_dir(b.dir()).unwrap();
        // A link in place of the folder.
        let target = b.0.join("t");
        fs::DirBuilder::new().mode(0o700).create(&target).unwrap();
        std::os::unix::fs::symlink(&target, b.dir()).unwrap();
        assert!(matches!(
            connect_shared(&b.0, me()),
            Err(TransportError::Unsafe(_))
        ));
        fs::remove_file(b.dir()).unwrap();
        // The owner's folder, no socket: nothing runs.
        fs::DirBuilder::new().mode(0o711).create(b.dir()).unwrap();
        assert!(matches!(
            connect_shared(&b.0, me()),
            Err(TransportError::NotRunning)
        ));
        fs::remove_dir(b.dir()).unwrap();
        // The owner's socket: connected, and the server is the owner.
        let s = SharedSocket::create(&b.0, me()).unwrap();
        let mut t = connect_shared(&b.0, me()).unwrap();
        assert_eq!(t.peer().uid, Some(me()));
        assert_eq!(t.peer().kind, crate::PeerKind::Shared);
        let (mut srv, _) = s.accept().unwrap().unwrap();
        std::io::Write::write_all(&mut srv, b"hi").unwrap();
        let mut got = [0u8; 2];
        t.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"hi");
    }

    #[test]
    fn a_server_of_another_uid_is_refused_before_anything_is_sent() {
        let b = Base::new();
        let s = SharedSocket::create(&b.0, me()).unwrap();
        let other = me().wrapping_add(1);
        let r = connect_shared_with(&b.0, me(), &|_| {
            Ok(PeerCred {
                uid: other,
                pid: None,
            })
        });
        assert!(
            matches!(r, Err(TransportError::Peer(ref m)) if m.contains(&other.to_string())),
            "{:?}",
            r.err()
        );
        // The connection was made and dropped: the server reads nothing.
        let (mut srv, _) = s.accept().unwrap().unwrap();
        let mut got = Vec::new();
        srv.read_to_end(&mut got).unwrap();
        assert!(got.is_empty());
    }

    /// An account's private folder for the tests of `connect_account`
    /// (0700) with a listening socket in it, under a private base.
    fn account_socket(b: &Base) -> (PathBuf, UnixListener) {
        let dir = b.0.join("acct");
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path = dir.join("sessiond.sock");
        let l = UnixListener::bind(&path).unwrap();
        (path, l)
    }

    fn me_as_server(_: &UnixStream) -> std::io::Result<PeerCred> {
        Ok(PeerCred {
            uid: me(),
            pid: None,
        })
    }

    #[test]
    fn root_reaches_an_accounts_socket_only_when_folder_socket_and_server_are_the_accounts() {
        let b = Base::new();
        let (path, l) = account_socket(&b);
        // The account's own: connected; the server reads what is sent.
        let mut t = connect_account_with(&path, me(), &me_as_server).unwrap();
        assert_eq!(t.peer().uid, Some(me()));
        let (mut srv, _) = l.accept().unwrap();
        std::io::Write::write_all(&mut t, b"hi").unwrap();
        let mut got = [0u8; 2];
        srv.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"hi");
        // The real credentials: this process is the account.
        assert!(connect_account(&path, me()).is_ok());
        drop(l.accept().unwrap());
        // Another account's uid: neither the folder nor the socket is its.
        let other = me().wrapping_add(1);
        assert!(matches!(
            connect_account_with(&path, other, &me_as_server),
            Err(TransportError::Unsafe(ref p)) if p == path.parent().unwrap()
        ));
        // Not a path at all, or a relative one.
        assert!(matches!(
            connect_account_with(Path::new("sessiond.sock"), me(), &me_as_server),
            Err(TransportError::Unsafe(_))
        ));
    }

    #[test]
    fn a_folder_that_is_not_private_or_a_link_is_refused_before_any_connect() {
        let b = Base::new();
        let (path, l) = account_socket(&b);
        let dir = path.parent().unwrap().to_path_buf();
        // Group or other bits on the folder.
        for mode in [0o710, 0o701, 0o750, 0o777] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            assert!(
                matches!(
                    connect_account_with(&path, me(), &me_as_server),
                    Err(TransportError::Unsafe(ref p)) if *p == dir
                ),
                "{mode:o}"
            );
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        // A link in place of the folder, to the real one.
        let link = b.0.join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(matches!(
            connect_account_with(&link.join("sessiond.sock"), me(), &me_as_server),
            Err(TransportError::Unsafe(ref p)) if *p == link
        ));
        // A missing folder, a missing socket: nothing runs.
        assert!(matches!(
            connect_account_with(&b.0.join("none/sessiond.sock"), me(), &me_as_server),
            Err(TransportError::NotRunning)
        ));
        assert!(matches!(
            connect_account_with(&dir.join("other.sock"), me(), &me_as_server),
            Err(TransportError::NotRunning)
        ));
        // Nothing reached the listener in all of this.
        l.set_nonblocking(true).unwrap();
        assert!(l.accept().is_err());
    }

    #[test]
    fn what_is_not_a_socket_of_the_account_is_refused() {
        let b = Base::new();
        let (path, l) = account_socket(&b);
        let dir = path.parent().unwrap().to_path_buf();
        // A regular file.
        let file = dir.join("file.sock");
        fs::write(&file, b"x").unwrap();
        assert!(matches!(
            connect_account_with(&file, me(), &me_as_server),
            Err(TransportError::Unsafe(ref p)) if *p == file
        ));
        // A link to the real socket.
        let link = dir.join("link.sock");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(matches!(
            connect_account_with(&link, me(), &me_as_server),
            Err(TransportError::Unsafe(ref p)) if *p == link
        ));
        // A socket nobody listens on any more.
        let stale = dir.join("stale.sock");
        drop(UnixListener::bind(&stale).unwrap());
        assert!(matches!(
            connect_account_with(&stale, me(), &me_as_server),
            Err(TransportError::NotRunning)
        ));
        l.set_nonblocking(true).unwrap();
        assert!(l.accept().is_err());
    }

    /// A server of another uid behind the account's own folder and socket
    /// (a swap between the checks and the connect looks like this): refused
    /// before a byte is written.
    #[test]
    fn a_server_of_another_uid_at_an_accounts_socket_is_refused_before_anything_is_sent() {
        let b = Base::new();
        let (path, l) = account_socket(&b);
        let other = me().wrapping_add(1);
        let r = connect_account_with(&path, me(), &|_| {
            Ok(PeerCred {
                uid: other,
                pid: None,
            })
        });
        assert!(
            matches!(r, Err(TransportError::Peer(ref m)) if m.contains(&other.to_string())),
            "{:?}",
            r.err()
        );
        let (mut srv, _) = l.accept().unwrap();
        let mut got = Vec::new();
        srv.read_to_end(&mut got).unwrap();
        assert!(got.is_empty());
        // Root's own service at an account's path is another uid too.
        let r = connect_account_with(&path, me(), &|_| Ok(PeerCred { uid: 0, pid: None }));
        if me() != 0 {
            assert!(matches!(r, Err(TransportError::Peer(_))));
        }
    }

    #[test]
    fn a_guest_transport_is_never_an_admin() {
        let (a, _b) = UnixStream::pair().unwrap();
        let t = guest_transport(
            a,
            PeerInfo {
                kind: crate::PeerKind::Local,
                admin: true,
                pid: None,
                uid: Some(1001),
                bridge_addr: None,
                device: None,
                role_ceiling: crate::Role::ReadWrite,
                scope: crate::Scope::All,
                account: Some("dana".into()),
                account_id: Some(crate::AccountId::Uid(1001)),
                integrity: None,
            },
        );
        assert_eq!(t.peer().kind, crate::PeerKind::Shared);
        assert!(!t.peer().admin);
        assert_eq!(t.peer().uid, Some(1001));
    }
}
