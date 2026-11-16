//! Startup measurement without a window (renderer spec section 12, ADR
//! 0117): the shared startup sequence up to the first prepared frame that
//! contains the shell's output, drawn by the soft backend, with
//! `--startup-trace` marks. The toolkit and GPU stages are the shells'
//! and are not part of this measurement.
//!
//! ```text
//! headless_startup TRACE_PATH [PROGRAM ARGS...]
//! ```
//!
//! Uses the real config and cache locations (point `XDG_CONFIG_HOME` and
//! `XDG_CACHE_HOME` elsewhere to isolate it) and the platform's fonts.
//! Runs about one second after the first content so the background work
//! (cache verification and write) completes, then exits.

use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use hermitty_core::render::{Image, SoftBackend, SurfaceSize};
use hermitty_core::{
    ClipboardKind, ClipboardToken, Host, LaunchOptions, PointerShape, PromptId, Startup,
    TerminalWindow, Waker, trace,
};

#[derive(Default)]
struct W(Mutex<u64>, Condvar);
impl Waker for W {
    fn wake(&self) {
        *self.0.lock().unwrap() += 1;
        self.1.notify_all();
    }
}

#[derive(Default)]
struct H {
    closed: bool,
}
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
    fn close(&mut self, _: Option<hermitty_pty::ExitStatus>) {
        self.closed = true;
    }
}

fn main() -> ExitCode {
    let start = Instant::now();
    let mut args = std::env::args_os().skip(1);
    let Some(trace_path) = args.next() else {
        eprintln!("usage: headless_startup TRACE_PATH [PROGRAM ARGS...]");
        return ExitCode::from(2);
    };
    trace::init(trace::TraceSink::File(trace_path.into()));
    trace::mark_instant("main", start, &[]);
    let launch = LaunchOptions {
        command: args.collect(),
        ..LaunchOptions::default()
    };
    let startup = Startup::load(&launch);
    let waker = Arc::new(W::default());
    let pane = match startup.spawn_pane(&launch, &[], waker.clone()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("spawn: {e}");
            return ExitCode::FAILURE;
        }
    };
    trace::mark("toolkit_init");
    trace::mark("window_realized");
    // Scale 1; the window is sized from `window.columns` × `window.rows`
    // once the primary face's metrics are known.
    let scale = hermitty_text::Scale(1.0);
    let fonts = match startup.load_fonts(scale) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("fonts: {e}");
            return ExitCode::FAILURE;
        }
    };
    let (width, height) = startup.surface_size(&fonts, scale);
    let mut window = TerminalWindow::create_with_fonts(
        startup,
        pane,
        fonts,
        SurfaceSize {
            width,
            height,
            scale,
        },
    );
    let mut host = H::default();
    let mut backend = SoftBackend::new();
    let mut img = Image::new(1, 1);
    let mut seen = 0;
    let mut content_at: Option<Instant> = None;
    loop {
        let r = match window.render(&mut backend, &mut img, Instant::now()) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("render: {e}");
                return ExitCode::FAILURE;
            }
        };
        if r.first_content {
            // No compositor: "presented" is when the soft backend finished.
            let now = Instant::now();
            trace::mark_instant(
                "first_content_presented",
                now,
                &[trace::Field::Str("source", "soft")],
            );
            content_at = Some(now);
        }
        if content_at.is_some_and(|t| t.elapsed() > Duration::from_secs(1)) || host.closed {
            break;
        }
        if start.elapsed() > Duration::from_secs(20) {
            eprintln!("no content after 20 s");
            break;
        }
        let g = waker.0.lock().unwrap();
        let (g, _) = waker
            .1
            .wait_timeout_while(g, Duration::from_millis(20), |c| *c <= seen)
            .unwrap();
        seen = *g;
        drop(g);
        window.on_wake(&mut host, Instant::now());
    }
    window.shutdown();
    ExitCode::SUCCESS
}
