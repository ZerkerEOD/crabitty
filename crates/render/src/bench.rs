//! Capture + prepare timings on a 200×60 screen (renderer spec 13.8), and
//! on a window of four 100×30 panes (daily-driver spec 3.4: the same cell
//! count through `capture_view` and `prepare_scene`).
//!
//! Ignored by default; run with
//! `cargo test -p <render crate> --release -- --ignored --nocapture bench_`.
//! The fake font source makes shaping and rasterisation nearly free, so
//! these numbers are the renderer core's own cost (capture under the lock,
//! row cache, atlas bookkeeping, instance building and assembly), not the
//! text stack's.

use std::time::{Duration, Instant};

use crabitty_text::Scale;
use crabitty_vt_core::{Config, Size, Terminal};

use crate::testfont::FakeFonts;
use crate::{
    BackendCaps, ChromeItem, GlyphSource, GridGeometry, RectKind, RenderOptions, Renderer, Scene,
    SceneView, SurfaceSize, ViewInput, ViewKey, Viewport,
};

const COLS: u16 = 200;
const ROWS: u16 = 60;
const CAPS: BackendCaps = BackendCaps {
    max_texture_size: 4096,
    transparent: false,
};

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

/// One screen of mixed content: words in changing SGR colours, some bold,
/// underline and background runs, like a coloured `ls` or a TUI.
fn screen(seed: usize) -> Vec<u8> {
    screen_of(seed, COLS, ROWS)
}

fn screen_of(seed: usize, cols: u16, rows: u16) -> Vec<u8> {
    let (cols, rows) = (cols as usize, rows as usize);
    let mut out = Vec::new();
    out.extend_from_slice(b"\x1b[H");
    for r in 0..rows {
        let mut col = 0;
        let mut w = 0;
        while col < cols {
            let sgr = match (r + w + seed) % 6 {
                0 => "\x1b[0m",
                1 => "\x1b[31m",
                2 => "\x1b[1;32m",
                3 => "\x1b[34;4m",
                4 => "\x1b[0;43;30m",
                _ => "\x1b[0;38;5;208m",
            };
            out.extend_from_slice(sgr.as_bytes());
            let len = 3 + (r * 7 + w * 3 + seed) % 6;
            for i in 0..len.min(cols - col) {
                out.push(b'a' + ((r + w + i + seed) % 26) as u8);
            }
            col += len;
            if col < cols {
                out.push(b' ');
                col += 1;
            }
            w += 1;
        }
        out.extend_from_slice(b"\x1b[0m");
        if r + 1 < rows {
            out.extend_from_slice(b"\r\n");
        }
    }
    out
}

fn setup() -> (Terminal, Renderer<FakeFonts>) {
    let mut t = Terminal::new(Config {
        size: Size::new(COLS, ROWS),
        ..Config::default()
    });
    t.advance(&screen(0));
    let fonts = FakeFonts::new(1.25);
    let (w, h) = GridGeometry::surface_for(t.size(), &fonts.metrics(), 2, Scale(1.25));
    let r = Renderer::new(
        fonts,
        RenderOptions::default(),
        SurfaceSize {
            width: w,
            height: h,
            scale: Scale(1.25),
        },
    );
    (t, r)
}

struct Timing {
    capture: Vec<Duration>,
    prepare: Vec<Duration>,
}

impl Timing {
    fn new() -> Self {
        Self {
            capture: Vec::new(),
            prepare: Vec::new(),
        }
    }

    fn report(&mut self, name: &str) {
        let q = |v: &mut Vec<Duration>, p: usize| {
            v.sort();
            v[(v.len() - 1) * p / 100]
        };
        let (c50, c95) = (q(&mut self.capture, 50), q(&mut self.capture, 95));
        let (p50, p95) = (q(&mut self.prepare, 50), q(&mut self.prepare, 95));
        println!(
            "{name}: capture p50 {c50:?} p95 {c95:?}; prepare p50 {p50:?} p95 {p95:?}; \
             total p50 {:?} (n = {})",
            c50 + p50,
            self.capture.len()
        );
    }
}

fn frame(t: &mut Terminal, r: &mut Renderer<FakeFonts>, timing: &mut Timing) -> usize {
    let a = Instant::now();
    r.capture(t, &view(), Instant::now());
    let b = Instant::now();
    let p = r.prepare_frame(CAPS);
    let n = p.frame().passes[0].glyphs.len();
    let c = Instant::now();
    drop(p);
    timing.capture.push(b - a);
    timing.prepare.push(c - b);
    n
}

const N: usize = 200;

#[test]
#[ignore = "benchmark"]
fn bench_full_screen_first_frame() {
    let mut timing = Timing::new();
    for _ in 0..N / 4 {
        let (mut t, mut r) = setup();
        assert!(frame(&mut t, &mut r, &mut timing) > 5000);
    }
    timing.report("200x60 first frame (all rows shaped, glyphs rasterised)");
}

#[test]
#[ignore = "benchmark"]
fn bench_full_screen_new_content() {
    let (mut t, mut r) = setup();
    frame(&mut t, &mut r, &mut Timing::new());
    let mut timing = Timing::new();
    for i in 0..N {
        t.advance(&screen(i + 1));
        frame(&mut t, &mut r, &mut timing);
    }
    timing.report("200x60 full redraw, every row new (row cache misses)");
}

/// The full redraw of [`bench_full_screen_new_content`] with the minimum
/// contrast off (1), on at a value every pair of the screen passes
/// (1.01: the cost of the check alone) and at the config's default (3).
/// Of the screen's six colour pairs one, blue on black, is below 3 and
/// is corrected.
#[test]
#[ignore = "benchmark"]
fn bench_full_screen_minimum_contrast() {
    for minimum in [1.0, 1.01, 3.0] {
        let (mut t, mut r) = setup();
        r.set_options(RenderOptions {
            minimum_contrast: minimum,
            ..RenderOptions::default()
        });
        frame(&mut t, &mut r, &mut Timing::new());
        let mut timing = Timing::new();
        for i in 0..N {
            t.advance(&screen(i + 1));
            frame(&mut t, &mut r, &mut timing);
        }
        timing.report(&format!(
            "200x60 full redraw, every row new, minimum contrast {minimum}"
        ));
    }
}

#[test]
#[ignore = "benchmark"]
fn bench_full_screen_scroll() {
    let (mut t, mut r) = setup();
    frame(&mut t, &mut r, &mut Timing::new());
    let mut timing = Timing::new();
    t.advance(b"\x1b[60;1H");
    let s = screen(3);
    // The first row of another screen, without the cursor-home prefix.
    let end = s.windows(2).position(|w| w == b"\r\n").unwrap_or(s.len());
    let line = &s[3..end];
    for _ in 0..N {
        // One new line at the bottom: full damage, most rows hit the cache.
        t.advance(b"\r\n");
        t.advance(line);
        frame(&mut t, &mut r, &mut timing);
        let s = r.stats();
        assert_eq!(s.rows_captured, u32::from(ROWS));
        assert!(s.row_cache_hits >= u32::from(ROWS) - 2, "{s:?}");
    }
    timing.report("200x60 scroll by one line (full damage, cache hits)");
}

#[test]
#[ignore = "benchmark"]
fn bench_one_row_change() {
    let (mut t, mut r) = setup();
    frame(&mut t, &mut r, &mut Timing::new());
    let mut timing = Timing::new();
    for i in 0..N {
        let s = format!("\x1b[30;1H\x1b[2K\x1b[32mrow change {i}\x1b[0m");
        t.advance(s.as_bytes());
        frame(&mut t, &mut r, &mut timing);
    }
    timing.report("200x60 one row changed");
}

#[test]
#[ignore = "benchmark"]
fn bench_idle_frame() {
    let (mut t, mut r) = setup();
    frame(&mut t, &mut r, &mut Timing::new());
    let mut timing = Timing::new();
    for _ in 0..N {
        frame(&mut t, &mut r, &mut timing);
    }
    timing.report("200x60 nothing changed (assembly only)");
}

// ------------------------------------------------------------------------
// Four panes of 100×30 in one window (2×2 split), one renderer.

const PANE_COLS: u16 = 100;
const PANE_ROWS: u16 = 30;

struct Quad {
    terms: Vec<Terminal>,
    views: Vec<SceneView>,
    chrome: Vec<ChromeItem>,
    r: Renderer<FakeFonts>,
}

fn setup_quad() -> Quad {
    let fonts = FakeFonts::new(1.25);
    let (pw, ph) = GridGeometry::surface_for(
        Size::new(PANE_COLS, PANE_ROWS),
        &fonts.metrics(),
        2,
        Scale(1.25),
    );
    let (w, h) = (2 * pw + 1, 2 * ph + 1);
    let r = Renderer::new(
        fonts,
        RenderOptions::default(),
        SurfaceSize {
            width: w,
            height: h,
            scale: Scale(1.25),
        },
    );
    let mut terms = Vec::new();
    let mut views = Vec::new();
    for i in 0..4u32 {
        let mut t = Terminal::new(Config {
            size: Size::new(PANE_COLS, PANE_ROWS),
            ..Config::default()
        });
        t.advance(&screen_of(i as usize * 7, PANE_COLS, PANE_ROWS));
        terms.push(t);
        views.push(SceneView {
            key: ViewKey(u64::from(i) + 1),
            viewport: Viewport {
                rect: [(i % 2) * (pw + 1), (i / 2) * (ph + 1), pw, ph],
                padding: 2,
            },
            dim: if i == 0 { 0.0 } else { 0.2 },
            window: None,
        });
    }
    let divider = |rect| ChromeItem::Rect {
        rect,
        color: [0x22, 0x22, 0x22, 255],
        kind: RectKind::Solid,
        border: 0.0,
    };
    let chrome = vec![
        divider([pw as f32, 0.0, 1.0, h as f32]),
        divider([0.0, ph as f32, w as f32, 1.0]),
    ];
    Quad {
        terms,
        views,
        chrome,
        r,
    }
}

fn quad_frame(q: &mut Quad, timing: &mut Timing) -> usize {
    let a = Instant::now();
    for (i, (t, v)) in q.terms.iter_mut().zip(&q.views).enumerate() {
        let input = ViewInput {
            focused: i == 0,
            ..view()
        };
        q.r.capture_view(v.key, t, &input, v.viewport, Instant::now());
    }
    let b = Instant::now();
    let p = q.r.prepare_scene(
        CAPS,
        &Scene {
            views: &q.views,
            chrome: &q.chrome,
            overlay: &[],
            clear_outside_views: false,
        },
    );
    let n = p.frame().passes[0].glyphs.len();
    let c = Instant::now();
    drop(p);
    timing.capture.push(b - a);
    timing.prepare.push(c - b);
    n
}

#[test]
#[ignore = "benchmark"]
fn bench_four_panes_first_frame() {
    let mut timing = Timing::new();
    for _ in 0..N / 4 {
        let mut q = setup_quad();
        assert!(quad_frame(&mut q, &mut timing) > 5000);
    }
    timing.report("4 x 100x30 first frame (all rows shaped, glyphs rasterised)");
}

#[test]
#[ignore = "benchmark"]
fn bench_four_panes_full_damage() {
    let mut q = setup_quad();
    quad_frame(&mut q, &mut Timing::new());
    let mut timing = Timing::new();
    for i in 0..N {
        for (k, t) in q.terms.iter_mut().enumerate() {
            t.advance(&screen_of(i * 4 + k + 1, PANE_COLS, PANE_ROWS));
        }
        quad_frame(&mut q, &mut timing);
    }
    timing.report("4 x 100x30 full redraw of every pane, every row new (row cache misses)");
}

#[test]
#[ignore = "benchmark"]
fn bench_four_panes_one_row() {
    let mut q = setup_quad();
    quad_frame(&mut q, &mut Timing::new());
    let mut timing = Timing::new();
    for i in 0..N {
        let s = format!("\x1b[15;1H\x1b[2K\x1b[32mrow change {i}\x1b[0m");
        q.terms[0].advance(s.as_bytes());
        quad_frame(&mut q, &mut timing);
        let st = q.r.stats();
        assert!(st.row_cache_hits + st.row_cache_misses <= 2, "{st:?}");
    }
    timing.report("4 x 100x30 one row changed in one pane");
}

#[test]
#[ignore = "benchmark"]
fn bench_four_panes_idle() {
    let mut q = setup_quad();
    quad_frame(&mut q, &mut Timing::new());
    let mut timing = Timing::new();
    for _ in 0..N {
        quad_frame(&mut q, &mut timing);
    }
    timing.report("4 x 100x30 nothing changed (assembly only)");
}
