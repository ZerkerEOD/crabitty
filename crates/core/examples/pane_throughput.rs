//! End-to-end pane IO throughput (ADR 0117 "Throughput (end to end)"):
//! `cat FILE` inside a local pane, through the PTY, the IO thread, vt-core
//! and the UI thread's capture, prepare and soft-backend draw at most every
//! 16 ms, until a sentinel line appears. Also measures the PTY ceiling the
//! same way with nothing but a reader that discards (our `ptysink`).
//!
//! ```text
//! pane_throughput FILE [opost|raw]
//! ```
//!
//! `raw` runs `stty -opost` first, as ADR 0117's gated measurement does
//! (the file should then use CRLF line ends). Prints MB/s (10^6 bytes).

use std::io::Read;
use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use hermitty_core::render::{Image, Renderer, SoftBackend, SurfaceSize};
use hermitty_core::{
    ClipboardKind, ClipboardToken, Host, LaunchOptions, Pane, PaneOptions, PointerShape, PromptId,
    TerminalWindow, Waker,
};
use hermitty_pty::WinSize;
use hermitty_vt_core::Size;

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
    fn close(&mut self, _: Option<hermitty_pty::ExitStatus>) {}
}

const SENTINEL: &str = "THROUGHPUT-SENTINEL";

fn script(file: &str, raw: bool) -> String {
    format!(
        "{}cat '{}'; printf '\\r\\n{SENTINEL}\\r\\n'; exec sleep 30",
        if raw { "stty -opost; " } else { "" },
        file.replace('\'', "'\\''")
    )
}

fn command(file: &str, raw: bool) -> hermitty_pty::Command {
    let launch = LaunchOptions {
        command: vec!["sh".into(), "-c".into(), script(file, raw).into()],
        ..LaunchOptions::default()
    };
    hermitty_core::env::child_command(&Default::default(), &launch, &[])
}

/// The PTY alone: read and discard until the sentinel.
fn ceiling(file: &str, raw: bool) -> Duration {
    let mut pty = hermitty_pty::spawn(&hermitty_pty::SpawnOptions {
        command: command(file, raw),
        size: WinSize {
            cols: 80,
            rows: 24,
            ..WinSize::default()
        },
        ..Default::default()
    })
    .expect("spawn");
    let mut buf = vec![0u8; 1 << 20];
    let mut tail = Vec::new();
    let start = Instant::now();
    loop {
        let n = pty.reader.read(&mut buf).expect("read");
        assert!(n > 0, "EOF before the sentinel");
        // The sentinel is the last output: only the last bytes need a look.
        tail.extend_from_slice(&buf[n.saturating_sub(64)..n]);
        if tail
            .windows(SENTINEL.len())
            .any(|w| w == SENTINEL.as_bytes())
        {
            break;
        }
        let keep = tail.len().saturating_sub(64);
        tail.drain(..keep);
    }
    let t = start.elapsed();
    pty.control.terminate();
    t
}

fn pane(file: &str, raw: bool) -> (Duration, u64) {
    let cfg = hermitty_config::Config::default();
    let size = Size::new(80, 24);
    let waker = Arc::new(W::default());
    let fc = hermitty_core::apply::font_config(&cfg, None);
    let fonts = hermitty_text::FontSystem::new(&fc, hermitty_text::Scale(1.0), None).expect("font");
    let (w, h) = hermitty_core::render::GridGeometry::surface_for(
        size,
        &fonts.metrics(),
        cfg.window.padding,
        hermitty_text::Scale(1.0),
    );
    let renderer = Renderer::new(
        fonts,
        hermitty_core::apply::render_options(&cfg),
        SurfaceSize {
            width: w,
            height: h,
            scale: hermitty_text::Scale(1.0),
        },
    );
    let mut backend = SoftBackend::new();
    let mut img = Image::new(1, 1);
    let mut host = H;
    let mut seen = 0;
    let mut frames = 0u64;
    // Timed from the spawn, like the ceiling.
    let start = Instant::now();
    let pane = Pane::spawn_local(
        PaneOptions {
            command: command(file, raw),
            size: WinSize {
                cols: 80,
                rows: 24,
                ..WinSize::default()
            },
            engine: hermitty_core::apply::engine_config(&cfg, size),
        },
        waker.clone(),
    )
    .expect("spawn");
    let mut window = TerminalWindow::new(cfg, pane, renderer);
    window.disable_discovery();
    let mut last = start;
    loop {
        {
            let g = waker.0.lock().unwrap();
            let (g, _) = waker
                .1
                .wait_timeout_while(g, Duration::from_millis(16), |c| *c <= seen)
                .unwrap();
            seen = *g;
        }
        window.on_wake(&mut host, Instant::now());
        // `NO_RENDER=1` isolates the IO path from the UI thread's frames.
        if last.elapsed() >= Duration::from_millis(16) && std::env::var_os("NO_RENDER").is_none() {
            window
                .render(&mut backend, &mut img, Instant::now())
                .expect("render");
            frames += 1;
            last = Instant::now();
        }
        let done = {
            let t = window.pane().lock();
            (0..t.size().rows).any(|r| {
                t.grid()
                    .active_row(r)
                    .is_some_and(|x| x.text().contains(SENTINEL))
            })
        };
        if done {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(300), "timed out");
    }
    let t = start.elapsed();
    window.shutdown();
    (t, frames)
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(file) = args.next() else {
        eprintln!("usage: pane_throughput FILE [opost|raw]");
        return ExitCode::from(2);
    };
    let raw = args.next().as_deref() == Some("raw");
    // The child starts in the home directory.
    let file = match std::fs::canonicalize(&file) {
        Ok(p) => p.display().to_string(),
        Err(e) => {
            eprintln!("{file}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let bytes = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0) as f64;
    let mb = |d: Duration| bytes / d.as_secs_f64() / 1e6;
    // The parser alone, in 64 KiB chunks as the IO thread feeds it.
    if let Ok(data) = std::fs::read(&file) {
        let mut t = hermitty_vt_core::Terminal::new(hermitty_core::apply::engine_config(
            &hermitty_config::Config::default(),
            Size::new(80, 24),
        ));
        let start = Instant::now();
        for c in data.chunks(hermitty_core::READ_CHUNK) {
            t.advance(c);
        }
        let d = start.elapsed();
        println!("parser alone: {:.1} MB/s ({d:.2?})", mb(d));
    }
    for round in 0..3 {
        let c = ceiling(&file, raw);
        let (p, frames) = pane(&file, raw);
        println!(
            "round {round}: {} {:.0} MB: ceiling {:.1} MB/s ({c:.2?}); pane {:.1} MB/s ({p:.2?}, {frames} frames) = {:.0}% of ceiling",
            if raw { "raw" } else { "opost" },
            bytes / 1e6,
            mb(c),
            mb(p),
            100.0 * mb(p) / mb(c)
        );
    }
    ExitCode::SUCCESS
}
