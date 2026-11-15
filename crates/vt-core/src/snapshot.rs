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
use crate::input::{KittyKeyboardFlags, MouseEncoding, MouseTracking};
use crate::parser::ParserMode;
use crate::term::{Charset, CursorShape, Mode, WorkingDirectory};

/// Version of the [`SavedState`] layout. Bumped on any field change; the
/// daemon refuses to restore a different version.
pub const SAVED_STATE_VERSION: u32 = 2;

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

/// Where the last printed grapheme cluster sits and the UAX #29 state after
/// it: a following code point joins that cluster only while the cursor is
/// still right after it (spec "Grapheme clusters").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SavedLastPrint {
    /// Active row of the cluster.
    pub row: u16,
    /// Column of the cluster's first cell.
    pub col: u16,
    /// [`GraphemeState::to_raw`](crate::unicode::GraphemeState::to_raw).
    pub grapheme_state: u32,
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
    /// Mouse tracking in force: the last of modes 9/1000/1002/1003 set. Not
    /// derivable from the mode bits when several are set.
    pub mouse_tracking: MouseTracking,
    /// Mouse encoding in force: the last of modes 1005/1006/1015/1016 set.
    pub mouse_encoding: MouseEncoding,
    /// DECSCL conformance level, 61..=65.
    pub conformance_level: u16,
    /// Protection model last selected: 0 none, 1 ISO (SPA), 2 DEC (DECSCA).
    pub protection: u8,
    /// DECSACE: DECCARA/DECRARA act on the exact rectangle.
    pub attr_change_rect: bool,
    /// Last printed cluster, for grapheme joining.
    pub last_print: Option<SavedLastPrint>,
    /// Last printed character, for REP.
    pub last_char: Option<char>,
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
    /// An enum-like integer is out of range, a mode is unknown or repeated,
    /// or two fields contradict each other (alternate-screen mode bits and
    /// the active screen, DECANM and the parser grammar, the mouse winners
    /// and their mode bits).
    Value,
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
