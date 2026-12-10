//! Where in a chunk the engine completed what an output capture needs
//! (the host's capture of command output): OSC 133 marks and switches of
//! the screen, with byte offsets into the bytes of one
//! [`Terminal::advance`](super::Terminal::advance) call.
//!
//! Off by default. While off the parser runs exactly as without it. While
//! on, the parser tells the executor, per step of its loop, the offset
//! after the byte it is at and the last offset at which it was in its
//! ground state; the executor records an entry only where it emits a
//! prompt mark or switches the screen. At most [`MAX_CAPTURE_MARKS`] per
//! call; beyond that the call is marked as overflowed.

use crate::grid::{PromptKind, RowId};

/// Most entries recorded for one `advance` call.
pub const MAX_CAPTURE_MARKS: usize = 64;

/// One thing an output capture needs to know, with offsets into the bytes
/// of the `advance` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureMark {
    /// An OSC 133 mark on the primary screen (the same as the
    /// [`Event::PromptMark`](crate::Event::PromptMark) it emitted).
    Prompt {
        /// Mark kind.
        kind: PromptKind,
        /// Row the mark is on.
        row: RowId,
        /// Exit status of a command end.
        exit_code: Option<i32>,
        /// The mark carried the terminal's key (as the event's `signed`).
        signed: bool,
        /// The last offset before the mark's sequence at which the parser
        /// was in its ground state; `None` when that was in an earlier
        /// call.
        before: Option<usize>,
        /// The offset just after the mark's terminator.
        after: usize,
    },
    /// The active screen changed (47, 1047, 1049 set or reset, XTRESTORE
    /// of them, RIS).
    Screen {
        /// The alternate screen is active now.
        alternate: bool,
        /// As for `Prompt`.
        before: Option<usize>,
        /// The offset just after the sequence.
        after: usize,
    },
}

/// The record of one `advance` call.
#[derive(Clone, Debug, Default)]
pub(crate) struct CaptureLog {
    pub on: bool,
    /// The offset after the byte the parser is at.
    pub after: usize,
    /// The last offset in ground state (`usize::MAX`: in an earlier call).
    pub ground: usize,
    pub marks: Vec<CaptureMark>,
    pub overflow: bool,
}

impl CaptureLog {
    /// A new call begins.
    pub fn begin(&mut self) {
        self.marks.clear();
        self.overflow = false;
        self.after = 0;
        self.ground = usize::MAX;
    }

    fn before(&self) -> Option<usize> {
        (self.ground != usize::MAX).then_some(self.ground)
    }

    fn push(&mut self, m: CaptureMark) {
        if self.marks.len() >= MAX_CAPTURE_MARKS {
            self.overflow = true;
        } else {
            self.marks.push(m);
        }
    }

    /// A prompt mark was emitted.
    pub fn prompt(&mut self, kind: PromptKind, row: RowId, exit_code: Option<i32>, signed: bool) {
        if self.on {
            self.push(CaptureMark::Prompt {
                kind,
                row,
                exit_code,
                signed,
                before: self.before(),
                after: self.after,
            });
        }
    }

    /// The active screen changed.
    pub fn screen(&mut self, alternate: bool) {
        if self.on {
            self.push(CaptureMark::Screen {
                alternate,
                before: self.before(),
                after: self.after,
            });
        }
    }
}
