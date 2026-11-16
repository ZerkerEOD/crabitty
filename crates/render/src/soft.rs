//! The CPU reference backend.
//!
//! It draws a [`Frame`] into an RGBA image with exactly the semantics the
//! WGSL shaders implement (`crates/render/shaders/terminal.wgsl`). It is
//! deterministic on every platform, so image goldens produced with it are
//! byte-exact in Linux and Windows CI. The GL and wgpu backends are compared
//! against it with a tolerance (renderer spec section 13.2).
//!
//! # Semantics (shared with the shader; renderer spec section 5.6)
//!
//! All arithmetic is IEEE-754 `f32` with operations in the order written
//! here, so results are identical on every platform (Rust never contracts
//! `a * b + c` into a fused multiply-add, and only `+ - * /`, `floor`,
//! `abs`, `min`/`max` and `sqrt` are used, all of which are correctly
//! rounded; no `sin` or other libm functions).
//!
//! - **Pixels.** Pixel `(i, j)` (top-left origin) is sampled at its centre
//!   `(i + 0.5, j + 0.5)`. For an instance with rectangle `x, y, w, h` the
//!   local position is `p = centre - (x, y)`; the pixel is inside when
//!   `0 <= p.x < w` and `0 <= p.y < h`. There is no edge anti-aliasing.
//! - **Rectangles** have a coverage `cov` in `[0, 1]` by kind:
//!   - `Solid`: 1.
//!   - `Hollow`: 1 when `p.x < t`, `p.y < t`, `p.x >= w - t` or
//!     `p.y >= h - t` with `t = max(param[0], 1)`, else 0.
//!   - `Dotted`: with `d = max(param[0], 1)`, 1 when
//!     `p.x - floor(p.x / (2d)) * 2d < d`.
//!   - `Dashed`: with `L = max(param[1], 1)` and period `1.5 L`, 1 when
//!     `p.x - floor(p.x / 1.5L) * 1.5L < L`.
//!   - `Curly`: `t = max(param[0], 1)`, period `P = max(param[1], 2)`,
//!     amplitude `A = max((h - t) / 2, 0)`. With `u = fract(p.x / P)`, the
//!     wave is `s = 4v(1 - v)` for `u < 0.5` (`v = 2u`) and `-4v(1 - v)`
//!     otherwise (`v = 2u - 1`): two parabolas approximating `sin(2πu)`.
//!     Centre line `yc = h/2 - A·s`, slope `k = -A·ds/dx` with
//!     `ds/dx = ±8(1 - 2v)/P`; distance `d = |p.y - yc| / sqrt(1 + k²)`;
//!     `cov = clamp(t/2 + 0.5 - d, 0, 1)` (a one-pixel anti-aliased
//!     stroke of thickness `t`).
//!   - Any other kind: nothing.
//! - **Glyphs** sample the texel
//!   `uv.xy + min(floor(p * uv.zw / rect.zw), uv.zw - 1)` (nearest; a
//!   destination larger than the source stretches it, as for double-width
//!   rows). A texel reads as `textureLoad` returns it: a `Mask8` texel `r`
//!   as `(r, 0, 0, 255)`, an `Rgba8Premul` texel as stored. Instances with
//!   `format == 1` (colour) give `texel * (color.a / 255)`; any other
//!   format is a mask with `cov = texel.r / 255` and gives `color * cov`.
//! - **Images** (inline images) sample bilinearly between texel centres:
//!   with `t = uv.xy + p * uv.zw / rect.zw` (continuous texel position) and
//!   `s = t - 0.5`, `i0 = floor(s)`, `f = s - i0`; the four texels
//!   `i0 + (0|1, 0|1)` are each clamped per axis to `[lo, hi]` with
//!   `lo = floor(uv.xy)` and `hi = -floor(-(uv.xy + uv.zw)) - 1` (the texels
//!   the source rectangle touches; the renderer keeps them inside the
//!   texture); with unit texels `c00, c10, c01, c11`,
//!   `top = c00 + (c10 - c00) * f.x`, `bottom = c01 + (c11 - c01) * f.x`,
//!   `c = top + (bottom - top) * f.y`, and the source is `c * alpha`.
//!   Instances with `uv.z <= 0` or `uv.w <= 0` draw nothing.
//! - **Blending** is `ONE, ONE_MINUS_SRC_ALPHA` on premultiplied sRGB values
//!   (no linear-light conversion, spec section 7.4): with every channel as
//!   `c / 255`, `out = src + dst * (1 - src.a)`, stored as
//!   `floor(out * 255 + 0.5)` clamped to `0..=255`.
//! - **Order.** The target is cleared to `Frame::clear` (no blending). Image
//!   textures are freed, created and uploaded (`image_frees`,
//!   `image_textures`, `image_uploads`). Then each pass in order:
//!   `images_under`; `below` in instance order; `images_mid`; `glyphs`
//!   grouped by atlas page in ascending page order, instance order within a
//!   page (the GPU backends issue one draw per page); `above` in instance
//!   order; `images_over`. Image slices are drawn in instance order.
//! - **Draw calls** (counted in [`FrameStats`] as the GPU backends issue
//!   them): per pass, one per run of consecutive instances with the same
//!   texture in each image slice, one for a non-empty `below`, one per
//!   distinct glyph page, one for a non-empty `above`.
//! - **Validation.** Pages must be numbered without gaps and be at most
//!   4096 texels on a side; uploads and glyph texel rectangles must lie
//!   within an existing page and uploads must carry exactly
//!   `w * h * bytes_per_texel` bytes. Image textures must be 1 to 4096
//!   texels on a side and created once per id, uploads must carry exactly
//!   `w * h * 4` bytes, and image instances must name an existing texture
//!   with a finite source rectangle inside it. Violations return
//!   [`BackendError::Device`] before anything is drawn. Instances with a
//!   non-finite coordinate are skipped.

use std::collections::BTreeMap;

use crate::{
    AtlasFormat, Backend, BackendCaps, BackendError, Frame, FrameStats, GlyphInstance,
    ImageInstance, RectInstance,
};

#[cfg(test)]
use crate::{AtlasPageDesc, AtlasUpload, ImageTextureDesc, ImageUpload, Pass, RectKind};

#[cfg(test)]
pub(crate) mod scenes;
#[cfg(test)]
mod tests;

/// Largest atlas page edge the soft backend accepts.
const MAX_TEXTURE: u32 = 4096;

/// An RGBA8 image, premultiplied sRGB, rows top to bottom.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Image {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes.
    pub pixels: Vec<u8>,
}

impl Image {
    /// A transparent image.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; width as usize * height as usize * 4],
        }
    }
}

#[derive(Clone, Debug)]
struct Page {
    format: AtlasFormat,
    width: u32,
    height: u32,
    texels: Vec<u8>,
}

#[derive(Clone, Debug)]
struct ImageTexture {
    width: u32,
    height: u32,
    texels: Vec<u8>,
}

/// The CPU backend. Keeps its own copy of every atlas page and image
/// texture.
#[derive(Debug, Default)]
pub struct SoftBackend {
    pages: Vec<Page>,
    images: BTreeMap<u32, ImageTexture>,
}

impl SoftBackend {
    /// A backend with no pages.
    pub fn new() -> Self {
        Self::default()
    }

    fn apply_atlas(&mut self, frame: &Frame<'_>) -> Result<u64, BackendError> {
        if frame.reset_atlas {
            self.pages.clear();
        }
        for desc in frame.new_pages {
            if usize::from(desc.page) != self.pages.len() {
                return Err(BackendError::Device(format!(
                    "atlas page {} created out of order (next is {})",
                    desc.page,
                    self.pages.len()
                )));
            }
            let (w, h) = (u32::from(desc.width), u32::from(desc.height));
            if w == 0 || h == 0 || w > MAX_TEXTURE || h > MAX_TEXTURE {
                return Err(BackendError::Device(format!(
                    "atlas page {} has invalid size {w}x{h}",
                    desc.page
                )));
            }
            self.pages.push(Page {
                format: desc.format,
                width: w,
                height: h,
                texels: vec![0; w as usize * h as usize * desc.format.bytes_per_texel()],
            });
        }
        let mut bytes = 0u64;
        for up in frame.uploads {
            let page = self.pages.get_mut(usize::from(up.page)).ok_or_else(|| {
                BackendError::Device(format!("upload to missing atlas page {}", up.page))
            })?;
            let [x, y, w, h] = up.rect.map(u32::from);
            let bpt = page.format.bytes_per_texel();
            if x + w > page.width || y + h > page.height {
                return Err(BackendError::Device(format!(
                    "upload {:?} outside atlas page {} ({}x{})",
                    up.rect, up.page, page.width, page.height
                )));
            }
            let row = w as usize * bpt;
            if up.data.len() != row * h as usize {
                return Err(BackendError::Device(format!(
                    "upload {:?} carries {} bytes, expected {}",
                    up.rect,
                    up.data.len(),
                    row * h as usize
                )));
            }
            let stride = page.width as usize * bpt;
            for (r, src) in up
                .data
                .chunks_exact(row.max(1))
                .enumerate()
                .take(h as usize)
            {
                let start = (y as usize + r) * stride + x as usize * bpt;
                page.texels[start..start + row].copy_from_slice(src);
            }
            bytes += up.data.len() as u64;
        }
        Ok(bytes)
    }

    /// Validates and applies the image texture changes (module docs),
    /// returning the uploaded bytes. An invalid frame changes nothing.
    fn apply_images(&mut self, frame: &Frame<'_>) -> Result<u64, BackendError> {
        let mut sizes: BTreeMap<u32, (u32, u32)> = self
            .images
            .iter()
            .map(|(k, t)| (*k, (t.width, t.height)))
            .collect();
        validate_images(frame, &mut sizes, MAX_TEXTURE)?;
        for id in frame.image_frees {
            self.images.remove(id);
        }
        for d in frame.image_textures {
            self.images.insert(
                d.id,
                ImageTexture {
                    width: d.width,
                    height: d.height,
                    texels: vec![0; d.width as usize * d.height as usize * 4],
                },
            );
        }
        let mut bytes = 0;
        for u in frame.image_uploads {
            if let Some(t) = self.images.get_mut(&u.id) {
                t.texels.copy_from_slice(u.data);
                bytes += u.data.len() as u64;
            }
        }
        Ok(bytes)
    }

    fn check_glyphs(&self, frame: &Frame<'_>) -> Result<(), BackendError> {
        for g in frame.passes.iter().flat_map(|p| p.glyphs) {
            let page = self.pages.get(usize::from(g.page)).ok_or_else(|| {
                BackendError::Device(format!("glyph on missing atlas page {}", g.page))
            })?;
            let [x, y, w, h] = g.uv.map(u32::from);
            if x + w > page.width || y + h > page.height {
                return Err(BackendError::Device(format!(
                    "glyph texels {:?} outside atlas page {}",
                    g.uv, g.page
                )));
            }
        }
        Ok(())
    }
}

/// Distinct glyph pages of a pass, ascending.
fn pages_used(glyphs: &[GlyphInstance]) -> Vec<u16> {
    let mut pages: Vec<u16> = glyphs.iter().map(|g| g.page).collect();
    pages.sort_unstable();
    pages.dedup();
    pages
}

/// Checks a frame's image changes and instances against the textures
/// `sizes` (id to width and height) holds, updating it to the state after
/// the frees and creates. Shared by every backend so all three refuse the
/// same frames (module docs, "Validation").
pub fn validate_images(
    frame: &Frame<'_>,
    sizes: &mut BTreeMap<u32, (u32, u32)>,
    max_size: u32,
) -> Result<(), BackendError> {
    let err = |m: String| Err(BackendError::Device(m));
    let limit = max_size.min(MAX_TEXTURE);
    for id in frame.image_frees {
        sizes.remove(id);
    }
    for d in frame.image_textures {
        if d.width == 0 || d.height == 0 || d.width > limit || d.height > limit {
            return err(format!(
                "image texture {} has invalid size {}x{}",
                d.id, d.width, d.height
            ));
        }
        if sizes.insert(d.id, (d.width, d.height)).is_some() {
            return err(format!("image texture {} created twice", d.id));
        }
    }
    for u in frame.image_uploads {
        let Some(&(w, h)) = sizes.get(&u.id) else {
            return err(format!("upload to missing image texture {}", u.id));
        };
        if u.data.len() != w as usize * h as usize * 4 {
            return err(format!(
                "image upload {} carries {} bytes, expected {}",
                u.id,
                u.data.len(),
                w as usize * h as usize * 4
            ));
        }
    }
    for p in frame.passes {
        for i in p
            .images_under
            .iter()
            .chain(p.images_mid)
            .chain(p.images_over)
        {
            let Some(&(w, h)) = sizes.get(&i.texture) else {
                return err(format!("image on missing texture {}", i.texture));
            };
            let [x, y, uw, vh] = i.uv;
            if !finite(i.uv) || x < 0.0 || y < 0.0 || x + uw > w as f32 || y + vh > h as f32 {
                return err(format!(
                    "image texels {:?} outside texture {}",
                    i.uv, i.texture
                ));
            }
        }
    }
    Ok(())
}

/// Runs of consecutive image instances with the same texture: one draw
/// each on the GPU backends.
pub fn image_runs(images: &[ImageInstance]) -> u32 {
    let mut n = 0;
    let mut last = None;
    for i in images {
        if last != Some(i.texture) {
            n += 1;
            last = Some(i.texture);
        }
    }
    n
}

/// Draw calls a GPU backend issues for `frame` (see the module docs).
fn count_draw_calls(frame: &Frame<'_>) -> u32 {
    frame
        .passes
        .iter()
        .map(|p| {
            image_runs(p.images_under)
                + u32::from(!p.below.is_empty())
                + image_runs(p.images_mid)
                + pages_used(p.glyphs).len() as u32
                + u32::from(!p.above.is_empty())
                + image_runs(p.images_over)
        })
        .sum()
}

/// `floor(x * 255 + 0.5)` clamped to a byte.
fn quantize(x: f32) -> u8 {
    (x * 255.0 + 0.5).floor().clamp(0.0, 255.0) as u8
}

/// `ONE, ONE_MINUS_SRC_ALPHA` of `src` (unit floats) over `dst` (bytes).
fn blend(dst: &mut [u8], src: [f32; 4]) {
    let inv = 1.0 - src[3];
    for (d, s) in dst.iter_mut().zip(src) {
        let out = s + (f32::from(*d) / 255.0) * inv;
        *d = quantize(out);
    }
}

fn unit(c: [u8; 4]) -> [f32; 4] {
    c.map(|v| f32::from(v) / 255.0)
}

/// Pixel range `[lo, hi)` whose centres may fall in `[pos, pos + len)`,
/// clipped to `[0, limit)`.
fn span(pos: f32, len: f32, limit: u32) -> (u32, u32) {
    let lo = (pos - 1.0).floor().max(0.0);
    let hi = (pos + len + 1.0).ceil().min(limit as f32);
    if hi <= lo {
        return (0, 0);
    }
    (lo as u32, hi as u32)
}

/// Coverage of a pattern at local position `(px, py)` inside a `w` by `h`
/// rectangle (module docs). The caller has checked the bounds.
fn rect_coverage(kind: u32, px: f32, py: f32, w: f32, h: f32, param: [f32; 2]) -> f32 {
    match kind {
        0 => 1.0,
        1 => {
            let t = param[0].max(1.0);
            if px < t || py < t || px >= w - t || py >= h - t {
                1.0
            } else {
                0.0
            }
        }
        2 => {
            let t = param[0].max(1.0);
            let period = param[1].max(2.0);
            let amp = ((h - t) * 0.5).max(0.0);
            let q = px / period;
            let u = q - q.floor();
            let (s, ds) = if u < 0.5 {
                let v = u * 2.0;
                (4.0 * v * (1.0 - v), 8.0 * (1.0 - 2.0 * v) / period)
            } else {
                let v = u * 2.0 - 1.0;
                (-(4.0 * v * (1.0 - v)), -(8.0 * (1.0 - 2.0 * v) / period))
            };
            let yc = h * 0.5 - amp * s;
            let k = -(amp * ds);
            let d = (py - yc).abs() / (1.0 + k * k).sqrt();
            (t * 0.5 + 0.5 - d).clamp(0.0, 1.0)
        }
        3 => {
            let d = param[0].max(1.0);
            let period = d * 2.0;
            let m = px - (px / period).floor() * period;
            if m < d { 1.0 } else { 0.0 }
        }
        4 => {
            let len = param[1].max(1.0);
            let period = len * 1.5;
            let m = px - (px / period).floor() * period;
            if m < len { 1.0 } else { 0.0 }
        }
        _ => 0.0,
    }
}

fn finite(v: [f32; 4]) -> bool {
    v.iter().all(|c| c.is_finite())
}

fn draw_rects(img: &mut Image, rects: &[RectInstance]) {
    for r in rects {
        if !finite(r.rect) || !r.param.iter().all(|p| p.is_finite()) {
            continue;
        }
        let [x, y, w, h] = r.rect;
        let color = unit(r.color);
        let (x0, x1) = span(x, w, img.width);
        let (y0, y1) = span(y, h, img.height);
        for j in y0..y1 {
            let py = (j as f32 + 0.5) - y;
            if !(py >= 0.0 && py < h) {
                continue;
            }
            for i in x0..x1 {
                let px = (i as f32 + 0.5) - x;
                if !(px >= 0.0 && px < w) {
                    continue;
                }
                let cov = rect_coverage(r.kind, px, py, w, h, r.param);
                if cov <= 0.0 {
                    continue;
                }
                let at = ((j * img.width + i) * 4) as usize;
                blend(&mut img.pixels[at..at + 4], color.map(|c| c * cov));
            }
        }
    }
}

fn draw_glyphs(img: &mut Image, page_no: u16, page: &Page, glyphs: &[GlyphInstance]) {
    let bpt = page.format.bytes_per_texel();
    for g in glyphs.iter().filter(|g| g.page == page_no) {
        if !finite(g.rect) {
            continue;
        }
        let [x, y, w, h] = g.rect;
        let [u0, v0, uw, vh] = g.uv.map(f32::from);
        if uw == 0.0 || vh == 0.0 {
            continue;
        }
        let color = unit(g.color);
        let (x0, x1) = span(x, w, img.width);
        let (y0, y1) = span(y, h, img.height);
        for j in y0..y1 {
            let py = (j as f32 + 0.5) - y;
            if !(py >= 0.0 && py < h) {
                continue;
            }
            let ty = v0 + (py * vh / h).floor().min(vh - 1.0);
            for i in x0..x1 {
                let px = (i as f32 + 0.5) - x;
                if !(px >= 0.0 && px < w) {
                    continue;
                }
                let tx = u0 + (px * uw / w).floor().min(uw - 1.0);
                let t = (ty as usize * page.width as usize + tx as usize) * bpt;
                // What `textureLoad` returns: R8 reads as (r, 0, 0, 1).
                let texel = match page.format {
                    AtlasFormat::Mask8 => [f32::from(page.texels[t]) / 255.0, 0.0, 0.0, 1.0],
                    AtlasFormat::Rgba8Premul => {
                        [0, 1, 2, 3].map(|c| f32::from(page.texels[t + c]) / 255.0)
                    }
                };
                let src = if g.format == 1 {
                    texel.map(|c| c * color[3])
                } else {
                    color.map(|c| c * texel[0])
                };
                let at = ((j * img.width + i) * 4) as usize;
                blend(&mut img.pixels[at..at + 4], src);
            }
        }
    }
}

fn draw_images(img: &mut Image, textures: &BTreeMap<u32, ImageTexture>, images: &[ImageInstance]) {
    for inst in images {
        let Some(tex) = textures.get(&inst.texture) else {
            continue;
        };
        if !finite(inst.rect) || !finite(inst.uv) || !inst.alpha.is_finite() {
            continue;
        }
        let [x, y, w, h] = inst.rect;
        let [u0, v0, uw, vh] = inst.uv;
        if uw <= 0.0 || vh <= 0.0 {
            continue;
        }
        // Texels the source rectangle touches.
        let lo = [u0.floor(), v0.floor()];
        let hi = [-(-(u0 + uw)).floor() - 1.0, -(-(v0 + vh)).floor() - 1.0];
        let alpha = inst.alpha;
        let fetch = |tx: f32, ty: f32| -> [f32; 4] {
            let at = (ty as usize * tex.width as usize + tx as usize) * 4;
            [0, 1, 2, 3].map(|c| f32::from(tex.texels[at + c]) / 255.0)
        };
        let (x0, x1) = span(x, w, img.width);
        let (y0, y1) = span(y, h, img.height);
        for j in y0..y1 {
            let py = (j as f32 + 0.5) - y;
            if !(py >= 0.0 && py < h) {
                continue;
            }
            let sy = (v0 + py * vh / h) - 0.5;
            let iy = sy.floor();
            let fy = sy - iy;
            let ya = iy.max(lo[1]).min(hi[1]);
            let yb = (iy + 1.0).max(lo[1]).min(hi[1]);
            for i in x0..x1 {
                let px = (i as f32 + 0.5) - x;
                if !(px >= 0.0 && px < w) {
                    continue;
                }
                let sx = (u0 + px * uw / w) - 0.5;
                let ix = sx.floor();
                let fx = sx - ix;
                let xa = ix.max(lo[0]).min(hi[0]);
                let xb = (ix + 1.0).max(lo[0]).min(hi[0]);
                let (c00, c10) = (fetch(xa, ya), fetch(xb, ya));
                let (c01, c11) = (fetch(xa, yb), fetch(xb, yb));
                let mut src = [0.0f32; 4];
                for c in 0..4 {
                    let top = c00[c] + (c10[c] - c00[c]) * fx;
                    let bottom = c01[c] + (c11[c] - c01[c]) * fx;
                    src[c] = (top + (bottom - top) * fy) * alpha;
                }
                let at = ((j * img.width + i) * 4) as usize;
                blend(&mut img.pixels[at..at + 4], src);
            }
        }
    }
}

impl Backend for SoftBackend {
    /// The image is resized to `Frame::size` when it differs.
    type Target<'t> = &'t mut Image;

    fn caps(&self) -> BackendCaps {
        BackendCaps {
            max_texture_size: MAX_TEXTURE,
            transparent: true,
        }
    }

    fn draw(&mut self, frame: &Frame<'_>, target: &mut Image) -> Result<FrameStats, BackendError> {
        let upload_bytes = self.apply_atlas(frame)?;
        self.check_glyphs(frame)?;
        let upload_bytes = upload_bytes + self.apply_images(frame)?;

        let [w, h] = frame.size;
        if (target.width, target.height) != (w, h) {
            *target = Image::new(w, h);
        }
        for px in target.pixels.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&frame.clear);
        }
        for pass in frame.passes {
            draw_images(target, &self.images, pass.images_under);
            draw_rects(target, pass.below);
            draw_images(target, &self.images, pass.images_mid);
            for page_no in pages_used(pass.glyphs) {
                let page = &self.pages[usize::from(page_no)];
                draw_glyphs(target, page_no, page, pass.glyphs);
            }
            draw_rects(target, pass.above);
            draw_images(target, &self.images, pass.images_over);
        }
        Ok(FrameStats {
            draw_calls: count_draw_calls(frame),
            upload_bytes,
        })
    }

    fn reset(&mut self) {
        self.pages.clear();
        self.images.clear();
    }
}
