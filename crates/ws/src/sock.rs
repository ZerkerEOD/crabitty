//! The halves of a TCP socket that a shutdown from another thread ends on
//! every platform: a read blocked in the read half returns end of file, a
//! write blocked in the write half fails (spec 5.2, 8.2; the split stream
//! under `crabitty_session_tls::Duplex`).
//!
//! - **Unix:** `shutdown(Both)` wakes a `recv` and a `send` blocked on
//!   another thread (this crate's tests show both). The halves are the
//!   socket itself; the stop flag only turns the failure the shutdown
//!   causes into end of file for the reader. Socket timeouts the caller
//!   set keep working.
//! - **Windows:** Winsock's `shutdown` affects only later calls, so it
//!   wakes neither, and a blocking call that times out (`SO_RCVTIMEO`,
//!   `SO_SNDTIMEO`) leaves the socket in an indeterminate state that must
//!   not be used further (Microsoft's `setsockopt` documentation), so a
//!   short timeout cannot be the poll either. There the halves put the
//!   socket in non-blocking mode and wait for it with `WSAPoll` (rustix's
//!   `event::poll`) in slices of [`STOP_POLL`], looking at the stop flag
//!   between them. A non-blocking `send` reports exactly what it took, so
//!   a short write is continued from where it stopped and never repeated
//!   (a TLS record above stays whole). A write timeout the caller set
//!   before the split is kept as a bound on a write that makes no
//!   progress (it fails with `TimedOut`, as the socket option would).

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How often a wait on Windows looks at the stop flag.
pub const STOP_POLL: Duration = Duration::from_millis(50);

/// A TCP socket's read half, write half and stop.
#[derive(Debug)]
pub struct TcpHalves {
    /// Reads; end of file once stopped.
    pub reader: TcpReadHalf,
    /// Writes; fails once stopped.
    pub writer: TcpWriteHalf,
    /// Ends both from any thread.
    pub stop: TcpStop,
}

/// Splits `sock` into halves that [`TcpStop::stop`] ends (see the module
/// documentation). The halves own the socket's blocking mode from now on.
///
/// # Errors
/// The socket could not be cloned or (Windows) made non-blocking.
pub fn tcp_halves(sock: TcpStream) -> io::Result<TcpHalves> {
    let stopped = Arc::new(AtomicBool::new(false));
    let r = sock.try_clone()?;
    let w = sock.try_clone()?;
    // The write timeout set before the split bounds a stalled write.
    let stall = sock.write_timeout()?;
    #[cfg(windows)]
    {
        // Each clone is a handle of its own: set the mode on both.
        r.set_nonblocking(true)?;
        w.set_nonblocking(true)?;
    }
    Ok(TcpHalves {
        reader: TcpReadHalf {
            sock: r,
            stopped: Arc::clone(&stopped),
        },
        writer: TcpWriteHalf {
            sock: w,
            stopped: Arc::clone(&stopped),
            stall,
        },
        stop: TcpStop {
            sock: Arc::new(sock),
            stopped,
        },
    })
}

/// Ends both halves of a [`tcp_halves`] split; cloneable, idempotent.
#[derive(Clone, Debug)]
pub struct TcpStop {
    sock: Arc<TcpStream>,
    stopped: Arc<AtomicBool>,
}

impl TcpStop {
    /// A read blocked in the read half returns end of file, a write
    /// blocked in the write half fails, now and later.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.sock.shutdown(Shutdown::Both);
    }

    /// Whether [`TcpStop::stop`] ran.
    #[must_use]
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

/// The read half of [`tcp_halves`].
#[derive(Debug)]
pub struct TcpReadHalf {
    sock: TcpStream,
    stopped: Arc<AtomicBool>,
}

/// The write half of [`tcp_halves`].
#[derive(Debug)]
pub struct TcpWriteHalf {
    sock: TcpStream,
    stopped: Arc<AtomicBool>,
    #[cfg_attr(not(windows), allow(dead_code))]
    stall: Option<Duration>,
}

fn stopped_error() -> io::Error {
    io::Error::new(ErrorKind::BrokenPipe, "the connection was shut down")
}

impl Read for TcpReadHalf {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Ok(0);
            }
            match (&self.sock).read(buf) {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                #[cfg(windows)]
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    wait(&self.sock, rustix::event::PollFlags::IN)?;
                }
                Err(_) if self.stopped.load(Ordering::Acquire) => return Ok(0),
                r => return r,
            }
        }
    }
}

impl Write for TcpWriteHalf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        #[cfg(windows)]
        let started = std::time::Instant::now();
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Err(stopped_error());
            }
            match (&self.sock).write(buf) {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                #[cfg(windows)]
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if self.stall.is_some_and(|s| started.elapsed() >= s) {
                        return Err(io::Error::new(
                            ErrorKind::TimedOut,
                            "the peer took nothing within the write timeout",
                        ));
                    }
                    wait(&self.sock, rustix::event::PollFlags::OUT)?;
                }
                Err(_) if self.stopped.load(Ordering::Acquire) => return Err(stopped_error()),
                r => return r,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Waits until `sock` is ready for `flags`, at most [`STOP_POLL`]
/// (`WSAPoll`). Readiness, a hang-up or an error all return: the next
/// call on the socket says which.
#[cfg(windows)]
fn wait(sock: &TcpStream, flags: rustix::event::PollFlags) -> io::Result<()> {
    let mut fds = [rustix::event::PollFd::new(sock, flags)];
    // STOP_POLL (`tv_nsec` is a C `long`, 32 bits on Windows).
    const _: () = assert!(STOP_POLL.as_millis() == 50);
    let slice = rustix::event::Timespec {
        tv_sec: 0,
        tv_nsec: 50_000_000,
    };
    match rustix::event::poll(&mut fds, Some(&slice)) {
        Ok(_) => Ok(()),
        Err(e) if e == rustix::io::Errno::INTR => Ok(()),
        Err(e) => Err(e.into()),
    }
}
