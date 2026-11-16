//! What the text stack needs from the user configuration. The core crate
//! builds this from the `[font]` section of config schema v1; this crate does
//! not depend on the config crate.

/// One OpenType feature setting, for example `liga` on or `calt` off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FontFeature {
    /// Four-byte OpenType tag.
    pub tag: [u8; 4],
    /// 0 disables, 1 enables; larger values select alternates.
    pub value: u32,
}

impl FontFeature {
    /// Parses `"liga"`, `"+liga"`, `"-liga"` or `"ss01=2"`. Returns `None`
    /// for anything else; the config crate reports the error with its
    /// position.
    pub fn parse(s: &str) -> Option<Self> {
        let (name, value) = match s.split_once('=') {
            Some((n, v)) => (n, v.parse().ok()?),
            None => match s.strip_prefix('-') {
                Some(n) => (n, 0),
                None => (s.strip_prefix('+').unwrap_or(s), 1),
            },
        };
        let bytes = name.as_bytes();
        if bytes.len() != 4 || !bytes.iter().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        Some(Self {
            tag: [bytes[0], bytes[1], bytes[2], bytes[3]],
            value,
        })
    }
}

/// Outline hinting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Hinting {
    /// No hinting at scale ≥ 2, light hinting below (our choice).
    #[default]
    Auto,
    /// Unhinted outlines.
    None,
    /// Vertical-only hinting (skrifa's autohinter in light mode).
    Light,
    /// The font's own hinting instructions where present, otherwise the
    /// autohinter.
    Full,
}

/// Font settings.
#[derive(Clone, Debug, PartialEq)]
pub struct FontConfig {
    /// Families in preference order. The first one that exists is the
    /// primary face; the rest are tried before system fallback.
    pub families: Vec<String>,
    /// Size in points; one point is 96/72 logical pixels at scale 1 (our
    /// choice, matching the 96 dpi logical unit of GTK and Win32).
    pub size_pt: f32,
    /// Extra OpenType features applied to every run.
    pub features: Vec<FontFeature>,
    /// Ligatures on (`calt`, `liga` from the font) or off (`calt`, `liga`,
    /// `dlig` forced to 0).
    pub ligatures: bool,
    /// Hinting mode.
    pub hinting: Hinting,
    /// Draw U+2500..U+259F and the Powerline triangles ourselves.
    pub builtin_box_drawing: bool,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            families: Vec::new(),
            size_pt: 11.0,
            features: Vec::new(),
            ligatures: true,
            hinting: Hinting::Auto,
            builtin_box_drawing: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_forms() {
        assert_eq!(FontFeature::parse("liga").map(|f| f.value), Some(1));
        assert_eq!(FontFeature::parse("-calt").map(|f| f.value), Some(0));
        assert_eq!(FontFeature::parse("ss01=2").map(|f| f.value), Some(2));
        assert_eq!(FontFeature::parse("toolong"), None);
        assert_eq!(FontFeature::parse("li a"), None);
    }
}
