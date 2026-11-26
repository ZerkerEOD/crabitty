//! Inline images in the renderer (`docs/specs/inline-images.md` section 8):
//! capture of placements under the pane lock, layout into clipped quads,
//! and the GPU texture cache (mip levels, budgets, eviction).

use std::sync::Arc;

use crabitty_vt_core::Terminal;
use crabitty_vt_core::graphics::{ImageKey, ImagePixels};

use crate::{ImageInstance, ImageTextureDesc, ViewKey};

/// Bytes of image textures a renderer keeps on the GPU (spec 8.4).
pub const IMAGE_TEXTURE_BUDGET: u64 = 256 << 20;

/// Texel bytes uploaded per frame at most (spec 8.4); an image that does
/// not fit waits for a later frame.
pub const IMAGE_UPLOAD_BUDGET: u64 = 32 << 20;

/// Frames a texture may go unused before it is freed.
pub const IMAGE_TEXTURE_IDLE_FRAMES: u64 = 120;

/// Largest image texture edge (the soft backend's and the atlas' limit).
const MAX_IMAGE_TEXTURE: u32 = 4096;

/// A placement as captured for one view.
#[derive(Clone, Debug)]
pub(crate) struct Captured {
    key: ImageKey,
    pixels: Arc<dyn ImagePixels>,
    image_id: u32,
    seq: u64,
    z: i32,
    /// Viewport row of the anchor cell (may be negative or past the end).
    vrow: i64,
    col: u16,
    /// Visible viewport rows `[top, end)`, inside `0..rows`.
    vis: (i64, i64),
    dest: [u32; 4],
    cell: (u16, u16),
    src: [u32; 4],
}

impl PartialEq for Captured {
    fn eq(&self, o: &Self) -> bool {
        self.key == o.key
            && Arc::ptr_eq(&self.pixels, &o.pixels)
            && (
                self.image_id,
                self.seq,
                self.z,
                self.vrow,
                self.col,
                self.vis,
            ) == (o.image_id, o.seq, o.z, o.vrow, o.col, o.vis)
            && (self.dest, self.cell, self.src) == (o.dest, o.cell, o.src)
    }
}

/// The images of one view.
#[derive(Clone, Debug, Default)]
pub(crate) struct ViewImages {
    pub list: Vec<Captured>,
    /// Engine graphics generation at the last capture.
    generation: Option<u64>,
}

impl ViewImages {
    /// Re-reads the active screen's placements when anything they depend
    /// on may have changed (`force`: rows were captured, the scroll position
    /// or size changed). Returns whether the list changed.
    pub(crate) fn capture(&mut self, term: &Terminal, scroll_back: usize, force: bool) -> bool {
        let generation = term.graphics_generation();
        if !force && self.generation == Some(generation) {
            return false;
        }
        self.generation = Some(generation);
        if self.list.is_empty() && !term.has_image_placements() {
            return false;
        }
        let rows = i64::from(term.size().rows);
        let hist = term.grid().history_len() as i64;
        let sb = scroll_back as i64;
        let mut list = Vec::new();
        for p in term.image_placements() {
            let Some(px) = term.image_pixels(p.image) else {
                continue;
            };
            let (a, b) = p.visible_rows();
            // Rows that exist (scrollback is finite), shifted to the viewport.
            let top = a.max(-hist) + sb;
            let end = b + sb;
            let vis = (top.max(0), end.min(rows));
            if vis.0 >= vis.1 {
                continue;
            }
            list.push(Captured {
                key: p.image,
                pixels: px.clone(),
                image_id: p.image_id,
                seq: p.seq,
                z: p.z,
                vrow: p.row + sb,
                col: p.col,
                vis,
                dest: p.dest,
                cell: p.cell,
                src: p.src,
            });
        }
        // Within a layer: ascending z, then image id, then creation order
        // (inline-images spec 5).
        list.sort_by_key(|c| (c.z, c.image_id, c.seq));
        let changed = list != self.list;
        self.list = list;
        changed
    }
}

/// One live texture.
#[derive(Clone, Debug)]
struct Entry {
    view: ViewKey,
    key: ImageKey,
    level: u8,
    /// Identity of the pixel buffer it was made from.
    pixels: usize,
    id: u32,
    bytes: u64,
    size: (u32, u32),
    last_frame: u64,
}

/// The GPU-side image texture cache, shared by every view of a renderer.
#[derive(Debug, Default)]
pub(crate) struct ImageCache {
    entries: Vec<Entry>,
    next_id: u32,
    free_ids: Vec<u32>,
    frame: u64,
    bytes: u64,
    /// This frame's changes, for the [`Frame`](crate::Frame).
    pub frees: Vec<u32>,
    pub creates: Vec<ImageTextureDesc>,
    pub uploads: Vec<(u32, std::ops::Range<usize>)>,
    pub staging: Vec<u8>,
    upload_left: u64,
    /// Uploads that did not fit this frame's budget.
    pub deferred: u32,
}

fn pixel_id(p: &Arc<dyn ImagePixels>) -> usize {
    Arc::as_ptr(p).cast::<()>() as usize
}

/// One 2x2 box-filter halving (sizes rounded up; edge texels repeat).
fn halve(src: &[u8], w: u32, h: u32) -> (Vec<u8>, u32, u32) {
    let (w2, h2) = (w.div_ceil(2).max(1), h.div_ceil(2).max(1));
    let mut out = Vec::with_capacity(w2 as usize * h2 as usize * 4);
    let at = |x: u32, y: u32| ((y.min(h - 1) * w + x.min(w - 1)) * 4) as usize;
    for y in 0..h2 {
        for x in 0..w2 {
            let (a, b, c, d) = (
                at(2 * x, 2 * y),
                at(2 * x + 1, 2 * y),
                at(2 * x, 2 * y + 1),
                at(2 * x + 1, 2 * y + 1),
            );
            for k in 0..4 {
                let s = u32::from(src[a + k])
                    + u32::from(src[b + k])
                    + u32::from(src[c + k])
                    + u32::from(src[d + k]);
                out.push(((s + 2) / 4) as u8);
            }
        }
    }
    (out, w2, h2)
}

/// Size of mip level `level` of a `w` x `h` image.
pub(crate) fn level_size(mut w: u32, mut h: u32, level: u8) -> (u32, u32) {
    for _ in 0..level {
        w = w.div_ceil(2).max(1);
        h = h.div_ceil(2).max(1);
    }
    (w, h)
}

/// The mip level to draw a `src` texel rectangle into `dst` pixels: halve
/// while the image would still be at least twice the destination, and
/// until the level fits `max` texels.
pub(crate) fn choose_level(img: (u32, u32), src: (f32, f32), dst: (f32, f32), max: u32) -> u8 {
    let ratio = (src.0 / dst.0.max(1e-3)).min(src.1 / dst.1.max(1e-3));
    let mut level = 0u8;
    let mut r = ratio;
    while r >= 2.0 && level < 15 {
        r /= 2.0;
        level += 1;
    }
    while level < 15 {
        let (w, h) = level_size(img.0, img.1, level);
        if w <= max && h <= max {
            break;
        }
        level += 1;
    }
    level
}

impl ImageCache {
    pub(crate) fn begin_frame(&mut self) {
        self.frame += 1;
        self.frees.clear();
        self.creates.clear();
        self.uploads.clear();
        self.staging.clear();
        self.upload_left = IMAGE_UPLOAD_BUDGET;
        self.deferred = 0;
    }

    /// The backend lost every texture: forget them (no frees to send).
    pub(crate) fn invalidate(&mut self) {
        self.entries.clear();
        self.free_ids.clear();
        self.next_id = 0;
        self.bytes = 0;
    }

    /// The texture for `pixels` at `level` (created and uploaded now if
    /// missing and the upload budget allows): its id and size.
    pub(crate) fn texture(
        &mut self,
        view: ViewKey,
        key: ImageKey,
        level: u8,
        pixels: &Arc<dyn ImagePixels>,
    ) -> Option<(u32, (u32, u32))> {
        let pid = pixel_id(pixels);
        if let Some(e) = self
            .entries
            .iter_mut()
            .find(|e| e.view == view && e.key == key && e.level == level)
            && e.pixels == pid
        {
            e.last_frame = self.frame;
            return Some((e.id, e.size));
        }
        // Stale entry for another pixel buffer (the image was replaced).
        if let Some(i) = self
            .entries
            .iter()
            .position(|e| e.view == view && e.key == key && e.level == level)
        {
            let e = self.entries.swap_remove(i);
            self.release(e);
        }
        let (w, h) = level_size(pixels.width(), pixels.height(), level);
        let bytes = u64::from(w) * u64::from(h) * 4;
        // The first upload of a frame always goes, so one image larger
        // than the budget still appears; later ones wait.
        if bytes > self.upload_left && self.upload_left < IMAGE_UPLOAD_BUDGET {
            self.deferred += 1;
            return None;
        }
        self.upload_left = self.upload_left.saturating_sub(bytes);
        let start = self.staging.len();
        if level == 0 {
            self.staging.extend_from_slice(pixels.rgba());
        } else {
            let (mut data, mut cw, mut chh) = halve(pixels.rgba(), pixels.width(), pixels.height());
            for _ in 1..level {
                let next = halve(&data, cw, chh);
                (data, cw, chh) = next;
            }
            self.staging.extend_from_slice(&data);
        }
        if self.staging.len() - start != bytes as usize {
            self.staging.truncate(start);
            return None;
        }
        let id = self.free_ids.pop().unwrap_or_else(|| {
            self.next_id += 1;
            self.next_id
        });
        self.creates.push(ImageTextureDesc {
            id,
            width: w,
            height: h,
        });
        self.uploads.push((id, start..self.staging.len()));
        self.bytes += bytes;
        self.entries.push(Entry {
            view,
            key,
            level,
            pixels: pid,
            id,
            bytes,
            size: (w, h),
            last_frame: self.frame,
        });
        Some((id, (w, h)))
    }

    fn release(&mut self, e: Entry) {
        self.bytes -= e.bytes;
        self.frees.push(e.id);
        // Reusable after this frame: the backend frees before it creates,
        // but an id freed and created in the same frame would be ambiguous.
        self.free_ids.insert(0, e.id);
    }

    /// Frees textures idle for too long, then the least recently used ones
    /// over the budget (never one used this frame).
    pub(crate) fn end_frame(&mut self) {
        let frame = self.frame;
        let mut i = 0;
        while i < self.entries.len() {
            if frame - self.entries[i].last_frame > IMAGE_TEXTURE_IDLE_FRAMES {
                let e = self.entries.swap_remove(i);
                self.release(e);
            } else {
                i += 1;
            }
        }
        while self.bytes > IMAGE_TEXTURE_BUDGET {
            let Some(i) = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.last_frame != frame)
                .min_by_key(|(_, e)| e.last_frame)
                .map(|(i, _)| i)
            else {
                break;
            };
            let e = self.entries.swap_remove(i);
            self.release(e);
        }
        // Ids freed this frame must not be handed out again before the
        // backend has seen the free: they were put at the front of the
        // stack, which `pop` reaches last.
    }

    /// Live texture bytes (tests, stats).
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// Image layers of one frame.
#[derive(Debug, Default)]
pub(crate) struct Layers {
    pub under: Vec<ImageInstance>,
    pub mid: Vec<ImageInstance>,
    pub over: Vec<ImageInstance>,
}

impl Layers {
    pub(crate) fn clear(&mut self) {
        self.under.clear();
        self.mid.clear();
        self.over.clear();
    }
}

/// Where one view's grid lies, for [`layout_view`]: `cols` × `rows` cells
/// are drawn from `origin`, the first of them the grid's cell `first`
/// (`(0, 0)` unless the view draws a later part of its grid).
#[derive(Clone, Copy, Debug)]
pub(crate) struct GridBox {
    pub origin: (f32, f32),
    pub cell: (f32, f32),
    pub cols: u16,
    pub rows: u16,
    pub first: (u16, u16),
}

/// Turns one view's captured placements into clipped quads (spec 8.2).
pub(crate) fn layout_view(
    view: ViewKey,
    images: &ViewImages,
    grid: GridBox,
    cache: &mut ImageCache,
    max_texture: u32,
    layers: &mut Layers,
) {
    let (ox, oy) = grid.origin;
    let (cw, ch) = grid.cell;
    let gw = f32::from(grid.cols) * cw;
    // Where the grid's cell (0, 0) would be: `origin` itself unless the
    // view draws a later part of its grid.
    let gx = ox - f32::from(grid.first.0) * cw;
    let gy = oy - f32::from(grid.first.1) * ch;
    let max = max_texture.clamp(1, MAX_IMAGE_TEXTURE);
    for c in &images.list {
        let sx = cw / f32::from(c.cell.0.max(1));
        let sy = ch / f32::from(c.cell.1.max(1));
        let ax = gx + f32::from(c.col) * cw;
        let ay = gy + c.vrow as f32 * ch;
        let [dx, dy, dw, dh] = c.dest.map(|v| v as f32);
        let d = [ax + dx * sx, ay + dy * sy, dw * sx, dh * sy];
        if d[2] <= 0.0 || d[3] <= 0.0 {
            continue;
        }
        // The pane's grid, limited to the placement's visible rows.
        let clip_y0 = (gy + c.vis.0 as f32 * ch).max(oy);
        let clip_y1 = (gy + c.vis.1 as f32 * ch).min(oy + f32::from(grid.rows) * ch);
        let x0 = d[0].max(ox);
        let x1 = (d[0] + d[2]).min(ox + gw);
        let y0 = d[1].max(clip_y0);
        let y1 = (d[1] + d[3]).min(clip_y1);
        if x1 - x0 < 0.01 || y1 - y0 < 0.01 {
            continue;
        }
        let (iw, ih) = (c.pixels.width(), c.pixels.height());
        let [s0, t0, sw, sh] = c.src.map(|v| v as f32);
        let level = choose_level((iw, ih), (sw, sh), (d[2], d[3]), max);
        let Some((id, (tw, th))) = cache.texture(view, c.key, level, &c.pixels) else {
            continue;
        };
        let kx = tw as f32 / iw as f32;
        let ky = th as f32 / ih as f32;
        let u0 = (s0 + (x0 - d[0]) / d[2] * sw) * kx;
        let v0 = (t0 + (y0 - d[1]) / d[3] * sh) * ky;
        let uw = ((x1 - x0) / d[2] * sw * kx).min(tw as f32 - u0);
        let vh = ((y1 - y0) / d[3] * sh * ky).min(th as f32 - v0);
        if uw <= 0.0 || vh <= 0.0 {
            continue;
        }
        let inst = ImageInstance {
            rect: [x0, y0, x1 - x0, y1 - y0],
            uv: [u0.max(0.0), v0.max(0.0), uw, vh],
            texture: id,
            alpha: 1.0,
            pad: [0; 2],
        };
        if c.z < crabitty_vt_core::term::Z_BELOW_BACKGROUNDS {
            layers.under.push(inst);
        } else if c.z < 0 {
            layers.mid.push(inst);
        } else {
            layers.over.push(inst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halving_averages_and_rounds_up_sizes() {
        let src = [
            0, 0, 0, 0, 4, 4, 4, 4, 8, 8, 8, 8, //
            4, 4, 4, 4, 8, 8, 8, 8, 12, 12, 12, 12,
        ];
        let (out, w, h) = halve(&src, 3, 2);
        assert_eq!((w, h), (2, 1));
        assert_eq!(&out[..4], &[4, 4, 4, 4]);
        assert_eq!(&out[4..], &[10, 10, 10, 10]);
        assert_eq!(level_size(5, 3, 2), (2, 1));
        assert_eq!(level_size(1, 1, 9), (1, 1));
    }

    #[test]
    fn levels_follow_the_ratio_and_the_texture_limit() {
        assert_eq!(
            choose_level((100, 100), (100.0, 100.0), (100.0, 100.0), 4096),
            0
        );
        assert_eq!(
            choose_level((100, 100), (100.0, 100.0), (60.0, 60.0), 4096),
            0
        );
        assert_eq!(
            choose_level((100, 100), (100.0, 100.0), (50.0, 50.0), 4096),
            1
        );
        assert_eq!(
            choose_level((100, 100), (100.0, 100.0), (10.0, 10.0), 4096),
            3
        );
        assert_eq!(
            choose_level((8000, 10), (8000.0, 10.0), (8000.0, 10.0), 4096),
            1
        );
    }
}

#[cfg(test)]
#[path = "images_tests.rs"]
mod scene_tests;
