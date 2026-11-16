//! Importers for other terminals' colour schemes
//! (`docs/specs/daily-driver.md` section 9.4).
//!
//! Clean-room, from each format's published description (sources in the
//! spec). Every importer maps the format's sixteen ANSI colours, default
//! foreground and background, cursor and selection colours onto
//! [`ThemeColors`](crate::ThemeColors); anything else is ignored. Input is
//! untrusted: at most [`MAX_THEME_BYTES`](crate::MAX_THEME_BYTES), no
//! entity expansion, no recursion beyond the format's nesting.
//!
//! **Skeleton status.** [`detect`] works on file names; [`import`] returns
//! [`ThemeError::NotImplemented`] until work package WP-T.

use crate::{Theme, ThemeError};

/// A foreign scheme format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    /// iTerm2 `.itermcolors` (XML property list).
    Iterm2,
    /// Base16 scheme (YAML, `base00`..`base0F`).
    Base16,
    /// Base24 scheme (YAML, `base00`..`base17`).
    Base24,
    /// Ghostty theme file (`key = value` lines, `palette = N=#rrggbb`).
    Ghostty,
    /// Windows Terminal `schemes` entries (JSON; one file may hold many).
    WindowsTerminal,
    /// Kitty theme or `.conf` (`key value` lines, `color0`..`color255`).
    Kitty,
    /// Alacritty TOML (`[colors.primary]`, `[colors.normal]`,
    /// `[colors.bright]`, ...). The retired YAML form is not supported.
    Alacritty,
}

/// Guesses the format from a file name (extension and well-known names).
/// Content sniffing, where the name is ambiguous, is WP-T's.
pub fn detect(file_name: &str) -> Option<Format> {
    let lower = file_name.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, e)| e);
    match ext {
        Some("itermcolors") => Some(Format::Iterm2),
        Some("yaml" | "yml") => Some(Format::Base16),
        Some("json") => Some(Format::WindowsTerminal),
        Some("conf") => Some(Format::Kitty),
        Some("toml") => Some(Format::Alacritty),
        _ => None,
    }
}

/// Converts `bytes` in `format` into themes (several for a Windows Terminal
/// settings file). `fallback_name` names a theme whose file has no name.
///
/// Skeleton: [`ThemeError::NotImplemented`].
pub fn import(bytes: &[u8], format: Format, fallback_name: &str) -> Result<Vec<Theme>, ThemeError> {
    if bytes.len() > crate::MAX_THEME_BYTES {
        return Err(ThemeError::TooLarge);
    }
    let _ = (format, fallback_name);
    Err(ThemeError::NotImplemented)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_from_names() {
        assert_eq!(detect("Dracula.itermcolors"), Some(Format::Iterm2));
        assert_eq!(detect("tokyo-night.yaml"), Some(Format::Base16));
        assert_eq!(detect("settings.json"), Some(Format::WindowsTerminal));
        assert_eq!(detect("theme.conf"), Some(Format::Kitty));
        assert_eq!(detect("README"), None);
    }
}
