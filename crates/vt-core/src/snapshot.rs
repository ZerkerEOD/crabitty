//! Save and restore of the complete engine state, for the session daemon
//! (spec 5.8, ADR 0115).
//!
//! [`SavedState`] is plain data with public fields, grouped like the ADR 0115
//! snapshot sections so `session-proto` can encode each group as one section.
//! This crate does not define the wire format. Round-trip rule, tested for
//! every field: `restore(save(t))` followed by any bytes and resizes gives the
//! same state as `t` given the same bytes and resizes.
//!
//! The parser is saved as its raw tail ([`ParserTail`](crate::parser::ParserTail)),
//! never as internal state.

use crate::grid::{Hyperlink, Rgb, Row, RowError, Screen, Size, Style};
use crate::input::KittyKeyboardFlags;
use crate::parser::ParserMode;
use crate::term::{Charset, CursorShape, Mode, WorkingDirectory};

/// Version of the [`SavedState`] layout. Bumped on any field change; the
/// daemon refuses to restore a different version.
pub const SAVED_STATE_VERSION: u32 = 1;

/// What to include in a save.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SaveOptions {
    /// Newest scrollback rows to include; `None` includes all. The daemon
    /// sends the visible screens first and pages history on demand
    /// (ADR 0115).
    pub history_rows: Option<usize>,
}

/// One grid.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedGrid {
    /// Styles referred to by the rows' cells: index = `StyleId.0`. Entry 0 is
    /// the default style.
    pub styles: Vec<Style>,
    /// Scrollback rows included, oldest first.
    pub history: Vec<Row>,
    /// Scrollback rows that exist but were not included (older than
    /// `history`).
    pub history_omitted: u64,
    /// Row id of the oldest row that exists (omitted ones included).
    pub oldest_row_id: u64,
    /// The active area, top to bottom; exactly `size.rows` rows of
    /// `size.cols` cells.
    pub active: Vec<Row>,
    /// Geometry epoch.
    pub geometry_epoch: u64,
}

/// Character set state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SavedCharsets {
    /// G0..G3 designations.
    pub g: [Charset; 4],
    /// G-set invoked into GL.
    pub gl: u8,
    /// G-set invoked into GR.
    pub gr: u8,
    /// Pending single shift (2 or 3).
    pub single_shift: Option<u8>,
}

/// A cursor with its pen; the live cursor and DECSC slots use it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SavedCursor {
    /// Row in the active area.
    pub row: u16,
    /// Column.
    pub col: u16,
    /// DEC last-column flag.
    pub pending_wrap: bool,
    /// Current rendition.
    pub style: Style,
    /// DECSCA / SPA protection for new characters.
    pub protected: bool,
    /// Index + 1 into [`SavedState::hyperlinks`] of the open OSC 8 link.
    pub hyperlink: Option<u32>,
    /// Character sets (meaningful in DECSC slots; the live set is
    /// [`SavedState::charsets`]).
    pub charsets: SavedCharsets,
    /// DECOM at save time (DECSC slots only).
    pub origin: bool,
}

/// The full engine state (ADR 0115 checklist).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SavedState {
    /// [`SAVED_STATE_VERSION`].
    pub version: u32,
    /// [`CONFORMANCE_REV`](crate::CONFORMANCE_REV) of the saving engine.
    pub conformance_rev: u32,
    /// Size.
    pub size: Size,
    /// Active screen.
    pub active_screen: Screen,
    /// Primary grid.
    pub primary: SavedGrid,
    /// Alternate grid, if allocated.
    pub alternate: Option<SavedGrid>,
    /// Live cursor (of the active screen).
    pub cursor: SavedCursor,
    /// DECSC slots for primary and alternate.
    pub saved_cursors: [Option<SavedCursor>; 2],
    /// Live character sets.
    pub charsets: SavedCharsets,
    /// Modes that differ from power-on.
    pub modes: Vec<(Mode, bool)>,
    /// XTSAVE slots.
    pub saved_modes: Vec<(Mode, bool)>,
    /// Scroll margins: top, bottom, left, right (0-based, inclusive).
    pub margins: [u16; 4],
    /// Columns with a tab stop.
    pub tab_stops: Vec<u16>,
    /// DECSCUSR shape.
    pub cursor_shape: CursorShape,
    /// DECSCUSR blink.
    pub cursor_blink: bool,
    /// Window title.
    pub title: String,
    /// Icon title.
    pub icon_title: String,
    /// XTWINOPS title stack (window, icon), bottom first.
    pub title_stack: Vec<(String, String)>,
    /// OSC 4 overrides.
    pub palette_overrides: Vec<(u8, Rgb)>,
    /// OSC 10 override.
    pub foreground_override: Option<Rgb>,
    /// OSC 11 override.
    pub background_override: Option<Rgb>,
    /// OSC 12 override.
    pub cursor_color_override: Option<Rgb>,
    /// Kitty keyboard flag stacks, primary then alternate; top last.
    pub kitty_keyboard: [Vec<KittyKeyboardFlags>; 2],
    /// modifyOtherKeys level.
    pub modify_other_keys: u8,
    /// Hyperlinks referred to by rows and cursors; id `n` is entry `n - 1`.
    pub hyperlinks: Vec<Hyperlink>,
    /// OSC 7 directory.
    pub working_directory: Option<WorkingDirectory>,
    /// Replies use 8-bit controls (S8C1T).
    pub eight_bit_replies: bool,
    /// Ambiguous-width setting the grid was built with.
    pub ambiguous_wide: bool,
    /// Parser grammar.
    pub parser_mode: ParserMode,
    /// Parser tail bytes.
    pub parser_tail: Vec<u8>,
    /// Parser tail overflow flag.
    pub parser_discarding: bool,
}

/// Why a saved state was refused. Restore never panics and never trusts a
/// count or index it has not checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreError {
    /// Unknown [`SAVED_STATE_VERSION`].
    Version(u32),
    /// Different conformance revision: replaying bytes could diverge.
    ConformanceRev(u32),
    /// Size outside the hard limits, or a row of the wrong width or count.
    Geometry,
    /// A row failed validation.
    Row(RowError),
    /// A style or hyperlink index is out of range.
    Index,
    /// A cursor, margin or tab stop lies outside the grid.
    Position,
    /// A table or stack exceeds the local configuration's limits.
    Limits,
    /// The parser tail is longer than the local caps allow.
    ParserTail,
}

impl From<RowError> for RestoreError {
    fn from(e: RowError) -> Self {
        Self::Row(e)
    }
}

impl std::fmt::Display for RestoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "saved state rejected: {self:?}")
    }
}

impl std::error::Error for RestoreError {}
