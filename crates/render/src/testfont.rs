//! A deterministic fake font source for tests and benchmarks.
//!
//! Metrics scale with the surface scale like a real face: an 8×16 cell at
//! scale 1. Shaping emits one glyph per cluster, plus one ligature for `->`
//! so tests can check that runs break at the cursor and at colour changes.
//! Rasterised glyphs are plain rectangles whose byte value encodes the glyph
//! id, so uploads are distinguishable in frame dumps.

use crabitty_text::{
    CellMetrics, FaceId, FaceStyle, GlyphFlags, GlyphFormat, GlyphKey, RasterizedGlyph, Scale,
    ShapeRow, ShapedGlyph, TextError, builtin,
};

use crate::GlyphSource;

/// Glyph id of the `->` ligature.
pub(crate) const LIGA_ARROW: u32 = 0x10_0001;
/// Rasterising this character fails.
pub(crate) const FAIL_CHAR: char = 'Ø';
/// This character has no face (shaped to the replacement box).
pub(crate) const MISSING_CHAR: char = '¤';
/// A private-use icon one cell wide whose bitmap is two cells wide.
pub(crate) const ICON_CHAR: char = '\u{E0A0}';

#[derive(Debug)]
pub(crate) struct FakeFonts {
    scale: f32,
    pub generation: u64,
    pub shaped_rows: u64,
    pub rasterized: u64,
}

impl FakeFonts {
    pub fn new(scale: f32) -> Self {
        Self {
            scale: Scale(scale).sanitized().0,
            generation: 1,
            shaped_rows: 0,
            rasterized: 0,
        }
    }

    fn px(&self, v: f32) -> u16 {
        (v * self.scale).round().max(1.0) as u16
    }
}

fn is_emoji(c: char) -> bool {
    ('\u{1F300}'..='\u{1FAFF}').contains(&c)
}

impl GlyphSource for FakeFonts {
    fn metrics(&self) -> CellMetrics {
        let t = self.px(1.0);
        CellMetrics {
            cell_width: self.px(8.0),
            cell_height: self.px(16.0),
            baseline: self.px(12.0),
            underline_top: self.px(13.0),
            underline_thickness: t,
            strikeout_top: self.px(7.0),
            strikeout_thickness: t,
            ppem_x64: u32::from(self.px(13.0)) * 64,
        }
    }

    fn generation(&self) -> u64 {
        self.generation
    }

    fn set_scale(&mut self, scale: Scale) -> CellMetrics {
        let s = scale.sanitized().0;
        if s != self.scale {
            self.scale = s;
            self.generation += 1;
        }
        self.metrics()
    }

    fn shape_row(&mut self, row: &ShapeRow<'_>, out: &mut Vec<ShapedGlyph>) {
        self.shaped_rows += 1;
        let cl = row.clusters;
        let mut i = 0;
        while i < cl.len() {
            let c = cl[i];
            let mut flags = GlyphFlags::NONE.0;
            match c.style {
                FaceStyle::Bold => flags |= GlyphFlags::EMBOLDEN.0,
                FaceStyle::Italic => flags |= GlyphFlags::SLANT.0,
                FaceStyle::BoldItalic => flags |= GlyphFlags::EMBOLDEN.0 | GlyphFlags::SLANT.0,
                FaceStyle::Regular => {}
            }
            if c.width == 2 {
                flags |= GlyphFlags::WIDE.0;
            }
            let flags = GlyphFlags(flags);
            // `->` ligature: adjacent, same style, no break between.
            if c.text == "-"
                && let Some(n) = cl.get(i + 1)
                && n.text == ">"
                && n.col == c.col + 1
                && n.style == c.style
                && !row.breaks.contains(&n.col)
            {
                out.push(ShapedGlyph {
                    col: c.col,
                    cells: 2,
                    key: GlyphKey {
                        face: FaceId::PRIMARY,
                        glyph: LIGA_ARROW,
                        flags,
                    },
                    offset_x64: (0, 0),
                });
                i += 2;
                continue;
            }
            let first = c.text.chars().next().unwrap_or(' ');
            let face = if builtin::is_builtin(first) {
                FaceId::BUILTIN
            } else if first == MISSING_CHAR {
                FaceId::MISSING
            } else {
                FaceId::PRIMARY
            };
            out.push(ShapedGlyph {
                col: c.col,
                cells: u16::from(c.width),
                key: GlyphKey {
                    face,
                    glyph: first as u32,
                    flags,
                },
                offset_x64: (0, 0),
            });
            i += 1;
        }
    }

    fn rasterize(&mut self, key: GlyphKey) -> Result<Option<RasterizedGlyph>, TextError> {
        self.rasterized += 1;
        let m = self.metrics();
        let (cw, ch, base) = (m.cell_width, m.cell_height, m.baseline as i16);
        let fill = (key.glyph % 251) as u8 + 1;
        let mask = |w: u16, h: u16, left: i16, top: i16| {
            Ok(Some(RasterizedGlyph {
                width: w,
                height: h,
                left,
                top,
                format: GlyphFormat::Mask,
                data: vec![fill; usize::from(w) * usize::from(h)],
            }))
        };
        if key.face == FaceId::BUILTIN {
            return mask(cw, ch, 0, base);
        }
        if key.face == FaceId::MISSING {
            return mask(cw, ch, 0, base);
        }
        if key.glyph == LIGA_ARROW {
            return mask(2 * cw - 2, 2, 1, base / 2);
        }
        let c = char::from_u32(key.glyph).unwrap_or(' ');
        if c == ' ' {
            return Ok(None);
        }
        if c == FAIL_CHAR {
            return Err(TextError::Unimplemented("fake rasterisation failure"));
        }
        if is_emoji(c) {
            let (w, h) = (2 * cw, ch);
            return Ok(Some(RasterizedGlyph {
                width: w,
                height: h,
                left: 0,
                top: base,
                format: GlyphFormat::ColorPremul,
                data: vec![fill; usize::from(w) * usize::from(h) * 4],
            }));
        }
        if c == 'f' && key.flags.contains(GlyphFlags::SLANT) {
            // An italic `f` whose hook overhangs 3 px to the left.
            return mask(
                cw.saturating_sub(2).max(1),
                base.max(3) as u16 - 2,
                -3,
                base - 2,
            );
        }
        if c == ICON_CHAR || crabitty_vt_core::unicode::width(c, false) == 2 {
            return mask(2 * cw, m.baseline, 0, base);
        }
        mask(
            cw.saturating_sub(2).max(1),
            base.max(3) as u16 - 2,
            1,
            base - 2,
        )
    }
}
