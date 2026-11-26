//! Inline images from terminal to pixels (inline-images spec section 8),
//! with the fake font (8 x 16 cells at scale 1) and the soft backend.

use std::sync::Arc;
use std::time::Instant;

use crabitty_text::Scale;
use crabitty_vt_core::graphics::OwnedPixels;
use crabitty_vt_core::{Config, Size, Terminal};

use crate::testfont::FakeFonts;
use crate::{
    Backend, BackendCaps, GridWindow, Image, RenderOptions, Renderer, Scene, SceneView,
    SoftBackend, SurfaceSize, ViewInput, ViewKey, Viewport,
};

const CAPS: BackendCaps = BackendCaps {
    max_texture_size: 4096,
    transparent: false,
};
const A: ViewKey = ViewKey(1);
const B: ViewKey = ViewKey(2);
const RED: [u8; 4] = [255, 0, 0, 255];

fn term(cols: u16, rows: u16, cell: (u16, u16)) -> Terminal {
    let mut c = Config {
        size: Size::new(cols, rows),
        cell_pixels: cell,
        ..Config::default()
    };
    c.limits.scrollback_rows = 50;
    Terminal::new(c)
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            s.push(if i <= c.len() {
                T[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    s
}

/// Transmits and places a solid `w` x `h` image of `px` (straight RGBA),
/// then completes its decode the way the decoder crate would.
fn place(t: &mut Terminal, keys: &str, w: u32, h: u32, px: [u8; 4]) {
    let data = px.repeat((w * h) as usize);
    let mut s = String::new();
    let enc = b64(&data);
    let chunks: Vec<&[u8]> = enc.as_bytes().chunks(4096).collect();
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            s += &format!("\x1b_Ga=T,f=32,s={w},v={h},q=2,{keys},m={more};");
        } else {
            s += &format!("\x1b_Gm={more};");
        }
        s += std::str::from_utf8(c).unwrap();
        s += "\x1b\\";
    }
    t.advance(s.as_bytes());
    decode(t);
}

fn decode(t: &mut Terminal) {
    let mut jobs = Vec::new();
    t.take_image_decodes(&mut jobs);
    for j in jobs {
        let mut data = j.data.to_vec();
        for p in data.as_chunks_mut::<4>().0 {
            let a = u32::from(p[3]);
            for c in &mut p[..3] {
                *c = ((u32::from(*c) * a + 127) / 255) as u8;
            }
        }
        t.finish_image_decode(
            j.key,
            Ok(Arc::new(OwnedPixels {
                width: j.width,
                height: j.height,
                data,
            })),
        );
    }
}

fn view(scroll_back: u32) -> ViewInput<'static> {
    ViewInput {
        scroll_back,
        selection: &[],
        preedit: None,
        banner: None,
        focused: true,
        cursor_blink_on: false,
        highlights: &[],
    }
}

fn renderer(w: u32, h: u32, scale: f32) -> Renderer<FakeFonts> {
    Renderer::new(
        FakeFonts::new(scale),
        RenderOptions {
            padding: 0,
            ..RenderOptions::default()
        },
        SurfaceSize {
            width: w,
            height: h,
            scale: Scale(scale),
        },
    )
}

fn vp(x: u32, y: u32, w: u32, h: u32) -> Viewport {
    Viewport {
        rect: [x, y, w, h],
        padding: 0,
    }
}

fn draw(r: &mut Renderer<FakeFonts>, b: &mut SoftBackend, views: &[SceneView]) -> Image {
    let scene = Scene {
        views,
        chrome: &[],
        overlay: &[],
        clear_outside_views: false,
    };
    let p = r.prepare_scene(CAPS, &scene);
    let mut img = Image::default();
    b.draw(&p.frame(), &mut img).expect("valid frame");
    img
}

fn px(img: &Image, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * img.width + x) * 4) as usize;
    img.pixels[i..i + 4].try_into().unwrap()
}

fn sv(key: ViewKey, viewport: Viewport) -> SceneView {
    SceneView {
        key,
        viewport,
        dim: 0.0,
        window: None,
    }
}

#[test]
fn image_lands_on_its_cells_and_is_clipped_to_its_pane() {
    // Two panes side by side, 10 columns each (80 px).
    let mut a = term(10, 4, (8, 16));
    let mut b = term(10, 4, (8, 16));
    // A 24 x 16 image at row 1, column 8: it would reach column 10, one
    // column past the pane's edge.
    a.advance(b"\x1b[2;9H");
    place(&mut a, "C=1", 24, 16, RED);
    let mut r = renderer(160, 64, 1.0);
    let now = Instant::now();
    let (va, vb) = (vp(0, 0, 80, 64), vp(80, 0, 80, 64));
    r.capture_view(A, &mut a, &view(0), va, now);
    r.capture_view(B, &mut b, &view(0), vb, now);
    let mut soft = SoftBackend::new();
    let img = draw(&mut r, &mut soft, &[sv(A, va), sv(B, vb)]);
    assert_eq!(px(&img, 64, 16), RED, "first cell");
    assert_eq!(px(&img, 79, 31), RED, "last pixel inside the pane");
    assert_ne!(px(&img, 80, 16), RED, "clipped at the pane edge");
    assert_ne!(px(&img, 64, 15), RED, "row above");
    assert_ne!(px(&img, 64, 32), RED, "row below");
    assert_eq!(r.stats().image_quads, 1);
}

#[test]
fn unchanged_frames_upload_nothing_and_reuse_textures() {
    let mut t = term(10, 4, (8, 16));
    place(&mut t, "C=1", 8, 16, RED);
    let mut r = renderer(80, 64, 1.0);
    let now = Instant::now();
    let v = vp(0, 0, 80, 64);
    assert!(r.capture_view(A, &mut t, &view(0), v, now).changed);
    let scene_views = [sv(A, v)];
    let scene = Scene {
        views: &scene_views,
        chrome: &[],
        overlay: &[],
        clear_outside_views: false,
    };
    {
        let p = r.prepare_scene(CAPS, &scene);
        let f = p.frame();
        assert_eq!(f.image_textures.len(), 1);
        assert_eq!(f.image_uploads.len(), 1);
    }
    assert!(!r.capture_view(A, &mut t, &view(0), v, now).changed);
    let p = r.prepare_scene(CAPS, &scene);
    let f = p.frame();
    assert!(f.image_textures.is_empty() && f.image_uploads.is_empty());
    assert_eq!(f.passes[0].images_over.len(), 1);
}

#[test]
fn scrolling_into_scrollback_and_back() {
    let mut t = term(10, 4, (8, 16));
    t.advance(b"\x1b[2;1H");
    place(&mut t, "C=1", 8, 16, RED);
    // Five lines down: the image's row (1) scrolls to row -2 (history).
    t.advance(b"\x1b[4;1H\n\n\n");
    let mut r = renderer(80, 64, 1.0);
    let now = Instant::now();
    let v = vp(0, 0, 80, 64);
    let mut soft = SoftBackend::new();
    r.capture_view(A, &mut t, &view(0), v, now);
    let img = draw(&mut r, &mut soft, &[sv(A, v)]);
    assert!(
        img.pixels.as_chunks::<4>().0.iter().all(|p| *p != RED),
        "scrolled out"
    );
    // Scrolled back by 3 rows, the image's row (-2) shows as viewport row 1.
    r.capture_view(A, &mut t, &view(3), v, now);
    let img = draw(&mut r, &mut soft, &[sv(A, v)]);
    assert_eq!(px(&img, 4, 16 + 8), RED);
    assert_ne!(px(&img, 4, 8), RED);
}

#[test]
fn z_layers_against_text_and_backgrounds() {
    let mut t = term(10, 4, (8, 16));
    // A non-default background in cell (0, 0), text in cell (0, 1).
    t.advance(b"\x1b[44m \x1b[0m\x1b[1;2HX\x1b[1;1H");
    let blue_bg = t.palette_color(4);
    place(&mut t, "C=1,z=-1073741825", 16, 16, RED);
    let mut r = renderer(80, 64, 1.0);
    let v = vp(0, 0, 80, 64);
    r.capture_view(A, &mut t, &view(0), v, Instant::now());
    let mut soft = SoftBackend::new();
    let img = draw(&mut r, &mut soft, &[sv(A, v)]);
    let [br, bg, bb] = [blue_bg.r, blue_bg.g, blue_bg.b];
    assert_eq!(
        px(&img, 4, 8),
        [br, bg, bb, 255],
        "under the cell background"
    );
    assert_eq!(
        px(&img, 15, 15),
        RED,
        "visible where the background is default"
    );

    // Under text: the glyph's pixels draw over the image.
    let mut t = term(10, 4, (8, 16));
    t.advance(b"\x1b[1;1HXXXX\x1b[1;1H");
    place(&mut t, "C=1,z=-5", 32, 16, RED);
    r.capture_view(A, &mut t, &view(0), v, Instant::now());
    let under = draw(&mut r, &mut soft, &[sv(A, v)]);
    let mut t = term(10, 4, (8, 16));
    t.advance(b"\x1b[1;1HXXXX\x1b[1;1H");
    place(&mut t, "C=1,z=5", 32, 16, RED);
    r.capture_view(A, &mut t, &view(0), v, Instant::now());
    let over = draw(&mut r, &mut soft, &[sv(A, v)]);
    let red_under = (0..32 * 16)
        .filter(|i| px(&under, i % 32, i / 32) == RED)
        .count();
    let red_over = (0..32 * 16)
        .filter(|i| px(&over, i % 32, i / 32) == RED)
        .count();
    assert_eq!(red_over, 32 * 16, "over the text: all red");
    assert!(red_under < red_over, "under the text: glyphs show");
}

#[test]
fn cell_size_changes_scale_the_image_with_the_text() {
    // Placed with 8 x 16 cells, drawn at scale 2 (16 x 32 cells): twice
    // the size, same cells.
    let mut t = term(10, 4, (8, 16));
    t.advance(b"\x1b[2;2H");
    place(&mut t, "C=1", 8, 16, RED);
    let mut r = renderer(160, 128, 2.0);
    let v = vp(0, 0, 160, 128);
    r.capture_view(A, &mut t, &view(0), v, Instant::now());
    let mut soft = SoftBackend::new();
    let img = draw(&mut r, &mut soft, &[sv(A, v)]);
    assert_eq!(px(&img, 16, 32), RED);
    assert_eq!(px(&img, 31, 63), RED);
    assert_ne!(px(&img, 32, 32), RED);
    assert_ne!(px(&img, 16, 64), RED);
}

#[test]
fn downscaled_images_use_a_mip_level() {
    let mut t = term(10, 4, (8, 16));
    // 64 x 128 pixels into one cell: a 1/8 reduction, level 3 (8 x 16).
    place(&mut t, "C=1,c=1,r=1", 64, 128, RED);
    let mut r = renderer(80, 64, 1.0);
    let v = vp(0, 0, 80, 64);
    r.capture_view(A, &mut t, &view(0), v, Instant::now());
    let scene_views = [sv(A, v)];
    let scene = Scene {
        views: &scene_views,
        chrome: &[],
        overlay: &[],
        clear_outside_views: false,
    };
    let p = r.prepare_scene(CAPS, &scene);
    let f = p.frame();
    assert_eq!(
        (f.image_textures[0].width, f.image_textures[0].height),
        (8, 16)
    );
    let mut img = Image::default();
    SoftBackend::new().draw(&f, &mut img).unwrap();
    assert_eq!(px(&img, 4, 8), RED);
}

#[test]
fn upload_budget_defers_and_idle_textures_are_freed() {
    // Three 2048 x 2048 images: 16 MiB each, 32 MiB per frame.
    let mut t = term(40, 10, (8, 16));
    for col in [1, 11, 21] {
        t.advance(format!("\x1b[1;{col}H").as_bytes());
        place(&mut t, "C=1", 2048, 2048, RED);
    }
    let mut r = renderer(320, 160, 1.0);
    let v = vp(0, 0, 320, 160);
    let now = Instant::now();
    r.capture_view(A, &mut t, &view(0), v, now);
    let views = [sv(A, v)];
    let mut soft = SoftBackend::new();
    draw(&mut r, &mut soft, &views);
    let first = r.stats();
    assert_eq!(first.image_uploads_deferred, 1);
    assert_eq!(first.image_quads, 2);
    draw(&mut r, &mut soft, &views);
    assert_eq!(r.stats().image_uploads_deferred, 0);
    assert_eq!(r.stats().image_quads, 3);
    // The images leave the screen: their textures go after the idle limit.
    t.advance(b"\x1b[2J");
    r.capture_view(A, &mut t, &view(0), v, now);
    for _ in 0..=crate::images::IMAGE_TEXTURE_IDLE_FRAMES + 1 {
        draw(&mut r, &mut soft, &views);
    }
    assert_eq!(r.stats().image_texture_bytes, 0);
}

#[test]
fn gpu_loss_reuploads() {
    let mut t = term(10, 4, (8, 16));
    place(&mut t, "C=1", 8, 16, RED);
    let mut r = renderer(80, 64, 1.0);
    let v = vp(0, 0, 80, 64);
    r.capture_view(A, &mut t, &view(0), v, Instant::now());
    let mut soft = SoftBackend::new();
    draw(&mut r, &mut soft, &[sv(A, v)]);
    soft.reset();
    r.invalidate_gpu();
    let img = draw(&mut r, &mut soft, &[sv(A, v)]);
    assert_eq!(px(&img, 4, 8), RED);
}

/// A whole renderer frame with images as an image golden: two panes with
/// text, an image under the text in the left pane, a scaled image over the
/// text in the right pane clipped by the pane edge (`src/soft/goldens/`,
/// `RENDER_BLESS=1` regenerates).
#[test]
fn golden_image_split() {
    let mut a = term(10, 4, (8, 16));
    let mut b = term(10, 4, (8, 16));
    a.advance(b"hello\r\nimages\x1b[1;1H");
    b.advance(b"\x1b[32mright pane\r\ntext\x1b[0m\x1b[2;7H");
    let gradient: Vec<u8> = (0..16 * 16)
        .flat_map(|i| [(i % 16 * 16) as u8, (i / 16 * 16) as u8, 200, 255])
        .collect();
    let send = |t: &mut Terminal, keys: &str| {
        t.advance(
            format!(
                "\x1b_Ga=T,f=32,s=16,v=16,q=2,{keys};{}\x1b\\",
                b64(&gradient)
            )
            .as_bytes(),
        );
        decode(t);
    };
    send(&mut a, "C=1,z=-1,c=6,r=2");
    send(&mut b, "C=1,c=6,r=3");
    let mut r = renderer(160, 64, 1.0);
    let now = Instant::now();
    let (va, vb) = (vp(0, 0, 80, 64), vp(80, 0, 80, 64));
    r.capture_view(A, &mut a, &view(0), va, now);
    r.capture_view(B, &mut b, &view(0), vb, now);
    let img = draw(&mut r, &mut SoftBackend::new(), &[sv(A, va), sv(B, vb)]);
    let png = crate::soft::scenes::encode_png(&img);
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/soft/goldens/image_split.png");
    if std::env::var_os("RENDER_BLESS").is_some() {
        std::fs::write(&path, &png).unwrap();
        return;
    }
    let want = std::fs::read(&path).expect("golden present (RENDER_BLESS=1 creates it)");
    assert!(want == png, "image_split differs from its golden");
}

/// A view that draws a part of its grid from a later column and row: an
/// image that begins left of and above the part is cut at the part's first
/// cell, and the cells shown have the pixels they have in the picture of
/// the whole grid.
#[test]
fn image_in_a_part_of_a_grid() {
    // A 48 x 48 gradient, one texel per pixel: 6 columns by 3 rows from
    // column 2 of row 1.
    let gradient: Vec<u8> = (0..48 * 48)
        .flat_map(|i| [(i % 48 * 5) as u8, (i / 48 * 5) as u8, 200, 255])
        .collect();
    let screen = || {
        let mut t = term(12, 6, (8, 16));
        t.advance(b"text\x1b[2;3H");
        let enc = b64(&gradient);
        let chunks: Vec<&[u8]> = enc.as_bytes().chunks(4096).collect();
        for (i, c) in chunks.iter().enumerate() {
            let more = u8::from(i + 1 < chunks.len());
            let head = if i == 0 {
                format!("\x1b_Ga=T,f=32,s=48,v=48,q=2,C=1,m={more};")
            } else {
                format!("\x1b_Gm={more};")
            };
            t.advance(head.as_bytes());
            t.advance(c);
            t.advance(b"\x1b\\");
        }
        decode(&mut t);
        t
    };
    let picture = |view: SceneView| {
        let mut r = renderer(160, 96, 1.0);
        let mut t = screen();
        r.capture_view(A, &mut t, &self::view(0), view.viewport, Instant::now());
        draw(&mut r, &mut SoftBackend::new(), &[view])
    };
    let crop = |img: &Image, [x, y, w, h]: [u32; 4]| -> Vec<[u8; 4]> {
        (y..y + h)
            .flat_map(|py| (x..x + w).map(move |qx| px(img, qx, py)))
            .collect()
    };
    let whole = picture(sv(A, vp(0, 0, 160, 96)));
    // The image is there: its first and last pixel.
    assert_eq!(px(&whole, 16, 16), [0, 0, 200, 255]);
    assert_eq!(px(&whole, 63, 63), [235, 235, 200, 255]);
    // Columns 4..10 of rows 2..5 at (40, 16).
    let part = picture(SceneView {
        window: Some(GridWindow {
            col: 4,
            row: 2,
            cols: 6,
            rows: 3,
        }),
        ..sv(A, vp(40, 16, 48, 48))
    });
    assert_eq!(
        crop(&part, [40, 16, 48, 48]),
        crop(&whole, [32, 32, 48, 48])
    );
    // The image's texel (16, 16) is the first one shown.
    assert_eq!(px(&part, 40, 16), [80, 80, 200, 255]);
    let clear = px(&part, 0, 0);
    for y in 0..part.height {
        for x in 0..part.width {
            let inside = (40..88).contains(&x) && (16..64).contains(&y);
            assert!(inside || px(&part, x, y) == clear, "({x}, {y})");
        }
    }
}
