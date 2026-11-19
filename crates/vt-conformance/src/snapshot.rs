//! Normalised screen state, read from any [`Engine`] through the trait.
//!
//! Normalisation rules (shared by every engine, so they cannot hide a
//! divergence that matters on screen):
//! - A cell whose text is a single space is recorded as empty text. ECMA-48
//!   erasure and an explicitly printed space look the same, and engines differ
//!   in which one they store.
//! - Modes are read from a fixed list ([`TRACKED_MODES`]). A mode the
//!   reference engine does not know is skipped; one the engine under test does
//!   not know, but the reference does, is a divergence.

use crabitty_vt_core::{CellState, CursorState, Engine, Mode, Screen, Size};

/// Modes compared at every checkpoint, with a short label for reports.
pub const TRACKED_MODES: &[(Mode, &str)] = &[
    (Mode::Ansi(4), "IRM insert"),
    (Mode::Ansi(20), "LNM newline"),
    (Mode::Dec(1), "DECCKM cursor keys"),
    (Mode::Dec(6), "DECOM origin"),
    (Mode::Dec(7), "DECAWM autowrap"),
    (Mode::Dec(25), "DECTCEM cursor visible"),
    (Mode::Dec(1000), "mouse normal"),
    (Mode::Dec(1002), "mouse button"),
    (Mode::Dec(1003), "mouse any"),
    (Mode::Dec(1006), "mouse SGR"),
    (Mode::Dec(1049), "alt screen + save cursor"),
    (Mode::Dec(2004), "bracketed paste"),
    (Mode::Dec(2026), "synchronized output"),
];

/// One row of the active area.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowSnapshot {
    /// Soft-wrap flag, `None` if the engine does not report it.
    pub wrapped: Option<bool>,
    /// Cells, left to right. A missing cell (engine returned `None`) is blank.
    pub cells: Vec<Option<CellState>>,
}

/// Engine state at one checkpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// Grid size.
    pub size: Size,
    /// Cursor.
    pub cursor: CursorState,
    /// Active screen.
    pub screen: Screen,
    /// Parser at ground.
    pub at_ground: bool,
    /// Values of [`TRACKED_MODES`], in order.
    pub modes: Vec<Option<bool>>,
    /// Active-area rows, top to bottom.
    pub rows: Vec<RowSnapshot>,
    /// Reply bytes drained since the previous checkpoint.
    pub replies: Vec<u8>,
}

fn normalise(mut cell: CellState) -> CellState {
    if cell.text == " " {
        cell.text.clear();
    }
    cell
}

impl Snapshot {
    /// Reads the full state of `engine`, draining its pending replies.
    pub fn capture(engine: &mut dyn Engine) -> Self {
        let replies = engine.take_replies();
        let size = engine.size();
        let rows = (0..size.rows)
            .map(|r| RowSnapshot {
                wrapped: engine.row_wrapped(r),
                cells: (0..size.cols)
                    .map(|c| engine.cell(r, c).map(normalise))
                    .collect(),
            })
            .collect();
        Self {
            size,
            cursor: engine.cursor(),
            screen: engine.active_screen(),
            at_ground: engine.at_ground(),
            modes: TRACKED_MODES.iter().map(|(m, _)| engine.mode(*m)).collect(),
            rows,
            replies,
        }
    }

    /// The screen as plain text, one line per row, trailing blanks trimmed.
    /// Wide-character continuation cells contribute nothing.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for row in &self.rows {
            let mut line = String::new();
            for cell in row.cells.iter().flatten() {
                if cell.width == crabitty_vt_core::CellWidth::Continuation {
                    continue;
                }
                if cell.text.is_empty() {
                    line.push(' ');
                } else {
                    line.push_str(&cell.text);
                }
            }
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }
}
