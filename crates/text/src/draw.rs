//! Outline and bitmap-strike rasterisation.

use skrifa::bitmap::{BitmapData, Origin};
use skrifa::instance::Size;
use skrifa::outline::{DrawSettings, HintingInstance, OutlinePen};
use skrifa::{GlyphId, MetadataProvider};
use zeno::{Command, Fill, Join, Mask, Point, Stroke, Style, Vector};

use crate::loaded::Face;
use crate::{GlyphFormat, RasterizedGlyph};

/// tan(14°): the shear of synthetic italic (spec 6.2, our choice). A
/// constant so that the result does not depend on the platform's libm.
const SLANT: f32 = 0.249_328;

/// Collects outline commands in pixels, y down, with an optional shear.
struct Pen {
    shear: f32,
    cmds: Vec<Command>,
}

impl Pen {
    fn pt(&self, x: f32, y: f32) -> Point {
        Point::new(x + self.shear * y, -y)
    }
}

impl OutlinePen for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        let p = self.pt(x, y);
        self.cmds.push(Command::MoveTo(p));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let p = self.pt(x, y);
        self.cmds.push(Command::LineTo(p));
    }
    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        let (c, p) = (self.pt(cx0, cy0), self.pt(x, y));
        self.cmds.push(Command::QuadTo(c, p));
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        let (c0, c1, p) = (self.pt(cx0, cy0), self.pt(cx1, cy1), self.pt(x, y));
        self.cmds.push(Command::CurveTo(c0, c1, p));
    }
    fn close(&mut self) {
        self.cmds.push(Command::Close);
    }
}

/// Rasterises an outline glyph into a coverage mask. `Ok(None)` for a glyph
/// without contours (a space) or without an outline at all.
pub(crate) fn outline(
    face: &Face,
    glyph: GlyphId,
    ppem: f32,
    hinting: Option<&HintingInstance>,
    embolden: bool,
    slant: bool,
) -> Result<Option<RasterizedGlyph>, String> {
    let font = face.font_ref();
    let outlines = font.outline_glyphs();
    let Some(outline) = outlines.get(glyph) else {
        return Ok(None);
    };
    let mut pen = Pen {
        shear: if slant { SLANT } else { 0.0 },
        cmds: Vec::new(),
    };
    let settings = match hinting {
        Some(instance) => DrawSettings::hinted(instance, false),
        None => DrawSettings::unhinted(Size::new(ppem), face.location()),
    };
    outline
        .draw(settings, &mut pen)
        .map_err(|e| format!("outline: {e}"))?;
    if pen.cmds.is_empty() {
        return Ok(None);
    }
    let (data, placement) = if embolden {
        // Outline emboldening: the fill plus a stroke of the outline, whose
        // half width widens every stem (our choice: ppem / 24 in total).
        let mut stroke = Stroke::new((ppem / 24.0).max(0.5));
        stroke.join(Join::Round);
        let (mut data, p) = Mask::new(&pen.cmds[..]).style(stroke).render();
        let mut fill = vec![0u8; data.len()];
        Mask::new(&pen.cmds[..])
            .style(Fill::NonZero)
            .size(p.width, p.height)
            .offset(Vector::new(-p.left as f32, -p.top as f32))
            .render_into(&mut fill, None);
        for (d, f) in data.iter_mut().zip(fill) {
            *d = (*d).max(f);
        }
        (data, p)
    } else {
        Mask::new(&pen.cmds[..])
            .style(Style::Fill(Fill::NonZero))
            .render()
    };
    if placement.width == 0 || placement.height == 0 || data.iter().all(|b| *b == 0) {
        return Ok(None);
    }
    Ok(Some(RasterizedGlyph {
        width: placement.width as u16,
        height: placement.height as u16,
        left: placement.left as i16,
        top: (-placement.top) as i16,
        format: GlyphFormat::Mask,
        data,
    }))
}

/// Draws a glyph from a CBDT/CBLC or sbix bitmap strike, scaled to `ppem`.
/// `None` when the face has no colour bitmap for the glyph.
pub(crate) fn bitmap(
    face: &Face,
    glyph: GlyphId,
    ppem: f32,
) -> Option<Result<Option<RasterizedGlyph>, String>> {
    let font = face.font_ref();
    let strikes = font.bitmap_strikes();
    let bitmap = strikes.glyph_for_size(Size::new(ppem), glyph)?;
    let (src_w, src_h) = (bitmap.width as usize, bitmap.height as usize);
    let rgba = match bitmap.data {
        BitmapData::Png(bytes) => match decode_png(bytes) {
            Ok((w, h, px)) if w == src_w && h == src_h => px,
            Ok(_) => return Some(Err("PNG size differs from its metrics".into())),
            Err(e) => return Some(Err(e)),
        },
        BitmapData::Bgra(bytes) => {
            if bytes.len() < src_w * src_h * 4 {
                return Some(Err("short BGRA bitmap".into()));
            }
            bytes[..src_w * src_h * 4]
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[2], p[1], p[0], p[3]])
                .collect()
        }
        // Monochrome strikes (EBDT-style masks) are not colour; the outline
        // is used instead.
        BitmapData::Mask(_) => return None,
    };
    if src_w == 0 || src_h == 0 {
        return Some(Ok(None));
    }
    let strike_ppem = if bitmap.ppem_y > 0.0 {
        bitmap.ppem_y
    } else {
        ppem
    };
    let s = ppem / strike_ppem;
    let dst_w = ((src_w as f32 * s).round() as usize).max(1);
    let dst_h = ((src_h as f32 * s).round() as usize).max(1);
    if dst_w > 4096 || dst_h > 4096 {
        return Some(Err("bitmap glyph too large".into()));
    }
    let data = resample(&rgba, src_w, src_h, dst_w, dst_h);
    let units = ppem / f32::from(face.upem);
    let (left, top) = match bitmap.placement_origin {
        Origin::TopLeft => (
            bitmap.bearing_x * units + bitmap.inner_bearing_x * s,
            bitmap.bearing_y * units + bitmap.inner_bearing_y * s,
        ),
        Origin::BottomLeft => (
            bitmap.bearing_x * units + bitmap.inner_bearing_x * s,
            bitmap.bearing_y * units + bitmap.inner_bearing_y * s + dst_h as f32,
        ),
    };
    Some(Ok(Some(RasterizedGlyph {
        width: dst_w as u16,
        height: dst_h as u16,
        left: left.round() as i16,
        top: top.round() as i16,
        format: GlyphFormat::ColorPremul,
        data,
    })))
}

/// Decodes a PNG into premultiplied RGBA8.
fn decode_png(bytes: &[u8]) -> Result<(usize, usize, Vec<u8>), String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| format!("PNG: {e}"))?;
    let (w, h) = {
        let info = reader.info();
        (info.width as usize, info.height as usize)
    };
    if w == 0 || h == 0 || w > 4096 || h > 4096 {
        return Err("PNG size out of range".into());
    }
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG too large".to_string())?;
    let mut buf = vec![0; size];
    let frame = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("PNG: {e}"))?;
    let buf = &buf[..frame.buffer_size()];
    let mut out = Vec::with_capacity(w * h * 4);
    let premul = |c: u8, a: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
    match frame.color_type {
        png::ColorType::Rgba => {
            for p in buf.as_chunks::<4>().0.iter().take(w * h) {
                out.extend_from_slice(&[
                    premul(p[0], p[3]),
                    premul(p[1], p[3]),
                    premul(p[2], p[3]),
                    p[3],
                ]);
            }
        }
        png::ColorType::Rgb => {
            for p in buf.as_chunks::<3>().0.iter().take(w * h) {
                out.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for p in buf.as_chunks::<2>().0.iter().take(w * h) {
                let g = premul(p[0], p[1]);
                out.extend_from_slice(&[g, g, g, p[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in buf.iter().take(w * h) {
                out.extend_from_slice(&[g, g, g, 255]);
            }
        }
        png::ColorType::Indexed => return Err("unexpanded indexed PNG".into()),
    }
    if out.len() != w * h * 4 {
        return Err("truncated PNG".into());
    }
    Ok((w, h, out))
}

/// Area-weighted resampling of premultiplied RGBA (box filter). Equal sizes
/// copy; the arithmetic is plain float math, identical on every platform.
fn resample(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    let fx = sw as f32 / dw as f32;
    let fy = sh as f32 / dh as f32;
    let mut out = Vec::with_capacity(dw * dh * 4);
    for y in 0..dh {
        let y0 = y as f32 * fy;
        let y1 = y0 + fy;
        for x in 0..dw {
            let x0 = x as f32 * fx;
            let x1 = x0 + fx;
            let mut acc = [0f32; 4];
            let mut total = 0f32;
            let mut sy = y0.floor() as usize;
            while (sy as f32) < y1 && sy < sh {
                let wy = (y1.min(sy as f32 + 1.0) - y0.max(sy as f32)).max(0.0);
                let mut sx = x0.floor() as usize;
                while (sx as f32) < x1 && sx < sw {
                    let wx = (x1.min(sx as f32 + 1.0) - x0.max(sx as f32)).max(0.0);
                    let w = wx * wy;
                    let i = (sy * sw + sx) * 4;
                    for (k, a) in acc.iter_mut().enumerate() {
                        *a += f32::from(src[i + k]) * w;
                    }
                    total += w;
                    sx += 1;
                }
                sy += 1;
            }
            for a in acc {
                let v = if total > 0.0 { a / total } else { 0.0 };
                out.push(v.round().clamp(0.0, 255.0) as u8);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_halves_by_averaging() {
        // 2x2 -> 1x1: the average of four premultiplied pixels.
        let src = [
            255, 0, 0, 255, 0, 255, 0, 255, //
            0, 0, 255, 255, 0, 0, 0, 0,
        ];
        assert_eq!(resample(&src, 2, 2, 1, 1), vec![64, 64, 64, 191]);
        assert_eq!(resample(&src, 2, 2, 2, 2), src.to_vec());
        // 1x1 -> 2x2 replicates.
        assert_eq!(
            resample(&[10, 20, 30, 40], 1, 1, 2, 2),
            [10, 20, 30, 40].repeat(4)
        );
    }
}
