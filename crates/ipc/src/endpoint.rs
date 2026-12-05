//! The per-user endpoint code of this crate, exposed for the session
//! daemon's transport (`docs/specs/remote-sessions.md` 4.1, 7.1 and 20;
//! WP-TRANSPORT).
//!
//! The session daemon's endpoint follows the same rules as the
//! single-instance endpoint (daily-driver spec 10.2), so it reuses this
//! crate's platform code instead of a second copy:
//!
//! - **Linux and macOS:** the runtime and endpoint directory checks, the
//!   listener (directory created 0700 and checked with `lstat`, an
//!   exclusive `flock` on the lock file beside the socket, a stale socket
//!   removed only by the lock holder after a refused connect, the peer's
//!   credentials on every accepted connection) and the client connect
//!   (directory check, non-blocking connect, the server's credentials).
//!   The credentials come from `crabitty_pty::peer_cred` (`SO_PEERCRED` on
//!   Linux, `getpeereid` and `LOCAL_PEERPID` on macOS). macOS is written
//!   and type-checked, not yet run on a Mac. The session transport gets plain
//!   [`std::os::unix::net::UnixStream`]s without deadlines: its connections
//!   are long-lived and the attach protocol has its own keepalive.
//! - **Windows:** the named pipe (first instance with
//!   `FILE_FLAG_FIRST_PIPE_INSTANCE`, `PIPE_REJECT_REMOTE_CLIENTS`, a
//!   protected DACL for the user's SID) and the peer identity and
//!   integrity checks on both sides. The single-instance connection is
//!   request and response with a deadline on every operation, so this
//!   module adds a long-lived connection ([`PipeConn`]) with a reader and a
//!   separate writer, each with its own event and `OVERLAPPED` (two
//!   handles of one pipe instance). Type-checked only on this project's
//!   machines; run by Windows CI and the owner's checklist.
//!
//! Nothing here listens on a network.

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use unix::*;
#[cfg(windows)]
pub use windows::*;

/// The access lists of the session daemon's pipes on Windows, as text:
/// compiled and tested on every system.
pub use crate::sys::win_account::{
    ADMINISTRATORS_SID, GUEST_ACCESS, INTEGRITY_HIGH, INTEGRITY_LOW, INTEGRITY_MEDIUM,
    INTEGRITY_SYSTEM, SYSTEM_SID, private_pipe_sddl, share_pipe_sddl, sid_text_ok,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use std::io;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::Instant;

    use crate::{IpcError, sys};

    /// Reads an accepted peer's uid and pid (`crabitty_pty::peer_cred` in
    /// the product; a test stands in a peer of another uid).
    pub type PeerCred<'a> = dyn Fn(&UnixStream) -> io::Result<(u32, Option<u32>)> + 'a;

    /// This process's effective user id (our uid: see the Unix module).
    #[must_use]
    pub fn current_uid() -> u32 {
        sys::uid()
    }

    /// The directory that holds the endpoint directory (for example
    /// `$XDG_RUNTIME_DIR`): it must exist, be ours and have no group or
    /// other write permission. Anything else is [`IpcError::Unsupported`]
    /// (a shared directory such as `/tmp` is refused).
    pub fn check_runtime_dir(dir: &Path) -> Result<(), IpcError> {
        sys::check_runtime_dir(dir, sys::uid())
    }

    /// The endpoint directory, checked with `lstat`: a real directory (not
    /// a symbolic link) owned by us with no group or other permission bits.
    /// Missing: [`IpcError::NoInstance`]; anything else wrong:
    /// [`IpcError::Untrusted`] naming the problem.
    pub fn check_endpoint_dir(dir: &Path) -> Result<(), IpcError> {
        sys::check_endpoint_dir(dir, sys::uid())
    }

    /// Whether a socket at `path` fits this system's socket address: on
    /// macOS a longer path is [`IpcError::Io`] with a sentence that names
    /// the folder (never shortened); Linux answers `Ok` and keeps its own
    /// handling (the bind or connect fails). [`SocketListener::bind`] and
    /// [`connect`] check it themselves; a caller checks it first to say so
    /// before anything else is tried.
    pub fn check_path_fits(path: &Path) -> Result<(), IpcError> {
        sys::check_path_fits(path)
    }

    /// Whether a peer of `peer_uid` may talk to a process of `our_uid`.
    #[must_use]
    pub fn peer_allowed(peer_uid: u32, our_uid: u32) -> bool {
        sys::peer_allowed(peer_uid, our_uid)
    }

    /// The session listener's rule, and no other endpoint's: a peer that
    /// runs as `our_uid`, or as root (uid 0).
    #[must_use]
    pub fn peer_or_root(peer_uid: u32, our_uid: u32) -> bool {
        sys::peer_or_root(peer_uid, our_uid)
    }

    /// A bound per-user Unix socket. Dropping it removes the socket (only
    /// if the file is still the one it bound) and then releases the lock.
    #[derive(Debug)]
    pub struct SocketListener {
        sys: sys::SysListener,
    }

    /// Stops a [`SocketListener::accept`] from another thread.
    #[derive(Debug)]
    pub struct SocketStopper(sys::SysStopper);

    impl SocketStopper {
        /// Makes the listener's `accept` return `Ok(None)`.
        pub fn stop(&self) {
            self.0.stop();
        }
    }

    impl SocketListener {
        /// Binds `path`: checks the runtime directory (the endpoint
        /// directory's parent, [`check_runtime_dir`]), creates the endpoint
        /// directory 0700 if missing and checks it
        /// ([`check_endpoint_dir`]), takes an exclusive non-blocking `flock`
        /// on `path` with the extension `lock` (opened without following a
        /// symbolic link, checked to be our regular file; held:
        /// [`IpcError::InstanceRunning`]), removes a socket left at `path`
        /// only after a connect to it was refused, and binds.
        pub fn bind(path: &Path) -> Result<Self, IpcError> {
            Ok(Self {
                sys: sys::SysListener::bind(path)?,
            })
        }

        /// The next connection whose peer's uid is ours, with the peer's
        /// process id. Peers of another uid are closed before a
        /// byte is read and skipped. `Ok(None)` once stopped.
        pub fn accept(&mut self) -> io::Result<Option<(UnixStream, Option<u32>)>> {
            Ok(self.sys.accept()?.map(|(c, pid)| (c.stream, pid)))
        }

        /// The next connection whose peer's uid `rule(peer_uid, our_uid)`
        /// admits, with the peer's process id and uid. Peers the
        /// rule refuses, and peers whose credentials cannot be read, are
        /// closed before a byte is read and skipped. `Ok(None)` once
        /// stopped. [`SocketListener::accept`] is this with
        /// [`peer_allowed`]; only the session listener passes another rule
        /// ([`peer_or_root`]).
        pub fn accept_by(
            &mut self,
            rule: &dyn Fn(u32, u32) -> bool,
        ) -> io::Result<Option<(UnixStream, Option<u32>, u32)>> {
            self.accept_by_with(rule, &sys::peer_cred)
        }

        /// [`SocketListener::accept_by`] with the peer's uid and pid read by
        /// `cred` instead of the system: the seam through which a test of
        /// one account stands in a peer of another uid.
        #[doc(hidden)]
        pub fn accept_by_with(
            &mut self,
            rule: &dyn Fn(u32, u32) -> bool,
            cred: &PeerCred<'_>,
        ) -> io::Result<Option<(UnixStream, Option<u32>, u32)>> {
            Ok(self
                .sys
                .accept_by(rule, cred)?
                .map(|(c, pid, uid)| (c.stream, pid, uid)))
        }

        /// A handle that stops `accept`.
        #[must_use]
        pub fn stopper(&self) -> SocketStopper {
            SocketStopper(self.sys.stopper())
        }

        /// The lock file next to the socket (`path` with the extension
        /// `lock`), whose exclusive `flock` this listener holds for as long
        /// as it lives: passed to a process that must prove it was started
        /// by the holder.
        #[must_use]
        pub fn lock_fd(&self) -> std::os::fd::BorrowedFd<'_> {
            self.sys.lock_fd()
        }
    }

    /// Connects to the socket at `path`: checks its directory
    /// ([`check_endpoint_dir`]), connects without blocking (a full backlog
    /// is [`IpcError::Unresponsive`]; no socket or a refused connect is
    /// [`IpcError::NoInstance`]), then requires the server's uid to be
    /// ours ([`IpcError::Untrusted`] otherwise). The stream is
    /// blocking and has no timeouts.
    pub fn connect(path: &Path) -> Result<UnixStream, IpcError> {
        sys::connect(path, Instant::now()).map(|c| c.stream)
    }
}

#[cfg(windows)]
mod windows {
    use std::io::{self, Read, Write};
    use std::os::windows::io::OwnedHandle;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::{IpcError, sys};

    /// A read waits at most this long before it checks whether the
    /// connection was shut down (a timed-out overlapped read is cancelled
    /// and waited for, and a cancelled pipe read transfers nothing).
    const READ_POLL: Duration = Duration::from_millis(250);

    /// Keeps this process's standard input, output and error out of every
    /// process it starts afterwards: a detached background process would
    /// otherwise inherit them (`CreateProcess` with handle inheritance
    /// passes every inheritable handle) and hold the pipe of whoever reads
    /// this process's output open for as long as it runs. A child that is
    /// to get one is given a copy made for it (Rust's `Stdio::inherit`
    /// duplicates the handle as inheritable), so nothing else changes.
    pub fn std_handles_not_inherited() {
        use std::os::windows::io::AsRawHandle as _;
        for h in [
            io::stdin().as_raw_handle(),
            io::stdout().as_raw_handle(),
            io::stderr().as_raw_handle(),
        ] {
            sys::not_inherited(h);
        }
    }

    /// This process's token user SID in string form (`S-1-5-21-…`).
    pub fn user_sid() -> io::Result<String> {
        Ok(sys::our_identity()?.sid)
    }

    pub use crate::sys::win_account::{
        IDENTIFY_WAIT, IDENTIFYING_MAX, PIPES_MAX, PeerToken, list_pipes, lookup_name, lookup_sid,
        our_token, sid_is_user,
    };

    /// One of the session daemon's pipes, its private one or its shared
    /// one: the first instance with `FILE_FLAG_FIRST_PIPE_INSTANCE` (a pipe
    /// of that name that exists already, whoever made it, is
    /// [`IpcError::InstanceRunning`]), every instance with
    /// `PIPE_REJECT_REMOTE_CLIENTS` and the access list given. Each client
    /// is identified before it is returned: one byte is read (it is given
    /// back in front of the stream), then the client is impersonated and
    /// its token read ([`PeerToken`]); a client that sends nothing within
    /// [`IDENTIFY_WAIT`], or whose token cannot be read, is closed. Who may
    /// come in is the caller's decision.
    #[derive(Debug)]
    pub struct SessionPipe {
        sys: sys::win_account::SessionListener,
    }

    /// Changes a [`SessionPipe`]'s access list from another thread.
    #[derive(Clone, Debug)]
    pub struct PipeAccess(sys::win_account::AccessSetter);

    impl PipeAccess {
        /// From now on the pipe admits what `sddl` admits.
        pub fn set(&self, sddl: String) {
            self.0.set(sddl);
        }
    }

    impl SessionPipe {
        /// Binds the pipe `name` with the access list `sddl`.
        pub fn bind(name: &Path, sddl: &str) -> Result<Self, IpcError> {
            Ok(Self {
                sys: sys::win_account::SessionListener::bind(name, sddl)?,
            })
        }

        /// Binds the pipe `name` as a further instance, not the first: the
        /// pipe may still be served by another process of this account (a
        /// session daemon that hands over to its successor).
        pub fn bind_next(name: &Path, sddl: &str) -> Result<Self, IpcError> {
            Ok(Self {
                sys: sys::win_account::SessionListener::bind_next(name, sddl)?,
            })
        }

        /// The next identified client: the connection, who it is, and its
        /// process id (shown, never a decision input). `Ok(None)` once
        /// stopped.
        pub fn accept(&mut self) -> io::Result<Option<(PipeConn, PeerToken, Option<u32>)>> {
            let Some(id) = self.sys.accept()? else {
                return Ok(None);
            };
            let mut conn = id.conn;
            conn.server_side = false;
            let mut c = PipeConn::from_sys(conn, true)?;
            c.first = Some(id.first);
            Ok(Some((c, id.token, id.pid)))
        }

        /// A handle that stops `accept`.
        #[must_use]
        pub fn stopper(&self) -> PipeStopper {
            PipeStopper(self.sys.stopper())
        }

        /// A handle that changes the access list.
        #[must_use]
        pub fn access(&self) -> PipeAccess {
            PipeAccess(self.sys.access_setter())
        }
    }

    /// A bound named pipe: the first instance is created with
    /// `FILE_FLAG_FIRST_PIPE_INSTANCE` (an existing pipe of that name is
    /// [`IpcError::InstanceRunning`]), every instance with
    /// `PIPE_REJECT_REMOTE_CLIENTS` and a protected DACL granting the
    /// user's SID only.
    #[derive(Debug)]
    pub struct PipeListener {
        sys: sys::SysListener,
    }

    /// Stops a [`PipeListener::accept`] from another thread.
    #[derive(Debug)]
    pub struct PipeStopper(sys::SysStopper);

    impl PipeStopper {
        /// Makes the listener's `accept` return `Ok(None)`.
        pub fn stop(&self) {
            self.0.stop();
        }
    }

    impl PipeListener {
        /// Binds the pipe `name` (`\\.\pipe\…`).
        pub fn bind(name: &Path) -> Result<Self, IpcError> {
            Ok(Self {
                sys: sys::SysListener::bind(name)?,
            })
        }

        /// Binds the pipe `name` as a further instance, not the first: the
        /// pipe may already be served by another process of this user (a
        /// session daemon that hands over to its successor).
        pub fn bind_next(name: &Path) -> Result<Self, IpcError> {
            Ok(Self {
                sys: sys::SysListener::bind_next(name)?,
            })
        }

        /// The next client whose token user SID and integrity level equal
        /// ours, with its process id; others are disconnected before a byte
        /// is read. `Ok(None)` once stopped.
        pub fn accept(&mut self) -> io::Result<Option<(PipeConn, Option<u32>)>> {
            let Some((mut conn, pid)) = self.sys.accept()? else {
                return Ok(None);
            };
            // The long-lived connection disconnects when its last half
            // goes, not when this request/response value drops.
            conn.server_side = false;
            Ok(Some((PipeConn::from_sys(conn, true)?, pid)))
        }

        /// A handle that stops `accept`.
        #[must_use]
        pub fn stopper(&self) -> PipeStopper {
            PipeStopper(self.sys.stopper())
        }
    }

    #[derive(Debug)]
    struct Shared {
        /// A handle of the pipe instance kept for `DisconnectNamedPipe`
        /// (shared with the thread that disconnects a server end once its
        /// client has read what was written).
        handle: Arc<OwnedHandle>,
        shut: AtomicBool,
        server_side: bool,
    }

    impl Shared {
        fn shutdown(&self) {
            if !self.shut.swap(true, Ordering::SeqCst) {
                if self.server_side {
                    // Unread data is discarded by a disconnect: the last
                    // frame written (a refusal, an answer, a goodbye) is
                    // left for the client to read first, within a bound.
                    sys::disconnect_when_read(Arc::clone(&self.handle), sys::FLUSH_WAIT);
                } else {
                    // A client cannot end its side but by closing its
                    // last handle, which the reading thread holds: its
                    // read is cancelled, so it sees the shutdown now, not
                    // a READ_POLL later, and the server sees the end as
                    // soon as that thread lets its handle go.
                    sys::cancel_all(&self.handle);
                }
            }
        }
    }

    impl Drop for Shared {
        fn drop(&mut self) {
            // A server end shut down before is disconnected by then.
            if self.server_side && !*self.shut.get_mut() {
                sys::disconnect_when_read(Arc::clone(&self.handle), sys::FLUSH_WAIT);
            }
        }
    }

    /// A long-lived connection on a named pipe: reads here, writes here or
    /// through a [`PipeWriter`] on another thread.
    #[derive(Debug)]
    pub struct PipeConn {
        reader: sys::SysConn,
        writer: PipeWriter,
        shared: Arc<Shared>,
        server_pid: Option<u32>,
        /// A byte read before the connection was handed over (the
        /// identification of a session pipe's client), read first.
        first: Option<u8>,
    }

    /// The writing half of a [`PipeConn`].
    #[derive(Clone, Debug)]
    pub struct PipeWriter {
        conn: Arc<Mutex<sys::SysConn>>,
        shared: Arc<Shared>,
    }

    impl PipeConn {
        fn from_sys(conn: sys::SysConn, server_side: bool) -> io::Result<Self> {
            let writer = sys::SysConn {
                pipe: conn.pipe.try_clone()?,
                event: sys::event()?,
                deadline: None,
                server_pid: conn.server_pid,
                server_side: false,
            };
            let shared = Arc::new(Shared {
                handle: Arc::new(conn.pipe.try_clone()?),
                shut: AtomicBool::new(false),
                server_side,
            });
            Ok(Self {
                server_pid: conn.server_pid,
                reader: conn,
                writer: PipeWriter {
                    conn: Arc::new(Mutex::new(writer)),
                    shared: Arc::clone(&shared),
                },
                shared,
                first: None,
            })
        }

        /// Client side: connects to the pipe `name`, waiting while every
        /// instance is busy until `deadline`, and verifies that the pipe's
        /// server process runs as this user at this integrity level. No
        /// pipe: [`IpcError::NoInstance`]; another user or level:
        /// [`IpcError::Untrusted`].
        pub fn connect(name: &Path, deadline: Instant) -> Result<Self, IpcError> {
            let conn = sys::connect(name, deadline)?;
            Ok(Self::from_sys(conn, false)?)
        }

        /// Client side, for an account that is not the pipe's owner (a
        /// listed guest, an elevated administrator, SYSTEM): connects to
        /// `name` with exactly the rights such a client is given
        /// ([`GUEST_ACCESS`](crate::endpoint::GUEST_ACCESS)) and requires
        /// the pipe's owner to be `owner_sid` before anything is written.
        /// No pipe: [`IpcError::NoInstance`]; no access or another owner:
        /// [`IpcError::Untrusted`].
        pub fn connect_guest(
            name: &Path,
            owner_sid: &str,
            deadline: Instant,
        ) -> Result<Self, IpcError> {
            let conn = sys::win_account::connect_guest(name, owner_sid, deadline)?;
            Ok(Self::from_sys(conn, false)?)
        }

        /// The verified server process id (client side).
        #[must_use]
        pub fn server_pid(&self) -> Option<u32> {
            self.server_pid
        }

        /// Client side: a watch on the end of the verified server process.
        /// Opened while this connection is up, so the server's id still
        /// names the process that answered (an id is given to another
        /// process only after the first one ended and its last handle
        /// closed; from here on the watch holds one).
        ///
        /// # Errors
        /// No verified server id (a server-side connection), or the process
        /// cannot be opened with the right to wait on it.
        pub fn watch_server(&self) -> io::Result<ProcessExit> {
            let pid = self
                .server_pid
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            Ok(ProcessExit(sys::open_exit_watch(pid)?))
        }

        /// A writer for another thread.
        #[must_use]
        pub fn writer(&self) -> PipeWriter {
            self.writer.clone()
        }

        /// Ends the connection: reads return end of file within a quarter
        /// of a second, writes fail; the server side disconnects the
        /// instance once the client has read what was written to it, or
        /// after two seconds, without waiting here. Idempotent.
        pub fn shutdown(&self) {
            self.shared.shutdown();
        }

        /// A handle that ends the connection from another thread (as
        /// [`PipeConn::shutdown`]).
        #[must_use]
        pub fn shutdown_handle(&self) -> PipeShutdown {
            PipeShutdown(Arc::clone(&self.shared))
        }
    }

    /// A watch on one process's end ([`PipeConn::watch_server`]): a handle
    /// of the process with no right but to wait on it.
    #[derive(Debug)]
    pub struct ProcessExit(OwnedHandle);

    impl ProcessExit {
        /// Waits at most `wait` for the process to end; whether it has.
        ///
        /// # Errors
        /// The wait itself failed (the watch then tells nothing).
        pub fn wait(&self, wait: Duration) -> io::Result<bool> {
            sys::wait_exit(&self.0, wait)
        }
    }

    /// Ends a [`PipeConn`] from another thread.
    #[derive(Clone, Debug)]
    pub struct PipeShutdown(Arc<Shared>);

    impl PipeShutdown {
        /// As [`PipeConn::shutdown`].
        pub fn shutdown(&self) {
            self.0.shutdown();
        }
    }

    impl Read for PipeConn {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !buf.is_empty()
                && let Some(b) = self.first.take()
            {
                buf[0] = b;
                return Ok(1);
            }
            loop {
                if self.shared.shut.load(Ordering::SeqCst) {
                    return Ok(0);
                }
                self.reader.set_deadline(Instant::now() + READ_POLL);
                match self.reader.read(buf) {
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
                    Err(_) if self.shared.shut.load(Ordering::SeqCst) => return Ok(0),
                    other => return other,
                }
            }
        }
    }

    impl Write for PipeConn {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.writer.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Write for PipeWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.shared.shut.load(Ordering::SeqCst) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let mut conn = self
                .conn
                .lock()
                .map_err(|_| io::Error::other("pipe writer poisoned"))?;
            conn.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use std::io::{Read as _, Write as _};
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        use super::{PipeConn, PipeListener};
        use crate::sys;

        fn pipe_name() -> PathBuf {
            static N: AtomicUsize = AtomicUsize::new(0);
            PathBuf::from(format!(
                r"\\.\pipe\ipc-end-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ))
        }

        /// A connected pair on a fresh pipe: the server's end, the client's.
        fn pair() -> (PipeConn, PipeConn) {
            let name = pipe_name();
            let mut listener = PipeListener::bind(&name).unwrap();
            let at = name.clone();
            let client = std::thread::spawn(move || {
                PipeConn::connect(&at, Instant::now() + Duration::from_secs(10)).unwrap()
            });
            let (server, _pid) = listener.accept().unwrap().unwrap();
            (server, client.join().unwrap())
        }

        /// Everything the client reads until the end of the connection.
        fn read_to_end(client: &mut PipeConn) -> Vec<u8> {
            let mut got = Vec::new();
            let mut buf = [0u8; 256];
            loop {
                match client.read(&mut buf) {
                    Ok(0) | Err(_) => return got,
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                }
            }
        }

        /// Broken, the work's answer is not waited for, or a work that
        /// never ends holds the caller beyond the bound.
        #[test]
        fn a_bounded_wait_tells_finished_work_from_work_that_goes_on() {
            assert!(sys::finished_within(|| {}, Duration::from_secs(10)));
            let t = Instant::now();
            let (stop, wait) = std::sync::mpsc::channel::<()>();
            assert!(!sys::finished_within(
                move || {
                    let _ = wait.recv();
                },
                Duration::from_millis(200)
            ));
            assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
            let _ = stop.send(());
        }

        /// Windows (CI). Broken (a server end that disconnects at once
        /// when it goes, "DisconnectNamedPipe" discarding unread data),
        /// the client reads the end of the connection instead of the
        /// server's last frame (a refusal, an answer, a goodbye), whether
        /// the end was dropped or shut down; or dropping the end waits for
        /// the client.
        #[test]
        fn a_server_end_that_goes_leaves_its_last_frame_for_the_client() {
            let (mut server, mut client) = pair();
            server.write_all(b"goodbye after a drop").unwrap();
            let t = Instant::now();
            drop(server);
            assert!(
                t.elapsed() < Duration::from_millis(500),
                "{:?}",
                t.elapsed()
            );
            // The client reads only once the end has certainly gone.
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(read_to_end(&mut client), b"goodbye after a drop");

            let (mut server, mut client) = pair();
            server.write_all(b"goodbye after a shutdown").unwrap();
            server.shutdown();
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(read_to_end(&mut client), b"goodbye after a shutdown");
            drop(server);
        }

        /// Windows (CI). Broken, a client that never reads keeps the
        /// server's end connected for good (the flush has no bound), and
        /// its frame is still there long after the bound.
        #[test]
        fn a_client_that_does_not_read_is_disconnected_after_the_bound() {
            let (mut server, mut client) = pair();
            server.write_all(b"never read").unwrap();
            drop(server);
            std::thread::sleep(sys::FLUSH_WAIT + Duration::from_secs(2));
            let got = read_to_end(&mut client);
            assert!(got.is_empty(), "read {} bytes after the bound", got.len());
        }
    }
}
