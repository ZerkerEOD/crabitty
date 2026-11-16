//! Headless end-to-end on Windows (renderer spec sections 13.4 and 13.6):
//! the real ConPTY path through `Pane::spawn_local` into vt-core, the
//! `TerminalWindow` and the renderer, without a window. The Windows
//! counterpart of `crates/core/tests/e2e.rs`, with programs every Windows
//! image has (`cmd.exe`, Windows PowerShell).
//!
//! Every test prints what it observed (`OBSERVED:` lines: Windows version,
//! ConPTY backend, GPU adapter and whether it is WARP), so the first CI
//! run is informative even where it passes; a missing adapter is reported
//! as `SKIPPED:` and is not a failure.

#![cfg(windows)]

use std::ffi::OsString;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use hermitty_core::render::*;
use hermitty_core::{
    ClipboardKind, ClipboardToken, Host, InputEvent, KeyInput, LaunchOptions, Pane, PaneOptions,
    PointerShape, PromptId, TerminalWindow, Waker,
};
use hermitty_pty::{ExitStatus, WinSize};
use hermitty_render_wgpu::{GpuContext, GpuOptions, WgpuBackend, WgpuTarget};
use hermitty_text::{FontConfig, FontSystem, Hinting, Scale};
use hermitty_vt_core::Size;
use hermitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

/// The spec 13.2 image tolerance (`Diff::within_tolerance`), shared with
/// the render backends' own tests.
#[path = "../../../crates/render/src/soft/scenes.rs"]
mod scenes;

/// CI runners are slow and shared.
const TIMEOUT: Duration = Duration::from_secs(30);

/// The Windows version line, for the log.
fn windows_version() -> String {
    std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "ver"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_else(|e| format!("unknown ({e})"))
}

#[derive(Debug, Default)]
struct RecordingHost {
    closed: Option<Option<ExitStatus>>,
    titles: Vec<String>,
}

impl Host for RecordingHost {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, _at: Instant) {}
    fn set_title(&mut self, title: &str) {
        self.titles.push(title.to_owned());
    }
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, _kind: ClipboardKind, _text: String) {}
    fn read_clipboard(&mut self, _kind: ClipboardKind, _token: ClipboardToken) {}
    fn ask_clipboard_read(&mut self, _id: PromptId) {}
    fn set_pointer(&mut self, _shape: PointerShape) {}
    fn set_ime_cursor_area(&mut self, _rect: [u32; 4]) {}
    fn request_surface_size(&mut self, _width: u32, _height: u32) {}
    fn set_decorations(&mut self, _visible: bool) {}
    fn close(&mut self, status: Option<ExitStatus>) {
        self.closed = Some(status);
    }
}

#[derive(Debug, Default)]
struct TestWaker {
    count: Mutex<u64>,
    cv: Condvar,
}

impl Waker for TestWaker {
    fn wake(&self) {
        *self.count.lock().unwrap() += 1;
        self.cv.notify_all();
    }
}

impl TestWaker {
    fn wait_past(&self, seen: u64, timeout: Duration) -> u64 {
        let g = self.count.lock().unwrap();
        let (g, _) = self
            .cv
            .wait_timeout_while(g, timeout, |c| *c <= seen)
            .unwrap();
        *g
    }
}

/// The generated TestMono face (spec 13.2), so images are deterministic.
fn config() -> hermitty_config::Config {
    let mut c = hermitty_config::Config::default();
    c.font.family = vec!["TestMono".into()];
    c.font.size = 12.0;
    c.font.hinting = hermitty_config::model::Hinting::None;
    c.cursor.blink = false;
    c
}

fn fonts() -> FontSystem {
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&hermitty_text::test_fonts::mono_record()),
    )
    .expect("test font loads")
}

fn surface_for(size: Size, cfg: &hermitty_config::Config) -> SurfaceSize {
    let (w, h) =
        GridGeometry::surface_for(size, &fonts().metrics(), cfg.window.padding, Scale(1.0));
    SurfaceSize {
        width: w,
        height: h,
        scale: Scale(1.0),
    }
}

/// A window over a real ConPTY pane.
struct Live {
    window: TerminalWindow,
    waker: Arc<TestWaker>,
    host: RecordingHost,
    soft: SoftBackend,
    img: Image,
    seen: u64,
}

impl Live {
    fn spawn(argv: &[&str]) -> Self {
        let cfg = config();
        let launch = LaunchOptions {
            command: argv.iter().map(OsString::from).collect(),
            ..LaunchOptions::default()
        };
        let size = Size::new(80, 24);
        let opts = PaneOptions {
            command: hermitty_core::env::child_command(&cfg.shell, &launch, &[]),
            size: WinSize {
                cols: 80,
                rows: 24,
                pixel_width: 0,
                pixel_height: 0,
            },
            engine: hermitty_core::apply::engine_config(&cfg, size),
        };
        let waker = Arc::new(TestWaker::default());
        let pane = Pane::spawn_local(opts, waker.clone()).expect("spawn through ConPTY");
        let renderer = Renderer::new(
            fonts(),
            hermitty_core::apply::render_options(&cfg),
            surface_for(size, &cfg),
        );
        let mut window = TerminalWindow::new(cfg, pane, renderer);
        window.disable_discovery();
        Self {
            window,
            waker,
            host: RecordingHost::default(),
            soft: SoftBackend::new(),
            img: Image::new(1, 1),
            seen: 0,
        }
    }

    fn pump(&mut self, timeout: Duration) {
        self.seen = self.waker.wait_past(self.seen, timeout);
        self.window.on_wake(&mut self.host, Instant::now());
        self.window
            .render(&mut self.soft, &mut self.img, Instant::now())
            .expect("soft render");
    }

    fn until(&mut self, what: &str, mut cond: impl FnMut(&Self) -> bool) {
        let end = Instant::now() + TIMEOUT;
        while Instant::now() < end {
            if cond(self) {
                return;
            }
            self.pump(Duration::from_millis(20));
        }
        assert!(cond(self), "timed out waiting for {what}:\n{}", self.dump());
    }

    fn rows(&self) -> Vec<String> {
        let t = self.window.pane().lock();
        let n = t.size().rows;
        (0..n)
            .map(|r| {
                t.grid()
                    .active_row(r)
                    .map(|x| x.text().trim_end().to_owned())
                    .unwrap_or_default()
            })
            .collect()
    }

    fn text(&self) -> String {
        self.rows().join("\n")
    }

    fn dump(&self) -> String {
        self.text()
    }

    fn enter(&mut self) {
        for kind in [KeyEventKind::Press, KeyEventKind::Release] {
            self.window.handle_input(
                &mut self.host,
                InputEvent::Key(KeyInput {
                    event: KeyEvent {
                        key: Key::Named(NamedKey::Enter),
                        mods: Modifiers::NONE,
                        kind,
                        shifted: None,
                        base_layout: None,
                        text: String::new(),
                    },
                    physical: None,
                }),
            );
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.window.shutdown();
    }
}

#[test]
fn cmd_echo_reaches_the_engine_and_exit_closes() {
    eprintln!("OBSERVED: {}", windows_version());
    let mut live = Live::spawn(&["cmd.exe", "/d", "/c", "echo ok-e2e"]);
    live.until("the echoed text", |l| {
        l.rows().iter().any(|r| r.trim() == "ok-e2e")
    });
    live.until("the exit", |l| l.window.exit_status().is_some());
    let status = live.window.exit_status().unwrap();
    eprintln!(
        "OBSERVED: cmd exit {status:?}; host close {:?}",
        live.host.closed
    );
    assert_eq!(status.and_then(|s| s.code), Some(0));
    // `shell.on_exit = close` (default): the core asked the shell to close.
    assert_eq!(live.host.closed, Some(status));
}

#[test]
fn powershell_session_sees_resize_and_reports_exit_code() {
    let script = "Write-Output ('size1:' + $Host.UI.RawUI.WindowSize.Width + 'x' + $Host.UI.RawUI.WindowSize.Height); \
                  [void][Console]::ReadLine(); \
                  Write-Output ('size2:' + $Host.UI.RawUI.WindowSize.Width + 'x' + $Host.UI.RawUI.WindowSize.Height); \
                  exit 3";
    let mut live = Live::spawn(&[
        "powershell.exe",
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        script,
    ]);
    live.until("size1", |l| l.text().contains("size1:80x24"));
    // A window resize: the core resizes the engine, then ConPTY.
    let cfg = live.window.config().clone();
    let s = surface_for(Size::new(100, 30), &cfg);
    live.window.surface_changed(&mut live.host, s);
    {
        let t = live.window.pane().lock();
        assert_eq!(t.size(), Size::new(100, 30), "engine resized");
    }
    live.enter();
    live.until("size2", |l| l.text().contains("size2:100x30"));
    live.until("the exit", |l| l.window.exit_status().is_some());
    let status = live.window.exit_status().unwrap();
    eprintln!("OBSERVED: powershell exit {status:?}");
    assert_eq!(status.and_then(|s| s.code), Some(3));
}

/// Draws every frame with the soft backend and a wgpu offscreen backend,
/// so both see exactly the same frame stream (atlas uploads included).
struct Both {
    soft: SoftBackend,
    gpu: WgpuBackend,
}

impl Backend for Both {
    type Target<'t> = (&'t mut Image, &'t mut Image);

    fn caps(&self) -> BackendCaps {
        let (a, b) = (self.soft.caps(), self.gpu.caps());
        BackendCaps {
            max_texture_size: a.max_texture_size.min(b.max_texture_size),
            transparent: a.transparent && b.transparent,
        }
    }

    fn draw(
        &mut self,
        frame: &Frame<'_>,
        (soft, gpu): (&mut Image, &mut Image),
    ) -> Result<FrameStats, BackendError> {
        let stats = self.soft.draw(frame, soft)?;
        self.gpu.draw(frame, WgpuTarget::Readback(gpu))?;
        Ok(stats)
    }

    fn reset(&mut self) {
        self.soft.reset();
        self.gpu.reset();
    }
}

#[test]
fn conpty_frame_soft_versus_wgpu_within_tolerance() {
    let mut checked = 0;
    for (label, options) in [
        (
            "software (WARP)",
            GpuOptions {
                low_power: false,
                force_fallback_adapter: true,
            },
        ),
        ("default", GpuOptions::default()),
    ] {
        let ctx = match GpuContext::create(options) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("SKIPPED: no {label} wgpu adapter: {e}");
                continue;
            }
        };
        let info = ctx.adapter.get_info();
        eprintln!(
            "OBSERVED: {label} adapter {} ({:?}, {:?})",
            info.name, info.backend, info.device_type
        );
        let mut live = Live::spawn(&["cmd.exe", "/d", "/c", "echo frame-e2e & echo second line"]);
        live.until("the output", |l| l.text().contains("second line"));
        live.until("the exit", |l| l.window.exit_status().is_some());
        let mut both = Both {
            soft: SoftBackend::new(),
            gpu: WgpuBackend::offscreen(ctx),
        };
        // Every frame so far went to `live.soft`, which holds the atlas
        // pages and uploads; `both` is a new backend pair with none of
        // them, so the window must send the whole atlas again (the same
        // contract as a lost device; `crates/core/tests/backend_switch.rs`
        // shows the frame is rejected without it).
        live.window.gpu_reset();
        let (mut soft, mut gpu) = (Image::default(), Image::default());
        live.window
            .render(&mut both, (&mut soft, &mut gpu), Instant::now())
            .unwrap_or_else(|e| panic!("{label}: render: {e}"));
        let d = scenes::diff(&soft, &gpu);
        eprintln!("OBSERVED: {label}: {} x {}: {d:?}", soft.width, soft.height);
        if !d.within_tolerance() {
            let a = scenes::dump(&format!("windows-e2e-wgpu-{checked}"), &gpu);
            let b = scenes::dump(&format!("windows-e2e-soft-{checked}"), &soft);
            panic!(
                "{label}: wgpu output outside the spec 13.2 tolerance: {d:?}; {} {}",
                a.display(),
                b.display()
            );
        }
        checked += 1;
    }
    if checked == 0 {
        eprintln!("SKIPPED: no wgpu adapter at all; only the soft backend ran");
    }
}
