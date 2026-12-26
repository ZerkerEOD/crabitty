//! Windows: the console this process runs in, for the in-terminal client:
//! save and restore its modes, turn on the virtual-terminal input and
//! output modes, read its size, read its input records, stand in for the
//! signals with a console control handler, and wait for another process
//! to end (the client watches the process that guards it).
//!
//! Every call uses the documented console API (Microsoft Learn, "Console
//! Functions", read 2026-12-05):
//!
//! - modes: `GetConsoleMode` and `SetConsoleMode` on the standard input
//!   and output handles. `ENABLE_VIRTUAL_TERMINAL_INPUT` makes the console
//!   deliver keys as the byte sequences a terminal sends, one character
//!   per key record; `ENABLE_VIRTUAL_TERMINAL_PROCESSING` makes it act on
//!   the sequences written to it. A console that does not know a flag
//!   refuses the whole `SetConsoleMode` with `ERROR_INVALID_PARAMETER`
//!   ("Console Virtual Terminal Sequences", section "Example of Enabling
//!   Virtual Terminal Processing"), which [`vt_unsupported`] recognises.
//! - size: the visible window of `GetConsoleScreenBufferInfo`
//!   (`srWindow`), not the buffer, which may hold scrollback.
//! - input: `ReadConsoleInputW`, which waits for at least one record. With
//!   `ENABLE_WINDOW_INPUT` a change of the buffer's size arrives as a
//!   `WINDOW_BUFFER_SIZE_EVENT` record.
//! - signals: `SetConsoleCtrlHandler` with a routine of this module. The
//!   system calls it on a thread of its own for Ctrl+C (only while
//!   `ENABLE_PROCESSED_INPUT` is on, or when another process generates
//!   it), Ctrl+Break, the console window closing, a sign-out and a shut
//!   down; returning `FALSE` passes the event to the next handler, whose
//!   last one ends the process ("HandlerRoutine callback function").
//!
//! Handles come from `GetStdHandle`; they belong to the process and are
//! never closed here.

#![allow(unsafe_code)]

use std::io;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::sync::{Mutex, MutexGuard, PoisonError};

use windows_sys::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Console::{
    CONSOLE_SCREEN_BUFFER_INFO, CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT,
    CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT, DISABLE_NEWLINE_AUTO_RETURN, ENABLE_ECHO_INPUT,
    ENABLE_EXTENDED_FLAGS, ENABLE_LINE_INPUT, ENABLE_MOUSE_INPUT, ENABLE_PROCESSED_INPUT,
    ENABLE_PROCESSED_OUTPUT, ENABLE_QUICK_EDIT_MODE, ENABLE_VIRTUAL_TERMINAL_INPUT,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, ENABLE_WINDOW_INPUT, GetConsoleMode,
    GetConsoleScreenBufferInfo, GetStdHandle, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW,
    STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler, SetConsoleMode,
    WINDOW_BUFFER_SIZE_EVENT,
};
use windows_sys::Win32::System::Threading::{
    INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows_sys::core::BOOL;

/// The input and output modes of the console, as saved before the client
/// changed them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsoleModes {
    /// The input handle's mode.
    pub input: u32,
    /// The output handle's mode.
    pub output: u32,
}

impl ConsoleModes {
    /// These modes as the in-terminal client wants them, the console's
    /// counterpart of a terminal's raw mode: keys as the bytes a terminal
    /// sends (virtual-terminal input), no line editing, no echo, Ctrl+C as
    /// a key rather than a signal, size changes as input records, Quick
    /// Edit off so that the mouse reaches the client; on output the
    /// sequences acted on and a line feed that does not return the
    /// carriage. Every other flag is kept.
    #[must_use]
    pub fn raw(self) -> Self {
        let input = (self.input
            & !(ENABLE_PROCESSED_INPUT
                | ENABLE_LINE_INPUT
                | ENABLE_ECHO_INPUT
                | ENABLE_QUICK_EDIT_MODE))
            // Quick Edit changes only together with the extended flags.
            | ENABLE_EXTENDED_FLAGS
            | ENABLE_WINDOW_INPUT
            | ENABLE_MOUSE_INPUT
            | ENABLE_VIRTUAL_TERMINAL_INPUT;
        let output = self.output
            | ENABLE_PROCESSED_OUTPUT
            | ENABLE_VIRTUAL_TERMINAL_PROCESSING
            | DISABLE_NEWLINE_AUTO_RETURN;
        Self { input, output }
    }

    /// Whether keys arrive as the bytes a terminal sends.
    #[must_use]
    pub fn vt_input(&self) -> bool {
        self.input & ENABLE_VIRTUAL_TERMINAL_INPUT != 0
    }

    /// Whether the console edits a line and echoes it before handing it
    /// over (what [`ConsoleModes::raw`] turns off).
    #[must_use]
    pub fn line_editing(&self) -> bool {
        self.input & (ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT) != 0
    }
}

fn std_handle(which: STD_HANDLE) -> io::Result<HANDLE> {
    // SAFETY: `GetStdHandle` takes a constant and returns the process's
    // handle, or NULL or INVALID_HANDLE_VALUE; no pointer of ours.
    let h = unsafe { GetStdHandle(which) };
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "this process has no console",
        ));
    }
    Ok(h)
}

fn get_mode(h: HANDLE) -> io::Result<u32> {
    let mut mode = 0u32;
    // SAFETY: `h` is a live standard handle of this process; `mode` is a
    // valid `u32` the call writes.
    if unsafe { GetConsoleMode(h, &mut mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(mode)
}

fn set_mode(h: HANDLE, mode: u32) -> io::Result<()> {
    // SAFETY: `h` is a live standard handle of this process; the mode is
    // passed by value.
    if unsafe { SetConsoleMode(h, mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The console's modes now.
///
/// # Errors
/// Standard input or output is not a console.
pub fn save() -> io::Result<ConsoleModes> {
    Ok(ConsoleModes {
        input: get_mode(std_handle(STD_INPUT_HANDLE)?)?,
        output: get_mode(std_handle(STD_OUTPUT_HANDLE)?)?,
    })
}

/// Puts back modes [`save`] read (or applies any other pair, such as
/// [`ConsoleModes::raw`]). The output mode is set first; when the console
/// then refuses the input mode, the output mode it had is put back, so
/// that a refusal leaves the console as it was.
///
/// # Errors
/// Standard input or output is not a console, or the console refuses a
/// mode ([`vt_unsupported`] tells an old console).
pub fn restore(modes: &ConsoleModes) -> io::Result<()> {
    let input = std_handle(STD_INPUT_HANDLE)?;
    let output = std_handle(STD_OUTPUT_HANDLE)?;
    let before = get_mode(output)?;
    set_mode(output, modes.output)?;
    if let Err(e) = set_mode(input, modes.input) {
        let _ = set_mode(output, before);
        return Err(e);
    }
    Ok(())
}

/// Turns on virtual-terminal input and output processing and turns off
/// line input and echo, so that keys arrive as the bytes a terminal sends
/// ([`ConsoleModes::raw`] of the modes now).
///
/// # Errors
/// As [`restore`].
pub fn enable_vt() -> io::Result<()> {
    restore(&save()?.raw())
}

/// Whether `e` is the console refusing a mode it does not know: a console
/// older than the virtual-terminal modes.
#[must_use]
pub fn vt_unsupported(e: &io::Error) -> bool {
    e.raw_os_error() == i32::try_from(ERROR_INVALID_PARAMETER).ok()
}

/// The console window's size in cells: columns, rows.
///
/// # Errors
/// Standard output is not a console.
pub fn size() -> io::Result<(u16, u16)> {
    let h = std_handle(STD_OUTPUT_HANDLE)?;
    let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
    // SAFETY: `h` is a live standard handle; `info` is a valid structure
    // the call fills.
    if unsafe { GetConsoleScreenBufferInfo(h, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let w = info.srWindow;
    Ok(window_cells(w.Left, w.Top, w.Right, w.Bottom))
}

/// The cells of an inclusive window rectangle; 0 for an empty or inverted
/// side.
fn window_cells(left: i16, top: i16, right: i16, bottom: i16) -> (u16, u16) {
    let side = |a: i16, b: i16| u16::try_from(i32::from(b) - i32::from(a) + 1).unwrap_or(0);
    (side(left, right), side(top, bottom))
}

/// One key record of the console, as `ReadConsoleInputW` gave it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyRecord {
    /// Pressed (`true`) or released.
    pub down: bool,
    /// How many times the key repeated (0 or 1 for one press).
    pub repeat: u16,
    /// The virtual-key code.
    pub virtual_key: u16,
    /// The UTF-16 unit the key produced, 0 for none.
    pub unit: u16,
    /// The control-key state flags (`dwControlKeyState`).
    pub control: u32,
}

/// One input record of the console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleEvent {
    /// A key.
    Key(KeyRecord),
    /// The buffer changed size (`WINDOW_BUFFER_SIZE_EVENT`): columns and
    /// rows of the buffer; read [`size`] for the visible window.
    Resize {
        /// Columns of the buffer.
        cols: u16,
        /// Rows of the buffer.
        rows: u16,
    },
    /// A record the client does not use (mouse, menu, focus).
    Other,
}

/// How many records one read takes at most.
const RECORDS: usize = 128;

/// Waits for input on the console and appends the records read to `out`:
/// at least one, at most `most` (and never more than 128). What is not taken
/// stays in the console for the next reader, which may be another program.
///
/// # Errors
/// Standard input is not a console, or the console went away.
pub fn read_events(out: &mut Vec<ConsoleEvent>, most: usize) -> io::Result<()> {
    let h = std_handle(STD_INPUT_HANDLE)?;
    let mut buf = vec![INPUT_RECORD::default(); most.clamp(1, RECORDS)];
    let mut n = 0u32;
    let len = u32::try_from(buf.len()).unwrap_or(1);
    // SAFETY: `buf` holds `len` writable records and `n` a writable `u32`;
    // the call writes at most `len` records and the count.
    if unsafe { ReadConsoleInputW(h, buf.as_mut_ptr(), len, &mut n) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let n = usize::try_from(n).unwrap_or(0).min(buf.len());
    for rec in &buf[..n] {
        let kind = u32::from(rec.EventType);
        out.push(if kind == KEY_EVENT {
            // SAFETY: the event type says the union holds a key record;
            // every bit pattern of its plain integer fields is valid.
            let k = unsafe { rec.Event.KeyEvent };
            // SAFETY: both members of the character union are integers
            // over the same two bytes; the wide one is the W call's.
            let unit = unsafe { k.uChar.UnicodeChar };
            ConsoleEvent::Key(KeyRecord {
                down: k.bKeyDown != 0,
                repeat: k.wRepeatCount,
                virtual_key: k.wVirtualKeyCode,
                unit,
                control: k.dwControlKeyState,
            })
        } else if kind == WINDOW_BUFFER_SIZE_EVENT {
            // SAFETY: the event type says the union holds a size record of
            // two integers.
            let s = unsafe { rec.Event.WindowBufferSizeEvent };
            ConsoleEvent::Resize {
                cols: u16::try_from(s.dwSize.X).unwrap_or(0),
                rows: u16::try_from(s.dwSize.Y).unwrap_or(0),
            }
        } else {
            ConsoleEvent::Other
        });
    }
    Ok(())
}

/// A console control event: what stands in for a signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtrlEvent {
    /// Ctrl+C (`CTRL_C_EVENT`).
    C,
    /// Ctrl+Break (`CTRL_BREAK_EVENT`).
    Break,
    /// The console window is closing (`CTRL_CLOSE_EVENT`).
    Close,
    /// The user is signing out (`CTRL_LOGOFF_EVENT`).
    Logoff,
    /// The system is shutting down (`CTRL_SHUTDOWN_EVENT`).
    Shutdown,
}

impl CtrlEvent {
    fn from_raw(kind: u32) -> Option<Self> {
        Some(match kind {
            CTRL_C_EVENT => Self::C,
            CTRL_BREAK_EVENT => Self::Break,
            CTRL_CLOSE_EVENT => Self::Close,
            CTRL_LOGOFF_EVENT => Self::Logoff,
            CTRL_SHUTDOWN_EVENT => Self::Shutdown,
            _ => return None,
        })
    }
}

/// What [`on_ctrl`] calls: `true` when it handled the event (the process
/// goes on), `false` to leave it to the system (which ends the process).
pub type CtrlHook = Box<dyn Fn(CtrlEvent) -> bool + Send + Sync>;

static CTRL_HOOK: Mutex<Option<CtrlHook>> = Mutex::new(None);
static CTRL_INSTALLED: Mutex<bool> = Mutex::new(false);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The routine the system calls on a thread of its own.
unsafe extern "system" fn ctrl_routine(kind: u32) -> BOOL {
    let Some(event) = CtrlEvent::from_raw(kind) else {
        return 0;
    };
    match lock(&CTRL_HOOK).as_ref() {
        Some(f) => BOOL::from(f(event)),
        None => 0,
    }
}

/// Calls `f` for every console control event from now on (replacing the
/// previous hook); the routine is registered once per process.
///
/// # Errors
/// The system refused the routine.
pub fn on_ctrl(f: CtrlHook) -> io::Result<()> {
    *lock(&CTRL_HOOK) = Some(f);
    let mut installed = lock(&CTRL_INSTALLED);
    if !*installed {
        // SAFETY: the routine is a `'static` function of this module with
        // the documented signature; it only reads a static.
        if unsafe { SetConsoleCtrlHandler(Some(ctrl_routine), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        *installed = true;
    }
    Ok(())
}

/// Waits until the process `pid` ends (the client's watch over the
/// process that guards it).
///
/// # Errors
/// The process cannot be opened: it ended already, or it is not ours to
/// watch.
pub fn wait_for_exit(pid: u32) -> io::Result<()> {
    // SAFETY: plain values in; the handle returned, when not NULL, is a new
    // one this function owns.
    let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if h.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `h` is a new, valid process handle owned by no one else;
    // `OwnedHandle` closes it once.
    let owned = unsafe { OwnedHandle::from_raw_handle(h) };
    // SAFETY: `h` stays open while `owned` lives (below).
    let r = unsafe { WaitForSingleObject(h, INFINITE) };
    drop(owned);
    if r == WAIT_OBJECT_0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, the client would keep line editing or echo (keys would wait
    /// for Enter and show twice), or would lose a flag the user had.
    #[test]
    fn raw_modes_turn_on_vt_and_keep_the_other_flags() {
        // A cmd.exe console's usual modes: processed, line, echo, insert,
        // quick edit, extended flags, auto position; output processed and
        // wrapping.
        let cooked = ConsoleModes {
            input: 0x1f7,
            output: 0x3,
        };
        let raw = cooked.raw();
        assert!(raw.vt_input());
        assert!(!raw.line_editing());
        assert_eq!(raw.input & ENABLE_PROCESSED_INPUT, 0);
        assert_eq!(raw.input & ENABLE_QUICK_EDIT_MODE, 0);
        assert_ne!(raw.input & ENABLE_WINDOW_INPUT, 0);
        assert_ne!(raw.input & ENABLE_EXTENDED_FLAGS, 0);
        // Insert mode (0x20) and auto position (0x100) stay.
        assert_eq!(raw.input & 0x120, 0x120);
        assert_eq!(raw.output & 0x3, 0x3, "wrapping stays");
        assert_ne!(raw.output & ENABLE_VIRTUAL_TERMINAL_PROCESSING, 0);
        assert!(cooked.line_editing() && !cooked.vt_input());
        assert_eq!(raw.raw(), raw, "raw twice is raw");
    }

    /// Broken, a window of 120 columns would be read as 119 or 121, or an
    /// odd rectangle would wrap around to a huge size.
    #[test]
    fn the_window_rectangle_is_inclusive() {
        assert_eq!(window_cells(0, 0, 119, 29), (120, 30));
        assert_eq!(window_cells(0, 9000, 79, 9023), (80, 24));
        assert_eq!(window_cells(5, 5, 3, 3), (0, 0));
    }

    /// Broken, an unknown control event would reach the hook as a wrong
    /// one.
    #[test]
    fn control_events_map_one_to_one() {
        assert_eq!(CtrlEvent::from_raw(0), Some(CtrlEvent::C));
        assert_eq!(CtrlEvent::from_raw(1), Some(CtrlEvent::Break));
        assert_eq!(CtrlEvent::from_raw(2), Some(CtrlEvent::Close));
        assert_eq!(CtrlEvent::from_raw(5), Some(CtrlEvent::Logoff));
        assert_eq!(CtrlEvent::from_raw(6), Some(CtrlEvent::Shutdown));
        assert_eq!(CtrlEvent::from_raw(3), None);
    }
}
