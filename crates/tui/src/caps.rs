//! The outer terminal's capabilities (spec 9.2; WP-TUIR). WP-0 skeleton:
//! the conservative baseline only.

/// Colour depth the outer terminal takes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColorDepth {
    /// The 16 ANSI colours.
    #[default]
    Ansi16,
    /// The 256-colour palette.
    Indexed256,
    /// Direct RGB.
    TrueColor,
}

/// What the outer terminal can do; every field degrades as spec 9.2's
/// table says, and `[client.caps]` can force any of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct OuterCaps {
    /// Colours.
    pub color: ColorDepth,
    /// `CSI 4:n m` and underline colour.
    pub styled_underline: bool,
    /// Synchronised output (mode 2026).
    pub sync_output: bool,
    /// The Kitty keyboard protocol answered.
    pub kitty_keyboard: bool,
    /// SGR mouse (1006).
    pub sgr_mouse: bool,
    /// Bracketed paste (2004).
    pub bracketed_paste: bool,
    /// Focus events (1004).
    pub focus_events: bool,
    /// OSC 8 hyperlinks.
    pub hyperlinks: bool,
    /// OSC 52 writes.
    pub osc52: bool,
    /// Kitty graphics answered `OK`.
    pub kitty_graphics: bool,
    /// Cell size in pixels from `CSI 16 t`, `(0, 0)` unknown.
    pub cell_px: (u16, u16),
    /// The XTVERSION reply, sanitised.
    pub version: Option<String>,
}
