//! A face loaded into the font system: mapped bytes, the shaper's font
//! object, and the variation location.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use skrifa::instance::{LocationRef, NormalizedCoord};
use skrifa::raw::TableProvider;
use skrifa::{FontRef, GlyphId, MetadataProvider, Tag};

use crate::TextError;
use crate::sys::FontData;

/// One loaded face. Cheap to clone (the bytes are shared).
#[derive(Clone)]
pub(crate) struct Face {
    data: Arc<FontData>,
    index: u32,
    /// The shaper's view, at `coords`.
    pub(crate) font: harfrust::Font,
    /// Normalised variation coordinates (empty for the default instance).
    pub(crate) coords: Vec<NormalizedCoord>,
    pub(crate) upem: u16,
    /// The face has COLR glyphs.
    pub(crate) has_colr: bool,
    /// The face has sbix or CBDT bitmap strikes.
    pub(crate) has_bitmaps: bool,
}

impl fmt::Debug for Face {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Face")
            .field("index", &self.index)
            .field("upem", &self.upem)
            .field("coords", &self.coords.len())
            .field("has_colr", &self.has_colr)
            .field("has_bitmaps", &self.has_bitmaps)
            .finish_non_exhaustive()
    }
}

impl Face {
    /// Maps and parses `path`.
    pub(crate) fn open(path: &Path, index: u32) -> Result<Self, TextError> {
        let data = FontData::open(path).map_err(|source| TextError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_data(Arc::new(data), index).map_err(|reason| TextError::InvalidFont {
            path: path.to_path_buf(),
            reason,
        })
    }

    /// Parses already mapped bytes.
    pub(crate) fn from_data(data: Arc<FontData>, index: u32) -> Result<Self, String> {
        let font_ref = FontRef::from_index(data.bytes(), index).map_err(|e| e.to_string())?;
        let upem = font_ref
            .head()
            .map_err(|e| format!("head: {e}"))?
            .units_per_em();
        if upem == 0 {
            return Err("units per em is 0".into());
        }
        // A font without a Unicode cmap cannot draw terminal text.
        if !font_ref.charmap().has_map() {
            return Err("no Unicode character map".into());
        }
        let has_colr = font_ref.colr().is_ok() && font_ref.cpal().is_ok();
        let has_bitmaps = font_ref.sbix().is_ok() || font_ref.cbdt().is_ok();
        let blob: Arc<dyn AsRef<[u8]> + Send + Sync> = data.clone();
        let font = harfrust::Font::new(harfrust::font::Blob::from(blob), index)
            .ok_or_else(|| "the shaper rejected the face".to_string())?;
        Ok(Self {
            data,
            index,
            font,
            coords: Vec::new(),
            upem,
            has_colr,
            has_bitmaps,
        })
    }

    /// The same face at another variation location, if the face has a
    /// `wght` axis; `None` otherwise.
    pub(crate) fn with_weight(&self, weight: f32) -> Option<Self> {
        let font_ref = self.font_ref();
        let axis = font_ref
            .axes()
            .iter()
            .find(|a| a.tag() == Tag::new(b"wght"))?;
        let weight = weight.clamp(axis.min_value(), axis.max_value());
        let font = self
            .font
            .instance_builder()
            .variations([(Tag::new(b"wght"), weight)])
            .build();
        let coords = font.normalized_coords().to_vec();
        Some(Self {
            font,
            coords,
            ..self.clone()
        })
    }

    /// The parsed table directory. The bytes were validated in
    /// [`Face::from_data`], so this cannot fail afterwards.
    pub(crate) fn font_ref(&self) -> FontRef<'_> {
        FontRef::from_index(self.data.bytes(), self.index)
            .expect("face bytes were validated when loaded")
    }

    pub(crate) fn location(&self) -> LocationRef<'_> {
        LocationRef::new(&self.coords)
    }

    /// The nominal glyph for `c`.
    pub(crate) fn glyph(&self, c: char) -> Option<GlyphId> {
        self.font_ref().charmap().map(c)
    }

    /// Whether the face draws every code point of `text` that needs a glyph.
    pub(crate) fn covers(&self, text: &str) -> bool {
        let font_ref = self.font_ref();
        let charmap = font_ref.charmap();
        let mut any = false;
        for c in text.chars() {
            if is_default_ignorable(c) {
                continue;
            }
            any = true;
            if charmap.map(c).is_none() {
                return false;
            }
        }
        any || !text.is_empty()
    }

    pub(crate) fn is_color(&self) -> bool {
        self.has_colr || self.has_bitmaps
    }
}

/// Code points that need no glyph of their own: joiners, variation
/// selectors and tag characters (Unicode `Default_Ignorable_Code_Point`, the
/// subset that occurs in terminal clusters).
pub(crate) fn is_default_ignorable(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}'
            | '\u{2060}'..='\u{2064}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{E0000}'..='\u{E0FFF}'
            | '\u{034F}'
            | '\u{180B}'..='\u{180F}'
    )
}
