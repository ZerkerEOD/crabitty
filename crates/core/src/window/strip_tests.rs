//! The transparent strip (daily-driver spec 4.3, 16): with a system
//! backdrop the Windows shell asks for the strip without its opaque bar.

use std::sync::Arc;
use std::time::Instant;

use hermitty_config::Config;
use hermitty_pty::ExitStatus;
use hermitty_render::{Renderer, SurfaceSize};
use hermitty_text::{FontConfig, FontSystem, Hinting, Scale};

use super::TerminalWindow;
use crate::chrome::{CaptionMode, ChromeColors, solid};
use crate::{ClipboardKind, ClipboardToken, Host, Pane, PointerShape, PromptId, Waker};

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

#[derive(Default)]
struct Redraws(u32);

impl Host for Redraws {
    fn request_redraw(&mut self) {
        self.0 += 1;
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
    fn close(&mut self, _: Option<ExitStatus>) {}
}

fn window() -> TerminalWindow {
    let config = Config::default();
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
    .expect("test font loads");
    let surface = SurfaceSize {
        width: 800,
        height: 600,
        scale: Scale(1.0),
    };
    let size = hermitty_vt_core::Size::new(80, 24);
    let pane = Pane::message(
        "",
        "test",
        crate::apply::engine_config(&config, size),
        Arc::new(NoWake),
    );
    let renderer = Renderer::new(fonts, crate::apply::render_options(&config), surface);
    let mut w = TerminalWindow::new(config, pane, renderer);
    w.disable_discovery();
    w
}

#[test]
fn transparent_strip_leaves_the_bar_out() {
    let mut w = window();
    let mut host = Redraws::default();
    w.set_caption_mode(&mut host, CaptionMode::Drawn);
    let strip = w.strip_layout();
    assert!(strip.height() > 0, "a drawn caption shows the strip");
    let colors = ChromeColors::from_config(&w.config().colors);
    let bar = solid(strip.strip, colors.bar);

    // Default: the opaque bar is drawn (GTK and the goldens unchanged).
    assert!(!w.transparent_strip());
    assert!(w.chrome_items(&w.layout()).contains(&bar));

    // Set: no bar; the tabs are still drawn; one redraw requested.
    let before = host.0;
    w.set_transparent_strip(&mut host, true);
    assert!(w.transparent_strip());
    assert_eq!(host.0, before + 1);
    let items = w.chrome_items(&w.layout());
    assert!(!items.contains(&bar), "{items:?}");
    let t0 = strip.tabs[0].1;
    assert!(items.contains(&solid(t0, colors.active_bg)));

    // No change, no redraw; cleared, the bar is back.
    w.set_transparent_strip(&mut host, true);
    assert_eq!(host.0, before + 1);
    w.set_transparent_strip(&mut host, false);
    assert_eq!(host.0, before + 2);
    assert!(w.chrome_items(&w.layout()).contains(&bar));
    w.shutdown();
}
