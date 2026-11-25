//! The outer terminal's capabilities (spec 9.2; WP-TUIR): the model, the
//! environment and XTVERSION rules that feed it, and `[client.caps]`
//! overrides.
//!
//! [`OuterCaps::default`] is the conservative baseline: 16 colours and
//! nothing optional, which every terminal handles.

/// Colour depth the outer terminal takes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ColorDepth {
    /// The 16 ANSI colours.
    #[default]
    Ansi16,
    /// The 256-colour palette.
    Indexed256,
    /// Direct RGB.
    TrueColor,
}

/// How the outer terminal shows desktop notifications (spec 9.2's
/// "Notifications" row).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NotifyProtocol {
    /// None known: the status line shows the message instead.
    #[default]
    None,
    /// kitty's `OSC 99`.
    Osc99,
    /// VTE and urxvt's `OSC 777 ; notify`.
    Osc777,
    /// iTerm2's `OSC 9`.
    Osc9,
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
    /// Grapheme-cluster mode (2027) is recognised: the client sets it so the
    /// outer terminal's cluster widths match the engine's.
    pub grapheme_clusters: bool,
    /// Desktop notifications.
    pub notify: NotifyProtocol,
}

/// Most bytes of a sanitised XTVERSION string.
pub const MAX_VERSION_BYTES: usize = 64;

/// Keeps printable ASCII only (no controls, no escapes) and caps the
/// length: an XTVERSION reply is shown and matched, never echoed raw.
#[must_use]
pub fn sanitize_version(raw: &[u8]) -> Option<String> {
    let s: String = raw
        .iter()
        .filter(|b| (0x20..0x7f).contains(*b))
        .take(MAX_VERSION_BYTES)
        .map(|&b| char::from(b))
        .collect();
    let s = s.trim().to_owned();
    (!s.is_empty()).then_some(s)
}

/// Terminals on the XTVERSION allow-list of spec 9.2 (underline styles and
/// colour, hyperlinks), matched case-insensitively at the start of the
/// reply.
const ALLOW_LIST: &[&str] = &["kitty", "foot", "wezterm", "ghostty", "iterm2"];

/// The terminal named by an XTVERSION reply is on spec 9.2's allow-list
/// (kitty, foot, WezTerm, ghostty, iTerm2, and the product itself).
#[must_use]
pub fn on_allow_list(version: &str) -> bool {
    let v = version.to_ascii_lowercase();
    let product = crabitty_brand::PRODUCT_NAME.to_ascii_lowercase();
    v.starts_with(&product) || ALLOW_LIST.iter().any(|t| v.starts_with(t))
}

/// The XTVERSION reply is the one this product's own engine gives: its
/// program name, then the version in parentheses. This only decides
/// whether the running instance is asked at all; any program in the
/// terminal can give this reply, so nothing is trusted because of it.
#[must_use]
pub fn names_this_product(version: &str) -> bool {
    version
        .strip_prefix(crabitty_brand::BINARY_NAME)
        .is_some_and(|rest| rest.starts_with('('))
}

/// The notification protocol a terminal is known for, from its XTVERSION
/// reply (Unverified beyond kitty's own documentation of `OSC 99`; see the
/// package report).
#[must_use]
pub fn notify_for_version(version: &str) -> NotifyProtocol {
    let v = version.to_ascii_lowercase();
    if v.starts_with("kitty") || v.starts_with(&crabitty_brand::PRODUCT_NAME.to_ascii_lowercase()) {
        NotifyProtocol::Osc99
    } else if v.starts_with("foot") {
        NotifyProtocol::Osc777
    } else if v.starts_with("iterm2") || v.starts_with("wezterm") || v.starts_with("ghostty") {
        NotifyProtocol::Osc9
    } else {
        NotifyProtocol::None
    }
}

/// Colour depth from the environment (spec 9.2's "Colours" row, without the
/// `XTGETTCAP RGB` answer, which the probe adds).
#[must_use]
pub fn env_color(colorterm: Option<&str>, term: Option<&str>) -> ColorDepth {
    let ct = colorterm.unwrap_or("").trim().to_ascii_lowercase();
    if ct == "truecolor" || ct == "24bit" {
        ColorDepth::TrueColor
    } else if term.is_some_and(|t| t.contains("256color")) {
        ColorDepth::Indexed256
    } else {
        ColorDepth::Ansi16
    }
}

/// `[client.caps]`: each capability `auto` (`None`) or forced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct CapsOverrides {
    /// `truecolor`: `true` forces direct RGB; `false` caps colours at 256.
    pub truecolor: Option<bool>,
    /// `styled_underline`.
    pub styled_underline: Option<bool>,
    /// `sync_output`.
    pub sync_output: Option<bool>,
    /// `kitty_keyboard`.
    pub kitty_keyboard: Option<bool>,
    /// `sgr_mouse`.
    pub sgr_mouse: Option<bool>,
    /// `bracketed_paste`.
    pub bracketed_paste: Option<bool>,
    /// `focus_events`.
    pub focus_events: Option<bool>,
    /// `hyperlinks`.
    pub hyperlinks: Option<bool>,
    /// `osc52` (spec default `true`: there is no reliable probe).
    pub osc52: Option<bool>,
    /// `kitty_graphics`.
    pub kitty_graphics: Option<bool>,
}

/// A `[client.caps]` key this version does not know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownCap(pub String);

impl std::fmt::Display for UnknownCap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown capability {:?}", self.0)
    }
}

impl std::error::Error for UnknownCap {}

impl CapsOverrides {
    /// The capability names `[client.caps]` takes.
    pub const NAMES: &'static [&'static str] = &[
        "truecolor",
        "styled_underline",
        "sync_output",
        "kitty_keyboard",
        "sgr_mouse",
        "bracketed_paste",
        "focus_events",
        "hyperlinks",
        "osc52",
        "kitty_graphics",
    ];

    /// Sets one capability by its config name; `None` is `"auto"`.
    ///
    /// # Errors
    /// `name` is not one of [`Self::NAMES`].
    pub fn set(&mut self, name: &str, value: Option<bool>) -> Result<(), UnknownCap> {
        let slot = match name {
            "truecolor" => &mut self.truecolor,
            "styled_underline" => &mut self.styled_underline,
            "sync_output" => &mut self.sync_output,
            "kitty_keyboard" => &mut self.kitty_keyboard,
            "sgr_mouse" => &mut self.sgr_mouse,
            "bracketed_paste" => &mut self.bracketed_paste,
            "focus_events" => &mut self.focus_events,
            "hyperlinks" => &mut self.hyperlinks,
            "osc52" => &mut self.osc52,
            "kitty_graphics" => &mut self.kitty_graphics,
            _ => return Err(UnknownCap(name.to_owned())),
        };
        *slot = value;
        Ok(())
    }

    /// Applies the forced values to detected capabilities.
    pub fn apply(&self, caps: &mut OuterCaps) {
        match self.truecolor {
            Some(true) => caps.color = ColorDepth::TrueColor,
            Some(false) => caps.color = caps.color.min(ColorDepth::Indexed256),
            None => {}
        }
        let pairs: [(&Option<bool>, &mut bool); 9] = [
            (&self.styled_underline, &mut caps.styled_underline),
            (&self.sync_output, &mut caps.sync_output),
            (&self.kitty_keyboard, &mut caps.kitty_keyboard),
            (&self.sgr_mouse, &mut caps.sgr_mouse),
            (&self.bracketed_paste, &mut caps.bracketed_paste),
            (&self.focus_events, &mut caps.focus_events),
            (&self.hyperlinks, &mut caps.hyperlinks),
            (&self.osc52, &mut caps.osc52),
            (&self.kitty_graphics, &mut caps.kitty_graphics),
        ];
        for (forced, slot) in pairs {
            if let Some(v) = forced {
                *slot = *v;
            }
        }
    }
}
