//! The desktop's sockets: the checks before one is used, one request
//! with a deadline, and the event stream.
//!
//! Before a socket is used: the runtime folder is a real folder of this
//! user with mode 0700; the instance part of the path is made of plain
//! characters; the instance folder and the socket are looked at without
//! following a link and belong to this user; and once connected, the
//! process on the other side runs as this user. "This user" is the
//! [`Guard`]'s, so a test can ask what happens for another one.

use std::fs;
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::fd::{AsFd as _, BorrowedFd};
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

use crate::names::instance_ok;
use crate::{Env, MAX_REPLY_BYTES, PlaceError};

/// The longest event line that is read; a longer one is skipped.
const MAX_LINE_BYTES: usize = 8192;

/// The most event lines one read hands out.
const MAX_LINES: usize = 256;

/// The user the sockets must belong to.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Guard {
    pub(crate) uid: u32,
}

impl Guard {
    /// The user this process runs as.
    pub(crate) fn current() -> Self {
        Self {
            uid: rustix::process::getuid().as_raw(),
        }
    }
}

/// Hyprland's two sockets.
#[derive(Debug)]
pub(crate) struct Paths {
    /// Requests and replies.
    pub(crate) request: PathBuf,
    /// Events.
    pub(crate) events: PathBuf,
}

/// A real folder (not a link) that belongs to the guard's user; with
/// `private`, one nobody else can enter.
fn check_dir(dir: &Path, guard: Guard, private: bool) -> Result<(), PlaceError> {
    let m = fs::symlink_metadata(dir).map_err(|_| PlaceError::Untrusted)?;
    if !m.file_type().is_dir() || m.uid() != guard.uid {
        return Err(PlaceError::Untrusted);
    }
    if private && m.mode() & 0o777 != 0o700 {
        return Err(PlaceError::Untrusted);
    }
    Ok(())
}

/// A socket (not a link to one) that belongs to the guard's user.
fn check_socket(path: &Path, guard: Guard) -> Result<(), PlaceError> {
    let m = fs::symlink_metadata(path).map_err(|_| PlaceError::Untrusted)?;
    if !m.file_type().is_socket() || m.uid() != guard.uid {
        return Err(PlaceError::Untrusted);
    }
    Ok(())
}

/// Where Hyprland's sockets are: `hypr/<instance>/` under the runtime
/// folder.
pub(crate) fn hyprland_paths(env: &Env, guard: Guard) -> Result<Paths, PlaceError> {
    let runtime = env
        .runtime_dir
        .as_deref()
        .filter(|p| p.is_absolute())
        .ok_or(PlaceError::Untrusted)?;
    let instance = env
        .hyprland
        .as_deref()
        .filter(|s| instance_ok(s))
        .ok_or(PlaceError::Untrusted)?;
    check_dir(runtime, guard, true)?;
    let dir = runtime.join("hypr").join(instance);
    check_dir(&dir, guard, false)?;
    Ok(Paths {
        request: dir.join(".socket.sock"),
        events: dir.join(".socket2.sock"),
    })
}

/// Connects without waiting; the stream stays non-blocking.
fn connect(path: &Path, guard: Guard) -> Result<UnixStream, PlaceError> {
    check_socket(path, guard)?;
    let addr = SocketAddrUnix::new(path).map_err(|_| PlaceError::Io)?;
    let fd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .map_err(|_| PlaceError::Io)?;
    // A full backlog is an error at once, never a wait.
    rustix::net::connect(&fd, &addr).map_err(|_| PlaceError::Io)?;
    let stream = UnixStream::from(fd);
    let cred = rustix::net::sockopt::socket_peercred(&stream).map_err(|_| PlaceError::Io)?;
    if cred.uid.as_raw() != guard.uid {
        return Err(PlaceError::Untrusted);
    }
    Ok(stream)
}

/// Waits until `fd` is ready for `flags` or `until` has passed. `false`:
/// the time is up.
fn ready(fd: BorrowedFd<'_>, flags: PollFlags, until: Instant) -> bool {
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        let Ok(timeout) = Timespec::try_from(left) else {
            return false;
        };
        let mut fds = [PollFd::from_borrowed_fd(fd, flags)];
        match rustix::event::poll(&mut fds, Some(&timeout)) {
            Ok(0) => return false,
            Ok(_) => return true,
            Err(Errno::INTR) => {}
            Err(_) => return false,
        }
    }
}

/// One request and its reply on a connection of its own: connect, write,
/// read to the end, close. `limit` covers all of it. A reply that has
/// begun and not ended when the time is up is returned as far as it
/// came; its reader refuses it if it is not whole.
pub(crate) fn request(
    path: &Path,
    guard: Guard,
    bytes: &[u8],
    limit: Duration,
) -> Result<Vec<u8>, PlaceError> {
    let until = Instant::now() + limit;
    let mut stream = connect(path, guard)?;
    let mut sent = 0;
    while sent < bytes.len() {
        match stream.write(&bytes[sent..]) {
            Ok(0) => return Err(PlaceError::Io),
            Ok(n) => sent += n,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if !ready(stream.as_fd(), PollFlags::OUT, until) {
                    return Err(PlaceError::Timeout);
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return Err(PlaceError::Io),
        }
    }
    let mut out = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() + n > MAX_REPLY_BYTES {
                    return Err(PlaceError::TooLarge);
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if !ready(stream.as_fd(), PollFlags::IN, until) {
                    if out.is_empty() {
                        return Err(PlaceError::Timeout);
                    }
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) if out.is_empty() => return Err(PlaceError::Io),
            Err(_) => break,
        }
    }
    if out.is_empty() {
        return Err(PlaceError::Malformed);
    }
    Ok(out)
}

/// Cuts a stream of bytes into lines. A line longer than
/// [`MAX_LINE_BYTES`] and a line that is not UTF-8 are dropped.
#[derive(Debug, Default)]
pub(crate) struct Lines {
    line: Vec<u8>,
    skipping: bool,
}

impl Lines {
    pub(crate) fn feed(&mut self, bytes: &[u8], out: &mut Vec<String>) {
        for &b in bytes {
            if b == b'\n' {
                let line = std::mem::take(&mut self.line);
                if !self.skipping
                    && let Ok(text) = String::from_utf8(line)
                {
                    out.push(text);
                }
                self.skipping = false;
            } else if !self.skipping {
                if self.line.len() >= MAX_LINE_BYTES {
                    self.line.clear();
                    self.skipping = true;
                } else {
                    self.line.push(b);
                }
            }
        }
    }
}

/// The event stream: connected once, read without waiting.
#[derive(Debug)]
pub(crate) struct Events {
    stream: UnixStream,
    lines: Lines,
}

impl Events {
    pub(crate) fn open(path: &Path, guard: Guard) -> Result<Self, PlaceError> {
        Ok(Self {
            stream: connect(path, guard)?,
            lines: Lines::default(),
        })
    }

    /// The lines that have arrived, at most [`MAX_LINES`] of them per
    /// call.
    ///
    /// # Errors
    ///
    /// The desktop closed the stream, or it broke.
    pub(crate) fn read(&mut self) -> Result<Vec<String>, PlaceError> {
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        while out.len() < MAX_LINES {
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(PlaceError::Io),
                Ok(n) => self.lines.feed(&chunk[..n], &mut out),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err(PlaceError::Io),
            }
        }
        Ok(out)
    }

    /// Waits until something can be read or `until` has passed.
    pub(crate) fn wait(&self, until: Instant) -> bool {
        ready(self.stream.as_fd(), PollFlags::IN, until)
    }

    pub(crate) fn fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_cut_and_long_ones_dropped() {
        let mut lines = Lines::default();
        let mut out = Vec::new();
        lines.feed(b"one\ntw", &mut out);
        assert_eq!(out, ["one"]);
        lines.feed(b"o\n\nthree", &mut out);
        assert_eq!(out, ["one", "two", ""]);
        // A long line is dropped whole, however it is cut into reads.
        let long = vec![b'x'; MAX_LINE_BYTES + 10];
        lines.feed(&long, &mut out);
        lines.feed(&long, &mut out);
        lines.feed(b"tail\nfour\n", &mut out);
        assert_eq!(out, ["one", "two", "", "four"]);
        let exact = vec![b'y'; MAX_LINE_BYTES];
        lines.feed(&exact, &mut out);
        lines.feed(b"\n", &mut out);
        assert_eq!(out.last().map(String::len), Some(MAX_LINE_BYTES));
        lines.feed(b"bad \xff bytes\nfive\n", &mut out);
        assert_eq!(out.last().map(String::as_str), Some("five"));
        assert_eq!(out.len(), 6);
    }
}
