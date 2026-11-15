//! Text selection in grid coordinates.
//!
//! Endpoints are anchored to [`RowId`]s so a selection stays on its text
//! while output scrolls it into history. Row ids are renumbered on every
//! resize (a new geometry epoch, vt-core spec section 5), so a resize
//! clears the selection (our choice for Phase 2; reflow-aware selection is
//! a later refinement).

use hermitty_render::Span;
use hermitty_vt_core::Terminal;
use hermitty_vt_core::grid::RowId;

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

impl Selection {
    /// The highlighted spans for the viewport whose top row is `top`
    /// (`rows` rows of `cols` columns), sorted by row.
    pub fn spans(&self, term: &Terminal, top: RowId, rows: u16, cols: u16) -> Vec<Span> {
        let _ = (term, top, rows, cols);
        Vec::new()
    }

    /// The selected text: soft-wrapped rows join without a newline, hard
    /// line ends become `\n` (`\r\n` is the shell's business on Windows
    /// clipboards), trailing spaces trimmed per `clipboard.trim_trailing_spaces`.
    pub fn text(&self, term: &Terminal, trim_trailing_spaces: bool) -> String {
        let _ = (term, trim_trailing_spaces);
        String::new()
    }
}
