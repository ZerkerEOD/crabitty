//! Crate-internal mutation contract between the executor (`term`) and the
//! grid. Owned by WP-grid; called only by `term`.
//!
//! These signatures are fixed by the Phase 1 spec so that the executor work
//! packages can be written in parallel with the grid. Every function clamps
//! its coordinates to the grid and never panics: a row outside the active
//! area makes the call a no-op, column ranges are cut to the row, and counts
//! are cut to the region. Every function that changes a row marks that row
//! damaged; anything that moves rows marks full damage.
//!
//! Wide-character integrity is the grid's job: any write or erase that
//! overwrites one half of a wide character blanks the other half (with the
//! style of the overwritten half), as xterm and DEC STD 070 erase do.
//! Operations that move cells sideways (ICH, DCH, horizontal-margin scrolls)
//! first blank a wide character cut by the moving block's edge, then blank
//! any half whose partner was shifted out.
//!
//! Side tables (grapheme tails, hyperlink spans) always agree with the cell
//! flags after each call, except inside `row_mut`, whose caller is
//! responsible.

// The executor work packages call these as they land; until then they are
// only referenced by the spec and the grid's tests.
#![allow(dead_code)]

use std::ops::Range;

use super::{
    Cell, CellFlags, Grid, HyperlinkId, LineAttr, PromptMark, Row, Screen, Size, Style, StyleId,
};

/// A scroll region: rows `top..=bottom`, columns `left..=right`, all
/// 0-based and inclusive, as set by DECSTBM and DECSLRM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Region {
    pub top: u16,
    pub bottom: u16,
    pub left: u16,
    pub right: u16,
}

impl Region {
    /// The whole screen.
    pub fn full(size: Size) -> Self {
        Self {
            top: 0,
            bottom: size.rows.saturating_sub(1),
            left: 0,
            right: size.cols.saturating_sub(1),
        }
    }
}

/// A point the grid keeps track of across a resize (the cursor, the saved
/// cursors). On return it holds the new position, clamped into the grid.
/// `anchors[0]`, if present, is the live cursor: its row is kept in the
/// active area and its logical line is not trimmed left of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Anchor {
    pub row: u16,
    pub col: u16,
}

/// A cell position that may lie in scrollback, carried across a resize
/// like an [`Anchor`] (image placements, inline-images spec 7.3). `row` is
/// relative to the top of the active area (negative: scrollback, `-1` the
/// newest history row). On return `alive` is false when the row no longer
/// exists (dropped by reflow, truncation or the scrollback caps).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReflowMark {
    pub row: i64,
    pub col: u16,
    pub alive: bool,
}

impl Grid {
    /// Interns `style`, returning its id. Deterministic; may trigger a style
    /// collection, which frees ids no cell uses. Ids of live styles never
    /// change, and the last few ids returned are kept alive, so the
    /// executor's cached pen id stays valid across a collection.
    pub(crate) fn intern_style(&mut self, style: &Style) -> StyleId {
        if let Some(id) = self.styles.lookup(style) {
            self.styles.touch(id);
            return id;
        }
        if self.styles.wants_collection() {
            self.collect_styles();
        }
        let id = self.styles.insert(*style);
        self.styles.touch(id);
        id
    }

    /// Mark-and-sweep over every row: frees the styles no cell refers to.
    pub(crate) fn collect_styles(&mut self) {
        let mut marked = vec![false; self.styles.slot_count()];
        for row in self.history.iter().chain(self.active.iter()) {
            for c in row.cells() {
                if let Some(m) = marked.get_mut(c.style_id().0 as usize) {
                    *m = true;
                }
            }
        }
        self.styles.sweep(&mut marked);
    }

    /// Writes printable ASCII `bytes` starting at (`row`, `col`) with `style`,
    /// stopping at column `right` inclusive. Returns how many bytes were
    /// written. The fast path: no width lookup, no side table. A byte outside
    /// 0x20..=0x7E is stored as U+FFFD.
    pub(crate) fn write_ascii(
        &mut self,
        row: u16,
        col: u16,
        right: u16,
        bytes: &[u8],
        style: StyleId,
    ) -> usize {
        let right = right.min(self.size.cols.saturating_sub(1));
        if col > right {
            return 0;
        }
        let n = bytes.len().min(usize::from(right - col) + 1);
        let Some(r) = self.arow_mut(row) else {
            return 0;
        };
        r.write_ascii(usize::from(col), &bytes[..n], style);
        self.mark_damaged(row);
        n
    }

    /// Writes one cluster's first code point `c` of `width` 1 or 2 at
    /// (`row`, `col`). Width 2 also writes the spacer at `col + 1`; the caller
    /// guarantees it fits (if it does not, nothing is written). `flags` may
    /// carry `PROTECTED` and `HYPERLINK`; other flags are ignored. Without
    /// `HYPERLINK` any link on the cells is removed; with it, the cells keep
    /// the coverage set by [`Grid::set_hyperlink`], before or after.
    pub(crate) fn write_char(
        &mut self,
        row: u16,
        col: u16,
        c: char,
        width: u8,
        style: StyleId,
        flags: CellFlags,
    ) {
        let w = if width >= 2 { 2 } else { 1 };
        let flags = CellFlags::from_bits(
            flags.bits() & (CellFlags::PROTECTED.bits() | CellFlags::HYPERLINK.bits()),
        );
        let Some(r) = self.arow_mut(row) else {
            return;
        };
        if usize::from(col) + w > r.cells().len() {
            return;
        }
        r.write_char(usize::from(col), c, w, style, flags);
        self.mark_damaged(row);
    }

    /// Appends code point `c` to the cluster at (`row`, `col`). Returns false
    /// (and changes nothing) when the cell is empty or the cluster already has
    /// `max_codepoints`.
    pub(crate) fn append_to_cluster(
        &mut self,
        row: u16,
        col: u16,
        c: char,
        max_codepoints: usize,
    ) -> bool {
        let Some(r) = self.arow_mut(row) else {
            return false;
        };
        // Hard cap of `Limits::grapheme_max_codepoints` (spec 7), whatever the caller passes.
        let ok = r.append_to_cluster(usize::from(col), c, max_codepoints.min(256));
        if ok {
            self.mark_damaged(row);
        }
        ok
    }

    /// Widens the single-width cluster at (`row`, `col`) to two columns (VS16
    /// after a text-presentation emoji, spec "Width"). Returns false if
    /// `col + 1` is beyond `right`, or the cell is empty or already part of a
    /// wide character; the caller then wraps the cluster.
    pub(crate) fn widen_cluster(&mut self, row: u16, col: u16, right: u16) -> bool {
        let right = right.min(self.size.cols.saturating_sub(1));
        if col >= right {
            return false;
        }
        let Some(r) = self.arow_mut(row) else {
            return false;
        };
        let c = usize::from(col);
        let Some(cell) = r.cells().get(c).copied() else {
            return false;
        };
        let f = cell.flags();
        if cell.is_empty()
            || f.contains(CellFlags::WIDE)
            || f.contains(CellFlags::SPACER)
            || f.contains(CellFlags::WRAP_SPACER)
        {
            return false;
        }
        r.prepare_overwrite(c + 1, c + 2);
        r.blank_range(c + 1, c + 2, cell.style_id());
        let spacer_flags = if f.contains(CellFlags::PROTECTED) {
            CellFlags::SPACER | CellFlags::PROTECTED
        } else {
            CellFlags::SPACER
        };
        let link = r.hyperlink(col);
        let cells = r.cells_mut();
        cells[c] = cell.with_flags(f | CellFlags::WIDE);
        cells[c + 1] = Cell::new(None, cell.style_id(), spacer_flags);
        if link.is_some() {
            r.set_link(c + 1, c + 2, link);
        }
        self.mark_damaged(row);
        true
    }

    /// Marks (`row`, `col`) as a wrap spacer: a wide character did not fit.
    pub(crate) fn set_wrap_spacer(&mut self, row: u16, col: u16, style: StyleId) {
        let Some(r) = self.arow_mut(row) else {
            return;
        };
        let c = usize::from(col);
        if c >= r.cells().len() {
            return;
        }
        r.prepare_overwrite(c, c + 1);
        r.blank_range(c, c + 1, style);
        r.cells_mut()[c] = Cell::new(None, style, CellFlags::WRAP_SPACER);
        self.mark_damaged(row);
    }

    /// Sets or clears the soft-wrap flag of active row `row`.
    pub(crate) fn set_wrapped(&mut self, row: u16, wrapped: bool) {
        if let Some(r) = self.arow_mut(row) {
            r.set_wrapped(wrapped);
            self.mark_damaged(row);
        }
    }

    /// Erases `cols` of `row` to blanks carrying `style` (background colour
    /// erase). With `selective`, cells flagged `PROTECTED` are kept (DECSED,
    /// DECSEL, DECSERA). Clears grapheme and hyperlink entries of erased
    /// cells. Erasing the last column clears the row's wrap flag. OSC 133
    /// marks stay: they describe the row, not its cells.
    pub(crate) fn erase(&mut self, row: u16, cols: Range<u16>, style: StyleId, selective: bool) {
        let ncols = self.size.cols;
        let end = cols.end.min(ncols);
        let start = cols.start.min(end);
        if start == end {
            return;
        }
        let Some(r) = self.arow_mut(row) else {
            return;
        };
        let (s, e) = (usize::from(start), usize::from(end));
        if selective {
            for c in s..e {
                if !r.cells()[c].flags().contains(CellFlags::PROTECTED) {
                    r.prepare_overwrite(c, c + 1);
                    r.blank_range(c, c + 1, style);
                }
            }
        } else {
            r.prepare_overwrite(s, e);
            r.blank_range(s, e, style);
        }
        if end == ncols {
            r.set_wrapped(false);
        }
        self.mark_damaged(row);
    }

    /// Erases whole rows `rows` (ED and DECSED over full lines).
    pub(crate) fn erase_rows(&mut self, rows: Range<u16>, style: StyleId, selective: bool) {
        let end = rows.end.min(self.size.rows);
        for row in rows.start.min(end)..end {
            self.erase(row, 0..self.size.cols, style, selective);
        }
    }

    /// Inserts `n` blanks at `col`, shifting cells up to `right` inclusive to
    /// the right; cells pushed past `right` are lost (ICH, DECIC per row).
    pub(crate) fn insert_blanks(&mut self, row: u16, col: u16, right: u16, n: u16, style: StyleId) {
        let right = right.min(self.size.cols.saturating_sub(1));
        if col > right || n == 0 {
            return;
        }
        let Some(r) = self.arow_mut(row) else {
            return;
        };
        r.shift_right(
            usize::from(col),
            usize::from(right) + 1,
            usize::from(n),
            style,
        );
        self.mark_damaged(row);
    }

    /// Deletes `n` cells at `col`, shifting cells up to `right` inclusive to
    /// the left and filling with blanks (DCH, DECDC per row).
    pub(crate) fn delete_cells(&mut self, row: u16, col: u16, right: u16, n: u16, style: StyleId) {
        let right = right.min(self.size.cols.saturating_sub(1));
        if col > right || n == 0 {
            return;
        }
        let Some(r) = self.arow_mut(row) else {
            return;
        };
        r.shift_left(
            usize::from(col),
            usize::from(right) + 1,
            usize::from(n),
            style,
        );
        self.mark_damaged(row);
    }

    /// Scrolls `region` up by `n` rows, filling with blank rows of `style`.
    /// On the primary grid, when the region is the full width and starts at
    /// row 0, the rows scrolled out go to scrollback (xterm behaviour; DEC STD
    /// 070 has no scrollback). Otherwise they are discarded.
    pub(crate) fn scroll_up(&mut self, region: Region, n: u16, style: StyleId) {
        self.scroll_up_inner(region, n, style, true);
    }

    /// Deletes `n` lines at the top of `region` (DL: the region's top is the
    /// cursor row). Like [`Grid::scroll_up`] but never feeds scrollback.
    pub(crate) fn delete_lines(&mut self, region: Region, n: u16, style: StyleId) {
        self.scroll_up_inner(region, n, style, false);
    }

    /// Inserts `n` blank lines at the top of `region` (IL). The same as
    /// [`Grid::scroll_down`].
    pub(crate) fn insert_lines(&mut self, region: Region, n: u16, style: StyleId) {
        self.scroll_down(region, n, style);
    }

    /// Scrolls `region` down by `n` rows, filling the top with blank rows.
    pub(crate) fn scroll_down(&mut self, region: Region, n: u16, style: StyleId) {
        let Some(r) = self.clamp_region(region) else {
            return;
        };
        let h = r.bottom - r.top + 1;
        let n = n.min(h);
        if n == 0 {
            return;
        }
        self.full_damage = true;
        if !self.is_full_width(r) {
            self.scroll_cols(r, n, style, false);
            return;
        }
        let cols = self.size.cols;
        for i in 0..n {
            if let Some(row) = self.arow_mut(r.bottom - i) {
                row.reset(cols, style);
            }
        }
        // Move the n cleared bottom rows to the top.
        self.rotate_up(r.top, r.bottom, h - n);
    }

    fn scroll_up_inner(&mut self, region: Region, n: u16, style: StyleId, history: bool) {
        let Some(r) = self.clamp_region(region) else {
            return;
        };
        let h = r.bottom - r.top + 1;
        let n = n.min(h);
        if n == 0 {
            return;
        }
        self.full_damage = true;
        if !self.is_full_width(r) {
            self.scroll_cols(r, n, style, true);
            return;
        }
        let to_history = history && self.kind == Screen::Primary && r.top == 0;
        let cols = self.size.cols;
        let rows = self.active.len();
        if r.top == 0 && usize::from(r.bottom) + 1 == rows {
            // Full screen: rotate the ring.
            for _ in 0..n {
                let p = self.top;
                if to_history {
                    self.retire_to_history(p);
                }
                self.active[p].reset(cols, style);
                self.top = if p + 1 == rows { 0 } else { p + 1 };
            }
            return;
        }
        for i in 0..n {
            let Some(p) = self.phys(r.top + i) else {
                continue;
            };
            if to_history {
                self.retire_to_history(p);
            }
            self.active[p].reset(cols, style);
        }
        self.rotate_up(r.top, r.bottom, n);
    }

    /// Scrolls the columns `left..=right` of rows `top..=bottom` by `n`
    /// (horizontal margins set: rows stay, cells move between them).
    fn scroll_cols(&mut self, r: Region, n: u16, style: StyleId, up: bool) {
        let (l, e) = (usize::from(r.left), usize::from(r.right) + 1);
        for row in r.top..=r.bottom {
            if let Some(x) = self.arow_mut(row) {
                x.split_edges(l, e);
            }
        }
        let h = r.bottom - r.top + 1;
        for k in 0..h - n {
            let (dst, src) = if up {
                (r.top + k, r.top + k + n)
            } else {
                (r.bottom - k, r.bottom - k - n)
            };
            let (Some(pd), Some(ps)) = (self.phys(dst), self.phys(src)) else {
                continue;
            };
            if pd == ps {
                continue;
            }
            let (d, s) = two_mut(&mut self.active, pd, ps);
            if !d.has_extras() && !s.has_extras() {
                d.cells_mut()[l..e].copy_from_slice(&s.cells()[l..e]);
            } else {
                let rich = s.extract(l, e);
                d.put(l, &rich);
            }
        }
        for k in 0..n {
            let row = if up { r.bottom - k } else { r.top + k };
            if let Some(x) = self.arow_mut(row) {
                x.blank_range(l, e, style);
            }
        }
    }

    fn is_full_width(&self, r: Region) -> bool {
        r.left == 0 && r.right + 1 >= self.size.cols
    }

    /// Clamps a region into the grid; `None` if it is empty.
    fn clamp_region(&self, r: Region) -> Option<Region> {
        let bottom = r.bottom.min(self.size.rows.saturating_sub(1));
        let right = r.right.min(self.size.cols.saturating_sub(1));
        (r.top <= bottom && r.left <= right).then_some(Region {
            top: r.top,
            bottom,
            left: r.left,
            right,
        })
    }

    /// Rotates logical rows `top..=bottom` up by `k` (row `top + k` becomes
    /// row `top`), by swapping row structs only.
    fn rotate_up(&mut self, top: u16, bottom: u16, k: u16) {
        let h = bottom - top + 1;
        let k = k % h;
        if k == 0 {
            return;
        }
        self.reverse_rows(top, top + k - 1);
        self.reverse_rows(top + k, bottom);
        self.reverse_rows(top, bottom);
    }

    fn reverse_rows(&mut self, mut a: u16, mut b: u16) {
        while a < b {
            if let (Some(pa), Some(pb)) = (self.phys(a), self.phys(b)) {
                self.active.swap(pa, pb);
            }
            a += 1;
            b -= 1;
        }
    }

    /// Sets a DEC line attribute. Changing from single width to a
    /// double-width attribute blanks the right half of the row (DEC STD 070:
    /// characters beyond the half-width margin are lost).
    pub(crate) fn set_line_attr(&mut self, row: u16, attr: LineAttr) {
        let Some(r) = self.arow_mut(row) else {
            return;
        };
        if attr != LineAttr::Single && r.line_attr() == LineAttr::Single {
            let n = r.cells().len();
            let half = n / 2;
            r.prepare_overwrite(half, n);
            r.blank_range(half, n, StyleId::DEFAULT);
        }
        r.set_line_attr(attr);
        self.mark_damaged(row);
    }

    /// Attaches (or with `None`, removes) a hyperlink over `cols` of `row`.
    pub(crate) fn set_hyperlink(&mut self, row: u16, cols: Range<u16>, link: Option<HyperlinkId>) {
        let Some(r) = self.arow_mut(row) else {
            return;
        };
        r.set_link(usize::from(cols.start), usize::from(cols.end), link);
        self.mark_damaged(row);
    }

    /// Records an OSC 133 mark on active row `row`. The column is clamped to
    /// the row; past [`MAX_MARKS_PER_ROW`](super::MAX_MARKS_PER_ROW) marks the
    /// oldest is dropped.
    pub(crate) fn add_prompt_mark(&mut self, row: u16, mut mark: PromptMark) {
        mark.col = mark.col.min(self.size.cols.saturating_sub(1));
        if let Some(r) = self.arow_mut(row) {
            r.add_mark(mark);
            self.mark_damaged(row);
        }
    }

    /// Escape hatch for rectangular operations (DECCRA, DECFRA, DECCARA,
    /// DECRARA): direct access to an active row. The caller must call
    /// [`Grid::mark_damaged`] and keep wide-character integrity itself.
    pub(crate) fn row_mut(&mut self, row: u16) -> Option<&mut Row> {
        self.arow_mut(row)
    }

    /// Marks active row `row` damaged.
    pub(crate) fn mark_damaged(&mut self, row: u16) {
        if row < self.size.rows
            && let Some(w) = self.damage.get_mut(usize::from(row / 64))
        {
            *w |= 1 << (row % 64);
        }
    }

    /// Marks everything damaged.
    pub(crate) fn mark_full_damage(&mut self) {
        self.full_damage = true;
    }

    /// Clears damage after the renderer has consumed it.
    pub(crate) fn clear_damage(&mut self) {
        self.full_damage = false;
        self.damage.iter_mut().for_each(|w| *w = 0);
    }

    /// Drops all scrollback (ED 3, xterm). Row ids are not reused.
    pub(crate) fn clear_history(&mut self) {
        self.first_id += self.history.len() as u64;
        self.history = std::collections::VecDeque::new();
        self.history_bytes = 0;
        // The mirrored engine cleared its older rows too.
        self.omitted = 0;
    }

    /// Blanks every active row, clears history, the style table and damage
    /// (RIS). Scrollback caps and the geometry epoch are kept; row ids
    /// continue after the old ones.
    pub(crate) fn reset(&mut self) {
        let next_id = self.first_id + self.history.len() as u64 + self.active.len() as u64;
        let (rows, bytes) = (self.max_history_rows, self.max_history_bytes);
        let epoch = self.epoch;
        let generation = self.styles.generation();
        *self = Self::new(self.kind, self.size);
        self.styles.follow_generation(generation);
        self.max_history_rows = rows;
        self.max_history_bytes = bytes;
        self.epoch = epoch;
        self.first_id = next_id;
    }

    /// Applies new scrollback caps, evicting the oldest rows if needed.
    /// `u32::MAX` rows or `u64::MAX` bytes set no limit of that kind
    /// ([`Limits`](crate::config::Limits)); nothing is allocated ahead.
    pub(crate) fn set_history_limits(&mut self, rows: u32, bytes: u64) {
        self.max_history_rows = rows;
        self.max_history_bytes = bytes;
        let _ = self.enforce_history_caps();
        self.clamp_omitted();
    }

    /// Resizes. The primary grid reflows; the alternate truncates and pads.
    /// The exact rules are in the spec, "Resize and reflow". `anchors` are
    /// remapped in place (`anchors[0]` is the cursor). Starts a new geometry
    /// epoch and sets full damage.
    pub(crate) fn resize(&mut self, size: Size, anchors: &mut [Anchor]) {
        self.resize_with_marks(size, anchors, &mut []);
    }

    /// [`Grid::resize`] that also carries `marks` (positions that may lie in
    /// scrollback) through the reflow or truncation.
    pub(crate) fn resize_with_marks(
        &mut self,
        size: Size,
        anchors: &mut [Anchor],
        marks: &mut [ReflowMark],
    ) {
        let size = crate::config::clamp_size(size);
        match self.kind {
            Screen::Primary => self.resize_reflow(size, anchors, marks),
            Screen::Alternate => self.resize_truncate(size, anchors, marks),
        }
        self.size = size;
        self.top = 0;
        self.damage = vec![0; usize::from(size.rows).div_ceil(64)];
        self.full_damage = true;
        self.epoch += 1;
        for a in anchors.iter_mut() {
            a.row = a.row.min(size.rows - 1);
            a.col = a.col.min(size.cols - 1);
        }
    }

    /// The raw cell at an active position, for reports (DECRQCRA) and the
    /// executor's own reads.
    pub(crate) fn cell_at(&self, row: u16, col: u16) -> Option<Cell> {
        self.arow(row)?.cells().get(usize::from(col)).copied()
    }

    /// Calls `f` on every stored row, scrollback first.
    pub(crate) fn for_each_row(&self, mut f: impl FnMut(&Row)) {
        self.history.iter().for_each(&mut f);
        self.active.iter().for_each(f);
    }
}

/// Two distinct elements of a slice, mutably.
fn two_mut<T>(v: &mut [T], a: usize, b: usize) -> (&mut T, &mut T) {
    debug_assert_ne!(a, b);
    if a < b {
        let (x, y) = v.split_at_mut(b);
        (&mut x[a], &mut y[0])
    } else {
        let (x, y) = v.split_at_mut(a);
        (&mut y[0], &mut x[b])
    }
}
