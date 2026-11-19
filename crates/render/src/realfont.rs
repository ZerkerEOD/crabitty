//! The renderer against the real text stack (renderer spec section 13.2):
//! `FontSystem` with the generated test fonts, not the fake source. Checks
//! the contracts between this crate and the text crate numerically where
//! they are simple (baseline, ligature breaks at the cursor, offset
//! direction, box-drawing continuity) and keeps image goldens of every
//! scene in `src/realfont_goldens/` (`RENDER_BLESS=1` regenerates them;
//! inspect every changed PNG before committing).

use std::time::{Duration, Instant};

use crabitty_text::{
    CellMetrics, Discovery, FontConfig, FontSystem, GlyphKey, Hinting, RasterizedGlyph, Scale,
    ShapeRow, ShapedGlyph, TextError, test_fonts,
};
use crabitty_vt_core::{Config, Size, Terminal};

use crate::{
    Backend, BackendCaps, GlyphSource, GridGeometry, Image, RenderOptions, Renderer, SoftBackend,
    SurfaceSize, ViewInput,
};

const CAPS: BackendCaps = BackendCaps {
    max_texture_size: 4096,
    transparent: false,
};

fn font_config() -> FontConfig {
    FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    }
}

/// TestMono 12 pt at scale 1 (a 10 × 16 cell), with the fallback, COLR and
/// CBDT test fonts installed through file discovery.
fn fonts(with_fallback: bool) -> FontSystem {
    let mut fs = FontSystem::new(&font_config(), Scale(1.0), Some(&test_fonts::mono_record()))
        .expect("TestMono loads");
    if with_fallback {
        let files = [
            "TestFallback-Regular.ttf",
            "TestColor-COLR.ttf",
            "TestEmoji-CBDT.ttf",
        ]
        .iter()
        .map(|f| test_fonts::path(f))
        .collect();
        let mut job = Discovery::spawn_from_files(&font_config(), files);
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(r) = job.try_take() {
                fs.install_discovery(r.expect("discovery over test files"));
                break;
            }
            assert!(Instant::now() < end, "discovery timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fs
}

fn renderer<F: GlyphSource>(fonts: F, cols: u16, rows: u16) -> Renderer<F> {
    let options = RenderOptions::default();
    let (w, h) = GridGeometry::surface_for(
        Size::new(cols, rows),
        &fonts.metrics(),
        options.padding,
        Scale(1.0),
    );
    Renderer::new(
        fonts,
        options,
        SurfaceSize {
            width: w,
            height: h,
            scale: Scale(1.0),
        },
    )
}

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

/// Draws `t` and returns the image plus the grid pass's glyph rectangles.
fn draw<F: GlyphSource>(r: &mut Renderer<F>, t: &mut Terminal) -> (Image, Vec<[f32; 4]>) {
    r.capture(t, &view(true), Instant::now());
    let prepared = r.prepare_frame(CAPS);
    let frame = prepared.frame();
    let glyphs = frame.passes[0].glyphs.iter().map(|g| g.rect).collect();
    let mut img = Image::new(1, 1);
    SoftBackend::new()
        .draw(&frame, &mut img)
        .expect("soft draw");
    (img, glyphs)
}

fn scene(name: &str, cols: u16, rows: u16, bytes: &[u8], with_fallback: bool) -> Image {
    let mut r = renderer(fonts(with_fallback), cols, rows);
    let mut t = term(cols, rows, bytes);
    let (img, _) = draw(&mut r, &mut t);
    check_golden(name, &img);
    img
}

// ------------------------------------------------------------- numeric

#[test]
fn ascii_glyphs_sit_on_the_baseline() {
    let mut r = renderer(fonts(false), 8, 1);
    let m = r.metrics();
    let oy = r.geometry().origin.1 as f32;
    // TestMono's ASCII glyphs are rectangles from the baseline up.
    let mut t = term(8, 1, b"AgH_|\x1b[1;8H");
    let (_, glyphs) = draw(&mut r, &mut t);
    assert_eq!(glyphs.len(), 5);
    for g in &glyphs {
        assert_eq!(g[1] + g[3], oy + f32::from(m.baseline), "{g:?}");
    }
    // Heights encode the code point, so they differ.
    assert_ne!(glyphs[0][3], glyphs[1][3]);
}

#[test]
fn ligature_is_broken_at_the_cursor() {
    // "a->b": with the cursor elsewhere the `->` ligature is one glyph.
    let count = |cursor_col: u16| {
        let mut r = renderer(fonts(false), 10, 1);
        let mut t = term(10, 1, format!("a->b\x1b[1;{}H", cursor_col + 1).as_bytes());
        draw(&mut r, &mut t).1.len()
    };
    assert_eq!(count(8), 3, "ligature away from the cursor");
    assert_eq!(count(3), 3, "cursor on `b` keeps the ligature");
    assert_eq!(count(0), 3, "cursor on `a` keeps the ligature");
    assert_eq!(count(1), 4, "cursor on `-` breaks it");
    assert_eq!(count(2), 4, "cursor on `>` breaks it");
    // A colour change between `-` and `>` breaks it as well.
    let mut r = renderer(fonts(false), 10, 1);
    let mut t = term(10, 1, b"a-\x1b[31m>b\x1b[1;9H");
    assert_eq!(draw(&mut r, &mut t).1.len(), 4);
}

#[test]
fn wide_glyph_is_centred_in_two_cells() {
    let mut r = renderer(fonts(true), 6, 1);
    let cw = f32::from(r.metrics().cell_width);
    let ox = r.geometry().origin.0 as f32;
    let mut t = term(6, 1, "a中b\x1b[1;6H".as_bytes());
    let (_, glyphs) = draw(&mut r, &mut t);
    assert_eq!(glyphs.len(), 3, "{glyphs:?}");
    let g = glyphs[1];
    // Within columns 1..3, centred to within a pixel.
    assert!(g[0] >= ox + cw && g[0] + g[2] <= ox + 3.0 * cw, "{g:?}");
    let left = g[0] - (ox + cw);
    let right = ox + 3.0 * cw - (g[0] + g[2]);
    assert!((left - right).abs() <= 1.0, "{left} vs {right}");
}

#[test]
fn box_drawing_joins_across_cells_and_rows() {
    let mut r = renderer(fonts(false), 4, 3);
    let (cw, ch) = {
        let m = r.metrics();
        (u32::from(m.cell_width), u32::from(m.cell_height))
    };
    let (ox, oy) = r.geometry().origin;
    let mut t = term(4, 3, "┌──┐\r\n│  │\r\n└──┘".as_bytes());
    // Hide the cursor.
    t.advance(b"\x1b[?25l");
    let (img, _) = draw(&mut r, &mut t);
    let lit = |x: u32, y: u32| {
        let i = ((y * img.width + x) * 4) as usize;
        img.pixels[i] > 0x80
    };
    // The horizontal stroke of the top row: every pixel from the middle of
    // the first cell to the middle of the last.
    let y_top = (oy..oy + ch)
        .find(|&y| lit(ox + cw + cw / 2, y))
        .expect("a horizontal stroke in row 0");
    for x in ox + cw / 2..ox + 3 * cw + cw / 2 {
        assert!(lit(x, y_top), "gap in the top border at x={x}");
    }
    // The vertical stroke of the left column, through all three rows.
    let x_left = (ox..ox + cw)
        .find(|&x| lit(x, oy + ch + ch / 2))
        .expect("a vertical stroke in column 0");
    for y in y_top..oy + 2 * ch + ch / 2 {
        assert!(lit(x_left, y), "gap in the left border at y={y}");
    }
}

#[test]
fn underlines_use_the_face_metrics() {
    let mut r = renderer(fonts(false), 4, 1);
    let m = r.metrics();
    let oy = r.geometry().origin.1 as f32;
    let mut t = term(4, 1, b"\x1b[4mu\x1b[0m\x1b[1;4H");
    r.capture(&mut t, &view(true), Instant::now());
    let prepared = r.prepare_frame(CAPS);
    let above = prepared.frame().passes[0].above.to_vec();
    let line = above
        .iter()
        .find(|x| x.rect[2] == f32::from(m.cell_width))
        .expect("an underline rectangle");
    assert_eq!(line.rect[1], oy + f32::from(m.underline_top));
    assert_eq!(line.rect[3], f32::from(m.underline_thickness.max(1)));
}

/// A source whose single glyph is shifted down by `dy` pixels by the
/// shaper: the renderer must move it down (offsets point down, text crate
/// contract).
#[derive(Debug)]
struct Offset(FontSystem, i32);

impl GlyphSource for Offset {
    fn metrics(&self) -> CellMetrics {
        self.0.metrics()
    }
    fn generation(&self) -> u64 {
        self.0.generation()
    }
    fn set_scale(&mut self, scale: Scale) -> CellMetrics {
        self.0.set_scale(scale)
    }
    fn shape_row(&mut self, row: &ShapeRow<'_>, out: &mut Vec<ShapedGlyph>) {
        let start = out.len();
        self.0.shape_row(row, out);
        for g in &mut out[start..] {
            g.offset_x64.1 += self.1 * 64;
        }
    }
    fn rasterize(&mut self, key: GlyphKey) -> Result<Option<RasterizedGlyph>, TextError> {
        self.0.rasterize(key)
    }
}

#[test]
fn positive_y_offset_moves_glyphs_down() {
    let y_of = |dy: i32| {
        let mut r = renderer(Offset(fonts(false), dy), 4, 1);
        let mut t = term(4, 1, b"A\x1b[1;4H");
        draw(&mut r, &mut t).1[0][1]
    };
    assert_eq!(y_of(3), y_of(0) + 3.0);
    assert_eq!(y_of(-2), y_of(0) - 2.0);
}

/// Private-use icons (an icon font found as a fallback): drawn from the
/// font, not as the replacement box, in the BMP and the supplementary PUA;
/// an icon wider than its room is shrunk into it.
#[test]
fn private_use_icons_draw_from_a_fallback_face() {
    let mut fs = FontSystem::new(&font_config(), Scale(1.0), Some(&test_fonts::mono_record()))
        .expect("TestMono loads");
    let files = vec![test_fonts::path("TestSymbols-Regular.ttf")];
    let mut job = Discovery::spawn_from_files(&font_config(), files);
    let end = Instant::now() + Duration::from_secs(10);
    let result = loop {
        if let Some(r) = job.try_take() {
            break r.expect("discovery over the symbols font");
        }
        assert!(Instant::now() < end, "discovery timed out");
        std::thread::sleep(Duration::from_millis(5));
    };
    fs.install_discovery(result);
    let mut r = renderer(fs, 6, 1);
    let (cw, base) = {
        let m = r.metrics();
        (f32::from(m.cell_width), u32::from(m.baseline))
    };
    let (ox, oy) = r.geometry().origin;
    // U+F0E7 (one cell), a space, U+F0001 (wider than two cells) followed
    // by text, so it has one cell; the cursor is hidden.
    let mut t = term(6, 1, "\u{F0E7} \u{F0001}x\x1b[?25l".as_bytes());
    let (img, glyphs) = draw(&mut r, &mut t);
    assert_eq!(glyphs.len(), 3, "{glyphs:?}");
    // TestSymbols' U+F0E7 is a solid block (units 50..550 x 0..700): its
    // middle is lit. The replacement box is hollow there.
    let lit = |x: u32, y: u32| {
        let i = ((y * img.width + x) * 4) as usize;
        img.pixels[i] > 0x80
    };
    assert!(
        lit(ox + 4, oy + base - 5),
        "U+F0E7 drew the replacement box"
    );
    // U+F0001 stays within its cell (column 2).
    let g = glyphs[1];
    let ox = ox as f32;
    assert!(
        g[0] >= ox + 2.0 * cw && g[0] + g[2] <= ox + 3.0 * cw,
        "U+F0001 overflows its cell: {g:?}"
    );
    assert!(lit((g[0] + g[2] / 2.0) as u32, (g[1] + g[3] / 2.0) as u32));
}

/// The pixels of grid cell `col` in row 0.
fn cell_pixels<F: GlyphSource>(r: &Renderer<F>, img: &Image, col: u16) -> Vec<u8> {
    let m = r.metrics();
    let (ox, oy) = r.geometry().origin;
    let (w, h) = (u32::from(m.cell_width), u32::from(m.cell_height));
    let x0 = ox + u32::from(col) * w;
    let mut out = Vec::new();
    for y in oy..oy + h {
        let s = ((y * img.width + x0) * 4) as usize;
        out.extend_from_slice(&img.pixels[s..s + (w * 4) as usize]);
    }
    out
}

/// Draws `t` with a backend kept across frames (the atlas lives there).
fn draw_on<F: GlyphSource>(
    soft: &mut SoftBackend,
    r: &mut Renderer<F>,
    t: &mut Terminal,
) -> (Image, usize) {
    r.capture(t, &view(true), Instant::now());
    let prepared = r.prepare_frame(CAPS);
    let frame = prepared.frame();
    let glyphs = frame.passes[0].glyphs.len();
    let mut img = Image::new(1, 1);
    soft.draw(&frame, &mut img).expect("soft draw");
    (img, glyphs)
}

/// Waits for a fallback job.
fn finish(mut job: Discovery) -> crabitty_text::DiscoveryResult {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(r) = job.try_take() {
            return r.expect("fallback search");
        }
        assert!(Instant::now() < end, "fallback search timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Daily-driver spec 14.3: while the search for a private-use icon runs,
/// its cell is blank (no replacement box pixels); once the search answers,
/// a later frame draws the glyph, or the box when no face has it.
#[test]
fn a_pending_icon_draws_blank_then_its_glyph() {
    let mut fs = FontSystem::new(&font_config(), Scale(1.0), Some(&test_fonts::mono_record()))
        .expect("TestMono loads");
    fs.expect_discovery(true);
    let mut r = renderer(fs, 8, 1);
    // U+F0E7 (TestSymbols), U+E999 (no test font), each before text.
    let mut t = term(8, 1, "\u{F0E7}x\u{E999}x\x1b[?25l".as_bytes());
    let mut soft = SoftBackend::new();
    let (first, _) = draw_on(&mut soft, &mut r, &mut t);
    let blank = cell_pixels(&r, &first, 6);
    assert_eq!(cell_pixels(&r, &first, 0), blank, "first frame: no box");
    assert_eq!(cell_pixels(&r, &first, 2), blank);
    let now = Instant::now();
    assert!(r.fonts().fallback_ready(now));
    let request = r.fonts_mut().request_fallback(now).expect("icons queued");
    let files = vec![test_fonts::path("TestSymbols-Regular.ttf")];
    let result = finish(Discovery::spawn_fallback_from_files(request, files));
    assert!(r.fonts_mut().install_discovery(result));
    r.invalidate_rows();
    let (later, _) = draw_on(&mut soft, &mut r, &mut t);
    let icon = cell_pixels(&r, &later, 0);
    let boxed = cell_pixels(&r, &later, 2);
    assert_ne!(boxed, blank, "U+E999 is answered: the box");
    assert_ne!(icon, blank, "U+F0E7 drawn");
    assert_ne!(icon, boxed, "U+F0E7 from the icon font");
}

/// The same with the fonts installed on this machine: the first frame of
/// a Nerd Font icon has no box pixels, a frame after the search by code
/// point draws it. Skips when no installed font covers the icon (the CI
/// container has none).
#[cfg(target_os = "linux")]
#[test]
fn a_pending_icon_draws_blank_then_its_glyph_with_system_fonts() {
    let config = FontConfig {
        size_pt: 12.0,
        ..FontConfig::default()
    };
    let Ok(mut fs) = FontSystem::new(&config, Scale(1.0), None) else {
        eprintln!("skipped: no system font");
        return;
    };
    fs.expect_discovery(true);
    let mut r = renderer(fs, 8, 1);
    // U+F07B (a Nerd Font folder icon), U+10FFFD (in practically no font).
    let mut t = term(8, 1, "\u{F07B}x\u{10FFFD}x\x1b[?25l".as_bytes());
    let mut soft = SoftBackend::new();
    let (first, _) = draw_on(&mut soft, &mut r, &mut t);
    let blank = cell_pixels(&r, &first, 6);
    assert_eq!(cell_pixels(&r, &first, 0), blank, "first frame: no box");
    let now = Instant::now();
    let request = r
        .fonts_mut()
        .request_fallback(now)
        .expect("the icon queued");
    let t0 = Instant::now();
    let result = finish(Discovery::spawn_fallback(request));
    let searched = t0.elapsed();
    r.fonts_mut().install_discovery(result);
    r.invalidate_rows();
    let (later, _) = draw_on(&mut soft, &mut r, &mut t);
    let icon = cell_pixels(&r, &later, 0);
    let boxed = cell_pixels(&r, &later, 2);
    assert_ne!(icon, blank, "answered: the glyph or the box");
    if boxed == blank {
        eprintln!("skipped: an installed font covers U+10FFFD");
        return;
    }
    if icon == boxed {
        eprintln!("skipped: no installed font covers U+F07B (searched {searched:?})");
        return;
    }
    eprintln!("U+F07B found by code point in {searched:?}");
}

// -------------------------------------------------------------- goldens

#[test]
fn golden_text_and_ligature() {
    scene("text", 16, 2, b"Hello, ->world\r\na->b\x1b[2;3H", false);
}

#[test]
fn golden_wide_and_combining() {
    scene(
        "wide_combining",
        10,
        2,
        "e\u{301}a\u{301} 中\r\nαβ".as_bytes(),
        true,
    );
}

#[test]
fn golden_colour_glyphs() {
    scene(
        "colour",
        8,
        1,
        "\u{2665}\u{2600} \u{1F600}\x1b[1;8H".as_bytes(),
        true,
    );
}

#[test]
fn golden_box_drawing() {
    scene(
        "box",
        6,
        4,
        "┌─┬─┐\r\n│ │ │\r\n├─┼─┤\r\n└─┴─┘\x1b[?25l".as_bytes(),
        false,
    );
}

#[test]
fn golden_decorations() {
    scene(
        "decorations",
        14,
        1,
        b"\x1b[4:1mS\x1b[0m \x1b[4:2mD\x1b[0m \x1b[4:3mC\x1b[0m \x1b[4:4mO\x1b[0m \x1b[4:5mA\x1b[0m \x1b[9mX\x1b[0m \x1b[53mO\x1b[0m\x1b[?25l",
        false,
    );
}

#[test]
fn golden_bold_italic_synthesised() {
    scene(
        "styles",
        12,
        1,
        b"R\x1b[1mB\x1b[0m\x1b[3mI\x1b[1mJ\x1b[0m\x1b[?25l",
        false,
    );
}

// ------------------------------------------------------------------ PNG

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A deterministic PNG with stored deflate blocks.
fn encode_png(img: &Image) -> Vec<u8> {
    let mut raw = Vec::new();
    for y in 0..img.height {
        raw.push(0);
        let s = (y * img.width * 4) as usize;
        raw.extend_from_slice(&img.pixels[s..s + (img.width * 4) as usize]);
    }
    let mut z = vec![0x78, 0x01];
    let n = raw.chunks(65535).count();
    for (i, c) in raw.chunks(65535).enumerate() {
        z.push(u8::from(i + 1 == n));
        let len = c.len() as u16;
        z.extend(len.to_le_bytes());
        z.extend((!len).to_le_bytes());
        z.extend_from_slice(c);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &d in &raw {
        a = (a + u32::from(d)) % 65521;
        b = (b + a) % 65521;
    }
    z.extend(((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8; 4], data: &[u8]| {
        out.extend((data.len() as u32).to_be_bytes());
        let mut c = kind.to_vec();
        c.extend_from_slice(data);
        out.extend_from_slice(&c);
        out.extend(crc32(&c).to_be_bytes());
    };
    let mut ihdr = Vec::new();
    ihdr.extend(img.width.to_be_bytes());
    ihdr.extend(img.height.to_be_bytes());
    ihdr.extend([8, 6, 0, 0, 0]);
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    out
}

fn check_golden(name: &str, img: &Image) {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/realfont_goldens");
    let path = dir.join(format!("{name}.png"));
    let png = encode_png(img);
    if std::env::var_os("RENDER_BLESS").is_some() {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, &png).unwrap();
        return;
    }
    let expected = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("{}: {e} (RENDER_BLESS=1 creates it)", path.display()));
    if expected != png {
        let out = std::env::temp_dir().join(format!("realfont-{name}.actual.png"));
        let _ = std::fs::write(&out, &png);
        panic!("golden {name} differs; actual at {}", out.display());
    }
}
