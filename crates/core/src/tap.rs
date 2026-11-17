//! Output taps of one pane for plugins (`docs/specs/plugins.md` sections
//! 6.5 and 9.2): completed lines for `output` events and raw bytes for the
//! audit seam's recordings.
//!
//! Cost when nobody listens: the pane's IO thread loads one atomic flag per
//! chunk ([`Tap::active`]) and does nothing else. When a subscriber is
//! attached:
//! - **lines**: after a chunk is parsed, still under the terminal lock, the
//!   rows that the chunk completed (above the cursor's row, on the primary
//!   screen) are read as text, wrapped rows joined into one line, at most
//!   [`MAX_LINES_PER_CHUNK`] lines and [`OUTPUT_LINE_BYTES`] bytes each;
//!   partial lines (the cursor's row) are never delivered. The alternate
//!   screen (full-screen programs) produces no lines. After the lock is
//!   released the lines go to the sink, which must not block (a full sink
//!   drops and counts: [`BoundedOutput`](crate::plugins::BoundedOutput)).
//! - **recording**: the chunk's raw bytes, before parsing, with their
//!   running offset; output only, never input.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use hermitty_vt_core::Terminal;
use hermitty_vt_core::grid::RowId;

use crate::layout::PaneId;
use crate::plugins::{OUTPUT_LINE_BYTES, OutputSink, RecordSink, clip_to};

/// Most lines one chunk delivers; the rest of such a burst is skipped (our
/// choice; a 64 KiB chunk of short lines is at most a few thousand rows,
/// and a consumer that wants every byte uses a recording).
pub const MAX_LINES_PER_CHUNK: usize = 1024;

/// Most rows scanned for one logical line (a line wrapped over more rows is
/// clipped).
const MAX_ROWS_PER_LINE: u64 = 64;

/// The taps of one pane.
#[derive(Default)]
pub(crate) struct Tap {
    lines_on: AtomicBool,
    record_on: AtomicBool,
    inner: Mutex<TapInner>,
}

impl std::fmt::Debug for Tap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tap")
            .field("lines", &self.lines_on.load(Ordering::Relaxed))
            .field("record", &self.record_on.load(Ordering::Relaxed))
            .finish()
    }
}

#[derive(Default)]
struct TapInner {
    pane: Option<PaneId>,
    lines: Option<Arc<dyn OutputSink>>,
    record: Option<Arc<dyn RecordSink>>,
    /// The next row to deliver and the geometry epoch it belongs to.
    next: Option<(u64, RowId)>,
    /// Bytes recorded so far.
    offset: u64,
}

fn lock(m: &Mutex<TapInner>) -> std::sync::MutexGuard<'_, TapInner> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Tap {
    /// Whether any tap is on (one atomic load per chunk).
    pub(crate) fn active(&self) -> bool {
        self.lines_on.load(Ordering::Acquire) || self.record_on.load(Ordering::Acquire)
    }

    /// Starts or stops line delivery. Lines start at the cursor's row as
    /// `t` shows it now (earlier output is never replayed); the caller
    /// holds the terminal lock, so no chunk is parsed in between.
    pub(crate) fn set_lines(&self, pane: PaneId, sink: Option<Arc<dyn OutputSink>>, t: &Terminal) {
        let mut i = lock(&self.inner);
        i.pane = Some(pane);
        let g = t.grid();
        i.next = std::ptr::eq(g, t.primary_grid())
            .then(|| (g.geometry_epoch(), g.active_row_id(t.cursor().row)));
        self.lines_on.store(sink.is_some(), Ordering::Release);
        i.lines = sink;
    }

    /// Starts or stops recording; the offset restarts at 0 for a new
    /// recording.
    pub(crate) fn set_record(&self, pane: PaneId, sink: Option<Arc<dyn RecordSink>>) {
        let mut i = lock(&self.inner);
        i.pane = Some(pane);
        if let Some(old) = i.record.take() {
            old.ended(pane, i.offset);
        }
        i.offset = 0;
        self.record_on.store(sink.is_some(), Ordering::Release);
        i.record = sink;
    }

    /// The pane's engine is being replaced (a session pane's mirror
    /// arrived, or ended): takes this tap's line sink and whether it
    /// records, and the recording's offset, without ending the recording.
    /// This tap delivers nothing afterwards.
    pub(crate) fn take_over(&self) -> (Option<Arc<dyn OutputSink>>, bool, u64) {
        let mut i = lock(&self.inner);
        self.lines_on.store(false, Ordering::Release);
        self.record_on.store(false, Ordering::Release);
        let recording = i.record.take().is_some();
        (i.lines.take(), recording, i.offset)
    }

    /// Continues a recording handed over from the pane's previous engine
    /// ([`Tap::take_over`]) at `offset`.
    pub(crate) fn continue_record(&self, pane: PaneId, sink: Arc<dyn RecordSink>, offset: u64) {
        let mut i = lock(&self.inner);
        i.pane = Some(pane);
        i.offset = offset;
        i.record = Some(sink);
        self.record_on.store(true, Ordering::Release);
    }

    /// The pane is gone: every tap ends.
    pub(crate) fn close(&self) {
        let mut i = lock(&self.inner);
        if let (Some(pane), Some(r)) = (i.pane, i.record.take()) {
            r.ended(pane, i.offset);
        }
        i.lines = None;
        self.lines_on.store(false, Ordering::Release);
        self.record_on.store(false, Ordering::Release);
    }

    /// Raw bytes of one chunk, before parsing (recording).
    pub(crate) fn record(&self, bytes: &[u8]) {
        if !self.record_on.load(Ordering::Acquire) {
            return;
        }
        let (pane, sink, offset) = {
            let mut i = lock(&self.inner);
            let Some(sink) = i.record.clone() else {
                return;
            };
            let offset = i.offset;
            i.offset += bytes.len() as u64;
            (i.pane, sink, offset)
        };
        if let Some(pane) = pane {
            sink.bytes(pane, offset, bytes);
        }
    }

    /// The lines this chunk completed, read under the terminal lock the
    /// caller holds, and the number of completed rows skipped unread (a
    /// burst over [`MAX_LINES_PER_CHUNK`], rows evicted from the
    /// scrollback before they were read). Empty unless line delivery is
    /// on.
    pub(crate) fn collect(&self, t: &Terminal) -> (Vec<String>, u64) {
        if !self.lines_on.load(Ordering::Acquire) {
            return (Vec::new(), 0);
        }
        let mut i = lock(&self.inner);
        if i.lines.is_none() {
            return (Vec::new(), 0);
        }
        let grid = t.grid();
        // The alternate screen: no lines, and resume at the cursor after.
        if !std::ptr::eq(grid, t.primary_grid()) {
            i.next = None;
            return (Vec::new(), 0);
        }
        let epoch = grid.geometry_epoch();
        let cursor_row = grid.active_row_id(t.cursor().row).0;
        let oldest = grid.oldest_row_id().0;
        let mut skipped = 0;
        let start = match i.next {
            Some((e, r)) if e == epoch => {
                skipped += oldest.saturating_sub(r.0);
                r.0.max(oldest)
            }
            // First chunk, or a resize renumbered rows: start fresh.
            _ => {
                i.next = Some((epoch, RowId(cursor_row)));
                return (Vec::new(), 0);
            }
        };
        // Only whole logical lines: stop at the last row before the cursor
        // that does not wrap into the next.
        let mut out = Vec::new();
        let mut row = start;
        while row < cursor_row && out.len() < MAX_LINES_PER_CHUNK {
            let mut line = String::new();
            let mut r = row;
            let mut complete = false;
            while r < cursor_row && r - row < MAX_ROWS_PER_LINE {
                let Some(rr) = grid.row_by_id(RowId(r)) else {
                    break;
                };
                if line.len() < OUTPUT_LINE_BYTES {
                    line.push_str(&rr.text());
                }
                r += 1;
                if !rr.wrapped() {
                    complete = true;
                    break;
                }
            }
            if !complete && r - row < MAX_ROWS_PER_LINE {
                // The line continues on the cursor's row: not finished yet.
                break;
            }
            let trimmed = line.trim_end_matches(' ');
            out.push(clip_to(trimmed, OUTPUT_LINE_BYTES));
            row = r;
        }
        if out.len() >= MAX_LINES_PER_CHUNK {
            // A burst larger than one delivery: the rest is skipped and
            // counted (rows, an upper bound of the lines).
            skipped += cursor_row.saturating_sub(row);
            row = cursor_row;
        }
        i.next = Some((epoch, RowId(row)));
        (out, skipped)
    }

    /// Hands what [`collect`](Self::collect) found under the lock to the
    /// sink (after unlocking).
    pub(crate) fn deliver(&self, (lines, skipped): &(Vec<String>, u64)) {
        if lines.is_empty() && *skipped == 0 {
            return;
        }
        let (pane, sink) = {
            let i = lock(&self.inner);
            (i.pane, i.lines.clone())
        };
        if let (Some(pane), Some(sink)) = (pane, sink) {
            if !lines.is_empty() {
                sink.lines(pane, lines);
            }
            if *skipped > 0 {
                sink.lost(pane, *skipped);
            }
        }
    }
}
