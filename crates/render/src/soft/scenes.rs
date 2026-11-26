//! Synthetic frames shared by the image tests of the three backends.
//!
//! Test-only. Compiled into the render crate's unit tests (soft-backend
//! goldens) and included by path into the `render-gl` and `render-wgpu`
//! tests, which compare their GPU output with the soft backend's. The
//! including module must have `Frame`, `Pass`, `AtlasUpload`,
//! `AtlasPageDesc`, `AtlasFormat`, `RectInstance`, `GlyphInstance`,
//! `RectKind` and `Image` in scope of its parent (`use super::*` below).
//!
//! Every frame here is built by hand: no fonts, no terminal. The synthetic
//! atlas glyphs are procedural patterns whose coverage values span 0..=255,
//! so blending and rounding are exercised everywhere.

#![allow(dead_code)]

use super::*;

/// One owned frame; [`OwnedFrame::with`] lends it out as a [`Frame`].
#[derive(Clone, Debug, Default)]
pub struct OwnedFrame {
    /// Target size.
    pub size: [u32; 2],
    /// Clear colour.
    pub clear: [u8; 4],
    /// Atlas reset flag.
    pub reset_atlas: bool,
    /// New pages.
    pub new_pages: Vec<AtlasPageDesc>,
    /// Uploads: page, rect, texels.
    pub uploads: Vec<(u16, [u16; 4], Vec<u8>)>,
    /// Passes: below, glyphs, above.
    pub passes: Vec<OwnedPass>,
    /// Image textures freed.
    pub image_frees: Vec<u32>,
    /// Image textures created.
    pub image_textures: Vec<ImageTextureDesc>,
    /// Image texture uploads: id, texels.
    pub image_uploads: Vec<(u32, Vec<u8>)>,
}

/// One owned pass.
#[derive(Clone, Debug, Default)]
pub struct OwnedPass {
    /// Rectangles below the glyphs.
    pub below: Vec<RectInstance>,
    /// Glyphs.
    pub glyphs: Vec<GlyphInstance>,
    /// Rectangles above the glyphs.
    pub above: Vec<RectInstance>,
    /// Images under the backgrounds.
    pub images_under: Vec<ImageInstance>,
    /// Images under the text.
    pub images_mid: Vec<ImageInstance>,
    /// Images over everything.
    pub images_over: Vec<ImageInstance>,
}

impl OwnedFrame {
    /// Calls `f` with the borrowed frame.
    pub fn with<R>(&self, f: impl FnOnce(&Frame<'_>) -> R) -> R {
        let uploads: Vec<AtlasUpload<'_>> = self
            .uploads
            .iter()
            .map(|(page, rect, data)| AtlasUpload {
                page: *page,
                rect: *rect,
                data,
            })
            .collect();
        let passes: Vec<Pass<'_>> = self
            .passes
            .iter()
            .map(|p| Pass {
                images_under: &p.images_under,
                below: &p.below,
                images_mid: &p.images_mid,
                glyphs: &p.glyphs,
                above: &p.above,
                images_over: &p.images_over,
            })
            .collect();
        let image_uploads: Vec<ImageUpload<'_>> = self
            .image_uploads
            .iter()
            .map(|(id, data)| ImageUpload { id: *id, data })
            .collect();
        let frame = Frame {
            size: self.size,
            clear: self.clear,
            reset_atlas: self.reset_atlas,
            new_pages: &self.new_pages,
            uploads: &uploads,
            passes: &passes,
            image_frees: &self.image_frees,
            image_textures: &self.image_textures,
            image_uploads: &image_uploads,
        };
        f(&frame)
    }
}

/// A named sequence of frames; the image after the last one is the result.
#[derive(Clone, Debug)]
pub struct Scene {
    /// Golden file stem.
    pub name: &'static str,
    /// Frames drawn in order into the same target.
    pub frames: Vec<OwnedFrame>,
}

/// Width and height of every golden scene.
pub const W: u32 = 128;
/// Height of every golden scene.
pub const H: u32 = 64;

/// Premultiplies an sRGB colour by `a` (rounded).
pub fn pm(r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
    let m = |c: u8| ((u32::from(c) * u32::from(a) + 127) / 255) as u8;
    [m(r), m(g), m(b), a]
}

/// A rectangle instance.
pub fn rect(x: f32, y: f32, w: f32, h: f32, color: [u8; 4]) -> RectInstance {
    RectInstance {
        rect: [x, y, w, h],
        color,
        kind: RectKind::Solid as u32,
        param: [0.0, 0.0],
    }
}

/// A patterned rectangle instance.
pub fn shape(kind: RectKind, r: [f32; 4], color: [u8; 4], p0: f32, p1: f32) -> RectInstance {
    RectInstance {
        rect: r,
        color,
        kind: kind as u32,
        param: [p0, p1],
    }
}

/// A glyph instance at whole-pixel `x, y` drawing `uv` at `w, h`.
pub fn glyph(x: f32, y: f32, w: f32, h: f32, g: AtlasGlyph, color: [u8; 4]) -> GlyphInstance {
    GlyphInstance {
        rect: [x, y, w, h],
        uv: g.uv,
        color,
        page: g.page,
        format: g.format,
    }
}

/// A glyph of the synthetic atlas.
#[derive(Clone, Copy, Debug)]
pub struct AtlasGlyph {
    /// Page.
    pub page: u16,
    /// Texel rectangle.
    pub uv: [u16; 4],
    /// 0 mask, 1 colour.
    pub format: u16,
}

/// Ring with a diagonal (mask, page 0).
pub const RING: AtlasGlyph = AtlasGlyph {
    page: 0,
    uv: [0, 0, 8, 16],
    format: 0,
};
/// Coverage ramp 0..=255 (mask, page 0).
pub const RAMP: AtlasGlyph = AtlasGlyph {
    page: 0,
    uv: [8, 0, 8, 16],
    format: 0,
};
/// Irregular letter-like pattern (mask, page 0).
pub const LETTER: AtlasGlyph = AtlasGlyph {
    page: 0,
    uv: [16, 0, 8, 16],
    format: 0,
};
/// Colour bitmap with an alpha falloff (colour, page 1).
pub const EMOJI: AtlasGlyph = AtlasGlyph {
    page: 1,
    uv: [0, 0, 16, 16],
    format: 1,
};
/// Soft-edged block (mask, page 2).
pub const BLOCK: AtlasGlyph = AtlasGlyph {
    page: 2,
    uv: [4, 4, 8, 16],
    format: 0,
};

fn mask_ring(x: u32, y: u32) -> u8 {
    if x == 0 || y == 0 || x == 7 || y == 15 || x * 2 == y {
        255
    } else {
        0
    }
}

fn mask_ramp(x: u32, y: u32) -> u8 {
    // 128 texels; spread 0..=255 over them.
    let i = y * 8 + x;
    ((i * 255) / 127) as u8
}

fn mask_letter(x: u32, y: u32) -> u8 {
    if (x * 7 + y * 13).is_multiple_of(5) {
        255
    } else {
        ((x + y) * 11 % 256) as u8
    }
}

fn mask_block(x: u32, y: u32) -> u8 {
    let edge = x.min(7 - x).min(y.min(15 - y));
    match edge {
        0 => 64,
        1 => 160,
        _ => 255,
    }
}

/// Texels of `w` by `h` from a pattern.
pub fn texels(w: u32, h: u32, f: impl Fn(u32, u32) -> u8) -> Vec<u8> {
    let mut v = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            v.push(f(x, y));
        }
    }
    v
}

/// The colour glyph's premultiplied texels (16 by 16).
pub fn emoji_texels() -> Vec<u8> {
    let mut v = Vec::with_capacity(16 * 16 * 4);
    for y in 0..16u32 {
        for x in 0..16u32 {
            let dx = x.abs_diff(8);
            let dy = y.abs_diff(8);
            let d = dx * dx + dy * dy;
            let a = if d < 30 {
                255
            } else if d < 64 {
                (255 - (d - 30) * 7) as u8
            } else {
                0
            };
            let c = pm((x * 16) as u8, (y * 16) as u8, 200, a);
            v.extend_from_slice(&c);
        }
    }
    v
}

/// Atlas pages and the uploads that fill them.
pub fn atlas_setup(frame: &mut OwnedFrame) {
    frame.new_pages = vec![
        AtlasPageDesc {
            page: 0,
            format: AtlasFormat::Mask8,
            width: 64,
            height: 64,
        },
        AtlasPageDesc {
            page: 1,
            format: AtlasFormat::Rgba8Premul,
            width: 32,
            height: 32,
        },
        AtlasPageDesc {
            page: 2,
            format: AtlasFormat::Mask8,
            width: 32,
            height: 32,
        },
    ];
    frame.uploads = vec![
        (0, [0, 0, 8, 16], texels(8, 16, mask_ring)),
        (0, [8, 0, 8, 16], texels(8, 16, mask_ramp)),
        (0, [16, 0, 8, 16], texels(8, 16, mask_letter)),
        (1, [0, 0, 16, 16], emoji_texels()),
        (2, [4, 4, 8, 16], texels(8, 16, mask_block)),
    ];
}

fn base(clear: [u8; 4]) -> OwnedFrame {
    let mut f = OwnedFrame {
        size: [W, H],
        clear,
        ..OwnedFrame::default()
    };
    atlas_setup(&mut f);
    f
}

const BG: [u8; 4] = [24, 26, 33, 255];

/// Solid rectangles: opaque, translucent overlaps, fractional edges.
pub fn rects() -> Scene {
    let mut f = base(BG);
    f.passes = vec![OwnedPass {
        below: vec![
            rect(0.0, 0.0, 32.0, 32.0, [200, 40, 40, 255]),
            rect(16.0, 16.0, 32.0, 32.0, pm(40, 200, 40, 128)),
            rect(24.0, 8.0, 40.0, 16.0, pm(40, 40, 230, 77)),
            rect(70.25, 3.5, 10.5, 7.75, [250, 250, 250, 255]),
            rect(84.5, 3.5, 0.75, 20.0, [255, 200, 0, 255]),
            rect(90.0, 10.0, 0.4, 0.4, [255, 0, 255, 255]),
            rect(100.0, 40.0, 40.0, 40.0, pm(0, 255, 255, 200)),
            rect(-5.0, 50.0, 20.0, 30.0, [128, 128, 128, 255]),
            rect(60.0, 30.0, 30.0, 30.0, [0, 0, 0, 0]),
            rect(40.0, 50.0, 30.0, 10.0, [10, 10, 10, 10]),
        ],
        ..OwnedPass::default()
    }];
    Scene {
        name: "rects",
        frames: vec![f],
    }
}

/// Mask glyphs tinted over backgrounds, including a 2x horizontal stretch
/// (double-width rows) and translucent text.
pub fn glyphs() -> Scene {
    let mut f = base(BG);
    let mut below = Vec::new();
    let mut gl = Vec::new();
    let fgs = [
        [230, 230, 230, 255],
        [255, 85, 85, 255],
        pm(80, 250, 120, 128),
        [0, 0, 0, 255],
    ];
    let bgs = [
        BG,
        [60, 60, 120, 255],
        [250, 250, 250, 255],
        [200, 180, 40, 255],
    ];
    for (row, (fg, bg)) in fgs.iter().zip(bgs).enumerate() {
        let y = (row * 16) as f32;
        below.push(rect(0.0, y, 128.0, 16.0, bg));
        for (col, g) in [RING, RAMP, LETTER, BLOCK, RAMP, LETTER].iter().enumerate() {
            gl.push(glyph((col * 8) as f32, y, 8.0, 16.0, *g, *fg));
        }
        // Double width: 16 by 16 sampling 8 by 16 texels.
        gl.push(glyph(56.0, y, 16.0, 16.0, LETTER, *fg));
        gl.push(glyph(72.0, y, 16.0, 16.0, RAMP, *fg));
        // Overlapping glyphs (a ligature drawing across two cells).
        gl.push(glyph(92.0, y, 8.0, 16.0, RING, *fg));
        gl.push(glyph(96.0, y, 8.0, 16.0, BLOCK, *fg));
        gl.push(glyph(100.0, y, 8.0, 16.0, LETTER, *fg));
        // Partly outside the target.
        gl.push(glyph(124.0, y + 4.0, 8.0, 16.0, RING, *fg));
    }
    f.passes = vec![OwnedPass {
        below,
        glyphs: gl,
        above: vec![],
        ..Default::default()
    }];
    Scene {
        name: "glyphs",
        frames: vec![f],
    }
}

/// Colour glyphs at several opacities, beside mask glyphs.
pub fn color_glyphs() -> Scene {
    let mut f = base([250, 250, 250, 255]);
    let mut gl = Vec::new();
    for (i, a) in [255u8, 192, 128, 64].into_iter().enumerate() {
        let x = (i * 20) as f32;
        gl.push(glyph(x, 4.0, 16.0, 16.0, EMOJI, [0, 0, 0, a]));
        gl.push(glyph(x, 24.0, 16.0, 16.0, EMOJI, [255, 0, 0, a]));
        gl.push(glyph(x + 2.0, 44.0, 32.0, 16.0, EMOJI, [0, 0, 0, a]));
    }
    gl.push(glyph(90.0, 4.0, 8.0, 16.0, LETTER, [0, 0, 160, 255]));
    gl.push(glyph(94.0, 8.0, 16.0, 16.0, EMOJI, [0, 0, 0, 255]));
    gl.push(glyph(104.0, 8.0, 8.0, 16.0, RAMP, [160, 0, 0, 255]));
    f.passes = vec![OwnedPass {
        below: vec![rect(80.0, 30.0, 48.0, 34.0, [20, 20, 20, 255])],
        glyphs: gl,
        above: vec![],
        ..Default::default()
    }];
    Scene {
        name: "color_glyphs",
        frames: vec![f],
    }
}

/// Block, hollow, bar and underline cursors over glyphs.
pub fn cursor() -> Scene {
    let mut f = base(BG);
    let fg = [230, 230, 230, 255];
    let cur = [255, 200, 0, 255];
    let mut gl = Vec::new();
    for i in 0..16 {
        let g = [RING, LETTER, RAMP, BLOCK][i % 4];
        gl.push(glyph((i * 8) as f32, 8.0, 8.0, 16.0, g, fg));
        gl.push(glyph((i * 8) as f32, 32.0, 8.0, 16.0, g, fg));
    }
    // Text under the block cursor uses the cursor text colour: the core
    // emits that glyph with another colour, here the background.
    gl[4] = glyph(16.0, 8.0, 8.0, 16.0, RAMP, BG);
    f.passes = vec![OwnedPass {
        below: vec![rect(16.0, 8.0, 8.0, 16.0, cur)],
        glyphs: gl,
        above: vec![
            shape(RectKind::Hollow, [40.0, 8.0, 8.0, 16.0], cur, 1.0, 0.0),
            shape(RectKind::Hollow, [56.0, 8.0, 8.0, 16.0], cur, 2.0, 0.0),
            rect(80.0, 8.0, 1.0, 16.0, cur),
            rect(96.0, 8.0, 2.0, 16.0, cur),
            rect(16.0, 46.0, 8.0, 2.0, cur),
            shape(
                RectKind::Hollow,
                [40.5, 32.5, 9.25, 16.25],
                pm(255, 200, 0, 160),
                1.25,
                0.0,
            ),
            rect(64.0, 46.75, 8.0, 1.25, cur),
        ],
        ..Default::default()
    }];
    Scene {
        name: "cursor",
        frames: vec![f],
    }
}

/// Underline shapes: single, double, curly, dotted, dashed at two sizes;
/// strike-through and overline.
pub fn underlines() -> Scene {
    let mut f = base(BG);
    let c = [120, 200, 255, 255];
    let r = [255, 110, 110, 255];
    let mut above = vec![
        rect(0.0, 12.0, 40.0, 1.0, c),
        rect(0.0, 26.0, 40.0, 1.0, c),
        rect(0.0, 28.0, 40.0, 1.0, c),
        shape(RectKind::Curly, [0.0, 36.0, 40.0, 4.0], r, 1.0, 8.0),
        shape(RectKind::Dotted, [0.0, 46.0, 40.0, 1.0], c, 1.0, 0.0),
        shape(RectKind::Dashed, [0.0, 54.0, 40.0, 1.0], c, 1.0, 6.0),
        // Larger: 2 px strokes, 16 px period.
        shape(RectKind::Curly, [48.0, 2.0, 80.0, 8.0], r, 2.0, 16.0),
        shape(RectKind::Dotted, [48.0, 16.0, 80.0, 2.0], c, 2.0, 0.0),
        shape(RectKind::Dashed, [48.0, 22.0, 80.0, 2.0], c, 2.0, 12.0),
        // Curly with a translucent colour and fractional geometry.
        shape(
            RectKind::Curly,
            [48.25, 30.5, 79.5, 6.25],
            pm(255, 255, 0, 180),
            1.25,
            10.0,
        ),
        // Strike-through and overline across glyphs.
        rect(48.0, 50.0, 48.0, 1.0, r),
        rect(48.0, 42.0, 48.0, 1.0, c),
    ];
    let mut gl = Vec::new();
    for i in 0..6 {
        gl.push(glyph(
            48.0 + (i * 8) as f32,
            42.0,
            8.0,
            16.0,
            LETTER,
            [230, 230, 230, 255],
        ));
    }
    // An unknown kind draws nothing.
    above.push(RectInstance {
        rect: [100.0, 40.0, 20.0, 20.0],
        color: [255, 255, 255, 255],
        kind: 99,
        param: [1.0, 1.0],
    });
    f.passes = vec![OwnedPass {
        below: vec![],
        glyphs: gl,
        above,
        ..Default::default()
    }];
    Scene {
        name: "underlines",
        frames: vec![f],
    }
}

/// Geometry at scale 1.25: 10 by 20 px cells from 8 by 16 logical, padding
/// 2.5 px, 1.25 px decorations, rows at fractional offsets.
pub fn fractional() -> Scene {
    let mut f = base(BG);
    let s = 1.25f32;
    let pad = 2.0 * s;
    let (cw, ch) = (8.0 * s, 16.0 * s);
    let mut below = Vec::new();
    let mut gl = Vec::new();
    let mut above = Vec::new();
    for row in 0..3 {
        for col in 0..12 {
            let x = pad + col as f32 * cw;
            let y = pad + row as f32 * ch;
            if (row + col) % 3 == 0 {
                below.push(rect(x, y, cw, ch, [50, 70, 110, 255]));
            }
            // The core snaps glyph origins to whole pixels.
            let g = [RING, LETTER, RAMP, BLOCK][(row * 12 + col) % 4];
            gl.push(glyph(
                x.floor(),
                y.floor(),
                8.0,
                16.0,
                g,
                [235, 235, 235, 255],
            ));
        }
        let y = pad + row as f32 * ch;
        above.push(rect(pad, y + 17.5, 6.0 * cw, s, [255, 140, 0, 255]));
        above.push(shape(
            RectKind::Curly,
            [pad + 6.0 * cw, y + 15.0, 6.0 * cw, 3.0 * s],
            [255, 80, 80, 255],
            s,
            cw,
        ));
    }
    above.push(shape(
        RectKind::Hollow,
        [pad + 3.0 * cw, pad + ch, cw, ch],
        [0, 255, 160, 255],
        s,
        0.0,
    ));
    f.passes = vec![OwnedPass {
        below,
        glyphs: gl,
        above,
        ..Default::default()
    }];
    Scene {
        name: "fractional",
        frames: vec![f],
    }
}

/// Two passes: the overlay (pre-edit, banner) draws over the grid's glyphs.
/// Translucent clear colour (window opacity, Phase 3).
pub fn overlay() -> Scene {
    let mut f = base(pm(24, 26, 33, 200));
    let mut grid = OwnedPass::default();
    for i in 0..16 {
        grid.glyphs.push(glyph(
            (i * 8) as f32,
            20.0,
            8.0,
            16.0,
            LETTER,
            [230, 230, 230, 255],
        ));
    }
    grid.above
        .push(rect(0.0, 35.0, 128.0, 1.0, [255, 0, 0, 255]));
    let overlay = OwnedPass {
        below: vec![rect(20.0, 16.0, 60.0, 24.0, pm(40, 40, 40, 230))],
        glyphs: vec![
            glyph(24.0, 20.0, 8.0, 16.0, RING, [255, 255, 0, 255]),
            glyph(32.0, 20.0, 16.0, 16.0, EMOJI, [0, 0, 0, 255]),
        ],
        above: vec![rect(24.0, 37.0, 24.0, 1.0, [255, 255, 0, 255])],
        ..Default::default()
    };
    f.passes = vec![grid, overlay];
    Scene {
        name: "overlay",
        frames: vec![f],
    }
}

/// The atlas update path over three frames: initial uploads, a partial
/// re-upload into an existing page plus a new page, then a full reset with
/// different contents at the same coordinates.
pub fn atlas_updates() -> Scene {
    let f1 = {
        let mut f = base(BG);
        f.passes = vec![OwnedPass {
            glyphs: vec![
                glyph(0.0, 0.0, 8.0, 16.0, RING, [255, 255, 255, 255]),
                glyph(8.0, 0.0, 8.0, 16.0, RAMP, [255, 255, 255, 255]),
            ],
            ..OwnedPass::default()
        }];
        f
    };
    let f2 = OwnedFrame {
        size: [W, H],
        clear: BG,
        reset_atlas: false,
        new_pages: vec![AtlasPageDesc {
            page: 3,
            format: AtlasFormat::Mask8,
            width: 16,
            height: 16,
        }],
        uploads: vec![
            // Overwrite the lower half of RAMP with the inverse.
            (
                0,
                [8, 8, 8, 8],
                texels(8, 8, |x, y| 255 - ((y * 8 + x) * 4) as u8),
            ),
            (3, [0, 0, 8, 16], texels(8, 16, mask_ring)),
        ],
        passes: vec![OwnedPass {
            glyphs: vec![
                glyph(0.0, 20.0, 8.0, 16.0, RING, [255, 255, 255, 255]),
                glyph(8.0, 20.0, 8.0, 16.0, RAMP, [255, 255, 255, 255]),
                glyph(
                    16.0,
                    20.0,
                    8.0,
                    16.0,
                    AtlasGlyph {
                        page: 3,
                        uv: [0, 0, 8, 16],
                        format: 0,
                    },
                    [0, 255, 0, 255],
                ),
            ],
            ..OwnedPass::default()
        }],
        ..OwnedFrame::default()
    };
    let f3 = OwnedFrame {
        size: [W, H],
        clear: BG,
        reset_atlas: true,
        new_pages: vec![AtlasPageDesc {
            page: 0,
            format: AtlasFormat::Mask8,
            width: 16,
            height: 16,
        }],
        uploads: vec![(0, [0, 0, 8, 16], texels(8, 16, mask_letter))],
        passes: vec![OwnedPass {
            glyphs: vec![glyph(40.0, 40.0, 8.0, 16.0, RING, [255, 128, 0, 255])],
            ..OwnedPass::default()
        }],
        ..OwnedFrame::default()
    };
    Scene {
        name: "atlas_updates",
        frames: vec![f1, f2, f3],
    }
}

/// Premultiplied RGBA texels of a `w` x `h` test image: a colour gradient
/// with a checker of alpha, so bilinear filtering and blending both show.
pub fn image_texels(w: u32, h: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let a = if (x / 2 + y / 2) % 3 == 0 { 128 } else { 255 };
            let r = (x * 255 / w.max(2).saturating_sub(1).max(1)) as u8;
            let g = (y * 255 / h.max(2).saturating_sub(1).max(1)) as u8;
            v.extend_from_slice(&pm(r, g, 255 - r / 2, a));
        }
    }
    v
}

/// An image quad.
pub fn image(rect: [f32; 4], uv: [f32; 4], texture: u32, alpha: f32) -> ImageInstance {
    ImageInstance {
        rect,
        uv,
        texture,
        alpha,
        pad: [0; 2],
    }
}

/// Inline images in the three layers (inline-images spec 8.3): under a
/// cell background, between backgrounds and text, over text; scaled up,
/// scaled down, a fractional source rectangle, half opacity.
fn images() -> Scene {
    let mut f = base(BG);
    f.image_textures = vec![
        ImageTextureDesc {
            id: 1,
            width: 8,
            height: 8,
        },
        ImageTextureDesc {
            id: 7,
            width: 32,
            height: 16,
        },
    ];
    f.image_uploads = vec![(1, image_texels(8, 8)), (7, image_texels(32, 16))];
    f.passes = vec![OwnedPass {
        images_under: vec![image([4.0, 4.0, 24.0, 24.0], [0.0, 0.0, 8.0, 8.0], 1, 1.0)],
        below: vec![rect(16.0, 16.0, 24.0, 24.0, [90, 20, 20, 255])],
        images_mid: vec![
            image([44.0, 4.0, 40.0, 40.0], [0.0, 0.0, 8.0, 8.0], 1, 1.0),
            image([88.0, 4.0, 8.0, 4.0], [0.0, 0.0, 32.0, 16.0], 7, 1.0),
        ],
        glyphs: vec![
            glyph(48.0, 8.0, 8.0, 16.0, LETTER, [255, 255, 255, 255]),
            glyph(100.0, 30.0, 8.0, 16.0, RING, [255, 255, 0, 255]),
        ],
        above: vec![rect(44.0, 46.0, 40.0, 2.0, [0, 200, 0, 255])],
        images_over: vec![
            image([96.0, 24.0, 27.5, 33.25], [2.5, 1.25, 13.0, 9.5], 7, 1.0),
            image([4.0, 36.0, 32.0, 24.0], [0.0, 0.0, 8.0, 8.0], 1, 0.5),
        ],
    }];
    Scene {
        name: "images",
        frames: vec![f],
    }
}

/// Image textures freed, re-created under a reused id and uploaded again
/// across frames.
fn image_updates() -> Scene {
    let mut f1 = base(BG);
    f1.image_textures = vec![ImageTextureDesc {
        id: 3,
        width: 8,
        height: 8,
    }];
    f1.image_uploads = vec![(3, image_texels(8, 8))];
    f1.passes = vec![OwnedPass {
        images_over: vec![image([0.0, 0.0, 16.0, 16.0], [0.0, 0.0, 8.0, 8.0], 3, 1.0)],
        ..OwnedPass::default()
    }];
    let f2 = OwnedFrame {
        size: [W, H],
        clear: BG,
        image_frees: vec![3],
        image_textures: vec![ImageTextureDesc {
            id: 3,
            width: 4,
            height: 2,
        }],
        image_uploads: vec![(
            3,
            [255, 0, 0, 255]
                .repeat(4)
                .into_iter()
                .chain([0, 0, 255, 255].repeat(4))
                .collect(),
        )],
        passes: vec![OwnedPass {
            images_over: vec![
                image([20.0, 0.0, 40.0, 20.0], [0.0, 0.0, 4.0, 2.0], 3, 1.0),
                image([64.0, 0.0, 40.0, 20.0], [1.0, 0.0, 2.0, 2.0], 3, 1.0),
            ],
            ..OwnedPass::default()
        }],
        ..OwnedFrame::default()
    };
    Scene {
        name: "image_updates",
        frames: vec![f1, f2],
    }
}

/// Every golden scene.
pub fn all() -> Vec<Scene> {
    vec![
        images(),
        image_updates(),
        rects(),
        glyphs(),
        color_glyphs(),
        cursor(),
        underlines(),
        fractional(),
        overlay(),
        atlas_updates(),
        recorded("two_panes", include_bytes!("recorded/two_panes.frame")),
        recorded("split_2x2", include_bytes!("recorded/split_2x2.frame")),
        recorded("tab_strip", include_bytes!("recorded/tab_strip.frame")),
        recorded("caption", include_bytes!("recorded/caption.frame")),
        recorded("palette", include_bytes!("recorded/palette.frame")),
        recorded("search_bar", include_bytes!("recorded/search_bar.frame")),
        recorded("opacity", include_bytes!("recorded/opacity.frame")),
        recorded(
            "transparent_strip",
            include_bytes!("recorded/transparent_strip.frame"),
        ),
        recorded(
            "status_strip",
            include_bytes!("recorded/status_strip.frame"),
        ),
        recorded(
            "indicator_floating",
            include_bytes!("recorded/indicator_floating.frame"),
        ),
        recorded("view_part", include_bytes!("recorded/view_part.frame")),
    ]
}

/// Names of the recorded Phase 3 scenes (multi-pane, chrome, overlays,
/// opacity, a pane drawn from a later column and row). Their frames were produced by the renderer core from scenes
/// with the generated test fonts (`crates/render/src/scene/record.rs`,
/// which checks that the committed files are current) and are stored with
/// [`encode_frame`], so the GPU harnesses compare them without fonts.
pub const RECORDED: [&str; 11] = [
    "two_panes",
    "split_2x2",
    "tab_strip",
    "caption",
    "palette",
    "search_bar",
    "opacity",
    "transparent_strip",
    "status_strip",
    "indicator_floating",
    "view_part",
];

fn recorded(name: &'static str, bytes: &[u8]) -> Scene {
    Scene {
        name,
        frames: vec![decode_frame(bytes).unwrap_or_else(|| panic!("recorded frame {name}"))],
    }
}

const FRAME_MAGIC: &[u8; 8] = b"HTFRAME1";

/// Serialises a frame (little-endian, field by field) for the recorded
/// scenes.
pub fn encode_frame(f: &Frame<'_>) -> Vec<u8> {
    let mut v = Vec::new();
    let u16s = |v: &mut Vec<u8>, x: u16| v.extend_from_slice(&x.to_le_bytes());
    let u32s = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_le_bytes());
    let f32s = |v: &mut Vec<u8>, x: f32| v.extend_from_slice(&x.to_le_bytes());
    let rects = |v: &mut Vec<u8>, rs: &[RectInstance]| {
        u32s(v, rs.len() as u32);
        for r in rs {
            r.rect.iter().for_each(|x| f32s(v, *x));
            v.extend_from_slice(&r.color);
            u32s(v, r.kind);
            r.param.iter().for_each(|x| f32s(v, *x));
        }
    };
    v.extend_from_slice(FRAME_MAGIC);
    u32s(&mut v, f.size[0]);
    u32s(&mut v, f.size[1]);
    v.extend_from_slice(&f.clear);
    v.push(u8::from(f.reset_atlas));
    u32s(&mut v, f.new_pages.len() as u32);
    for p in f.new_pages {
        u16s(&mut v, p.page);
        v.push(match p.format {
            AtlasFormat::Mask8 => 0,
            AtlasFormat::Rgba8Premul => 1,
        });
        u16s(&mut v, p.width);
        u16s(&mut v, p.height);
    }
    u32s(&mut v, f.uploads.len() as u32);
    for u in f.uploads {
        u16s(&mut v, u.page);
        u.rect.iter().for_each(|x| u16s(&mut v, *x));
        u32s(&mut v, u.data.len() as u32);
        v.extend_from_slice(u.data);
    }
    u32s(&mut v, f.passes.len() as u32);
    for p in f.passes {
        rects(&mut v, p.below);
        u32s(&mut v, p.glyphs.len() as u32);
        for g in p.glyphs {
            g.rect.iter().for_each(|x| f32s(&mut v, *x));
            g.uv.iter().for_each(|x| u16s(&mut v, *x));
            v.extend_from_slice(&g.color);
            u16s(&mut v, g.page);
            u16s(&mut v, g.format);
        }
        rects(&mut v, p.above);
    }
    v
}

/// Reads a frame written by [`encode_frame`].
pub fn decode_frame(bytes: &[u8]) -> Option<OwnedFrame> {
    struct R<'a>(&'a [u8]);
    impl R<'_> {
        fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
            let (a, rest) = self.0.split_first_chunk::<N>()?;
            self.0 = rest;
            Some(*a)
        }
        fn u8(&mut self) -> Option<u8> {
            Some(self.take::<1>()?[0])
        }
        fn u16(&mut self) -> Option<u16> {
            Some(u16::from_le_bytes(self.take()?))
        }
        fn u32(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take()?))
        }
        fn f32(&mut self) -> Option<f32> {
            Some(f32::from_le_bytes(self.take()?))
        }
        fn f32x<const N: usize>(&mut self) -> Option<[f32; N]> {
            let mut out = [0.0; N];
            for o in &mut out {
                *o = self.f32()?;
            }
            Some(out)
        }
        fn rects(&mut self) -> Option<Vec<RectInstance>> {
            let n = self.u32()?;
            (0..n)
                .map(|_| {
                    Some(RectInstance {
                        rect: self.f32x()?,
                        color: self.take()?,
                        kind: self.u32()?,
                        param: self.f32x()?,
                    })
                })
                .collect()
        }
    }
    let mut r = R(bytes);
    if &r.take::<8>()? != FRAME_MAGIC {
        return None;
    }
    let size = [r.u32()?, r.u32()?];
    let clear = r.take()?;
    let reset_atlas = r.u8()? != 0;
    let n = r.u32()?;
    let new_pages = (0..n)
        .map(|_| {
            Some(AtlasPageDesc {
                page: r.u16()?,
                format: if r.u8()? == 0 {
                    AtlasFormat::Mask8
                } else {
                    AtlasFormat::Rgba8Premul
                },
                width: r.u16()?,
                height: r.u16()?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let n = r.u32()?;
    let uploads = (0..n)
        .map(|_| {
            let page = r.u16()?;
            let rect = [r.u16()?, r.u16()?, r.u16()?, r.u16()?];
            let len = r.u32()? as usize;
            let (data, rest) = r.0.split_at_checked(len)?;
            r.0 = rest;
            Some((page, rect, data.to_vec()))
        })
        .collect::<Option<Vec<_>>>()?;
    let n = r.u32()?;
    let passes = (0..n)
        .map(|_| {
            let below = r.rects()?;
            let ng = r.u32()?;
            let glyphs = (0..ng)
                .map(|_| {
                    Some(GlyphInstance {
                        rect: r.f32x()?,
                        uv: [r.u16()?, r.u16()?, r.u16()?, r.u16()?],
                        color: r.take()?,
                        page: r.u16()?,
                        format: r.u16()?,
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            let above = r.rects()?;
            Some(OwnedPass {
                below,
                glyphs,
                above,
                ..Default::default()
            })
        })
        .collect::<Option<Vec<_>>>()?;
    r.0.is_empty().then_some(OwnedFrame {
        size,
        clear,
        reset_atlas,
        new_pages,
        uploads,
        passes,
        ..Default::default()
    })
}

/// A full terminal frame of `cols` by `rows` cells of 11 by 23 px (a 14 px
/// font at scale 1.25): every cell has a background and a glyph, every
/// fourth row an underline, plus a cursor. For timing.
pub fn full_grid(cols: u32, rows: u32) -> OwnedFrame {
    let (cw, ch) = (11u32, 23u32);
    let mut f = OwnedFrame {
        size: [cols * cw, rows * ch],
        clear: BG,
        ..OwnedFrame::default()
    };
    atlas_setup(&mut f);
    let mut grid = OwnedPass::default();
    let glyphs = [RING, RAMP, LETTER, BLOCK, EMOJI];
    for r in 0..rows {
        for c in 0..cols {
            let (x, y) = ((c * cw) as f32, (r * ch) as f32);
            let n = (r * cols + c) as usize;
            let bg = [
                (n % 7 * 30) as u8,
                (n % 5 * 40) as u8,
                (n % 3 * 60) as u8,
                255,
            ];
            grid.below.push(rect(x, y, cw as f32, ch as f32, bg));
            let g = glyphs[n % glyphs.len()];
            let w = if g.format == 1 { 16.0 } else { 8.0 };
            grid.glyphs
                .push(glyph(x + 1.0, y + 3.0, w, 16.0, g, [230, 230, 230, 255]));
        }
        if r % 4 == 0 {
            grid.above.push(rect(
                0.0,
                (r * ch + 19) as f32,
                (cols * cw) as f32,
                1.0,
                [120, 200, 255, 255],
            ));
        }
    }
    grid.below
        .push(rect(0.0, 0.0, cw as f32, ch as f32, [255, 200, 0, 255]));
    f.passes = vec![grid, OwnedPass::default()];
    f
}

/// Golden file stem of frame `i` of `scene`.
pub fn frame_name(scene: &Scene, i: usize) -> String {
    if scene.frames.len() == 1 {
        scene.name.to_owned()
    } else {
        format!("{}.{i}", scene.name)
    }
}

/// Draws a scene with the soft backend; the image after every frame.
pub fn run_soft(scene: &Scene) -> Vec<Image> {
    let mut backend = SoftBackend::new();
    let mut img = Image::new(W, H);
    let mut out = Vec::new();
    for f in &scene.frames {
        f.with(|frame| backend.draw(frame, &mut img))
            .expect("soft backend draws every synthetic frame");
        out.push(img.clone());
    }
    out
}

/// Differences between two images.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Diff {
    /// Pixels with any channel different.
    pub differing: usize,
    /// Pixels with a channel differing by more than 2.
    pub over_tolerance: usize,
    /// Largest channel difference.
    pub max_channel: u8,
    /// Pixels compared.
    pub total: usize,
}

impl Diff {
    /// The renderer spec's tolerance (section 13.2): channel differences
    /// above 2 on at most 0.1% of the pixels.
    pub fn within_tolerance(&self) -> bool {
        self.over_tolerance * 1000 <= self.total
    }
}

/// Compares two images of the same size.
pub fn diff(a: &Image, b: &Image) -> Diff {
    assert_eq!(
        (a.width, a.height),
        (b.width, b.height),
        "image sizes differ"
    );
    let mut d = Diff {
        total: (a.width * a.height) as usize,
        ..Diff::default()
    };
    for (pa, pb) in a
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.pixels.as_chunks::<4>().0)
    {
        let m = pa
            .iter()
            .zip(pb)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0);
        if m > 0 {
            d.differing += 1;
        }
        if m > 2 {
            d.over_tolerance += 1;
        }
        d.max_channel = d.max_channel.max(m);
    }
    d
}

/// Encodes an RGBA8 image as PNG with stored (uncompressed) deflate blocks
/// and filter 0: deterministic, dependency free, byte-identical on every
/// platform.
pub fn encode_png(img: &Image) -> Vec<u8> {
    let mut raw = Vec::with_capacity((img.width * 4 + 1) as usize * img.height as usize);
    for row in img.pixels.chunks_exact(img.width as usize * 4) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut z = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65535).peekable();
    if chunks.peek().is_none() {
        z.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(c) = chunks.next() {
        z.push(u8::from(chunks.peek().is_none()));
        let len = c.len() as u16;
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&(!len).to_le_bytes());
        z.extend_from_slice(c);
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&img.width.to_be_bytes());
    ihdr.extend_from_slice(&img.height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    png_chunk(&mut out, b"IDAT", &z);
    png_chunk(&mut out, b"IEND", &[]);
    out
}

/// Decodes a PNG written by [`encode_png`] (stored blocks, filter 0 only).
pub fn decode_png(bytes: &[u8]) -> Option<Image> {
    let mut pos = 8;
    let (mut w, mut h) = (0u32, 0u32);
    let mut z = Vec::new();
    while pos + 8 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().ok()?) as usize;
        let kind = &bytes[pos + 4..pos + 8];
        let data = bytes.get(pos + 8..pos + 8 + len)?;
        match kind {
            b"IHDR" => {
                w = u32::from_be_bytes(data[0..4].try_into().ok()?);
                h = u32::from_be_bytes(data[4..8].try_into().ok()?);
            }
            b"IDAT" => z.extend_from_slice(data),
            _ => {}
        }
        pos += 12 + len;
    }
    let mut raw = Vec::new();
    let mut p = 2;
    loop {
        let last = *z.get(p)? & 1;
        let len = u16::from_le_bytes(z.get(p + 1..p + 3)?.try_into().ok()?) as usize;
        raw.extend_from_slice(z.get(p + 5..p + 5 + len)?);
        p += 5 + len;
        if last == 1 {
            break;
        }
    }
    let mut img = Image::new(w, h);
    let stride = w as usize * 4;
    for (y, row) in raw.chunks_exact(stride + 1).enumerate().take(h as usize) {
        img.pixels[y * stride..(y + 1) * stride].copy_from_slice(&row[1..]);
    }
    Some(img)
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + u32::from(x)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

/// Writes `img` next to the build output for inspection and returns the
/// path.
pub fn dump(name: &str, img: &Image) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join("render-image-tests");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{name}.png"));
    let _ = std::fs::write(&path, encode_png(img));
    path
}
