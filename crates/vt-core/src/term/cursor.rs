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

use super::state::{Charsets, Cursor, Pen, PenStyleCache, SavedCursor};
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

    // The hot-path modes read their bit directly (a lookup by `Mode` is a
    // linear search of `KNOWN_MODES`).

    /// DECAWM (mode 7).
    #[inline]
    pub(super) fn awm(&self) -> bool {
        self.modes.awm()
    }

    /// DECLRMM (mode 69).
    #[inline]
    pub(super) fn lrmm(&self) -> bool {
        self.modes.lrmm()
    }

    /// DECOM (mode 6).
    #[inline]
    pub(super) fn origin(&self) -> bool {
        self.modes.origin()
    }

    /// IRM (ANSI mode 4).
    #[inline]
    pub(super) fn irm(&self) -> bool {
        self.modes.irm()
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
    /// The cached id is used only while it was issued by the active grid's
    /// table and that table has not collected since (same generation), so
    /// an id that a collection freed, or one cached for the other grid, is
    /// never handed out. Every change of `pen.style` outside tests goes
    /// through SGR, DECSTR, RIS, DECRC or restore, which drop or carry the
    /// cache with the style. Callers fetch it immediately before the grid
    /// call that uses it: an intern between the check and the use could
    /// collect it. This is the only style id the executor keeps across grid
    /// calls (the grid pins the 4 most recent interns, spec "Styles").
    #[inline]
    pub(super) fn pen_style_id(&mut self) -> StyleId {
        if let Some(c) = self.cursor.pen.style_id {
            let g = self.grid();
            if c.screen == g.kind() && c.generation == g.styles().generation() {
                debug_assert!(
                    g.styles().contains(c.id) && *g.styles().get(c.id) == self.cursor.pen.style,
                    "stale pen style cache"
                );
                return c.id;
            }
        }
        self.pen_style_id_slow()
    }

    #[cold]
    fn pen_style_id_slow(&mut self) -> StyleId {
        let style = self.cursor.pen.style;
        let id = if style == Style::DEFAULT {
            StyleId::DEFAULT
        } else {
            self.grid_mut().intern_style(&style)
        };
        let g = self.grid();
        self.cursor.pen.style_id = Some(PenStyleCache {
            id,
            screen: g.kind(),
            generation: g.styles().generation(),
        });
        id
    }

    /// The style erased and inserted cells get: the pen's background colour
    /// only (background colour erase, spec "Styles"; xterm ctlseqs, BCE).
    /// Not cached; fetch it immediately before the grid call.
    pub(super) fn erase_style_id(&mut self) -> StyleId {
        let bg = self.cursor.pen.style.bg;
        if bg == Style::DEFAULT.bg {
            return StyleId::DEFAULT;
        }
        let style = Style {
            bg,
            ..Style::DEFAULT
        };
        self.grid_mut().intern_style(&style)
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

    /// Left by `n` (BS, CUB). With reverse wraparound (xterm modes 45 and
    /// 1045, only while DECAWM is set) the cursor continues at the right
    /// margin of the row above, and from the top margin at the bottom
    /// margin.
    ///
    /// Reverse wraparound is an xterm feature that ctlseqs names but does
    /// not define step by step; the rules here are the behaviour esctest2
    /// asserts for xterm without `--xterm-reverse-wrap` (the X10.4 mode 45
    /// that 1045 now carries, see esctest2 `test_BS_ReverseWrapGoesToBottom`):
    /// - while the last-column flag is set the cursor is logically past the
    ///   right margin, so the first step only clears the flag
    ///   (`test_BS_ReverseWrapStartingInDoWrapPosition`,
    ///   `test_DECSET_ReverseWraparoundLastCol_BS`);
    /// - rows are not required to be soft-wrapped
    ///   (`test_BS_AfterNoWrappedInlines`).
    ///
    /// Modes 45 and 1045 therefore behave alike here.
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
        let mut n = u32::from(n);
        if self.cursor.pending_wrap {
            n -= 1;
        }
        let top = self.top_limit(&r);
        let bottom = self.bottom_limit(&r);
        // Each wrap consumes one step; the count is reduced modulo the
        // area so a huge count cannot loop long.
        let width = u32::from(r.right.saturating_sub(left)) + 1;
        let height = u32::from(bottom - top) + 1;
        let area = (width * height).max(1);
        if n > area {
            n = (n - 1) % area + 1;
        }
        while n > 0 {
            let room = u32::from(col - left.min(col));
            if n <= room {
                col -= n as u16;
                break;
            }
            n -= room + 1;
            row = if row > top { row - 1 } else { bottom };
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
        let col = col.min(limit.max(self.cursor.col));
        // A tab that cannot move (the cursor already at the right margin)
        // leaves the last-column flag alone: the next character still wraps.
        // DEC STD 070 appendix D (D.6, p. D-14) lists HT among the controls
        // that should reset the flag but adds "existing products vary
        // widely"; the VT420 and VT510 keep it, as xterm does (hardware
        // results in github.com/mattiase/wraptest results.txt, "TAB cancels
        // wrap": VT420 n, VT510 n), and esctest2 `test_DECSET_MoreFix`
        // asserts it. vt-core follows the VT510.
        let keep = self.cursor.pending_wrap && col == self.cursor.col;
        self.set_pos(row, col);
        self.cursor.pending_wrap = keep;
    }

    /// Previous tab stop, `n` times (CBT, ECMA-48 8.3.7). The left margin
    /// does not stop it: "If an attempt is made to move the active position
    /// past the first character position on the line, then the active
    /// position stays at column one" (VT510 programmer reference, CBT).
    pub(super) fn tab_backward(&mut self, n: u16) {
        let limit = 0;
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

    /// VT52 `ESC Y line column` (VT100 user guide, VT52 mode "direct cursor
    /// address"): absolute, ignoring margins. The DEC manuals do not say what
    /// an out-of-range value does; vttest menu 7 ("Test of VT52 mode")
    /// relies on each out-of-range coordinate leaving that coordinate
    /// unchanged while the other one moves (its rectangle is drawn with line
    /// 26 and column 82 on a 24x80 screen), so that is the rule here.
    pub(super) fn vt52_cup(&mut self, line: u8, column: u8) {
        let (line, column) = (u16::from(line), u16::from(column));
        let row = if line < self.rows() {
            line
        } else {
            self.cursor.row
        };
        let col = if column < self.cols() {
            column
        } else {
            self.cursor.col
        };
        self.set_pos(row, col);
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

#[cfg(test)]
mod tests {
    //! Margin, origin-mode and reverse-wrap behaviour. The DECSTBM, DECSLRM
    //! and DECSET setters belong to WP-term-b, so these tests set the state
    //! fields directly.

    use super::super::{Mode, TermState};
    use crate::config::Config;
    use crate::grid::Size;
    use crate::input::{MouseEncoding, MouseTracking};
    use crate::parser::Parser;

    fn st(cols: u16, rows: u16) -> (Parser, TermState) {
        let mut config = Config {
            size: Size::new(cols, rows),
            ..Config::default()
        }
        .sanitized();
        config.reports.rectangle_checksum = true;
        (
            Parser::new(&config.limits, config.c1),
            TermState::new(config),
        )
    }

    /// Margins rows 2..=5 (1-based 3..6), columns 3..=6, DECLRMM on.
    fn region(t: &mut TermState) {
        t.margins.top = 2;
        t.margins.bottom = 5;
        t.margins.left = 3;
        t.margins.right = 6;
        t.modes.set(Mode::Dec(69), true);
    }

    fn pos(t: &TermState) -> (u16, u16) {
        (t.cursor.row, t.cursor.col)
    }

    fn feed(p: &mut Parser, t: &mut TermState, s: &str) {
        p.advance(t, s.as_bytes());
    }

    fn take(t: &mut TermState) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut t.replies)).into_owned()
    }

    fn text(t: &TermState, row: u16) -> String {
        t.grid()
            .active_row(row)
            .unwrap()
            .text()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn relative_motion_stops_at_margins_from_inside() {
        // DEC STD 070 / VT510 CUU, CUD, CUF, CUB: inside the region the
        // margins stop the cursor.
        let cases: &[(&str, (u16, u16))] = &[
            ("\x1b[99A", (2, 4)),
            ("\x1b[99B", (5, 4)),
            ("\x1b[99C", (3, 6)),
            ("\x1b[99D", (3, 3)),
            ("\x1b[99E", (5, 3)),
            ("\x1b[99F", (2, 3)),
            ("\x1b[99e", (5, 4)),
            ("\x1b[99a", (3, 6)),
            ("\r", (3, 3)),
            // CBT is not stopped by the left margin (VT510 CBT: "stays at
            // column one"; esctest2 `test_CBT_IgnoresRegion`).
            ("\x1b[99Z", (3, 0)),
            ("\x1b[99I", (3, 6)),
        ];
        for (seq, want) in cases {
            let (mut p, mut t) = st(10, 8);
            region(&mut t);
            feed(&mut p, &mut t, &format!("\x1b[4;5H{seq}"));
            assert_eq!(pos(&t), *want, "{seq:?}");
        }
    }

    #[test]
    fn relative_motion_outside_region_uses_screen_edges() {
        let cases: &[(&str, (u16, u16))] = &[
            // Above the region CUD still meets the bottom margin, below it
            // CUU meets the top margin (the margin lies in the path).
            ("\x1b[1;1H\x1b[99B", (5, 0)),
            ("\x1b[8;1H\x1b[99A", (2, 0)),
            // Above the region CUU and below it CUD reach the screen edge.
            ("\x1b[2;1H\x1b[99A", (0, 0)),
            ("\x1b[7;1H\x1b[99B", (7, 0)),
            // The same horizontally.
            ("\x1b[1;9H\x1b[99D", (0, 3)),
            ("\x1b[1;1H\x1b[99C", (0, 6)),
            ("\x1b[1;2H\x1b[99D", (0, 0)),
            ("\x1b[1;9H\x1b[99C", (0, 9)),
            // CR left of the left margin goes to column 0.
            ("\x1b[1;2H\r", (0, 0)),
            // Right of the left margin but outside the region rows: still
            // the left margin (xterm ctlseqs).
            ("\x1b[1;9H\r", (0, 3)),
        ];
        for (seq, want) in cases {
            let (mut p, mut t) = st(10, 8);
            region(&mut t);
            feed(&mut p, &mut t, seq);
            assert_eq!(pos(&t), *want, "{seq:?}");
        }
    }

    #[test]
    fn origin_mode_positions_are_relative_and_confined() {
        // DEC STD 070 DECOM: CUP/HVP/CHA/HPA/VPA relative to the margins,
        // confined to the region; CPR and DECXCPR report relative.
        let (mut p, mut t) = st(10, 8);
        region(&mut t);
        t.modes.set(Mode::Dec(6), true);
        feed(&mut p, &mut t, "\x1b[H");
        assert_eq!(pos(&t), (2, 3));
        feed(&mut p, &mut t, "\x1b[2;3H");
        assert_eq!(pos(&t), (3, 5));
        feed(&mut p, &mut t, "\x1b[99;99H");
        assert_eq!(pos(&t), (5, 6));
        feed(&mut p, &mut t, "\x1b[2G\x1b[1d");
        assert_eq!(pos(&t), (2, 4));
        feed(&mut p, &mut t, "\x1b[6n\x1b[?6n");
        assert_eq!(take(&mut t), "\x1b[1;2R\x1b[?1;2;1R");
    }

    #[test]
    fn decrqcra_is_relative_under_origin_mode() {
        let (mut p, mut t) = st(10, 8);
        feed(&mut p, &mut t, "\x1b[3;4HX");
        region(&mut t);
        t.modes.set(Mode::Dec(6), true);
        feed(&mut p, &mut t, "\x1b[1;1;1;1;1;1*y");
        assert_eq!(take(&mut t), "\x1bP1!~FFA8\x1b\\");
    }

    #[test]
    fn index_scrolls_only_inside_region() {
        // IND at the bottom margin scrolls the region; below it, no scroll.
        let (mut p, mut t) = st(10, 8);
        feed(&mut p, &mut t, "\x1b[3;1Ha\x1b[6;1Hb\x1b[8;1Hc");
        t.margins.top = 2;
        t.margins.bottom = 5;
        feed(&mut p, &mut t, "\x1b[6;1H\x1bD");
        assert_eq!(text(&t, 2), "");
        assert_eq!(text(&t, 4), "b");
        assert_eq!(pos(&t), (5, 0));
        feed(&mut p, &mut t, "\x1b[8;1H\x1bD");
        assert_eq!(text(&t, 7), "c");
        assert_eq!(pos(&t), (7, 0));
        // RI at the top margin scrolls down.
        feed(&mut p, &mut t, "\x1b[3;1H\x1bM");
        assert_eq!(text(&t, 5), "b");
        assert_eq!(t.primary.history_len(), 0);
    }

    #[test]
    fn index_outside_left_right_margins_does_not_scroll() {
        let (mut p, mut t) = st(10, 4);
        feed(&mut p, &mut t, "a");
        region(&mut t);
        t.margins.top = 0;
        t.margins.bottom = 3;
        feed(&mut p, &mut t, "\x1b[4;1H\n");
        assert_eq!(text(&t, 0), "a");
        assert_eq!(pos(&t), (3, 0));
    }

    #[test]
    fn reverse_wraparound() {
        // xterm modes 45 and 1045 (with DECAWM): BS at the left edge
        // continues at the right edge of the row above, and from the top
        // row at the bottom row. Mode 45 used to stop at the top here; it
        // wraps like 1045 because esctest2's xterm profile (pre-383 mode 45,
        // `test_BS_ReverseWrapGoesToBottom`) expects it to.
        for mode in [45, 1045] {
            let (mut p, mut t) = st(5, 3);
            t.modes.set(Mode::Dec(mode), true);
            feed(&mut p, &mut t, "\x1b[2;1H\x08");
            assert_eq!(pos(&t), (0, 4), "{mode}");
            feed(&mut p, &mut t, "\x1b[1;1H\x08");
            assert_eq!(pos(&t), (2, 4), "{mode}");
        }
        let (mut p, mut t) = st(5, 3);
        t.modes.set(Mode::Dec(1045), true);
        feed(&mut p, &mut t, "\x1b[1;1H\x08");
        assert_eq!(pos(&t), (2, 4));
        feed(&mut p, &mut t, "\x1b[2;2H\x1b[6D");
        assert_eq!(pos(&t), (0, 0));
        feed(&mut p, &mut t, "\x1b[2;2H\x1b[7D");
        assert_eq!(pos(&t), (2, 4));
        // A huge count terminates.
        feed(&mut p, &mut t, "\x1b[65535D");
        assert!(t.cursor.row < 3);
        // Without DECAWM there is no reverse wrap.
        t.modes.set(Mode::Dec(7), false);
        feed(&mut p, &mut t, "\x1b[2;1H\x08");
        assert_eq!(pos(&t), (1, 0));
    }

    #[test]
    fn reverse_wrap_table() {
        // (setup after DECAWM + mode, expected (row, col), source). 5x4
        // screen. Sources: esctest2 BSTests / DECSETTests / CUBTests, which
        // assert xterm's reverse wraparound (ctlseqs modes 45 and 1045).
        let cases: &[(&str, (u16, u16), &str)] = &[
            // Last-column flag set: BS only clears it.
            (
                "\x1b[1;4Hab\x08",
                (0, 4),
                "BS_ReverseWrapStartingInDoWrapPosition",
            ),
            (
                "\x1b[1;4Hab\x08X",
                (0, 4),
                "the X overwrites b, cursor flagged",
            ),
            // Without the flag the step moves left.
            ("\x1b[1;4Ha\x08", (0, 3), "ordinary BS"),
            // CUB counts the flag as one step.
            ("\x1b[1;4Hab\x1b[2D", (0, 3), "CUB from the flag"),
            // Top margin wraps to the bottom margin.
            (
                "\x1b[2;3r\x1b[2;1H\x08",
                (2, 4),
                "BS_ReverseWrapGoesToBottom",
            ),
            // Unwrapped rows are crossed.
            ("\x1b[3;2H\x1b[7D", (0, 4), "BS_AfterNoWrappedInlines"),
        ];
        for mode in [45, 1045] {
            for (seq, want, why) in cases {
                let (mut p, mut t) = st(5, 4);
                t.modes.set(Mode::Dec(mode), true);
                feed(&mut p, &mut t, seq);
                assert_eq!(pos(&t), *want, "{mode} {why}: {seq:?}");
            }
        }
        // The X lands on the last column, not one to the left.
        let (mut p, mut t) = st(5, 4);
        t.modes.set(Mode::Dec(45), true);
        feed(&mut p, &mut t, "\x1b[1;4Hab\x08X");
        assert_eq!(text(&t, 0), "   aX");
    }

    #[test]
    fn decsc_saves_origin_mode_and_decrc_restores_it() {
        let (mut p, mut t) = st(10, 8);
        region(&mut t);
        t.modes.set(Mode::Dec(6), true);
        feed(&mut p, &mut t, "\x1b[2;2H\x1b7");
        t.modes.set(Mode::Dec(6), false);
        feed(&mut p, &mut t, "\x1b[H\x1b8");
        assert!(t.modes.get(Mode::Dec(6)));
        assert_eq!(pos(&t), (3, 4));
    }

    #[test]
    fn decsc_slots_are_per_screen() {
        let (mut p, mut t) = st(10, 8);
        feed(&mut p, &mut t, "\x1b[2;2H\x1b7");
        t.alternate = Some(crate::grid::Grid::new(
            crate::grid::Screen::Alternate,
            Size::new(10, 8),
        ));
        t.active = crate::grid::Screen::Alternate;
        feed(&mut p, &mut t, "\x1b[5;5H\x1b8");
        assert_eq!(pos(&t), (0, 0), "alternate slot is empty");
    }

    #[test]
    fn decbi_decfi_scroll_inside_margins() {
        // VT510 DECBI/DECFI with margins: only the region's columns move.
        let (mut p, mut t) = st(10, 3);
        feed(&mut p, &mut t, "abcdefghij");
        region(&mut t);
        t.margins.top = 0;
        t.margins.bottom = 2;
        feed(&mut p, &mut t, "\x1b[1;4H\x1b6");
        assert_eq!(text(&t, 0), "abc defhij");
        feed(&mut p, &mut t, "\x1b[1;7H\x1b9");
        assert_eq!(text(&t, 0), "abcdef hij");
    }

    #[test]
    fn mouse_mode_last_set_wins() {
        // xterm ctlseqs "Mouse Tracking": the modes are alternatives.
        let (_, mut t) = st(10, 3);
        for (m, on) in [(1000, true), (1002, true)] {
            t.modes.set(Mode::Dec(m), on);
            t.mouse_mode_changed(m, on);
        }
        assert_eq!(t.input_modes().mouse_tracking, MouseTracking::ButtonEvent);
        // Resetting a mode that is not the winner changes nothing.
        t.modes.set(Mode::Dec(1000), false);
        t.mouse_mode_changed(1000, false);
        assert_eq!(t.input_modes().mouse_tracking, MouseTracking::ButtonEvent);
        // Resetting the winner falls back to what is still set.
        t.modes.set(Mode::Dec(9), true);
        t.mouse_mode_changed(9, true);
        t.modes.set(Mode::Dec(1003), true);
        t.mouse_mode_changed(1003, true);
        t.modes.set(Mode::Dec(1003), false);
        t.mouse_mode_changed(1003, false);
        assert_eq!(t.input_modes().mouse_tracking, MouseTracking::ButtonEvent);
        for m in [1002, 9] {
            t.modes.set(Mode::Dec(m), false);
            t.mouse_mode_changed(m, false);
        }
        assert_eq!(t.input_modes().mouse_tracking, MouseTracking::Off);
        for (m, e) in [
            (1005, MouseEncoding::Utf8),
            (1006, MouseEncoding::Sgr),
            (1015, MouseEncoding::Urxvt),
            (1016, MouseEncoding::SgrPixels),
        ] {
            t.modes.set(Mode::Dec(m), true);
            t.mouse_mode_changed(m, true);
            assert_eq!(t.input_modes().mouse_encoding, e);
        }
        t.modes.set(Mode::Dec(1016), false);
        t.mouse_mode_changed(1016, false);
        assert_eq!(t.input_modes().mouse_encoding, MouseEncoding::Urxvt);
        t.full_reset();
        assert_eq!(t.input_modes().mouse_encoding, MouseEncoding::Default);
    }

    #[test]
    fn invalid_margins_are_clamped() {
        // Margins written by another handler are never trusted.
        let (mut p, mut t) = st(5, 3);
        t.margins.top = 9;
        t.margins.bottom = 7;
        t.margins.left = 60;
        t.margins.right = 40;
        t.modes.set(Mode::Dec(69), true);
        t.modes.set(Mode::Dec(6), true);
        feed(
            &mut p,
            &mut t,
            "\x1b[H\x1b[9B\x1b[9C\nabc\x1b[L\x1b[M\x1b[@\x1b[P\x1b[S\x1b[T\x1b6\x1b9\x1b[6n",
        );
        assert!(t.cursor.row < 3 && t.cursor.col < 5);
    }
}
