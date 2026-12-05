//! Who is at the other end of a connected Unix socket: the peer's
//! effective uid and process id. The one function every endpoint of the
//! workspace asks (the background session service's socket, the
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
//! The pid is shown and logged; no caller decides who may connect by it.
//! Decisions use the uid alone.

#![allow(unsafe_code)]

use std::io;
use std::os::unix::net::UnixStream;

/// The peer credentials of a Unix socket. For a `socketpair` both ends
/// report the process that created the pair (on macOS: until another
/// process uses the other end; see the module comment).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerCred {
    /// Process id.
    pub pid: u32,
    /// Effective uid.
    pub uid: u32,
}

/// [`PeerCred`] of `sock`.
///
/// # Errors
/// The system call failed, the system reported no process id, or this
/// system has no way to ask ([`io::ErrorKind::Unsupported`]).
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
            pid: c.pid.as_raw_nonzero().get().unsigned_abs(),
            uid: c.uid.as_raw(),
        })
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::io;
    use std::mem::size_of;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixStream;

    use super::PeerCred;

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
        let mut pid: libc::pid_t = 0;
        let size = size_of::<libc::pid_t>();
        let mut len = libc::socklen_t::try_from(size).map_err(io::Error::other)?;
        // SAFETY: as above for `fd`. The option value points at `pid`, a
        // live, aligned `pid_t`, and `len` holds its size in bytes, so the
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
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        if usize::try_from(len).ok() != Some(size) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the system gave a peer process id of an unexpected size",
            ));
        }
        let pid = u32::try_from(pid).ok().filter(|p| *p != 0).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "the system gave no process id for the peer",
            )
        })?;
        Ok(PeerCred { pid, uid })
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
