//! Colour themes (`docs/specs/daily-driver.md` section 9; ADR 0126).
//!
//! - **Format.** A theme is a TOML file: `name`, `variant` (`dark` or
//!   `light`), optional `author` and `license`, and a `[colors]` table with
//!   the same keys as the config's `[colors]` (foreground, background,
//!   cursor, cursor_text, selection_*, palette, and the Phase 3 chrome and
//!   search colours). Unknown keys are ignored with a warning; colours are
//!   `#rrggbb`. Files are untrusted input: at most 64 KiB, at most 256
//!   palette entries.
//! - **Resolution** happens in the config crate's loader at the TOML table
//!   level, so explicit `[colors]` keys in any config layer win over the
//!   theme and the startup snapshot holds the resolved colours (no theme
//!   parsing before the first frame on a cached start).
//! - **Bundled themes** are compiled in ([`bundled`]); user themes are
//!   `<config dir>/themes/<name>.toml` and take precedence by name.
//! - **Importers** ([`import`]) convert other terminals' scheme files into
//!   [`Theme`]s, from the formats' published documentation only
//!   (clean-room). They run on demand (palette action, the
//!   `+import-theme` command line), never at start-up.
//!
//! This crate does no file system access; callers pass bytes.
//!
//! **Skeleton status.** Types fixed; [`parse`] and the importers return
//! [`ThemeError::NotImplemented`] until work package WP-T. Phase 4 moves
//! the importers behind the bundled `themes` plugin (owner spec 5.7) by
//! wrapping this crate.

#![forbid(unsafe_code)]

pub mod import;

/// An sRGB colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// Light or dark (used to pick a theme when `theme = { dark, light }`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Variant {
    /// Dark background.
    #[default]
    Dark,
    /// Light background.
    Light,
}

/// The colours a theme sets; `None` leaves the config default (or, for the
/// chrome colours, a value derived from foreground and background).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThemeColors {
    /// Default foreground.
    pub foreground: Option<Rgb>,
    /// Default background.
    pub background: Option<Rgb>,
    /// Cursor.
    pub cursor: Option<Rgb>,
    /// Text under the cursor.
    pub cursor_text: Option<Rgb>,
    /// Selection background.
    pub selection_background: Option<Rgb>,
    /// Selection text.
    pub selection_foreground: Option<Rgb>,
    /// Palette entries 0 upwards (16 for most themes, at most 256).
    pub palette: Vec<Rgb>,
    /// Accent (active tab, focus, palette selection).
    pub accent: Option<Rgb>,
    /// Split dividers.
    pub divider: Option<Rgb>,
    /// Tab strip background.
    pub tab_bar_background: Option<Rgb>,
    /// Active tab background.
    pub tab_active_background: Option<Rgb>,
    /// Active tab text.
    pub tab_active_foreground: Option<Rgb>,
    /// Inactive tab text.
    pub tab_inactive_foreground: Option<Rgb>,
    /// Search match background.
    pub search_match_background: Option<Rgb>,
    /// Search match text.
    pub search_match_foreground: Option<Rgb>,
    /// Current search match background.
    pub search_current_background: Option<Rgb>,
    /// Current search match text.
    pub search_current_foreground: Option<Rgb>,
}

/// A theme.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Theme {
    /// Name as written in `theme = "..."`: lower-case words joined by `-`.
    pub name: String,
    /// Title for menus ("Hermit Crimson").
    pub title: String,
    /// Light or dark.
    pub variant: Variant,
    /// Author, if given.
    pub author: Option<String>,
    /// Licence, if given (SPDX expression).
    pub license: Option<String>,
    /// Colours.
    pub colors: ThemeColors,
}

/// Why a theme file was not accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThemeError {
    /// Larger than [`MAX_THEME_BYTES`].
    TooLarge,
    /// Not valid for the format (message with line and column where known).
    Invalid(String),
    /// Skeleton: not implemented yet.
    NotImplemented,
}

impl std::fmt::Display for ThemeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => write!(f, "theme file larger than {MAX_THEME_BYTES} bytes"),
            Self::Invalid(m) => f.write_str(m),
            Self::NotImplemented => f.write_str("not implemented yet"),
        }
    }
}

impl std::error::Error for ThemeError {}

/// Largest theme or scheme file read.
pub const MAX_THEME_BYTES: usize = 64 * 1024;

/// A theme compiled into the binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bundled {
    /// Name.
    pub name: &'static str,
    /// The TOML source.
    pub source: &'static str,
}

/// The bundled themes (hermit-crab names; the default, `hermit-crimson`,
/// is crimson on black, ADR 0001). Work package WP-T adds the rest of the
/// set listed in spec section 9.3.
pub fn bundled() -> &'static [Bundled] {
    &[Bundled {
        name: "hermit-crimson",
        source: include_str!("../themes/hermit-crimson.toml"),
    }]
}

/// Parses our theme format.
///
/// Skeleton: [`ThemeError::NotImplemented`].
pub fn parse(text: &str) -> Result<Theme, ThemeError> {
    if text.len() > MAX_THEME_BYTES {
        return Err(ThemeError::TooLarge);
    }
    Err(ThemeError::NotImplemented)
}

/// Writes `theme` in our format (importers' output; the settings screen's
/// "save as theme").
///
/// Skeleton: empty.
pub fn to_toml(theme: &Theme) -> String {
    let _ = theme;
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_theme_is_bundled() {
        let b = bundled();
        assert!(b.iter().any(|t| t.name == "hermit-crimson"));
        for t in b {
            assert!(t.source.len() <= MAX_THEME_BYTES);
            let v: toml::Table = toml::from_str(t.source).expect("valid TOML");
            assert_eq!(v["name"].as_str(), Some(t.name));
        }
    }
}
