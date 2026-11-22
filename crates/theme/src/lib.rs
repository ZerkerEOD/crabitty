//! Colour themes (`docs/specs/daily-driver.md` section 9; ADR 0126).
//!
//! - **Format** ([`parse`], [`parse_checked`], [`to_toml`]). A theme is a
//!   TOML file: `name`, `variant` (`dark` or `light`), optional `title`,
//!   `family`, `author` and `license`, and a `[colors]` table with the same
//!   keys as the config's `[colors]` (foreground, background, cursor, cursor_text,
//!   selection_*, palette, and the Phase 3 chrome and search colours).
//!   Unknown keys are ignored with a warning; colours are `#rrggbb`. Files
//!   are untrusted input: at most 64 KiB, at most 256 palette entries.
//! - **Resolution** happens in the config crate's loader at the TOML table
//!   level, so explicit `[colors]` keys in any config layer win over the
//!   theme and the startup snapshot holds the resolved colours (no theme
//!   parsing before the first frame on a cached start).
//! - **Bundled themes** are compiled in ([`bundled`]); user themes are
//!   `<config dir>/themes/<name>.toml` and take precedence by name.
//!   [`catalog`] lists both with a [`Preview`] for the palette and the
//!   settings screen.
//! - **The contrast rule** ([`contrast_misses`]) names the colours of a
//!   set that are hard to read on its background. It binds our own
//!   themes; a chooser uses it to say so about any theme.
//! - **Importers** ([`import`]) convert other terminals' scheme files into
//!   [`Theme`]s, from the formats' published documentation only
//!   (clean-room). They run on demand (palette action, the
//!   `+import-theme` command line), never at start-up.
//!
//! This crate reads no files except [`import::read_file`], which reads the
//! one file an import names, with the size cap. Phase 4 moves the
//! importers behind the bundled `themes` plugin (owner spec 5.7) by
//! wrapping this crate.

#![forbid(unsafe_code)]

mod catalog;
mod color;
mod contrast;
mod format;
pub mod import;

pub use catalog::{Listed, Origin, Preview, catalog};
pub use color::{XTERM_16, contrast_ratio};
pub use contrast::{ContrastMiss, PALETTE_CONTRAST, TEXT_CONTRAST, contrast_misses};
pub use format::{
    MAX_NAME_BYTES, MAX_PALETTE, Problem, ProblemSeverity, is_valid_name, parse_checked, slug,
    title_from_name,
};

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

impl Variant {
    /// The variant a background implies: light when its relative luminance
    /// is above 0.18 (mid-grey on the WCAG scale, about `#767676`), else
    /// dark. Importers use it for formats that do not say.
    pub fn of_background(bg: Rgb) -> Self {
        if bg.relative_luminance() > 0.18 {
            Self::Light
        } else {
            Self::Dark
        }
    }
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
    /// Title for menus ("Crab Crimson").
    pub title: String,
    /// Light or dark.
    pub variant: Variant,
    /// The family the theme belongs to ("Catppuccin"), if given. Themes of
    /// one family are listed together. Our own themes have none.
    pub family: Option<String>,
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

/// The default theme's name (ADR 0001: crimson on black). The config's
/// `DEFAULT_THEME` names the same theme.
pub const DEFAULT_THEME: &str = "crab-crimson";

/// A theme compiled into the binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bundled {
    /// Name.
    pub name: &'static str,
    /// The TOML source.
    pub source: &'static str,
}

impl Bundled {
    /// The parsed theme. Bundled sources are checked by this crate's tests,
    /// so this does not fail in a released build; a failure would yield
    /// `None` rather than a panic.
    pub fn theme(&self) -> Option<Theme> {
        parse(self.source).ok()
    }
}

/// How many of the bundled themes are our own. They come first in
/// [`bundled`]; the rest are well-known themes of other projects.
pub const OWN_THEMES: usize = 7;

const BUNDLED: [Bundled; 34] = [
    Bundled {
        name: "crab-crimson",
        source: include_str!("../themes/crab-crimson.toml"),
    },
    Bundled {
        name: "tidepool",
        source: include_str!("../themes/tidepool.toml"),
    },
    Bundled {
        name: "abyssal",
        source: include_str!("../themes/abyssal.toml"),
    },
    Bundled {
        name: "moon-snail",
        source: include_str!("../themes/moon-snail.toml"),
    },
    Bundled {
        name: "coral-reef",
        source: include_str!("../themes/coral-reef.toml"),
    },
    Bundled {
        name: "sand-dollar",
        source: include_str!("../themes/sand-dollar.toml"),
    },
    Bundled {
        name: "classic",
        source: include_str!("../themes/classic.toml"),
    },
    // Themes of other projects, in the order of the list: by family, dark
    // before light, then by title. `THIRD-PARTY-THEMES.md` at the top of
    // the repository names each one's source and licence.
    Bundled {
        name: "ayu-dark",
        source: include_str!("../themes/ayu-dark.toml"),
    },
    Bundled {
        name: "ayu-mirage",
        source: include_str!("../themes/ayu-mirage.toml"),
    },
    Bundled {
        name: "ayu-light",
        source: include_str!("../themes/ayu-light.toml"),
    },
    Bundled {
        name: "catppuccin-frappe",
        source: include_str!("../themes/catppuccin-frappe.toml"),
    },
    Bundled {
        name: "catppuccin-macchiato",
        source: include_str!("../themes/catppuccin-macchiato.toml"),
    },
    Bundled {
        name: "catppuccin-mocha",
        source: include_str!("../themes/catppuccin-mocha.toml"),
    },
    Bundled {
        name: "catppuccin-latte",
        source: include_str!("../themes/catppuccin-latte.toml"),
    },
    Bundled {
        name: "dracula",
        source: include_str!("../themes/dracula.toml"),
    },
    Bundled {
        name: "everforest-dark",
        source: include_str!("../themes/everforest-dark.toml"),
    },
    Bundled {
        name: "everforest-light",
        source: include_str!("../themes/everforest-light.toml"),
    },
    Bundled {
        name: "github-dark",
        source: include_str!("../themes/github-dark.toml"),
    },
    Bundled {
        name: "github-light",
        source: include_str!("../themes/github-light.toml"),
    },
    Bundled {
        name: "gruvbox-dark",
        source: include_str!("../themes/gruvbox-dark.toml"),
    },
    Bundled {
        name: "gruvbox-light",
        source: include_str!("../themes/gruvbox-light.toml"),
    },
    Bundled {
        name: "kanagawa-wave",
        source: include_str!("../themes/kanagawa-wave.toml"),
    },
    Bundled {
        name: "night-owl",
        source: include_str!("../themes/night-owl.toml"),
    },
    Bundled {
        name: "nord",
        source: include_str!("../themes/nord.toml"),
    },
    Bundled {
        name: "one-dark",
        source: include_str!("../themes/one-dark.toml"),
    },
    Bundled {
        name: "one-light",
        source: include_str!("../themes/one-light.toml"),
    },
    Bundled {
        name: "rose-pine",
        source: include_str!("../themes/rose-pine.toml"),
    },
    Bundled {
        name: "rose-pine-moon",
        source: include_str!("../themes/rose-pine-moon.toml"),
    },
    Bundled {
        name: "rose-pine-dawn",
        source: include_str!("../themes/rose-pine-dawn.toml"),
    },
    Bundled {
        name: "solarized-dark",
        source: include_str!("../themes/solarized-dark.toml"),
    },
    Bundled {
        name: "solarized-light",
        source: include_str!("../themes/solarized-light.toml"),
    },
    Bundled {
        name: "tokyo-night",
        source: include_str!("../themes/tokyo-night.toml"),
    },
    Bundled {
        name: "tokyo-night-storm",
        source: include_str!("../themes/tokyo-night-storm.toml"),
    },
    Bundled {
        name: "tokyo-night-day",
        source: include_str!("../themes/tokyo-night-day.toml"),
    },
];

/// The bundled themes, the default first: our own ([`OWN_THEMES`] of
/// them, sea-life names; the default, `crab-crimson`, is crimson on
/// black), then the themes of other projects by family, dark before
/// light, then by title.
pub fn bundled() -> &'static [Bundled] {
    &BUNDLED
}

/// The bundled theme called `name`.
pub fn find_bundled(name: &str) -> Option<&'static Bundled> {
    BUNDLED.iter().find(|b| b.name == name)
}

/// Parses our theme format. Warnings are dropped; use [`parse_checked`]
/// to see them and to get every problem with its line and column.
pub fn parse(text: &str) -> Result<Theme, ThemeError> {
    if text.len() > MAX_THEME_BYTES {
        return Err(ThemeError::TooLarge);
    }
    match parse_checked(text) {
        Ok((theme, _)) => Ok(theme),
        Err(problems) => Err(ThemeError::Invalid(
            problems
                .first()
                .map_or_else(|| "invalid theme".to_owned(), ToString::to_string),
        )),
    }
}

/// Writes `theme` in our format (importers' output; the settings screen's
/// "save as theme"). [`parse`] reads it back to an equal theme.
pub fn to_toml(theme: &Theme) -> String {
    format::write(theme, &[])
}

/// [`to_toml`] with `comments` written first as `#` lines (an importer's
/// source and the list of what could not be mapped).
pub fn to_toml_with_comments(theme: &Theme, comments: &[String]) -> String {
    format::write(theme, comments)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_theme_is_bundled() {
        let b = bundled();
        assert!(b.iter().any(|t| t.name == "crab-crimson"));
        assert_eq!(b[0].name, DEFAULT_THEME);
        for (i, t) in b.iter().enumerate() {
            assert_eq!(
                b.iter().position(|o| o.name == t.name),
                Some(i),
                "{} is bundled once",
                t.name
            );
            assert!(t.source.len() <= MAX_THEME_BYTES);
            let v: toml::Table = toml::from_str(t.source).expect("valid TOML");
            assert_eq!(v["name"].as_str(), Some(t.name));
        }
    }

    #[test]
    fn variant_of_background() {
        assert_eq!(Variant::of_background(Rgb(0, 0, 0)), Variant::Dark);
        assert_eq!(
            Variant::of_background(Rgb(0xfd, 0xf6, 0xe3)),
            Variant::Light
        );
        assert_eq!(Variant::of_background(Rgb(0x28, 0x2a, 0x36)), Variant::Dark);
    }
}
