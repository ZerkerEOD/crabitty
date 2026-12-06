//! Reading and ending a connected Unix stream socket so that its end is
//! always seen by the other side and by a reader of this side.
//!
//! Two facts about macOS decide what is here. Both were measured with a
//! probe on a Mac (Apple silicon, macOS 27.2.1): 16 threads, each with a
//! socket pair whose one side writes 16 bytes and ends the socket while the
//! other side reads to the end.
//!
//! 1. A thread asleep in `read(2)` or `recvmsg(2)` is now and then not
//!    woken when the other side writes and then calls `shutdown(2)` and
//!    keeps a descriptor of the socket open. The socket holds its end by
//!    then: a later read returns 0 at once. A read time limit ends the
//!    sleep when it runs out; with no limit the thread stays asleep, and
//!    `shutdown` on the reader's own side does not wake it (it answers
//!    "not connected": the reading side counts as shut already). Seen:
//!    - a plain blocking read missed the end about once in 2 000 tries,
//!      and once in the tests of the daemon's connections on the project's
//!      macOS workflow (the test's client waited its whole five seconds
//!      after the daemon's goodbye);
//!    - shutting the writing side alone first made it rarer (about once in
//!      20 000 to 70 000 tries), not absent;
//!    - a side that closed every descriptor right after its `shutdown`, or
//!      wrote and closed without one, was never missed (1.1 and 1.2
//!      million tries);
//!    - a reader that waits in `poll(2)` and reads only then was woken
//!      every time (1.1 million tries).
//!
//!    So on macOS [`read_stream`] and [`await_stream`] wait in `poll`
//!    first. Every reader whose other side may call `shutdown` while it
//!    keeps the socket (the session connections, the hand-over and upgrade
//!    channels) reads through them. Other systems read directly.
//!
//! 2. `shutdown` with `SHUT_RDWR` fails as a whole ("not connected") when
//!    the reading side is shut already, by an earlier call or because the
//!    other side shut its writing side; the writing side then stays open
//!    and the other side reads no end. Shutting the writing side alone
//!    works in that state. So [`shut_stream`] shuts the two sides one
//!    after the other, the writing side first, on every system.
//!
//! The sockets read here are blocking ones: `poll` without a limit on a
//! non-blocking socket would wait where a read would not.

use std::io::{self, Read};
use std::net::Shutdown;
use std::os::fd::BorrowedFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::io::Errno;

/// Waits until `fd` has bytes to read or the other side ended the stream;
/// `Ok(false)` when `limit` ran out first. `None` waits without a limit.
pub fn stream_readable(fd: BorrowedFd<'_>, limit: Option<Duration>) -> io::Result<bool> {
    // A limit too long to add to the clock is no limit.
    let end = limit.and_then(|d| Instant::now().checked_add(d));
    loop {
        let left = end.map(|e| {
            let d = e.saturating_duration_since(Instant::now());
            Timespec {
                tv_sec: d.as_secs().try_into().unwrap_or(i64::MAX),
                tv_nsec: d.subsec_nanos().into(),
            }
        });
        let mut p = [PollFd::new(&fd, PollFlags::IN)];
        match rustix::event::poll(&mut p, left.as_ref()) {
            Ok(0) => return Ok(false),
            Ok(_) => return Ok(true),
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Before a blocking read of `s` on macOS: waits until there is something
/// to read, within the socket's own read time limit; a limit that ran out
/// is the error a read gives then (`WouldBlock`). Nothing on other systems.
/// See the module comment.
pub fn await_stream(s: &UnixStream) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        use std::os::fd::AsFd as _;
        if !stream_readable(s.as_fd(), s.read_timeout()?)? {
            return Err(Errno::AGAIN.into());
        }
    }
    #[cfg(not(target_vendor = "apple"))]
    let _ = s;
    Ok(())
}

/// Reads from the blocking socket `s` (see the module comment).
pub fn read_stream(mut s: &UnixStream, buf: &mut [u8]) -> io::Result<usize> {
    await_stream(s)?;
    s.read(buf)
}

/// A reader of a stream socket that reads through [`read_stream`].
#[derive(Debug)]
pub struct StreamReader<S>(pub S);

impl<S: std::borrow::Borrow<UnixStream>> Read for StreamReader<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        read_stream(self.0.borrow(), buf)
    }
}

/// Ends both directions of `s`: the other side reads the end of the stream
/// and a thread of this process blocked on the socket wakes. The writing
/// side first and each side on its own (see the module comment). Errors
/// are not reported: a side that is shut already answers "not connected".
pub fn shut_stream(s: &UnixStream) {
    let _ = s.shutdown(Shutdown::Write);
    let _ = s.shutdown(Shutdown::Read);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::AsFd;

    #[test]
    fn readable_tells_bytes_the_end_and_a_limit_that_ran_out() {
        let (a, b) = UnixStream::pair().unwrap();
        let started = Instant::now();
        assert!(!stream_readable(b.as_fd(), Some(Duration::from_millis(50))).unwrap());
        assert!(started.elapsed() >= Duration::from_millis(40));
        (&a).write_all(b"x").unwrap();
        assert!(stream_readable(b.as_fd(), None).unwrap());
        let mut one = [0u8; 1];
        assert_eq!(read_stream(&b, &mut one).unwrap(), 1);
        drop(a);
        assert!(stream_readable(b.as_fd(), None).unwrap());
        assert_eq!(read_stream(&b, &mut one).unwrap(), 0);
    }

    #[test]
    fn a_read_keeps_the_sockets_own_time_limit() {
        let (_a, b) = UnixStream::pair().unwrap();
        b.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let mut one = [0u8; 1];
        let e = read_stream(&b, &mut one).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
        let mut r = StreamReader(&b);
        assert_eq!(
            r.read(&mut one).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    /// Fact 2 of the module comment, the state `SHUT_RDWR` fails in on
    /// macOS: the other side has shut its writing side.
    #[test]
    fn shut_stream_ends_the_writing_side_after_the_other_side_half_closed() {
        let (a, b) = UnixStream::pair().unwrap();
        b.shutdown(Shutdown::Write).unwrap();
        shut_stream(&a);
        // No read time limit is set on `b` here: with both its sides shut
        // macOS refuses to set one.
        assert!(stream_readable(b.as_fd(), Some(Duration::from_secs(5))).unwrap());
        let mut one = [0u8; 1];
        assert_eq!(read_stream(&b, &mut one).unwrap(), 0);
        // Again: nothing to report.
        shut_stream(&a);
    }

    /// Fact 1: the pattern that lost the wake-up, many times over. A
    /// descriptor of the writing side stays open to the end of each try.
    #[test]
    fn the_end_is_read_after_a_write_and_a_shutdown() {
        const TRIES: usize = 4_000;
        let workers: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..TRIES {
                        let (a, b) = UnixStream::pair().unwrap();
                        let w = a.try_clone().unwrap();
                        b.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
                        let t = std::thread::spawn(move || {
                            (&w).write_all(b"goodbye").unwrap();
                            shut_stream(&w);
                        });
                        let mut got = Vec::new();
                        let mut buf = [0u8; 16];
                        loop {
                            match read_stream(&b, &mut buf) {
                                Ok(0) => break,
                                Ok(n) => got.extend_from_slice(&buf[..n]),
                                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                                Err(e) => panic!("the end was not read: {e}"),
                            }
                        }
                        assert_eq!(got, b"goodbye");
                        t.join().unwrap();
                        drop(a);
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
    }
}
