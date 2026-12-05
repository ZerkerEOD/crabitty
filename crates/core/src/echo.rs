//! The terminal's echo of typed keys, kept out of what plugins record
//! (recordings and stored command output). The screen still shows it.
//!
//! On Linux and macOS the terminal echoes a key when it arrives, not when
//! a program reads it, so keys typed ahead of a password prompt are
//! echoed while echo is still on. The pane's writer tells an
//! [`EchoLedger`] what it wrote, with the terminal's echo settings before
//! and after the write and the output position from which its echo can
//! appear ([`EchoLedger::written`]); the reader tells it how much output
//! it read ([`EchoLedger::read`]); and before a chunk of output reaches
//! the recording and capture taps, [`EchoLedger::holes`] names the byte
//! ranges of that chunk that are the echo, which are left out. A line a
//! shell reads with echo on (between the prompt marks that frame a
//! command line) is kept. Windows echoes only inside a line-mode read, so
//! nothing is marked there.
//!
//! The switch is process-wide ([`set_hidden`], the setting
//! `[plugins] hide_typed_echo`), so that no plugin can turn it off for
//! itself.
//!
//! Not built yet: the ledger never asks to be told anything
//! ([`EchoLedger::wanted`] is false) and names no holes.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crabitty_pty::EchoModes;

/// The setting, on by default as `[plugins] hide_typed_echo` is.
static HIDDEN: AtomicBool = AtomicBool::new(true);

/// Turns leaving the echo out on or off for every pane of this process
/// (the setting `[plugins] hide_typed_echo`). Takes effect at the next
/// write and the next chunk.
pub fn set_hidden(on: bool) {
    HIDDEN.store(on, Ordering::Release);
}

/// Whether the echo is left out ([`set_hidden`]).
#[must_use]
pub fn hidden() -> bool {
    HIDDEN.load(Ordering::Acquire)
}

/// Where the shell's prompt marks (OSC 133) say the output stream is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// No mark seen yet, or the pane has no shell integration.
    #[default]
    Unknown,
    /// After the prompt started (`A`) and before the command line (`B`).
    Prompt,
    /// The command line (after `B`, before `C`): echo here is kept.
    CommandLine,
    /// A command's output (after `C`, before `D`).
    Output,
    /// After a command ended (`D`) and before the next prompt.
    Ended,
}

/// One prompt mark (OSC 133) in a chunk of output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptMark {
    /// `A`: the prompt starts.
    PromptStart,
    /// `B`: the command line starts.
    CommandStart,
    /// `C`: the command's output starts.
    OutputStart,
    /// `D`: the command ended.
    CommandEnd,
}

/// What one pane expects to come back as echo, and where.
#[derive(Debug, Default)]
pub struct EchoLedger {
    // r6: E2 fills this
    _expected: (),
}

impl EchoLedger {
    /// An empty ledger.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the writer should read the echo settings and the output
    /// position around its writes: only while the echo is left out
    /// ([`hidden`]) and `taps_active` (a recording or capture is on).
    #[must_use]
    pub fn wanted(&self, taps_active: bool) -> bool {
        // r6: E2 fills this
        let _ = taps_active;
        false
    }

    /// The writer wrote `bytes` to the program. `before` and `after` are
    /// the terminal's echo settings read just before and just after the
    /// write (`None` where they could not be read); `anchor` is the
    /// earliest output position at which this write's echo can appear
    /// (the bytes read so far plus the bytes waiting to be read, read in
    /// that order); `now` is when the write ended.
    pub fn written(
        &mut self,
        bytes: &[u8],
        before: Option<EchoModes>,
        after: Option<EchoModes>,
        anchor: u64,
        now: Instant,
    ) {
        // r6: E2 fills this
        let _ = (bytes, before, after, anchor, now);
    }

    /// The reader read `n` more bytes of output.
    pub fn read(&mut self, n: usize) {
        // r6: E2 fills this
        let _ = n;
    }

    /// The byte ranges of `chunk` that are echo to leave out, appended to
    /// `out` in order and without overlaps. `pos` is the output position
    /// of the chunk's first byte; `phase` where the prompt marks said the
    /// stream was at the chunk's start; `marks` the marks inside the
    /// chunk, in order; `now` when the chunk was read. Expectations that
    /// waited too long are dropped here.
    pub fn holes(
        &mut self,
        chunk: &[u8],
        pos: u64,
        phase: Phase,
        marks: &[PromptMark],
        now: Instant,
        out: &mut Vec<Range<usize>>,
    ) {
        // r6: E2 fills this
        let _ = (chunk, pos, phase, marks, now, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows the not-yet-built ledger asking the writer for
    /// work or removing bytes from a recording.
    #[test]
    fn the_ledger_asks_for_nothing_and_names_no_holes() {
        let mut l = EchoLedger::new();
        assert!(!l.wanted(true));
        l.written(b"secret\n", None, None, 0, Instant::now());
        l.read(7);
        let mut holes = Vec::new();
        l.holes(
            b"secret\r\n",
            0,
            Phase::Unknown,
            &[],
            Instant::now(),
            &mut holes,
        );
        assert!(holes.is_empty());
    }
}
