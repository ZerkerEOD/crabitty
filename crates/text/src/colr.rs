//! COLR colour glyphs (v0 layers and v1 paint graphs) painted on the CPU into
//! premultiplied RGBA.
//!
//! Scope (spec 6.5, settled here): COLRv0, and COLRv1 with solid, linear,
//! radial and sweep fills, transforms, clip boxes, nested glyphs and the
//! Porter-Duff composite modes. The separable and non-separable blend modes
//! (multiply, screen, hue, ...) are not implemented: a glyph that uses one
//! fails here and the caller draws its COLRv0 form or the plain outline
//! instead. Gradients are evaluated with basic float arithmetic and our own
//! arctangent, so results do not depend on the platform's libm.

use skrifa::color::{Brush, ColorGlyphFormat, ColorPainter, ColorStop, CompositeMode, Extend};
use skrifa::instance::Size;
use skrifa::metrics::BoundingBox;
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::{GlyphId, MetadataProvider};
use zeno::{Command, Mask, Point, Vector};

use crate::loaded::Face;
use crate::{GlyphFormat, RasterizedGlyph};

type Transform = skrifa::color::Transform;

/// Largest canvas side, in ems, a colour glyph may cover (guards against
/// absurd bounds in a hostile font).
const MAX_EMS: f32 = 4.0;

/// Paints `glyph` of `face` at `ppem`. `None` when the glyph has no COLR
/// entry; `Some(Err)` when painting failed or needs an unsupported feature.
pub(crate) fn paint(
    face: &Face,
    glyph: GlyphId,
    ppem: f32,
) -> Option<Result<Option<RasterizedGlyph>, String>> {
    let font = face.font_ref();
    let glyphs = font.color_glyphs();
    let v1 = glyphs.get_with_format(glyph, ColorGlyphFormat::ColrV1);
    let v0 = glyphs.get_with_format(glyph, ColorGlyphFormat::ColrV0);
    if v1.is_none() && v0.is_none() {
        return None;
    }
    let mut last_err = String::new();
    for colour in [v1, v0].into_iter().flatten() {
        match paint_one(face, &colour, ppem) {
            Ok(r) => return Some(Ok(r)),
            Err(e) => last_err = e,
        }
    }
    Some(Err(last_err))
}

fn paint_one(
    face: &Face,
    colour: &skrifa::color::ColorGlyph<'_>,
    ppem: f32,
) -> Result<Option<RasterizedGlyph>, String> {
    let font = face.font_ref();
    let s = ppem / f32::from(face.upem);

    // Pass 1: bounds in font units.
    let mut bounds = BoundsPainter {
        face,
        stack: vec![Transform::IDENTITY],
        min: (f32::MAX, f32::MAX),
        max: (f32::MIN, f32::MIN),
    };
    colour
        .paint(face.location(), &mut bounds)
        .map_err(|e| e.to_string())?;
    if bounds.min.0 > bounds.max.0 || bounds.min.1 > bounds.max.1 {
        return Ok(None);
    }
    // Device pixel box (y down from the baseline).
    let x0 = (bounds.min.0 * s).floor();
    let x1 = (bounds.max.0 * s).ceil();
    let y0 = (-bounds.max.1 * s).floor();
    let y1 = (-bounds.min.1 * s).ceil();
    let limit = MAX_EMS * ppem + 16.0;
    if !(x1 - x0 <= limit && y1 - y0 <= limit && x0.abs() <= limit && y0.abs() <= limit) {
        return Err("colour glyph bounds too large".into());
    }
    let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
    if w == 0 || h == 0 {
        return Ok(None);
    }

    let palette: Vec<[f32; 4]> = font
        .color_palettes()
        .get(0)
        .map(|p| {
            p.colors()
                .iter()
                .map(|c| {
                    [
                        f32::from(c.red) / 255.0,
                        f32::from(c.green) / 255.0,
                        f32::from(c.blue) / 255.0,
                        f32::from(c.alpha) / 255.0,
                    ]
                })
                .collect()
        })
        .unwrap_or_default();

    let device = Transform {
        xx: s,
        yx: 0.0,
        xy: 0.0,
        yy: -s,
        dx: -x0,
        dy: -y0,
    };
    let mut painter = Painter {
        face,
        w,
        h,
        palette,
        transforms: vec![device],
        clips: vec![vec![1.0; w * h]],
        layers: vec![vec![[0.0; 4]; w * h]],
        modes: Vec::new(),
        error: None,
    };
    colour
        .paint(face.location(), &mut painter)
        .map_err(|e| e.to_string())?;
    if let Some(e) = painter.error {
        return Err(e);
    }
    let layer = painter.layers.pop().unwrap_or_default();
    let mut data = Vec::with_capacity(w * h * 4);
    for px in &layer {
        for c in px {
            data.push((c.clamp(0.0, 1.0) * 255.0).round() as u8);
        }
    }
    if data.iter().all(|b| *b == 0) {
        return Ok(None);
    }
    Ok(Some(RasterizedGlyph {
        width: w as u16,
        height: h as u16,
        left: x0 as i16,
        top: (-y0) as i16,
        format: GlyphFormat::ColorPremul,
        data,
    }))
}

/// `a ∘ b`: applies `b` first, then `a`.
fn concat(a: &Transform, b: &Transform) -> Transform {
    Transform {
        xx: a.xx * b.xx + a.xy * b.yx,
        yx: a.yx * b.xx + a.yy * b.yx,
        xy: a.xx * b.xy + a.xy * b.yy,
        yy: a.yx * b.xy + a.yy * b.yy,
        dx: a.xx * b.dx + a.xy * b.dy + a.dx,
        dy: a.yx * b.dx + a.yy * b.dy + a.dy,
    }
}

fn apply(t: &Transform, x: f32, y: f32) -> (f32, f32) {
    (t.xx * x + t.xy * y + t.dx, t.yx * x + t.yy * y + t.dy)
}

fn invert(t: &Transform) -> Option<Transform> {
    let det = t.xx * t.yy - t.xy * t.yx;
    if det == 0.0 || !det.is_finite() {
        return None;
    }
    let inv = 1.0 / det;
    let xx = t.yy * inv;
    let xy = -t.xy * inv;
    let yx = -t.yx * inv;
    let yy = t.xx * inv;
    Some(Transform {
        xx,
        yx,
        xy,
        yy,
        dx: -(xx * t.dx + xy * t.dy),
        dy: -(yx * t.dx + yy * t.dy),
    })
}

/// Collects the transformed control points of every clip glyph and box.
struct BoundsPainter<'f> {
    face: &'f Face,
    stack: Vec<Transform>,
    min: (f32, f32),
    max: (f32, f32),
}

impl BoundsPainter<'_> {
    fn add(&mut self, x: f32, y: f32) {
        let t = self.stack.last().copied().unwrap_or_default();
        let (x, y) = apply(&t, x, y);
        self.min = (self.min.0.min(x), self.min.1.min(y));
        self.max = (self.max.0.max(x), self.max.1.max(y));
    }
}

struct PointSink<'a, 'f>(&'a mut BoundsPainter<'f>);

impl OutlinePen for PointSink<'_, '_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.add(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.add(x, y);
    }
    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.0.add(cx0, cy0);
        self.0.add(x, y);
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.0.add(cx0, cy0);
        self.0.add(cx1, cy1);
        self.0.add(x, y);
    }
    fn close(&mut self) {}
}

impl ColorPainter for BoundsPainter<'_> {
    fn push_transform(&mut self, transform: Transform) {
        let top = self.stack.last().copied().unwrap_or_default();
        self.stack.push(concat(&top, &transform));
    }
    fn pop_transform(&mut self) {
        self.stack.pop();
    }
    fn push_clip_glyph(&mut self, glyph_id: GlyphId) {
        let face = self.face;
        let font = face.font_ref();
        if let Some(outline) = font.outline_glyphs().get(glyph_id) {
            let settings = DrawSettings::unhinted(Size::unscaled(), face.location());
            let _ = outline.draw(settings, &mut PointSink(self));
        }
    }
    fn push_clip_box(&mut self, clip_box: BoundingBox) {
        for (x, y) in [
            (clip_box.x_min, clip_box.y_min),
            (clip_box.x_max, clip_box.y_max),
            (clip_box.x_min, clip_box.y_max),
            (clip_box.x_max, clip_box.y_min),
        ] {
            self.add(x, y);
        }
    }
    fn pop_clip(&mut self) {}
    fn fill(&mut self, _brush: Brush<'_>) {}
    fn push_layer(&mut self, _composite_mode: CompositeMode) {}
}

/// Paints into float premultiplied RGBA layers.
struct Painter<'f> {
    face: &'f Face,
    w: usize,
    h: usize,
    palette: Vec<[f32; 4]>,
    transforms: Vec<Transform>,
    /// Effective clip coverage (product of every pushed clip).
    clips: Vec<Vec<f32>>,
    layers: Vec<Vec<[f32; 4]>>,
    modes: Vec<CompositeMode>,
    error: Option<String>,
}

/// Collects path commands in device pixels.
struct DevicePen {
    t: Transform,
    cmds: Vec<Command>,
}

impl DevicePen {
    fn pt(&self, x: f32, y: f32) -> Point {
        let (x, y) = apply(&self.t, x, y);
        Point::new(x, y)
    }
}

impl OutlinePen for DevicePen {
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

impl Painter<'_> {
    fn transform(&self) -> Transform {
        self.transforms.last().copied().unwrap_or_default()
    }

    fn push_mask(&mut self, cmds: &[Command]) {
        let mut buf = vec![0u8; self.w * self.h];
        if !cmds.is_empty() {
            Mask::new(cmds)
                .size(self.w as u32, self.h as u32)
                .offset(Vector::ZERO)
                .render_into(&mut buf, None);
        }
        let parent = self.clips.last().cloned().unwrap_or_default();
        let clip = parent
            .iter()
            .zip(buf)
            .map(|(p, v)| p * f32::from(v) / 255.0)
            .collect();
        self.clips.push(clip);
    }

    fn colour(&self, palette_index: u16, alpha: f32) -> [f32; 4] {
        // 0xFFFF is the text colour, which a pre-coloured bitmap cannot
        // follow; it is drawn opaque white (our choice).
        let [r, g, b, a] = self
            .palette
            .get(usize::from(palette_index))
            .copied()
            .unwrap_or([1.0, 1.0, 1.0, 1.0]);
        let a = (a * alpha).clamp(0.0, 1.0);
        [r * a, g * a, b * a, a]
    }

    fn stop_colour(&self, stops: &[ColorStop], extend: Extend, t: f32) -> [f32; 4] {
        let t = match extend {
            Extend::Repeat => t - t.floor(),
            Extend::Reflect => {
                let m = t - 2.0 * (t / 2.0).floor();
                if m > 1.0 { 2.0 - m } else { m }
            }
            _ => t.clamp(0.0, 1.0),
        };
        let Some(first) = stops.first() else {
            return [0.0; 4];
        };
        if t <= first.offset {
            return self.colour(first.palette_index, first.alpha);
        }
        for pair in stops.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if t <= b.offset {
                let span = b.offset - a.offset;
                let f = if span > 0.0 {
                    (t - a.offset) / span
                } else {
                    1.0
                };
                let ca = self.colour(a.palette_index, a.alpha);
                let cb = self.colour(b.palette_index, b.alpha);
                return [0, 1, 2, 3].map(|i| ca[i] + (cb[i] - ca[i]) * f);
            }
        }
        let last = stops[stops.len() - 1];
        self.colour(last.palette_index, last.alpha)
    }

    /// The brush colour at a point in brush (font) space.
    fn sample(&self, brush: &Brush<'_>, x: f32, y: f32) -> [f32; 4] {
        match brush {
            Brush::Solid {
                palette_index,
                alpha,
            } => self.colour(*palette_index, *alpha),
            Brush::LinearGradient {
                p0,
                p1,
                color_stops,
                extend,
            } => {
                let (dx, dy) = (p1.x - p0.x, p1.y - p0.y);
                let len2 = dx * dx + dy * dy;
                let t = if len2 > 0.0 {
                    ((x - p0.x) * dx + (y - p0.y) * dy) / len2
                } else {
                    0.0
                };
                self.stop_colour(color_stops, *extend, t)
            }
            Brush::RadialGradient {
                c0,
                r0,
                c1,
                r1,
                color_stops,
                extend,
            } => match radial_t(*c0, *r0, *c1, *r1, x, y) {
                Some(t) => self.stop_colour(color_stops, *extend, t),
                None => [0.0; 4],
            },
            Brush::SweepGradient {
                c0,
                start_angle,
                end_angle,
                color_stops,
                extend,
            } => {
                // Clockwise degrees in font space, as skrifa normalises them.
                let ccw = atan2_deg(y - c0.y, x - c0.x);
                let cw = if ccw > 0.0 { 360.0 - ccw } else { -ccw };
                let span = end_angle - start_angle;
                let t = if span != 0.0 {
                    (cw - start_angle) / span
                } else {
                    0.0
                };
                self.stop_colour(color_stops, *extend, t)
            }
        }
    }
}

/// The largest `t` of the two-point conical gradient through (x, y) whose
/// radius is not negative.
fn radial_t(
    c0: skrifa::raw::types::Point<f32>,
    r0: f32,
    c1: skrifa::raw::types::Point<f32>,
    r1: f32,
    x: f32,
    y: f32,
) -> Option<f32> {
    let (cdx, cdy, dr) = (c1.x - c0.x, c1.y - c0.y, r1 - r0);
    let (pdx, pdy) = (x - c0.x, y - c0.y);
    let a = cdx * cdx + cdy * cdy - dr * dr;
    let b = pdx * cdx + pdy * cdy + r0 * dr;
    let c = pdx * pdx + pdy * pdy - r0 * r0;
    let ok = |t: f32| r0 + t * dr >= 0.0;
    if a.abs() < 1e-6 {
        if b == 0.0 {
            return None;
        }
        let t = c / (2.0 * b);
        return ok(t).then_some(t);
    }
    let disc = b * b - a * c;
    if disc < 0.0 {
        return None;
    }
    let root = disc.sqrt();
    let (t1, t2) = ((b + root) / a, (b - root) / a);
    let (hi, lo) = if t1 > t2 { (t1, t2) } else { (t2, t1) };
    if ok(hi) {
        Some(hi)
    } else if ok(lo) {
        Some(lo)
    } else {
        None
    }
}

/// `atan2(y, x)` in degrees in (-180, 180], from a fixed polynomial (error
/// below 0.01°), so the result is the same on every platform.
fn atan2_deg(y: f32, x: f32) -> f32 {
    if x == 0.0 && y == 0.0 {
        return 0.0;
    }
    let (ax, ay) = (x.abs(), y.abs());
    let (num, den, swap) = if ay > ax {
        (ax, ay, true)
    } else {
        (ay, ax, false)
    };
    let z = num / den;
    // atan(z) for z in [0, 1], minimax polynomial.
    let z2 = z * z;
    let mut a = z
        * (0.999_866_f32
            + z2 * (-0.330_299_5 + z2 * (0.180_141 + z2 * (-0.085_133 + z2 * 0.020_835_1))));
    if swap {
        a = std::f32::consts::FRAC_PI_2 - a;
    }
    if x < 0.0 {
        a = std::f32::consts::PI - a;
    }
    if y < 0.0 {
        a = -a;
    }
    a * (180.0 / std::f32::consts::PI)
}

/// Porter-Duff compositing of premultiplied `src` onto `dst`; `None` for a
/// blend mode we do not implement.
fn composite(mode: CompositeMode, src: [f32; 4], dst: [f32; 4]) -> Option<[f32; 4]> {
    let (sa, da) = (src[3], dst[3]);
    let f = |fs: f32, fd: f32| [0, 1, 2, 3].map(|i| src[i] * fs + dst[i] * fd);
    Some(match mode {
        CompositeMode::Clear => [0.0; 4],
        CompositeMode::Src => src,
        CompositeMode::Dest => dst,
        CompositeMode::SrcOver => f(1.0, 1.0 - sa),
        CompositeMode::DestOver => f(1.0 - da, 1.0),
        CompositeMode::SrcIn => f(da, 0.0),
        CompositeMode::DestIn => f(0.0, sa),
        CompositeMode::SrcOut => f(1.0 - da, 0.0),
        CompositeMode::DestOut => f(0.0, 1.0 - sa),
        CompositeMode::SrcAtop => f(da, 1.0 - sa),
        CompositeMode::DestAtop => f(1.0 - da, sa),
        CompositeMode::Xor => f(1.0 - da, 1.0 - sa),
        CompositeMode::Plus => [0, 1, 2, 3].map(|i| (src[i] + dst[i]).min(1.0)),
        _ => return None,
    })
}

impl ColorPainter for Painter<'_> {
    fn push_transform(&mut self, transform: Transform) {
        let top = self.transform();
        self.transforms.push(concat(&top, &transform));
    }

    fn pop_transform(&mut self) {
        if self.transforms.len() > 1 {
            self.transforms.pop();
        }
    }

    fn push_clip_glyph(&mut self, glyph_id: GlyphId) {
        let face = self.face;
        let font = face.font_ref();
        let mut pen = DevicePen {
            t: self.transform(),
            cmds: Vec::new(),
        };
        if let Some(outline) = font.outline_glyphs().get(glyph_id) {
            let settings = DrawSettings::unhinted(Size::unscaled(), face.location());
            if outline.draw(settings, &mut pen).is_err() {
                self.error = Some("clip glyph outline failed".into());
            }
        }
        let cmds = pen.cmds;
        self.push_mask(&cmds);
    }

    fn push_clip_box(&mut self, b: BoundingBox) {
        let pen = DevicePen {
            t: self.transform(),
            cmds: Vec::new(),
        };
        let cmds = [
            Command::MoveTo(pen.pt(b.x_min, b.y_min)),
            Command::LineTo(pen.pt(b.x_max, b.y_min)),
            Command::LineTo(pen.pt(b.x_max, b.y_max)),
            Command::LineTo(pen.pt(b.x_min, b.y_max)),
            Command::Close,
        ];
        self.push_mask(&cmds);
    }

    fn pop_clip(&mut self) {
        if self.clips.len() > 1 {
            self.clips.pop();
        }
    }

    fn fill(&mut self, brush: Brush<'_>) {
        let Some(inv) = invert(&self.transform()) else {
            return;
        };
        let clip = self.clips.last().cloned().unwrap_or_default();
        let mut layer = self.layers.pop().unwrap_or_default();
        for y in 0..self.h {
            for x in 0..self.w {
                let i = y * self.w + x;
                let cov = clip[i];
                if cov <= 0.0 {
                    continue;
                }
                let (fx, fy) = apply(&inv, x as f32 + 0.5, y as f32 + 0.5);
                let c = self.sample(&brush, fx, fy).map(|v| v * cov);
                let d = layer[i];
                layer[i] = [0, 1, 2, 3].map(|k| c[k] + d[k] * (1.0 - c[3]));
            }
        }
        self.layers.push(layer);
    }

    fn push_layer(&mut self, composite_mode: CompositeMode) {
        if composite(composite_mode, [0.0; 4], [0.0; 4]).is_none() {
            self.error = Some(format!("composite mode {composite_mode:?} not supported"));
        }
        self.modes.push(composite_mode);
        self.layers.push(vec![[0.0; 4]; self.w * self.h]);
    }

    fn pop_layer(&mut self) {
        let mode = self.modes.pop().unwrap_or(CompositeMode::SrcOver);
        if self.layers.len() < 2 {
            return;
        }
        let src = self.layers.pop().unwrap_or_default();
        let dst = self.layers.last_mut().expect("checked above");
        for (d, s) in dst.iter_mut().zip(src) {
            match composite(mode, s, *d) {
                Some(c) => *d = c,
                None => self.error = Some(format!("composite mode {mode:?} not supported")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atan2_matches_std_closely() {
        for i in 0..360 {
            let a = (i as f32).to_radians();
            let (y, x) = (a.sin() * 3.0, a.cos() * 3.0);
            let ours = atan2_deg(y, x);
            let std = y.atan2(x).to_degrees();
            let diff = (ours - std).abs();
            assert!(
                diff < 0.02 || (diff - 360.0).abs() < 0.02,
                "{i}: {ours} vs {std}"
            );
        }
    }

    #[test]
    fn porter_duff() {
        let red = [1.0, 0.0, 0.0, 1.0];
        let half_blue = [0.0, 0.0, 0.5, 0.5];
        assert_eq!(
            composite(CompositeMode::SrcOver, half_blue, red),
            Some([0.5, 0.0, 0.5, 1.0])
        );
        assert_eq!(
            composite(CompositeMode::DestIn, half_blue, red),
            Some([0.5, 0.0, 0.0, 0.5])
        );
        assert_eq!(composite(CompositeMode::Multiply, half_blue, red), None);
    }

    #[test]
    fn radial_concentric() {
        let c = skrifa::raw::types::Point::new(0.0, 0.0);
        let t = radial_t(c, 0.0, c, 10.0, 5.0, 0.0).unwrap();
        assert!((t - 0.5).abs() < 1e-5);
    }
}
