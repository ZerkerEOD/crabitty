//! Windows: the pipes of a live upgrade and of a window's hand-over.
//!
//! The running ("old") daemon serves `<endpoint>.upgrade`
//! ([`upgrade_pipe`]); `sessiond --upgrade` connects to it to ask, and the
//! new daemon that request started connects to it to take over. The daemon
//! serves `<endpoint>.adopt` the same way for windows that hand themselves
//! over ([`adopt_pipe`]). Panes never travel as handles on these pipes:
//! they move by claims on their pane hosts.
//!
//! Both ends check the other before a byte is read
//! (`crabitty_ipc::endpoint`): the server admits a client only when the
//! client process's token has our user SID **and our integrity level**,
//! and the client accepts the pipe only when its server process does. The
//! threat this names: a lower-integrity process of the same account (a
//! sandboxed or low-integrity program the user runs) asking the daemon to
//! hand itself over, or posing as the new daemon to receive every pane's
//! claim. Both pipes have a DACL for the user's SID only and reject remote
//! clients.
//!
//! [`bind_next`] binds the daemon's endpoint as a further instance of a
//! pipe that the old daemon still serves, so that a live upgrade commits
//! without a moment in which the endpoint has no instance (a client then
//! would start a third daemon).
//!
//! Every read and write may be bounded ([`Handoff::set_deadline`]): an
//! operation that runs past its bound ends the connection, as a read
//! timeout ends a hand-over on Unix.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crabitty_ipc::IpcError;
use crabitty_ipc::endpoint as ipc;

use crate::{Endpoint, Listener, TransportError};

/// Keeps this process's standard streams out of every process it starts
/// later (a detached daemon started by a command must not hold the pipe
/// of whoever reads that command's output).
pub use crabitty_ipc::endpoint::std_handles_not_inherited;

/// How often an operation's bound is looked at.
const WATCH_TICK: Duration = Duration::from_millis(25);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn io_err(e: IpcError) -> io::Error {
    match e {
        IpcError::NoInstance => {
            io::Error::new(io::ErrorKind::NotFound, "no daemon serves this pipe")
        }
        IpcError::InstanceRunning => {
            io::Error::new(io::ErrorKind::AddrInUse, "another process serves this pipe")
        }
        IpcError::Unresponsive => {
            io::Error::new(io::ErrorKind::TimedOut, "the pipe accepts no connection")
        }
        IpcError::Untrusted(m) => io::Error::new(io::ErrorKind::PermissionDenied, m),
        IpcError::Io(e) => e,
        other => io::Error::other(other.to_string()),
    }
}

/// The pipe beside the endpoint `e` named with the suffix `what`
/// (`<endpoint>.<what>`).
#[must_use]
pub fn beside(e: &Endpoint, what: &str) -> PathBuf {
    let mut s = e.path.as_os_str().to_owned();
    s.push(".");
    s.push(what);
    PathBuf::from(s)
}

/// The upgrade pipe of the endpoint `e` (`<endpoint>.upgrade`).
#[must_use]
pub fn upgrade_pipe(e: &Endpoint) -> PathBuf {
    beside(e, "upgrade")
}

/// The window hand-over pipe of the endpoint `e` (`<endpoint>.adopt`).
#[must_use]
pub fn adopt_pipe(e: &Endpoint) -> PathBuf {
    beside(e, "adopt")
}

/// A served pipe (module comment). Dropping it removes its instances.
#[derive(Debug)]
pub struct HandoffListener {
    inner: ipc::PipeListener,
    stopper: Arc<ipc::PipeStopper>,
}

/// Stops a [`HandoffListener::accept`] from another thread, for good.
#[derive(Clone, Debug)]
pub struct HandoffStopper(Arc<ipc::PipeStopper>);

impl HandoffStopper {
    /// Makes `accept` return `Ok(None)`, now and later.
    pub fn stop(&self) {
        self.0.stop();
    }
}

/// How long a daemon waits for its predecessor's pipe to go.
const PREDECESSOR_WAIT: Duration = Duration::from_secs(5);

/// The daemon: serves the upgrade pipe of `e`. A daemon that just took
/// over may find its predecessor still closing that pipe: it tries again
/// for a few seconds.
///
/// # Errors
/// The pipe exists already (`AddrInUse`: another process serves it) or
/// cannot be made.
pub fn listen(e: &Endpoint) -> io::Result<HandoffListener> {
    listen_at_within(&upgrade_pipe(e), PREDECESSOR_WAIT)
}

/// [`listen_at`], trying again for up to `wait` while the pipe exists (a
/// daemon that handed over and is closing its own).
///
/// # Errors
/// As [`listen`].
pub fn listen_at_within(path: &Path, wait: Duration) -> io::Result<HandoffListener> {
    let until = Instant::now() + wait;
    loop {
        match listen_at(path) {
            Err(e) if e.kind() == io::ErrorKind::AddrInUse && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(20));
            }
            r => return r,
        }
    }
}

/// Serves the pipe `path` (its first instance).
///
/// # Errors
/// As [`listen`].
pub fn listen_at(path: &Path) -> io::Result<HandoffListener> {
    let inner = ipc::PipeListener::bind(path).map_err(io_err)?;
    let stopper = Arc::new(inner.stopper());
    Ok(HandoffListener { inner, stopper })
}

impl HandoffListener {
    /// The next client of our account and integrity level (others are
    /// disconnected before a byte is read). `Ok(None)` once stopped.
    ///
    /// # Errors
    /// The pipe failed.
    pub fn accept(&mut self) -> io::Result<Option<Handoff>> {
        Ok(self
            .inner
            .accept()?
            .map(|(conn, pid)| Handoff::new(conn, pid)))
    }

    /// A handle that stops `accept`.
    #[must_use]
    pub fn stopper(&self) -> HandoffStopper {
        HandoffStopper(Arc::clone(&self.stopper))
    }
}

/// The new daemon, or `sessiond --upgrade`: connects to the upgrade pipe
/// of `e`, waiting at most `wait` while every instance is busy.
///
/// # Errors
/// No daemon serves it (`NotFound`), its server is not of our account and
/// integrity level (`PermissionDenied`), or it stays busy (`TimedOut`).
pub fn connect(e: &Endpoint, wait: Duration) -> io::Result<Handoff> {
    connect_at(&upgrade_pipe(e), wait)
}

/// Connects to the pipe `path` (as [`connect`]).
///
/// # Errors
/// As [`connect`].
pub fn connect_at(path: &Path, wait: Duration) -> io::Result<Handoff> {
    let conn = ipc::PipeConn::connect(path, Instant::now() + wait).map_err(io_err)?;
    let pid = conn.server_pid();
    Ok(Handoff::new(conn, pid))
}

/// Binds the daemon's endpoint `e` as a further instance of a pipe that
/// another process of ours may still serve: the take-over of a live
/// upgrade, after the old daemon committed (module comment). Clients reach
/// whichever instance is free; the old daemon refuses them until it closes
/// its own.
///
/// # Errors
/// The instance cannot be made.
pub fn bind_next(e: &Endpoint) -> Result<Listener, TransportError> {
    let sys = super::SysListener::bind_next(&e.path)?;
    let stopper = Arc::new(sys.stopper());
    Ok(Listener { sys, stopper })
}

/// The bound of the operation in progress.
#[derive(Debug, Default)]
struct Watch {
    /// The bound of every operation (`None`: none).
    window: Mutex<Option<Duration>>,
    /// When the operation in progress must be done (`None`: none runs).
    until: Mutex<Option<Instant>>,
    /// An operation ran past its bound: the connection was ended.
    timed_out: AtomicBool,
    /// The connection is gone: the watcher stops.
    closed: AtomicBool,
}

/// One connection on a hand-over pipe, usable from several threads (one
/// reader and one writer at a time each).
#[derive(Debug)]
pub struct Handoff {
    reader: Mutex<ipc::PipeConn>,
    writer: Mutex<ipc::PipeWriter>,
    shut: ipc::PipeShutdown,
    peer_pid: Option<u32>,
    watch: Arc<Watch>,
}

/// Ends a [`Handoff`] from another thread.
#[derive(Clone, Debug)]
pub struct HandoffShutdown(ipc::PipeShutdown);

impl HandoffShutdown {
    /// As [`Handoff::shutdown`].
    pub fn shutdown(&self) {
        self.0.shutdown();
    }
}

impl Handoff {
    fn new(conn: ipc::PipeConn, peer_pid: Option<u32>) -> Self {
        let watch = Arc::new(Watch::default());
        let shut = conn.shutdown_handle();
        {
            let (w, s) = (Arc::clone(&watch), shut.clone());
            // Ends the connection when an operation runs past its bound;
            // stops once the connection is dropped.
            let _ = std::thread::Builder::new()
                .name("handoff-watch".into())
                .spawn(move || {
                    while !w.closed.load(Ordering::Acquire) {
                        let late = lock(&w.until).is_some_and(|t| Instant::now() >= t);
                        if late {
                            w.timed_out.store(true, Ordering::Release);
                            s.shutdown();
                            return;
                        }
                        std::thread::sleep(WATCH_TICK);
                    }
                });
        }
        Self {
            writer: Mutex::new(conn.writer()),
            reader: Mutex::new(conn),
            shut,
            peer_pid,
            watch,
        }
    }

    /// The other end's process id, as the pipe reports it (the server's
    /// for a client, the client's for a server).
    #[must_use]
    pub fn peer_pid(&self) -> Option<u32> {
        self.peer_pid
    }

    /// Bounds every later read and write to `d` each (`None`: no bound).
    pub fn set_deadline(&self, d: Option<Duration>) {
        *lock(&self.watch.window) = d;
    }

    fn timed_out(&self) -> io::Error {
        io::Error::new(io::ErrorKind::TimedOut, "the hand-over pipe timed out")
    }

    /// Arms the bound for one operation: `until`, or the window from now,
    /// whichever comes first.
    fn arm(&self, until: Option<Instant>) {
        let window = (*lock(&self.watch.window)).map(|d| Instant::now() + d);
        let at = match (window, until) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        *lock(&self.watch.until) = at;
    }

    fn disarm(&self) {
        *lock(&self.watch.until) = None;
    }

    /// Reads at least one byte into `buf` (`Ok(0)`: the other end closed),
    /// done by `until` when given and within the bound in any case.
    ///
    /// # Errors
    /// The pipe failed, or the bound passed (`TimedOut`; the connection is
    /// then ended).
    pub fn read_some(&self, buf: &mut [u8], until: Option<Instant>) -> io::Result<usize> {
        if self.watch.timed_out.load(Ordering::Acquire) {
            return Err(self.timed_out());
        }
        if until.is_some_and(|t| Instant::now() >= t) {
            return Err(self.timed_out());
        }
        self.arm(until);
        let r = lock(&self.reader).read(buf);
        self.disarm();
        if self.watch.timed_out.load(Ordering::Acquire) {
            return Err(self.timed_out());
        }
        r
    }

    /// Writes all of `buf` within the bound.
    ///
    /// # Errors
    /// The pipe failed or the bound passed (`TimedOut`).
    pub fn write_all(&self, buf: &[u8]) -> io::Result<()> {
        if self.watch.timed_out.load(Ordering::Acquire) {
            return Err(self.timed_out());
        }
        self.arm(None);
        let r = lock(&self.writer).write_all(buf);
        self.disarm();
        if self.watch.timed_out.load(Ordering::Acquire) {
            return Err(self.timed_out());
        }
        r
    }

    /// Ends the connection: reads return end of file, writes fail.
    pub fn shutdown(&self) {
        self.shut.shutdown();
    }

    /// A handle that ends the connection from another thread.
    #[must_use]
    pub fn shutdown_handle(&self) -> HandoffShutdown {
        HandoffShutdown(self.shut.clone())
    }
}

impl Drop for Handoff {
    fn drop(&mut self) {
        self.watch.closed.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows the upgrade or adopt pipe being named by
    /// replacing part of the endpoint's name (a name with a dot in it would
    /// lose that part) instead of appending to it.
    #[test]
    fn the_pipes_are_named_beside_the_endpoint() {
        let e = Endpoint {
            path: PathBuf::from(r"\\.\pipe\app-sessiond-S-1-5-21-1-2-3-1001"),
        };
        assert_eq!(
            upgrade_pipe(&e),
            PathBuf::from(r"\\.\pipe\app-sessiond-S-1-5-21-1-2-3-1001.upgrade")
        );
        assert_eq!(
            adopt_pipe(&e),
            PathBuf::from(r"\\.\pipe\app-sessiond-S-1-5-21-1-2-3-1001.adopt")
        );
        let dotted = Endpoint {
            path: PathBuf::from(r"\\.\pipe\a.b"),
        };
        assert_eq!(
            upgrade_pipe(&dotted),
            PathBuf::from(r"\\.\pipe\a.b.upgrade")
        );
    }
}
