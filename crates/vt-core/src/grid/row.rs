//! Rows: a fixed-width cell vector plus an optional side table.

use super::cell::{Cell, CellFlags};
use super::hyperlink::HyperlinkId;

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
    /// engine relies on. Style ids in `cells` must refer to the style table
    /// the row will be placed under.
    ///
    /// Stub (WP-grid): validates width only.
    pub fn from_parts(
        cells: Vec<Cell>,
        wrapped: bool,
        line_attr: LineAttr,
        graphemes: Vec<(u16, String)>,
        links: Vec<LinkSpan>,
        marks: Vec<PromptMark>,
    ) -> Result<Self, RowError> {
        if cells.is_empty() || cells.len() > usize::from(crate::config::MAX_COLS) {
            return Err(RowError::BadWidth);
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
        e.links
            .iter()
            .find(|s| s.start <= col && col < s.end)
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

    #[allow(dead_code)] // Used by the grid operations (WP-grid).
    pub(crate) fn cells_mut(&mut self) -> &mut [Cell] {
        &mut self.cells
    }

    /// Approximate heap bytes, for the scrollback byte cap.
    pub(crate) fn heap_bytes(&self) -> usize {
        let extras = self.extras.as_ref().map_or(0, |e| {
            std::mem::size_of::<RowExtras>()
                + e.graphemes.iter().map(|(_, s)| 16 + s.len()).sum::<usize>()
                + e.links.len() * std::mem::size_of::<LinkSpan>()
                + e.marks.len() * std::mem::size_of::<PromptMark>()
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
    }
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
        let r = Row::from_parts(
            vec![Cell::EMPTY; 3],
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
}
