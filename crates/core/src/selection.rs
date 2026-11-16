//! Text selection in grid coordinates.
//!
//! Endpoints are anchored to [`RowId`]s so a selection stays on its text
//! while output scrolls it into history. Row ids are renumbered on every
//! resize (a new geometry epoch, vt-core spec section 5), so a resize
//! clears the selection (our choice for Phase 2; reflow-aware selection is
//! a later refinement). Switching between the primary and alternate screen
//! clears it too.
//!
//! Point semantics depend on the mode: in [`SelectionMode::Cells`] and
//! [`SelectionMode::Block`] a [`GridPoint`]'s `col` is a boundary between
//! cells (the shell's hit test rounds to the nearer edge); in
//! [`SelectionMode::Words`] and [`SelectionMode::Lines`] it names the cell
//! that was clicked or dragged over.

use hermitty_render::Span;
use hermitty_vt_core::Terminal;
use hermitty_vt_core::grid::{Grid, RowId, RowRef};

/// A point between cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GridPoint {
    /// Row.
    pub row: RowId,
    /// Column boundary: the selection includes cells left of it when it is
    /// the end, right of it when it is the start.
    pub col: u16,
}

/// How a selection grows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SelectionMode {
    /// Cell by cell (drag).
    #[default]
    Cells,
    /// Whole words (double-click); word characters are Unicode
    /// alphanumerics plus `_-./~:@` (our choice; configurable in Phase 3).
    Words,
    /// Whole logical lines, following soft wraps (triple-click).
    Lines,
    /// A rectangle (Alt+drag).
    Block,
}

/// The current selection, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Selection {
    /// Where it started.
    pub anchor: GridPoint,
    /// Where it ends now.
    pub head: GridPoint,
    /// Mode.
    pub mode: SelectionMode,
}

/// Character classes for word selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Word,
    Space,
    Other,
}

/// The cell class: with `separators` (`selection.word_separators`,
/// daily-driver spec section 14.5) every character that is neither
/// whitespace nor a separator belongs to a word; without, the Phase 2 rule
/// (alphanumerics plus `_-./~:@`).
fn class_of(text: &str, separators: Option<&str>) -> Class {
    match (text.chars().next(), separators) {
        (None, _) => Class::Space,
        (Some(c), _) if c.is_whitespace() => Class::Space,
        (Some(c), Some(seps)) if seps.contains(c) => Class::Other,
        (Some(_), Some(_)) => Class::Word,
        (Some(c), None) if c.is_alphanumeric() || "_-./~:@".contains(c) => Class::Word,
        (Some(_), None) => Class::Other,
    }
}

/// The text of the cell at `col` (a spacer reports its wide head's text).
fn cell_text(row: &RowRef<'_>, col: u16) -> String {
    let Some(cell) = row.cell(col) else {
        return String::new();
    };
    if cell.is_spacer() && col > 0 {
        return row.cell(col - 1).map(|c| c.text()).unwrap_or_default();
    }
    cell.text()
}

/// A resolved selection: `start` and `end` are boundaries, `start <= end`
/// in reading order; for blocks the columns are the rectangle's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Range {
    pub start: GridPoint,
    pub end: GridPoint,
    pub block: bool,
}

impl Selection {
    /// A selection of one point (empty in cell and block mode).
    pub fn new(at: GridPoint, mode: SelectionMode) -> Self {
        Self {
            anchor: at,
            head: at,
            mode,
        }
    }

    /// Resolves the endpoints against the grid (word and line expansion,
    /// wide characters). `None` when nothing is selected.
    pub(crate) fn range(&self, term: &Terminal) -> Option<Range> {
        self.range_with(term, None)
    }

    fn range_with(&self, term: &Terminal, separators: Option<&str>) -> Option<Range> {
        let grid = term.grid();
        let (a, b) = if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        };
        let cols_of = |id: RowId| grid.row_by_id(id).map_or(grid.size().cols, |r| r.cols());
        let (mut start, mut end, block) = match self.mode {
            SelectionMode::Cells => (a, b, false),
            SelectionMode::Block => {
                let (c0, c1) = (
                    self.anchor.col.min(self.head.col),
                    self.anchor.col.max(self.head.col),
                );
                (
                    GridPoint {
                        row: a.row,
                        col: c0,
                    },
                    GridPoint {
                        row: b.row,
                        col: c1,
                    },
                    true,
                )
            }
            SelectionMode::Words => {
                let s = word_edge(grid, a, false, separators);
                let mut e = word_edge(grid, b, true, separators);
                e.col = e.col.saturating_add(1).min(cols_of(e.row));
                (s, e, false)
            }
            SelectionMode::Lines => {
                let mut s = a.row;
                while let Some(prev) = s.0.checked_sub(1).map(RowId)
                    && grid.row_by_id(prev).is_some_and(|r| r.wrapped())
                {
                    s = prev;
                }
                let mut e = b.row;
                while grid.row_by_id(e).is_some_and(|r| r.wrapped())
                    && grid.row_by_id(RowId(e.0 + 1)).is_some()
                {
                    e = RowId(e.0 + 1);
                }
                (
                    GridPoint { row: s, col: 0 },
                    GridPoint {
                        row: e,
                        col: cols_of(e),
                    },
                    false,
                )
            }
        };
        if !block {
            // Never split a wide character.
            if let Some(r) = grid.row_by_id(start.row)
                && let Some(c) = r.cell(start.col)
                && c.is_spacer()
            {
                start.col -= 1;
            }
            if end.col > 0
                && let Some(r) = grid.row_by_id(end.row)
                && let Some(c) = r.cell(end.col - 1)
                && c.is_wide()
            {
                end.col += 1;
            }
        }
        let empty = if block {
            start.col == end.col
        } else {
            start >= end
        };
        (!empty).then_some(Range { start, end, block })
    }

    /// Whether nothing is selected.
    pub fn is_empty(&self, term: &Terminal) -> bool {
        self.range(term).is_none()
    }

    /// The highlighted spans for the viewport whose top row is `top`
    /// (`rows` rows of `cols` columns), sorted by row.
    pub fn spans(&self, term: &Terminal, top: RowId, rows: u16, cols: u16) -> Vec<Span> {
        self.spans_inner(term, top, rows, cols, None)
    }

    /// [`spans`](Self::spans) with word selection split at `separators`
    /// (`selection.word_separators`).
    pub fn spans_with(
        &self,
        term: &Terminal,
        top: RowId,
        rows: u16,
        cols: u16,
        separators: &str,
    ) -> Vec<Span> {
        self.spans_inner(term, top, rows, cols, Some(separators))
    }

    fn spans_inner(
        &self,
        term: &Terminal,
        top: RowId,
        rows: u16,
        cols: u16,
        separators: Option<&str>,
    ) -> Vec<Span> {
        let Some(range) = self.range_with(term, separators) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for r in 0..rows {
            let id = RowId(top.0 + u64::from(r));
            if let Some((c0, c1)) = range.cols_on(id, cols)
                && c1 > c0
            {
                out.push(Span {
                    row: r,
                    start: c0,
                    end: c1,
                });
            }
        }
        out
    }

    /// The selected text: soft-wrapped rows join without a newline, hard
    /// line ends become `\n` (`\r\n` is the shell's business on Windows
    /// clipboards), trailing spaces trimmed per `clipboard.trim_trailing_spaces`.
    /// Block selections end every row with `\n` except the last.
    pub fn text(&self, term: &Terminal, trim_trailing_spaces: bool) -> String {
        self.text_inner(term, trim_trailing_spaces, None)
    }

    /// [`text`](Self::text) with word selection split at `separators`.
    pub fn text_with(
        &self,
        term: &Terminal,
        trim_trailing_spaces: bool,
        separators: &str,
    ) -> String {
        self.text_inner(term, trim_trailing_spaces, Some(separators))
    }

    /// Everything: the oldest history row to the last row of the active
    /// area that holds text (`select_all`; blank rows below the output
    /// are left out).
    pub fn all(term: &Terminal) -> Self {
        let grid = term.grid();
        let size = grid.size();
        let last = (0..size.rows)
            .rev()
            .find(|r| {
                grid.active_row(*r)
                    .is_some_and(|row| !row.text().trim_end().is_empty())
            })
            .map_or(grid.active_row_id(0), |r| grid.active_row_id(r));
        Self {
            anchor: GridPoint {
                row: grid.oldest_row_id(),
                col: 0,
            },
            head: GridPoint {
                row: last,
                col: size.cols,
            },
            mode: SelectionMode::Cells,
        }
    }

    fn text_inner(
        &self,
        term: &Terminal,
        trim_trailing_spaces: bool,
        separators: Option<&str>,
    ) -> String {
        let Some(range) = self.range_with(term, separators) else {
            return String::new();
        };
        let grid = term.grid();
        let mut out = String::new();
        let mut line = String::new();
        let mut id = range.start.row;
        while id <= range.end.row {
            if let Some(row) = grid.row_by_id(id)
                && let Some((c0, c1)) = range.cols_on(id, row.cols())
            {
                for col in c0..c1 {
                    let Some(cell) = row.cell(col) else { break };
                    if cell.is_spacer() {
                        continue;
                    }
                    if cell.cell().is_empty() {
                        line.push(' ');
                    } else {
                        cell.write_text(&mut line);
                    }
                }
                let last = id == range.end.row;
                let soft = !range.block && row.wrapped() && c1 >= row.cols();
                if !soft {
                    if trim_trailing_spaces {
                        line.truncate(line.trim_end_matches(' ').len());
                    }
                    out.push_str(&line);
                    line.clear();
                    if !last {
                        out.push('\n');
                    }
                }
            }
            id = RowId(id.0 + 1);
        }
        if !line.is_empty() {
            if trim_trailing_spaces {
                line.truncate(line.trim_end_matches(' ').len());
            }
            out.push_str(&line);
        }
        out
    }
}

impl Range {
    /// The selected columns `[c0, c1)` of row `id` with `cols` columns.
    fn cols_on(&self, id: RowId, cols: u16) -> Option<(u16, u16)> {
        if id < self.start.row || id > self.end.row {
            return None;
        }
        if self.block {
            return Some((self.start.col.min(cols), self.end.col.min(cols)));
        }
        let c0 = if id == self.start.row {
            self.start.col
        } else {
            0
        };
        let c1 = if id == self.end.row {
            self.end.col
        } else {
            cols
        };
        Some((c0.min(cols), c1.min(cols)))
    }
}

/// The first (`forward == false`) or last cell of the run of cells of the
/// same class as the cell at `p`, following soft wraps.
fn word_edge(grid: &Grid, p: GridPoint, forward: bool, separators: Option<&str>) -> GridPoint {
    let Some(row) = grid.row_by_id(p.row) else {
        return p;
    };
    let col = p.col.min(row.cols().saturating_sub(1));
    let class = class_of(&cell_text(&row, col), separators);
    if class == Class::Other {
        return GridPoint { row: p.row, col };
    }
    let mut cur = GridPoint { row: p.row, col };
    // Bounded walk: at most a few screens of text.
    for _ in 0..(1 << 16) {
        let next = if forward {
            step_right(grid, cur)
        } else {
            step_left(grid, cur)
        };
        let Some(n) = next else { break };
        let Some(r) = grid.row_by_id(n.row) else {
            break;
        };
        if class_of(&cell_text(&r, n.col), separators) != class {
            break;
        }
        cur = n;
    }
    cur
}

fn step_left(grid: &Grid, p: GridPoint) -> Option<GridPoint> {
    if p.col > 0 {
        return Some(GridPoint {
            row: p.row,
            col: p.col - 1,
        });
    }
    let prev = RowId(p.row.0.checked_sub(1)?);
    let r = grid.row_by_id(prev)?;
    r.wrapped().then(|| GridPoint {
        row: prev,
        col: r.cols().saturating_sub(1),
    })
}

fn step_right(grid: &Grid, p: GridPoint) -> Option<GridPoint> {
    let r = grid.row_by_id(p.row)?;
    if p.col + 1 < r.cols() {
        return Some(GridPoint {
            row: p.row,
            col: p.col + 1,
        });
    }
    let next = RowId(p.row.0 + 1);
    (r.wrapped() && grid.row_by_id(next).is_some()).then_some(GridPoint { row: next, col: 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermitty_vt_core::{Config, Size};

    fn term(cols: u16, rows: u16, bytes: &[u8]) -> Terminal {
        let mut t = Terminal::new(Config {
            size: Size::new(cols, rows),
            ..Config::default()
        });
        t.advance(bytes);
        t
    }

    fn at(t: &Terminal, row: u16, col: u16) -> GridPoint {
        GridPoint {
            row: t.grid().active_row_id(row),
            col,
        }
    }

    fn sel(t: &Terminal, a: (u16, u16), b: (u16, u16), mode: SelectionMode) -> Selection {
        Selection {
            anchor: at(t, a.0, a.1),
            head: at(t, b.0, b.1),
            mode,
        }
    }

    #[test]
    fn cells_single_and_multi_row() {
        let t = term(10, 3, b"hello wor\r\nsecond    \r\nthird");
        let s = sel(&t, (0, 1), (0, 4), SelectionMode::Cells);
        assert_eq!(s.text(&t, true), "ell");
        // Backwards drag gives the same text.
        let s = sel(&t, (0, 4), (0, 1), SelectionMode::Cells);
        assert_eq!(s.text(&t, true), "ell");
        let s = sel(&t, (0, 6), (2, 3), SelectionMode::Cells);
        assert_eq!(s.text(&t, true), "wor\nsecond\nthi");
        assert_eq!(s.text(&t, false), "wor \nsecond    \nthi");
        let top = t.grid().active_row_id(0);
        assert_eq!(
            s.spans(&t, top, 3, 10),
            [
                Span {
                    row: 0,
                    start: 6,
                    end: 10
                },
                Span {
                    row: 1,
                    start: 0,
                    end: 10
                },
                Span {
                    row: 2,
                    start: 0,
                    end: 3
                },
            ]
        );
        // Empty.
        let s = sel(&t, (1, 2), (1, 2), SelectionMode::Cells);
        assert!(s.is_empty(&t));
        assert_eq!(s.text(&t, true), "");
        assert!(s.spans(&t, top, 3, 10).is_empty());
    }

    #[test]
    fn soft_wraps_join_without_newline() {
        // 5 columns: "abcdefgh" wraps after "abcde".
        let t = term(5, 3, b"abcdefgh\r\nxy");
        let s = sel(&t, (0, 0), (2, 2), SelectionMode::Cells);
        assert_eq!(s.text(&t, true), "abcdefgh\nxy");
    }

    #[test]
    fn words_and_lines() {
        let t = term(20, 2, b"cd ~/src/a_b.rs; ok\r\nnext");
        // Double-click inside the path.
        let s = sel(&t, (0, 6), (0, 6), SelectionMode::Words);
        assert_eq!(s.text(&t, true), "~/src/a_b.rs");
        // Dragging to `ok` extends to the whole word there.
        let s = sel(&t, (0, 6), (0, 18), SelectionMode::Words);
        assert_eq!(s.text(&t, true), "~/src/a_b.rs; ok");
        // A punctuation cell selects itself.
        let s = sel(&t, (0, 15), (0, 15), SelectionMode::Words);
        assert_eq!(s.text(&t, true), ";");
        // Triple-click: the whole line.
        let s = sel(&t, (0, 4), (0, 4), SelectionMode::Lines);
        assert_eq!(s.text(&t, true), "cd ~/src/a_b.rs; ok");
        let s = sel(&t, (0, 4), (1, 0), SelectionMode::Lines);
        assert_eq!(s.text(&t, true), "cd ~/src/a_b.rs; ok\nnext");
    }

    #[test]
    fn word_separators_and_select_all() {
        let t = term(30, 2, b"x=$HOME/a,b (c#d) e\r\nlast");
        let seps = hermitty_config::model::DEFAULT_WORD_SEPARATORS;
        let s = sel(&t, (0, 4), (0, 4), SelectionMode::Words);
        assert_eq!(s.text_with(&t, true, seps), "x=$HOME/a", "`,` separates");
        assert_eq!(s.text(&t, true), "HOME/a", "Phase 2 rule");
        let s = sel(&t, (0, 13), (0, 13), SelectionMode::Words);
        assert_eq!(s.text_with(&t, true, seps), "c#d", "brackets separate");
        assert_eq!(
            s.spans_with(&t, RowId(0), 2, 30, seps),
            [Span {
                row: 0,
                start: 13,
                end: 16
            }]
        );
        let all = Selection::all(&t);
        assert_eq!(all.text(&t, true), "x=$HOME/a,b (c#d) e\nlast");
    }

    #[test]
    fn words_and_lines_follow_soft_wraps() {
        let t = term(6, 3, b"xx abcdefgh yy");
        // Row 0 "xx abc", row 1 "defgh ", row 2 "yy".
        let s = sel(&t, (1, 1), (1, 1), SelectionMode::Words);
        assert_eq!(s.text(&t, true), "abcdefgh");
        let s = sel(&t, (1, 0), (1, 0), SelectionMode::Lines);
        assert_eq!(s.text(&t, true), "xx abcdefgh yy");
    }

    #[test]
    fn wide_characters_are_never_split() {
        // `中` occupies columns 1 and 2.
        let t = term(10, 1, "a中b".as_bytes());
        // Start boundary on the spacer.
        let s = sel(&t, (0, 2), (0, 4), SelectionMode::Cells);
        assert_eq!(s.text(&t, true), "中b");
        // End boundary just after the wide head.
        let s = sel(&t, (0, 0), (0, 2), SelectionMode::Cells);
        assert_eq!(s.text(&t, true), "a中");
        // Combining marks come along.
        let t = term(10, 1, "e\u{301}x".as_bytes());
        let s = sel(&t, (0, 0), (0, 1), SelectionMode::Cells);
        assert_eq!(s.text(&t, true), "e\u{301}");
    }

    #[test]
    fn block_selection() {
        let t = term(10, 3, b"0123456789\r\nabcdefghij\r\nABCDEFGHIJ");
        let s = sel(&t, (0, 2), (2, 5), SelectionMode::Block);
        assert_eq!(s.text(&t, true), "234\ncde\nCDE");
        let top = t.grid().active_row_id(0);
        assert_eq!(s.spans(&t, top, 3, 10).len(), 3);
        assert!(
            s.spans(&t, top, 3, 10)
                .iter()
                .all(|sp| (sp.start, sp.end) == (2, 5))
        );
    }

    #[test]
    fn selection_follows_text_into_history() {
        let mut t = term(10, 2, b"first\r\nsecond");
        let s = sel(&t, (0, 0), (0, 5), SelectionMode::Cells);
        t.advance(b"\r\nthird\r\nfourth");
        // The selected row is now in history; the text is unchanged.
        assert_eq!(s.text(&t, true), "first");
        // Viewport at the bottom: not visible.
        let top = t.grid().active_row_id(0);
        assert!(s.spans(&t, top, 2, 10).is_empty());
        // Scrolled back two rows: on the first viewport row.
        let top = RowId(top.0 - 2);
        assert_eq!(
            s.spans(&t, top, 2, 10),
            [Span {
                row: 0,
                start: 0,
                end: 5
            }]
        );
    }
}
