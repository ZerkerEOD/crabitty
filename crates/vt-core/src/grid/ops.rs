//! Crate-internal mutation contract between the executor (`term`) and the
//! grid. Owned by WP-grid; called only by `term`.
//!
//! These signatures are fixed by the Phase 1 spec so that the executor work
//! packages can be written in parallel with the grid. Every function clamps
//! its coordinates to the grid and never panics. Every function that changes a
//! row marks that row damaged; anything that moves rows marks full damage.
//!
//! Wide-character integrity is the grid's job: any write or erase that
//! overwrites one half of a wide character blanks the other half (with the
//! style of the overwritten half), as xterm and DEC STD 070 erase do.

// The executor work packages call these as they land; until then they are
// only referenced by the spec.
#![allow(dead_code)]

use std::ops::Range;

use super::{Cell, CellFlags, Grid, HyperlinkId, LineAttr, PromptMark, Row, Size, Style, StyleId};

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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Anchor {
    pub row: u16,
    pub col: u16,
}

impl Grid {
    /// Interns `style`, returning its id. Deterministic; may trigger a style
    /// collection (which rewrites cells, never visible to readers).
    pub(crate) fn intern_style(&mut self, style: &Style) -> StyleId {
        let _ = style;
        StyleId::DEFAULT
    }

    /// Writes printable ASCII `bytes` starting at (`row`, `col`) with `style`,
    /// stopping at column `right` inclusive. Returns how many bytes were
    /// written. The fast path: no width lookup, no side table.
    pub(crate) fn write_ascii(
        &mut self,
        row: u16,
        col: u16,
        right: u16,
        bytes: &[u8],
        style: StyleId,
    ) -> usize {
        let _ = (row, col, right, bytes, style);
        0
    }

    /// Writes one cluster's first code point `c` of `width` 1 or 2 at
    /// (`row`, `col`). Width 2 also writes the spacer at `col + 1`; the caller
    /// guarantees it fits. `flags` may carry `PROTECTED` and `HYPERLINK`
    /// (with the span set separately).
    pub(crate) fn write_char(
        &mut self,
        row: u16,
        col: u16,
        c: char,
        width: u8,
        style: StyleId,
        flags: CellFlags,
    ) {
        let _ = (row, col, c, width, style, flags);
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
        let _ = (row, col, c, max_codepoints);
        false
    }

    /// Widens the single-width cluster at (`row`, `col`) to two columns (VS16
    /// after a text-presentation emoji, spec "Width"). Returns false if
    /// `col + 1` is beyond `right`; the caller then wraps the cluster.
    pub(crate) fn widen_cluster(&mut self, row: u16, col: u16, right: u16) -> bool {
        let _ = (row, col, right);
        false
    }

    /// Marks (`row`, `col`) as a wrap spacer: a wide character did not fit.
    pub(crate) fn set_wrap_spacer(&mut self, row: u16, col: u16, style: StyleId) {
        let _ = (row, col, style);
    }

    /// Sets or clears the soft-wrap flag of active row `row`.
    pub(crate) fn set_wrapped(&mut self, row: u16, wrapped: bool) {
        let _ = (row, wrapped);
    }

    /// Erases `cols` of `row` to blanks carrying `style` (background colour
    /// erase). With `selective`, cells flagged `PROTECTED` are kept (DECSED,
    /// DECSEL, DECSERA). Clears grapheme and hyperlink entries of erased
    /// cells. Erasing the last column clears the row's wrap flag.
    pub(crate) fn erase(&mut self, row: u16, cols: Range<u16>, style: StyleId, selective: bool) {
        let _ = (row, cols, style, selective);
    }

    /// Inserts `n` blanks at `col`, shifting cells up to `right` inclusive to
    /// the right; cells pushed past `right` are lost (ICH, DECIC per row).
    pub(crate) fn insert_blanks(&mut self, row: u16, col: u16, right: u16, n: u16, style: StyleId) {
        let _ = (row, col, right, n, style);
    }

    /// Deletes `n` cells at `col`, shifting cells up to `right` inclusive to
    /// the left and filling with blanks (DCH, DECDC per row).
    pub(crate) fn delete_cells(&mut self, row: u16, col: u16, right: u16, n: u16, style: StyleId) {
        let _ = (row, col, right, n, style);
    }

    /// Scrolls `region` up by `n` rows, filling with blank rows of `style`.
    /// On the primary grid, when the region is the full width and starts at
    /// row 0, the rows scrolled out go to scrollback (xterm behaviour; DEC STD
    /// 070 has no scrollback). Otherwise they are discarded.
    pub(crate) fn scroll_up(&mut self, region: Region, n: u16, style: StyleId) {
        let _ = (region, n, style);
    }

    /// Scrolls `region` down by `n` rows, filling the top with blank rows.
    pub(crate) fn scroll_down(&mut self, region: Region, n: u16, style: StyleId) {
        let _ = (region, n, style);
    }

    /// Sets a DEC line attribute. Changing to a double-width attribute blanks
    /// the right half of the row (DEC STD 070).
    pub(crate) fn set_line_attr(&mut self, row: u16, attr: LineAttr) {
        let _ = (row, attr);
    }

    /// Attaches (or with `None`, removes) a hyperlink over `cols` of `row`.
    pub(crate) fn set_hyperlink(&mut self, row: u16, cols: Range<u16>, link: Option<HyperlinkId>) {
        let _ = (row, cols, link);
    }

    /// Records an OSC 133 mark on active row `row`.
    pub(crate) fn add_prompt_mark(&mut self, row: u16, mark: PromptMark) {
        let _ = (row, mark);
    }

    /// Escape hatch for rectangular operations (DECCRA, DECFRA, DECCARA,
    /// DECRARA): direct access to an active row. The caller must call
    /// [`Grid::mark_damaged`] and keep wide-character integrity itself.
    pub(crate) fn row_mut(&mut self, row: u16) -> Option<&mut Row> {
        self.active.get_mut(usize::from(row))
    }

    /// Marks active row `row` damaged.
    pub(crate) fn mark_damaged(&mut self, row: u16) {
        if let Some(w) = self.damage.get_mut(usize::from(row / 64)) {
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

    /// Drops all scrollback (ED 3, xterm).
    pub(crate) fn clear_history(&mut self) {
        self.history.clear();
    }

    /// Blanks every active row, clears history, the style table and damage
    /// (RIS).
    pub(crate) fn reset(&mut self) {
        *self = Self::new(self.kind, self.size);
    }

    /// Applies new scrollback caps, evicting the oldest rows if needed.
    pub(crate) fn set_history_limits(&mut self, rows: u32, bytes: u64) {
        let _ = (rows, bytes);
    }

    /// Resizes. The primary grid reflows; the alternate truncates and pads.
    /// The exact rules are in the spec, "Resize and reflow". `anchors` are
    /// remapped in place. Starts a new geometry epoch and sets full damage.
    pub(crate) fn resize(&mut self, size: Size, anchors: &mut [Anchor]) {
        let _ = anchors;
        let kind = self.kind;
        let epoch = self.epoch + 1;
        *self = Self::new(kind, size);
        self.epoch = epoch;
    }

    /// The raw cell at an active position, for reports (DECRQCRA) and the
    /// executor's own reads.
    pub(crate) fn cell_at(&self, row: u16, col: u16) -> Option<Cell> {
        self.active
            .get(usize::from(row))?
            .cells()
            .get(usize::from(col))
            .copied()
    }
}
