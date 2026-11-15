//! The VT engine.
//!
//! **Phase 0 status: provisional interface only (v0).** This crate holds no
//! parser and no terminal behaviour yet. It defines the [`Engine`] trait and
//! the plain data types through which the conformance rig drives an engine, plus
//! a [`NullEngine`] that accepts bytes and always reports a blank grid. The
//! harness runs against `NullEngine` and must fail; that is the Phase 0 exit
//! evidence (spec section 9, item 18).
//!
//! Phase 1 implements the real engine behind this trait and is expected to
//! refine it. Nothing here is a stable API: treat every item as v0 until the
//! Phase 1 exit review freezes it.
//!
//! Deliberately not in v0 (see due-diligence report 18 for the full proposal):
//! event draining (bell, title, OSC 52, OSC 7, OSC 133), scrollback readback,
//! hyperlinks, and key, mouse and paste encoding. They are added when Phase 1
//! has an implementation to test them against.

#![forbid(unsafe_code)]

mod null;

pub use null::NullEngine;

/// Grid size in character cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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

/// Which screen buffer is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Screen {
    /// The normal screen, which feeds scrollback.
    Primary,
    /// The alternate screen (xterm private modes 47, 1047, 1049).
    Alternate,
}

/// Cursor state as read back from the engine.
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

/// A terminal mode, identified the way the set/reset sequences name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    /// An ANSI mode, set and reset with `CSI Pm h` / `CSI Pm l` (ECMA-48 SM/RM).
    Ansi(u16),
    /// A DEC private mode, set and reset with `CSI ? Pm h` / `CSI ? Pm l`.
    Dec(u16),
}

/// A colour as stored in a cell, before any palette lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Color {
    /// The default foreground or background (SGR 39 / 49).
    Default,
    /// An indexed colour: 0–15 from SGR 30–37, 40–47, 90–97, 100–107, and
    /// 0–255 from `38;5;n` / `48;5;n`.
    Palette(u8),
    /// A direct colour from `38;2;r;g;b` / `48;2;r;g;b`.
    Rgb(u8, u8, u8),
}

/// Underline style (SGR 4, and the `4:n` sub-parameter form).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Underline {
    /// No underline.
    #[default]
    None,
    /// SGR 4 or `4:1`.
    Single,
    /// SGR 21 or `4:2`.
    Double,
    /// `4:3`.
    Curly,
    /// `4:4`.
    Dotted,
    /// `4:5`.
    Dashed,
}

/// Boolean character attributes set by SGR.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[allow(clippy::struct_excessive_bools)]
pub struct Attributes {
    /// SGR 1.
    pub bold: bool,
    /// SGR 2.
    pub faint: bool,
    /// SGR 3.
    pub italic: bool,
    /// SGR 5 or 6.
    pub blink: bool,
    /// SGR 7.
    pub inverse: bool,
    /// SGR 8.
    pub invisible: bool,
    /// SGR 9.
    pub strikethrough: bool,
    /// SGR 53.
    pub overline: bool,
}

/// The rendition of one cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Style {
    /// Foreground colour.
    pub fg: Color,
    /// Background colour. For an erased cell this is the background that was
    /// current when it was erased.
    pub bg: Color,
    /// Underline colour (SGR 58); `Default` means "same as foreground".
    pub underline_color: Color,
    /// Boolean attributes.
    pub attributes: Attributes,
    /// Underline style.
    pub underline: Underline,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            fg: Color::Default,
            bg: Color::Default,
            underline_color: Color::Default,
            attributes: Attributes::default(),
            underline: Underline::None,
        }
    }
}

/// How much horizontal space a cell's content occupies.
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

/// The state of one cell in the active area.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct CellState {
    /// The grapheme cluster in the cell, or an empty string for a cell that
    /// holds no character (never written, or erased). Consumers that compare
    /// engines should treat an empty string and a single space as equal only
    /// if they choose to; the engine reports what it stores.
    pub text: String,
    /// Width class of the cell.
    pub width: CellWidth,
    /// Rendition.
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
/// **Provisional (v0).** Phase 1 will refine this trait together with the real
/// engine; expect additions (events, scrollback, input encoding) and possibly
/// renames. The trait is kept object-safe so a test runner can hold
/// `Box<dyn Engine>` for the product engine, the oracle and [`NullEngine`]
/// alike. Construction is not part of the trait; each implementation has its
/// own constructor, and the conformance rig wraps them in factories.
///
/// Readback methods take `&self`. Implementations that need mutation to answer
/// (for example a WebAssembly oracle, whose calls need a mutable store) use
/// interior mutability.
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
    /// control or string sequence). Snapshots are only meaningful there.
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
}
