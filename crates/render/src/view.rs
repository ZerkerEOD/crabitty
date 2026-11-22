//! Per-frame inputs that are not terminal state: scroll position,
//! selection, IME pre-edit, focus, cursor blink and the config banner.
//! The core crate owns these models and hands the renderer a view of them.

use crabitty_vt_core::grid::Rgb;

/// A highlighted range on one viewport row, `start..end` in columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Span {
    /// Viewport row (0 = top of the window).
    pub row: u16,
    /// First column.
    pub start: u16,
    /// One past the last column.
    pub end: u16,
}

/// IME pre-edit text drawn over the grid at the cursor (spec section 8.3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preedit {
    /// The composition string.
    pub text: String,
    /// Caret position as a byte offset into `text`, if the IME gave one.
    pub caret: Option<usize>,
    /// Byte ranges the IME marks as the selected (converting) segment;
    /// drawn with a thick underline, the rest with a thin one.
    pub highlight: Option<(usize, usize)>,
}

/// Colours and switches from the `[colors]`, `[cursor]` and `[window]`
/// config sections that the renderer applies (live apply scope).
#[derive(Clone, Debug, PartialEq)]
pub struct RenderOptions {
    /// Padding around the grid, in logical pixels.
    pub padding: u16,
    /// Draw SGR 1 text in palette colours 0-7 with colours 8-15.
    pub bold_is_bright: bool,
    /// `colors.minimum_contrast`: text whose contrast ratio against its
    /// cell's background is below this is drawn lighter or darker until it
    /// reaches it ([`ensure_contrast`](crate::ensure_contrast)). 1 draws
    /// every colour as the program asked, which is the default here; the
    /// config's own default is higher.
    pub minimum_contrast: f32,
    /// Selection background.
    pub selection_bg: Rgb,
    /// Selection foreground; `None` keeps each cell's foreground.
    pub selection_fg: Option<Rgb>,
    /// Text colour under a focused block cursor (`colors.cursor_text`);
    /// `None` uses the cell's background.
    pub cursor_text: Option<Rgb>,
    /// Window opacity applied to the default background, 0..=1. Phase 2
    /// always passes 1; Phase 3 transparency sets it.
    pub opacity: f32,
    /// `cursor.shape`: the shape drawn while the program has not chosen
    /// one with DECSCUSR 1-6 (`CursorView::shape_chosen`; renderer spec
    /// section 7.2). A shape the program chose wins.
    pub cursor_shape: crabitty_vt_core::term::CursorShape,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            padding: 2,
            bold_is_bright: false,
            minimum_contrast: 1.0,
            selection_bg: Rgb::new(0x44, 0x44, 0x66),
            selection_fg: None,
            cursor_text: None,
            opacity: 1.0,
            cursor_shape: crabitty_vt_core::term::CursorShape::Block,
        }
    }
}

/// The non-terminal inputs for one capture.
#[derive(Clone, Copy, Debug)]
pub struct ViewInput<'a> {
    /// Rows scrolled back into history; 0 shows the active area.
    pub scroll_back: u32,
    /// Selected ranges in viewport coordinates, sorted by row.
    pub selection: &'a [Span],
    /// Pre-edit text, if an IME composition is active. The cursor is not
    /// drawn while it is.
    pub preedit: Option<&'a Preedit>,
    /// A one-line message drawn over the top row (config errors, spec
    /// section 11.4), or `None`.
    pub banner: Option<&'a str>,
    /// Window focus: an unfocused window draws a hollow block cursor.
    pub focused: bool,
    /// Cursor blink phase (`true` = visible). The core flips it on its own
    /// timer only when blinking is enabled and the cursor asks for it.
    pub cursor_blink_on: bool,
    /// Search matches and hovered links in viewport coordinates, sorted by
    /// row (Phase 3, `docs/specs/daily-driver.md` sections 5.4 and 14.2).
    /// Drawn like the selection, with the colours of their kind; the
    /// selection wins where both cover a cell, the current match wins over
    /// a match, and a hovered link adds a single underline (colours
    /// unchanged) where the cell has none. Phase 2 callers pass `&[]`.
    pub highlights: &'a [Highlight],
}

/// What a [`Highlight`] marks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HighlightKind {
    /// A search match (`colors.search_match_*`).
    SearchMatch,
    /// The current search match (`colors.search_current_*`).
    SearchCurrent,
    /// A hyperlink under the pointer with the link modifier held:
    /// underlined, colours unchanged.
    LinkHover,
}

/// A highlighted range on one viewport row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Highlight {
    /// The cells.
    pub span: Span,
    /// How it is drawn.
    pub kind: HighlightKind,
}

/// Colours of search highlights (`colors.search_match_*` and
/// `colors.search_current_*`, live apply scope), set with
/// [`Renderer::set_highlight_colors`](crate::Renderer::set_highlight_colors).
/// A `None` foreground keeps each cell's text colour. The default is the
/// default theme's (`crab-crimson`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HighlightColors {
    /// Background of a search match.
    pub search_match_bg: Rgb,
    /// Text of a search match.
    pub search_match_fg: Option<Rgb>,
    /// Background of the current search match.
    pub search_current_bg: Rgb,
    /// Text of the current search match.
    pub search_current_fg: Option<Rgb>,
}

impl Default for HighlightColors {
    fn default() -> Self {
        Self {
            search_match_bg: Rgb::new(0x7a, 0x00, 0x12),
            search_match_fg: Some(Rgb::new(0xed, 0xed, 0xed)),
            search_current_bg: Rgb::new(0xe5, 0x24, 0x3b),
            search_current_fg: Some(Rgb::new(0x00, 0x00, 0x00)),
        }
    }
}
