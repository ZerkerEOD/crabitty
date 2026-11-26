//! Multi-view frames, chrome and overlay items, highlights and opacity
//! (daily-driver spec sections 3.4, 4.3, 5.4, 6.4, 14.4, 16), with the fake
//! font source. Image goldens of whole scenes are in `record.rs`.

use std::time::Instant;

use crabitty_text::Scale;
use crabitty_vt_core::grid::Rgb;
use crabitty_vt_core::{Config, Size, Terminal};

use crate::testfont::FakeFonts;
use crate::tests::{check, dump};
use crate::view::HighlightColors;
use crate::{
    Backend, BackendCaps, ChromeIcon, ChromeItem, ChromeText, GlyphSource, GridGeometry,
    GridWindow, Highlight, HighlightKind, Image, Preedit, RectKind, RenderOptions, Renderer, Scene,
    SceneView, SoftBackend, Span, SurfaceSize, TextAlign, ViewInput, ViewKey, Viewport,
};

const CAPS: BackendCaps = BackendCaps {
    max_texture_size: 4096,
    transparent: false,
};

const A: ViewKey = ViewKey(1);
const B: ViewKey = ViewKey(2);
const C: ViewKey = ViewKey(3);

fn term(cols: u16, rows: u16, bytes: &[u8]) -> Terminal {
    let mut t = Terminal::new(Config {
        size: Size::new(cols, rows),
        ..Config::default()
    });
    t.advance(bytes);
    t
}

fn view(focused: bool) -> ViewInput<'static> {
    ViewInput {
        scroll_back: 0,
        selection: &[],
        preedit: None,
        banner: None,
        focused,
        cursor_blink_on: true,
        highlights: &[],
    }
}

fn surface(width: u32, height: u32) -> SurfaceSize {
    SurfaceSize {
        width,
        height,
        scale: Scale(1.0),
    }
}

fn renderer(width: u32, height: u32, options: RenderOptions) -> Renderer<FakeFonts> {
    Renderer::new(FakeFonts::new(1.0), options, surface(width, height))
}

fn vp(x: u32, y: u32, w: u32, h: u32) -> Viewport {
    Viewport {
        rect: [x, y, w, h],
        padding: 0,
    }
}

fn sv(key: ViewKey, viewport: Viewport) -> SceneView {
    SceneView {
        key,
        viewport,
        dim: 0.0,
        window: None,
    }
}

fn scene<'a>(
    views: &'a [SceneView],
    chrome: &'a [ChromeItem],
    overlay: &'a [ChromeItem],
) -> Scene<'a> {
    Scene {
        views,
        chrome,
        overlay,
        clear_outside_views: false,
    }
}

fn rect(rect: [f32; 4], color: [u8; 4]) -> ChromeItem {
    ChromeItem::Rect {
        rect,
        color,
        kind: RectKind::Solid,
        border: 0.0,
    }
}

fn text(s: &str, rect: [f32; 4], align: TextAlign) -> ChromeItem {
    ChromeItem::Text(ChromeText {
        text: s.into(),
        rect,
        color: [255, 255, 255, 255],
        align,
        bold: false,
    })
}

// ------------------------------------------------- Phase 2 compatibility

/// With one view covering the surface and nothing else, `prepare_scene`
/// produces exactly the Phase 2 frame.
#[test]
fn single_view_scene_equals_the_phase_2_frame() {
    let screens: [&[u8]; 5] = [
        b"a\x1b[31mb\x1b[42m c\x1b[0m\r\n\x1b[7mi\x1b[0;2mf\x1b[0m",
        b"\x1b[4:1ma\x1b[4:3mc\x1b[0;9;53mf\x1b[0;8;44;4mg\x1b[0m\x1b[?25l",
        "中🙂-> x\x1b[?25l".as_bytes(),
        b"\x1b#6ab\r\n\x1b[2;3H",
        b"\x1b]11;rgb:10/20/30\x07\x1b[?5hab",
    ];
    let pe = crate::Preedit {
        text: "ab".into(),
        caret: Some(1),
        highlight: Some((0, 1)),
    };
    let views = [
        view(true),
        view(false),
        ViewInput {
            banner: Some("bad"),
            preedit: Some(&pe),
            ..view(true)
        },
    ];
    for bytes in screens {
        for v in &views {
            let mut t1 = term(8, 3, bytes);
            let mut t2 = term(8, 3, bytes);
            let opts = RenderOptions {
                opacity: 0.8,
                ..RenderOptions::default()
            };
            let fonts = FakeFonts::new(1.25);
            let (w, h) = GridGeometry::surface_for(t1.size(), &fonts.metrics(), 2, Scale(1.25));
            let s = SurfaceSize {
                width: w,
                height: h,
                scale: Scale(1.25),
            };
            let mut r1 = Renderer::new(fonts, opts.clone(), s);
            let mut r2 = Renderer::new(FakeFonts::new(1.25), opts, s);
            let now = Instant::now();
            r1.capture(&mut t1, v, now);
            let whole = Viewport {
                rect: [0, 0, w, h],
                padding: 2,
            };
            r2.capture_view(ViewKey::PRIMARY, &mut t2, v, whole, now);
            let a = dump(&r1.prepare_frame(CAPS).frame());
            let views = [sv(ViewKey::PRIMARY, whole)];
            let b = dump(&r2.prepare_scene(CAPS, &scene(&views, &[], &[])).frame());
            assert_eq!(a, b);
        }
    }
}

// ------------------------------------------------------------- many views

/// Two panes side by side with a divider: each grid at its viewport, the
/// focused pane's block cursor, the other pane's hollow cursor, the divider
/// in the chrome pass.
#[test]
fn two_panes_side_by_side() {
    let mut r = renderer(160, 32, RenderOptions::default());
    let mut a = term(10, 2, b"ab");
    let mut b = term(9, 2, b"cd");
    let now = Instant::now();
    let (va, vb) = (vp(0, 0, 80, 32), vp(81, 0, 79, 32));
    r.capture_view(A, &mut a, &view(true), va, now);
    r.capture_view(B, &mut b, &view(false), vb, now);
    let views = [sv(A, va), sv(B, vb)];
    let chrome = [rect([80.0, 0.0, 1.0, 32.0], [34, 34, 34, 255])];
    let got = dump(&r.prepare_scene(CAPS, &scene(&views, &chrome, &[])).frame());
    check(
        &got,
        "
        frame 160x32 clear=000000ff reset=false
        page 0 Mask8 1024x1024
        upload p0 [0, 0, 6, 10] sum=5880
        upload p0 [7, 0, 6, 10] sum=5940
        upload p0 [14, 0, 6, 10] sum=6000
        upload p0 [21, 0, 6, 10] sum=6060
        pass 0
        below 16 0 8 16 e5e5e5ff solid [0.0, 0.0]
        glyph 1 2 6 10 uv=[0, 0, 6, 10] e5e5e5ff p0 f0
        glyph 9 2 6 10 uv=[7, 0, 6, 10] e5e5e5ff p0 f0
        glyph 82 2 6 10 uv=[14, 0, 6, 10] e5e5e5ff p0 f0
        glyph 90 2 6 10 uv=[21, 0, 6, 10] e5e5e5ff p0 f0
        above 97 0 8 16 e5e5e5ff hollow [1.0, 0.0]
        pass 1
        below 80 0 1 32 222222ff solid [0.0, 0.0]
        pass 2
        ",
    );
}

/// Panes showing the same rows share the row cache, the glyph cache and
/// the atlas: rows are shaped once and glyphs uploaded once.
#[test]
fn panes_share_rows_glyphs_and_atlas() {
    let mut r = renderer(160, 32, RenderOptions::default());
    let mut a = term(10, 2, b"ab");
    let mut b = term(10, 2, b"ab");
    let now = Instant::now();
    let (va, vb) = (vp(0, 0, 80, 32), vp(80, 0, 80, 32));
    r.capture_view(A, &mut a, &view(true), va, now);
    r.capture_view(B, &mut b, &view(true), vb, now);
    let views = [sv(A, va), sv(B, vb)];
    let p = r.prepare_scene(CAPS, &scene(&views, &[], &[]));
    assert_eq!(p.frame().uploads.len(), 2);
    assert_eq!(p.frame().passes[0].glyphs.len(), 4);
    drop(p);
    let s = r.stats();
    assert_eq!((s.row_cache_misses, s.row_cache_hits), (2, 2));
    assert_eq!(r.fonts().shaped_rows, 2);
    // Nothing changed: nothing is looked up, shaped or uploaded.
    r.capture_view(A, &mut a, &view(true), va, now);
    r.capture_view(B, &mut b, &view(true), vb, now);
    let p = r.prepare_scene(CAPS, &scene(&views, &[], &[]));
    assert!(p.frame().uploads.is_empty());
    drop(p);
    let s = r.stats();
    assert_eq!((s.row_cache_misses, s.row_cache_hits), (0, 0));
    // A view drawn at a new place (divider drag) needs no new rows.
    let moved = [sv(A, vp(0, 0, 60, 32)), sv(B, vp(61, 0, 99, 32))];
    let p = r.prepare_scene(CAPS, &scene(&moved, &[], &[]));
    let xs: Vec<f32> = p.frame().passes[0]
        .glyphs
        .iter()
        .map(|g| g.rect[0])
        .collect();
    assert_eq!(xs, [1.0, 9.0, 62.0, 70.0]);
    drop(p);
    assert_eq!(r.fonts().shaped_rows, 2);
}

/// A 2×2 split: every pane's rows go to its own viewport with padding, in
/// scene order.
#[test]
fn four_panes_with_padding() {
    let mut r = renderer(200, 100, RenderOptions::default());
    let now = Instant::now();
    let keys = [A, B, C, ViewKey(4)];
    let vps = [
        Viewport {
            rect: [0, 0, 99, 49],
            padding: 2,
        },
        Viewport {
            rect: [100, 0, 100, 49],
            padding: 2,
        },
        Viewport {
            rect: [0, 50, 99, 50],
            padding: 2,
        },
        Viewport {
            rect: [100, 50, 100, 50],
            padding: 2,
        },
    ];
    let mut terms: Vec<Terminal> = (0..4)
        .map(|i| term(10, 2, format!("{}\x1b[?25l", (b'a' + i) as char).as_bytes()))
        .collect();
    for ((k, v), t) in keys.iter().zip(vps).zip(&mut terms) {
        r.capture_view(*k, t, &view(true), v, now);
    }
    let views: Vec<SceneView> = keys.iter().zip(vps).map(|(k, v)| sv(*k, v)).collect();
    let p = r.prepare_scene(CAPS, &scene(&views, &[], &[]));
    let pos: Vec<[f32; 2]> = p.frame().passes[0]
        .glyphs
        .iter()
        .map(|g| [g.rect[0], g.rect[1]])
        .collect();
    assert_eq!(pos, [[3.0, 4.0], [103.0, 4.0], [3.0, 54.0], [103.0, 54.0]]);
}

/// Closed panes release their state; a pane captured again after that is
/// captured in full.
#[test]
fn retain_views_releases_closed_panes() {
    let mut r = renderer(240, 48, RenderOptions::default());
    let now = Instant::now();
    let vps = [vp(0, 0, 80, 48), vp(80, 0, 80, 48), vp(160, 0, 80, 48)];
    let mut terms: Vec<Terminal> = ["one\r\n1", "two\r\n2", "six\r\n6"]
        .iter()
        .map(|s| term(10, 3, s.as_bytes()))
        .collect();
    let keys = [A, B, C];
    for ((k, v), t) in keys.iter().zip(vps).zip(&mut terms) {
        r.capture_view(*k, t, &view(true), v, now);
    }
    let views: Vec<SceneView> = keys.iter().zip(vps).map(|(k, v)| sv(*k, v)).collect();
    drop(r.prepare_scene(CAPS, &scene(&views, &[], &[])));
    assert_eq!(r.view_keys(), keys);
    assert!(r.row_cache_len() <= 18);

    r.retain_views(&[B]);
    assert_eq!(r.view_keys(), [B]);
    // Views without state are skipped; the cache shrinks to B's bound.
    let p = r.prepare_scene(CAPS, &scene(&views, &[], &[]));
    let xs: Vec<f32> = p.frame().passes[0]
        .glyphs
        .iter()
        .map(|g| g.rect[0])
        .collect();
    assert!(xs.iter().all(|x| (80.0..160.0).contains(x)), "{xs:?}");
    drop(p);
    assert!(r.row_cache_len() <= 6, "{}", r.row_cache_len());

    let o = r.capture_view(A, &mut terms[0], &view(true), vps[0], now);
    assert!(o.changed);
    assert_eq!(r.stats().rows_captured, 3);
    assert_eq!(r.view_keys(), [B, A]);
}

/// Inactive panes are dimmed with their default background at the given
/// alpha, before the chrome items.
#[test]
fn inactive_pane_dim() {
    let mut r = renderer(160, 32, RenderOptions::default());
    let mut a = term(10, 2, b"a");
    let mut b = term(10, 2, b"\x1b]11;rgb:20/40/60\x07b");
    let now = Instant::now();
    let (va, vb) = (vp(0, 0, 80, 32), vp(80, 0, 80, 32));
    r.capture_view(A, &mut a, &view(true), va, now);
    r.capture_view(B, &mut b, &view(false), vb, now);
    let views = [
        sv(A, va),
        SceneView {
            dim: 0.5,
            ..sv(B, vb)
        },
    ];
    let chrome = [rect([0.0, 0.0, 1.0, 1.0], [255, 0, 0, 255])];
    let p = r.prepare_scene(CAPS, &scene(&views, &chrome, &[]));
    let f = p.frame();
    // B's background differs from A's: an opaque rectangle in the grid
    // pass; the dim is B's background at 50%.
    assert_eq!(
        backgrounds(&f, 80.0),
        [([80.0, 0.0, 80.0, 32.0], [0x20, 0x40, 0x60, 255])]
    );
    let chrome_pass = &f.passes[1];
    assert_eq!(chrome_pass.below[0].rect, [80.0, 0.0, 80.0, 32.0]);
    assert_eq!(chrome_pass.below[0].color, [0x10, 0x20, 0x30, 128]);
    assert_eq!(chrome_pass.below[1].color, [255, 0, 0, 255]);
}

/// Grid-pass rectangles `width` pixels wide (view backgrounds).
fn backgrounds(f: &crate::Frame<'_>, width: f32) -> Vec<([f32; 4], [u8; 4])> {
    f.passes[0]
        .below
        .iter()
        .filter(|b| b.rect[2] == width)
        .map(|b| (b.rect, b.color))
        .collect()
}

// ------------------------------------------------------------- highlights

/// Search matches, the current match, the selection (wins) and a hovered
/// link (underline only) on one row.
#[test]
fn search_highlights_selection_and_link_hover() {
    let mut r = renderer(
        80,
        16,
        RenderOptions {
            padding: 0,
            ..RenderOptions::default()
        },
    );
    let mut t = term(10, 1, b"hello wor\x1b[?25l");
    let hl = |start, end, kind| Highlight {
        span: Span { row: 0, start, end },
        kind,
    };
    let marks = [
        hl(0, 2, HighlightKind::SearchMatch),
        hl(3, 5, HighlightKind::LinkHover),
        hl(6, 8, HighlightKind::SearchMatch),
        hl(6, 8, HighlightKind::SearchCurrent),
    ];
    let sel = [Span {
        row: 0,
        start: 1,
        end: 2,
    }];
    let v = ViewInput {
        selection: &sel,
        highlights: &marks,
        ..view(true)
    };
    r.capture(&mut t, &v, Instant::now());
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    let below: Vec<([f32; 4], [u8; 4])> = f.passes[0]
        .below
        .iter()
        .map(|b| (b.rect, b.color))
        .collect();
    assert_eq!(
        below,
        [
            ([0.0, 0.0, 8.0, 16.0], [0x7a, 0x00, 0x12, 255]),
            ([8.0, 0.0, 8.0, 16.0], [0x44, 0x44, 0x66, 255]),
            ([48.0, 0.0, 16.0, 16.0], [0xe5, 0x24, 0x3b, 255]),
        ]
    );
    let colors: Vec<[u8; 4]> = f.passes[0].glyphs.iter().map(|g| g.color).collect();
    assert_eq!(colors[0], [0xed, 0xed, 0xed, 255], "match text");
    assert_eq!(colors[1], [0xe5, 0xe5, 0xe5, 255], "selection keeps text");
    assert_eq!(colors[6], [0, 0, 0, 255], "current match text");
    let above: Vec<[f32; 4]> = f.passes[0].above.iter().map(|a| a.rect).collect();
    assert_eq!(above, [[24.0, 13.0, 16.0, 1.0]], "link underline");
    drop(p);

    // New colours apply on the next capture.
    r.set_highlight_colors(HighlightColors {
        search_match_bg: Rgb::new(1, 2, 3),
        search_match_fg: None,
        ..HighlightColors::default()
    });
    r.capture(&mut t, &v, Instant::now());
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    assert_eq!(f.passes[0].below[0].color, [1, 2, 3, 255]);
    assert_eq!(f.passes[0].glyphs[0].color, [0xe5, 0xe5, 0xe5, 255]);
}

#[test]
fn highlight_changes_recapture_only_their_rows() {
    let mut r = renderer(80, 48, RenderOptions::default());
    let mut t = term(10, 3, b"a\r\nb\r\nc");
    let now = Instant::now();
    r.capture(&mut t, &view(true), now);
    let marks = [Highlight {
        span: Span {
            row: 1,
            start: 0,
            end: 1,
        },
        kind: HighlightKind::SearchMatch,
    }];
    let v = ViewInput {
        highlights: &marks,
        ..view(true)
    };
    assert!(r.capture(&mut t, &v, now).changed);
    assert_eq!(r.stats().rows_captured, 1);
    assert!(!r.capture(&mut t, &v, now).changed);
    assert_eq!(r.stats().rows_captured, 0);
    r.capture(&mut t, &view(true), now);
    assert_eq!(r.stats().rows_captured, 1);
}

// ---------------------------------------------------------------- chrome

fn overlay_glyph_x(r: &mut Renderer<FakeFonts>, items: &[ChromeItem]) -> Vec<[f32; 2]> {
    let p = r.prepare_scene(CAPS, &scene(&[], items, &[]));
    p.frame().passes[1]
        .glyphs
        .iter()
        .map(|g| [g.rect[0], g.rect[1]])
        .collect()
}

/// Chrome text: primary face, aligned in its box, centred vertically,
/// control characters dropped, ellipsised when too long.
#[test]
fn chrome_text_alignment_and_ellipsis() {
    let mut r = renderer(200, 40, RenderOptions::default());
    assert_eq!(r.chrome_text_width("hello"), 40);
    let at = |align| text("hel\u{7}lo", [10.0, 0.0, 80.0, 20.0], align);
    // The fake glyph is 1 px right of the pen and 2 px below the cell top;
    // the cell is centred in the 20 px box (top 2).
    let start = overlay_glyph_x(&mut r, &[at(TextAlign::Start)]);
    assert_eq!(start.len(), 5);
    assert_eq!(start[0], [11.0, 4.0]);
    assert_eq!(start[4], [43.0, 4.0]);
    assert_eq!(
        overlay_glyph_x(&mut r, &[at(TextAlign::Center)])[0],
        [31.0, 4.0]
    );
    assert_eq!(
        overlay_glyph_x(&mut r, &[at(TextAlign::End)])[0],
        [51.0, 4.0]
    );
    // Five columns fit: four characters and the ellipsis.
    let long = text("hello world", [0.0, 0.0, 47.0, 16.0], TextAlign::Start);
    assert_eq!(overlay_glyph_x(&mut r, &[long]).len(), 5);
    assert_eq!(crate::renderer::fit_text("hello world", 5), "hell…");
    assert_eq!(crate::renderer::fit_text("中文字", 3), "中…");
    assert_eq!(crate::renderer::fit_text("ab", 0), "");
    // A box narrower than one cell draws nothing.
    let none = text("x", [0.0, 0.0, 7.0, 16.0], TextAlign::Start);
    assert!(overlay_glyph_x(&mut r, &[none]).is_empty());
}

/// Translucent chrome text (an unfocused window's caption at 60%) and
/// bold text.
#[test]
fn chrome_text_alpha_and_bold() {
    let mut r = renderer(200, 40, RenderOptions::default());
    let item = |alpha, bold| {
        ChromeItem::Text(ChromeText {
            text: "a".into(),
            rect: [0.0, 0.0, 80.0, 16.0],
            color: [200, 100, 0, alpha],
            align: TextAlign::Start,
            bold,
        })
    };
    let p = r.prepare_scene(CAPS, &scene(&[], &[item(153, false)], &[]));
    assert_eq!(p.frame().passes[1].glyphs[0].color, [120, 60, 0, 153]);
    drop(p);
    let p = r.prepare_scene(CAPS, &scene(&[], &[item(255, true)], &[]));
    assert_eq!(p.frame().passes[1].glyphs[0].color, [200, 100, 0, 255]);
    // Bold is a different glyph key: a new upload.
    assert_eq!(p.frame().uploads.len(), 1);
}

/// Items are drawn in list order: a rectangle after text starts a new pass.
#[test]
fn items_draw_in_list_order() {
    let mut r = renderer(200, 40, RenderOptions::default());
    let mut t = term(10, 2, b"x");
    let v = vp(0, 0, 200, 40);
    r.capture_view(A, &mut t, &view(true), v, Instant::now());
    let chrome = [
        rect([0.0, 0.0, 10.0, 10.0], [1, 1, 1, 255]),
        rect([0.0, 0.0, 10.0, 10.0], [2, 2, 2, 255]),
        text("t", [0.0, 0.0, 40.0, 16.0], TextAlign::Start),
        rect([0.0, 0.0, 10.0, 10.0], [3, 3, 3, 255]),
        ChromeItem::Icon {
            icon: ChromeIcon::Close,
            rect: [0.0, 0.0, 10.0, 10.0],
            color: [255, 255, 255, 255],
        },
    ];
    let overlay = [ChromeItem::Rect {
        rect: [5.0, 5.0, 20.0, 20.0],
        color: [0, 0, 255, 128],
        kind: RectKind::Hollow,
        border: 2.0,
    }];
    let views = [sv(A, v)];
    let p = r.prepare_scene(CAPS, &scene(&views, &chrome, &overlay));
    let f = p.frame();
    let shape: Vec<(usize, usize, usize)> = f
        .passes
        .iter()
        .map(|p| (p.below.len(), p.glyphs.len(), p.above.len()))
        .collect();
    // grid, chrome (2 rects + text), chrome (rect + icon), view overlays,
    // overlay.
    assert_eq!(
        shape,
        [(1, 1, 0), (2, 1, 0), (1, 1, 0), (0, 0, 0), (1, 0, 0)]
    );
    let o = f.passes[4].below[0];
    assert_eq!(
        o.color,
        [0, 0, 128, 128],
        "straight colours are premultiplied"
    );
    assert_eq!((o.kind, o.param), (RectKind::Hollow as u32, [2.0, 0.0]));
}

/// Icons are rasterised once per size into the shared atlas and centred in
/// their box.
#[test]
fn icons_are_cached_and_centred() {
    let mut r = renderer(200, 40, RenderOptions::default());
    let icon = |icon, rect| ChromeItem::Icon {
        icon,
        rect,
        color: [255, 255, 255, 255],
    };
    let items = [
        icon(ChromeIcon::Close, [0.0, 0.0, 30.0, 10.0]),
        icon(ChromeIcon::Close, [40.0, 0.0, 10.0, 10.0]),
        icon(ChromeIcon::Bell, [60.0, 0.0, 10.0, 10.0]),
    ];
    let p = r.prepare_scene(CAPS, &scene(&[], &items, &[]));
    let f = p.frame();
    assert_eq!(f.uploads.len(), 2);
    let rects: Vec<[f32; 4]> = f.passes[1].glyphs.iter().map(|g| g.rect).collect();
    // A 1 px stroke at scale 1: the 10 px boxes draw 9 px squares, so the
    // centred strokes fall on whole pixels.
    assert_eq!(
        rects,
        [
            [11.0, 1.0, 9.0, 9.0],
            [41.0, 1.0, 9.0, 9.0],
            [61.0, 1.0, 9.0, 9.0]
        ]
    );
    drop(p);
    let p = r.prepare_scene(CAPS, &scene(&[], &items, &[]));
    assert!(p.frame().uploads.is_empty());
    drop(p);
    let bigger = [icon(ChromeIcon::Close, [0.0, 0.0, 12.0, 12.0])];
    assert_eq!(
        r.prepare_scene(CAPS, &scene(&[], &bigger, &[]))
            .frame()
            .uploads
            .len(),
        1
    );
    // Degenerate boxes draw nothing and never panic.
    let bad = [
        icon(ChromeIcon::Add, [0.0, 0.0, 0.5, 10.0]),
        icon(ChromeIcon::Add, [f32::NAN, 0.0, 10.0, 10.0]),
        icon(ChromeIcon::Add, [0.0, 0.0, f32::INFINITY, 1e9]),
    ];
    let p = r.prepare_scene(CAPS, &scene(&[], &bad, &[]));
    assert!(p.frame().passes[1].glyphs.is_empty());
}

// -------------------------------------------------------------- opacity

/// `window.opacity` multiplies the default background only (spec 16).
#[test]
fn opacity_applies_to_the_default_background_only() {
    let opts = RenderOptions {
        opacity: 0.8,
        ..RenderOptions::default()
    };
    let mut r = renderer(160, 32, opts.clone());
    let mut a = term(10, 2, b"\x1b[41ma");
    let now = Instant::now();
    let (va, vb) = (vp(0, 0, 80, 32), vp(80, 0, 80, 32));
    r.capture_view(A, &mut a, &view(true), va, now);
    let views = [sv(A, va)];
    let p = r.prepare_scene(CAPS, &scene(&views, &[], &[]));
    let f = p.frame();
    assert_eq!(f.clear, [0, 0, 0, 204]);
    assert_eq!(f.passes[0].below[0].color, [0xcd, 0, 0, 255]);
    drop(p);

    // Two panes with different default backgrounds: a transparent clear and
    // each pane's translucent background once.
    let mut b = term(10, 2, b"\x1b]11;rgb:ff/ff/ff\x07b");
    r.capture_view(B, &mut b, &view(true), vb, now);
    let views = [sv(A, va), sv(B, vb)];
    let p = r.prepare_scene(CAPS, &scene(&views, &[], &[]));
    let f = p.frame();
    assert_eq!(f.clear, [0, 0, 0, 0]);
    assert_eq!(
        backgrounds(&f, 80.0),
        [
            ([0.0, 0.0, 80.0, 32.0], [0, 0, 0, 204]),
            ([80.0, 0.0, 80.0, 32.0], [204, 204, 204, 204]),
        ]
    );
    drop(p);

    // Opaque: the first pane's background clears, the other draws its own.
    r.set_options(RenderOptions::default());
    r.capture_view(A, &mut a, &view(true), va, now);
    r.capture_view(B, &mut b, &view(true), vb, now);
    let p = r.prepare_scene(CAPS, &scene(&views, &[], &[]));
    let f = p.frame();
    assert_eq!(f.clear, [0, 0, 0, 255]);
    assert_eq!(
        backgrounds(&f, 80.0),
        [([80.0, 0.0, 80.0, 32.0], [255, 255, 255, 255])]
    );
}

// ------------------------------------------------------- italic overhang

/// Spec 14.4: an italic overhang reaches into a blank cell on the left,
/// never into a drawn one and never past the pane's left edge.
#[test]
fn italic_overhang_reaches_a_blank_left_cell() {
    let x_of = |bytes: &[u8]| {
        let mut r = renderer(120, 16, RenderOptions::default());
        let mut t = term(10, 1, bytes);
        let v = vp(40, 0, 80, 16);
        r.capture_view(A, &mut t, &view(true), v, Instant::now());
        let views = [sv(A, v)];
        let p = r.prepare_scene(CAPS, &scene(&views, &[], &[]));
        let g = *p.frame().passes[0].glyphs.last().unwrap();
        (g.rect, g.uv)
    };
    // Blank on the left: the full bitmap, 3 px left of the pen.
    let (rect, uv) = x_of(b" \x1b[3mf\x1b[?25l");
    assert_eq!((rect[0], rect[2], uv[2]), (45.0, 6.0, 6));
    // A drawn cell on the left: clipped to the cell.
    let (rect, uv) = x_of(b"a\x1b[3mf\x1b[?25l");
    assert_eq!((rect[0], rect[2], uv[2]), (48.0, 3.0, 3));
    // Column 0: clipped at the pane's left edge.
    let (rect, uv) = x_of(b"\x1b[3mf\x1b[?25l");
    assert_eq!((rect[0], rect[2], uv[2]), (40.0, 3.0, 3));
}

// ------------------------------------------------------ a part of a grid

/// `sv` drawing only `part` of its grid.
fn part_of(key: ViewKey, viewport: Viewport, part: [u16; 4]) -> SceneView {
    let [col, row, cols, rows] = part;
    SceneView {
        window: Some(GridWindow {
            col,
            row,
            cols,
            rows,
        }),
        ..sv(key, viewport)
    }
}

/// One view of `term` on a 160 × 96 surface, drawn with the soft back end.
fn picture(term: &mut Terminal, input: &ViewInput<'_>, view: SceneView) -> Image {
    let mut r = renderer(160, 96, RenderOptions::default());
    r.capture_view(A, term, input, view.viewport, Instant::now());
    let views = [view];
    let p = r.prepare_scene(CAPS, &scene(&views, &[], &[]));
    let mut img = Image::default();
    SoftBackend::new()
        .draw(&p.frame(), &mut img)
        .expect("a valid frame");
    img
}

fn pixel(img: &Image, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * img.width + x) * 4) as usize;
    img.pixels[i..i + 4].try_into().unwrap()
}

/// The pixels of `[x, y, w, h]`, row by row.
fn crop(img: &Image, [x, y, w, h]: [u32; 4]) -> Vec<[u8; 4]> {
    (y..y + h)
        .flat_map(|py| (x..x + w).map(move |px| pixel(img, px, py)))
        .collect()
}

/// Twelve columns and five rows with a coloured run, an underlined row and
/// wide characters; the cursor at column 5 of row 2.
const PART_SCREEN: &str = "abcdefghijkl\r\n\
    m\x1b[41mnopqrs\x1b[0mtuvwx\r\n\
    \x1b[4mABCDEFGHIJKL\x1b[0m\r\n\
    yz\u{4e2d}\u{4e2d}\u{4e2d}\u{4e2d}12\r\n\
    0123456789AB\x1b[3;6H";

/// A view that draws columns 3..9 of rows 1..4 at (40, 16) shows exactly
/// the pixels those cells have in the picture of the whole grid, and
/// nothing outside them: the coloured run, the underline and the wide
/// characters at both edges are cut at the edge.
#[test]
fn a_part_of_a_grid_is_that_part_of_the_whole_picture() {
    for focused in [true, false] {
        let whole = picture(
            &mut term(12, 5, PART_SCREEN.as_bytes()),
            &view(focused),
            sv(A, vp(0, 0, 160, 96)),
        );
        let part = picture(
            &mut term(12, 5, PART_SCREEN.as_bytes()),
            &view(focused),
            part_of(A, vp(40, 16, 48, 48), [3, 1, 6, 3]),
        );
        let shown = [40, 16, 48, 48];
        assert_eq!(
            crop(&part, shown),
            crop(&whole, [24, 16, 48, 48]),
            "focused {focused}"
        );
        // The cursor is among them (a cell that differs from an empty one).
        assert_ne!(pixel(&part, 40 + 2 * 8, 16 + 16), pixel(&part, 0, 0));
        // Nothing is drawn outside the cells shown.
        let clear = pixel(&part, 0, 0);
        for y in 0..part.height {
            for x in 0..part.width {
                let inside = (40..88).contains(&x) && (16..64).contains(&y);
                assert!(inside || pixel(&part, x, y) == clear, "({x}, {y})");
            }
        }
    }
}

/// A part that is the whole grid gives the frame the view gives without a
/// part, for every cursor shape, a double-width line, patterned underlines
/// and a pre-edit: the two ways of assembling a view agree.
#[test]
fn the_whole_grid_as_a_part_is_the_same_frame() {
    let screens: [&[u8]; 5] = [
        PART_SCREEN.as_bytes(),
        b"\x1b#6wide\r\n\x1b[4:3mcurly\x1b[0m \x1b[4:4mdots\x1b[0m\x1b[1;3H",
        b"bar\x1b[5 q\x1b[1;2H",
        b"under\x1b[3 q\x1b[1;2H",
        b"\x1b[3mf\x1b[0m hidden\x1b[?25l",
    ];
    let pre = Preedit {
        text: "ka".into(),
        caret: Some(1),
        highlight: Some((0, 1)),
    };
    for bytes in screens {
        for focused in [true, false] {
            for preedit in [None, Some(&pre)] {
                let input = ViewInput {
                    preedit,
                    banner: Some("note"),
                    ..view(focused)
                };
                let v = vp(16, 16, 96, 80);
                let frame = |view: SceneView| {
                    let mut r = renderer(160, 96, RenderOptions::default());
                    let mut t = term(12, 5, bytes);
                    r.capture_view(A, &mut t, &input, v, Instant::now());
                    let views = [view];
                    dump(&r.prepare_scene(CAPS, &scene(&views, &[], &[])).frame())
                };
                assert_eq!(frame(part_of(A, v, [0, 0, 12, 5])), frame(sv(A, v)));
                // A part larger than the grid is cut to the grid.
                assert_eq!(frame(part_of(A, v, [0, 0, 40, 40])), frame(sv(A, v)));
            }
        }
    }
}

/// The banner lies over the top row drawn, as wide as the part; the
/// pre-edit is drawn at the cursor's place in the part, and not at all
/// when the cursor is outside it.
#[test]
fn overlays_of_a_part() {
    let pre = Preedit {
        text: "ka".into(),
        caret: None,
        highlight: None,
    };
    let v = vp(40, 16, 48, 48);
    let clear = |img: &Image| pixel(img, 0, 0);

    let input = ViewInput {
        banner: Some("note"),
        ..view(true)
    };
    let mut t = term(12, 5, PART_SCREEN.as_bytes());
    let img = picture(&mut t, &input, part_of(A, v, [3, 1, 6, 3]));
    let banner = pixel(&img, 40, 16);
    assert_ne!(banner, clear(&img));
    assert_eq!(pixel(&img, 87, 31), banner, "as wide as the part");
    assert_eq!(pixel(&img, 39, 16), clear(&img));
    assert_eq!(pixel(&img, 88, 16), clear(&img));
    assert_eq!(pixel(&img, 40, 15), clear(&img));

    // The pre-edit at the cursor (column 5 of row 2): the same pixels as
    // in the picture of the whole grid.
    let input = ViewInput {
        preedit: Some(&pre),
        ..view(true)
    };
    let whole = picture(
        &mut term(12, 5, PART_SCREEN.as_bytes()),
        &input,
        sv(A, vp(0, 0, 160, 96)),
    );
    let part = picture(
        &mut term(12, 5, PART_SCREEN.as_bytes()),
        &input,
        part_of(A, v, [3, 1, 6, 3]),
    );
    assert_eq!(
        crop(&part, [40, 16, 48, 48]),
        crop(&whole, [24, 16, 48, 48])
    );
    let without = picture(
        &mut term(12, 5, PART_SCREEN.as_bytes()),
        &view(true),
        part_of(A, v, [3, 1, 6, 3]),
    );
    assert_ne!(part.pixels, without.pixels, "the pre-edit is drawn");

    // The cursor outside the part (rows 3..5 do not hold row 2): the same
    // picture with and without a pre-edit.
    let with = picture(
        &mut term(12, 5, PART_SCREEN.as_bytes()),
        &input,
        part_of(A, v, [3, 3, 6, 2]),
    );
    let without = picture(
        &mut term(12, 5, PART_SCREEN.as_bytes()),
        &view(true),
        part_of(A, v, [3, 3, 6, 2]),
    );
    assert_eq!(with.pixels, without.pixels);
}

/// A glyph that reaches into a blank cell on its left is cut at the first
/// column drawn, in whole texels.
#[test]
fn a_part_cuts_an_overhang_at_its_first_column() {
    let mut r = renderer(120, 16, RenderOptions::default());
    let mut t = term(10, 1, b"  \x1b[3mf\x1b[?25l");
    let v = vp(40, 0, 64, 16);
    r.capture_view(A, &mut t, &view(true), v, Instant::now());
    let views = [part_of(A, v, [2, 0, 8, 1])];
    let p = r.prepare_scene(CAPS, &scene(&views, &[], &[]));
    let g = *p.frame().passes[0].glyphs.last().unwrap();
    // Uncut it would begin 3 px left of the column, at 37.
    assert_eq!((g.rect[0], g.rect[2], g.uv[2]), (40.0, 3.0, 3));
}
