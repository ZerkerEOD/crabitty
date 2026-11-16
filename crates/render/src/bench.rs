//! Capture + prepare timings on a 200×60 screen (renderer spec 13.8).
//!
//! Ignored by default; run with
//! `cargo test -p <render crate> --release -- --ignored --nocapture bench_`.
//! The fake font source makes shaping and rasterisation nearly free, so
//! these numbers are the renderer core's own cost (capture under the lock,
//! row cache, atlas bookkeeping, instance building and assembly), not the
//! text stack's.

use std::time::{Duration, Instant};

use hermitty_text::Scale;
use hermitty_vt_core::{Config, Size, Terminal};

use crate::testfont::FakeFonts;
use crate::{
    BackendCaps, GlyphSource, GridGeometry, RenderOptions, Renderer, SurfaceSize, ViewInput,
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
    let mut out = Vec::new();
    out.extend_from_slice(b"\x1b[H");
    for r in 0..ROWS as usize {
        let mut col = 0;
        let mut w = 0;
        while col < COLS as usize {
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
            for i in 0..len.min(COLS as usize - col) {
                out.push(b'a' + ((r + w + i + seed) % 26) as u8);
            }
            col += len;
            if col < COLS as usize {
                out.push(b' ');
                col += 1;
            }
            w += 1;
        }
        out.extend_from_slice(b"\x1b[0m");
        if r + 1 < ROWS as usize {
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
