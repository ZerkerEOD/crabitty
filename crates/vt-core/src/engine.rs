//! The object-safe test trait shared by our engine, the oracle and
//! [`NullEngine`](crate::NullEngine) (ADR 0118).
//!
//! The trait is a *test view*: plain owned values, normalised so that two very
//! different engines can be compared field by field. Product code uses
//! [`Terminal`] directly and never goes through this trait.
//!
//! Methods added in Phase 1 have default bodies that return `None`, meaning
//! "this engine cannot report it"; the rig skips such fields instead of treating
//! them as equal (report 18).

use crate::event::Event;
use crate::grid::{Screen, Size, Style};
use crate::input::{KeyEvent, MouseEvent};
use crate::term::{Mode, Terminal};

/// Cursor state as read back from an engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CursorState {
    /// 0-based column in the active area.
    pub col: u16,
    /// 0-based row in the active area.
    pub row: u16,
    /// The cursor is in the last column with a wrap pending: the next printed
    /// character wraps to the next line first (DEC "last column flag").
    pub pending_wrap: bool,
    /// Text cursor enable mode (DECTCEM, DEC private mode 25).
    pub visible: bool,
}

/// How much horizontal space a cell's content occupies (test view).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CellWidth {
    /// One column (or a blank cell).
    #[default]
    Narrow,
    /// The first column of a two-column (East Asian wide or emoji) character.
    Wide,
    /// The second column of a wide character. Holds no text of its own.
    Continuation,
}

/// The state of one cell (test view).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct CellState {
    /// The grapheme cluster in the cell, or an empty string for a cell that
    /// holds no character (never written, or erased).
    pub text: String,
    /// Width class of the cell.
    pub width: CellWidth,
    /// Rendition, resolved from the style table.
    pub style: Style,
}

impl CellState {
    /// A blank cell with default rendition.
    pub fn blank() -> Self {
        Self::default()
    }
}

/// A VT engine as seen by tests: feed it bytes, then read its state back.
///
/// The trait is object-safe so a runner can hold `Box<dyn Engine>` for the
/// product engine, the oracle and [`NullEngine`](crate::NullEngine) alike.
/// Construction is not part of the trait; the rig wraps constructors in
/// factories.
///
/// Readback methods take `&self`. Implementations that need mutation to answer
/// (for example a WebAssembly oracle) use interior mutability.
///
/// Coordinates are 0-based and address the active area (the bottom `rows`
/// rows, excluding scrollback). Out-of-range coordinates return `None`.
pub trait Engine {
    /// Short identifier for reports, for example `"null"` or the oracle's name
    /// and version.
    fn name(&self) -> &str;

    /// Out-of-band hard reset, equivalent in effect to RIS (`ESC c`). Size is
    /// kept.
    fn reset(&mut self);

    /// Resizes the grid, as when the host window changes size.
    fn resize(&mut self, size: Size);

    /// Feeds bytes received from the program. Accepts any byte sequence,
    /// including invalid UTF-8 and sequences split at arbitrary boundaries.
    fn feed(&mut self, bytes: &[u8]);

    /// Whether the parser is in its ground state (not inside an escape,
    /// control or string sequence).
    fn at_ground(&self) -> bool;

    /// Drains the bytes the terminal would send back to the host (device
    /// attribute, status and position reports, and similar replies), in order.
    fn take_replies(&mut self) -> Vec<u8>;

    /// Current grid size.
    fn size(&self) -> Size;

    /// Current cursor state.
    fn cursor(&self) -> CursorState;

    /// Which screen buffer is active.
    fn active_screen(&self) -> Screen;

    /// Current value of a mode, or `None` if the engine does not know it.
    fn mode(&self, mode: Mode) -> Option<bool>;

    /// The cell at `row`, `col` in the active area.
    fn cell(&self, row: u16, col: u16) -> Option<CellState>;

    /// Whether `row` soft-wraps into the next row (it was filled by
    /// auto-wrap rather than ended by a line feed). `None` if unknown or out of
    /// range.
    fn row_wrapped(&self, row: u16) -> Option<bool>;

    /// Drains pending events. `None`: this engine does not report events.
    fn take_events(&mut self) -> Option<Vec<Event>> {
        None
    }

    /// Window title (OSC 0 / OSC 2). `None`: not reported.
    fn title(&self) -> Option<String> {
        None
    }

    /// Number of scrollback rows on the primary screen. `None`: not reported.
    fn scrollback_len(&self) -> Option<usize> {
        None
    }

    /// One cell of scrollback; `index` 0 is the oldest row. `None`: not
    /// reported or out of range.
    fn scrollback_cell(&self, index: usize, col: u16) -> Option<CellState> {
        let _ = (index, col);
        None
    }

    /// Whether scrollback row `index` (0 = oldest) soft-wraps.
    fn scrollback_row_wrapped(&self, index: usize) -> Option<bool> {
        let _ = index;
        None
    }

    /// The OSC 8 URI of the cell at `row`, `col` in the active area.
    /// Outer `None`: not reported; `Some(None)`: no hyperlink.
    fn hyperlink(&self, row: u16, col: u16) -> Option<Option<String>> {
        let _ = (row, col);
        None
    }

    /// Bytes the terminal sends for a key event in its current modes.
    /// `None`: this engine cannot encode keys. `Some(empty)`: no bytes.
    fn encode_key(&mut self, key: &KeyEvent) -> Option<Vec<u8>> {
        let _ = key;
        None
    }

    /// Bytes the terminal sends for a mouse event in its current modes.
    fn encode_mouse(&mut self, mouse: &MouseEvent) -> Option<Vec<u8>> {
        let _ = mouse;
        None
    }

    /// Bytes the terminal sends for pasted text (bracketed paste, filtering).
    fn encode_paste(&mut self, text: &str) -> Option<Vec<u8>> {
        let _ = text;
        None
    }

    /// Bytes the terminal sends when focus changes (mode 1004).
    fn encode_focus(&mut self, focused: bool) -> Option<Vec<u8>> {
        let _ = focused;
        None
    }
}

impl Engine for Terminal {
    fn name(&self) -> &str {
        "vt-core"
    }

    fn reset(&mut self) {
        Terminal::reset(self);
    }

    fn resize(&mut self, size: Size) {
        Terminal::resize(self, size);
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.advance(bytes);
    }

    fn at_ground(&self) -> bool {
        Terminal::at_ground(self)
    }

    fn take_replies(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        Terminal::take_replies(self, &mut out);
        out
    }

    fn size(&self) -> Size {
        Terminal::size(self)
    }

    fn cursor(&self) -> CursorState {
        let c = Terminal::cursor(self);
        CursorState {
            col: c.col,
            row: c.row,
            pending_wrap: c.pending_wrap,
            visible: c.visible,
        }
    }

    fn active_screen(&self) -> Screen {
        Terminal::active_screen(self)
    }

    fn mode(&self, mode: Mode) -> Option<bool> {
        Terminal::mode(self, mode).as_bool()
    }

    fn cell(&self, row: u16, col: u16) -> Option<CellState> {
        let grid = self.grid();
        let row_ref = grid.active_row(row)?;
        let cell = row_ref.cell(col)?;
        let width = if cell.is_spacer() {
            CellWidth::Continuation
        } else if cell.is_wide() {
            CellWidth::Wide
        } else {
            CellWidth::Narrow
        };
        Some(CellState {
            text: cell.text(),
            width,
            style: *cell.style(),
        })
    }

    fn row_wrapped(&self, row: u16) -> Option<bool> {
        Some(self.grid().active_row(row)?.wrapped())
    }

    fn take_events(&mut self) -> Option<Vec<Event>> {
        Some(self.drain_events().collect())
    }

    fn title(&self) -> Option<String> {
        Some(Terminal::title(self).to_owned())
    }

    fn scrollback_len(&self) -> Option<usize> {
        Some(self.primary_grid().history_len())
    }

    fn scrollback_cell(&self, index: usize, col: u16) -> Option<CellState> {
        let row = self.primary_grid().history_row(index)?;
        let cell = row.cell(col)?;
        Some(CellState {
            text: cell.text(),
            width: if cell.is_spacer() {
                CellWidth::Continuation
            } else if cell.is_wide() {
                CellWidth::Wide
            } else {
                CellWidth::Narrow
            },
            style: *cell.style(),
        })
    }

    fn scrollback_row_wrapped(&self, index: usize) -> Option<bool> {
        Some(self.primary_grid().history_row(index)?.wrapped())
    }

    fn hyperlink(&self, row: u16, col: u16) -> Option<Option<String>> {
        let grid = self.grid();
        let cell = grid.active_row(row)?.cell(col)?;
        Some(
            cell.hyperlink()
                .and_then(|id| self.hyperlink_by_id(id))
                .map(|h| h.uri().to_owned()),
        )
    }

    fn encode_key(&mut self, key: &KeyEvent) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        Terminal::encode_key(self, key, &mut out);
        Some(out)
    }

    fn encode_mouse(&mut self, mouse: &MouseEvent) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        Terminal::encode_mouse(self, mouse, &mut out);
        Some(out)
    }

    fn encode_paste(&mut self, text: &str) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        Terminal::encode_paste(self, text, &mut out);
        Some(out)
    }

    fn encode_focus(&mut self, focused: bool) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        Terminal::encode_focus(self, focused, &mut out);
        Some(out)
    }
}
