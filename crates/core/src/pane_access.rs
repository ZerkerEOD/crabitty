//! The core's [`PaneAccess`] (`docs/specs/plugins.md` sections 6.4, 9.2):
//! what plugin threads may know about panes and read from them.
//!
//! - [`PaneAccess::panes`] reads a snapshot the UI thread publishes when a
//!   window's panes, titles, directories, sizes or focus change (an `Arc`
//!   swap per window), so plugin threads never touch a `TerminalWindow`.
//!   The foreground program's name is looked up on the calling (plugin)
//!   thread.
//! - [`PaneAccess::read_rows`] takes the pane's terminal lock in the same
//!   bounded batches as search (daily-driver spec 5.2: at most
//!   [`BATCH_ROWS`](crate::search::BATCH_ROWS) rows and
//!   [`BATCH_CELLS`](crate::search::BATCH_CELLS) cells per hold), at most
//!   [`MAX_READ_ROWS`] rows and [`MAX_READ_BYTES`] per call.
//! - [`PaneAccess::subscribe_output`] and [`PaneAccess::record_output`]
//!   switch the pane's IO-thread taps (`crate::tap`).
//!
//! Every text a plugin receives here is program output: untrusted, passed
//! as data.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use hermitty_vt_core::Terminal;
use hermitty_vt_core::grid::RowId;

use crate::layout::{PaneId, WindowId};
use crate::plugins::{OutputSink, PaneAccess, PaneAccessError, PaneSnapshot, RecordSink, clip_to};
use crate::tap::Tap;

/// Most rows one [`PaneAccess::read_rows`] call reads (spec 6.4).
pub const MAX_READ_ROWS: u32 = 1000;
/// Most bytes one call returns (spec 6.4).
pub const MAX_READ_BYTES: usize = 1 << 20;

/// What the registry keeps of a pane for plugin threads.
#[derive(Clone)]
pub(crate) struct PaneHandle {
    pub(crate) terminal: Arc<Mutex<Terminal>>,
    pub(crate) tap: Arc<Tap>,
    pub(crate) pid: Option<u32>,
}

/// The panes of every window of the process, as plugin threads see them.
#[derive(Default)]
pub struct PaneRegistry {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    windows: HashMap<WindowId, Arc<Vec<PaneSnapshot>>>,
    handles: HashMap<PaneId, (WindowId, PaneHandle)>,
}

impl std::fmt::Debug for PaneRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let i = self.lock();
        f.debug_struct("PaneRegistry")
            .field("windows", &i.windows.len())
            .field("panes", &i.handles.len())
            .finish()
    }
}

impl PaneRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The UI thread publishes one window's panes (its whole set: panes
    /// missing from `panes` are gone, and their taps end).
    pub(crate) fn publish(
        &self,
        window: WindowId,
        snapshot: Vec<PaneSnapshot>,
        handles: Vec<(PaneId, PaneHandle)>,
    ) {
        let gone: Vec<Arc<Tap>> = {
            let mut i = self.lock();
            let keep: std::collections::HashSet<PaneId> = handles.iter().map(|(p, _)| *p).collect();
            let gone_ids: Vec<PaneId> = i
                .handles
                .iter()
                .filter(|(p, (w, _))| *w == window && !keep.contains(p))
                .map(|(p, _)| *p)
                .collect();
            let gone = gone_ids
                .iter()
                .filter_map(|p| i.handles.remove(p).map(|(_, h)| h.tap))
                .collect();
            for (p, h) in handles {
                i.handles.insert(p, (window, h));
            }
            i.windows.insert(window, Arc::new(snapshot));
            gone
        };
        for t in gone {
            t.close();
        }
    }

    /// A window closed: its panes are gone.
    pub(crate) fn remove_window(&self, window: WindowId) {
        self.publish(window, Vec::new(), Vec::new());
        self.lock().windows.remove(&window);
    }

    /// The window a pane belongs to now.
    pub(crate) fn window_of(&self, pane: PaneId) -> Option<WindowId> {
        self.lock().handles.get(&pane).map(|(w, _)| *w)
    }

    fn handle(&self, pane: PaneId) -> Option<PaneHandle> {
        self.lock().handles.get(&pane).map(|(_, h)| h.clone())
    }
}

impl PaneAccess for PaneRegistry {
    fn panes(&self) -> Vec<PaneSnapshot> {
        let (lists, pids) = {
            let i = self.lock();
            let lists: Vec<Arc<Vec<PaneSnapshot>>> = i.windows.values().cloned().collect();
            let pids: HashMap<PaneId, Option<u32>> =
                i.handles.iter().map(|(p, (_, h))| (*p, h.pid)).collect();
            (lists, pids)
        };
        let mut out: Vec<PaneSnapshot> = lists.iter().flat_map(|l| l.iter().cloned()).collect();
        out.sort_by_key(|p| (p.window, p.pane));
        for p in &mut out {
            if p.foreground.is_none()
                && let Some(Some(pid)) = pids.get(&p.pane)
            {
                p.foreground = crate::pane::proc_info::foreground_name(*pid);
            }
        }
        out
    }

    fn read_rows(
        &self,
        pane: PaneId,
        start: u32,
        count: u32,
        max_bytes: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        if count > MAX_READ_ROWS {
            return Err(PaneAccessError::TooLarge);
        }
        let h = self.handle(pane).ok_or(PaneAccessError::Gone)?;
        Ok(read_rows_of(
            &h.terminal,
            start,
            count,
            max_bytes.min(MAX_READ_BYTES),
        ))
    }

    fn subscribe_output(&self, pane: PaneId, sink: Option<Arc<dyn OutputSink>>) -> bool {
        match self.handle(pane) {
            Some(h) => {
                let t = h
                    .terminal
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                h.tap.set_lines(pane, sink, &t);
                true
            }
            None => false,
        }
    }

    fn record_output(&self, pane: PaneId, sink: Option<Arc<dyn RecordSink>>) -> bool {
        match self.handle(pane) {
            Some(h) => {
                h.tap.set_record(pane, sink);
                true
            }
            None => false,
        }
    }
}

/// The command line between the last `OSC 133 ; B` mark on row `b` and
/// the last `; C` mark on row `c` (plugins spec 6.5): the cells from B's
/// column to C's, rows joined (a wrapped row continues the line, other
/// rows add a line break), trailing blanks trimmed, clipped to
/// [`MAX_COMMAND_LINE`](crate::instance::MAX_COMMAND_LINE) bytes. `None`
/// when a mark or row is missing (evicted, a resize renumbered rows) or
/// the span is over 64 rows.
pub(crate) fn command_line(t: &Terminal, b: RowId, c: RowId) -> Option<String> {
    use hermitty_vt_core::grid::PromptKind;
    const MAX_ROWS: u64 = 64;
    let max = crate::instance::MAX_COMMAND_LINE;
    if c.0 < b.0 || c.0 - b.0 > MAX_ROWS {
        return None;
    }
    let g = t.grid();
    let col_of = |r: RowId, k: PromptKind| {
        g.row_by_id(r)?
            .row()
            .prompt_marks()
            .iter()
            .rev()
            .find(|m| m.kind == k)
            .map(|m| m.col)
    };
    let b_col = col_of(b, PromptKind::CommandStart)?;
    let c_col = col_of(c, PromptKind::OutputStart)?;
    let mut out = String::new();
    for r in b.0..=c.0 {
        let row = g.row_by_id(RowId(r))?;
        let from = if r == b.0 { b_col } else { 0 };
        let to = if r == c.0 { c_col } else { row.cols() };
        let mut seg = String::new();
        for col in from..to.min(row.cols()) {
            if let Some(cell) = row.cell(col) {
                if cell.is_spacer() {
                    continue;
                }
                if cell.cell().is_empty() {
                    seg.push(' ');
                } else {
                    cell.write_text(&mut seg);
                }
            }
        }
        if r < c.0 && row.wrapped() {
            out.push_str(&seg);
        } else {
            out.push_str(seg.trim_end_matches(' '));
            if r < c.0 {
                out.push('\n');
            }
        }
        if out.len() > max {
            break;
        }
    }
    let line = out.trim_end_matches(['\n', ' ']);
    Some(clip_to(line, max))
}

/// `count` rows ending `start` rows above the screen's last row, oldest
/// first, wrapped rows joined into one line, trailing blanks trimmed, at
/// most `max_bytes` in total (the last line clipped). The lock is taken per
/// batch; rows evicted or renumbered (a resize) between batches end the
/// read early.
pub(crate) fn read_rows_of(
    terminal: &Mutex<Terminal>,
    start: u32,
    count: u32,
    max_bytes: usize,
) -> Vec<String> {
    let lock = || {
        terminal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let (first, last, epoch, cols) = {
        let t = lock();
        let g = t.grid();
        let bottom = g.active_row_id(t.size().rows.saturating_sub(1)).0;
        let last = bottom.saturating_sub(u64::from(start));
        let first = (last + 1)
            .saturating_sub(u64::from(count))
            .max(g.oldest_row_id().0);
        (
            first,
            last,
            g.geometry_epoch(),
            usize::from(t.size().cols).max(1),
        )
    };
    let mut out = Vec::new();
    if count == 0 || last < first {
        return out;
    }
    let per_batch = (crate::search::BATCH_CELLS / cols).clamp(1, crate::search::BATCH_ROWS) as u64;
    let mut bytes = 0usize;
    let mut line = String::new();
    let mut row = first;
    'batches: while row <= last {
        let t = lock();
        let g = t.grid();
        if g.geometry_epoch() != epoch {
            break;
        }
        let end = (row + per_batch - 1).min(last);
        while row <= end {
            let Some(r) = g.row_by_id(RowId(row)) else {
                break 'batches;
            };
            line.push_str(&r.text());
            row += 1;
            if r.wrapped() && row <= last {
                continue;
            }
            let text = line.trim_end_matches(' ');
            let room = max_bytes.saturating_sub(bytes);
            let clipped = clip_to(text, room);
            bytes += clipped.len();
            let full = clipped.len() < text.len();
            out.push(clipped);
            line.clear();
            if full || bytes >= max_bytes {
                break 'batches;
            }
        }
    }
    out
}
