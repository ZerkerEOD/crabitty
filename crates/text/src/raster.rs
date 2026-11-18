//! Glyph rasterisation results.

use crate::FaceId;

/// Rendering modifiers that change a glyph's pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GlyphFlags(pub u8);

impl GlyphFlags {
    /// No modifier.
    pub const NONE: Self = Self(0);
    /// Synthetic bold (the face has no bold style).
    pub const EMBOLDEN: Self = Self(1);
    /// Synthetic italic (the face has no italic style).
    pub const SLANT: Self = Self(2);
    /// The glyph spans two cells (a wide cluster); builtin glyphs use it to
    /// pick their box size.
    pub const WIDE: Self = Self(4);
    /// Shrink the glyph about its centre to fit one cell (two with
    /// [`WIDE`](Self::WIDE)) when its outline is wider. Set by shaping on
    /// private-use code points (icon fonts), whose glyphs are often wider
    /// than a cell in fonts that are not "Mono" variants.
    pub const FIT: Self = Self(8);

    /// Whether every bit of `other` is set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// Everything that determines a rasterised glyph's pixels within one
/// [`FontSystem`](crate::FontSystem) generation. The renderer's glyph cache
/// is keyed by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    /// Face. [`FaceId::BUILTIN`] means `glyph` is a code point drawn by
    /// [`crate::builtin`]; [`FaceId::MISSING`] is the replacement box.
    pub face: FaceId,
    /// Glyph id in the face (or code point for builtin glyphs).
    pub glyph: u32,
    /// Modifiers.
    pub flags: GlyphFlags,
}

/// Pixel format of a rasterised glyph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GlyphFormat {
    /// One byte of coverage per pixel; tinted with the text colour.
    Mask,
    /// Four bytes per pixel, premultiplied sRGB RGBA (colour emoji, COLR,
    /// bitmap strikes); drawn as is.
    ColorPremul,
}

/// A rasterised glyph, positioned relative to the pen at the cell's
/// baseline origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RasterizedGlyph {
    /// Bitmap width in pixels.
    pub width: u16,
    /// Bitmap height in pixels.
    pub height: u16,
    /// Left edge relative to the pen (pixels, may be negative).
    pub left: i16,
    /// Top edge above the baseline (pixels, may be negative).
    pub top: i16,
    /// Pixel format.
    pub format: GlyphFormat,
    /// Tightly packed rows, `width * bytes_per_pixel` bytes each.
    pub data: Vec<u8>,
}
