//! Who is at the other end of a connected Unix socket: the peer's
//! effective uid and process id. The one function every endpoint of the
//! workspace asks (the session daemon's socket, the
//! single-instance socket, the shared socket, the askpass socket and the
//! live upgrade's channel), so that each system's way of asking is written
//! once. Allowed to use `unsafe` (see `sys/mod.rs`): the macOS calls go
//! through `libc`; every block carries its argument.
//!
//! - Linux and Android: `SO_PEERCRED` (`unix(7)`): the credentials the peer
//!   had when it called `connect(2)` or `socketpair(2)`, set by the kernel,
//!   through rustix's safe wrapper.
//! - macOS: `getpeereid(3)` for the effective uid ("the effective user ID
//!   and group ID of the peer at the time it called `connect(2)`" or
//!   `listen(2)`), and the socket option `LOCAL_PEERPID` at level
//!   `SOL_LOCAL` (`<sys/un.h>`) for the process id. Both are read through
//!   `libc` 0.2.191 (`src/unix/bsd/mod.rs` declares `getpeereid`,
//!   `src/unix/bsd/apple/mod.rs` defines `SOL_LOCAL = 0` and
//!   `LOCAL_PEERPID = 0x002`). The wording of the manual pages is from
//!   memory, not checked against Apple's copy.
//! - Elsewhere: [`io::ErrorKind::Unsupported`], so every caller fails
//!   closed.
//!
//! What has run on a Mac (macOS 15, Apple silicon, the project's macOS
//! workflow): the tests in `tests/peer.rs` passed (a socket pair, a
//! connection from another process, a peer that closed), and a probe of
//! a socket pair across a fork showed what the pid means there.
//! `getpeereid` gives the right uid on both ends, before and after a fork.
//! `LOCAL_PEERPID` is NOT "the other process": it names the last process
//! that used the peer's end. Right after a fork both ends still name the
//! process that made the pair; the parent sees the child's pid only after
//! the child has written; once the child has exited the option fails
//! (`ENOTCONN`). A peer of another account was seen only by that probe
//! (root connected to a second account's socket and got its uid), not
//! through these functions.
//!
//! The uid decides; the pid is a fact for people (shown and logged) and
//! may be absent. macOS cannot read it once the peer has exited (a short
//! command that wrote its request and closed), so a pid that cannot be
//! read is `None` there and the lookup still answers with the uid; a
//! failure of `getpeereid` fails the whole lookup. No caller decides who
//! may connect by the pid. The one place that compares it, the Linux
//! live upgrade's check that its hand-over channel was made by its
//! parent, refuses when it is absent.

#![allow(unsafe_code)]

use std::io;
use std::os::unix::net::UnixStream;

/// The peer credentials of a Unix socket. For a `socketpair` both ends
/// report the process that created the pair (on macOS: until another
/// process uses the other end; see the module comment).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerCred {
    /// Process id; `None` when the system could not tell it (on macOS:
    /// the peer has exited). Never a reason to refuse a peer.
    pub pid: Option<u32>,
    /// Effective uid.
    pub uid: u32,
}

/// [`PeerCred`] of `sock`.
///
/// # Errors
/// The uid could not be read, or this system has no way to ask
/// ([`io::ErrorKind::Unsupported`]). A process id that cannot be read is
/// not an error: it is `None`.
pub fn peer_cred(sock: &UnixStream) -> io::Result<PeerCred> {
    imp::peer_cred(sock)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use std::io;
    use std::os::unix::net::UnixStream;

    use super::PeerCred;

    pub(super) fn peer_cred(sock: &UnixStream) -> io::Result<PeerCred> {
        let c = rustix::net::sockopt::socket_peercred(sock)?;
        Ok(PeerCred {
            pid: Some(c.pid.as_raw_nonzero().get().unsigned_abs()),
            uid: c.uid.as_raw(),
        })
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::io;
    use std::mem::size_of;
    use std::os::fd::{AsRawFd as _, RawFd};
    use std::os::unix::net::UnixStream;

    use super::{PeerCred, pid_or_absent};

    pub(super) fn peer_cred(sock: &UnixStream) -> io::Result<PeerCred> {
        let fd = sock.as_raw_fd();
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: `fd` is the descriptor `sock` owns, and `sock` is
        // borrowed for the whole call, so it stays open and names the same
        // socket. `uid` and `gid` are live, aligned locals of the types the
        // function writes (`uid_t`, `gid_t`); it writes nothing else and
        // keeps no pointer after it returns.
        let r = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(PeerCred {
            pid: peer_pid(fd),
            uid,
        })
    }

    /// `LOCAL_PEERPID` of `fd`, which the caller keeps open for the whole
    /// call; `None` when it cannot be read (`ENOTCONN` once the peer has
    /// exited).
    fn peer_pid(fd: RawFd) -> Option<u32> {
        let mut pid: libc::pid_t = 0;
        let size = size_of::<libc::pid_t>();
        let mut len = libc::socklen_t::try_from(size).ok()?;
        // SAFETY: `fd` is open for the whole call (the caller borrows the
        // socket that owns it). The option value points at `pid`, a live,
        // aligned `pid_t`, and `len` holds its size in bytes, so the
        // kernel writes at most that many bytes there and the new length
        // into `len`; neither pointer is kept after the call.
        let r = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut pid).cast::<libc::c_void>(),
                &mut len,
            )
        };
        let read = if r == 0 {
            Ok(i64::from(pid))
        } else {
            Err(io::Error::last_os_error())
        };
        pid_or_absent(read, usize::try_from(len).ok() == Some(size))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
mod imp {
    use std::io;
    use std::os::unix::net::UnixStream;

    use super::PeerCred;

    pub(super) fn peer_cred(sock: &UnixStream) -> io::Result<PeerCred> {
        let _ = sock;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this system cannot tell who is at the other end of a socket",
        ))
    }
}

/// The process id one read of the peer gave: `None` when the read failed,
/// gave a value of another size than a process id's (`whole` false), or
/// gave no positive number. The macOS lookup turns its `LOCAL_PEERPID`
/// read into the pid with this; an absent pid never fails the lookup.
#[cfg(any(target_os = "macos", test))]
fn pid_or_absent(read: io::Result<i64>, whole: bool) -> Option<u32> {
    read.ok()
        .filter(|_| whole)
        .and_then(|p| u32::try_from(p).ok())
        .filter(|p| *p != 0)
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::pid_or_absent;

    /// Broken, a peer whose process id the system no longer tells (macOS
    /// says `ENOTCONN` once the peer has exited) would fail the whole
    /// lookup, and with it a short command whose uid is known; or a
    /// half-read, zero or negative value would pass as a process id.
    #[test]
    fn a_pid_that_cannot_be_read_is_absent_not_an_error() {
        assert_eq!(pid_or_absent(Ok(4321), true), Some(4321));
        let gone = io::Error::from(io::ErrorKind::NotConnected);
        assert_eq!(pid_or_absent(Err(gone), true), None);
        assert_eq!(pid_or_absent(Ok(4321), false), None, "a short read");
        assert_eq!(pid_or_absent(Ok(0), true), None, "no process");
        assert_eq!(pid_or_absent(Ok(-1), true), None);
        assert_eq!(pid_or_absent(Ok(i64::from(u32::MAX) + 1), true), None);
    }
}
