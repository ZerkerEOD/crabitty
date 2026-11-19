//! What the renderer needs from the text stack.
//!
//! [`Renderer`](crate::Renderer) is generic over this trait so that its
//! tests (frame goldens, cache behaviour, benchmarks) run against a small
//! deterministic fake instead of real font files. The product uses the
//! default, [`FontSystem`]; every method forwards to the method of the same
//! name there.

use crabitty_text::{
    CellMetrics, FontSystem, GlyphKey, RasterizedGlyph, Scale, ShapeRow, ShapedGlyph, TextError,
};

/// The font operations the renderer core calls. See [`FontSystem`] for the
/// contract of each method.
pub trait GlyphSource {
    /// Cell and decoration geometry at the current size and scale.
    fn metrics(&self) -> CellMetrics;
    /// Bumped whenever cached glyphs or shaped rows become invalid.
    fn generation(&self) -> u64;
    /// Changes the scale; returns the new metrics.
    fn set_scale(&mut self, scale: Scale) -> CellMetrics;
    /// Shapes one row, appending grid-locked glyphs in column order.
    fn shape_row(&mut self, row: &ShapeRow<'_>, out: &mut Vec<ShapedGlyph>);
    /// Rasterises one glyph; `Ok(None)` means it has no pixels.
    fn rasterize(&mut self, key: GlyphKey) -> Result<Option<RasterizedGlyph>, TextError>;
}

impl GlyphSource for FontSystem {
    fn metrics(&self) -> CellMetrics {
        FontSystem::metrics(self)
    }

    fn generation(&self) -> u64 {
        FontSystem::generation(self)
    }

    fn set_scale(&mut self, scale: Scale) -> CellMetrics {
        FontSystem::set_scale(self, scale)
    }

    fn shape_row(&mut self, row: &ShapeRow<'_>, out: &mut Vec<ShapedGlyph>) {
        FontSystem::shape_row(self, row, out);
    }

    fn rasterize(&mut self, key: GlyphKey) -> Result<Option<RasterizedGlyph>, TextError> {
        FontSystem::rasterize(self, key)
    }
}
