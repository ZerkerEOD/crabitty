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
mod reflow;
pub(crate) mod restore;
mod row;
mod style;

#[cfg(test)]
mod tests;

pub use cell::{Cell, CellFlags};
pub use hyperlink::{Hyperlink, HyperlinkId, HyperlinkTable};
pub use row::{LineAttr, LinkSpan, MAX_MARKS_PER_ROW, PromptKind, PromptMark, Row, RowError};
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
/// which ids are renumbered from the oldest surviving row, which gets id 0.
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

    /// The row's text: every cell's cluster, with a space for each empty
    /// cell and nothing for spacers (trailing empty cells included).
    pub fn text(&self) -> String {
        let mut s = String::with_capacity(self.row.cells().len());
        for c in self.cells() {
            let f = c.flags();
            if f.contains(CellFlags::SPACER) {
                continue;
            }
            if c.cell().is_empty() {
                s.push(' ');
            } else {
                c.write_text(&mut s);
            }
        }
        s
    }

    /// The row's text as [`text`](Self::text) produces it, appended to `out`,
    /// with the column of every appended byte appended to `cols` (one entry
    /// per byte, so `cols[i]` is the column of `out[i]` for the bytes added
    /// by this call). Search (Phase 3, `docs/specs/daily-driver.md` section
    /// 5) matches on `out` and maps byte ranges back to cells through
    /// `cols`; a wide character's bytes map to its first column, spacers add
    /// nothing, and an empty cell adds one space.
    pub fn text_mapped(&self, out: &mut String, cols: &mut Vec<u16>) {
        for c in self.cells() {
            let f = c.flags();
            if f.contains(CellFlags::SPACER) {
                continue;
            }
            let before = out.len();
            if c.cell().is_empty() {
                out.push(' ');
            } else {
                c.write_text(out);
            }
            cols.resize(cols.len() + (out.len() - before), c.col);
        }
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
    /// Active area as a ring: logical row `r` is `active[(top + r) % rows]`.
    active: Vec<Row>,
    top: usize,
    /// Scrollback, oldest first. Always empty for the alternate screen.
    history: VecDeque<Row>,
    /// Sum of [`Grid::history_row_cost`] over `history`.
    history_bytes: u64,
    max_history_rows: u32,
    max_history_bytes: u64,
    styles: StyleTable,
    /// Id of `history[0]` (or of active row 0 when history is empty).
    first_id: u64,
    /// Scrollback rows older than `history` that the engine this grid
    /// mirrors still holds (a snapshot's `history_omitted`, less the rows
    /// paged in since). Image placements count them as scrollback, so a
    /// placement on a row not paged in yet is kept, as on the saving side
    /// (remote-sessions 6.6, 23.2).
    ///
    /// Invariant ([`Grid::clamp_omitted`]): `omitted <= first_id` (the rows
    /// not held have ids below the oldest held one) and
    /// `history.len() + omitted <= max_history_rows` (the mirrored engine,
    /// whose caps the mirror adopts, holds no more than the row cap). Its
    /// life: set at restore from a partial snapshot; lowered by every page
    /// (by the rows added, and to what the page says is left); lowered by
    /// one per row scrolled into a scrollback full at the row cap (the
    /// mirrored engine evicts its oldest row); zero once this grid evicts a
    /// held row (the mirrored engine, holding these rows and older ones of
    /// the same charge, evicted every older row first), on ED 3, RIS and a
    /// reflow (row ids restart, the old rows cannot be paged); clamped when
    /// the caps change. The one case it cannot follow is the mirrored
    /// engine evicting rows this grid never held by the byte cap: it does
    /// not know their size. It then over-counts until the next page, whose
    /// `older_remaining` corrects it.
    pub(crate) omitted: u64,
    epoch: u64,
    full_damage: bool,
    damage: Vec<u64>,
}

impl Grid {
    /// A blank grid with the default scrollback caps
    /// ([`Limits`](crate::config::Limits)); the alternate screen keeps none.
    pub(crate) fn new(kind: Screen, size: Size) -> Self {
        let size = crate::config::clamp_size(size);
        let limits = crate::config::Limits::default();
        Self {
            kind,
            size,
            active: (0..size.rows).map(|_| Row::new(size.cols)).collect(),
            top: 0,
            history: VecDeque::new(),
            history_bytes: 0,
            max_history_rows: limits.scrollback_rows,
            max_history_bytes: limits.scrollback_max_bytes,
            styles: StyleTable::default(),
            first_id: 0,
            omitted: 0,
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

    /// Physical index of logical active row `row`.
    #[inline]
    fn phys(&self, row: u16) -> Option<usize> {
        let r = usize::from(row);
        let n = self.active.len();
        // `top < n` and `r < n`, so one conditional subtraction replaces
        // the division of `(top + r) % n`.
        (r < n).then(|| {
            let p = self.top + r;
            if p >= n { p - n } else { p }
        })
    }

    /// Logical active row, shared.
    pub(crate) fn arow(&self, row: u16) -> Option<&Row> {
        self.phys(row).map(|p| &self.active[p])
    }

    /// Logical active row, mutable.
    pub(crate) fn arow_mut(&mut self, row: u16) -> Option<&mut Row> {
        self.phys(row).map(|p| &mut self.active[p])
    }

    /// Active row `row` (0 = top).
    pub fn active_row(&self, row: u16) -> Option<RowRef<'_>> {
        Some(RowRef {
            row: self.arow(row)?,
            styles: &self.styles,
        })
    }

    /// Number of scrollback rows.
    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    /// Scrollback rows held here plus the older ones the mirrored engine
    /// still holds ([`Grid::omitted`]): the scrollback image placements
    /// live in.
    pub(crate) fn logical_history_len(&self) -> usize {
        self.history
            .len()
            .saturating_add(usize::try_from(self.omitted).unwrap_or(usize::MAX))
    }

    /// Scrollback rows older than the oldest stored row that the engine
    /// this grid mirrors still holds, as far as this grid knows: a partial
    /// snapshot's `history_omitted` less the rows paged in since (0 for a
    /// grid that is not a mirror, or that holds all of it). See the
    /// invariant on the field; it can over-count while the mirrored engine
    /// evicts by its byte cap, until the next history page.
    pub fn unheld_history_rows(&self) -> u64 {
        self.omitted
    }

    /// Restores the invariant on [`Grid::omitted`] after `first_id`, the
    /// history or the caps changed.
    pub(crate) fn clamp_omitted(&mut self) {
        let room = u64::from(self.max_history_rows).saturating_sub(self.history.len() as u64);
        self.omitted = self.omitted.min(self.first_id).min(room);
    }

    /// The mirrored engine dropped its oldest row when a row went to
    /// scrollback while its scrollback was full: one omitted row fewer.
    fn retire_omitted(&mut self) {
        if self.omitted > 0
            && self.history.len() as u64 + self.omitted >= u64::from(self.max_history_rows)
        {
            self.omitted -= 1;
        }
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

    /// Scrollback caps in force: (rows, bytes).
    pub fn history_limits(&self) -> (u32, u64) {
        (self.max_history_rows, self.max_history_bytes)
    }

    /// What the scrollback rows held count against the byte cap (their
    /// cells and side-table entries plus their ring slots); at most
    /// `history_limits().1`.
    pub fn history_bytes(&self) -> u64 {
        self.history_bytes
    }

    /// Approximate heap bytes owned by the grid: the cells and side tables
    /// of every row, the row structs held by the active ring and the
    /// scrollback ring (by capacity; scrollback rows by what they hold, as
    /// charged against the byte cap), the style table and the damage bits.
    /// Allocator overhead per allocation (typically 8 to 16 bytes per row)
    /// is not counted.
    pub fn memory_bytes(&self) -> u64 {
        let row_struct = std::mem::size_of::<Row>() as u64;
        let active: u64 = self.active.iter().map(|r| r.heap_bytes() as u64).sum();
        let ring = self.active.capacity() as u64 * row_struct;
        let history_slack = (self.history.capacity() - self.history.len()) as u64 * row_struct;
        active
            + ring
            + self.history_bytes
            + history_slack
            + self.styles.heap_bytes() as u64
            + self.damage.capacity() as u64 * 8
    }

    /// What one scrollback row counts against the byte cap: what it holds
    /// ([`Row::storage_bytes`], by length, not allocation capacity) plus its
    /// slot in the scrollback ring. A function of content only: an engine
    /// and a mirror of it (or a restored copy) holding equal rows evict the
    /// same ones.
    fn history_row_cost(row: &Row) -> u64 {
        (row.storage_bytes() + std::mem::size_of::<Row>()) as u64
    }

    /// Moves active ring slot `p` into scrollback and leaves a row buffer to
    /// reuse in the slot (an evicted row, or an empty one); the caller resets
    /// it. Same result as [`Grid::push_history`] of the taken row.
    ///
    /// Steady state (scrollback full at its row cap, the byte cap still
    /// holding after the swap): the oldest row is evicted and swapped into
    /// the slot without going through the generic cap loop.
    pub(super) fn retire_to_history(&mut self, p: usize) {
        let max_rows = self.max_history_rows as usize;
        if max_rows > 0
            && self.history.len() == max_rows
            && let Some(front) = self.history.front()
        {
            let bytes = self.history_bytes - Self::history_row_cost(front)
                + Self::history_row_cost(&self.active[p]);
            if bytes <= self.max_history_bytes
                && let Some(mut row) = self.history.pop_front()
            {
                std::mem::swap(&mut row, &mut self.active[p]);
                self.history.push_back(row);
                self.history_bytes = bytes;
                self.first_id += 1;
                self.retire_omitted();
                return;
            }
        }
        let old = std::mem::take(&mut self.active[p]);
        self.active[p] = self.push_history(old).unwrap_or_default();
    }

    /// Appends `row` to scrollback and evicts the oldest rows past the caps.
    /// Returns an evicted row's buffer for reuse, if any.
    fn push_history(&mut self, row: Row) -> Option<Row> {
        self.retire_omitted();
        self.history_bytes += Self::history_row_cost(&row);
        self.history.push_back(row);
        self.enforce_history_caps()
    }

    /// Evicts oldest rows until both caps hold. Returns one evicted row.
    fn enforce_history_caps(&mut self) -> Option<Row> {
        let mut spare = None;
        while self.history.len() > self.max_history_rows as usize
            || (self.history_bytes > self.max_history_bytes && !self.history.is_empty())
        {
            let Some(r) = self.history.pop_front() else {
                break;
            };
            self.history_bytes = self
                .history_bytes
                .saturating_sub(Self::history_row_cost(&r));
            self.first_id += 1;
            // The mirrored engine holds these rows too (charged alike) and
            // older ones on top: it already evicted every older row.
            self.omitted = 0;
            if spare.is_none() {
                spare = Some(r);
            }
        }
        if self.history.capacity() > 64 && self.history.capacity() > 4 * self.history.len() {
            self.history.shrink_to(2 * self.history.len());
        }
        spare
    }

    /// Checks every grid invariant (tests and the op-sequence property).
    #[cfg(test)]
    pub(crate) fn check(&self) -> Result<(), String> {
        let cols = self.size.cols;
        if self.active.len() != usize::from(self.size.rows) {
            return Err("active row count".into());
        }
        if self.top >= self.active.len() {
            return Err("ring top out of range".into());
        }
        if self.damage.len() != usize::from(self.size.rows).div_ceil(64) {
            return Err("damage length".into());
        }
        if self.kind == Screen::Alternate && !self.history.is_empty() {
            return Err("alternate screen has history".into());
        }
        if self.history.len() > self.max_history_rows as usize {
            return Err("history row cap".into());
        }
        if self.history_bytes > self.max_history_bytes {
            return Err("history byte cap".into());
        }
        if self.omitted > self.first_id
            || self.history.len() as u64 + self.omitted > u64::from(self.max_history_rows)
        {
            return Err(format!(
                "{} rows not held break their invariant",
                self.omitted
            ));
        }
        let sum: u64 = self.history.iter().map(Self::history_row_cost).sum();
        if sum != self.history_bytes {
            return Err(format!("history bytes {} != {}", self.history_bytes, sum));
        }
        for (i, r) in self.history.iter().chain(self.active.iter()).enumerate() {
            r.check(cols).map_err(|e| format!("row {i}: {e}"))?;
            for c in r.cells() {
                if !self.styles.contains(c.style_id()) {
                    return Err(format!("row {i}: dead style {:?}", c.style_id()));
                }
            }
        }
        if self.styles.len() > self.styles.slot_count() {
            return Err("style count".into());
        }
        Ok(())
    }
}
