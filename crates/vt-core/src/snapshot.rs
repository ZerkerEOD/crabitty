//! Save and restore of the complete engine state, for the session daemon
//! (spec 5.8, ADR 0115).
//!
//! [`SavedState`] is plain data with public fields, grouped like the ADR 0115
//! snapshot sections so `session-proto` can encode each group as one section.
//! This crate does not define the wire format. Round-trip rule, tested for
//! every field: `restore(save(t))` followed by any bytes and resizes gives the
//! same state as `t` given the same bytes and resizes.
//!
//! The parser is saved as its tail ([`ParserTail`](crate::parser::ParserTail), a canonical
//! form of the bytes since ground), never as internal state.
//!
//! # Canonical form
//!
//! A save is canonical: two terminals with the same content save equal
//! states even when their interning histories differ.
//!
//! - Style ids are renumbered per grid in order of first use (history, then
//!   active rows, top to bottom, left to right); styles no cell uses are
//!   left out. The pen is saved as a [`Style`] value, not an id.
//! - Hyperlink ids are renumbered in order of first reference (primary
//!   history and active rows, alternate active rows, live pen, DECSC slot 0,
//!   slot 1); unreferenced links are left out.
//! - The live cursor's [`SavedCursor::charsets`] and [`SavedCursor::origin`]
//!   are saved as defaults and ignored on restore ([`SavedState::charsets`]
//!   and the DECOM mode bit hold the live values).
//!
//! # Fields
//!
//! Every field of the executor state, and what happens to it:
//!
//! | State | Snapshot | Notes |
//! |---|---|---|
//! | size | `size` | with DECCOLM (mode 3) in `modes` |
//! | active screen | `active_screen` | |
//! | primary grid | `primary` | rows with cells, wrapped flag, line attribute, grapheme tails, link spans, OSC 133 marks; style table; row ids (`oldest_row_id`, `history_omitted`); geometry epoch |
//! | alternate grid | `alternate` | only if allocated; never has history |
//! | which of 47/1047/1049 entered the alternate screen | `modes` | |
//! | cursor position, pending wrap, pen (rendition, DECSCA, OSC 8 link) | `cursor` | |
//! | DECSC/SCOSC slots (one per screen; SCOSC shares DECSC's) | `saved_cursors` | position, pen, charsets, DECOM |
//! | G0-G3, GL, GR, single shift | `charsets` | |
//! | mode bits | `modes` | those that differ from power-on |
//! | XTSAVE slots | `saved_modes` | |
//! | margins, tab stops | `margins`, `tab_stops` | |
//! | DECSCUSR shape and blink, and whether the program chose them | `cursor_shape`, `cursor_blink`, `cursor_shape_chosen` | |
//! | titles, title stack | `title`, `icon_title`, `title_stack` | |
//! | OSC 4/5/10/11/12 overrides | `palette_overrides`, `*_override`, `special_color_overrides` | |
//! | Kitty keyboard stacks, modifyOtherKeys | `kitty_keyboard`, `modify_other_keys` | |
//! | hyperlink table | `hyperlinks` | |
//! | OSC 7 directory | `working_directory` | |
//! | S8C1T | `eight_bit_replies` | |
//! | ambiguous-width setting | `ambiguous_wide` | overrides the restoring `Config`, since widths must match the saving engine |
//! | mouse tracking and encoding winners | `mouse_tracking`, `mouse_encoding` | "last set wins" cannot be rebuilt from the mode bits |
//! | DECSCL level, protection model, DECSACE | `conformance_level`, `protection`, `attr_change_rect` | |
//! | last printed cluster and character | `last_print`, `last_char` | grapheme joining and REP |
//! | parser grammar and tail | `parser_mode`, `parser_tail`, `parser_discarding` | |
//!
//! Derived, rebuilt on restore: the pen's cached style id, the hot-path mode
//! cache, the hyperlink lookup map and free list, style-table indexes and
//! collection threshold, history byte accounting, damage (restore sets full
//! damage).
//!
//! Deliberately not saved:
//! - Queued replies and events, statistics, the DCS buffer (re-created by
//!   the parser tail) and a pending parser-mode request (never pending
//!   between `advance` calls). Anything the tail replay queues on restore is
//!   discarded.
//! - The last reported mouse position: per-client input memory.
//! - Outstanding OSC 52 clipboard read requests and the request-id counter:
//!   where a read is answered in daemon mode is left to Phase 5 (spec 8). A
//!   restored terminal has none pending, and an answer for an old id is
//!   ignored.
//! - Scrollback caps, and every other [`Config`](crate::Config) policy:
//!   those come from the restoring side.
//! - The hyperlink table's sweep back-off and its unreferenced entries: the
//!   only effect is that a restored terminal whose table is full may accept
//!   a link one intern earlier than the original would.
//!
//! # Validation: reject or clamp
//!
//! [`Terminal::restore_state`](crate::Terminal::restore_state) treats the
//! state as untrusted. It never panics, allocates only in proportion to the
//! input and the local limits, and returns a terminal that satisfies every
//! grid and executor invariant. The rule:
//!
//! - **Reject** structural corruption that no honest engine of the same
//!   [`CONFORMANCE_REV`](crate::CONFORMANCE_REV) produces: version or
//!   revision mismatch; size outside `1..=4096`; wrong row count or width;
//!   a broken row ([`RowError`]); style table without the default at index
//!   0, with a repeated style, or larger than its grid's cell count plus
//!   one ([`RestoreError::Limits`]); a style or link index out of range; a
//!   cursor, saved cursor, last-print position, margin or tab stop off the
//!   page; row ids that overflow; history on the alternate screen; an
//!   unknown, permanent or repeated mode; an enum-like integer out of range
//!   (charset invocations, single shift, conformance level, protection
//!   model, modifyOtherKeys, grapheme state); fields that contradict each
//!   other (alternate active without an alternate grid or without exactly
//!   one of 47/1047/1049, VT52 grammar disagreeing with DECANM, a mouse
//!   winner whose mode is not set, a cursor shape other than the block
//!   without `cursor_shape_chosen`); a parser tail longer than the largest
//!   local string cap plus 1 KiB.
//! - **Clamp** what legitimately differs between the saving and the
//!   restoring configuration or build: scrollback beyond the local row or
//!   byte cap (the oldest rows are dropped, row ids preserved); title-stack
//!   and Kitty-stack depth (the newest entries kept, Kitty flags masked to
//!   the five defined bits); titles (re-capped and cleaned like OSC 0/2);
//!   grapheme tails (cut to the local cluster cap); OSC 133 marks per row;
//!   hyperlinks (each re-checked against the local OSC 8 rules and the local
//!   table cap; a refused link is removed from every cell and cursor); the
//!   working directory (dropped if it breaks the OSC 7 rules); repeated
//!   palette entries (the last wins); 8-bit replies (only under
//!   `C1Policy::Execute`).
//!
//! Images (inline-images spec 7.5) are rejected when a size or count is
//! over the local [`ImageLimits`](crate::config::ImageLimits), a decoded or
//! raw length is wrong, a PNG's header names another size, a placement
//! names a missing image or lies off the page, ids repeat, or the
//! transmission in assembly is malformed. A version 6 image's
//! [`SavedImage::charge`] must be the decoded size plus the payload while
//! the payload is held, and otherwise between the decoded size and that
//! plus the local payload cap; the sum of charges must fit the local memory
//! budget.
//!
//! # Versions and revisions
//!
//! [`SAVED_STATE_VERSION`] is 6. An exact restore accepts version 6 from
//! this [`CONFORMANCE_REV`](crate::CONFORMANCE_REV) (9), version 5 from
//! revision 8 or 9 (charges are derived: the decoded size, plus the payload
//! while it is held), and version 4 from revisions 7 to 9 (no images). A
//! display-mode restore
//! ([`Terminal::restore_state_mode`](crate::Terminal::restore_state_mode))
//! accepts any revision. [`Terminal::save_state_version`](crate::Terminal::save_state_version)
//! writes 6, 5 and 4.
//!
//! # Remote sessions
//!
//! The snapshot `session-proto` sends (remote-sessions spec 6.5) carries,
//! besides this state, the saving engine's
//! [`EngineParams`](crate::EngineParams) as section 0x06
//! ([`Terminal::engine_params`](crate::Terminal::engine_params)); a mirror
//! builds its configuration with
//! [`Config::with_engine_params`](crate::Config::with_engine_params).
//! Images travel without their data as [`SavedImageData::Deferred`] and are
//! filled with [`Terminal::provide_image_pixels`](crate::Terminal::provide_image_pixels);
//! scrollback beyond the snapshot travels as [`SavedHistoryPage`]s.

use crate::grid::{Hyperlink, Rgb, Row, RowError, Screen, Size, Style};
use crate::input::{KittyKeyboardFlags, MouseEncoding, MouseTracking};
use crate::parser::ParserMode;
use crate::term::{Charset, CursorShape, Mode, WorkingDirectory};

/// Version of the [`SavedState`] layout. Bumped on any field change; the
/// daemon refuses to restore a different version. Version 6 (Phase 5,
/// remote-sessions spec 6.5) added [`SavedImage::charge`] and
/// [`SavedImageData::Deferred`].
pub const SAVED_STATE_VERSION: u32 = 6;

/// The previous layout, with images but without their charges and without
/// deferred image data, which still restores (remote-sessions spec 6.5).
pub const SAVED_STATE_VERSION_NO_CHARGES: u32 = 5;

/// The layout before that, without images, which still restores (ADR 0129).
pub const SAVED_STATE_VERSION_NO_IMAGES: u32 = 4;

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
    /// The program chose the cursor style (DECSCUSR 1 to 6 since power-on,
    /// RIS or DECSCUSR 0). `false` requires `cursor_shape` Block.
    pub cursor_shape_chosen: bool,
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
    /// OSC 5 overrides of the special colours (bold, underline, blink,
    /// reverse, italic).
    pub special_color_overrides: [Option<Rgb>; 5],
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
    /// Inline images (version 5, charges and deferred data version 6; ADR
    /// 0115 sections 0x20 to 0x22).
    pub images: SavedImages,
}

/// Inline images: the image table, both screens' placements and a
/// transmission in assembly (inline-images spec 7.5). Images are listed in
/// creation order; placements refer to them by index.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedImages {
    /// Section 0x20: stored images.
    pub images: Vec<SavedImage>,
    /// Section 0x21: placements of the primary and the alternate screen.
    pub placements: [Vec<SavedPlacement>; 2],
    /// Section 0x22: a chunked transmission in assembly.
    pub upload: Option<SavedUpload>,
    /// The "last used" clock and the placement sequence counter.
    pub tick: u64,
    /// See `tick`.
    pub seq: u64,
}

/// What a saved image holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SavedImageData {
    /// The transmitted bytes (after base64), not decoded yet.
    Encoded {
        /// 24, 32 or 100.
        format: u32,
        /// zlib-compressed (RGB and RGBA only).
        zlib: bool,
        /// The bytes.
        bytes: Vec<u8>,
    },
    /// Decoded premultiplied RGBA, `width * height * 4` bytes.
    Decoded(Vec<u8>),
    /// Decoding failed.
    Failed,
    /// Data that arrives later (remote-sessions spec 6.5, 6.7; version 6):
    /// the restorer supplies it with
    /// [`Terminal::provide_image_pixels`](crate::Terminal::provide_image_pixels).
    /// Until then the image is pending and its placements keep their
    /// footprint and draw nothing. A terminal saves such an image as it
    /// was restored.
    Deferred {
        /// Opaque tag chosen by the restorer (`session-proto` uses the
        /// blob's index in the snapshot's blob table).
        tag: u64,
        /// What the bytes will be.
        payload: DeferredPayload,
        /// Length in bytes of the data that will arrive.
        len: u64,
    },
}

/// What the bytes of a [`SavedImageData::Deferred`] image will be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeferredPayload {
    /// Decoded premultiplied RGBA, `width * height * 4` bytes.
    Rgba,
    /// The transmitted payload, decoded after arrival.
    Encoded {
        /// 24, 32 or 100.
        format: u32,
        /// zlib-compressed (RGB and RGBA only).
        zlib: bool,
    },
}

/// How [`Terminal::restore_state_mode`](crate::Terminal::restore_state_mode)
/// treats the saving engine's conformance revision (remote-sessions 6.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RestoreMode {
    /// Same revision required; the terminal then parses further bytes.
    #[default]
    Exact,
    /// Any revision; the terminal shows the state and never parses further
    /// bytes (screen mode).
    Display,
}

/// Rows of primary-screen history older than a given row, for paging into
/// a mirror ([`Terminal::save_history_page`](crate::Terminal::save_history_page),
/// [`Terminal::prepend_history`](crate::Terminal::prepend_history);
/// remote-sessions 6.6). Style and hyperlink numbering are the page's own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedHistoryPage {
    /// Geometry epoch the rows belong to.
    pub geometry_epoch: u64,
    /// Row id of `rows[0]`.
    pub first_row: u64,
    /// History rows older than `rows[0]` still on the saving side.
    pub older_remaining: u64,
    /// Styles referred to by the rows' cells; entry 0 is the default.
    pub styles: Vec<Style>,
    /// Hyperlinks referred to by the rows; id `n` is entry `n - 1`.
    pub hyperlinks: Vec<Hyperlink>,
    /// The rows, oldest first.
    pub rows: Vec<Row>,
}

/// One image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedImage {
    /// Protocol id (0: anonymous).
    pub id: u32,
    /// Protocol number (0: none).
    pub number: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Pixels or payload.
    pub data: SavedImageData,
    /// "Last used" tick.
    pub last_use: u64,
    /// Bytes the image counts against the memory budget, fixed when it was
    /// stored (remote-sessions 6.5; version 6): its decoded size plus the
    /// payload it was stored with, whatever decoding did since. 0 in a
    /// version 5 state.
    pub charge: u64,
}

/// One placement (fields as in [`crate::graphics::PlacementView`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedPlacement {
    /// Index into [`SavedImages::images`].
    pub image: u32,
    /// Placement id.
    pub id: u32,
    /// Anchor row relative to the top of the active area (negative:
    /// scrollback).
    pub row: i64,
    /// Anchor column.
    pub col: u16,
    /// Footprint columns.
    pub cols: u16,
    /// Footprint rows.
    pub rows: u16,
    /// Rows clipped at the top.
    pub clip_top: u16,
    /// Rows clipped at the bottom.
    pub clip_bottom: u16,
    /// Drawing rectangle relative to the anchor cell, at `cell`.
    pub dest: [u32; 4],
    /// Cell size when placed.
    pub cell: (u16, u16),
    /// Source rectangle.
    pub src: [u32; 4],
    /// Z-index.
    pub z: i32,
    /// Creation sequence number.
    pub seq: u64,
}

/// A transmission in assembly: its first chunk's control data and the
/// bytes so far.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedUpload {
    /// The control data of the first chunk, re-encoded canonically.
    pub control: Vec<u8>,
    /// Bytes decoded so far.
    pub bytes: Vec<u8>,
    /// Base64 characters carried to the next chunk (at most 3).
    pub carry: Vec<u8>,
    /// Padding seen.
    pub padded: bool,
    /// The transmission already failed with this response.
    pub error: Option<String>,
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
    /// and their mode bits, a non-block cursor shape the program did not
    /// choose).
    Value,
    /// The operation is not implemented by this build. No current entry
    /// point returns it; kept so callers written against the Phase 5
    /// skeleton still match exhaustively.
    Unsupported,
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
