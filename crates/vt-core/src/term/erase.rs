//! Erasing, insertion, deletion and scrolling. Owned by WP-term-a.
//!
//! Erased and inserted cells take the pen's background colour (BCE, spec
//! "Styles"). Erasing functions clear the DEC last-column flag (DEC STD 070
//! section 5.5: the flag is reset by any function other than a graphic
//! character that changes the cursor position or the line it is on).
//! Wide-character integrity at the edges is the grid's job (`grid/ops.rs`).

use super::TermState;
use crate::grid::ops::Region;
use crate::parser::Csi;

impl TermState {
    /// ED / DECSED body (ECMA-48 8.3.39; DEC STD 070 DECSED): 0 cursor to
    /// end, 1 start to cursor (inclusive), 2 everything, 3 (xterm) the
    /// scrollback only. Unknown values do nothing. Margins do not apply.
    fn erase_display(&mut self, mode: u16, selective: bool) {
        let (row, col) = (self.cursor.row, self.cursor.col);
        let (rows, cols) = (self.rows(), self.cols());
        match mode {
            0 => {
                let st = self.erase_style_id();
                let g = self.grid_mut();
                g.erase(row, col..cols, st, selective);
                g.erase_rows(row + 1..rows, st, selective);
            }
            1 => {
                let st = self.erase_style_id();
                let g = self.grid_mut();
                g.erase_rows(0..row, st, selective);
                g.erase(row, 0..col + 1, st, selective);
            }
            2 => {
                let st = self.erase_style_id();
                self.grid_mut().erase_rows(0..rows, st, selective);
            }
            3 if !selective => {
                // xterm ctlseqs "Erase Saved Lines": scrollback only.
                self.grid_mut().clear_history();
                return;
            }
            _ => return,
        }
        self.cursor.pending_wrap = false;
    }

    /// EL / DECSEL body (ECMA-48 8.3.41): 0 to end, 1 from start, 2 whole.
    fn erase_line(&mut self, mode: u16, selective: bool) {
        let (row, col) = (self.cursor.row, self.cursor.col);
        let range = match mode {
            0 => col..self.cols(),
            1 => 0..col + 1,
            2 => 0..self.cols(),
            _ => return,
        };
        let st = self.erase_style_id();
        self.grid_mut().erase(row, range, st, selective);
        self.cursor.pending_wrap = false;
    }

    /// ED (ECMA-48 8.3.39), including xterm's `CSI 3 J`.
    pub(super) fn ed(&mut self, csi: &Csi<'_>) {
        self.erase_display(csi.params.get(0).unwrap_or(0), false);
    }

    /// EL (ECMA-48 8.3.41).
    pub(super) fn el(&mut self, csi: &Csi<'_>) {
        self.erase_line(csi.params.get(0).unwrap_or(0), false);
    }

    /// DECSED (`CSI ? Ps J`): as ED, keeping cells protected by DECSCA.
    pub(super) fn decsed(&mut self, csi: &Csi<'_>) {
        self.erase_display(csi.params.get(0).unwrap_or(0), true);
    }

    /// DECSEL (`CSI ? Ps K`): as EL, keeping protected cells.
    pub(super) fn decsel(&mut self, csi: &Csi<'_>) {
        self.erase_line(csi.params.get(0).unwrap_or(0), true);
    }

    /// ECH (ECMA-48 8.3.38): erase n cells from the cursor, not past the
    /// end of the line; the cursor does not move. Margins do not apply.
    pub(super) fn ech(&mut self, csi: &Csi<'_>) {
        let n = csi.params.nonzero_or(0, 1);
        let (row, col) = (self.cursor.row, self.cursor.col);
        let end = col.saturating_add(n).min(self.cols());
        let st = self.erase_style_id();
        self.grid_mut().erase(row, col..end, st, false);
        self.cursor.pending_wrap = false;
    }

    /// ICH (ECMA-48 8.3.64): insert n blanks at the cursor, shifting to the
    /// right margin. Ignored when the cursor is outside the left/right
    /// margins (VT510, DECSLRM).
    pub(super) fn ich(&mut self, csi: &Csi<'_>) {
        let r = self.region();
        if !self.in_hmargins(&r) {
            return;
        }
        let n = csi.params.nonzero_or(0, 1);
        let (row, col) = (self.cursor.row, self.cursor.col);
        let st = self.erase_style_id();
        self.grid_mut().insert_blanks(row, col, r.right, n, st);
        self.cursor.pending_wrap = false;
    }

    /// DCH (ECMA-48 8.3.26): delete n cells at the cursor, pulling in blanks
    /// at the right margin. Ignored outside the left/right margins.
    pub(super) fn dch(&mut self, csi: &Csi<'_>) {
        let r = self.region();
        if !self.in_hmargins(&r) {
            return;
        }
        let n = csi.params.nonzero_or(0, 1);
        let (row, col) = (self.cursor.row, self.cursor.col);
        let st = self.erase_style_id();
        self.grid_mut().delete_cells(row, col, r.right, n, st);
        self.cursor.pending_wrap = false;
    }

    /// The region from the cursor row to the bottom margin, for IL and DL;
    /// `None` when the cursor is outside the scrolling region (VT510: IL and
    /// DL have no effect there).
    fn lines_region(&self) -> Option<Region> {
        let r = self.region();
        (self.in_vmargins(&r) && self.in_hmargins(&r)).then_some(Region {
            top: self.cursor.row,
            ..r
        })
    }

    /// IL (ECMA-48 8.3.67): insert n blank lines at the cursor row inside
    /// the scrolling region; the cursor moves to the left margin (VT510 IL).
    pub(super) fn il(&mut self, csi: &Csi<'_>) {
        let Some(reg) = self.lines_region() else {
            return;
        };
        let n = csi.params.nonzero_or(0, 1);
        let st = self.erase_style_id();
        self.grid_mut().insert_lines(reg, n, st);
        let row = self.cursor.row;
        self.set_pos(row, reg.left);
    }

    /// DL (ECMA-48 8.3.32): delete n lines at the cursor row inside the
    /// scrolling region (never into scrollback); the cursor moves to the
    /// left margin.
    pub(super) fn dl(&mut self, csi: &Csi<'_>) {
        let Some(reg) = self.lines_region() else {
            return;
        };
        let n = csi.params.nonzero_or(0, 1);
        let st = self.erase_style_id();
        self.grid_mut().delete_lines(reg, n, st);
        let row = self.cursor.row;
        self.set_pos(row, reg.left);
    }

    /// SU (ECMA-48 8.3.147): scroll the region up n lines. The cursor does
    /// not move. A full-screen region feeds scrollback (xterm).
    pub(super) fn su(&mut self, csi: &Csi<'_>) {
        let n = csi.params.nonzero_or(0, 1);
        let r = self.region();
        let st = self.erase_style_id();
        self.grid_mut().scroll_up(r, n, st);
    }

    /// SD (`CSI Pn T` with one parameter, ECMA-48 8.3.113); xterm's
    /// five-parameter mouse highlight form is ignored.
    pub(super) fn sd(&mut self, csi: &Csi<'_>) {
        if csi.params.len() > 1 {
            return;
        }
        let n = csi.params.nonzero_or(0, 1);
        let r = self.region();
        let st = self.erase_style_id();
        self.grid_mut().scroll_down(r, n, st);
    }

    /// SL (`CSI Pn SP @`, ECMA-48 8.3.121): the region's columns move left
    /// by n; blanks enter at the right margin.
    pub(super) fn sl(&mut self, csi: &Csi<'_>) {
        let n = csi.params.nonzero_or(0, 1);
        let r = self.region();
        let st = self.erase_style_id();
        let g = self.grid_mut();
        for row in r.top..=r.bottom {
            g.delete_cells(row, r.left, r.right, n, st);
        }
    }

    /// SR (`CSI Pn SP A`, ECMA-48 8.3.135): the region's columns move right
    /// by n; blanks enter at the left margin.
    pub(super) fn sr(&mut self, csi: &Csi<'_>) {
        let n = csi.params.nonzero_or(0, 1);
        let r = self.region();
        let st = self.erase_style_id();
        let g = self.grid_mut();
        for row in r.top..=r.bottom {
            g.insert_blanks(row, r.left, r.right, n, st);
        }
    }
}
