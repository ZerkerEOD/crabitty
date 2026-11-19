//! Remembered fallback faces (daily-driver spec 14.3) are never touched
//! before the first frame: the cache file is read on the job's thread, and
//! the job starts with the after-first-frame work.

use std::sync::Arc;
use std::time::Instant;

use crabitty_config::Config;
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale, test_fonts};

use super::TerminalWindow;
use crate::{Host, Pane, Waker};

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

#[derive(Default)]
struct NoHost;

impl Host for NoHost {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, _: Instant) {}
    fn set_title(&mut self, _: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, _: crate::ClipboardKind, _: String) {}
    fn read_clipboard(&mut self, _: crate::ClipboardKind, _: crate::ClipboardToken) {}
    fn ask_clipboard_read(&mut self, _: crate::PromptId) {}
    fn set_pointer(&mut self, _: crate::PointerShape) {}
    fn set_ime_cursor_area(&mut self, _: [u32; 4]) {}
    fn request_surface_size(&mut self, _: u32, _: u32) {}
    fn set_decorations(&mut self, _: bool) {}
    fn close(&mut self, _: Option<crabitty_pty::ExitStatus>) {}
}

fn window() -> TerminalWindow {
    let config = Config::default();
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let fonts =
        FontSystem::new(&fc, Scale(1.0), Some(&test_fonts::mono_record())).expect("test font");
    let surface = SurfaceSize {
        width: 400,
        height: 200,
        scale: Scale(1.0),
    };
    let renderer = Renderer::new(fonts, crate::apply::render_options(&config), surface);
    let size = crabitty_vt_core::Size::new(20, 4);
    let pane = Pane::message(
        "",
        "test",
        crate::apply::engine_config(&config, size),
        Arc::new(NoWake),
    );
    TerminalWindow::new(config, pane, renderer)
}

#[test]
fn remembered_faces_load_only_after_the_first_frame() {
    let dir = std::env::temp_dir().join(format!("core-fallback-cache-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cache = dir.join(super::FALLBACK_CACHE_FILE_NAME);
    std::fs::write(&cache, "not a cache\n").unwrap();
    let mut w = window();
    w.set_discovery_files(vec![test_fonts::path("TestMono-Regular.ttf")]);
    w.background.fallback_cache = Some(cache);
    let mut host = NoHost;
    // Wakes before the first frame start nothing.
    w.on_wake(&mut host, Instant::now());
    assert!(!w.background.started);
    assert!(w.background.fallback.is_none() && w.background.discovery.is_none());
    let mut backend = crabitty_render::SoftBackend::new();
    let mut img = crabitty_render::Image::new(1, 1);
    w.render(&mut backend, &mut img, Instant::now()).unwrap();
    assert!(
        w.background.fallback.is_none(),
        "the frame does not wait for it"
    );
    // The after-first-frame work starts the load beside the discovery.
    w.start_background();
    assert!(w.background.discovery.is_some());
    assert!(w.background.fallback.is_some(), "the remembered faces load");
    w.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn without_discovery_nothing_waits() {
    let mut w = window();
    w.disable_discovery();
    w.background.fallback_cache = Some(std::env::temp_dir().join("never-read"));
    let mut backend = crabitty_render::SoftBackend::new();
    let mut img = crabitty_render::Image::new(1, 1);
    w.render(&mut backend, &mut img, Instant::now()).unwrap();
    w.on_wake(&mut NoHost, Instant::now());
    assert!(w.background.started);
    assert!(w.background.fallback.is_none() && w.background.discovery.is_none());
    w.shutdown();
}
