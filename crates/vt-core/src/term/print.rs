//! Printing. Owned by WP-term-a.
//!
//! Spec "ASCII fast path" and "Grapheme clusters": printable ASCII arrives in
//! runs and is written row-chunk by row-chunk with the cached pen style id;
//! everything else goes through width lookup, grapheme joining and charset
//! mapping.
//!
//! Auto-wrap (DEC STD 070 section 5.5, "Last Column Flag"; VT510 DECAWM):
//! printing into the last column leaves the cursor there with the flag set;
//! the next printable character first moves to the left margin of the next
//! line (scrolling at the bottom margin), then prints. With DECAWM reset the
//! cursor stays in the last column and each further character overwrites
//! it. The right edge is the right margin when the cursor is inside the
//! left/right margins, the screen edge otherwise.

use super::TermState;
use super::state::Charset;
use crate::grid::CellFlags;
use crate::parser::Csi;
use crate::unicode::{self, GraphemeState};

/// Grapheme state after any printable ASCII character: ASCII is
/// `Grapheme_Cluster_Break` Other whatever came before (UAX #29).
const fn ascii_state() -> GraphemeState {
    GraphemeState::AFTER_PLAIN
}

/// DEC Special Graphics (VT100 User Guide table 3-9, "Special Graphics
/// Characters"), 0x5F..=0x7E as Unicode.
const DEC_SPECIAL: [char; 32] = [
    '\u{00A0}', '\u{25C6}', '\u{2592}', '\u{2409}', '\u{240C}', '\u{240D}', '\u{240A}', '\u{00B0}',
    '\u{00B1}', '\u{2424}', '\u{240B}', '\u{2518}', '\u{2510}', '\u{250C}', '\u{2514}', '\u{253C}',
    '\u{23BA}', '\u{23BB}', '\u{2500}', '\u{23BC}', '\u{23BD}', '\u{251C}', '\u{2524}', '\u{2534}',
    '\u{252C}', '\u{2502}', '\u{2264}', '\u{2265}', '\u{03C0}', '\u{2260}', '\u{00A3}', '\u{00B7}',
];

fn map_set(set: Charset, c: char) -> char {
    match set {
        Charset::DecSpecialGraphics => {
            let i = (c as u32).wrapping_sub(0x5F);
            DEC_SPECIAL.get(i as usize).copied().unwrap_or(c)
        }
        Charset::Uk if c == '#' => '\u{00A3}',
        // DEC Supplemental is ISO Latin-1 in the GR position (VT510 manual,
        // character sets); 0x21..=0x7E invoked into GL map up by 0x80.
        Charset::DecSupplemental if ('\u{21}'..='\u{7E}').contains(&c) => {
            char::from_u32(c as u32 + 0x80).unwrap_or(c)
        }
        _ => c,
    }
}

impl TermState {
    /// Whether ASCII prints unchanged (the fast path's precondition).
    #[inline]
    fn gl_is_ascii(&self) -> bool {
        let cs = &self.charsets;
        cs.single_shift.is_none()
            && cs
                .g
                .get(usize::from(cs.gl))
                .is_none_or(|s| matches!(s, Charset::Ascii | Charset::DecTechnical))
    }

    /// Charset mapping (ECMA-35 as used by DEC): GL code points through the
    /// set invoked into GL (or the single-shifted set, consumed here).
    ///
    /// Characters from U+00A0 up are never mapped. The input is UTF-8, so
    /// they arrive as decoded characters, not as 8-bit GR bytes, and ECMA-35
    /// invocation into GR applies to the 8-bit code only. Mapping them would
    /// corrupt Latin-1 text printed while a line-drawing set is designated.
    /// The GR invocation (LS1R..LS3R) is stored and reported, nothing more.
    fn map_charset(&mut self, c: char) -> char {
        let cp = c as u32;
        if (0x20..0x7F).contains(&cp) {
            let g = self
                .charsets
                .single_shift
                .take()
                .unwrap_or(self.charsets.gl);
            let set = self
                .charsets
                .g
                .get(usize::from(g))
                .copied()
                .unwrap_or_default();
            map_set(set, c)
        } else {
            self.charsets.single_shift = None;
            c
        }
    }

    /// Cell flags from the pen.
    fn pen_flags(&self) -> CellFlags {
        let mut f = CellFlags::NONE;
        if self.cursor.pen.protected {
            f = f | CellFlags::PROTECTED;
        }
        if self.cursor.pen.hyperlink.is_some() {
            f = f | CellFlags::HYPERLINK;
        }
        f
    }

    /// Performs a pending wrap: marks the row soft-wrapped (when the wrap
    /// happened at the screen edge, so reflow may join it), then moves to
    /// the left margin of the next line.
    pub(super) fn do_wrap(&mut self) {
        let r = self.region();
        let row = self.cursor.row;
        if self.cursor.col == self.cols() - 1 {
            self.grid_mut().set_wrapped(row, true);
        }
        let col = if self.cursor.col >= r.left { r.left } else { 0 };
        self.index();
        let row = self.cursor.row;
        self.set_pos(row, col);
    }

    /// Whether the cursor still sits right after the cluster at (`row`,
    /// `col`), or on it with pending wrap (spec "Grapheme clusters").
    fn after_cluster(&self, row: u16, col: u16) -> bool {
        let c = &self.cursor;
        if c.row != row {
            return false;
        }
        let wide = self
            .grid()
            .cell_at(row, col)
            .is_some_and(|x| x.flags().contains(CellFlags::WIDE));
        let w = if wide { 2 } else { 1 };
        if c.pending_wrap {
            c.col == col || c.col == col + w - 1
        } else {
            c.col == col.saturating_add(w)
        }
    }

    /// Prints one character: charset mapping (GL/GR, single shift), grapheme
    /// joining, width, auto-wrap (DECAWM, DEC last-column flag), insert mode
    /// (IRM), protected and hyperlink flags from the pen.
    pub(super) fn print_char(&mut self, c: char) {
        let c = self.map_charset(c);
        // One table read serves the grapheme decision and the width.
        let props = unicode::props(c);
        if let Some((row, col, prev)) = self.last_print {
            let mut s = prev;
            if !s.continues_with(props) {
                // A break: the state after `c` does not depend on the text
                // before it (every rule that carries context across a
                // boundary, GB9c/GB11/GB12, restarts at a breaking code
                // point), so `s` is the state of a cluster starting at `c`.
                self.place_new(c, props, s);
                return;
            }
            if self.after_cluster(row, col) {
                self.join(row, col, c, s);
                return;
            }
        }
        let mut st = GraphemeState::START;
        let _ = st.continues_with(props);
        self.place_new(c, props, st);
    }

    /// Appends `c` to the cluster at (`row`, `col`), widening it on VS16 or
    /// an emoji modifier (UTS #51) and moving it to the next row when the
    /// widened cluster no longer fits.
    fn join(&mut self, row: u16, col: u16, c: char, state: GraphemeState) {
        let Some(cell) = self.grid().cell_at(row, col) else {
            self.last_print = None;
            return;
        };
        let max = self.config.limits.grapheme_max_codepoints;
        let had_tail = cell.flags().contains(CellFlags::GRAPHEME);
        if !self.grid_mut().append_to_cluster(row, col, c, max) {
            if cell.is_empty() {
                // The cell was erased since; print `c` on its own.
                self.last_print = None;
                self.print_char_unmapped(c);
            } else {
                self.stats.graphemes_truncated += 1;
                self.last_print = Some((row, col, state));
            }
            return;
        }
        self.last_print = Some((row, col, state));
        let narrow = !cell.flags().contains(CellFlags::WIDE);
        let Some(base) = cell.ch() else { return };
        if !(narrow && !had_tail && unicode::emoji_widens(base, c)) {
            return;
        }
        let r = self.region();
        let right = if col <= r.right {
            r.right
        } else {
            self.cols() - 1
        };
        if self.grid_mut().widen_cluster(row, col, right) {
            // The cursor moves past the second column.
            if col + 2 > right {
                self.cursor.col = col + 1;
                self.cursor.pending_wrap = self.awm();
            } else {
                self.cursor.col = col + 2;
                self.cursor.pending_wrap = false;
            }
            return;
        }
        if !self.awm() || col == r.left || !self.wide_fits_after_wrap(&r, col) {
            // Cannot widen in place and no wrap (or the next row has one
            // column only): stays one column wide.
            return;
        }
        // Move the cluster to the next row, leaving a wrap spacer.
        let mut text = String::new();
        if let Some(rr) = self.grid().active_row(row)
            && let Some(cr) = rr.cell(col)
        {
            cr.write_text(&mut text);
        }
        let st = cell.style_id();
        self.grid_mut().set_wrap_spacer(row, col, st);
        self.cursor.row = row;
        self.cursor.col = col;
        self.cursor.pending_wrap = false;
        if col == self.cols() - 1 {
            self.grid_mut().set_wrapped(row, true);
        }
        let left = if col >= r.left { r.left } else { 0 };
        self.index();
        let nrow = self.cursor.row;
        self.set_pos(nrow, left);
        let mut chars = text.chars();
        let Some(first) = chars.next() else { return };
        let flags = cell.flags().difference(CellFlags::GRAPHEME);
        self.grid_mut().write_char(nrow, left, first, 2, st, flags);
        for ch in chars {
            let _ = self.grid_mut().append_to_cluster(nrow, left, ch, max);
        }
        if let Some(link) = self.cursor.pen.hyperlink
            && flags.contains(CellFlags::HYPERLINK)
        {
            self.grid_mut()
                .set_hyperlink(nrow, left..left + 2, Some(link));
        }
        self.last_print = Some((nrow, left, state));
        let end = if left <= r.right {
            r.right
        } else {
            self.cols() - 1
        };
        if left + 2 > end {
            self.cursor.col = left + 1;
            self.cursor.pending_wrap = true;
        } else {
            self.cursor.col = left + 2;
        }
    }

    /// Prints an already mapped code point as the start of a new cluster.
    /// A zero-width code point that cannot join is stored alone in a
    /// width-1 cell (spec "Grapheme clusters").
    fn print_char_unmapped(&mut self, c: char) {
        let props = unicode::props(c);
        let mut st = GraphemeState::START;
        let _ = st.continues_with(props);
        self.place_new(c, props, st);
    }

    /// Places `c` (with properties `props`) as a new cluster whose grapheme
    /// state is `st`.
    fn place_new(&mut self, c: char, props: unicode::Props, st: GraphemeState) {
        let w = if unicode::width_with(props, self.config.ambiguous_wide) == 2 {
            2
        } else {
            1
        };
        self.place(c, w, st);
    }

    /// Whether a wide character fits on the row a wrap from column `from`
    /// moves to (the same column rules as `do_wrap` and `right_limit`).
    fn wide_fits_after_wrap(&self, r: &crate::grid::ops::Region, from: u16) -> bool {
        let col = if from >= r.left { r.left } else { 0 };
        let right = if col <= r.right {
            r.right
        } else {
            self.cols() - 1
        };
        col < right
    }

    /// Writes a new cluster starting with `c` of width `w` (1 or 2) at the
    /// cursor, handling pending wrap, wide characters at the edge and IRM,
    /// then advances the cursor.
    fn place(&mut self, c: char, mut w: u16, state: GraphemeState) {
        if self.cursor.pending_wrap && self.awm() {
            self.do_wrap();
        }
        let r = self.region();
        let mut right = self.right_limit(&r);
        if w == 2 && self.cursor.col + 1 > right {
            // A wide character does not fit before the edge (spec 5, "Wide
            // characters"): with DECAWM it moves to the next row and the
            // skipped column becomes a wrap spacer. Only if it fits there:
            // a spacer before a character that is not moved would be a
            // stray wrap spacer.
            if self.awm() {
                if self.wide_fits_after_wrap(&r, self.cursor.col) {
                    let (row, col) = (self.cursor.row, self.cursor.col);
                    let st = self.erase_style_id();
                    self.grid_mut().set_wrap_spacer(row, col, st);
                    self.do_wrap();
                    right = self.right_limit(&self.region());
                }
            } else if right > self.left_limit(&r) {
                let row = self.cursor.row;
                self.cursor.col = right - 1;
                self.grid_mut().mark_damaged(row);
            }
            if self.cursor.col + 1 > right {
                // One column only (spec 5, "Wide characters"): the
                // cluster is stored in one column, so no text is lost.
                w = 1;
            }
        }
        let (row, col) = (self.cursor.row, self.cursor.col);
        if self.irm() {
            // IRM (ECMA-48 7.2.10): shift the rest of the line right first;
            // cells pushed past the right edge are lost.
            let st = self.erase_style_id();
            self.grid_mut().insert_blanks(row, col, right, w, st);
        }
        let flags = self.pen_flags();
        let style = self.pen_style_id();
        self.grid_mut()
            .write_char(row, col, c, w as u8, style, flags);
        if let Some(link) = self.cursor.pen.hyperlink {
            self.grid_mut().set_hyperlink(row, col..col + w, Some(link));
        }
        self.last_print = Some((row, col, state));
        self.last_char = Some(c);
        let next = col + w;
        if next > right {
            self.cursor.col = col + w - 1;
            self.cursor.pending_wrap = self.awm();
        } else {
            self.cursor.col = next;
            self.cursor.pending_wrap = false;
        }
    }

    /// Prints a run of printable ASCII (the throughput fast path). Must
    /// produce exactly the state `print_char` would for each byte.
    pub(super) fn print_ascii_run(&mut self, bytes: &[u8]) {
        let mut bytes = bytes;
        let Some(&first) = bytes.first() else { return };
        if !self.gl_is_ascii() || self.cursor.pen.protected || self.irm() {
            for &b in bytes {
                self.print_char(char::from(b));
            }
            return;
        }
        // The first byte may join the previous cluster (after a Prepend,
        // UAX #29 GB9b); let the general path decide.
        if let Some((_, _, prev)) = self.last_print
            && prev.joins_plain()
        {
            self.print_char(char::from(first));
            bytes = &bytes[1..];
        }
        let awm = self.awm();
        while !bytes.is_empty() {
            if self.cursor.pending_wrap && awm {
                self.do_wrap();
            }
            // As in `place`: a flag left over from before DECAWM was reset
            // does not survive a printed character.
            self.cursor.pending_wrap = false;
            let r = self.region();
            let right = self.right_limit(&r);
            let (row, col) = (self.cursor.row, self.cursor.col);
            let style = self.pen_style_id();
            let n = self.grid_mut().write_ascii(row, col, right, bytes, style);
            if n == 0 {
                break;
            }
            if let Some(link) = self.cursor.pen.hyperlink {
                self.grid_mut()
                    .set_hyperlink(row, col..col + n as u16, Some(link));
            }
            let last_col = col + n as u16 - 1;
            let last = bytes[n - 1];
            bytes = &bytes[n..];
            if last_col >= right {
                self.cursor.col = right;
                if awm {
                    self.cursor.pending_wrap = true;
                } else {
                    // Without DECAWM every further character overwrites the
                    // last column: only the final one remains.
                    let fin = bytes.last().copied().unwrap_or(last);
                    if !bytes.is_empty() {
                        let style = self.pen_style_id();
                        let _ = self
                            .grid_mut()
                            .write_ascii(row, right, right, &[fin], style);
                        if let Some(link) = self.cursor.pen.hyperlink {
                            self.grid_mut()
                                .set_hyperlink(row, right..right + 1, Some(link));
                        }
                    }
                    self.last_print = Some((row, right, ascii_state()));
                    self.last_char = Some(char::from(fin));
                    return;
                }
            } else {
                self.cursor.col = last_col + 1;
            }
            self.last_print = Some((row, last_col, ascii_state()));
            self.last_char = Some(char::from(last));
        }
    }

    /// Prints a run of non-ASCII characters (each U+00A0 or above) from the
    /// parser's UTF-8 fast path. Must produce exactly the state
    /// `print_char` gives for each character in turn: plain characters
    /// that start a new cluster are written by [`TermState::plain_chars`],
    /// everything else by `print_char`.
    pub(super) fn print_char_run(&mut self, chars: &[char]) {
        let mut i = 0;
        while i < chars.len() {
            i += self.plain_chars(chars.get(i..).unwrap_or_default());
            if let Some(&c) = chars.get(i) {
                self.print_char(c);
                i += 1;
            }
        }
    }

    /// Writes the leading characters of `chars` that `print_char` would
    /// place as new one-row clusters without any special case, and returns
    /// how many it wrote. Such a character is above U+00FF (so no charset
    /// maps it once no single shift is pending), plain (`Props::is_plain`:
    /// it starts a new cluster unless it follows Prepend, which the first
    /// one is checked against) and fits before the right edge (a wide one
    /// needs two columns); the cursor has no pending wrap; IRM is reset and
    /// the pen is neither protected nor linked. It is then exactly
    /// `place(c, w, AFTER_PLAIN)` with no wrap, no insert and no flags.
    /// The run stops after a character that reaches the edge (the next one
    /// would wrap or overwrite). The pen style id is fetched right before
    /// the first write, where `place` fetches it.
    fn plain_chars(&mut self, chars: &[char]) -> usize {
        if self.cursor.pending_wrap
            || self.charsets.single_shift.is_some()
            || self.irm()
            || self.cursor.pen.protected
            || self.cursor.pen.hyperlink.is_some()
        {
            return 0;
        }
        let amb = self.config.ambiguous_wide;
        let r = self.region();
        let right = self.right_limit(&r);
        let row = self.cursor.row;
        let mut col = self.cursor.col;
        if self.last_print.is_some_and(|(_, _, s)| s.joins_plain()) {
            return 0;
        }
        // Width of `c` if it qualifies at column `col`.
        let qualifies = |c: char, col: u16| -> Option<u16> {
            if (c as u32) <= 0xFF {
                return None;
            }
            let p = unicode::props(c);
            if !p.is_plain() {
                return None;
            }
            let w: u16 = if unicode::width_with(p, amb) == 2 {
                2
            } else {
                1
            };
            (w == 1 || col < right).then_some(w)
        };
        let Some(&first) = chars.first() else {
            return 0;
        };
        let Some(mut w) = qualifies(first, col) else {
            return 0;
        };
        let style = self.pen_style_id();
        let grid = self.grid_mut();
        let Some(cells) = grid.arow_mut(row) else {
            return 0;
        };
        let mut n = 0;
        let mut at_edge = false;
        let mut last = (col, first);
        while let Some(&c) = chars.get(n) {
            cells.write_plain(usize::from(col), c, usize::from(w), style);
            n += 1;
            last = (col, c);
            if col + w > right {
                col += w - 1;
                at_edge = true;
                break;
            }
            col += w;
            match chars.get(n).and_then(|&c| qualifies(c, col)) {
                Some(next) => w = next,
                None => break,
            }
        }
        grid.mark_damaged(row);
        self.last_print = Some((row, last.0, GraphemeState::AFTER_PLAIN));
        self.last_char = Some(last.1);
        self.cursor.col = col;
        self.cursor.pending_wrap = at_edge && self.awm();
        n
    }

    /// Cells from the cursor to the end of the screen (REP's clamp).
    fn cells_left(&self) -> u32 {
        let (rows, cols) = (u32::from(self.rows()), u32::from(self.cols()));
        let here = u32::from(self.cursor.row) * cols + u32::from(self.cursor.col);
        (rows * cols).saturating_sub(here).max(1)
    }

    /// REP (`CSI Pn b`, ECMA-48 8.3.103): repeat the last printed graphic
    /// character (the base of the last cluster); the count is clamped to the
    /// cells left on the screen from the cursor.
    pub(super) fn rep(&mut self, csi: &Csi<'_>) {
        let Some(c) = self.last_char else { return };
        let n = u32::from(csi.params.nonzero_or(0, 1)).min(self.cells_left());
        // Already mapped: print without the charset step and without joining.
        let w = if unicode::width(c, self.config.ambiguous_wide) == 2 {
            2
        } else {
            1
        };
        if c.is_ascii() && !c.is_ascii_control() && self.gl_is_ascii() {
            let buf = vec![c as u8; n as usize];
            self.last_print = None;
            self.print_ascii_run(&buf);
            return;
        }
        for _ in 0..n {
            let mut st = GraphemeState::START;
            let _ = st.continues(c);
            self.place(c, w, st);
        }
    }
}

#[cfg(test)]
mod tests {
    //! Spec 3 "ASCII fast path": the executor's `print_ascii` override must
    //! give exactly the state per-character `print` gives, on every corpus
    //! stream and on generated streams. Also behaviour that needs modes or
    //! margins set directly (their setters belong to WP-term-b).

    use super::super::{Mode, TermState};
    use crate::config::Config;
    use crate::grid::{Grid, RowRef, Size};
    use crate::parser::{Csi, Dcs, Osc, Parser, ParserMode, Perform, StringKind};

    /// Forwards every action except `print_ascii`, which takes the default
    /// (per-character) body.
    struct Slow<'a>(&'a mut TermState);

    impl Perform for Slow<'_> {
        fn print(&mut self, c: char) {
            self.0.print(c);
        }
        fn execute(&mut self, b: u8) {
            self.0.execute(b);
        }
        fn csi_dispatch(&mut self, csi: &Csi<'_>) {
            self.0.csi_dispatch(csi);
        }
        fn esc_dispatch(&mut self, i: &[u8], f: u8) {
            self.0.esc_dispatch(i, f);
        }
        fn osc_dispatch(&mut self, osc: &Osc<'_>) {
            self.0.osc_dispatch(osc);
        }
        fn dcs_hook(&mut self, d: &Dcs<'_>) {
            self.0.dcs_hook(d);
        }
        fn dcs_put(&mut self, d: &[u8]) {
            self.0.dcs_put(d);
        }
        fn dcs_unhook(&mut self, a: bool) {
            self.0.dcs_unhook(a);
        }
        fn string_dispatch(&mut self, k: StringKind, p: &[u8]) {
            self.0.string_dispatch(k, p);
        }
        fn vt52_cursor_position(&mut self, l: u8, c: u8) {
            self.0.vt52_cursor_position(l, c);
        }
        fn take_mode_request(&mut self) -> Option<ParserMode> {
            self.0.take_mode_request()
        }
    }

    pub(crate) fn state(size: Size) -> (Parser, TermState) {
        let config = Config {
            size,
            ..Config::default()
        }
        .sanitized();
        (
            Parser::new(&config.limits, config.c1),
            TermState::new(config),
        )
    }

    fn grid_text(g: &Grid) -> Vec<String> {
        let mut out = Vec::new();
        let mut row = |r: RowRef<'_>| {
            let mut s = String::new();
            for c in r.cells() {
                s.push_str(&format!(
                    "{}:{:?}:{:?}:{:?}/",
                    c.text(),
                    c.flags(),
                    c.style(),
                    c.cell().style_id()
                ));
            }
            s.push_str(&format!("w={}", r.wrapped()));
            out.push(s);
        };
        for i in 0..g.history_len() {
            row(g.history_row(i).unwrap());
        }
        for i in 0..g.size().rows {
            row(g.active_row(i).unwrap());
        }
        out
    }

    fn row_text(t: &TermState, row: u16) -> String {
        t.primary
            .active_row(row)
            .unwrap()
            .text()
            .trim_end()
            .to_owned()
    }

    fn assert_same(bytes: &[u8], size: Size, what: &str) {
        assert_same_with(bytes, size, false, what);
    }

    fn assert_same_with(bytes: &[u8], size: Size, ambiguous_wide: bool, what: &str) {
        let config = Config {
            size,
            ambiguous_wide,
            ..Config::default()
        }
        .sanitized();
        let mut pf = Parser::new(&config.limits, config.c1);
        let mut fast = TermState::new(config.clone());
        pf.advance(&mut fast, bytes);
        let mut ps = Parser::new(&config.limits, config.c1);
        let mut slow = TermState::new(config);
        ps.advance(&mut Slow(&mut slow), bytes);
        assert_eq!(fast.cursor, slow.cursor, "{what}: cursor");
        assert_eq!(fast.last_print, slow.last_print, "{what}: last_print");
        assert_eq!(fast.last_char, slow.last_char, "{what}: last_char");
        assert_eq!(fast.active, slow.active, "{what}: screen");
        assert_eq!(fast.replies, slow.replies, "{what}: replies");
        assert_eq!(
            grid_text(&fast.primary),
            grid_text(&slow.primary),
            "{what}: primary grid"
        );
        assert_eq!(
            fast.alternate.as_ref().map(grid_text),
            slow.alternate.as_ref().map(grid_text),
            "{what}: alternate grid"
        );
    }

    fn corpus_streams() -> Vec<(String, Vec<u8>)> {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../vt-conformance/corpus");
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.file_name().is_some_and(|n| n == "stream.bin")
                    && let Ok(b) = std::fs::read(&p)
                {
                    out.push((p.display().to_string(), b));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn fast_path_equals_slow_path_on_corpus() {
        let streams = corpus_streams();
        assert!(streams.len() >= 10, "corpus not found");
        for (name, bytes) in &streams {
            for size in [Size::new(80, 24), Size::new(7, 3), Size::new(1, 1)] {
                assert_same(bytes, size, name);
            }
        }
    }

    #[test]
    fn fast_path_equals_slow_path_on_generated_streams() {
        const PIECES: &[&str] = &[
            "abc",
            "x",
            "0123456789",
            " ",
            "\r",
            "\n",
            "\r\n",
            "\x08",
            "\t",
            "\x1b[H",
            "\x1b[3;4H",
            "\x1b[K",
            "\x1b[1J",
            "\x1b[2@",
            "\x1b[3P",
            "\x1b[2X",
            "\x1b[L",
            "\x1b[M",
            "\x1b[5b",
            "\x1b[?7l",
            "\x1b[?7h",
            "\x1b[4h",
            "\x1b[4l",
            "\x1b[1;31m",
            "\x1b[m",
            "\x1b(0",
            "\x1b(B",
            "\x1bN",
            "\x1b[2;3r",
            "\x1b[r",
            "\u{4e00}",
            "\u{301}",
            "\u{200d}",
            "\u{2764}",
            "\u{fe0f}",
            "\u{1f469}",
            "\u{0600}",
            "\u{1f1ec}",
            "\x1b7",
            "\x1b8",
            "\x1bM",
            "\x1bD",
            "\x1bE",
            "\x1b[S",
            "\x1b[T",
            "\x1b[?1049h",
            "\x1b[?1049l",
            "\x1b]8;;http://x\x1b\\",
            "\x1b]8;;\x1b\\",
            "\x1b[\"q",
            "\x1b[1\"q",
        ];
        let mut x: u32 = 0x1234_5678;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        for round in 0..300 {
            let mut s = String::new();
            for _ in 0..(next() % 200) {
                s.push_str(PIECES[(next() as usize) % PIECES.len()]);
            }
            let size = Size::new(1 + (next() % 12) as u16, 1 + (next() % 5) as u16);
            assert_same(s.as_bytes(), size, &format!("round {round}: {s:?}"));
        }
    }

    /// The non-ASCII run fast path (`print_chars`, `plain_chars`) against
    /// per-character `print`: runs of plain, wide, ambiguous, Latin-1,
    /// combining, Prepend, ZWJ, emoji, regional-indicator, Hangul and Indic
    /// code points, at the edges, with margins, IRM, DECAWM off, pending
    /// wrap, protected pens (DECSCA and SPA), hyperlinks, charsets and
    /// single shifts, split across `advance` calls.
    #[test]
    fn char_run_fast_path_equals_slow_path_on_generated_streams() {
        const PIECES: &[&str] = &[
            "\u{3b1}\u{3b2}\u{3b3}",
            "\u{430}\u{431}",
            "\u{2500}\u{2502}\u{250c}\u{2510}",
            "\u{4e00}\u{4e8c}",
            "\u{4e00}",
            "\u{3042}",
            "\u{e9}",
            "\u{a0}",
            "\u{fc}\u{e8}",
            "\u{2460}\u{2461}",
            "\u{301}",
            "\u{200d}",
            "\u{fe0f}",
            "\u{1f600}",
            "\u{1f469}\u{200d}\u{1f4bb}",
            "\u{2764}\u{fe0f}",
            "\u{1f1ec}\u{1f1e7}",
            "\u{600}",
            "\u{600}\u{3b1}",
            "\u{1100}\u{1161}\u{11a8}",
            "\u{ac00}",
            "\u{915}\u{94d}\u{915}",
            "\u{e000}",
            "a",
            "xy",
            " ",
            "\r\n",
            "\n",
            "\x08",
            "\t",
            "\x1b[H",
            "\x1b[1;7H",
            "\x1b[2;3H",
            "\x1b[9G",
            "\x1b[K",
            "\x1b[2@",
            "\x1b[P",
            "\x1b[3b",
            "\x1b[?7l",
            "\x1b[?7h",
            "\x1b[4h",
            "\x1b[4l",
            "\x1b[?69h\x1b[2;5s",
            "\x1b[?69l",
            "\x1b[2;3r",
            "\x1b[r",
            "\x1b[31m",
            "\x1b[38;2;1;2;3m",
            "\x1b[44m",
            "\x1b[m",
            "\x1b[1\"q",
            "\x1b[0\"q",
            "\x1bV",
            "\x1bW",
            "\x1b]8;;http://x\x1b\\",
            "\x1b]8;;\x1b\\",
            "\x1b(0",
            "\x1b(B",
            "\x1b)0\x0e",
            "\x0f",
            "\x1b*0\x1bN",
            "\x1bO",
            "\x1b7",
            "\x1b8",
            "\x1b[?1049h",
            "\x1b[?1049l",
        ];
        let mut x: u32 = 0x9e37_79b9;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        for round in 0..400 {
            let mut s = String::new();
            for _ in 0..(next() % 120) {
                s.push_str(PIECES[(next() as usize) % PIECES.len()]);
            }
            let size = Size::new(1 + (next() % 12) as u16, 1 + (next() % 5) as u16);
            let amb = next() % 3 == 0;
            assert_same_with(s.as_bytes(), size, amb, &format!("round {round}: {s:?}"));
            // The same bytes split at every few bytes (runs cut mid-way and
            // inside UTF-8 sequences).
            let step = 1 + (next() % 7) as usize;
            let config = Config {
                size,
                ambiguous_wide: amb,
                ..Config::default()
            }
            .sanitized();
            let mut pf = Parser::new(&config.limits, config.c1);
            let mut fast = TermState::new(config.clone());
            for chunk in s.as_bytes().chunks(step) {
                pf.advance(&mut fast, chunk);
            }
            let mut ps = Parser::new(&config.limits, config.c1);
            let mut slow = TermState::new(config);
            ps.advance(&mut Slow(&mut slow), s.as_bytes());
            assert_eq!(fast.cursor, slow.cursor, "split {round}");
            assert_eq!(fast.last_print, slow.last_print, "split {round}");
            assert_eq!(
                grid_text(&fast.primary),
                grid_text(&slow.primary),
                "split {round}"
            );
            assert_eq!(
                fast.alternate.as_ref().map(grid_text),
                slow.alternate.as_ref().map(grid_text),
                "split {round}"
            );
        }
    }

    #[test]
    fn fast_path_without_autowrap_in_insert_mode_and_protected() {
        for (awm, irm, prot) in [
            (false, false, false),
            (true, true, false),
            (false, true, false),
            (true, false, true),
        ] {
            for bytes in [
                &b"abcdefghij"[..],
                b"ab\x1b[1;2Hxyzw",
                b"\x1b[1;4Habcdefg\r\nhi",
            ] {
                let size = Size::new(5, 3);
                let (mut pf, mut fast) = state(size);
                let (mut ps, mut slow) = state(size);
                for t in [&mut fast, &mut slow] {
                    t.modes.set(Mode::Dec(7), awm);
                    t.modes.set(Mode::Ansi(4), irm);
                    t.cursor.pen.protected = prot;
                }
                pf.advance(&mut fast, bytes);
                ps.advance(&mut Slow(&mut slow), bytes);
                assert_eq!(fast.cursor, slow.cursor, "{awm} {irm} {bytes:?}");
                assert_eq!(grid_text(&fast.primary), grid_text(&slow.primary));
            }
        }
    }

    #[test]
    fn decawm_off_overwrites_last_column() {
        // VT510 DECAWM reset: characters at the right margin replace the
        // last character; the cursor stays and no flag is set. A wide
        // character that does not fit is placed in the last two columns.
        let (mut p, mut t) = state(Size::new(5, 2));
        t.modes.set(Mode::Dec(7), false);
        p.advance(&mut t, "abcdefg\u{4e00}".as_bytes());
        assert_eq!(row_text(&t, 0), "abc\u{4e00}");
        assert_eq!(
            (t.cursor.row, t.cursor.col, t.cursor.pending_wrap),
            (0, 4, false)
        );
        assert!(!t.primary.active_row(0).unwrap().wrapped());
    }

    #[test]
    fn irm_inserts() {
        // ECMA-48 7.2.10 IRM: characters shift right; overflow is lost.
        let (mut p, mut t) = state(Size::new(5, 2));
        p.advance(&mut t, b"abcde\x1b[1;2H");
        t.modes.set(Mode::Ansi(4), true);
        p.advance(&mut t, "X\u{4e00}".as_bytes());
        assert_eq!(row_text(&t, 0), "aX\u{4e00}b");
    }

    #[test]
    fn printing_respects_left_right_margins() {
        // VT510 DECSLRM: with DECLRMM, wrapping happens at the right margin
        // and resumes at the left margin; the row is not soft-wrapped (it
        // did not wrap at the screen edge).
        let (mut p, mut t) = state(Size::new(8, 3));
        t.modes.set(Mode::Dec(69), true);
        t.margins.left = 2;
        t.margins.right = 4;
        p.advance(&mut t, b"\x1b[1;3Habcdef");
        assert_eq!(row_text(&t, 0), "  abc");
        assert_eq!(row_text(&t, 1), "  def");
        assert!(!t.primary.active_row(0).unwrap().wrapped());
        // Outside the margins the screen edge applies.
        p.advance(&mut t, b"\x1b[3;7Hxy");
        assert_eq!(row_text(&t, 2), "      xy");
        assert_eq!(
            (t.cursor.row, t.cursor.col, t.cursor.pending_wrap),
            (2, 7, true)
        );
    }

    #[test]
    fn wrap_scrolls_only_the_region() {
        // DEC STD 070: auto-wrap at the bottom margin scrolls the region.
        let (mut p, mut t) = state(Size::new(3, 4));
        t.margins.top = 1;
        t.margins.bottom = 2;
        p.advance(&mut t, b"top\x1b[4;1Hbot\x1b[3;1Habcdef");
        assert_eq!(row_text(&t, 0), "top");
        assert_eq!(row_text(&t, 1), "abc");
        assert_eq!(row_text(&t, 2), "def");
        assert_eq!(row_text(&t, 3), "bot");
        assert_eq!(t.primary.history_len(), 0);
    }

    #[test]
    fn charset_mapping() {
        // VT100 User Guide table 3-9: DEC Special Graphics.
        let (mut p, mut t) = state(Size::new(8, 2));
        t.charsets.g[0] = super::Charset::DecSpecialGraphics;
        p.advance(&mut t, b"lqk_a");
        assert_eq!(row_text(&t, 0), "\u{250c}\u{2500}\u{2510}\u{a0}\u{2592}");
        // REP repeats the mapped character.
        p.advance(&mut t, b"\x1b[2b");
        assert_eq!(
            row_text(&t, 0),
            "\u{250c}\u{2500}\u{2510}\u{a0}\u{2592}\u{2592}\u{2592}"
        );
        // Single shift: one character from G2, then back to G0.
        let (mut p, mut t) = state(Size::new(8, 2));
        t.charsets.g[2] = super::Charset::Uk;
        t.charsets.single_shift = Some(2);
        p.advance(&mut t, b"##");
        assert_eq!(row_text(&t, 0), "\u{a3}#");
    }

    #[test]
    fn protected_pen_marks_cells() {
        let (mut p, mut t) = state(Size::new(8, 2));
        t.cursor.pen.protected = true;
        p.advance(&mut t, b"ab");
        let c = t.primary.cell_at(0, 1).unwrap();
        assert!(c.flags().contains(crate::grid::CellFlags::PROTECTED));
    }
}
