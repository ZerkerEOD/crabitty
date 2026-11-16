//! Adopting the inherited channel in the plugin process. The only module
//! of this crate allowed to use `unsafe`: turning a descriptor number from
//! the environment into an owned object has no safe form in `std`.

#![allow(unsafe_code)]

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

static ADOPTED: AtomicBool = AtomicBool::new(false);

fn once() -> io::Result<()> {
    if ADOPTED.swap(true, Ordering::SeqCst) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the inherited channel was already taken",
        ));
    }
    Ok(())
}

/// Takes ownership of the inherited Unix socket at `fd` (the launcher's
/// `RPC_FD`, 3). Callable once per process.
#[cfg(unix)]
pub fn adopt_socket(fd: i32) -> io::Result<std::os::unix::net::UnixStream> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    if fd < 3 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the channel is never a standard stream",
        ));
    }
    once()?;
    // SAFETY: the launcher (`sandbox-exec`) places the plugin's end of the
    // socketpair at this number and nothing else in this process opens,
    // owns or closes it: Rust's runtime never touches descriptors above 2,
    // and `once` guarantees a single owner even if this is called again.
    // If the number is not open, every use fails with `EBADF` (no
    // undefined behaviour: the kernel checks descriptor numbers).
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let is_socket = rustix::fs::fstat(&owned).is_ok_and(|st| {
        rustix::fs::FileType::from_raw_mode(st.st_mode) == rustix::fs::FileType::Socket
    });
    if !is_socket {
        // Not ours to keep: the number was closed or something else.
        std::mem::forget(owned);
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the inherited descriptor is not a socket",
        ));
    }
    let s = std::os::unix::net::UnixStream::from(owned);
    debug_assert_eq!(s.as_raw_fd(), fd);
    Ok(s)
}

/// Takes ownership of the two inherited pipe handles (read, write), whose
/// values the host put in the environment. Callable once per process.
#[cfg(windows)]
pub fn adopt_pipes(read: u64, write: u64) -> io::Result<(std::fs::File, std::fs::File)> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
    if read == 0 || write == 0 || read == write {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bad inherited handles",
        ));
    }
    once()?;
    // SAFETY: the host created both pipe ends as inheritable handles and
    // passed exactly these values in the process's handle list; this
    // process has not wrapped them before (`once`), so each gets a single
    // owner that closes it.
    let (r, w) = unsafe {
        (
            OwnedHandle::from_raw_handle(read as usize as RawHandle),
            OwnedHandle::from_raw_handle(write as usize as RawHandle),
        )
    };
    Ok((std::fs::File::from(r), std::fs::File::from(w)))
}

/// Takes ownership of a file handle the host duplicated into this process
/// for an `fs.open` reply (WIRE.md 4.4: on Windows the value travels in
/// `ok(u32)`, not as an attached handle). `None` for 0.
#[cfg(windows)]
pub fn adopt_reply_handle(value: u32) -> Option<std::fs::File> {
    use std::os::windows::io::{FromRawHandle, RawHandle};
    if value == 0 {
        return None;
    }
    // SAFETY: the host duplicated a freshly opened file's handle into this
    // process for this one reply and sent its value; each reply carries a
    // new duplicate, and the caller adopts each reply's value once, so the
    // `File` is its only owner and closes it once.
    Some(unsafe { std::fs::File::from_raw_handle(value as usize as RawHandle) })
}
