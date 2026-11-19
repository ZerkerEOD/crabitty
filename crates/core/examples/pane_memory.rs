//! Memory per extra idle pane (`docs/specs/daily-driver.md` section 19.1:
//! at most 1.5 MiB PSS for an 80×24 pane with an empty scrollback,
//! threads included).
//!
//! One headless window (soft backend, the generated test font) with one
//! `sh` pane; then `N` more panes, each in its own tab through the
//! window's own spawner (the path `new_tab` takes), each `sh` waiting at
//! its prompt. Our process's PSS (`/proc/self/smaps_rollup`) is read
//! after the first pane settles and after the last one does; the
//! difference divided by `N` is the cost per pane. The shells' own PSS is
//! printed separately (it is the user's program, not ours).
//!
//! ```text
//! pane_memory [N]        (default 16)
//! ```
//!
//! Linux only (smaps_rollup). Run a release build for numbers to report.

use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::render::{GridGeometry, Image, Renderer, SoftBackend, SurfaceSize};
use crabitty_core::{
    ClipboardKind, ClipboardToken, Host, LaunchOptions, Pane, PaneOptions, PointerShape, PromptId,
    TerminalWindow, Waker,
};
use crabitty_pty::WinSize;
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::Size;

#[derive(Default)]
struct W(Mutex<u64>, Condvar);

impl Waker for W {
    fn wake(&self) {
        *self.0.lock().unwrap() += 1;
        self.1.notify_all();
    }
}

struct H;

impl Host for H {
    fn request_redraw(&mut self) {}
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
    fn close(&mut self, _: Option<crabitty_pty::ExitStatus>) {}
}

/// `Pss:` of `/proc/<pid>/smaps_rollup`, KiB.
fn pss_kib(pid: &str) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    s.lines()
        .find_map(|l| l.strip_prefix("Pss:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
}

fn threads() -> usize {
    std::fs::read_dir("/proc/self/task").map_or(0, |d| d.count())
}

fn main() -> ExitCode {
    if !cfg!(target_os = "linux") {
        eprintln!("pane_memory needs Linux (/proc/self/smaps_rollup)");
        return ExitCode::FAILURE;
    }
    let n: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(16);
    let mut cfg = crabitty_config::Config::default();
    cfg.font.family = vec!["TestMono".into()];
    cfg.font.size = 12.0;
    cfg.cursor.blink = false;
    cfg.shell.program = Some("/bin/sh".into());
    cfg.shell.login = false;
    cfg.shell.env.insert("PS1".into(), "$ ".into());
    cfg.scrollback.lines = 10_000.into();
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let fonts = FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .expect("test font");
    // 80 columns; rows so that the area below the 30 px strip holds 24.
    let size = Size::new(80, 26);
    let (w, h) = GridGeometry::surface_for(size, &fonts.metrics(), cfg.window.padding, Scale(1.0));
    let surface = SurfaceSize {
        width: w,
        height: h,
        scale: Scale(1.0),
    };
    let waker = Arc::new(W::default());
    let opts = PaneOptions {
        command: crabitty_core::env::child_command(&cfg.shell, &LaunchOptions::default(), &[]),
        size: WinSize {
            cols: 80,
            rows: 26,
            ..WinSize::default()
        },
        engine: crabitty_core::apply::engine_config(&cfg, size),
    };
    let pane = Pane::spawn_local(opts, waker.clone()).expect("spawn sh");
    let renderer = Renderer::new(fonts, crabitty_core::apply::render_options(&cfg), surface);
    let mut window = TerminalWindow::new(cfg, pane, renderer);
    window.disable_discovery();
    let mut backend = SoftBackend::new();
    let mut img = Image::new(1, 1);
    let mut seen = 0u64;
    let mut pump = |window: &mut TerminalWindow, d: Duration| {
        let end = Instant::now() + d;
        while Instant::now() < end {
            let g = waker.0.lock().unwrap();
            let (g, _) = waker
                .1
                .wait_timeout_while(g, Duration::from_millis(20), |c| *c <= seen)
                .unwrap();
            seen = *g;
            drop(g);
            window.on_wake(&mut H, Instant::now());
            let _ = window.render(&mut backend, &mut img, Instant::now());
        }
    };
    let prompt = |window: &TerminalWindow| {
        let t = window.pane().lock();
        t.grid()
            .active_row(0)
            .is_some_and(|r| r.text().starts_with("$"))
    };
    let settle = |window: &mut TerminalWindow,
                  pump: &mut dyn FnMut(&mut TerminalWindow, Duration)| {
        let end = Instant::now() + Duration::from_secs(10);
        while !prompt(window) && Instant::now() < end {
            pump(window, Duration::from_millis(50));
        }
    };
    settle(&mut window, &mut pump);
    pump(&mut window, Duration::from_millis(500));
    let before = pss_kib("self").unwrap_or(0);
    let threads_before = threads();
    let new_tab = ActionRef::parse("new_tab").unwrap();
    let started = Instant::now();
    for _ in 0..n {
        window.perform(&mut H, &new_tab).expect("new_tab");
        settle(&mut window, &mut pump);
    }
    let open_time = started.elapsed();
    pump(&mut window, Duration::from_secs(1));
    let after = pss_kib("self").unwrap_or(0);
    let threads_after = threads();
    let grid = window.pane().lock().size();
    let children: u64 = window
        .pane_ids()
        .iter()
        .filter_map(|p| window.pane_by_id(*p)?.process_id())
        .filter_map(|pid| pss_kib(&pid.to_string()))
        .sum();
    let per = (after.saturating_sub(before)) as f64 / n as f64;
    println!(
        "panes added: {n} (one tab each), grid {}x{}",
        grid.cols, grid.rows
    );
    println!("our PSS before: {before} KiB, after: {after} KiB");
    println!(
        "per extra idle pane: {per:.1} KiB = {:.3} MiB (budget 1.5 MiB)",
        per / 1024.0
    );
    println!(
        "threads: {threads_before} -> {threads_after} ({:.1} per pane)",
        (threads_after - threads_before) as f64 / n as f64
    );
    println!(
        "shells' own PSS, all {} panes: {children} KiB",
        window.pane_ids().len()
    );
    println!(
        "time to open {n} panes: {:.0} ms",
        open_time.as_secs_f64() * 1e3
    );
    window.shutdown();
    if per / 1024.0 <= 1.5 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
