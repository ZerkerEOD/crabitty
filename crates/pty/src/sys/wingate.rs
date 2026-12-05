//! Windows: pausable (gated) reads and writes of a pane's pipes, with the
//! names the Unix side uses (`sys/handover.rs`), so that a pane can stop
//! reading after the current chunk and know that nothing more is read
//! (a pane handed to another process). Allowed to use `unsafe`; every
//! block carries its argument.
//!
//! A pane's ends of its pipes are always the overlapped server ends of
//! named pipes (`sys/winpipe.rs`), whether a pane host or this process
//! started the program. Every read and write here is one overlapped
//! `ReadFile` or `WriteFile` with an event of its own, and a wait on that
//! event and, for a gated call, on the gate's event (`WaitForMultipleObjects`).
//! When the gate closes first, the transfer is cancelled (`CancelIoEx`) and
//! waited for (`GetOverlappedResult` with `bWait`), so the buffer and the
//! `OVERLAPPED` are never used by the system after the call returns. A
//! cancelled read of a byte-mode pipe completes either with the bytes it
//! had taken (they are returned) or with none: nothing is ever lost and
//! nothing read twice (Microsoft Learn, "CancelIoEx", "GetOverlappedResult",
//! "ReadFile", "Synchronization and Overlapped Input and Output"). A run on
//! a Windows runner saw the cancelled read come back aborted with 0 bytes;
//! the other outcome is handled the same way.
//!
//! Plain [`io::Read`] and [`io::Write`] on the pane (`Reader::read`,
//! `Writer::write`) are the same transfers without a gate. The standard
//! library's own file reads cannot be used on an overlapped handle.

#![allow(unsafe_code)]

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED,
    ERROR_PIPE_NOT_CONNECTED, HANDLE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects,
};
use windows_sys::core::BOOL;

use super::{Reader, Writer};

/// A manual-reset event, not signalled.
pub(crate) fn event() -> io::Result<OwnedHandle> {
    // SAFETY: null attributes and name are allowed ("CreateEventW"); the
    // handle is checked before it is owned.
    let h = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if h.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful `CreateEventW` returns a new handle that is ours
    // alone to close.
    Ok(unsafe { OwnedHandle::from_raw_handle(h) })
}

/// The end of one overlapped transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ov {
    /// It completed with this many bytes.
    Done(u32),
    /// The wake event or the time-out came first and the transfer was
    /// cancelled before it moved a byte.
    Stopped,
}

/// Runs one overlapped operation on `h` and waits for it, for `wake`
/// (another event) or for `timeout_ms` (`INFINITE` for none), whichever
/// comes first. `start` issues the call with the `OVERLAPPED` it is given
/// and returns its result. However the wait ends, this returns only once
/// the system is done with the operation: a pending one is cancelled and
/// its completion waited for. An operation that moved bytes before it was
/// cancelled is reported as done with those bytes.
///
/// `event` must be a manual-reset event that nothing else uses while this
/// runs.
pub(crate) fn overlapped(
    h: HANDLE,
    event: &OwnedHandle,
    wake: Option<HANDLE>,
    timeout_ms: u32,
    start: impl FnOnce(*mut OVERLAPPED) -> BOOL,
) -> io::Result<Ov> {
    let ev = event.as_raw_handle();
    let mut ov = OVERLAPPED {
        hEvent: ev,
        ..OVERLAPPED::default()
    };
    // SAFETY: our own event; the operation resets it too, but a stale
    // signal must not be taken for this operation's end.
    unsafe { ResetEvent(ev) };
    if start(&raw mut ov) == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_IO_PENDING.cast_signed()) {
            // Failed at once: nothing is pending, `ov` is free.
            return Err(e);
        }
        let mut handles = [ev, std::ptr::null_mut()];
        let count = match wake {
            Some(w) => {
                handles[1] = w;
                2
            }
            None => 1,
        };
        // SAFETY: `count` valid event handles at the start of `handles`,
        // which outlives the call; wait for any of them.
        let w = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, timeout_ms) };
        if w != WAIT_OBJECT_0 {
            // The wake, the time-out or a failed wait: cancel exactly this
            // operation (same handle, same OVERLAPPED). It may have
            // completed meanwhile; then the cancel finds nothing to do.
            // SAFETY: `ov` is the OVERLAPPED of the operation started
            // above and still in place.
            unsafe { CancelIoEx(h, &raw const ov) };
        }
    }
    let mut n = 0u32;
    // SAFETY: `ov` belongs to the operation started above; with bWait TRUE
    // this returns only once the operation completed or its cancellation
    // took effect, after which the system touches neither `ov` nor the
    // caller's buffer.
    let ok = unsafe { GetOverlappedResult(h, &raw const ov, &raw mut n, 1) };
    if ok != 0 {
        return Ok(Ov::Done(n));
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(ERROR_OPERATION_ABORTED.cast_signed()) {
        // Cancelled: bytes it moved before the cancel still count.
        return Ok(if n > 0 { Ov::Done(n) } else { Ov::Stopped });
    }
    Err(e)
}

/// One of a pane's pipe ends (an overlapped server end) and the event of
/// its transfers.
#[derive(Debug)]
pub(crate) struct OvPipe {
    pub(crate) handle: OwnedHandle,
    event: OwnedHandle,
}

impl OvPipe {
    /// Wraps an overlapped pipe end.
    pub(crate) fn new(handle: OwnedHandle) -> io::Result<Self> {
        Ok(Self {
            handle,
            event: event()?,
        })
    }

    /// One read into `buf`, until bytes come, the end of output, or the
    /// `wake` event. `Ok(None)`: woken before a byte was read.
    fn read_once(&self, buf: &mut [u8], wake: Option<HANDLE>) -> io::Result<Option<usize>> {
        let h = self.handle.as_raw_handle();
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let ptr = buf.as_mut_ptr();
        // SAFETY (closure): `buf` is writable for `len` bytes and outlives
        // the operation, which `overlapped` waits for before returning;
        // the byte count is taken from the OVERLAPPED, so none is passed.
        let r = overlapped(h, &self.event, wake, INFINITE, |ov| unsafe {
            ReadFile(h, ptr, len, std::ptr::null_mut(), ov)
        });
        match r {
            Ok(Ov::Done(n)) => Ok(Some(n as usize)),
            Ok(Ov::Stopped) => Ok(None),
            // The other end closed: the pseudoconsole is gone. End of
            // output, as `Reader::read` always reported it.
            Err(e) if is_closed(&e) => Ok(Some(0)),
            Err(e) => Err(e),
        }
    }

    /// One write of some of `buf`. `Ok(None)`: woken before a byte was
    /// written.
    fn write_once(&self, buf: &[u8], wake: Option<HANDLE>) -> io::Result<Option<usize>> {
        let h = self.handle.as_raw_handle();
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let ptr = buf.as_ptr();
        // SAFETY (closure): as in `read_once`, for a buffer that is only
        // read.
        let r = overlapped(h, &self.event, wake, INFINITE, |ov| unsafe {
            WriteFile(h, ptr, len, std::ptr::null_mut(), ov)
        });
        match r {
            Ok(Ov::Done(n)) => Ok(Some(n as usize)),
            Ok(Ov::Stopped) => Ok(None),
            Err(e) if is_closed(&e) || e.raw_os_error() == Some(ERROR_NO_DATA.cast_signed()) => {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "the program's console has closed",
                ))
            }
            Err(e) => Err(e),
        }
    }

    /// A blocking read (`io::Read`): 0 at the end of output.
    pub(crate) fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(n) = self.read_once(buf, None)? {
                return Ok(n);
            }
        }
    }

    /// A blocking write (`io::Write`).
    pub(crate) fn write(&self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(n) = self.write_once(buf, None)? {
                return Ok(n);
            }
        }
    }
}

/// The other end of the pipe is gone.
fn is_closed(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error().map(i32::cast_unsigned),
        Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)
    )
}

/// Makes gated reads and writes of a pane return [`Gated::Paused`] instead
/// of touching its pipes. Its event is signalled while the gate is closed,
/// which wakes a transfer waiting in a gated call.
#[derive(Debug)]
pub struct Gate {
    paused: AtomicBool,
    /// Manual-reset: signalled from [`Gate::pause`] to [`Gate::resume`].
    event: OwnedHandle,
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
        Ok(Self {
            paused: AtomicBool::new(false),
            event: event()?,
        })
    }

    /// Closes the gate: a gated call in progress returns
    /// [`Gated::Paused`] after the transfer it is doing, later ones at once.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::Release);
        // SAFETY: our own event handle.
        unsafe { SetEvent(self.event.as_raw_handle()) };
    }

    /// Opens the gate again.
    pub fn resume(&self) {
        self.paused.store(false, Ordering::Release);
        // SAFETY: our own event handle.
        unsafe { ResetEvent(self.event.as_raw_handle()) };
    }

    /// Whether the gate is closed.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    fn wake(&self) -> HANDLE {
        self.event.as_raw_handle()
    }
}

pub(crate) fn read_gated(r: &mut Reader, buf: &mut [u8], gate: &Gate) -> io::Result<Gated> {
    loop {
        if gate.is_paused() {
            return Ok(Gated::Paused);
        }
        if buf.is_empty() {
            return Ok(Gated::Done(0));
        }
        // Woken with nothing read: paused, or a pause that was undone at
        // once (then read again).
        if let Some(n) = r.io.read_once(buf, Some(gate.wake()))? {
            return Ok(Gated::Done(n));
        }
    }
}

pub(crate) fn write_gated(w: &mut Writer, buf: &[u8], gate: &Gate) -> io::Result<Gated> {
    loop {
        if gate.is_paused() {
            return Ok(Gated::Paused);
        }
        if buf.is_empty() {
            return Ok(Gated::Done(0));
        }
        if let Some(n) = w.io.write_once(buf, Some(gate.wake()))? {
            return Ok(Gated::Done(n));
        }
    }
}

/// Nothing to prepare on Windows: a gated read already wakes when the gate
/// closes, whatever the program does.
pub(crate) fn set_nonblocking(r: &Reader) -> io::Result<()> {
    let _ = r;
    Ok(())
}
