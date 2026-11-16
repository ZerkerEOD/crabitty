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
                // "The clear screen escape code … should also clear all
                // images" (inline-images spec 7.2).
                self.images_clear_visible();
            }
            3 if !selective => {
                // xterm ctlseqs "Erase Saved Lines": scrollback only.
                self.grid_mut().clear_history();
                self.images_clear_history();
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
        // Guarded (SPA) cells survive under ISO protection (ECMA-48 ERM
        // reset, PROTECT); ED 3 (scrollback) is not affected.
        let mode = csi.params.get(0).unwrap_or(0);
        let sel = mode != 3 && self.iso_protected();
        self.erase_display(mode, sel);
    }

    /// EL (ECMA-48 8.3.41).
    pub(super) fn el(&mut self, csi: &Csi<'_>) {
        let sel = self.iso_protected();
        self.erase_line(csi.params.get(0).unwrap_or(0), sel);
    }

    /// DECSED (`CSI ? Ps J`): as ED, keeping cells protected by DECSCA.
    pub(super) fn decsed(&mut self, csi: &Csi<'_>) {
        // Only DEC protection binds DECSED; guarded (SPA) cells under the
        // ISO model are erased (xterm ctlseqs distinguishes the two).
        let sel = !self.iso_protected();
        self.erase_display(csi.params.get(0).unwrap_or(0), sel);
    }

    /// DECSEL (`CSI ? Ps K`): as EL, keeping protected cells.
    pub(super) fn decsel(&mut self, csi: &Csi<'_>) {
        let sel = !self.iso_protected();
        self.erase_line(csi.params.get(0).unwrap_or(0), sel);
    }

    /// ECH (ECMA-48 8.3.38): erase n cells from the cursor, not past the
    /// end of the line; the cursor does not move. Margins do not apply.
    pub(super) fn ech(&mut self, csi: &Csi<'_>) {
        let n = csi.params.nonzero_or(0, 1);
        let (row, col) = (self.cursor.row, self.cursor.col);
        let end = col.saturating_add(n).min(self.cols());
        let st = self.erase_style_id();
        let sel = self.iso_protected();
        self.grid_mut().erase(row, col..end, st, sel);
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
        self.scroll_up_with_images(r, n);
    }

    /// SD (`CSI Pn T` with one parameter, ECMA-48 8.3.113); xterm's
    /// five-parameter mouse highlight form is ignored.
    pub(super) fn sd(&mut self, csi: &Csi<'_>) {
        if csi.params.len() > 1 {
            return;
        }
        let n = csi.params.nonzero_or(0, 1);
        let r = self.region();
        self.scroll_down_with_images(r, n);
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

#[cfg(test)]
mod tests {
    //! Region-dependent editing and selective erase. Margins, DECSCA and
    //! IRM setters belong to WP-term-b; the state is set directly.

    use super::super::{Mode, TermState};
    use crate::config::Config;
    use crate::grid::Size;
    use crate::parser::Parser;

    fn st(cols: u16, rows: u16, fill: &str) -> (Parser, TermState) {
        let config = Config {
            size: Size::new(cols, rows),
            ..Config::default()
        }
        .sanitized();
        let mut p = Parser::new(&config.limits, config.c1);
        let mut t = TermState::new(config);
        p.advance(&mut t, fill.as_bytes());
        (p, t)
    }

    fn screen(t: &TermState) -> String {
        (0..t.rows())
            .map(|r| t.grid().active_row(r).unwrap().text().trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("|")
    }

    const FILL: &str = "abcdef\r\nghijkl\r\nmnopqr\r\nstuvwx";

    /// Rows 1..=2, columns 1..=4 (0-based), DECLRMM on.
    fn region(t: &mut TermState) {
        t.margins.top = 1;
        t.margins.bottom = 2;
        t.margins.left = 1;
        t.margins.right = 4;
        t.modes.set(Mode::Dec(69), true);
    }

    #[test]
    fn edits_inside_the_region() {
        // VT510: IL, DL, ICH, DCH, SU, SD, SL, SR act on the region only.
        let cases: &[(&str, &str)] = &[
            ("\x1b[2;3H\x1b[L", "abcdef|g    l|mhijkr|stuvwx"),
            ("\x1b[2;3H\x1b[M", "abcdef|gnopql|m    r|stuvwx"),
            ("\x1b[2;3H\x1b[@", "abcdef|gh ijl|mnopqr|stuvwx"),
            ("\x1b[2;3H\x1b[P", "abcdef|ghjk l|mnopqr|stuvwx"),
            ("\x1b[S", "abcdef|gnopql|m    r|stuvwx"),
            ("\x1b[T", "abcdef|g    l|mhijkr|stuvwx"),
            ("\x1b[ @", "abcdef|gijk l|mopq r|stuvwx"),
            ("\x1b[ A", "abcdef|g hijl|m nopr|stuvwx"),
        ];
        for (seq, want) in cases {
            let (mut p, mut t) = st(6, 4, FILL);
            region(&mut t);
            p.advance(&mut t, seq.as_bytes());
            assert_eq!(screen(&t), *want, "{seq:?}");
        }
    }

    #[test]
    fn il_dl_move_to_left_margin_and_ignore_outside() {
        let (mut p, mut t) = st(6, 4, FILL);
        region(&mut t);
        p.advance(&mut t, b"\x1b[2;4H\x1b[L");
        assert_eq!((t.cursor.row, t.cursor.col), (1, 1));
        // Outside the region: no effect, no motion.
        for seq in [
            "\x1b[1;3H\x1b[L",
            "\x1b[4;3H\x1b[M",
            "\x1b[2;6H\x1b[L",
            "\x1b[2;1H\x1b[@",
            "\x1b[2;6H\x1b[P",
        ] {
            let (mut p, mut t) = st(6, 4, FILL);
            region(&mut t);
            p.advance(&mut t, seq.as_bytes());
            assert_eq!(screen(&t), "abcdef|ghijkl|mnopqr|stuvwx", "{seq:?}");
        }
    }

    #[test]
    fn selective_erase_keeps_protected_cells() {
        // DEC STD 070 DECSED/DECSEL with DECSCA: protected cells stay; ED
        // and EL erase them anyway.
        let (mut p, mut t) = st(6, 2, "ab");
        t.cursor.pen.protected = true;
        p.advance(&mut t, b"cd");
        t.cursor.pen.protected = false;
        p.advance(&mut t, b"ef");
        p.advance(&mut t, b"\x1b[?2K");
        assert_eq!(screen(&t), "  cd|");
        p.advance(&mut t, b"\x1b[?2J");
        assert_eq!(screen(&t), "  cd|");
        p.advance(&mut t, b"\x1b[1;4H\x1b[?1K");
        assert_eq!(screen(&t), "  cd|");
        p.advance(&mut t, b"\x1b[2K");
        assert_eq!(screen(&t), "|");
    }

    #[test]
    fn decsed_3_is_not_erase_saved_lines() {
        let (mut p, mut t) = st(3, 2, "a\r\nb\r\nc");
        assert_eq!(t.primary.history_len(), 1);
        p.advance(&mut t, b"\x1b[?3J");
        assert_eq!(t.primary.history_len(), 1);
    }

    #[test]
    fn erase_uses_background_colour() {
        // BCE (spec 5 "Styles"): erased cells carry the pen background only.
        let (mut p, mut t) = st(4, 1, "abcd");
        t.cursor.pen.style.bg = crate::grid::Color::Palette(4);
        t.cursor.pen.style.attributes.bold = true;
        t.cursor.pen.style_id = None;
        p.advance(&mut t, b"\x1b[1;2H\x1b[K");
        let g = t.grid();
        let s = g.styles().get(g.cell_at(0, 3).unwrap().style_id());
        assert_eq!(s.bg, crate::grid::Color::Palette(4));
        assert!(!s.attributes.bold);
        let s0 = g.styles().get(g.cell_at(0, 0).unwrap().style_id());
        assert_eq!(*s0, crate::grid::Style::DEFAULT);
    }

    #[test]
    fn style_ids_stay_valid_across_collections() {
        // Spec "Styles": the executor keeps at most the pen id across grid
        // calls and re-validates it, so a collection never leaves a cell
        // with a dead id.
        let (mut p, mut t) = st(8, 2, "");
        for i in 0..20_000u32 {
            t.cursor.pen.style.fg = crate::grid::Color::Rgb((i & 0xff) as u8, (i >> 8) as u8, 1);
            t.cursor.pen.style.bg = crate::grid::Color::Palette((i % 7) as u8);
            t.cursor.pen.style_id = None;
            p.advance(&mut t, b"x\x1b[K\x1b[@\n");
        }
        t.primary.check().unwrap();
    }
}
