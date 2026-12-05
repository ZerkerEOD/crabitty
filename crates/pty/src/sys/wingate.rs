//! Windows: pausable (gated) reads and writes of a pane's pipes, with the
//! names the Unix side uses (`sys/handover.rs`), so that a pane can stop
//! reading after the current chunk and know that nothing more is read
//! (a pane handed to another process). The reads and writes are
//! overlapped, and a wait covers the transfer and the gate's event; a
//! cancelled read either returned its bytes or none, so nothing is lost.
//!
//! Not built yet: the gate opens and closes, and a gated read or write
//! reports "unsupported".

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{Reader, Writer};

/// Makes gated reads and writes of a pane return [`Gated::Paused`] instead
/// of touching its pipes.
#[derive(Debug)]
pub struct Gate {
    paused: AtomicBool,
}

/// The outcome of a gated read or write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gated {
    /// Bytes read (0: end of output) or written.
    Done(usize),
    /// The gate is closed; nothing was read or written.
    Paused,
}

impl Gate {
    /// An open gate.
    pub fn new() -> io::Result<Self> {
        // r6: P-win fills this (the event that wakes a waiting transfer)
        Ok(Self {
            paused: AtomicBool::new(false),
        })
    }

    /// Closes the gate: a gated call in progress returns
    /// [`Gated::Paused`] after the transfer it is doing, later ones at once.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::Release);
    }

    /// Opens the gate again.
    pub fn resume(&self) {
        self.paused.store(false, Ordering::Release);
    }

    /// Whether the gate is closed.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "pausable reads are not built on this system yet",
    )
}

pub(crate) fn read_gated(r: &mut Reader, buf: &mut [u8], gate: &Gate) -> io::Result<Gated> {
    // r6: P-win fills this
    let _ = (r, buf);
    if gate.is_paused() {
        return Ok(Gated::Paused);
    }
    Err(unsupported())
}

pub(crate) fn write_gated(w: &mut Writer, buf: &[u8], gate: &Gate) -> io::Result<Gated> {
    // r6: P-win fills this
    let _ = (w, buf);
    if gate.is_paused() {
        return Ok(Gated::Paused);
    }
    Err(unsupported())
}

pub(crate) fn set_nonblocking(r: &Reader) -> io::Result<()> {
    // r6: P-win fills this
    let _ = r;
    Err(unsupported())
}
