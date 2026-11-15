//! Screen storage: cells, rows, the active area, scrollback, reflow and
//! damage.
//!
//! A terminal has two [`Grid`]s: primary (with scrollback, reflows on resize)
//! and alternate (no scrollback, never reflows). Everything here is the
//! **read API** used by the renderer, the snapshotter and tests. Mutation goes
//! through the crate-internal contract in `ops.rs`, which only the executor
//! calls.
//!
//! Storage (spec "Row storage"): the active area is a ring of `rows` rows;
//! scrolling the full screen rotates the ring and moves the top row into the
//! scrollback ring without copying cells. When scrollback is full, the evicted
//! row's buffer is reused for the new bottom row, so steady-state output
//! allocates nothing.

mod cell;
mod hyperlink;
pub(crate) mod ops;
mod row;
mod style;

pub use cell::{Cell, CellFlags};
pub use hyperlink::{Hyperlink, HyperlinkId};
pub use row::{LineAttr, LinkSpan, PromptKind, PromptMark, Row, RowError};
pub use style::{Attributes, Color, Rgb, Style, StyleId, StyleTable, Underline, xterm_palette};

use std::collections::VecDeque;

/// Grid size in character cells.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Size {
    /// Number of columns. Always at least 1 for a live engine.
    pub cols: u16,
    /// Number of rows. Always at least 1 for a live engine.
    pub rows: u16,
}

impl Size {
    /// Creates a size from columns and rows.
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self { cols, rows }
    }
}

/// Which screen buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Screen {
    /// The normal screen, which feeds scrollback and reflows.
    #[default]
    Primary,
    /// The alternate screen (xterm private modes 47, 1047, 1049).
    Alternate,
}

/// Absolute row identifier within one geometry epoch.
///
/// Row ids increase by one per row ever pushed into the grid and are never
/// reused, even after eviction (ADR 0115 history paging). The active row `r`
/// has id `first_active_id + r`. Every resize starts a new geometry epoch, in
/// which ids are renumbered from the oldest surviving row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RowId(pub u64);

/// Renderer damage since the last [`Terminal::clear_damage`](crate::Terminal::clear_damage).
///
/// Granularity is one row of the active area, plus a `full` flag for changes
/// that invalidate everything (scroll, resize, screen switch, palette or
/// reverse-video change). The renderer reshapes whole rows anyway, so finer
/// tracking would cost the print path without saving work.
#[derive(Clone, Copy, Debug)]
pub struct Damage<'a> {
    full: bool,
    rows: &'a [u64],
    nrows: u16,
}

impl<'a> Damage<'a> {
    /// Everything must be redrawn.
    pub fn is_full(&self) -> bool {
        self.full
    }

    /// Whether active row `row` changed (always true when full).
    pub fn is_row_damaged(&self, row: u16) -> bool {
        if row >= self.nrows {
            return false;
        }
        self.full
            || self
                .rows
                .get(usize::from(row / 64))
                .is_some_and(|w| w & (1 << (row % 64)) != 0)
    }

    /// Damaged active rows, top to bottom.
    pub fn rows(&self) -> impl Iterator<Item = u16> + 'a {
        let d = *self;
        (0..self.nrows).filter(move |r| d.is_row_damaged(*r))
    }
}

/// A read-only view of one row together with its grid's style table.
#[derive(Clone, Copy, Debug)]
pub struct RowRef<'a> {
    row: &'a Row,
    styles: &'a StyleTable,
}

impl<'a> RowRef<'a> {
    /// The underlying row.
    pub fn row(&self) -> &'a Row {
        self.row
    }

    /// The row soft-wraps into the next one.
    pub fn wrapped(&self) -> bool {
        self.row.wrapped()
    }

    /// Number of cells.
    pub fn cols(&self) -> u16 {
        self.row.cols()
    }

    /// The cell at `col`.
    pub fn cell(&self, col: u16) -> Option<CellRef<'a>> {
        let cell = *self.row.cells().get(usize::from(col))?;
        Some(CellRef {
            cell,
            col,
            row: self.row,
            styles: self.styles,
        })
    }

    /// All cells as views, left to right.
    pub fn cells(&self) -> impl Iterator<Item = CellRef<'a>> + 'a {
        let (row, styles) = (self.row, self.styles);
        row.cells().iter().enumerate().map(move |(i, c)| CellRef {
            cell: *c,
            col: i as u16,
            row,
            styles,
        })
    }
}

/// A read-only view of one cell with everything needed to draw it.
#[derive(Clone, Copy, Debug)]
pub struct CellRef<'a> {
    cell: Cell,
    col: u16,
    row: &'a Row,
    styles: &'a StyleTable,
}

impl<'a> CellRef<'a> {
    /// The raw cell.
    pub fn cell(&self) -> Cell {
        self.cell
    }

    /// Resolved rendition.
    pub fn style(&self) -> &'a Style {
        self.styles.get(self.cell.style_id())
    }

    /// Flags.
    pub fn flags(&self) -> CellFlags {
        self.cell.flags()
    }

    /// First column of a wide character.
    pub fn is_wide(&self) -> bool {
        self.cell.flags().contains(CellFlags::WIDE)
    }

    /// Second column of a wide character.
    pub fn is_spacer(&self) -> bool {
        self.cell.flags().contains(CellFlags::SPACER)
    }

    /// The hyperlink, if any.
    pub fn hyperlink(&self) -> Option<HyperlinkId> {
        if self.cell.flags().contains(CellFlags::HYPERLINK) {
            self.row.hyperlink(self.col)
        } else {
            None
        }
    }

    /// Appends the cell's grapheme cluster to `out` (nothing for an empty cell
    /// or a spacer).
    pub fn write_text(&self, out: &mut String) {
        if let Some(c) = self.cell.ch() {
            out.push(c);
            if self.cell.flags().contains(CellFlags::GRAPHEME)
                && let Some(tail) = self.row.grapheme_tail(self.col)
            {
                out.push_str(tail);
            }
        }
    }

    /// The cell's grapheme cluster as a new string.
    pub fn text(&self) -> String {
        let mut s = String::new();
        self.write_text(&mut s);
        s
    }
}

/// One screen's storage.
#[derive(Clone, Debug)]
pub struct Grid {
    kind: Screen,
    size: Size,
    /// Active area. Stub: a plain vector; WP-grid replaces it with the ring.
    active: Vec<Row>,
    /// Scrollback, oldest first. Always empty for the alternate screen.
    history: VecDeque<Row>,
    styles: StyleTable,
    /// Id of `history[0]` (or of active row 0 when history is empty).
    first_id: u64,
    epoch: u64,
    full_damage: bool,
    damage: Vec<u64>,
}

impl Grid {
    /// A blank grid.
    pub(crate) fn new(kind: Screen, size: Size) -> Self {
        Self {
            kind,
            size,
            active: (0..size.rows).map(|_| Row::new(size.cols)).collect(),
            history: VecDeque::new(),
            styles: StyleTable::default(),
            first_id: 0,
            epoch: 0,
            full_damage: true,
            damage: vec![0; usize::from(size.rows).div_ceil(64)],
        }
    }

    /// Which screen this is.
    pub fn kind(&self) -> Screen {
        self.kind
    }

    /// Size of the active area.
    pub fn size(&self) -> Size {
        self.size
    }

    /// Active row `row` (0 = top).
    pub fn active_row(&self, row: u16) -> Option<RowRef<'_>> {
        Some(RowRef {
            row: self.active.get(usize::from(row))?,
            styles: &self.styles,
        })
    }

    /// Number of scrollback rows.
    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    /// Scrollback row `index`; 0 is the oldest.
    pub fn history_row(&self, index: usize) -> Option<RowRef<'_>> {
        Some(RowRef {
            row: self.history.get(index)?,
            styles: &self.styles,
        })
    }

    /// Id of the oldest stored row.
    pub fn oldest_row_id(&self) -> RowId {
        RowId(self.first_id)
    }

    /// Id of active row `row`.
    pub fn active_row_id(&self, row: u16) -> RowId {
        RowId(self.first_id + self.history.len() as u64 + u64::from(row))
    }

    /// Any stored row by id; `None` if evicted or not yet written.
    pub fn row_by_id(&self, id: RowId) -> Option<RowRef<'_>> {
        let i = usize::try_from(id.0.checked_sub(self.first_id)?).ok()?;
        if i < self.history.len() {
            self.history_row(i)
        } else {
            self.active_row(u16::try_from(i - self.history.len()).ok()?)
        }
    }

    /// Geometry epoch: incremented by every resize (ADR 0115).
    pub fn geometry_epoch(&self) -> u64 {
        self.epoch
    }

    /// The style table that cell style ids refer to.
    pub fn styles(&self) -> &StyleTable {
        &self.styles
    }

    /// Damage since the last clear.
    pub fn damage(&self) -> Damage<'_> {
        Damage {
            full: self.full_damage,
            rows: &self.damage,
            nrows: self.size.rows,
        }
    }

    /// Approximate heap bytes used by rows (cells and side tables).
    pub fn memory_bytes(&self) -> u64 {
        self.active
            .iter()
            .chain(self.history.iter())
            .map(|r| r.heap_bytes() as u64)
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_grid_reads_back() {
        let g = Grid::new(Screen::Primary, Size::new(3, 2));
        assert_eq!(g.active_row(1).unwrap().cols(), 3);
        assert!(g.active_row(2).is_none());
        let c = g.active_row(0).unwrap().cell(2).unwrap();
        assert_eq!(c.text(), "");
        assert_eq!(*c.style(), Style::DEFAULT);
        assert!(g.damage().is_full());
        assert_eq!(g.damage().rows().count(), 2);
        assert_eq!(g.row_by_id(g.active_row_id(1)).unwrap().cols(), 3);
        assert!(g.memory_bytes() >= 48);
    }
}
