//! The transparent strip (daily-driver spec 4.3, 16): with a system
//! backdrop the Windows shell asks for the strip without its opaque bar.

use std::sync::Arc;
use std::time::Instant;

use crabitty_config::Config;
use crabitty_pty::ExitStatus;
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};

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
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .expect("test font loads");
    let surface = SurfaceSize {
        width: 800,
        height: 600,
        scale: Scale(1.0),
    };
    let size = crabitty_vt_core::Size::new(80, 24);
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

/// With a transparent strip and opacity below 1 the frame leaves the
/// strip's free area fully transparent while the pane keeps the window
/// opacity; without it the strip is opaque (spec 4.3, 16).
#[test]
fn transparent_strip_frame_clears_only_the_strip() {
    let mut w = window();
    let mut host = Redraws::default();
    let mut c = w.config().clone();
    c.window.opacity = 0.8;
    w.config = c.clone();
    w.renderer.set_options(crate::apply::render_options(&c));
    w.set_caption_mode(&mut host, CaptionMode::Drawn);
    let strip = w.strip_layout();
    // Right of the profile menu, left of the caption buttons.
    let free = (
        strip.profile_menu[0] + strip.profile_menu[2] + 20,
        strip.strip[3] / 2,
    );
    let pane = (400u32, 400u32);
    let alpha = |img: &crabitty_render::Image, (x, y): (u32, u32)| {
        img.pixels[((y * img.width + x) * 4 + 3) as usize]
    };
    let mut backend = crabitty_render::SoftBackend::new();
    let mut img = crabitty_render::Image::new(1, 1);
    w.render(&mut backend, &mut img, Instant::now()).unwrap();
    assert_eq!(alpha(&img, free), 255, "opaque bar by default");
    assert_eq!(alpha(&img, pane), 204);
    w.set_transparent_strip(&mut host, true);
    w.render(&mut backend, &mut img, Instant::now()).unwrap();
    assert_eq!(alpha(&img, free), 0, "the backdrop shows through");
    assert_eq!(alpha(&img, pane), 204, "the pane keeps the window opacity");
    w.shutdown();
}

/// A window that comes back is sized for the grid its record gives and
/// for the strip its tabs need.
#[test]
fn a_restored_window_is_sized_for_its_grid_and_its_tabs() {
    use crabitty_config::model::TabBarMode;
    let mut startup = crate::Startup::load_from(crabitty_config::Sources::default(), None);
    startup.config.tabs.show = TabBarMode::Auto;
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let scale = Scale(1.0);
    let fonts = FontSystem::new(&fc, scale, Some(&crabitty_text::test_fonts::mono_record()))
        .expect("test font loads");
    let caption = CaptionMode::System;
    // No recorded grid and one tab: the size of any first window.
    assert_eq!(
        startup.surface_size_of(&fonts, scale, caption, None, 1),
        startup.surface_size_for(&fonts, scale, caption)
    );
    let grid = crabitty_render::GridGeometry::surface_for(
        crabitty_vt_core::Size::new(100, 30),
        &fonts.metrics(),
        startup.config.window.padding,
        scale,
    );
    assert_eq!(
        startup.surface_size_of(&fonts, scale, caption, Some((100, 30)), 1),
        grid
    );
    // Two tabs show the strip, and the panes keep their rows below it.
    let (w, h) = startup.surface_size_of(&fonts, scale, caption, Some((100, 30)), 2);
    assert_eq!((w, h), (grid.0, grid.1 + crate::chrome::px(30, 1.0)));
    let surface = SurfaceSize {
        width: w,
        height: h,
        scale,
    };
    let size = crabitty_vt_core::Size::new(100, 30);
    let pane = Pane::message(
        "",
        "test",
        crate::apply::engine_config(&startup.config, size),
        Arc::new(NoWake),
    );
    let renderer = Renderer::new(
        fonts,
        crate::apply::render_options(&startup.config),
        surface,
    );
    let mut win = TerminalWindow::new(startup.config.clone(), pane, renderer);
    win.disable_discovery();
    win.set_caption_mode(&mut Redraws::default(), caption);
    // The second tab runs nothing: no program is started for this test.
    let engine = crate::apply::engine_config(&startup.config, size);
    win.set_pane_spawner(Box::new(move |_| {
        Ok(Pane::message("", "test", engine.clone(), Arc::new(NoWake)))
    }));
    win.perform(
        &mut Redraws::default(),
        &crabitty_config::ActionRef::parse("new_tab").unwrap(),
    )
    .expect("a second tab");
    assert_eq!(win.available_cells(), (100, 30));
    win.shutdown();
}

/// The first window holds the configured grid below its strip: the
/// initial surface includes a drawn caption or an always-shown strip
/// (a drawn caption used to leave the panes one or two rows short).
#[test]
fn initial_surface_includes_the_strip_at_four_scales() {
    use crabitty_config::model::TabBarMode;
    for scale in [1.0f32, 1.25, 1.5, 2.0] {
        for (show, caption, strip_px) in [
            (TabBarMode::Auto, CaptionMode::System, 0),
            (TabBarMode::Auto, CaptionMode::Drawn, 36),
            (TabBarMode::Always, CaptionMode::System, 30),
            (TabBarMode::Never, CaptionMode::Drawn, 36),
        ] {
            let mut startup = crate::Startup::load_from(crabitty_config::Sources::default(), None);
            startup.config.tabs.show = show;
            let fc = FontConfig {
                families: vec!["TestMono".into()],
                size_pt: 12.0,
                hinting: Hinting::None,
                ..FontConfig::default()
            };
            let fonts = FontSystem::new(
                &fc,
                Scale(scale),
                Some(&crabitty_text::test_fonts::mono_record()),
            )
            .expect("test font loads");
            let plain = startup.surface_size(&fonts, Scale(scale));
            let (w, h) = startup.surface_size_for(&fonts, Scale(scale), caption);
            assert_eq!(w, plain.0);
            assert_eq!(
                h,
                plain.1 + crate::chrome::px(strip_px, scale),
                "{scale} {show:?}"
            );
            // A window of that size, told its caption mode, gives its pane
            // exactly the configured grid.
            let surface = SurfaceSize {
                width: w,
                height: h,
                scale: Scale(scale),
            };
            let size = startup.initial_size();
            let pane = Pane::message(
                "",
                "test",
                crate::apply::engine_config(&startup.config, size),
                Arc::new(NoWake),
            );
            let renderer = Renderer::new(
                fonts,
                crate::apply::render_options(&startup.config),
                surface,
            );
            let mut win = TerminalWindow::new(startup.config.clone(), pane, renderer);
            win.disable_discovery();
            win.set_caption_mode(&mut Redraws::default(), caption);
            assert_eq!(win.geometry().grid, size, "{scale} {show:?} {caption:?}");
            win.shutdown();
        }
    }
}
