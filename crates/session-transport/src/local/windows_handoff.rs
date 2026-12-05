//! Windows: the channel of a live upgrade. The new daemon, started by the
//! new launcher, connects to the old daemon's upgrade pipe beside its
//! endpoint (`<endpoint>.upgrade`); both ends check the other's account
//! and integrity level before a byte is read, and the panes move by
//! claims on their pane hosts, never by handles over this channel.
//!
//! Not built yet: every call reports "unsupported".

use std::io;

use crate::Endpoint;

/// One end of the upgrade channel.
#[derive(Debug)]
pub struct Handoff {
    _pipe: (),
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "live upgrade is not built on this system yet",
    )
}

/// The old daemon: serves the upgrade pipe of `e` and waits for the new
/// daemon.
pub fn listen(e: &Endpoint) -> io::Result<Handoff> {
    // r6: U fills this
    let _ = e;
    Err(unsupported())
}

/// The new daemon: connects to the upgrade pipe of `e`.
pub fn connect(e: &Endpoint) -> io::Result<Handoff> {
    // r6: U fills this
    let _ = e;
    Err(unsupported())
}
