//! Output taps of one pane for plugins (`docs/specs/plugins.md` sections
//! 6.5 and 9.2): completed lines for `output` events and raw bytes for the
//! audit seam's recordings.
//!
//! Cost when nobody listens: the pane's IO thread loads one atomic flag per
//! chunk ([`Tap::active`]) and does nothing else. When a subscriber is
//! attached:
//! - **lines** (two subscribers: the plugin host's, [`Tap::set_lines`],
//!   and the core's own `output.matched` triggers, [`Tap::set_core_lines`];
//!   each receives every line once): after a chunk is parsed, still under the terminal lock, the
//!   rows that the chunk completed (above the cursor's row, on the primary
//!   screen) are read as text, wrapped rows joined into one line, at most
//!   [`MAX_LINES_PER_CHUNK`] lines and [`OUTPUT_LINE_BYTES`] bytes each;
//!   partial lines (the cursor's row) are never delivered. The alternate
//!   screen (full-screen programs) produces no lines. After the lock is
//!   released the lines go to the sink, which must not block (a full sink
//!   drops and counts: [`BoundedOutput`](crate::plugins::BoundedOutput)).
//! - **recording**: the chunk's raw bytes with their running offset;
//!   output only, never input. Handed over after the chunk was parsed and
//!   the terminal lock released, without the terminal's echo of typed keys
//!   (`crate::echo`, [`Tap::record_parts`]).
//! - **capture** (`crate::capture`, plugins spec 26): the chunk's raw bytes
//!   to the pane's [`PaneCapture`], after parsing, with what the engine
//!   recorded for the chunk (marks and screen switches with their offsets,
//!   its ground state at the end); the handle is read under the chunk's
//!   terminal lock hold, so a chunk is followed wholly or not at all. The
//!   echo of typed keys is left out of these bytes too, and the offsets
//!   are moved to match.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::RowId;

use crate::capture::{CaptureHub, EngineView, PaneCapture};
use crate::layout::PaneId;
use crate::plugins::{OUTPUT_LINE_BYTES, OutputSink, RecordSink, clip_to};

/// Most lines one chunk delivers; the rest of such a burst is skipped (our
/// choice; a 64 KiB chunk of short lines is at most a few thousand rows,
/// and a consumer that wants every byte uses a recording).
pub const MAX_LINES_PER_CHUNK: usize = 1024;

/// Most rows scanned for one logical line (a line wrapped over more rows is
/// clipped).
const MAX_ROWS_PER_LINE: u64 = 64;

/// What [`Tap::take_over`] hands to the pane's new engine.
pub(crate) struct TakenOver {
    /// The plugin host's line subscriber.
    pub(crate) lines: Option<Arc<dyn OutputSink>>,
    /// The core's trigger subscriber.
    pub(crate) core_lines: Option<Arc<dyn OutputSink>>,
    /// A recording was on.
    pub(crate) recording: bool,
    /// The recording's offset.
    pub(crate) offset: u64,
}

/// The taps of one pane.
#[derive(Default)]
pub(crate) struct Tap {
    lines_on: AtomicBool,
    record_on: AtomicBool,
    capture_on: AtomicBool,
    inner: Mutex<TapInner>,
}

impl std::fmt::Debug for Tap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tap")
            .field("lines", &self.lines_on.load(Ordering::Relaxed))
            .field("record", &self.record_on.load(Ordering::Relaxed))
            .field("capture", &self.capture_on.load(Ordering::Relaxed))
            .finish()
    }
}

#[derive(Default)]
struct TapInner {
    pane: Option<PaneId>,
    lines: Option<Arc<dyn OutputSink>>,
    /// The core's trigger subscriber (remote-sessions spec 13.3), beside
    /// the plugin host's `lines`.
    core_lines: Option<Arc<dyn OutputSink>>,
    record: Option<Arc<dyn RecordSink>>,
    /// The next row to deliver and the geometry epoch it belongs to.
    next: Option<(u64, RowId)>,
    /// Bytes recorded so far.
    offset: u64,
    /// Capture of command output (plugins spec 26).
    capture: Option<Arc<PaneCapture>>,
    /// The pane has a connection's fact (`PaneLaunch::remote`): its
    /// capture keeps what lies between commands and cuts at Enter while no
    /// marks come (`crate::capture`). Read when capture starts and when an
    /// Enter is typed, never by the reader thread.
    via: bool,
}

fn lock(m: &Mutex<TapInner>) -> std::sync::MutexGuard<'_, TapInner> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Tap {
    /// Whether any tap is on (one atomic load per chunk).
    pub(crate) fn active(&self) -> bool {
        self.lines_on.load(Ordering::Acquire)
            || self.record_on.load(Ordering::Acquire)
            || self.capture_on.load(Ordering::Acquire)
    }

    /// Whether a recording or a capture is on: the taps that the echo of
    /// typed keys is kept out of (`crate::echo`). Line delivery reads the
    /// screen and is not one of them.
    pub(crate) fn records_or_captures(&self) -> bool {
        self.record_on.load(Ordering::Acquire) || self.capture_on.load(Ordering::Acquire)
    }

    /// Starts (with a hub) or stops capture of this pane's output. The
    /// caller holds the terminal lock `t`: the scanner starts from the
    /// engine's state now. Attaching to the hub it is attached to already
    /// keeps the capture as it is. Stopping closes the open segment with
    /// what it has. Returns the pane's capture.
    pub(crate) fn set_capture(
        &self,
        pane: PaneId,
        hub: Option<&Arc<CaptureHub>>,
        t: &mut Terminal,
    ) -> Option<Arc<PaneCapture>> {
        let mut i = lock(&self.inner);
        i.pane = Some(pane);
        match hub {
            Some(hub) => {
                if let Some(c) = &i.capture
                    && Arc::ptr_eq(c.hub(), hub)
                    && !c.ended()
                {
                    return Some(c.clone());
                }
                if let Some(old) = i.capture.take() {
                    old.close();
                }
                let c = PaneCapture::new(pane, hub.clone(), &EngineView::of(t));
                c.set_via(i.via);
                // The engine records where marks and screen switches are.
                t.set_capture(true);
                i.capture = Some(c.clone());
                self.capture_on.store(true, Ordering::Release);
                Some(c)
            }
            None => {
                self.capture_on.store(false, Ordering::Release);
                t.set_capture(false);
                if let Some(old) = i.capture.take() {
                    old.close();
                }
                None
            }
        }
    }

    /// Whether the pane has a connection's fact (`Pane::set_launch`); its
    /// capture follows it from now on.
    pub(crate) fn set_via(&self, via: bool) {
        let mut i = lock(&self.inner);
        i.via = via;
        if let Some(c) = &i.capture {
            c.set_via(via);
        }
    }

    /// An Enter was typed into a pane with a connection's fact: its
    /// capture cuts its slice there while no marks come. Never called for
    /// other panes; does nothing while capture is off.
    pub(crate) fn enter_typed(&self) {
        if !self.capture_on.load(Ordering::Acquire) {
            return;
        }
        let c = lock(&self.inner).capture.clone();
        if let Some(c) = c {
            c.enter_typed();
        }
    }

    /// The pane's capture, read by the reader thread under the chunk's
    /// terminal lock hold.
    pub(crate) fn capture_handle(&self) -> Option<Arc<PaneCapture>> {
        if !self.capture_on.load(Ordering::Acquire) {
            return None;
        }
        lock(&self.inner).capture.clone()
    }

    /// The engine side made capture id `capture` for the C mark on `row`
    /// (plugins spec 26.4). `false` when no segment was bound.
    pub(crate) fn bind_capture(&self, row: RowId, capture: u64) -> bool {
        if !self.capture_on.load(Ordering::Acquire) {
            return false;
        }
        let c = lock(&self.inner).capture.clone();
        c.is_some_and(|c| c.bind(row, capture))
    }

    /// Starts or stops the plugin host's line delivery. Lines start at the
    /// cursor's row as `t` shows it now (earlier output is never
    /// replayed); the caller holds the terminal lock, so no chunk is
    /// parsed in between. The core's subscriber ([`Tap::set_core_lines`])
    /// is untouched.
    pub(crate) fn set_lines(&self, pane: PaneId, sink: Option<Arc<dyn OutputSink>>, t: &Terminal) {
        let mut i = lock(&self.inner);
        Self::start_lines(&mut i, pane, t);
        i.lines = sink;
        self.update_lines_on(&i);
    }

    /// Starts or stops the core's own line delivery (the GUI's local
    /// `output.matched` triggers, remote-sessions spec 13.3), beside the
    /// plugin host's ([`Tap::set_lines`]), which it never replaces.
    pub(crate) fn set_core_lines(
        &self,
        pane: PaneId,
        sink: Option<Arc<dyn OutputSink>>,
        t: &Terminal,
    ) {
        let mut i = lock(&self.inner);
        Self::start_lines(&mut i, pane, t);
        i.core_lines = sink;
        self.update_lines_on(&i);
    }

    /// When no line subscriber is on yet, lines start at the cursor's row
    /// now. While one is, its position stays (the other then sees at most
    /// the line the cursor is still on, when it completes).
    fn start_lines(i: &mut TapInner, pane: PaneId, t: &Terminal) {
        i.pane = Some(pane);
        if i.lines.is_none() && i.core_lines.is_none() {
            let g = t.grid();
            i.next = std::ptr::eq(g, t.primary_grid())
                .then(|| (g.geometry_epoch(), g.active_row_id(t.cursor().row)));
        }
    }

    fn update_lines_on(&self, i: &TapInner) {
        self.lines_on.store(
            i.lines.is_some() || i.core_lines.is_some(),
            Ordering::Release,
        );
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
    /// arrived, or ended): takes this tap's line sinks (both subscribers)
    /// and whether it records, and the recording's offset, without ending
    /// the recording. This tap delivers nothing afterwards.
    pub(crate) fn take_over(&self) -> TakenOver {
        let mut i = lock(&self.inner);
        self.lines_on.store(false, Ordering::Release);
        self.record_on.store(false, Ordering::Release);
        self.capture_on.store(false, Ordering::Release);
        // Capture does not follow a pane to its new engine: the segment
        // in flight ends as a loss (plugins spec 26.5).
        if let Some(c) = i.capture.take() {
            c.abandon();
        }
        let recording = i.record.take().is_some();
        TakenOver {
            lines: i.lines.take(),
            core_lines: i.core_lines.take(),
            recording,
            offset: i.offset,
        }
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
        i.core_lines = None;
        self.lines_on.store(false, Ordering::Release);
        self.record_on.store(false, Ordering::Release);
        self.capture_on.store(false, Ordering::Release);
        if let Some(c) = i.capture.take() {
            c.close();
        }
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

    /// Raw bytes of one chunk without the byte ranges `holes` (the
    /// terminal's echo of typed keys, `crate::echo`): the kept bytes are
    /// recorded, and the running offset counts kept bytes only. With no
    /// holes this is [`Tap::record`]. `holes` are in order, do not
    /// overlap and lie inside `bytes`; a range that does not is ignored.
    pub(crate) fn record_parts(&self, bytes: &[u8], holes: &[std::ops::Range<usize>]) {
        if holes.is_empty() {
            self.record(bytes);
            return;
        }
        if !self.record_on.load(Ordering::Acquire) {
            return;
        }
        let mut kept = Vec::with_capacity(bytes.len());
        let mut at = 0;
        for h in holes {
            if h.start < at || h.end < h.start || h.end > bytes.len() {
                continue;
            }
            kept.extend_from_slice(&bytes[at..h.start]);
            at = h.end;
        }
        kept.extend_from_slice(&bytes[at..]);
        if !kept.is_empty() {
            self.record(&kept);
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
        if i.lines.is_none() && i.core_lines.is_none() {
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
        let (pane, sinks) = {
            let i = lock(&self.inner);
            (i.pane, [i.lines.clone(), i.core_lines.clone()])
        };
        let Some(pane) = pane else {
            return;
        };
        for sink in sinks.into_iter().flatten() {
            if !lines.is_empty() {
                sink.lines(pane, lines);
            }
            if *skipped > 0 {
                sink.lost(pane, *skipped);
            }
        }
    }
}
