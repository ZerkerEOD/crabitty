//! Rows: a fixed-width cell vector plus an optional side table.

use super::cell::{Cell, CellFlags};
use super::hyperlink::HyperlinkId;
use super::style::StyleId;

/// DEC line attributes (DECSWL, DECDWL, DECDHL; DEC STD 070 and the VT510
/// manual). Stored per row; the renderer draws them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LineAttr {
    /// Single width, single height (DECSWL, `ESC # 5`).
    #[default]
    Single,
    /// Double width (DECDWL, `ESC # 6`).
    DoubleWidth,
    /// Top half of double height (DECDHL, `ESC # 3`).
    DoubleHeightTop,
    /// Bottom half of double height (DECDHL, `ESC # 4`).
    DoubleHeightBottom,
}

/// OSC 133 semantic-prompt mark kinds (FinalTerm marks as specified in the
/// freedesktop "semantic prompts" proposal).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PromptKind {
    /// `OSC 133 ; A`: a prompt starts.
    PromptStart,
    /// `OSC 133 ; B`: the prompt ends and command input starts.
    CommandStart,
    /// `OSC 133 ; C`: input ends and command output starts.
    OutputStart,
    /// `OSC 133 ; D [; exit]`: the command finished.
    CommandEnd,
}

/// One OSC 133 mark placed at a column of a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PromptMark {
    /// Kind.
    pub kind: PromptKind,
    /// Column of the cursor when the mark arrived.
    pub col: u16,
    /// Exit status from `D;n`, if given and a valid `i32`.
    pub exit_code: Option<i32>,
}

/// A contiguous run of cells belonging to one hyperlink.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LinkSpan {
    /// First column.
    pub start: u16,
    /// One past the last column.
    pub end: u16,
    /// Link.
    pub link: HyperlinkId,
}

/// OSC 133 marks kept per row. A further mark evicts the oldest one; a shell
/// places at most four (A, B, C, D) per prompt line.
pub const MAX_MARKS_PER_ROW: usize = 8;

/// Data that most rows do not have. Absent rows pay 8 bytes for the pointer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RowExtras {
    /// Columns whose cluster has more than one code point, sorted by column;
    /// the string holds the code points after the first.
    graphemes: Vec<(u16, Box<str>)>,
    /// Sorted, non-overlapping hyperlink spans.
    links: Vec<LinkSpan>,
    /// OSC 133 marks in arrival order.
    marks: Vec<PromptMark>,
}

impl RowExtras {
    fn is_empty(&self) -> bool {
        self.graphemes.is_empty() && self.links.is_empty() && self.marks.is_empty()
    }
}

const WRAPPED: u8 = 1;
const ATTR_SHIFT: u8 = 1;
const ATTR_MASK: u8 = 0b110;

/// One row of cells. Its width equals the grid's column count.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    cells: Vec<Cell>,
    flags: u8,
    extras: Option<Box<RowExtras>>,
}

/// Why [`Row::from_parts`] rejected its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowError {
    /// The row has no cells or more than [`MAX_COLS`](crate::config::MAX_COLS).
    BadWidth,
    /// A side-table entry points outside the row or is out of order.
    BadColumn,
    /// A wide cell is not followed by its spacer, or a spacer has no wide
    /// cell before it.
    BrokenWide,
    /// A flag that needs a side-table entry has none, or the reverse.
    FlagMismatch,
}

/// A cell together with its side-table data, used when cells move between
/// columns or rows (insert, delete, horizontal-margin scrolls, reflow).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RichCell {
    pub cell: Cell,
    pub tail: Option<Box<str>>,
    pub link: Option<HyperlinkId>,
}

impl RichCell {
    /// A plain cell without side-table data.
    pub(crate) fn plain(cell: Cell) -> Self {
        Self {
            cell,
            tail: None,
            link: None,
        }
    }
}

impl Row {
    /// A row of `cols` empty cells.
    pub fn new(cols: u16) -> Self {
        Self {
            cells: vec![Cell::EMPTY; usize::from(cols)],
            flags: 0,
            extras: None,
        }
    }

    /// Rebuilds a row from snapshot data, validating every invariant the
    /// engine relies on: width, wide-character pairing, sorted in-range
    /// side-table entries, and agreement between the `GRAPHEME` and
    /// `HYPERLINK` flags and the side table. Marks beyond
    /// [`MAX_MARKS_PER_ROW`] are dropped, oldest first. Style ids in `cells`
    /// must refer to the style table the row will be placed under; the
    /// caller checks that.
    pub fn from_parts(
        cells: Vec<Cell>,
        wrapped: bool,
        line_attr: LineAttr,
        graphemes: Vec<(u16, String)>,
        links: Vec<LinkSpan>,
        mut marks: Vec<PromptMark>,
    ) -> Result<Self, RowError> {
        check_parts(&cells, &graphemes, &links, &marks)?;
        if marks.len() > MAX_MARKS_PER_ROW {
            marks.drain(..marks.len() - MAX_MARKS_PER_ROW);
        }
        let mut row = Self {
            cells,
            flags: 0,
            extras: None,
        };
        row.set_wrapped(wrapped);
        row.set_line_attr(line_attr);
        if !(graphemes.is_empty() && links.is_empty() && marks.is_empty()) {
            row.extras = Some(Box::new(RowExtras {
                graphemes: graphemes
                    .into_iter()
                    .map(|(c, s)| (c, s.into_boxed_str()))
                    .collect(),
                links,
                marks,
            }));
        }
        Ok(row)
    }

    /// Number of cells.
    pub fn cols(&self) -> u16 {
        u16::try_from(self.cells.len()).unwrap_or(u16::MAX)
    }

    /// The cells, left to right.
    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    /// The row continues on the next row (set by auto-wrap).
    pub fn wrapped(&self) -> bool {
        self.flags & WRAPPED != 0
    }

    /// DEC line attribute.
    pub fn line_attr(&self) -> LineAttr {
        match (self.flags & ATTR_MASK) >> ATTR_SHIFT {
            1 => LineAttr::DoubleWidth,
            2 => LineAttr::DoubleHeightTop,
            3 => LineAttr::DoubleHeightBottom,
            _ => LineAttr::Single,
        }
    }

    /// The code points after the first of the cluster at `col`, if the cell
    /// has [`CellFlags::GRAPHEME`].
    pub fn grapheme_tail(&self, col: u16) -> Option<&str> {
        let e = self.extras.as_ref()?;
        let i = e.graphemes.binary_search_by_key(&col, |(c, _)| *c).ok()?;
        Some(&e.graphemes[i].1)
    }

    /// The hyperlink at `col`.
    pub fn hyperlink(&self, col: u16) -> Option<HyperlinkId> {
        let e = self.extras.as_ref()?;
        let i = e.links.partition_point(|s| s.end <= col);
        e.links
            .get(i)
            .filter(|s| s.start <= col && col < s.end)
            .map(|s| s.link)
    }

    /// Hyperlink spans, sorted by column.
    pub fn hyperlink_spans(&self) -> &[LinkSpan] {
        self.extras.as_ref().map_or(&[], |e| &e.links)
    }

    /// Columns with multi-code-point clusters, sorted by column.
    pub fn graphemes(&self) -> impl Iterator<Item = (u16, &str)> {
        self.extras
            .iter()
            .flat_map(|e| e.graphemes.iter().map(|(c, s)| (*c, &**s)))
    }

    /// OSC 133 marks on this row.
    pub fn prompt_marks(&self) -> &[PromptMark] {
        self.extras.as_ref().map_or(&[], |e| &e.marks)
    }

    /// Whether every cell is empty with the default style and no flag, and
    /// the row is not wrapped. Reflow and resize use this definition of
    /// "blank row".
    pub fn is_blank(&self) -> bool {
        !self.wrapped() && self.extras.is_none() && self.cells.iter().all(|c| *c == Cell::EMPTY)
    }

    pub(crate) fn set_wrapped(&mut self, on: bool) {
        if on {
            self.flags |= WRAPPED;
        } else {
            self.flags &= !WRAPPED;
        }
    }

    pub(crate) fn set_line_attr(&mut self, attr: LineAttr) {
        let v = match attr {
            LineAttr::Single => 0,
            LineAttr::DoubleWidth => 1,
            LineAttr::DoubleHeightTop => 2,
            LineAttr::DoubleHeightBottom => 3,
        };
        self.flags = (self.flags & !ATTR_MASK) | (v << ATTR_SHIFT);
    }

    /// Direct cell access for rectangle operations (`Grid::row_mut`). The
    /// caller keeps wide-character pairing and flag/side-table agreement.
    #[allow(dead_code)] // Used by the rectangle operations (WP-term-b).
    pub(crate) fn cells_mut(&mut self) -> &mut [Cell] {
        &mut self.cells
    }

    /// What the row holds, in bytes: its cells plus the side table's
    /// entries, counted by length (not by allocation capacity). A function
    /// of the row's content only, so two engines holding equal rows (a
    /// daemon and a mirror that paged them in, or a restored session) charge
    /// them the same against the scrollback byte cap and evict the same
    /// rows. [`Row::reset`] keeps a buffer's capacity within twice the
    /// width, which bounds what the charge leaves out.
    pub(crate) fn storage_bytes(&self) -> usize {
        let extras = self
            .extras
            .as_ref()
            .filter(|e| !e.is_empty())
            .map_or(0, |e| {
                std::mem::size_of::<RowExtras>()
                    + e.graphemes.len() * std::mem::size_of::<(u16, Box<str>)>()
                    + e.graphemes.iter().map(|(_, s)| s.len()).sum::<usize>()
                    + e.links.len() * std::mem::size_of::<LinkSpan>()
                    + e.marks.len() * std::mem::size_of::<PromptMark>()
            });
        self.cells.len() * std::mem::size_of::<Cell>() + extras
    }

    /// Approximate heap bytes: cell capacity plus the side table.
    pub(crate) fn heap_bytes(&self) -> usize {
        let extras = self.extras.as_ref().map_or(0, |e| {
            std::mem::size_of::<RowExtras>()
                + e.graphemes.capacity() * std::mem::size_of::<(u16, Box<str>)>()
                + e.graphemes.iter().map(|(_, s)| s.len()).sum::<usize>()
                + e.links.capacity() * std::mem::size_of::<LinkSpan>()
                + e.marks.capacity() * std::mem::size_of::<PromptMark>()
        });
        self.cells.capacity() * std::mem::size_of::<Cell>() + extras
    }

    /// Whether flags and side table agree (used by tests and restore).
    #[allow(dead_code)] // Used by restore validation (WP-snapshot).
    pub(crate) fn flag_consistent(&self, col: u16) -> bool {
        let Some(cell) = self.cells.get(usize::from(col)) else {
            return false;
        };
        cell.flags().contains(CellFlags::GRAPHEME) == self.grapheme_tail(col).is_some()
            && cell.flags().contains(CellFlags::HYPERLINK) == self.hyperlink(col).is_some()
    }

    /// Validates a row taken from an untrusted snapshot for a grid of
    /// `cols` columns and normalises what the engine keeps canonical. Checks
    /// everything [`Row::from_parts`] checks plus the row width and that a
    /// `WRAP_SPACER` holds no text. Normalises: grapheme tails are cut to
    /// `max_codepoints - 1` code points (the local cluster cap), marks
    /// beyond [`MAX_MARKS_PER_ROW`] are dropped oldest first, adjacent spans
    /// of the same link are merged and an empty side table is dropped.
    pub(crate) fn validate_restored(
        &mut self,
        cols: u16,
        max_codepoints: usize,
    ) -> Result<(), RowError> {
        if self.cells.len() != usize::from(cols) {
            return Err(RowError::BadWidth);
        }
        match &self.extras {
            Some(e) => check_parts(&self.cells, &e.graphemes, &e.links, &e.marks)?,
            None => check_parts::<&str>(&self.cells, &[], &[], &[])?,
        }
        if self
            .cells
            .iter()
            .any(|c| c.flags().contains(CellFlags::WRAP_SPACER) && !c.is_empty())
        {
            return Err(RowError::BrokenWide);
        }
        let keep = max_codepoints.saturating_sub(1).max(1);
        if let Some(e) = self.extras.as_mut() {
            for (_, tail) in &mut e.graphemes {
                if let Some((cut, _)) = tail.char_indices().nth(keep) {
                    *tail = tail.get(..cut).unwrap_or_default().into();
                }
            }
            if e.marks.len() > MAX_MARKS_PER_ROW {
                let excess = e.marks.len() - MAX_MARKS_PER_ROW;
                e.marks.drain(..excess);
            }
            merge_spans(&mut e.links);
        }
        self.tidy();
        Ok(())
    }

    /// Rewrites every cell's style id with `style` and every link span's id
    /// with `link`. A span whose link maps to `None` is removed and its
    /// cells lose [`CellFlags::HYPERLINK`]. Adjacent spans that end up with
    /// the same link are merged. Used to renumber ids when a snapshot is
    /// taken or restored.
    pub(crate) fn remap_ids(
        &mut self,
        mut style: impl FnMut(StyleId) -> StyleId,
        mut link: impl FnMut(HyperlinkId) -> Option<HyperlinkId>,
    ) {
        for c in &mut self.cells {
            *c = c.with_style(style(c.style_id()));
        }
        let Some(e) = self.extras.as_mut() else {
            return;
        };
        if e.links.is_empty() {
            return;
        }
        let mut dropped: Vec<(usize, usize)> = Vec::new();
        e.links.retain_mut(|s| match link(s.link) {
            Some(l) => {
                s.link = l;
                true
            }
            None => {
                dropped.push((usize::from(s.start), usize::from(s.end)));
                false
            }
        });
        merge_spans(&mut e.links);
        for (a, b) in dropped {
            let b = b.min(self.cells.len());
            for c in self.cells.get_mut(a.min(b)..b).unwrap_or_default() {
                *c = c.with_flags(c.flags().difference(CellFlags::HYPERLINK));
            }
        }
        self.tidy();
    }

    // ----- mutation helpers used by the grid operations -----

    /// Makes this a blank row of `cols` cells carrying `style`: no flags, no
    /// side table, single line attribute. Keeps the allocation unless it is
    /// more than twice what is needed.
    pub(crate) fn reset(&mut self, cols: u16, style: StyleId) {
        let cols = usize::from(cols);
        if self.cells.len() == cols && self.cells.capacity() <= 2 * cols {
            // The common case (a row recycled at the same width): one fill.
            self.cells.fill(Cell::blank(style));
        } else {
            self.cells.clear();
            if self.cells.capacity() > 2 * cols {
                self.cells.shrink_to(cols);
            }
            self.cells.resize(cols, Cell::blank(style));
        }
        self.flags = 0;
        self.extras = None;
    }

    /// Whether the row has a side table.
    pub(crate) fn has_extras(&self) -> bool {
        self.extras.is_some()
    }

    fn extras_mut(&mut self) -> &mut RowExtras {
        self.extras.get_or_insert_with(Box::default)
    }

    /// Drops the side table when it became empty.
    fn tidy(&mut self) {
        if self.extras.as_ref().is_some_and(|e| e.is_empty()) {
            self.extras = None;
        }
    }

    /// Clamps a column range to the row.
    fn clamp(&self, start: usize, end: usize) -> (usize, usize) {
        let end = end.min(self.cells.len());
        (start.min(end), end)
    }

    /// Removes grapheme tails in `start..end` (cells keep their flags; the
    /// caller overwrites them).
    fn drop_graphemes(&mut self, start: usize, end: usize) {
        if let Some(e) = self.extras.as_mut()
            && !e.graphemes.is_empty()
        {
            let a = e
                .graphemes
                .partition_point(|(c, _)| usize::from(*c) < start);
            let b = e.graphemes.partition_point(|(c, _)| usize::from(*c) < end);
            e.graphemes.drain(a..b);
        }
    }

    /// Replaces the link coverage of `start..end` (spans only, not flags).
    fn cover_links(&mut self, start: usize, end: usize, link: Option<HyperlinkId>) {
        if start >= end {
            return;
        }
        if link.is_none() && self.extras.as_ref().is_none_or(|e| e.links.is_empty()) {
            return;
        }
        // Columns are below MAX_COLS (4096), so they fit u16.
        let (s16, e16) = (start as u16, end as u16);
        let links = &mut self.extras_mut().links;
        // Fast path: extending the last span to the right (printing).
        if let (Some(l), Some(last)) = (link, links.last_mut())
            && last.link == l
            && last.end == s16
        {
            last.end = e16;
            return;
        }
        let mut out = Vec::with_capacity(links.len() + 2);
        for s in links.iter() {
            if s.end <= s16 || s.start >= e16 {
                out.push(*s);
            } else {
                if s.start < s16 {
                    out.push(LinkSpan { end: s16, ..*s });
                }
                if s.end > e16 {
                    out.push(LinkSpan { start: e16, ..*s });
                }
            }
        }
        if let Some(l) = link {
            out.push(LinkSpan {
                start: s16,
                end: e16,
                link: l,
            });
        }
        out.sort_by_key(|s| s.start);
        let mut merged: Vec<LinkSpan> = Vec::with_capacity(out.len());
        for s in out {
            match merged.last_mut() {
                Some(m) if m.link == s.link && m.end == s.start => m.end = s.end,
                _ => merged.push(s),
            }
        }
        *links = merged;
    }

    /// Sets the hyperlink of `start..end` and the matching cell flags.
    pub(crate) fn set_link(&mut self, start: usize, end: usize, link: Option<HyperlinkId>) {
        let (start, end) = self.clamp(start, end);
        if start == end {
            return;
        }
        self.cover_links(start, end, link);
        for c in &mut self.cells[start..end] {
            let f = c.flags();
            *c = c.with_flags(if link.is_some() {
                f.union(CellFlags::HYPERLINK)
            } else {
                f.difference(CellFlags::HYPERLINK)
            });
        }
        self.tidy();
    }

    /// Whether `col` is covered by a link span.
    fn covered(&self, col: usize) -> bool {
        u16::try_from(col).is_ok_and(|c| self.hyperlink(c).is_some())
    }

    /// Erases `start..end` to blanks of `style` and drops their side-table
    /// entries. Does not look at wide pairs (see [`Row::prepare_overwrite`]).
    pub(crate) fn blank_range(&mut self, start: usize, end: usize, style: StyleId) {
        let (start, end) = self.clamp(start, end);
        if start == end {
            return;
        }
        self.cells[start..end].fill(Cell::blank(style));
        if self.extras.is_some() {
            self.drop_graphemes(start, end);
            self.cover_links(start, end, None);
            self.tidy();
        }
    }

    /// Before `start..end` is overwritten: blanks the outside half of a wide
    /// character cut by either edge, with the style of the half inside.
    pub(crate) fn prepare_overwrite(&mut self, start: usize, end: usize) {
        let (start, end) = self.clamp(start, end);
        if start == end {
            return;
        }
        let first = self.cells[start];
        if first.flags().contains(CellFlags::SPACER)
            && start > 0
            && self.cells[start - 1].flags().contains(CellFlags::WIDE)
        {
            self.blank_range(start - 1, start, first.style_id());
        }
        let last = self.cells[end - 1];
        if last.flags().contains(CellFlags::WIDE)
            && self
                .cells
                .get(end)
                .is_some_and(|c| c.flags().contains(CellFlags::SPACER))
        {
            self.blank_range(end, end + 1, last.style_id());
        }
    }

    /// Before cells of `start..end` move as a block: a wide character that
    /// straddles either edge is blanked whole, so no half moves without the
    /// other.
    pub(crate) fn split_edges(&mut self, start: usize, end: usize) {
        let (start, end) = self.clamp(start, end);
        if start == end {
            return;
        }
        if start > 0 && self.cells[start].flags().contains(CellFlags::SPACER) {
            let st = self.cells[start].style_id();
            self.blank_range(start - 1, start + 1, st);
        }
        if end < self.cells.len() && self.cells[end].flags().contains(CellFlags::SPACER) {
            let st = self.cells[end].style_id();
            self.blank_range(end - 1, end + 1, st);
        }
    }

    /// Blanks any wide half in `start..end` whose partner is missing.
    pub(crate) fn fix_pairs(&mut self, start: usize, end: usize) {
        let (start, end) = self.clamp(start, end);
        for c in start..end {
            let cell = self.cells[c];
            let f = cell.flags();
            let orphan_wide = f.contains(CellFlags::WIDE)
                && !self
                    .cells
                    .get(c + 1)
                    .is_some_and(|n| n.flags().contains(CellFlags::SPACER));
            let orphan_spacer = f.contains(CellFlags::SPACER)
                && (c == 0 || !self.cells[c - 1].flags().contains(CellFlags::WIDE));
            if orphan_wide || orphan_spacer {
                self.blank_range(c, c + 1, cell.style_id());
            }
        }
    }

    /// Writes printable ASCII `bytes` at `col`; anything else becomes U+FFFD.
    /// The caller clamps so that the run fits.
    pub(crate) fn write_ascii(&mut self, col: usize, bytes: &[u8], style: StyleId) {
        let end = col + bytes.len();
        if end > self.cells.len() || bytes.is_empty() {
            return;
        }
        // Shortcut: no side table and no wide character cut at either edge,
        // so only the written cells change.
        if self.extras.is_none()
            && let Some(cells) = self.cells.get_mut(col..end)
            && cells
                .first()
                .is_some_and(|c| !c.flags().contains(CellFlags::SPACER))
            && cells
                .last()
                .is_some_and(|c| !c.flags().contains(CellFlags::WIDE))
        {
            for (dst, &b) in cells.iter_mut().zip(bytes) {
                *dst = Cell::ascii(b, style);
            }
            return;
        }
        self.write_ascii_general(col, bytes, style);
    }

    /// [`Row::write_ascii`] without its shortcut (also the reference its
    /// test compares against). The caller has checked that the run fits.
    pub(crate) fn write_ascii_general(&mut self, col: usize, bytes: &[u8], style: StyleId) {
        let end = col + bytes.len();
        if end > self.cells.len() || bytes.is_empty() {
            return;
        }
        self.prepare_overwrite(col, end);
        if self.extras.is_some() {
            self.drop_graphemes(col, end);
            self.cover_links(col, end, None);
            self.tidy();
        }
        for (dst, &b) in self.cells[col..end].iter_mut().zip(bytes) {
            *dst = Cell::ascii(b, style);
        }
    }

    /// Writes a cluster's first code point of width 1 or 2 at `col`.
    /// `flags` may hold `PROTECTED` and `HYPERLINK`; with `HYPERLINK` the
    /// existing link coverage is kept (the flag is set where a span covers
    /// the cell), without it the coverage is removed.
    pub(crate) fn write_char(
        &mut self,
        col: usize,
        c: char,
        width: usize,
        style: StyleId,
        flags: CellFlags,
    ) {
        let end = col + width;
        if end > self.cells.len() {
            return;
        }
        self.prepare_overwrite(col, end);
        let keep_link = flags.contains(CellFlags::HYPERLINK);
        if self.extras.is_some() {
            self.drop_graphemes(col, end);
            if !keep_link {
                self.cover_links(col, end, None);
            }
            self.tidy();
        }
        let base = flags.difference(CellFlags::HYPERLINK);
        let link_flag = |row: &Self, i: usize| {
            if keep_link && row.covered(i) {
                CellFlags::HYPERLINK
            } else {
                CellFlags::NONE
            }
        };
        let f0 = base | link_flag(self, col);
        if width == 2 {
            let f1 = (base | CellFlags::SPACER) | link_flag(self, col + 1);
            self.cells[col] = Cell::new(Some(c), style, f0 | CellFlags::WIDE);
            self.cells[col + 1] = Cell::new(None, style, f1);
        } else {
            self.cells[col] = Cell::new(Some(c), style, f0);
        }
    }

    /// [`Row::write_char`] with no flags, taking a shortcut when nothing but
    /// the written cells changes: no side table, and the write cuts no wide
    /// character (the first cell is not a spacer, the last not a wide
    /// half). Otherwise it is `write_char` itself.
    #[inline]
    pub(crate) fn write_plain(&mut self, col: usize, c: char, width: usize, style: StyleId) {
        let end = col + width;
        if self.extras.is_none()
            && let Some(cells) = self.cells.get_mut(col..end)
            && let (Some(first), Some(last)) = (cells.first(), cells.last())
            && !first.flags().contains(CellFlags::SPACER)
            && !last.flags().contains(CellFlags::WIDE)
        {
            if let [a, b] = cells {
                *a = Cell::new(Some(c), style, CellFlags::WIDE);
                *b = Cell::new(None, style, CellFlags::SPACER);
                return;
            }
            if let [a] = cells {
                *a = Cell::new(Some(c), style, CellFlags::NONE);
                return;
            }
        }
        self.write_char(col, c, width, style, CellFlags::NONE);
    }

    /// Appends `c` to the cluster at `col`. False if the cell holds no code
    /// point or the cluster already has `max` code points.
    pub(crate) fn append_to_cluster(&mut self, col: usize, c: char, max: usize) -> bool {
        let Some(cell) = self.cells.get(col).copied() else {
            return false;
        };
        if cell.is_empty() {
            return false;
        }
        let col16 = col as u16;
        let count = 1 + self.grapheme_tail(col16).map_or(0, |t| t.chars().count());
        if count >= max {
            return false;
        }
        let e = self.extras_mut();
        match e.graphemes.binary_search_by_key(&col16, |(k, _)| *k) {
            Ok(i) => {
                let mut s = String::with_capacity(e.graphemes[i].1.len() + c.len_utf8());
                s.push_str(&e.graphemes[i].1);
                s.push(c);
                e.graphemes[i].1 = s.into_boxed_str();
            }
            Err(i) => {
                let mut b = [0u8; 4];
                e.graphemes
                    .insert(i, (col16, Box::from(&*c.encode_utf8(&mut b))));
            }
        }
        self.cells[col] = cell.with_flags(cell.flags().union(CellFlags::GRAPHEME));
        true
    }

    /// Adds an OSC 133 mark, evicting the oldest past the cap.
    pub(crate) fn add_mark(&mut self, mark: PromptMark) {
        let marks = &mut self.extras_mut().marks;
        if marks.len() >= MAX_MARKS_PER_ROW {
            marks.remove(0);
        }
        marks.push(mark);
    }

    /// Takes the marks out of the row.
    pub(crate) fn take_marks(&mut self) -> Vec<PromptMark> {
        let m = self
            .extras
            .as_mut()
            .map(|e| std::mem::take(&mut e.marks))
            .unwrap_or_default();
        self.tidy();
        m
    }

    /// Copies `start..end` with side-table data.
    pub(crate) fn extract(&self, start: usize, end: usize) -> Vec<RichCell> {
        let (start, end) = self.clamp(start, end);
        if self.extras.is_none() {
            return self.cells[start..end]
                .iter()
                .map(|c| RichCell::plain(*c))
                .collect();
        }
        (start..end)
            .map(|i| {
                let cell = self.cells[i];
                let col = i as u16;
                RichCell {
                    cell,
                    tail: if cell.flags().contains(CellFlags::GRAPHEME) {
                        self.grapheme_tail(col).map(Box::from)
                    } else {
                        None
                    },
                    link: if cell.flags().contains(CellFlags::HYPERLINK) {
                        self.hyperlink(col)
                    } else {
                        None
                    },
                }
            })
            .collect()
    }

    /// Overwrites cells from `start` with `src`, side-table data included.
    /// Flags are made to agree with the data. Wide pairs are the caller's job.
    pub(crate) fn put(&mut self, start: usize, src: &[RichCell]) {
        let end = (start + src.len()).min(self.cells.len());
        if start >= end {
            return;
        }
        let src = &src[..end - start];
        if self.extras.is_some() {
            self.drop_graphemes(start, end);
            self.cover_links(start, end, None);
        }
        for (i, r) in src.iter().enumerate() {
            let col = start + i;
            let has_tail = r.tail.is_some() && !r.cell.is_empty();
            let mut f = r.cell.flags();
            f = if has_tail {
                f.union(CellFlags::GRAPHEME)
            } else {
                f.difference(CellFlags::GRAPHEME)
            };
            f = if r.link.is_some() {
                f.union(CellFlags::HYPERLINK)
            } else {
                f.difference(CellFlags::HYPERLINK)
            };
            self.cells[col] = r.cell.with_flags(f);
            if let (true, Some(t)) = (has_tail, &r.tail) {
                let g = &mut self.extras_mut().graphemes;
                let at = g.partition_point(|(c, _)| usize::from(*c) < col);
                g.insert(at, (col as u16, t.clone()));
            }
        }
        let mut i = 0;
        while i < src.len() {
            let l = src[i].link;
            let mut j = i + 1;
            while j < src.len() && src[j].link == l {
                j += 1;
            }
            if l.is_some() {
                self.cover_links(start + i, start + j, l);
            }
            i = j;
        }
        self.tidy();
    }

    /// Moves cells `start..end` right by `n` within that range (cells pushed
    /// past `end` are lost) and blanks the `n` cells opened at `start`.
    pub(crate) fn shift_right(&mut self, start: usize, end: usize, n: usize, style: StyleId) {
        let (start, end) = self.clamp(start, end);
        let n = n.min(end - start);
        if n == 0 {
            return;
        }
        self.split_edges(start, end);
        if self.extras.is_none() {
            self.cells.copy_within(start..end - n, start + n);
        } else {
            let moved = self.extract(start, end - n);
            self.put(start + n, &moved);
        }
        self.blank_range(start, start + n, style);
        self.fix_pairs(start, end);
    }

    /// Moves cells `start + n..end` left to `start` and blanks the `n` cells
    /// opened at the end.
    pub(crate) fn shift_left(&mut self, start: usize, end: usize, n: usize, style: StyleId) {
        let (start, end) = self.clamp(start, end);
        let n = n.min(end - start);
        if n == 0 {
            return;
        }
        self.split_edges(start, end);
        if self.extras.is_none() {
            self.cells.copy_within(start + n..end, start);
        } else {
            let moved = self.extract(start + n, end);
            self.put(start, &moved);
        }
        self.blank_range(end - n, end, style);
        self.fix_pairs(start, end);
    }

    /// Cuts or pads to `cols` cells (alternate-screen resize). A wide
    /// character whose spacer would fall outside becomes a blank; side-table
    /// entries past the end are dropped, marks move to the last column.
    pub(crate) fn truncate_or_pad(&mut self, cols: u16) {
        let n = usize::from(cols).max(1);
        let old = self.cells.len();
        if n < old {
            if self.extras.is_some() {
                self.drop_graphemes(n, old);
                self.cover_links(n, old, None);
                if let Some(e) = self.extras.as_mut() {
                    for m in &mut e.marks {
                        m.col = m.col.min(cols.saturating_sub(1));
                    }
                }
            }
            self.cells.truncate(n);
            self.cells.shrink_to(n);
            let last = self.cells[n - 1];
            if last.flags().contains(CellFlags::WIDE) {
                self.blank_range(n - 1, n, last.style_id());
            }
            self.tidy();
        } else {
            self.cells.resize(n, Cell::EMPTY);
        }
    }

    /// Builds a row from reflowed parts: `cells` (at most `cols`, padded with
    /// empty cells), grapheme tails and link spans by column (out-of-range,
    /// misplaced or overlapping entries are dropped), and marks (the newest
    /// [`MAX_MARKS_PER_ROW`] are kept). `GRAPHEME` and `HYPERLINK` flags are
    /// recomputed from the data, so the result is always consistent.
    pub(crate) fn assemble(
        cols: u16,
        mut cells: Vec<Cell>,
        mut graphemes: Vec<(u16, Box<str>)>,
        mut links: Vec<LinkSpan>,
        mut marks: Vec<PromptMark>,
        wrapped: bool,
    ) -> Self {
        let n = usize::from(cols);
        cells.truncate(n);
        cells.resize(n, Cell::EMPTY);
        cells.shrink_to_fit();
        let strip = CellFlags::GRAPHEME | CellFlags::HYPERLINK;
        for c in &mut cells {
            *c = c.with_flags(c.flags().difference(strip));
        }
        graphemes.sort_by_key(|(c, _)| *c);
        graphemes.dedup_by_key(|(c, _)| *c);
        graphemes.retain(|(c, t)| {
            cells.get(usize::from(*c)).is_some_and(|x| !x.is_empty()) && !t.is_empty()
        });
        for (c, _) in &graphemes {
            let x = &mut cells[usize::from(*c)];
            *x = x.with_flags(x.flags().union(CellFlags::GRAPHEME));
        }
        links.sort_by_key(|s| s.start);
        let mut merged: Vec<LinkSpan> = Vec::with_capacity(links.len());
        for mut s in links {
            s.end = s.end.min(cols);
            if let Some(m) = merged.last() {
                s.start = s.start.max(m.end);
            }
            if s.start >= s.end {
                continue;
            }
            match merged.last_mut() {
                Some(m) if m.link == s.link && m.end == s.start => m.end = s.end,
                _ => merged.push(s),
            }
        }
        for s in &merged {
            for x in &mut cells[usize::from(s.start)..usize::from(s.end)] {
                *x = x.with_flags(x.flags().union(CellFlags::HYPERLINK));
            }
        }
        for m in &mut marks {
            m.col = m.col.min(cols.saturating_sub(1));
        }
        if marks.len() > MAX_MARKS_PER_ROW {
            marks.drain(..marks.len() - MAX_MARKS_PER_ROW);
        }
        let mut row = Self {
            cells,
            flags: 0,
            extras: None,
        };
        row.set_wrapped(wrapped);
        if !(graphemes.is_empty() && merged.is_empty() && marks.is_empty()) {
            row.extras = Some(Box::new(RowExtras {
                graphemes,
                links: merged,
                marks,
            }));
        }
        row
    }

    /// Checks every row invariant; `Err` names the first violation.
    #[cfg(test)]
    pub(crate) fn check(&self, cols: u16) -> Result<(), String> {
        let n = self.cells.len();
        if n != usize::from(cols) {
            return Err(format!("row has {n} cells, expected {cols}"));
        }
        let gs = self.graphemes().map(|(c, s)| (c, s.to_string())).collect();
        Row::from_parts(
            self.cells.clone(),
            self.wrapped(),
            self.line_attr(),
            gs,
            self.hyperlink_spans().to_vec(),
            self.prompt_marks().to_vec(),
        )
        .map_err(|e| format!("{e:?}"))?;
        if self.extras.as_ref().is_some_and(|e| e.is_empty()) {
            return Err("empty side table not dropped".into());
        }
        if self.prompt_marks().len() > MAX_MARKS_PER_ROW {
            return Err("too many marks".into());
        }
        if let Some(e) = &self.extras {
            for w in e.links.windows(2) {
                if w[0].end == w[1].start && w[0].link == w[1].link {
                    return Err("adjacent equal link spans not merged".into());
                }
            }
        }
        for (i, c) in self.cells.iter().enumerate() {
            if c.flags().contains(CellFlags::WRAP_SPACER) && !c.is_empty() {
                return Err(format!("wrap spacer with text at {i}"));
            }
        }
        Ok(())
    }
}

/// Merges adjacent spans of the same link (spans are sorted and disjoint).
fn merge_spans(links: &mut Vec<LinkSpan>) {
    links.dedup_by(|next, prev| {
        if prev.link == next.link && prev.end == next.start {
            prev.end = next.end;
            true
        } else {
            false
        }
    });
}

/// The structural checks shared by [`Row::from_parts`] and
/// [`Row::validate_restored`]: width, wide-character pairing, sorted
/// in-range side-table entries, flag and side-table agreement.
fn check_parts<S: AsRef<str>>(
    cells: &[Cell],
    graphemes: &[(u16, S)],
    links: &[LinkSpan],
    marks: &[PromptMark],
) -> Result<(), RowError> {
    let n = cells.len();
    if n == 0 || n > usize::from(crate::config::MAX_COLS) {
        return Err(RowError::BadWidth);
    }
    for (i, c) in cells.iter().enumerate() {
        let f = c.flags();
        let next_is_spacer = cells
            .get(i + 1)
            .is_some_and(|n| n.flags().contains(CellFlags::SPACER));
        if f.contains(CellFlags::WIDE)
            && (f.contains(CellFlags::SPACER) || c.is_empty() || !next_is_spacer)
        {
            return Err(RowError::BrokenWide);
        }
        if f.contains(CellFlags::SPACER)
            && (!c.is_empty() || i == 0 || !cells[i - 1].flags().contains(CellFlags::WIDE))
        {
            return Err(RowError::BrokenWide);
        }
    }
    let mut prev: Option<u16> = None;
    for (col, tail) in graphemes {
        if usize::from(*col) >= n || prev.is_some_and(|p| p >= *col) {
            return Err(RowError::BadColumn);
        }
        prev = Some(*col);
        let c = cells[usize::from(*col)];
        if tail.as_ref().is_empty() || c.is_empty() || !c.flags().contains(CellFlags::GRAPHEME) {
            return Err(RowError::FlagMismatch);
        }
    }
    let gcount = cells
        .iter()
        .filter(|c| c.flags().contains(CellFlags::GRAPHEME))
        .count();
    if gcount != graphemes.len() {
        return Err(RowError::FlagMismatch);
    }
    let mut prev_end = 0u16;
    for s in links {
        if s.start >= s.end || usize::from(s.end) > n || s.start < prev_end {
            return Err(RowError::BadColumn);
        }
        prev_end = s.end;
    }
    let mut li = 0;
    for (i, c) in cells.iter().enumerate() {
        while li < links.len() && usize::from(links[li].end) <= i {
            li += 1;
        }
        let covered = links.get(li).is_some_and(|s| usize::from(s.start) <= i);
        if covered != c.flags().contains(CellFlags::HYPERLINK) {
            return Err(RowError::FlagMismatch);
        }
    }
    if marks.iter().any(|m| usize::from(m.col) >= n) {
        return Err(RowError::BadColumn);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_and_parts() {
        let mut r = Row::new(4);
        assert!(r.is_blank());
        r.set_wrapped(true);
        r.set_line_attr(LineAttr::DoubleHeightBottom);
        assert!(r.wrapped());
        assert_eq!(r.line_attr(), LineAttr::DoubleHeightBottom);
        assert!(!r.is_blank());
        assert!(r.flag_consistent(0));
        assert!(r.heap_bytes() >= 32);
        assert_eq!(
            Row::from_parts(vec![], false, LineAttr::Single, vec![], vec![], vec![]),
            Err(RowError::BadWidth)
        );
        let link = HyperlinkId::new(1).unwrap();
        let g = Cell::new(
            Some('e'),
            StyleId(0),
            CellFlags::GRAPHEME | CellFlags::HYPERLINK,
        );
        let h = Cell::new(Some('x'), StyleId(0), CellFlags::HYPERLINK);
        let r = Row::from_parts(
            vec![h, g, Cell::EMPTY],
            false,
            LineAttr::Single,
            vec![(1, "\u{301}".into())],
            vec![LinkSpan {
                start: 0,
                end: 2,
                link,
            }],
            vec![],
        )
        .unwrap();
        assert_eq!(r.grapheme_tail(1), Some("\u{301}"));
        assert_eq!(r.hyperlink(1), Some(link));
        assert_eq!(r.hyperlink(2), None);
        assert_eq!(r.cells().len(), 3);
    }

    #[test]
    fn from_parts_rejects_broken_rows() {
        let wide = Cell::new(Some('\u{4e00}'), StyleId(0), CellFlags::WIDE);
        let spacer = Cell::new(None, StyleId(0), CellFlags::SPACER);
        let ok = |cells: Vec<Cell>| {
            Row::from_parts(cells, false, LineAttr::Single, vec![], vec![], vec![])
        };
        assert!(ok(vec![wide, spacer]).is_ok());
        assert_eq!(ok(vec![wide, Cell::EMPTY]), Err(RowError::BrokenWide));
        assert_eq!(ok(vec![Cell::EMPTY, spacer]), Err(RowError::BrokenWide));
        assert_eq!(ok(vec![spacer]), Err(RowError::BrokenWide));
        assert_eq!(ok(vec![wide]), Err(RowError::BrokenWide));
        let g = Cell::new(Some('e'), StyleId(0), CellFlags::GRAPHEME);
        assert_eq!(ok(vec![g]), Err(RowError::FlagMismatch));
        let plain = vec![Cell::new(Some('a'), StyleId(0), CellFlags::NONE); 2];
        let mk = |gs: Vec<(u16, String)>, ls: Vec<LinkSpan>, ms: Vec<PromptMark>| {
            Row::from_parts(plain.clone(), false, LineAttr::Single, gs, ls, ms)
        };
        assert_eq!(
            mk(vec![(5, "x".into())], vec![], vec![]),
            Err(RowError::BadColumn)
        );
        assert_eq!(
            mk(vec![(0, "x".into())], vec![], vec![]),
            Err(RowError::FlagMismatch)
        );
        let link = HyperlinkId::new(3).unwrap();
        assert_eq!(
            mk(
                vec![],
                vec![LinkSpan {
                    start: 1,
                    end: 1,
                    link
                }],
                vec![]
            ),
            Err(RowError::BadColumn)
        );
        assert_eq!(
            mk(
                vec![],
                vec![LinkSpan {
                    start: 0,
                    end: 1,
                    link
                }],
                vec![]
            ),
            Err(RowError::FlagMismatch)
        );
        let mark = PromptMark {
            kind: PromptKind::PromptStart,
            col: 9,
            exit_code: None,
        };
        assert_eq!(mk(vec![], vec![], vec![mark]), Err(RowError::BadColumn));
        let mark = PromptMark { col: 0, ..mark };
        let r = mk(vec![], vec![], vec![mark; 20]).unwrap();
        assert_eq!(r.prompt_marks().len(), MAX_MARKS_PER_ROW);
    }
}
