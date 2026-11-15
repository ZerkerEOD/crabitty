//! The font system: loaded faces, metrics, shaping and rasterisation.

use crate::{
    CellMetrics, DiscoveryResult, FaceRecord, FaceSet, FontConfig, GlyphKey, RasterizedGlyph,
    Scale, ShapeRow, ShapedGlyph, TextError,
};

/// Loaded faces at one size and scale. Owned by the renderer on the UI
/// thread; not shared between threads.
///
/// Every change that can alter a glyph's pixels or the cell metrics bumps
/// [`FontSystem::generation`]; the renderer then drops its glyph and row
/// caches and resets the atlas.
#[derive(Debug)]
pub struct FontSystem {
    metrics: CellMetrics,
    generation: u64,
    faces: FaceSet,
}

impl FontSystem {
    /// Loads the primary face only (spec 5.2: nothing else before the first
    /// frame).
    ///
    /// `primary` is the face recorded in the startup cache. When it is
    /// `None`, or its file no longer matches the record (size or mtime), the
    /// first family in `config` is resolved through a direct fontconfig or
    /// DirectWrite match for that one family (not an enumeration), and then
    /// the platform's default monospace face.
    pub fn new(
        config: &FontConfig,
        scale: Scale,
        primary: Option<&FaceRecord>,
    ) -> Result<Self, TextError> {
        let _ = (config, scale, primary);
        Err(TextError::Unimplemented("FontSystem::new"))
    }

    /// Cell and decoration geometry.
    pub fn metrics(&self) -> CellMetrics {
        self.metrics
    }

    /// Bumped whenever cached glyphs or rows become invalid.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The faces in use, for the startup cache.
    pub fn faces(&self) -> &FaceSet {
        &self.faces
    }

    /// Changes the scale (HiDPI move, fractional scale change). Returns the
    /// new metrics; bumps the generation if anything changed.
    pub fn set_scale(&mut self, scale: Scale) -> CellMetrics {
        let _ = scale;
        self.metrics
    }

    /// Applies a new `[font]` configuration (live apply scope). On error the
    /// previous faces stay in use.
    pub fn set_config(&mut self, config: &FontConfig) -> Result<CellMetrics, TextError> {
        let _ = config;
        Err(TextError::Unimplemented("FontSystem::set_config"))
    }

    /// Installs background discovery results. Returns `true` if rows shaped
    /// earlier may now resolve differently (real bold or italic faces, or a
    /// fallback for a previously missing cluster); the renderer then
    /// invalidates its row cache.
    pub fn install_discovery(&mut self, result: DiscoveryResult) -> bool {
        let _ = result;
        false
    }

    /// Shapes one row. Appends glyphs in column order to `out`. Clusters no
    /// loaded face covers produce a [`FaceId::MISSING`](crate::FaceId::MISSING)
    /// glyph until a fallback is installed. Builtin code points produce
    /// [`FaceId::BUILTIN`](crate::FaceId::BUILTIN) glyphs when enabled.
    pub fn shape_row(&mut self, row: &ShapeRow<'_>, out: &mut Vec<ShapedGlyph>) {
        let _ = (row, out);
    }

    /// Rasterises a glyph at the current size and scale. `Ok(None)` means
    /// the glyph has no pixels (a space).
    pub fn rasterize(&mut self, key: GlyphKey) -> Result<Option<RasterizedGlyph>, TextError> {
        let _ = key;
        Err(TextError::Unimplemented("FontSystem::rasterize"))
    }
}
