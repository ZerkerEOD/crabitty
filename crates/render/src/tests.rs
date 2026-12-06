//! Renderer tests on whole frames (renderer spec section 13.2: frame
//! goldens compare `Frame` contents as text, not pixels), with the fake
//! font source from `testfont`.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use crabitty_text::Scale;
use crabitty_vt_core::grid::Rgb;
use crabitty_vt_core::term::CursorShape;
use crabitty_vt_core::{Config, Size, Terminal};

use crate::testfont::{FAIL_CHAR, FakeFonts, ICON_CHAR};
use crate::{
    BackendCaps, Frame, GlyphSource, GridGeometry, Preedit, RectKind, RenderOptions, Renderer,
    SYNC_TIMEOUT, Span, SurfaceSize, ViewInput,
};

const CAPS: BackendCaps = BackendCaps {
    max_texture_size: 4096,
    transparent: false,
};

fn term(cols: u16, rows: u16, bytes: &[u8]) -> Terminal {
    let mut t = Terminal::new(Config {
        size: Size::new(cols, rows),
        ..Config::default()
    });
    t.advance(bytes);
    t
}

fn renderer_for(t: &Terminal, scale: f32, options: RenderOptions) -> Renderer<FakeFonts> {
    let fonts = FakeFonts::new(scale);
    let (w, h) =
        GridGeometry::surface_for(t.size(), &fonts.metrics(), options.padding, Scale(scale));
    Renderer::new(
        fonts,
        options,
        SurfaceSize {
            width: w,
            height: h,
            scale: Scale(scale),
        },
    )
}

fn view() -> ViewInput<'static> {
    ViewInput {
        scroll_back: 0,
        selection: &[],
        preedit: None,
        banner: None,
        focused: true,
        cursor_blink_on: true,
        highlights: &[],
    }
}

fn hex(c: [u8; 4]) -> String {
    format!("{:02x}{:02x}{:02x}{:02x}", c[0], c[1], c[2], c[3])
}

fn kind(k: u32) -> &'static str {
    match k {
        0 => "solid",
        1 => "hollow",
        2 => "curly",
        3 => "dotted",
        4 => "dashed",
        _ => "?",
    }
}

/// The text form of a frame used by the goldens.
pub(crate) fn dump(f: &Frame<'_>) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "frame {}x{} clear={} reset={}",
        f.size[0],
        f.size[1],
        hex(f.clear),
        f.reset_atlas
    );
    for p in f.new_pages {
        let _ = writeln!(s, "page {} {:?} {}x{}", p.page, p.format, p.width, p.height);
    }
    for u in f.uploads {
        let sum: u32 = u.data.iter().map(|b| u32::from(*b)).sum();
        let _ = writeln!(s, "upload p{} {:?} sum={sum}", u.page, u.rect);
    }
    let r = |v: [f32; 4]| format!("{} {} {} {}", v[0], v[1], v[2], v[3]);
    for (i, p) in f.passes.iter().enumerate() {
        let _ = writeln!(s, "pass {i}");
        for b in p.below {
            let _ = writeln!(
                s,
                "  below {} {} {} {:?}",
                r(b.rect),
                hex(b.color),
                kind(b.kind),
                b.param
            );
        }
        for g in p.glyphs {
            let _ = writeln!(
                s,
                "  glyph {} uv={:?} {} p{} f{}",
                r(g.rect),
                g.uv,
                hex(g.color),
                g.page,
                g.format
            );
        }
        for a in p.above {
            let _ = writeln!(
                s,
                "  above {} {} {} {:?}",
                r(a.rect),
                hex(a.color),
                kind(a.kind),
                a.param
            );
        }
    }
    s
}

fn frame_text(r: &mut Renderer<FakeFonts>, t: &mut Terminal, v: &ViewInput<'_>) -> String {
    r.capture(t, v, Instant::now());
    dump(&r.prepare_frame(CAPS).frame())
}

pub(crate) fn check(got: &str, want: &str) {
    let want: String = want
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| {
            if l.starts_with("frame")
                || l.starts_with("page")
                || l.starts_with("upload")
                || l.starts_with("pass")
            {
                format!("{l}\n")
            } else {
                format!("  {l}\n")
            }
        })
        .collect();
    assert_eq!(got, want, "\n--- got ---\n{got}--- want ---\n{want}");
}

// ---------------------------------------------------------------------------
// Frame goldens.

/// Plain text, a palette colour, a background run, inverse, faint and the
/// focused block cursor. 6×2 cells of 8×16 px, padding 2.
#[test]
fn golden_basic_screen() {
    let mut t = term(
        6,
        2,
        b"a\x1b[31mb\x1b[42m c\x1b[0m\r\n\x1b[7mi\x1b[0;2mf\x1b[0m",
    );
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    let got = frame_text(&mut r, &mut t, &view());
    // Glyph 'a' (0x61): 6×10 at left 1, top 10 → x 2+1, y 2+12-10.
    // SGR 42 keeps the red foreground for " c". The cursor is at row 1
    // col 2 (after "if"), on a blank cell: a block in the cell foreground.
    check(
        &got,
        "
        frame 52x36 clear=000000ff reset=false
        page 0 Mask8 1024x1024
        upload p0 [0, 0, 6, 10] sum=5880
        upload p0 [7, 0, 6, 10] sum=5940
        upload p0 [14, 0, 6, 10] sum=6000
        upload p0 [21, 0, 6, 10] sum=6360
        upload p0 [28, 0, 6, 10] sum=6180
        pass 0
        below 18 2 16 16 00cd00ff solid [0.0, 0.0]
        below 2 18 8 16 e5e5e5ff solid [0.0, 0.0]
        below 18 18 8 16 e5e5e5ff solid [0.0, 0.0]
        glyph 3 4 6 10 uv=[0, 0, 6, 10] e5e5e5ff p0 f0
        glyph 11 4 6 10 uv=[7, 0, 6, 10] cd0000ff p0 f0
        glyph 27 4 6 10 uv=[14, 0, 6, 10] cd0000ff p0 f0
        glyph 3 20 6 10 uv=[21, 0, 6, 10] 000000ff p0 f0
        glyph 11 20 6 10 uv=[28, 0, 6, 10] 73737380 p0 f0
        pass 1
        ",
    );
}

/// Every underline style, strike-through and overline, plus invisible text
/// (no glyph, no decoration, background kept).
#[test]
fn golden_decorations() {
    let mut t = term(
        8,
        1,
        b"\x1b[4:1ma\x1b[4:2mb\x1b[4:3mc\x1b[4:4md\x1b[4:5me\x1b[0;9;53mf\x1b[0;8;44;4mg\x1b[0m\x1b[?25l",
    );
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    let got = frame_text(&mut r, &mut t, &view());
    check(
        &got,
        "
        frame 68x20 clear=000000ff reset=false
        page 0 Mask8 1024x1024
        upload p0 [0, 0, 6, 10] sum=5880
        upload p0 [7, 0, 6, 10] sum=5940
        upload p0 [14, 0, 6, 10] sum=6000
        upload p0 [21, 0, 6, 10] sum=6060
        upload p0 [28, 0, 6, 10] sum=6120
        upload p0 [35, 0, 6, 10] sum=6180
        pass 0
        below 50 2 8 16 0000eeff solid [0.0, 0.0]
        glyph 3 4 6 10 uv=[0, 0, 6, 10] e5e5e5ff p0 f0
        glyph 11 4 6 10 uv=[7, 0, 6, 10] e5e5e5ff p0 f0
        glyph 19 4 6 10 uv=[14, 0, 6, 10] e5e5e5ff p0 f0
        glyph 27 4 6 10 uv=[21, 0, 6, 10] e5e5e5ff p0 f0
        glyph 35 4 6 10 uv=[28, 0, 6, 10] e5e5e5ff p0 f0
        glyph 43 4 6 10 uv=[35, 0, 6, 10] e5e5e5ff p0 f0
        above 2 15 8 1 e5e5e5ff solid [0.0, 0.0]
        above 10 15 8 1 e5e5e5ff solid [0.0, 0.0]
        above 10 17 8 1 e5e5e5ff solid [0.0, 0.0]
        above 18 14 8 3 e5e5e5ff curly [1.0, 8.0]
        above 26 15 8 1 e5e5e5ff dotted [1.0, 0.0]
        above 34 15 8 1 e5e5e5ff dashed [1.0, 4.0]
        above 42 9 8 1 e5e5e5ff solid [0.0, 0.0]
        above 42 2 8 1 e5e5e5ff solid [0.0, 0.0]
        pass 1
        ",
    );
}

/// A wide CJK cluster spans two cells; a colour glyph uses format 1 and an
/// alpha-only colour; a glyph whose rasterisation fails draws the
/// replacement box (once rasterised, never retried).
#[test]
fn golden_wide_colour_and_failed() {
    let s = format!("中🙂{FAIL_CHAR}\x1b[?25l");
    let mut t = term(6, 1, s.as_bytes());
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    let got = frame_text(&mut r, &mut t, &view());
    check(
        &got,
        "
        frame 52x20 clear=000000ff reset=false
        page 0 Mask8 1024x1024
        page 1 Rgba8Premul 1024x1024
        upload p0 [0, 0, 16, 12] sum=35520
        upload p1 [0, 0, 16, 16] sum=68608
        pass 0
        glyph 2 2 16 12 uv=[0, 0, 16, 12] e5e5e5ff p0 f0
        glyph 18 2 16 16 uv=[0, 0, 16, 16] ffffffff p1 f1
        above 35 3 6 14 e5e5e5ff hollow [1.0, 0.0]
        pass 1
        ",
    );
    let rasterized = r.fonts().rasterized;
    t.advance(b"\r\n");
    let _ = frame_text(&mut r, &mut t, &view());
    assert_eq!(r.fonts().rasterized, rasterized, "failed glyphs are cached");
}

// ---------------------------------------------------------------------------
// Wide, squeezed and overflowing glyphs.

fn glyph_rects(r: &mut Renderer<FakeFonts>, t: &mut Terminal, v: &ViewInput<'_>) -> Vec<[f32; 4]> {
    r.capture(t, v, Instant::now());
    let p = r.prepare_frame(CAPS);
    p.frame().passes[0].glyphs.iter().map(|g| g.rect).collect()
}

#[test]
fn wide_char_in_one_column_terminal_is_clipped_to_its_cell() {
    let mut t = term(1, 2, "中".as_bytes());
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    r.capture(&mut t, &view(), Instant::now());
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    let g = f.passes[0].glyphs[0];
    // The bitmap is 16 px wide; the cell is 8.
    assert_eq!(g.rect, [2.0, 2.0, 8.0, 12.0]);
    assert_eq!(g.uv, [0, 0, 8, 12]);
}

#[test]
fn icon_overflows_into_a_blank_cell_only() {
    let s = format!("{ICON_CHAR} {ICON_CHAR}x");
    let mut t = term(6, 1, s.as_bytes());
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    let rects = glyph_rects(&mut r, &mut t, &view());
    // First icon: next cell is a space → 16 px. Second: next is 'x' → 8 px.
    assert_eq!(rects[0], [2.0, 2.0, 16.0, 12.0]);
    assert_eq!(rects[1], [18.0, 2.0, 8.0, 12.0]);
}

#[test]
fn double_width_line_doubles_quads() {
    let mut t = term(6, 1, b"\x1b#6ab\x1b[?25l");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    let rects = glyph_rects(&mut r, &mut t, &view());
    assert_eq!(rects, vec![[4.0, 4.0, 12.0, 10.0], [20.0, 4.0, 12.0, 10.0]]);
}

#[test]
fn double_height_halves_are_clipped() {
    let mut t = term(4, 2, b"\x1b#3a\r\n\x1b#4a\x1b[?25l");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    r.capture(&mut t, &view(), Instant::now());
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    let g = f.passes[0].glyphs;
    assert_eq!(g.len(), 2);
    // Glyph rows 2..12 of the cell doubled: 4..24 over a 32 px pair.
    assert_eq!(g[0].rect, [4.0, 6.0, 12.0, 12.0]);
    assert_eq!(g[0].uv, [0, 0, 6, 6]);
    assert_eq!(g[1].rect, [4.0, 18.0, 12.0, 8.0]);
    assert_eq!(g[1].uv, [0, 6, 6, 4]);
}

// ---------------------------------------------------------------------------
// Shaping breaks.

fn glyph_ids(r: &mut Renderer<FakeFonts>, t: &mut Terminal) -> usize {
    r.capture(t, &view(), Instant::now());
    let p = r.prepare_frame(CAPS);
    p.frame().passes[0].glyphs.len()
}

#[test]
fn ligature_breaks_at_cursor_and_colour_change() {
    let mut t = term(8, 1, b"->");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    assert_eq!(glyph_ids(&mut r, &mut t), 1, "ligature formed");
    // The ligature bitmap spans both cells (2 × 8 − 2 px).
    let rects = glyph_rects(&mut r, &mut t, &view());
    assert_eq!(rects[0][2], 14.0);
    t.advance(b"\x1b[D");
    assert_eq!(glyph_ids(&mut r, &mut t), 2, "cursor on '>' breaks it");
    let mut t = term(8, 1, b"-\x1b[31m>");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    assert_eq!(glyph_ids(&mut r, &mut t), 2, "colour change breaks it");
}

// ---------------------------------------------------------------------------
// Row cache.

#[test]
fn row_cache_hits_and_misses_under_damage() {
    let mut t = term(10, 4, b"one\r\ntwo\r\nthree");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    let v = view();
    r.capture(&mut t, &v, Instant::now());
    drop(r.prepare_frame(CAPS));
    let s = r.stats();
    assert_eq!(s.rows_captured, 4);
    // Four distinct rows (the cursor is on row 2 → its key differs).
    assert_eq!((s.row_cache_hits, s.row_cache_misses), (0, 4));
    let shaped = r.fonts().shaped_rows;

    // Nothing changed: nothing captured or shaped.
    let o = r.capture(&mut t, &v, Instant::now());
    assert!(!o.changed);
    drop(r.prepare_frame(CAPS));
    let s = r.stats();
    assert_eq!(
        (s.rows_captured, s.row_cache_hits, s.row_cache_misses),
        (0, 0, 0)
    );
    assert_eq!(r.fonts().shaped_rows, shaped);

    // One row changes. The cursor visits row 0 and returns, so vt-core
    // damages rows 0 and 2; row 2 is unchanged and hits.
    t.advance(b"\x1b7\x1b[1;1HONE\x1b8");
    let o = r.capture(&mut t, &v, Instant::now());
    assert!(o.changed);
    drop(r.prepare_frame(CAPS));
    let s = r.stats();
    assert_eq!(s.rows_captured, 2);
    assert_eq!((s.row_cache_hits, s.row_cache_misses), (1, 1));
    assert_eq!(
        r.fonts().shaped_rows,
        shaped + 1,
        "only the changed row is shaped"
    );

    // Scroll by one: full damage, rows are ["two", "three", "", "" + cursor].
    // "two" and the blank row 2 were cached before (hits); "three" without
    // the cursor and the blank cursor row are new (misses).
    t.advance(b"\r\n\r\n");
    r.capture(&mut t, &v, Instant::now());
    drop(r.prepare_frame(CAPS));
    let s = r.stats();
    assert_eq!(s.rows_captured, 4);
    assert_eq!((s.row_cache_hits, s.row_cache_misses), (2, 2), "{s:?}");
}

#[test]
fn selection_change_recaptures_only_affected_rows() {
    let mut t = term(10, 4, b"one\r\ntwo\r\nthree\x1b[?25l");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    r.capture(&mut t, &view(), Instant::now());
    drop(r.prepare_frame(CAPS));
    let sel = [Span {
        row: 1,
        start: 0,
        end: 3,
    }];
    let v = ViewInput {
        selection: &sel,
        ..view()
    };
    let o = r.capture(&mut t, &v, Instant::now());
    assert!(o.changed);
    assert_eq!(r.stats().rows_captured, 1);
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    let below = f.passes[0].below;
    assert_eq!(below.len(), 1);
    assert_eq!(below[0].rect, [2.0, 18.0, 24.0, 16.0]);
    assert_eq!(below[0].color, [0x44, 0x44, 0x66, 255]);
}

#[test]
fn row_cache_is_bounded_and_survives_churn() {
    let mut t = term(20, 3, b"");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    for i in 0..200 {
        t.advance(format!("line {i}\r\n").as_bytes());
        r.capture(&mut t, &view(), Instant::now());
        let p = r.prepare_frame(CAPS);
        assert!(p.frame().passes[0].glyphs.len() >= 4);
    }
    assert!(r.row_cache_len() <= 6);
}

#[test]
fn font_generation_change_reshapes_and_resets_atlas() {
    let mut t = term(10, 2, b"hi");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    let _ = frame_text(&mut r, &mut t, &view());
    let shaped = r.fonts().shaped_rows;
    r.fonts_mut().generation += 1;
    r.capture(&mut t, &view(), Instant::now());
    let p = r.prepare_frame(CAPS);
    assert!(p.frame().reset_atlas);
    assert!(!p.frame().uploads.is_empty());
    drop(p);
    assert_eq!(r.fonts().shaped_rows, shaped + 2);
    assert_eq!(r.stats().atlas_resets, 1);
}

// ---------------------------------------------------------------------------
// Atlas eviction.

/// 32² pages hold eight 6×10 glyphs each (7×11 padded); four pages: 32.
const SMALL: BackendCaps = BackendCaps {
    max_texture_size: 32,
    transparent: false,
};

fn letters(from: u32, n: u32) -> String {
    (from..from + n).filter_map(char::from_u32).collect()
}

#[test]
fn atlas_resets_when_full_and_reuploads_the_frame() {
    let mut t = term(40, 2, letters(0x41, 20).as_bytes());
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    r.capture(&mut t, &view(), Instant::now());
    {
        let p = r.prepare_frame(SMALL);
        let f = p.frame();
        assert!(!f.reset_atlas);
        assert_eq!(f.uploads.len(), 20);
        assert_eq!(f.new_pages.len(), 3);
    }
    // Twenty other glyphs: 40 > 32, so the atlas is reset and only this
    // frame's glyphs are uploaded again.
    t.advance(b"\x1b[2J\x1b[H");
    t.advance(letters(0x61, 20).as_bytes());
    r.capture(&mut t, &view(), Instant::now());
    let p = r.prepare_frame(SMALL);
    let f = p.frame();
    assert!(f.reset_atlas);
    assert_eq!(f.uploads.len(), 20);
    assert_eq!(f.new_pages[0].page, 0);
    assert_eq!(f.passes[0].glyphs.len(), 20);
    for g in f.passes[0].glyphs {
        assert!(
            f.uploads.iter().any(|u| u.page == g.page && u.rect == g.uv),
            "every glyph samples texels uploaded after the reset"
        );
    }
    drop(p);
    assert_eq!(r.stats().atlas_resets, 1);
    // The next frame needs nothing new.
    r.capture(&mut t, &view(), Instant::now());
    let p = r.prepare_frame(SMALL);
    assert!(!p.frame().reset_atlas && p.frame().uploads.is_empty());
}

#[test]
fn more_glyphs_than_the_atlas_holds_degrades_without_looping() {
    let mut t = term(40, 2, letters(0x41, 40).as_bytes());
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    r.capture(&mut t, &view(), Instant::now());
    let p = r.prepare_frame(SMALL);
    let f = p.frame();
    assert!(f.passes[0].glyphs.len() <= 32);
    assert!(f.uploads.len() <= 32);
    drop(p);
    assert!(r.stats().atlas_resets <= 1);
}

#[test]
fn gpu_loss_reuploads() {
    let mut t = term(10, 1, b"ab");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    let _ = frame_text(&mut r, &mut t, &view());
    r.invalidate_gpu();
    r.capture(&mut t, &view(), Instant::now());
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    assert!(f.reset_atlas);
    assert_eq!(f.uploads.len(), 2);
    assert_eq!(f.new_pages.len(), 1);
}

// ---------------------------------------------------------------------------
// Cursor and selection geometry at fractional scales.

const SCALES: [f32; 4] = [1.0, 1.25, 1.5, 2.0];

fn cursor_rect(scale: f32, setup: &[u8], focused: bool) -> (GridGeometry, RenderStatsCursor) {
    let mut t = term(10, 3, setup);
    let mut r = renderer_for(&t, scale, RenderOptions::default());
    let v = ViewInput { focused, ..view() };
    r.capture(&mut t, &v, Instant::now());
    let g = r.geometry();
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    let below = f.passes[0]
        .below
        .iter()
        .find(|b| b.color == [0xe5, 0xe5, 0xe5, 255])
        .copied();
    let above = f.passes[0]
        .above
        .iter()
        .find(|b| b.color == [0xe5, 0xe5, 0xe5, 255])
        .copied();
    (g, RenderStatsCursor { below, above })
}

struct RenderStatsCursor {
    below: Option<crate::RectInstance>,
    above: Option<crate::RectInstance>,
}

/// `cursor.shape` applies until the program chooses a shape with DECSCUSR
/// 1-6, and again after DECSCUSR 0 or RIS (spec 7.2).
#[test]
fn configured_cursor_shape_yields_to_decscusr() {
    let bar = RenderOptions {
        cursor_shape: CursorShape::Bar,
        ..RenderOptions::default()
    };
    let shape = |setup: &[u8]| {
        let mut t = term(10, 3, setup);
        let mut r = renderer_for(&t, 1.0, bar.clone());
        r.capture(&mut t, &view(), Instant::now());
        let cell = r.geometry().cell_rect(0, 0).map(|v| v as f32);
        let p = r.prepare_frame(CAPS);
        let f = p.frame();
        let white = |v: &[crate::RectInstance]| {
            v.iter()
                .find(|b| b.color == [0xe5, 0xe5, 0xe5, 255])
                .map(|b| b.rect)
        };
        match (white(f.passes[0].below), white(f.passes[0].above)) {
            (Some(b), None) if b == cell => "block",
            (None, Some(a)) if a[2] < cell[2] => "bar",
            (None, Some(_)) => "underline",
            other => panic!("cursor {other:?}"),
        }
    };
    assert_eq!(shape(b""), "bar", "power-on: the configured shape");
    assert_eq!(
        shape(b"\x1b[2 q"),
        "block",
        "a steady block the program chose"
    );
    assert_eq!(shape(b"\x1b[1 q"), "block");
    assert_eq!(shape(b"\x1b[4 q"), "underline");
    assert_eq!(
        shape(b"\x1b[2 q\x1b[0 q"),
        "bar",
        "DECSCUSR 0 returns to the default"
    );
    assert_eq!(shape(b"\x1b[2 q\x1bc"), "bar", "RIS too");
    assert_eq!(
        shape(b"\x1b[2 q\x1b[!p"),
        "block",
        "DECSTR keeps the choice"
    );
}

/// The cursor drawn in the frame `r` makes of `t`: "block", "bar" or
/// "underline" (the default colours' white cursor).
fn drawn_cursor(r: &mut Renderer<FakeFonts>, t: &mut Terminal) -> &'static str {
    r.capture(t, &view(), Instant::now());
    let cell = r.geometry().cell_rect(0, 0).map(|v| v as f32);
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    let white = |v: &[crate::RectInstance]| {
        v.iter()
            .find(|b| b.color == [0xe5, 0xe5, 0xe5, 255])
            .map(|b| b.rect)
    };
    match (white(f.passes[0].below), white(f.passes[0].above)) {
        (Some(b), None) if b == cell => "block",
        (None, Some(a)) if a[2] < cell[2] => "bar",
        (None, Some(_)) => "underline",
        other => panic!("cursor {other:?}"),
    }
}

/// Broken, this shows a renderer that keeps the cursor shape it was
/// made with after new options are set (a changed `cursor.shape` that
/// never reaches an open window), or `options` that do not say what is
/// in force.
#[test]
fn new_options_change_the_cursor_of_a_view_already_drawn() {
    let mut t = term(10, 3, b"");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    assert_eq!(drawn_cursor(&mut r, &mut t), "block");
    let bar = RenderOptions {
        cursor_shape: CursorShape::Bar,
        ..RenderOptions::default()
    };
    r.set_options(bar.clone());
    assert_eq!(*r.options(), bar);
    assert_eq!(drawn_cursor(&mut r, &mut t), "bar");
}

/// Broken, this shows a pane whose profile names a cursor shape drawn
/// with the window's shape instead, a shape that stays after the pane's
/// profile is gone, or a pane's shape winning over the one its program
/// chose.
#[test]
fn a_view_draws_its_own_cursor_shape_until_its_program_chooses_one() {
    let mut t = term(10, 3, b"");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    let key = crate::ViewKey::PRIMARY;
    assert_eq!(r.view_cursor_shape(key), CursorShape::Block);
    r.set_view_cursor_shape(key, Some(CursorShape::Underline));
    assert_eq!(r.view_cursor_shape(key), CursorShape::Underline);
    assert_eq!(drawn_cursor(&mut r, &mut t), "underline");
    // Another view keeps the options' shape.
    assert_eq!(r.view_cursor_shape(crate::ViewKey(7)), CursorShape::Block);
    // The program's own choice wins, and DECSCUSR 0 gives it back.
    t.advance(b"\x1b[6 q");
    assert_eq!(drawn_cursor(&mut r, &mut t), "bar");
    t.advance(b"\x1b[0 q");
    assert_eq!(drawn_cursor(&mut r, &mut t), "underline");
    // No shape of its own: the options' shape again.
    r.set_view_cursor_shape(key, None);
    assert_eq!(drawn_cursor(&mut r, &mut t), "block");
    // A view dropped forgets its shape.
    r.set_view_cursor_shape(key, Some(CursorShape::Bar));
    r.retain_keys(&[]);
    assert_eq!(r.view_cursor_shape(key), CursorShape::Block);
}

#[test]
fn cursor_geometry_at_fractional_scales() {
    for scale in SCALES {
        let m = FakeFonts::new(scale).metrics();
        let t = f32::from(m.underline_thickness);
        // Cursor at row 1, col 3.
        let at = b"\x1b[2;4H";
        let (g, c) = cursor_rect(scale, at, true);
        let cell = g.cell_rect(3, 1).map(|v| v as f32);
        let b = c.below.expect("block cursor");
        assert_eq!(b.rect, cell, "block at {scale}");
        assert_eq!(b.kind, RectKind::Solid as u32);
        assert_eq!(g.origin.0, (2.0 * scale).round() as u32);

        let (_, c) = cursor_rect(scale, b"\x1b[2;4H\x1b[6 q", true);
        let a = c.above.expect("bar cursor");
        assert_eq!(a.rect, [cell[0], cell[1], t, cell[3]], "bar at {scale}");

        let (_, c) = cursor_rect(scale, b"\x1b[2;4H\x1b[4 q", true);
        let a = c.above.expect("underline cursor");
        assert_eq!(
            a.rect,
            [cell[0], cell[1] + cell[3] - t, cell[2], t],
            "underline at {scale}"
        );

        let (_, c) = cursor_rect(scale, at, false);
        let a = c.above.expect("hollow cursor");
        assert_eq!(a.rect, cell, "hollow at {scale}");
        assert_eq!((a.kind, a.param), (RectKind::Hollow as u32, [t, 0.0]));

        // Every coordinate is a whole pixel.
        for v in cell {
            assert_eq!(v, v.round());
        }
    }
}

#[test]
fn cursor_on_wide_char_covers_both_cells_and_recolours_text() {
    let mut t = term(10, 1, "中\x1b[2D".as_bytes());
    let mut r = renderer_for(
        &t,
        1.0,
        RenderOptions {
            cursor_text: Some(crabitty_vt_core::grid::Rgb::new(1, 2, 3)),
            ..RenderOptions::default()
        },
    );
    r.capture(&mut t, &view(), Instant::now());
    let g = r.geometry();
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    let cur = f.passes[0].below.last().unwrap();
    let cell = g.cell_rect(0, 0);
    assert_eq!(cur.rect, [cell[0] as f32, cell[1] as f32, 16.0, 16.0]);
    assert_eq!(f.passes[0].glyphs[0].color, [1, 2, 3, 255]);
}

#[test]
fn cursor_hidden_by_dectcem_blink_and_preedit() {
    for (setup, blink, pre) in [
        (&b"\x1b[?25l"[..], true, false),
        (&b""[..], false, false),
        (&b""[..], true, true),
    ] {
        let mut t = term(10, 2, setup);
        let mut r = renderer_for(&t, 1.0, RenderOptions::default());
        let pe = Preedit::default();
        let v = ViewInput {
            cursor_blink_on: blink,
            highlights: &[],
            preedit: pre.then_some(&pe),
            ..view()
        };
        r.capture(&mut t, &v, Instant::now());
        let p = r.prepare_frame(CAPS);
        let f = p.frame();
        assert!(f.passes[0].below.is_empty() && f.passes[0].above.is_empty());
    }
}

#[test]
fn selection_geometry_at_fractional_scales() {
    for scale in SCALES {
        let mut t = term(10, 3, b"\x1b[?25l");
        let mut r = renderer_for(&t, scale, RenderOptions::default());
        let sel = [
            Span {
                row: 0,
                start: 2,
                end: 10,
            },
            Span {
                row: 1,
                start: 0,
                end: 4,
            },
        ];
        let v = ViewInput {
            selection: &sel,
            ..view()
        };
        r.capture(&mut t, &v, Instant::now());
        let g = r.geometry();
        let p = r.prepare_frame(CAPS);
        let f = p.frame();
        let b = f.passes[0].below;
        assert_eq!(b.len(), 2, "scale {scale}");
        let c0 = g.cell_rect(2, 0);
        let c1 = g.cell_rect(0, 1);
        let cw = g.cell_width as f32;
        assert_eq!(
            b[0].rect,
            [c0[0] as f32, c0[1] as f32, 8.0 * cw, c0[3] as f32]
        );
        assert_eq!(
            b[1].rect,
            [c1[0] as f32, c1[1] as f32, 4.0 * cw, c1[3] as f32]
        );
    }
}

// ---------------------------------------------------------------------------
// Synchronized output.

#[test]
fn mode_2026_holds_then_releases_with_accumulated_damage() {
    let mut t = term(10, 3, b"\x1b[?25l");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    let t0 = Instant::now();
    r.capture(&mut t, &view(), t0);
    drop(r.prepare_frame(CAPS));

    t.advance(b"\x1b[?2026ha\r\n");
    let o = r.capture(&mut t, &view(), t0);
    assert!(o.held_by_sync && !o.changed);
    assert_eq!(o.wake_at, Some(t0 + SYNC_TIMEOUT));
    t.advance(b"b");
    let o = r.capture(&mut t, &view(), t0 + Duration::from_millis(50));
    assert!(o.held_by_sync);
    assert!(t.damage().is_row_damaged(0), "damage is left in place");
    // The previous frame is still what prepare builds.
    assert!(r.prepare_frame(CAPS).frame().passes[0].glyphs.is_empty());

    t.advance(b"\x1b[?2026l");
    let o = r.capture(&mut t, &view(), t0 + Duration::from_millis(60));
    assert!(o.changed && !o.held_by_sync);
    assert_eq!(r.stats().rows_captured, 2, "both rows changed while held");
    assert_eq!(r.prepare_frame(CAPS).frame().passes[0].glyphs.len(), 2);
}

#[test]
fn mode_2026_times_out() {
    let mut t = term(10, 3, b"\x1b[?25l\x1b[?2026hx");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    let t0 = Instant::now();
    assert!(r.capture(&mut t, &view(), t0).held_by_sync);
    let o = r.capture(&mut t, &view(), t0 + SYNC_TIMEOUT);
    assert!(!o.held_by_sync && o.changed);
    assert_eq!(r.prepare_frame(CAPS).frame().passes[0].glyphs.len(), 1);
}

// ---------------------------------------------------------------------------
// Colours at frame level, scrollback, overlay.

#[test]
fn reverse_video_and_osc_colours_reach_the_frame() {
    let mut t = term(4, 1, b"\x1b]11;rgb:10/20/30\x07\x1b[?25la");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    r.capture(&mut t, &view(), Instant::now());
    assert_eq!(r.prepare_frame(CAPS).frame().clear, [0x10, 0x20, 0x30, 255]);
    t.advance(b"\x1b[?5h");
    r.capture(&mut t, &view(), Instant::now());
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    assert_eq!(f.clear, [0xe5, 0xe5, 0xe5, 255]);
    assert!(
        f.passes[0].below.is_empty(),
        "default cells show the clear colour"
    );
    assert_eq!(f.passes[0].glyphs[0].color, [0x10, 0x20, 0x30, 255]);
}

#[test]
fn bold_is_bright_option_recaptures() {
    let mut t = term(4, 1, b"\x1b[?25l\x1b[1;31ma");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    r.capture(&mut t, &view(), Instant::now());
    let c0 = r.prepare_frame(CAPS).frame().passes[0].glyphs[0].color;
    r.set_options(RenderOptions {
        bold_is_bright: true,
        ..RenderOptions::default()
    });
    let o = r.capture(&mut t, &view(), Instant::now());
    assert!(o.changed);
    let c1 = r.prepare_frame(CAPS).frame().passes[0].glyphs[0].color;
    assert_eq!(c0, [0xcd, 0, 0, 255]);
    assert_eq!(c1, [0xff, 0, 0, 255]);
}

#[test]
fn minimum_contrast_option_recaptures() {
    // Colour 17 of the 256-colour table on the black default background.
    let mut t = term(4, 1, b"\x1b[?25l\x1b[38;5;17ma");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    r.capture(&mut t, &view(), Instant::now());
    let c0 = r.prepare_frame(CAPS).frame().passes[0].glyphs[0].color;
    r.set_options(RenderOptions {
        minimum_contrast: 3.0,
        ..RenderOptions::default()
    });
    let o = r.capture(&mut t, &view(), Instant::now());
    assert!(o.changed);
    let c1 = r.prepare_frame(CAPS).frame().passes[0].glyphs[0].color;
    assert_eq!(c0, [0, 0, 0x5f, 255]);
    assert_eq!(c1, [0x53, 0x53, 0x93, 255]);
}

#[test]
fn minimum_contrast_leaves_hidden_text_hidden() {
    let mut t = term(4, 1, b"\x1b[?25l\x1b[8;4;38;5;17ma");
    let mut r = renderer_for(
        &t,
        1.0,
        RenderOptions {
            minimum_contrast: 3.0,
            ..RenderOptions::default()
        },
    );
    r.capture(&mut t, &view(), Instant::now());
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    assert!(f.passes[0].glyphs.is_empty());
    assert!(f.passes[0].above.is_empty() && f.passes[0].below.is_empty());
}

/// The cursor's colour and the colour of the character under a block
/// cursor are the user's or the program's own and stay as they are. A
/// cursor without a colour of its own takes the colour its cell's text
/// is drawn in.
#[test]
fn minimum_contrast_leaves_the_cursor_colours() {
    let at_three = || RenderOptions {
        minimum_contrast: 3.0,
        cursor_text: Some(Rgb::new(0, 0, 0x10)),
        ..RenderOptions::default()
    };
    // OSC 12: a dark blue cursor, on a dark blue letter.
    let mut t = term(4, 1, b"\x1b]12;rgb:00/00/5f\x07\x1b[38;5;17mab\x1b[1;1H");
    let mut r = renderer_for(&t, 1.0, at_three());
    r.capture(&mut t, &view(), Instant::now());
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    let block = f.passes[0].below.last().expect("the block cursor");
    assert_eq!(block.color, [0, 0, 0x5f, 255]);
    assert_eq!(f.passes[0].glyphs[0].color, [0, 0, 0x10, 255]);
    assert_eq!(f.passes[0].glyphs[1].color, [0x53, 0x53, 0x93, 255]);
    drop(p);
    // No cursor colour: the block is drawn in the text colour shown.
    let mut t = term(4, 1, b"\x1b[38;5;17mab\x1b[1;1H");
    let mut r = renderer_for(&t, 1.0, at_three());
    r.capture(&mut t, &view(), Instant::now());
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    let block = f.passes[0].below.last().expect("the block cursor");
    assert_eq!(block.color, [0x53, 0x53, 0x93, 255]);
    assert_eq!(f.passes[0].glyphs[0].color, [0, 0, 0x10, 255]);
}

/// Text being composed is drawn in the default text colour on the default
/// background, and is kept readable like the cells around it.
#[test]
fn minimum_contrast_covers_composed_text() {
    // OSC 10 and 11: nearly black text on black.
    let dark = b"\x1b]10;rgb:10/10/10\x07\x1b]11;rgb:00/00/00\x07";
    let pe = Preedit {
        text: "ab".into(),
        caret: None,
        highlight: None,
    };
    let v = ViewInput {
        preedit: Some(&pe),
        ..view()
    };
    let colour = |minimum: f32| {
        let mut t = term(10, 2, dark);
        let mut r = renderer_for(
            &t,
            1.0,
            RenderOptions {
                minimum_contrast: minimum,
                ..RenderOptions::default()
            },
        );
        r.capture(&mut t, &v, Instant::now());
        let p = r.prepare_frame(CAPS);
        let o = &p.frame().passes[1];
        (o.glyphs[0].color, o.above[0].color)
    };
    assert_eq!(
        colour(1.0),
        ([0x10, 0x10, 0x10, 255], [0x10, 0x10, 0x10, 255])
    );
    assert_eq!(
        colour(3.0),
        ([0x5a, 0x5a, 0x5a, 255], [0x5a, 0x5a, 0x5a, 255])
    );
}

#[test]
fn scrolled_back_view_shows_history() {
    let mut t = term(10, 2, b"aa\r\nbb\r\ncc\x1b[?25l");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    let v = ViewInput {
        scroll_back: 1,
        ..view()
    };
    r.capture(&mut t, &v, Instant::now());
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    // Rows "aa" (history) and "bb": glyphs at y 4 and 20.
    let ys: Vec<f32> = f.passes[0].glyphs.iter().map(|g| g.rect[1]).collect();
    assert_eq!(ys, vec![4.0, 4.0, 20.0, 20.0]);
    drop(p);
    // New output while scrolled back recaptures the whole view.
    t.advance(b"d");
    r.capture(&mut t, &v, Instant::now());
    assert_eq!(r.stats().rows_captured, 2);
}

#[test]
fn preedit_and_banner_draw_in_the_overlay_pass() {
    let mut t = term(10, 3, b"\x1b[2;3H");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    let pe = Preedit {
        text: "ab".into(),
        caret: Some(1),
        highlight: Some((0, 1)),
    };
    let v = ViewInput {
        preedit: Some(&pe),
        banner: Some("bad"),
        ..view()
    };
    r.capture(&mut t, &v, Instant::now());
    let p = r.prepare_frame(CAPS);
    let f = p.frame();
    assert!(
        f.passes[0].below.is_empty(),
        "grid cursor hidden while composing"
    );
    let o = &f.passes[1];
    // Banner: one full-width red run on row 0; pre-edit: two cells at (2, 1).
    assert_eq!(o.below[0].rect, [2.0, 2.0, 80.0, 16.0]);
    assert_eq!(o.below[0].color, [0xcd, 0, 0, 255]);
    assert_eq!(o.below[1].rect, [18.0, 18.0, 16.0, 16.0]);
    assert_eq!(o.glyphs.len(), 5);
    // Underline, highlight stroke, caret.
    assert_eq!(o.above.len(), 3);
    assert_eq!(o.above[2].rect, [26.0, 18.0, 1.0, 16.0]);
}

#[test]
fn legacy_prepare_returns_the_header_only() {
    let mut t = term(4, 1, b"a");
    let mut r = renderer_for(&t, 1.0, RenderOptions::default());
    r.capture(&mut t, &view(), Instant::now());
    let f = r.prepare(CAPS);
    assert!(f.passes.is_empty() && f.uploads.is_empty());
    // State untouched: the real prepare still uploads.
    assert_eq!(r.prepare_frame(CAPS).frame().uploads.len(), 1);
}
