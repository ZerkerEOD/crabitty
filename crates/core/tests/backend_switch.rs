//! A window's frame through a second backend pair (renderer spec 13.2 and
//! 13.4): the Linux counterpart of the Windows test
//! `conpty_frame_soft_versus_wgpu_within_tolerance`
//! (`shells/windows/tests/e2e.rs`), on whatever wgpu adapter this machine
//! has (Vulkan here; skipped with a message where there is none).
//!
//! A real PTY runs `sh`, the window renders every frame with its own soft
//! backend, and then one frame is drawn through a fresh soft + wgpu pair
//! that receives the identical frame stream. The atlas pages and uploads
//! went to the first backend, so a new backend has none of them: the
//! window must be told (`TerminalWindow::gpu_reset`) before the new
//! backend's first frame, and then both images agree within the 13.2
//! tolerance. Without the reset the frame names atlas page 0, which the
//! new backend never saw, and every backend rejects it.

#![cfg(unix)]

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_core::render::*;
use hermitty_core::{LaunchOptions, Pane, PaneOptions, TerminalWindow};
use hermitty_pty::WinSize;
use hermitty_render_wgpu::{GpuContext, GpuOptions, WgpuBackend, WgpuTarget};
use hermitty_vt_core::Size;
use support::{RecordingHost, TestWaker, config, fonts, surface_for};

#[path = "../../render/src/soft/scenes.rs"]
mod scenes;

const TIMEOUT: Duration = Duration::from_secs(30);

/// The same wrapper as the Windows test: both backends draw every frame.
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

/// A window over `sh -c script`, rendered with its own soft backend until
/// the program has exited.
fn finished_window(script: &str) -> TerminalWindow {
    let cfg = config();
    let launch = LaunchOptions {
        command: ["sh", "-c", script].iter().map(Into::into).collect(),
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
    let pane = Pane::spawn_local(opts, waker.clone()).expect("spawn");
    let renderer = Renderer::new(
        fonts(),
        hermitty_core::apply::render_options(&cfg),
        surface_for(size, &cfg),
    );
    let mut window = TerminalWindow::new(cfg, pane, renderer);
    window.disable_discovery();
    let (mut host, mut soft, mut img) = (
        RecordingHost::default(),
        SoftBackend::new(),
        Image::default(),
    );
    let end = Instant::now() + TIMEOUT;
    let mut seen = 0;
    while window.exit_status().is_none() {
        assert!(Instant::now() < end, "timed out waiting for the exit");
        seen = waker.wait_past(seen, Duration::from_millis(20));
        window.on_wake(&mut host, Instant::now());
        window
            .render(&mut soft, &mut img, Instant::now())
            .expect("soft render");
    }
    window
}

fn gpu() -> Option<WgpuBackend> {
    match GpuContext::create(GpuOptions::default()) {
        Ok(ctx) => {
            let info = ctx.adapter.get_info();
            eprintln!(
                "OBSERVED: adapter {} ({:?}, {:?})",
                info.name, info.backend, info.device_type
            );
            Some(WgpuBackend::offscreen(ctx))
        }
        Err(e) => {
            eprintln!("SKIPPED: no wgpu adapter: {e}");
            None
        }
    }
}

const SCRIPT: &str = "echo frame-e2e; echo second line";

#[test]
fn new_backend_without_gpu_reset_misses_the_atlas() {
    let Some(gpu) = gpu() else { return };
    let mut window = finished_window(SCRIPT);
    let mut both = Both {
        soft: SoftBackend::new(),
        gpu,
    };
    let (mut soft, mut gpu) = (Image::default(), Image::default());
    let err = window
        .render(&mut both, (&mut soft, &mut gpu), Instant::now())
        .expect_err("a frame for the old backend's atlas");
    assert!(
        err.to_string().contains("glyph on missing atlas page"),
        "{err}"
    );
}

#[test]
fn window_frame_soft_versus_wgpu_after_gpu_reset() {
    let Some(gpu) = gpu() else { return };
    let mut window = finished_window(SCRIPT);
    let mut both = Both {
        soft: SoftBackend::new(),
        gpu,
    };
    // A different backend from the one that received the atlas so far.
    window.gpu_reset();
    let (mut soft, mut gpu) = (Image::default(), Image::default());
    window
        .render(&mut both, (&mut soft, &mut gpu), Instant::now())
        .unwrap_or_else(|e| panic!("render: {e}"));
    let d = scenes::diff(&soft, &gpu);
    eprintln!("OBSERVED: {} x {}: {d:?}", soft.width, soft.height);
    let colours: std::collections::HashSet<&[u8; 4]> =
        soft.pixels.as_chunks::<4>().0.iter().collect();
    assert!(
        colours.len() > 2,
        "the text was drawn ({} colours)",
        colours.len()
    );
    if !d.within_tolerance() {
        let a = scenes::dump("backend-switch-wgpu", &gpu);
        let b = scenes::dump("backend-switch-soft", &soft);
        panic!(
            "wgpu output outside the spec 13.2 tolerance: {d:?}; {} {}",
            a.display(),
            b.display()
        );
    }
}
