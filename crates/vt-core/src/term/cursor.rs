//! Cursor motion, tabulation, save and restore. Owned by WP-term-a.
//!
//! Also the helpers every WP-term-a handler shares: the effective scroll
//! region, cursor placement, line feed and reverse index, and the style ids
//! the executor hands to the grid.
//!
//! Margin rules (DEC STD 070 chapter 5, VT510 programmer reference, xterm
//! ctlseqs): vertical motion stops at the top or bottom margin when the
//! cursor starts inside the scrolling region, and at the screen edge
//! otherwise; horizontal motion likewise with the left and right margins.
//! Absolute positioning (CUP, HVP, CHA, HPA, VPA) is relative to the margins
//! and confined to them only when origin mode (DECOM) is set.
//!
//! Every motion clears the DEC last-column flag (pending wrap): DEC STD 070
//! section 5.5 resets it on any cursor-positioning function.

use super::state::{Charsets, Cursor, Pen, SavedCursor};
use super::{Mode, TermState};
use crate::grid::ops::Region;
use crate::grid::{Style, StyleId};
use crate::parser::Csi;

impl TermState {
    // ----------------------------------------------------------------- helpers

    /// Screen columns.
    #[inline]
    pub(super) fn cols(&self) -> u16 {
        self.config.size.cols
    }

    /// Screen rows.
    #[inline]
    pub(super) fn rows(&self) -> u16 {
        self.config.size.rows
    }

    /// DEC private mode `n` is set.
    #[inline]
    pub(super) fn dec(&self, n: u16) -> bool {
        self.modes.get(Mode::Dec(n))
    }

    /// Hot-path mode bits, cached against the mode set (a lookup by `Mode`
    /// is a linear search of `KNOWN_MODES`).
    #[inline]
    fn hot_modes(&self) -> u8 {
        let m = self.modes;
        if let Some((k, f)) = self.mode_cache.get()
            && k == m
        {
            return f;
        }
        let f = u8::from(m.get(Mode::Dec(7)))
            | u8::from(m.get(Mode::Dec(69))) << 1
            | u8::from(m.get(Mode::Dec(6))) << 2
            | u8::from(m.get(Mode::Ansi(4))) << 3;
        self.mode_cache.set(Some((m, f)));
        f
    }

    /// DECAWM (mode 7).
    #[inline]
    pub(super) fn awm(&self) -> bool {
        self.hot_modes() & 1 != 0
    }

    /// DECLRMM (mode 69).
    #[inline]
    pub(super) fn lrmm(&self) -> bool {
        self.hot_modes() & 2 != 0
    }

    /// DECOM (mode 6).
    #[inline]
    pub(super) fn origin(&self) -> bool {
        self.hot_modes() & 4 != 0
    }

    /// IRM (ANSI mode 4).
    #[inline]
    pub(super) fn irm(&self) -> bool {
        self.hot_modes() & 8 != 0
    }

    /// The effective scrolling region, clamped to the screen. Left and right
    /// margins apply only while DECLRMM (mode 69) is set (VT510, DECSLRM).
    pub(super) fn region(&self) -> Region {
        let (rows, cols) = (self.rows(), self.cols());
        let bottom = self.margins.bottom.min(rows - 1);
        let top = self.margins.top.min(bottom);
        let (left, right) = if self.lrmm() {
            let right = self.margins.right.min(cols - 1);
            (self.margins.left.min(right), right)
        } else {
            (0, cols - 1)
        };
        Region {
            top,
            bottom,
            left,
            right,
        }
    }

    /// Whether the cursor column is inside the left and right margins.
    pub(super) fn in_hmargins(&self, r: &Region) -> bool {
        (r.left..=r.right).contains(&self.cursor.col)
    }

    /// Whether the cursor row is inside the top and bottom margins.
    pub(super) fn in_vmargins(&self, r: &Region) -> bool {
        (r.top..=r.bottom).contains(&self.cursor.row)
    }

    /// Moves the cursor to (`row`, `col`), clamped to the screen; clears
    /// pending wrap and marks the old and new rows damaged.
    pub(super) fn set_pos(&mut self, row: u16, col: u16) {
        let old = self.cursor.row;
        let row = row.min(self.rows() - 1);
        let col = col.min(self.cols() - 1);
        self.cursor.row = row;
        self.cursor.col = col;
        self.cursor.pending_wrap = false;
        let g = self.grid_mut();
        g.mark_damaged(old);
        g.mark_damaged(row);
    }

    /// The pen's style id in the active grid, interning on a cache miss.
    ///
    /// The cached id is checked against the table before use, so an id that
    /// a collection freed, or one cached for the other grid, is never
    /// handed out. Callers fetch it immediately before the grid call that
    /// uses it: an intern between the check and the use could collect it.
    /// This is the only style id the executor keeps across grid calls
    /// (the grid pins the 4 most recent interns, spec "Styles").
    pub(super) fn pen_style_id(&mut self) -> StyleId {
        let style = self.cursor.pen.style;
        if let Some(id) = self.cursor.pen.style_id {
            let t = self.grid().styles();
            if t.contains(id) && *t.get(id) == style {
                return id;
            }
        }
        let id = if style == Style::DEFAULT {
            StyleId::DEFAULT
        } else {
            self.grid_mut().intern_style(&style)
        };
        self.cursor.pen.style_id = Some(id);
        id
    }

    /// The style erased and inserted cells get: the pen's background colour
    /// only (background colour erase, spec "Styles"; xterm ctlseqs, BCE).
    /// Not cached; fetch it immediately before the grid call.
    pub(super) fn erase_style_id(&mut self) -> StyleId {
        let bg = self.cursor.pen.style.bg;
        let style = Style {
            bg,
            ..Style::DEFAULT
        };
        if style == Style::DEFAULT {
            StyleId::DEFAULT
        } else {
            self.grid_mut().intern_style(&style)
        }
    }

    /// IND semantics (ECMA-48 8.3.64, DEC STD 070): down one row; at the
    /// bottom margin the region scrolls up instead. A cursor below the
    /// region moves down to the last row and never scrolls. A cursor outside
    /// the left/right margins on the bottom margin does not scroll (VT510,
    /// DECSLRM: scrolling only affects the region).
    pub(super) fn index(&mut self) {
        let r = self.region();
        self.cursor.pending_wrap = false;
        if self.cursor.row == r.bottom {
            if self.in_hmargins(&r) {
                let st = self.erase_style_id();
                self.grid_mut().scroll_up(r, 1, st);
            }
        } else if self.cursor.row < self.rows() - 1 {
            let row = self.cursor.row + 1;
            let col = self.cursor.col;
            self.set_pos(row, col);
        }
    }

    /// RI semantics (ECMA-48 8.3.104): up one row; at the top margin the
    /// region scrolls down.
    pub(super) fn reverse_index(&mut self) {
        let r = self.region();
        self.cursor.pending_wrap = false;
        if self.cursor.row == r.top {
            if self.in_hmargins(&r) {
                let st = self.erase_style_id();
                self.grid_mut().scroll_down(r, 1, st);
            }
        } else if self.cursor.row > 0 {
            let row = self.cursor.row - 1;
            let col = self.cursor.col;
            self.set_pos(row, col);
        }
    }

    /// CR semantics: to the left margin, or to column 0 when the cursor is
    /// left of it (xterm ctlseqs, DECSLRM; DEC STD 070).
    pub(super) fn carriage_return(&mut self) {
        let r = self.region();
        let col = if self.cursor.col >= r.left { r.left } else { 0 };
        let row = self.cursor.row;
        self.set_pos(row, col);
    }

    /// Lowest row vertical relative motion may reach.
    fn top_limit(&self, r: &Region) -> u16 {
        if self.cursor.row >= r.top { r.top } else { 0 }
    }

    /// Highest row vertical relative motion may reach.
    fn bottom_limit(&self, r: &Region) -> u16 {
        if self.cursor.row <= r.bottom {
            r.bottom
        } else {
            self.rows() - 1
        }
    }

    /// Leftmost column horizontal relative motion may reach.
    pub(super) fn left_limit(&self, r: &Region) -> u16 {
        if self.cursor.col >= r.left { r.left } else { 0 }
    }

    /// Rightmost column horizontal relative motion (and printing) may reach.
    pub(super) fn right_limit(&self, r: &Region) -> u16 {
        if self.cursor.col <= r.right {
            r.right
        } else {
            self.cols() - 1
        }
    }

    pub(super) fn move_up(&mut self, n: u16) {
        let r = self.region();
        let row = self.cursor.row.saturating_sub(n).max(self.top_limit(&r));
        let col = self.cursor.col;
        self.set_pos(row, col);
    }

    pub(super) fn move_down(&mut self, n: u16) {
        let r = self.region();
        let row = self.cursor.row.saturating_add(n).min(self.bottom_limit(&r));
        let col = self.cursor.col;
        self.set_pos(row, col);
    }

    pub(super) fn move_right(&mut self, n: u16) {
        let r = self.region();
        let col = self.cursor.col.saturating_add(n).min(self.right_limit(&r));
        let row = self.cursor.row;
        self.set_pos(row, col);
    }

    /// Left by `n` (BS, CUB). With reverse wraparound (xterm mode 45, only
    /// while DECAWM is set) the cursor continues at the right margin of the
    /// row above; at the top margin it stops, or wraps to the bottom margin
    /// with extended reverse wraparound (mode 1045).
    pub(super) fn move_left(&mut self, n: u16) {
        let r = self.region();
        let left = self.left_limit(&r);
        let reverse = self.awm() && (self.dec(45) || self.dec(1045));
        let (mut row, mut col) = (self.cursor.row, self.cursor.col);
        if !reverse {
            col = col.saturating_sub(n).max(left);
            self.set_pos(row, col);
            return;
        }
        // Each wrap consumes one step; bounded by the region size so a huge
        // count cannot loop long.
        let width = u32::from(r.right.saturating_sub(left)) + 1;
        let height = u32::from(r.bottom - r.top) + 1;
        let mut n = u32::from(n) % (width * height).max(1);
        if n == 0 {
            n = width * height;
        }
        let top = self.top_limit(&r);
        while n > 0 {
            let room = u32::from(col - left.min(col));
            if n <= room {
                col -= n as u16;
                break;
            }
            n -= room + 1;
            if row > top {
                row -= 1;
            } else if self.dec(1045) {
                row = r.bottom;
            } else {
                col = left;
                break;
            }
            col = r.right;
        }
        self.set_pos(row, col);
    }

    /// Next tab stop to the right, `n` times; stops at the right margin (or
    /// the last column when right of it) (ECMA-48 8.3.10 CHT; HT 8.3.60).
    pub(super) fn tab_forward(&mut self, n: u16) {
        let r = self.region();
        let limit = self.right_limit(&r);
        let mut col = self.cursor.col;
        for _ in 0..n.min(self.cols()) {
            if col >= limit {
                break;
            }
            col += 1;
            while col < limit && !self.tabs.get(col) {
                col += 1;
            }
        }
        let row = self.cursor.row;
        self.set_pos(row, col.min(limit.max(self.cursor.col)));
    }

    /// Previous tab stop, `n` times; stops at the left margin (CBT, ECMA-48
    /// 8.3.7).
    pub(super) fn tab_backward(&mut self, n: u16) {
        let r = self.region();
        let limit = self.left_limit(&r);
        let mut col = self.cursor.col;
        for _ in 0..n.min(self.cols()) {
            if col <= limit {
                break;
            }
            col -= 1;
            while col > limit && !self.tabs.get(col) {
                col -= 1;
            }
        }
        let row = self.cursor.row;
        self.set_pos(row, col);
    }

    /// Row for an absolute line parameter (1-based): relative to the top
    /// margin and confined to the region under DECOM.
    fn abs_row(&self, p: u16) -> u16 {
        let p = p.max(1) - 1;
        if self.origin() {
            let r = self.region();
            r.top.saturating_add(p).min(r.bottom)
        } else {
            p.min(self.rows() - 1)
        }
    }

    /// Column for an absolute column parameter (1-based), likewise.
    fn abs_col(&self, p: u16) -> u16 {
        let p = p.max(1) - 1;
        if self.origin() {
            let r = self.region();
            r.left.saturating_add(p).min(r.right)
        } else {
            p.min(self.cols() - 1)
        }
    }

    // --------------------------------------------------------------- ESC

    /// DECSC (`ESC 7`): position, pen (rendition, DECSCA, link), character
    /// sets, origin mode and the last-column flag (DEC STD 070, DECSC).
    pub(super) fn decsc(&mut self) {
        let i = self.screen_index();
        self.saved[i] = Some(SavedCursor {
            cursor: self.cursor,
            charsets: self.charsets,
            origin: self.origin(),
        });
    }

    /// DECRC (`ESC 8`). With no saved state, homes the cursor and resets
    /// rendition and charsets (DEC STD 070).
    pub(super) fn decrc(&mut self) {
        let i = self.screen_index();
        let saved = self.saved[i].unwrap_or(SavedCursor {
            cursor: Cursor::default(),
            charsets: Charsets::default(),
            origin: false,
        });
        let c = saved.cursor;
        self.set_pos(c.row, c.col);
        self.cursor.pen = c.pen;
        self.cursor.pen.style_id = None;
        // The flag survives only where it can still mean "last column".
        self.cursor.pending_wrap = c.pending_wrap && self.cursor.col == c.col;
        self.charsets = saved.charsets;
        self.modes.set(Mode::Dec(6), saved.origin);
    }

    /// SCOSC (`CSI s` while DECLRMM is reset, xterm ctlseqs): the same
    /// save as DECSC. Called from `decslrm_or_scosc` (WP-term-b).
    pub(super) fn scosc(&mut self) {
        self.decsc();
    }

    /// DECBI (`ESC 6`, VT510): left one column; at the left margin the
    /// region's columns scroll right by one instead.
    pub(super) fn decbi(&mut self) {
        let r = self.region();
        if self.cursor.col == r.left && self.in_vmargins(&r) {
            let st = self.erase_style_id();
            let g = self.grid_mut();
            for row in r.top..=r.bottom {
                g.insert_blanks(row, r.left, r.right, 1, st);
            }
            self.cursor.pending_wrap = false;
        } else if self.cursor.col > 0 && self.cursor.col != r.left {
            self.move_left(1);
        }
    }

    /// DECFI (`ESC 9`, VT510): right one column; at the right margin the
    /// region's columns scroll left by one instead.
    pub(super) fn decfi(&mut self) {
        let r = self.region();
        if self.cursor.col == r.right && self.in_vmargins(&r) {
            let st = self.erase_style_id();
            let g = self.grid_mut();
            for row in r.top..=r.bottom {
                g.delete_cells(row, r.left, r.right, 1, st);
            }
            self.cursor.pending_wrap = false;
        } else if self.cursor.col < self.cols() - 1 && self.cursor.col != r.right {
            self.move_right(1);
        }
    }

    /// VT52 `ESC Y line column`: absolute, clamped (VT100 user guide, VT52
    /// mode "direct cursor address").
    pub(super) fn vt52_cup(&mut self, line: u8, column: u8) {
        self.set_pos(u16::from(line), u16::from(column));
    }

    // --------------------------------------------------------------- CSI

    /// CUU (ECMA-48 8.3.22): 0 and default mean 1.
    pub(super) fn cuu(&mut self, csi: &Csi<'_>) {
        self.move_up(csi.params.nonzero_or(0, 1));
    }

    /// CUD (ECMA-48 8.3.19).
    pub(super) fn cud(&mut self, csi: &Csi<'_>) {
        self.move_down(csi.params.nonzero_or(0, 1));
    }

    /// CUF (ECMA-48 8.3.20).
    pub(super) fn cuf(&mut self, csi: &Csi<'_>) {
        self.move_right(csi.params.nonzero_or(0, 1));
    }

    /// CUB (ECMA-48 8.3.18), with xterm reverse wraparound.
    pub(super) fn cub(&mut self, csi: &Csi<'_>) {
        self.move_left(csi.params.nonzero_or(0, 1));
    }

    /// CNL (ECMA-48 8.3.12): down, then to the left margin.
    pub(super) fn cnl(&mut self, csi: &Csi<'_>) {
        self.move_down(csi.params.nonzero_or(0, 1));
        self.carriage_return();
    }

    /// CPL (ECMA-48 8.3.13): up, then to the left margin.
    pub(super) fn cpl(&mut self, csi: &Csi<'_>) {
        self.move_up(csi.params.nonzero_or(0, 1));
        self.carriage_return();
    }

    /// CHA (ECMA-48 8.3.9) and HPA (8.3.57): absolute column.
    pub(super) fn cha(&mut self, csi: &Csi<'_>) {
        let col = self.abs_col(csi.params.nonzero_or(0, 1));
        let row = self.cursor.row;
        self.set_pos(row, col);
    }

    /// CUP (ECMA-48 8.3.21) and HVP (8.3.63).
    pub(super) fn cup(&mut self, csi: &Csi<'_>) {
        let row = self.abs_row(csi.params.nonzero_or(0, 1));
        let col = self.abs_col(csi.params.nonzero_or(1, 1));
        self.set_pos(row, col);
    }

    /// CHT (ECMA-48 8.3.10).
    pub(super) fn cht(&mut self, csi: &Csi<'_>) {
        self.tab_forward(csi.params.nonzero_or(0, 1));
    }

    /// CBT (ECMA-48 8.3.7).
    pub(super) fn cbt(&mut self, csi: &Csi<'_>) {
        self.tab_backward(csi.params.nonzero_or(0, 1));
    }

    /// HPR (ECMA-48 8.3.59): relative right, like CUF.
    pub(super) fn hpr(&mut self, csi: &Csi<'_>) {
        self.move_right(csi.params.nonzero_or(0, 1));
    }

    /// VPA (ECMA-48 8.3.158): absolute row.
    pub(super) fn vpa(&mut self, csi: &Csi<'_>) {
        let row = self.abs_row(csi.params.nonzero_or(0, 1));
        let col = self.cursor.col;
        self.set_pos(row, col);
    }

    /// VPR (ECMA-48 8.3.160): relative down, like CUD.
    pub(super) fn vpr(&mut self, csi: &Csi<'_>) {
        self.move_down(csi.params.nonzero_or(0, 1));
    }

    /// SCORC (`CSI u` with no private marker): the same as DECRC.
    pub(super) fn scorc(&mut self, csi: &Csi<'_>) {
        if csi.params.is_empty() {
            self.decrc();
        }
    }
}

/// The power-on pen (used by resets).
pub(super) fn default_pen() -> Pen {
    Pen::default()
}
