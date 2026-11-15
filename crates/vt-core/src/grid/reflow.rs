//! Resize: truncate-and-pad for the alternate screen, reflow for the primary
//! (spec section 6, "Resize and reflow").

use super::ops::Anchor;
use super::{Grid, Row, Size};

impl Grid {
    /// Puts the ring in logical order (`top == 0`).
    pub(super) fn linearize(&mut self) {
        let t = self.top;
        self.active.rotate_left(t);
        self.top = 0;
    }

    /// Alternate screen (never reflows):
    /// - width: every row is cut or padded; a wide character whose spacer
    ///   would fall outside becomes a blank; wrap flags are cleared;
    /// - height: rows are removed from, or blank rows added at, the bottom;
    ///   if the cursor row would fall outside, rows are removed from the top
    ///   instead, as many as needed; nothing goes to scrollback;
    /// - anchors move with their rows and are clamped by the caller.
    pub(super) fn resize_truncate(&mut self, size: Size, anchors: &mut [Anchor]) {
        self.linearize();
        if size.cols != self.size.cols {
            for r in &mut self.active {
                r.truncate_or_pad(size.cols);
                r.set_wrapped(false);
            }
        }
        let old_rows = self.active.len();
        let new_rows = usize::from(size.rows);
        if new_rows < old_rows {
            let cursor = anchors.first().map_or(0, |a| usize::from(a.row));
            let from_top = (cursor + 1)
                .saturating_sub(new_rows)
                .min(old_rows - new_rows);
            self.active.drain(..from_top);
            self.active.truncate(new_rows);
            for a in anchors.iter_mut() {
                a.row = a.row.saturating_sub(from_top as u16);
            }
        } else {
            self.active.resize_with(new_rows, || Row::new(size.cols));
        }
        self.active.shrink_to_fit();
    }

    /// Primary screen. Interim (milestone G1): truncate and pad like the
    /// alternate screen; rows removed from the top go to scrollback.
    pub(super) fn resize_reflow(&mut self, size: Size, anchors: &mut [Anchor]) {
        self.linearize();
        let old_rows = self.active.len();
        let new_rows = usize::from(size.rows);
        if new_rows < old_rows {
            let cursor = anchors.first().map_or(0, |a| usize::from(a.row));
            let from_top = (cursor + 1)
                .saturating_sub(new_rows)
                .min(old_rows - new_rows);
            let moved: Vec<Row> = self.active.drain(..from_top).collect();
            for r in moved {
                let _ = self.push_history(r);
            }
            for a in anchors.iter_mut() {
                a.row = a.row.saturating_sub(from_top as u16);
            }
        }
        self.resize_truncate(size, anchors);
        for r in &mut self.history {
            r.truncate_or_pad(size.cols);
        }
        self.history_bytes = self.history.iter().map(Self::history_row_cost).sum();
        let _ = self.enforce_history_caps();
    }
}
