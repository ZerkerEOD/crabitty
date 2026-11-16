//! What parked panes cost (`docs/specs/background-tasks.md` section 9;
//! ADR 0128 "Measurements").
//!
//! One headless window (soft backend, the generated test font), panes
//! running `/bin/sh`, driven like a shell's main loop: wait for a wake (or
//! 20 ms), `on_wake`, and render only when a redraw was requested.
//!
//! - `idle N` (default 8): parks N idle shells, settles, then for 10 s
//!   counts wakes, `on_wake` calls that asked for a redraw, frames drawn,
//!   our process's CPU time (`/proc/self/stat`) and its PSS change per
//!   parked pane.
//! - `flood`: one pane runs `yes` (an output flood) for 5 s in each of
//!   three places: a hidden tab (the baseline: parsed, never drawn),
//!   parked with the band collapsed (no preview reads), parked with the
//!   band expanded (live preview, at most 4 reads a second). Prints our
//!   CPU time, frames drawn and preview reads for each.
//!
//! ```text
//! park_cost idle [N]
//! park_cost flood
//! ```
//!
//! Linux only (`/proc`). Run a release build for numbers to report.

use std::cell::Cell;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use hermitty_config::ActionRef;
use hermitty_core::render::{GridGeometry, Image, Renderer, SoftBackend, SurfaceSize};
use hermitty_core::{
    ClipboardKind, ClipboardToken, Host, LaunchOptions, Pane, PaneOptions, PointerShape, PromptId,
    TerminalWindow, Waker,
};
use hermitty_pty::WinSize;
use hermitty_text::{FontConfig, FontSystem, Hinting, Scale};
use hermitty_vt_core::Size;

#[derive(Default)]
struct W(Mutex<u64>, Condvar);

impl Waker for W {
    fn wake(&self) {
        *self.0.lock().unwrap() += 1;
        self.1.notify_all();
    }
}

/// Counts redraw requests.
struct H(Rc<Cell<u64>>);

impl Host for H {
    fn request_redraw(&mut self) {
        self.0.set(self.0.get() + 1);
    }
    fn schedule_wake(&mut self, _: Instant) {}
    fn set_title(&mut self, _: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, _: ClipboardKind, _: String) {}
    fn read_clipboard(&mut self, _: ClipboardKind, _: ClipboardToken) {}
    fn ask_clipboard_read(&mut self, _: PromptId) {}
    fn set_pointer(&mut self, _: PointerShape) {}
    fn set_ime_cursor_area(&mut self, _: [u32; 4]) {}
    fn request_surface_size(&mut self, _: u32, _: u32) {}
    fn set_decorations(&mut self, _: bool) {}
    fn close(&mut self, _: Option<hermitty_pty::ExitStatus>) {}
}

fn pss_kib() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/smaps_rollup").ok()?;
    s.lines()
        .find_map(|l| l.strip_prefix("Pss:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
}

/// Our process's user + system CPU time, in clock ticks.
fn cpu_ticks() -> u64 {
    let s = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    // Fields after the command name (which may contain spaces).
    let rest = s.rsplit_once(')').map_or("", |(_, r)| r);
    let f: Vec<&str> = rest.split_whitespace().collect();
    let num = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    // utime and stime are fields 14 and 15 of stat, 12 and 13 here.
    num(11) + num(12)
}

/// The kernel's clock tick (`USER_HZ`), 100 on Linux.
const TICKS_PER_SECOND: f64 = 100.0;

struct Rig {
    window: TerminalWindow,
    waker: Arc<W>,
    seen: u64,
    redraws: Rc<Cell<u64>>,
    backend: SoftBackend,
    img: Image,
    frames: u64,
    wakes: u64,
}

impl Rig {
    fn new() -> Self {
        let mut cfg = hermitty_config::Config::default();
        cfg.font.family = vec!["TestMono".into()];
        cfg.font.size = 12.0;
        cfg.cursor.blink = false;
        cfg.shell.program = Some("/bin/sh".into());
        cfg.shell.login = false;
        cfg.shell.env.insert("PS1".into(), "$ ".into());
        let fc = FontConfig {
            families: vec!["TestMono".into()],
            size_pt: 12.0,
            hinting: Hinting::None,
            ..FontConfig::default()
        };
        let fonts = FontSystem::new(
            &fc,
            Scale(1.0),
            Some(&hermitty_text::test_fonts::mono_record()),
        )
        .expect("test font");
        let size = Size::new(100, 40);
        let (w, h) =
            GridGeometry::surface_for(size, &fonts.metrics(), cfg.window.padding, Scale(1.0));
        let surface = SurfaceSize {
            width: w,
            height: h,
            scale: Scale(1.0),
        };
        let waker = Arc::new(W::default());
        let opts = PaneOptions {
            command: hermitty_core::env::child_command(&cfg.shell, &LaunchOptions::default(), &[]),
            size: WinSize {
                cols: 100,
                rows: 40,
                ..WinSize::default()
            },
            engine: hermitty_core::apply::engine_config(&cfg, size),
        };
        let pane = Pane::spawn_local(opts, waker.clone()).expect("spawn sh");
        let renderer = Renderer::new(fonts, hermitty_core::apply::render_options(&cfg), surface);
        let mut window = TerminalWindow::new(cfg, pane, renderer);
        window.disable_discovery();
        Self {
            window,
            waker,
            seen: 0,
            redraws: Rc::new(Cell::new(0)),
            backend: SoftBackend::new(),
            img: Image::new(1, 1),
            frames: 0,
            wakes: 0,
        }
    }

    fn host(&self) -> H {
        H(self.redraws.clone())
    }

    /// The main loop for `d`.
    fn pump(&mut self, d: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end {
            let g = self.waker.0.lock().unwrap();
            let (g, _) = self
                .waker
                .1
                .wait_timeout_while(g, Duration::from_millis(20), |c| *c <= self.seen)
                .unwrap();
            if *g > self.seen {
                self.wakes += 1;
            }
            self.seen = *g;
            drop(g);
            let before = self.redraws.get();
            let mut h = self.host();
            self.window.on_wake(&mut h, Instant::now());
            if self.redraws.get() > before {
                let _ = self
                    .window
                    .render(&mut self.backend, &mut self.img, Instant::now());
                self.frames += 1;
            }
        }
    }

    fn act(&mut self, a: &str) {
        let mut h = self.host();
        self.window
            .perform(&mut h, &ActionRef::parse(a).unwrap())
            .unwrap_or_else(|e| panic!("{a}: {e}"));
        let _ = self
            .window
            .render(&mut self.backend, &mut self.img, Instant::now());
    }

    fn type_line(&mut self, line: &str) {
        self.window.pane().write(format!("{line}\n").into_bytes());
    }

    fn reset(&mut self) {
        self.frames = 0;
        self.wakes = 0;
    }
}

fn idle(n: usize) -> ExitCode {
    let mut r = Rig::new();
    r.pump(Duration::from_secs(1));
    let before = pss_kib().unwrap_or(0);
    for _ in 0..n {
        r.act("park_pane");
        r.pump(Duration::from_millis(300));
    }
    r.pump(Duration::from_secs(2));
    let after = pss_kib().unwrap_or(0);
    r.reset();
    let cpu0 = cpu_ticks();
    let t0 = Instant::now();
    r.pump(Duration::from_secs(10));
    let secs = t0.elapsed().as_secs_f64();
    let cpu = (cpu_ticks() - cpu0) as f64 / TICKS_PER_SECOND;
    println!("parked idle shells: {}", r.window.parked_panes().len());
    println!(
        "PSS: {before} KiB -> {after} KiB, {:.1} KiB per parked pane (its replacement shell's pane included)",
        after.saturating_sub(before) as f64 / n as f64
    );
    println!(
        "over {secs:.1} s idle: {} wakes, {} frames ({:.2}/s), CPU {:.3} s ({:.2}%)",
        r.wakes,
        r.frames,
        r.frames as f64 / secs,
        cpu,
        cpu / secs * 100.0
    );
    r.window.shutdown();
    ExitCode::SUCCESS
}

fn flood() -> ExitCode {
    let mut out = Vec::new();
    for place in ["hidden tab", "parked, collapsed", "parked, expanded"] {
        let mut r = Rig::new();
        r.pump(Duration::from_secs(1));
        r.type_line("yes 'flood line with some text to parse'");
        r.pump(Duration::from_millis(300));
        match place {
            "hidden tab" => r.act("new_tab"),
            "parked, collapsed" => {
                r.act("park_pane");
                r.act("toggle_tray");
            }
            _ => r.act("park_pane"),
        }
        r.pump(Duration::from_millis(500));
        r.reset();
        let parked = r.window.parked_panes().first().copied();
        let reads_at = |r: &Rig| {
            parked
                .and_then(|p| r.window.tray().get(p).map(|t| t.preview.clone()))
                .unwrap_or_default()
        };
        let mut reads = 0u64;
        let mut last = reads_at(&r);
        let cpu0 = cpu_ticks();
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(5) {
            r.pump(Duration::from_millis(50));
            let now = reads_at(&r);
            if now != last {
                reads += 1;
                last = now;
            }
        }
        let secs = t0.elapsed().as_secs_f64();
        let cpu = (cpu_ticks() - cpu0) as f64 / TICKS_PER_SECOND;
        out.push(format!(
            "{place:>18}: CPU {cpu:.2} s over {secs:.1} s ({:.1}%), {} frames ({:.1}/s), preview changes seen {reads} ({:.1}/s)",
            cpu / secs * 100.0,
            r.frames,
            r.frames as f64 / secs,
            reads as f64 / secs
        ));
        r.window.shutdown();
        std::thread::sleep(Duration::from_millis(300));
    }
    for l in out {
        println!("{l}");
    }
    ExitCode::SUCCESS
}

/// One preview read (what the window does at most 4 times a second per
/// parked pane, under that pane's lock): 20 lines of a full 200-column
/// grid with long soft-wrapped lines, timed over 10,000 reads.
fn read() -> ExitCode {
    let mut t = hermitty_vt_core::Terminal::new(hermitty_vt_core::Config {
        size: Size::new(200, 50),
        ..hermitty_vt_core::Config::default()
    });
    for i in 0..400 {
        t.advance(format!("{i:05} {}\r\n", "x".repeat(150 + i % 300)).as_bytes());
    }
    let n = 10_000;
    let t0 = Instant::now();
    let mut total = 0usize;
    for _ in 0..n {
        total += hermitty_core::park::preview_lines(&t, 20).len();
    }
    let per = t0.elapsed().as_secs_f64() / f64::from(n) * 1e6;
    println!("preview read, 20 lines of 200 columns: {per:.1} us per read ({total} lines)");
    // The one start-up addition on the pane spawn path: the jobs token.
    let t0 = Instant::now();
    let mut ok = 0;
    for _ in 0..n {
        ok += usize::from(hermitty_core::jobs::JobsToken::generate().is_some());
    }
    let per = t0.elapsed().as_secs_f64() / f64::from(n) * 1e6;
    println!("jobs token per pane spawn: {per:.2} us ({ok} generated)");
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    if !cfg!(target_os = "linux") {
        eprintln!("park_cost needs Linux (/proc)");
        return ExitCode::FAILURE;
    }
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("flood") => flood(),
        Some("read") => read(),
        _ => idle(args.get(2).and_then(|a| a.parse().ok()).unwrap_or(8)),
    }
}
