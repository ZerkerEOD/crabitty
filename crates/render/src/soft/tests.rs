//! Soft-backend semantics and image goldens (renderer spec sections 5.6 and
//! 13.2). Goldens live in `src/soft/goldens/`; regenerate them with
//! `RENDER_BLESS=1 cargo test soft::` in crates/render after an intended
//! change, and inspect every changed PNG before committing.

use super::scenes::{self, OwnedFrame, OwnedPass, glyph, pm, rect, shape};
use super::*;
use crate::{AtlasFormat, AtlasPageDesc, AtlasUpload, Pass, RectInstance, RectKind};

fn px(img: &Image, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * img.width + x) * 4) as usize;
    img.pixels[i..i + 4].try_into().unwrap()
}

fn draw_one(frame: &OwnedFrame) -> (Image, FrameStats) {
    let mut b = SoftBackend::new();
    let mut img = Image::new(1, 1);
    let stats = frame.with(|f| b.draw(f, &mut img)).unwrap();
    (img, stats)
}

fn rects_frame(w: u32, h: u32, clear: [u8; 4], rects: Vec<RectInstance>) -> OwnedFrame {
    OwnedFrame {
        size: [w, h],
        clear,
        passes: vec![OwnedPass {
            below: rects,
            ..OwnedPass::default()
        }],
        ..OwnedFrame::default()
    }
}

#[test]
fn goldens() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/soft/goldens");
    let bless = std::env::var_os("RENDER_BLESS").is_some();
    let mut failures = Vec::new();
    for scene in scenes::all() {
        for (i, img) in scenes::run_soft(&scene).iter().enumerate() {
            let name = scenes::frame_name(&scene, i);
            let png = scenes::encode_png(img);
            let path = dir.join(format!("{name}.png"));
            if bless {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(&path, &png).unwrap();
                continue;
            }
            match std::fs::read(&path) {
                Ok(expected) if expected == png => {}
                Ok(expected) => {
                    let out = scenes::dump(&format!("{name}.actual"), img);
                    let detail = scenes::decode_png(&expected)
                        .filter(|e| (e.width, e.height) == (img.width, img.height))
                        .map(|e| format!("{:?}", scenes::diff(&e, img)))
                        .unwrap_or_else(|| "golden unreadable or of another size".into());
                    failures.push(format!("{name}: {detail}; actual at {}", out.display()));
                }
                Err(e) => failures.push(format!("{name}: {} ({e})", path.display())),
            }
        }
    }
    assert!(
        failures.is_empty(),
        "image goldens differ (RENDER_BLESS=1 regenerates):\n{}",
        failures.join("\n")
    );
}

#[test]
fn drawing_is_deterministic_and_repeatable() {
    for scene in scenes::all() {
        let a = scenes::run_soft(&scene);
        let b = scenes::run_soft(&scene);
        assert_eq!(a, b, "{}", scene.name);
    }
}

#[test]
fn png_round_trips() {
    let img = scenes::run_soft(&scenes::glyphs()).remove(0);
    let png = scenes::encode_png(&img);
    assert_eq!(&png[1..4], b"PNG");
    assert_eq!(scenes::decode_png(&png).unwrap(), img);
    // More than one stored block.
    let mut big = Image::new(300, 100);
    big.pixels
        .iter_mut()
        .enumerate()
        .for_each(|(i, p)| *p = i as u8);
    assert_eq!(scenes::decode_png(&scenes::encode_png(&big)).unwrap(), big);
}

#[test]
fn clear_resizes_the_target_and_fills_it() {
    let f = rects_frame(3, 2, [1, 2, 3, 4], vec![]);
    let (img, stats) = draw_one(&f);
    assert_eq!((img.width, img.height), (3, 2));
    assert!(img.pixels.chunks(4).all(|p| p == [1, 2, 3, 4]));
    assert_eq!(stats, FrameStats::default());
}

#[test]
fn source_over_premultiplied_in_srgb_space() {
    // 50% white over opaque black: 0.50196 * 255 = 128.
    let f = rects_frame(
        2,
        1,
        [0, 0, 0, 255],
        vec![rect(0.0, 0.0, 1.0, 1.0, [128, 128, 128, 128])],
    );
    let (img, _) = draw_one(&f);
    assert_eq!(px(&img, 0, 0), [128, 128, 128, 255]);
    assert_eq!(px(&img, 1, 0), [0, 0, 0, 255]);
    // Translucent over translucent: alpha 0.5 + 0.5 * 0.5 = 0.75.
    let f = rects_frame(
        1,
        1,
        [0, 0, 100, 128],
        vec![rect(0.0, 0.0, 1.0, 1.0, [100, 0, 0, 128])],
    );
    let (img, _) = draw_one(&f);
    // b: 100/255 * (1 - 128/255) * 255 = 49.8 -> 50; a: 128 + 128 * 127/255 = 191.75 -> 192.
    assert_eq!(px(&img, 0, 0), [100, 0, 50, 192]);
}

#[test]
fn rect_edges_follow_pixel_centres() {
    // x in [0.5, 2.5): centres 0.5 and 1.5 are inside, 2.5 is not.
    let f = rects_frame(
        4,
        4,
        [0, 0, 0, 255],
        vec![rect(0.5, 1.4, 2.0, 0.2, [255, 255, 255, 255])],
    );
    let (img, _) = draw_one(&f);
    let row: Vec<u8> = (0..4).map(|x| px(&img, x, 1)[0]).collect();
    assert_eq!(row, [255, 255, 0, 0]);
    // A sliver that covers no pixel centre draws nothing.
    let f = rects_frame(
        4,
        4,
        [0, 0, 0, 255],
        vec![rect(0.6, 0.6, 0.8, 0.8, [255, 255, 255, 255])],
    );
    let (img, _) = draw_one(&f);
    assert!(img.pixels.chunks(4).all(|p| p == [0, 0, 0, 255]));
}

#[test]
fn hollow_dotted_dashed_patterns() {
    let white = [255, 255, 255, 255];
    let on = |img: &Image, x, y| px(img, x, y)[0] == 255;
    let f = rects_frame(
        6,
        6,
        [0, 0, 0, 255],
        vec![shape(
            RectKind::Hollow,
            [1.0, 1.0, 4.0, 4.0],
            white,
            1.0,
            0.0,
        )],
    );
    let (img, _) = draw_one(&f);
    assert!(on(&img, 1, 1) && on(&img, 4, 4) && on(&img, 1, 3) && on(&img, 3, 1));
    assert!(!on(&img, 2, 2) && !on(&img, 3, 3) && !on(&img, 0, 0) && !on(&img, 5, 5));

    let f = rects_frame(
        12,
        1,
        [0, 0, 0, 255],
        vec![shape(
            RectKind::Dotted,
            [0.0, 0.0, 12.0, 1.0],
            white,
            2.0,
            0.0,
        )],
    );
    let (img, _) = draw_one(&f);
    let row: Vec<bool> = (0..12).map(|x| on(&img, x, 0)).collect();
    let dots = [true, true, false, false];
    assert!(
        row.iter().enumerate().all(|(i, v)| *v == dots[i % 4]),
        "{row:?}"
    );

    let f = rects_frame(
        12,
        1,
        [0, 0, 0, 255],
        vec![shape(
            RectKind::Dashed,
            [0.0, 0.0, 12.0, 1.0],
            white,
            1.0,
            4.0,
        )],
    );
    let (img, _) = draw_one(&f);
    let row: Vec<bool> = (0..12).map(|x| on(&img, x, 0)).collect();
    let dashes = [true, true, true, true, false, false];
    assert!(
        row.iter().enumerate().all(|(i, v)| *v == dashes[i % 6]),
        "{row:?}"
    );
}

#[test]
fn curly_is_a_periodic_wave_inside_its_rect() {
    let red = [255, 0, 0, 255];
    let f = rects_frame(
        32,
        8,
        [0, 0, 0, 255],
        vec![shape(RectKind::Curly, [0.0, 2.0, 32.0, 4.0], red, 1.0, 8.0)],
    );
    let (img, _) = draw_one(&f);
    // Nothing outside the rectangle.
    for x in 0..32 {
        for y in [0, 1, 6, 7] {
            assert_eq!(px(&img, x, y), [0, 0, 0, 255], "({x},{y})");
        }
    }
    // Period 8: column x and x + 8 are identical.
    for x in 0..24 {
        for y in 2..6 {
            assert_eq!(px(&img, x, y), px(&img, x + 8, y), "({x},{y})");
        }
    }
    // Crest near the top in the first half period, trough near the bottom
    // in the second.
    assert!(px(&img, 2, 2)[0] > 100 && px(&img, 2, 5)[0] == 0);
    assert!(px(&img, 6, 5)[0] > 100 && px(&img, 6, 2)[0] == 0);
}

#[test]
fn mask_glyph_tints_and_colour_glyph_uses_alpha_only() {
    let mut f = OwnedFrame {
        size: [4, 1],
        clear: [0, 0, 0, 255],
        new_pages: vec![
            AtlasPageDesc {
                page: 0,
                format: AtlasFormat::Mask8,
                width: 4,
                height: 1,
            },
            AtlasPageDesc {
                page: 1,
                format: AtlasFormat::Rgba8Premul,
                width: 1,
                height: 1,
            },
        ],
        uploads: vec![
            (0, [0, 0, 4, 1], vec![0, 255, 128, 64]),
            (1, [0, 0, 1, 1], vec![10, 20, 30, 255]),
        ],
        ..OwnedFrame::default()
    };
    let m = scenes::AtlasGlyph {
        page: 0,
        uv: [0, 0, 3, 1],
        format: 0,
    };
    let c = scenes::AtlasGlyph {
        page: 1,
        uv: [0, 0, 1, 1],
        format: 1,
    };
    f.passes = vec![OwnedPass {
        glyphs: vec![
            glyph(0.0, 0.0, 3.0, 1.0, m, [200, 100, 0, 255]),
            glyph(3.0, 0.0, 1.0, 1.0, c, [255, 255, 255, 255]),
        ],
        ..OwnedPass::default()
    }];
    let (img, stats) = draw_one(&f);
    assert_eq!(px(&img, 0, 0), [0, 0, 0, 255]);
    assert_eq!(px(&img, 1, 0), [200, 100, 0, 255]);
    // 200 * 128/255 = 100.39 -> 100; 100 * 128/255 = 50.2 -> 50.
    assert_eq!(px(&img, 2, 0), [100, 50, 0, 255]);
    assert_eq!(px(&img, 3, 0), [10, 20, 30, 255]);
    // One draw per page used.
    assert_eq!(stats.draw_calls, 2);
    assert_eq!(stats.upload_bytes, 8);

    // Colour glyph at half opacity: texel * 128/255; the tint's rgb is ignored.
    f.passes[0].glyphs = vec![glyph(3.0, 0.0, 1.0, 1.0, c, [0, 0, 0, 128])];
    let (img, _) = draw_one(&f);
    // 10*128/255 = 5.02 -> 5 over black (0 * (1 - 0.5)).
    assert_eq!(px(&img, 3, 0), [5, 10, 15, 255]);
}

#[test]
fn glyphs_are_drawn_page_by_page() {
    // Page 1's glyph comes first in the list but page 0 is drawn first, so
    // page 1 ends up on top where they overlap.
    let mut f = OwnedFrame {
        size: [1, 1],
        clear: [0, 0, 0, 255],
        new_pages: vec![
            AtlasPageDesc {
                page: 0,
                format: AtlasFormat::Mask8,
                width: 1,
                height: 1,
            },
            AtlasPageDesc {
                page: 1,
                format: AtlasFormat::Mask8,
                width: 1,
                height: 1,
            },
        ],
        uploads: vec![(0, [0, 0, 1, 1], vec![255]), (1, [0, 0, 1, 1], vec![255])],
        ..OwnedFrame::default()
    };
    let g = |page| scenes::AtlasGlyph {
        page,
        uv: [0, 0, 1, 1],
        format: 0,
    };
    f.passes = vec![OwnedPass {
        glyphs: vec![
            glyph(0.0, 0.0, 1.0, 1.0, g(1), [0, 255, 0, 255]),
            glyph(0.0, 0.0, 1.0, 1.0, g(0), [255, 0, 0, 255]),
        ],
        ..OwnedPass::default()
    }];
    let (img, _) = draw_one(&f);
    assert_eq!(px(&img, 0, 0), [0, 255, 0, 255]);
}

#[test]
fn passes_and_lists_draw_in_order_and_count_draw_calls() {
    let f = OwnedFrame {
        size: [1, 1],
        clear: [0, 0, 0, 255],
        passes: vec![
            OwnedPass {
                below: vec![rect(0.0, 0.0, 1.0, 1.0, [255, 0, 0, 255])],
                above: vec![rect(0.0, 0.0, 1.0, 1.0, [0, 255, 0, 255])],
                ..OwnedPass::default()
            },
            OwnedPass::default(),
            OwnedPass {
                below: vec![rect(0.0, 0.0, 1.0, 1.0, pm(0, 0, 255, 128))],
                ..OwnedPass::default()
            },
        ],
        ..OwnedFrame::default()
    };
    let (img, stats) = draw_one(&f);
    assert_eq!(px(&img, 0, 0), [0, 127, 128, 255]);
    assert_eq!(stats.draw_calls, 3);
}

#[test]
fn malformed_frames_are_errors_not_panics() {
    let page = AtlasPageDesc {
        page: 0,
        format: AtlasFormat::Mask8,
        width: 4,
        height: 4,
    };
    type Upload = (u16, [u16; 4], Vec<u8>);
    let cases: Vec<(&str, Vec<AtlasPageDesc>, Vec<Upload>)> = vec![
        (
            "upload to a missing page",
            vec![],
            vec![(0, [0, 0, 1, 1], vec![1])],
        ),
        (
            "upload outside the page",
            vec![page],
            vec![(0, [3, 3, 2, 2], vec![1; 4])],
        ),
        (
            "short upload data",
            vec![page],
            vec![(0, [0, 0, 2, 2], vec![1; 3])],
        ),
        (
            "page with a gap",
            vec![AtlasPageDesc { page: 2, ..page }],
            vec![],
        ),
        (
            "oversized page",
            vec![AtlasPageDesc {
                width: 8192,
                ..page
            }],
            vec![],
        ),
    ];
    for (what, new_pages, uploads) in cases {
        let f = OwnedFrame {
            size: [2, 2],
            new_pages,
            uploads,
            ..OwnedFrame::default()
        };
        let mut b = SoftBackend::new();
        let mut img = Image::new(2, 2);
        let r = f.with(|f| b.draw(f, &mut img));
        assert!(matches!(r, Err(BackendError::Device(_))), "{what}: {r:?}");
    }
    // A glyph on a page that does not exist, or outside its page.
    for uv in [[0u16, 0, 1, 1], [3, 3, 2, 2]] {
        let f = OwnedFrame {
            size: [2, 2],
            new_pages: vec![page],
            passes: vec![OwnedPass {
                glyphs: vec![glyph(
                    0.0,
                    0.0,
                    1.0,
                    1.0,
                    scenes::AtlasGlyph {
                        page: if uv[0] == 0 { 5 } else { 0 },
                        uv,
                        format: 0,
                    },
                    [255; 4],
                )],
                ..OwnedPass::default()
            }],
            ..OwnedFrame::default()
        };
        let mut b = SoftBackend::new();
        let mut img = Image::new(2, 2);
        let r = f.with(|f| b.draw(f, &mut img));
        assert!(matches!(r, Err(BackendError::Device(_))), "{uv:?}: {r:?}");
    }
}

#[test]
fn non_finite_and_huge_geometry_is_skipped_or_clipped() {
    let f = rects_frame(
        4,
        4,
        [0, 0, 0, 255],
        vec![
            rect(f32::NAN, 0.0, 2.0, 2.0, [255; 4]),
            rect(0.0, 0.0, f32::INFINITY, 2.0, [255; 4]),
            rect(-1e30, 2.0, 2e30, 1.0, [255; 4]),
        ],
    );
    let (img, _) = draw_one(&f);
    assert_eq!(px(&img, 0, 0), [0, 0, 0, 255]);
    assert!((0..4).all(|x| px(&img, x, 2) == [255; 4]));
}

#[test]
fn reset_drops_pages() {
    let mut b = SoftBackend::new();
    let mut img = Image::new(1, 1);
    let mut f = OwnedFrame {
        size: [1, 1],
        ..OwnedFrame::default()
    };
    scenes::atlas_setup(&mut f);
    f.with(|f| b.draw(f, &mut img)).unwrap();
    b.reset();
    let g = OwnedFrame {
        size: [1, 1],
        uploads: vec![(0, [0, 0, 1, 1], vec![1])],
        ..OwnedFrame::default()
    };
    assert!(g.with(|f| b.draw(f, &mut img)).is_err());
}

#[test]
fn frame_struct_is_usable_directly() {
    // The borrowed form, without the owned helpers.
    let rects = [rect(0.0, 0.0, 1.0, 1.0, [9, 9, 9, 255])];
    let passes = [Pass {
        below: &rects,
        ..Pass::default()
    }];
    let uploads: [AtlasUpload<'_>; 0] = [];
    let frame = Frame {
        size: [1, 1],
        clear: [0; 4],
        reset_atlas: false,
        new_pages: &[],
        uploads: &uploads,
        passes: &passes,
        ..Frame::default()
    };
    let mut img = Image::default();
    SoftBackend::new().draw(&frame, &mut img).unwrap();
    assert_eq!(img.pixels, [9, 9, 9, 255]);
}
