//! Importers for other terminals' colour schemes
//! (`docs/specs/daily-driver.md` section 9.4).
//!
//! Clean-room, from each format's published description (the source is
//! cited in each submodule). Every importer maps the format's sixteen ANSI
//! colours, default foreground and background, cursor and selection
//! colours onto [`ThemeColors`](crate::ThemeColors) and lists everything
//! else it saw in [`Imported::unmapped`]. Input is untrusted: at most
//! [`MAX_THEME_BYTES`](crate::MAX_THEME_BYTES), no entity expansion, no
//! include or import directive followed, no recursion beyond the format's
//! nesting (with a fixed depth limit), nothing executed, no file access
//! (except [`read_file`], which reads the one path it is given).
//!
//! What callers do (the palette's `import_theme` action and the
//! `+import-theme FILE [--name NAME] [--force]` command line):
//! [`read_file`], then [`detect`] on the file name or else [`sniff`] on
//! the bytes, then [`import_report`], then write [`Imported::to_toml`] to
//! the user theme directory (the config crate's `Sources::write_theme`).

use std::path::Path;

use crate::{MAX_THEME_BYTES, Rgb, Theme, ThemeColors, ThemeError, Variant, slug, title_from_name};

mod alacritty;
mod base16;
mod ghostty;
mod iterm2;
mod kitty;
mod plist;
mod windows_terminal;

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

impl Format {
    /// A short human name ("iTerm2", "Base16", ...).
    pub fn label(self) -> &'static str {
        match self {
            Self::Iterm2 => "iTerm2",
            Self::Base16 => "Base16",
            Self::Base24 => "Base24",
            Self::Ghostty => "Ghostty",
            Self::WindowsTerminal => "Windows Terminal",
            Self::Kitty => "kitty",
            Self::Alacritty => "Alacritty",
        }
    }
}

/// Guesses the format from a file name (extension and well-known names).
/// Base16 and Base24 share `.yaml`; the Base16 importer reads both.
/// Ghostty theme files have no extension: use [`sniff`].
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

/// Guesses the format from the content, for files whose name says
/// nothing (Ghostty theme files have no extension). Reads lines until one
/// decides.
pub fn sniff(bytes: &[u8]) -> Option<Format> {
    let bytes = &bytes[..bytes.len().min(MAX_THEME_BYTES)];
    let text = std::str::from_utf8(bytes)
        .ok()?
        .trim_start_matches('\u{feff}');
    let mut yaml = false;
    let mut base24 = false;
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if l.starts_with("<?xml") || l.starts_with("<!DOCTYPE") || l.starts_with("<plist") {
            return Some(Format::Iterm2);
        }
        if l.starts_with('{') || l.starts_with("//") || l.starts_with("/*") {
            return Some(Format::WindowsTerminal);
        }
        if let Some(rest) = l.strip_prefix('[') {
            // `[colors.primary]`, `[[colors.indexed_colors]]` and `[font]`
            // are TOML tables; `[`, `[{` and `["` start a JSON array.
            let rest = rest.trim_start_matches('[');
            return if rest.starts_with(|c: char| c.is_ascii_alphabetic()) {
                Some(Format::Alacritty)
            } else {
                Some(Format::WindowsTerminal)
            };
        }
        let key_end = l
            .find(|c: char| c == ':' || c == '=' || c.is_whitespace())
            .unwrap_or(l.len());
        let key = l[..key_end].trim_matches(['"', '\'']);
        let sep = l[key_end..].trim_start().chars().next();
        if sep == Some(':') {
            if let Some(slot) = key.strip_prefix("base")
                && slot.len() == 2
                && slot.bytes().all(|b| b.is_ascii_hexdigit())
            {
                yaml = true;
                base24 |= slot.starts_with('1');
                continue;
            }
            if key == "system" {
                base24 |= l.contains("base24");
            }
            if matches!(
                key,
                "system"
                    | "name"
                    | "scheme"
                    | "author"
                    | "variant"
                    | "palette"
                    | "slug"
                    | "description"
            ) {
                yaml = true;
                continue;
            }
        }
        if yaml {
            continue;
        }
        if sep == Some('=') {
            return if key.starts_with("colors.") {
                Some(Format::Alacritty)
            } else {
                Some(Format::Ghostty)
            };
        }
        if key.starts_with("color")
            || matches!(
                key,
                "foreground"
                    | "background"
                    | "cursor"
                    | "cursor_text_color"
                    | "selection_foreground"
                    | "selection_background"
                    | "include"
            )
        {
            return Some(Format::Kitty);
        }
    }
    match (yaml, base24) {
        (true, true) => Some(Format::Base24),
        (true, false) => Some(Format::Base16),
        _ => None,
    }
}

/// An imported theme and what the importer could not map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Imported {
    /// The theme (name from the scheme, else from the fallback name).
    pub theme: Theme,
    /// One line per setting that was not mapped, for the user ("`Bold
    /// Color` is not a theme colour"). At most 100 lines plus a count.
    pub unmapped: Vec<String>,
    /// The source format.
    pub format: Format,
}

impl Imported {
    /// The theme file to write: our format with a comment header naming
    /// the source format and listing what was not mapped.
    pub fn to_toml(&self) -> String {
        let mut comments = vec![format!(
            "Imported from the {} colour scheme format.",
            self.format.label()
        )];
        if !self.unmapped.is_empty() {
            comments.push("Not mapped:".into());
            comments.extend(self.unmapped.iter().map(|u| format!("  {u}")));
        }
        crate::to_toml_with_comments(&self.theme, &comments)
    }
}

/// Converts `bytes` in `format` into themes (several for a Windows Terminal
/// settings file). `fallback_name` names a theme whose file has no name.
pub fn import(bytes: &[u8], format: Format, fallback_name: &str) -> Result<Vec<Theme>, ThemeError> {
    Ok(import_report(bytes, format, fallback_name)?
        .into_iter()
        .map(|i| i.theme)
        .collect())
}

/// [`import`] with the list of unmapped settings per theme.
pub fn import_report(
    bytes: &[u8],
    format: Format,
    fallback_name: &str,
) -> Result<Vec<Imported>, ThemeError> {
    if bytes.len() > MAX_THEME_BYTES {
        return Err(ThemeError::TooLarge);
    }
    let text = text(bytes)?;
    let out = match format {
        Format::Iterm2 => vec![iterm2::import(text)?],
        Format::Base16 | Format::Base24 => vec![base16::import(text)?],
        Format::Ghostty => vec![ghostty::import(text)?],
        Format::WindowsTerminal => windows_terminal::import(text)?,
        Format::Kitty => vec![kitty::import(text)?],
        Format::Alacritty => vec![alacritty::import(text)?],
    };
    let mut used: Vec<String> = Vec::new();
    let mut result = Vec::with_capacity(out.len());
    for b in out {
        let mut i = b.finish(fallback_name, format);
        // Unique names within one import (a settings file may repeat).
        let base = i.theme.name.clone();
        let mut n = 2;
        while used.contains(&i.theme.name) {
            let suffix = format!("-{n}");
            let mut stem = base.clone();
            stem.truncate(crate::MAX_NAME_BYTES - suffix.len());
            i.theme.name = format!("{}{suffix}", stem.trim_end_matches('-'));
            n += 1;
        }
        used.push(i.theme.name.clone());
        result.push(i);
    }
    Ok(result)
}

/// Reads the scheme file at `path` for an import: a regular file (after
/// following symbolic links), at most [`MAX_THEME_BYTES`]. Nothing else
/// is opened.
pub fn read_file(path: &Path) -> Result<Vec<u8>, ThemeError> {
    use std::io::Read;
    let io = |e: std::io::Error| ThemeError::Invalid(format!("cannot read the file: {e}"));
    // Checked before opening: opening a FIFO would block.
    let meta = std::fs::metadata(path).map_err(io)?;
    if !meta.is_file() {
        return Err(ThemeError::Invalid("not a regular file".into()));
    }
    if meta.len() > MAX_THEME_BYTES as u64 {
        return Err(ThemeError::TooLarge);
    }
    let file = std::fs::File::open(path).map_err(io)?;
    if !file.metadata().map_err(io)?.is_file() {
        return Err(ThemeError::Invalid("not a regular file".into()));
    }
    let mut bytes = Vec::new();
    file.take(MAX_THEME_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() > MAX_THEME_BYTES {
        return Err(ThemeError::TooLarge);
    }
    Ok(bytes)
}

/// UTF-8 text without a byte-order mark.
fn text(bytes: &[u8]) -> Result<&str, ThemeError> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    std::str::from_utf8(bytes).map_err(|e| {
        let (line, col) = crate::format::line_col(
            std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or(""),
            e.valid_up_to(),
        );
        ThemeError::Invalid(format!("{line}:{col}: the file is not valid UTF-8"))
    })
}

/// Most unmapped lines kept.
const MAX_UNMAPPED: usize = 100;

/// What an importer collects; [`Builder::finish`] makes the theme.
#[derive(Default)]
pub(crate) struct Builder {
    pub colors: ThemeColors,
    /// Palette entries by index (sparse until finished).
    palette: Vec<Option<Rgb>>,
    pub name: Option<String>,
    pub author: Option<String>,
    pub license: Option<String>,
    pub variant: Option<Variant>,
    unmapped: Vec<String>,
    unmapped_more: usize,
}

impl Builder {
    /// Sets palette entry `index` (ignored above 255, with a note).
    pub fn palette(&mut self, index: usize, c: Rgb) {
        if index > 255 {
            self.unmapped(format!("palette index {index} is above 255"));
            return;
        }
        if self.palette.len() <= index {
            self.palette.resize(index + 1, None);
        }
        self.palette[index] = Some(c);
    }

    /// Notes something that was not mapped.
    pub fn unmapped(&mut self, what: impl Into<String>) {
        if self.unmapped.len() < MAX_UNMAPPED {
            self.unmapped.push(crate::format::clip(&what.into()));
        } else {
            self.unmapped_more += 1;
        }
    }

    /// Whether any colour was mapped.
    fn has_colors(&self) -> bool {
        self.colors != ThemeColors::default() || self.palette.iter().any(Option::is_some)
    }

    /// The theme, or an error when nothing was mapped.
    pub fn check(self) -> Result<Self, ThemeError> {
        if self.has_colors() {
            Ok(self)
        } else {
            Err(ThemeError::Invalid(
                "no colours found that this importer understands".into(),
            ))
        }
    }

    fn finish(mut self, fallback_name: &str, format: Format) -> Imported {
        // Missing entries below the highest one keep xterm's colours so
        // the indices stay right.
        let xterm = xterm_256();
        self.colors.palette = self
            .palette
            .iter()
            .enumerate()
            .map(|(i, c)| c.unwrap_or(xterm[i]))
            .collect();
        let display = self
            .name
            .as_deref()
            .map(|n| crate::format::clip(n.trim()))
            .filter(|n| !n.is_empty());
        let name = display
            .as_deref()
            .and_then(slug)
            .or_else(|| slug(fallback_name))
            .unwrap_or_else(|| "imported".into());
        let title = display.unwrap_or_else(|| title_from_name(&name));
        let variant = self.variant.unwrap_or_else(|| {
            self.colors
                .background
                .map_or(Variant::Dark, Variant::of_background)
        });
        if self.unmapped_more > 0 {
            self.unmapped
                .push(format!("... and {} more", self.unmapped_more));
        }
        let clean = |s: Option<String>| {
            s.map(|s| crate::format::clip(s.trim()))
                .filter(|s| !s.is_empty())
        };
        Imported {
            theme: Theme {
                name,
                title,
                variant,
                family: None,
                author: clean(self.author),
                license: clean(self.license),
                colors: self.colors,
            },
            unmapped: self.unmapped,
            format,
        }
    }
}

/// xterm's 256-colour palette: the sixteen system colours, the 6×6×6
/// cube and the grey ramp (xterm's documented defaults).
pub(crate) fn xterm_256() -> [Rgb; 256] {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let mut p = [Rgb(0, 0, 0); 256];
    p[..16].copy_from_slice(&crate::XTERM_16);
    for i in 0..216 {
        p[16 + i] = Rgb(LEVELS[i / 36], LEVELS[(i / 6) % 6], LEVELS[i % 6]);
    }
    for i in 0..24u8 {
        let v = 8 + 10 * i;
        p[232 + usize::from(i)] = Rgb(v, v, v);
    }
    p
}

/// Parses the colour notations the line formats share: `#rgb`, `#rrggbb`,
/// and (when `bare` is true) the same without `#`.
pub(crate) fn hex_color(s: &str, bare: bool) -> Option<Rgb> {
    let s = s.trim();
    match s.strip_prefix('#') {
        Some(h) => Rgb::from_hex_digits(h),
        None if bare => Rgb::from_hex_digits(s),
        None => None,
    }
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

    #[test]
    fn xterm_cube_and_ramp() {
        let p = xterm_256();
        assert_eq!(p[16], Rgb(0, 0, 0));
        assert_eq!(p[196], Rgb(255, 0, 0));
        assert_eq!(p[231], Rgb(255, 255, 255));
        assert_eq!(p[232], Rgb(8, 8, 8));
        assert_eq!(p[255], Rgb(238, 238, 238));
    }

    #[test]
    fn read_file_refuses_directories_and_missing_files() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(read_file(here).is_err());
        assert!(read_file(&here.join("does-not-exist")).is_err());
        assert!(read_file(&here.join("themes/classic.toml")).is_ok());
    }
}
