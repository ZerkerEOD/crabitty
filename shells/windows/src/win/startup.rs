//! The core's start-up sequence as the Win32 shell runs it (renderer spec
//! section 12), and the seams for core items that are being added in
//! parallel.
//!
//! Order (`run` in `mod.rs` drives it):
//! 1. [`load_and_spawn`]: `Startup::load` (cache or TOML, marks
//!    `config_loaded`), then `Startup::spawn_pane` (marks `pty_spawned`)
//!    before any window exists. A failed spawn becomes a pane that shows
//!    the error ([`failed_pane`]), so the window still opens (spec 8.5).
//! 2. The shell registers its class (`toolkit_init`) and creates the window.
//! 3. [`fonts_for`]: `Startup::load_fonts` at the window's scale (marks
//!    `primary_font_ready`) and `Startup::surface_size` for the initial
//!    client size; the window is sized, `window_realized` marked.
//! 4. [`create_window`]: `TerminalWindow::create_with_fonts` for the real
//!    client size.

use std::sync::Arc;

use hermitty_core::render::SurfaceSize;
use hermitty_core::{CoreError, LaunchOptions, Pane, ScrollInput, Startup, TerminalWindow, Waker};
use hermitty_text::FontSystem;

pub(crate) type Scale = hermitty_core::Scale;

pub(crate) type ExitStatus = hermitty_core::ExitStatus;

/// Loads the configuration and spawns the pane, as early as possible.
pub(crate) fn load_and_spawn(options: &LaunchOptions, waker: Arc<dyn Waker>) -> (Startup, Pane) {
    let startup = Startup::load(options);
    // The Win32 shell sets no variables in its own environment for the
    // child to lose (the GTK shell does; spec 10.1).
    let pane = match startup.spawn_pane(options, &[], Arc::clone(&waker)) {
        Ok(p) => p,
        Err(e) => failed_pane(&startup, options, &e, waker),
    };
    (startup, pane)
}

/// The primary face at `scale` and the client size that holds the
/// configured grid.
pub(crate) fn fonts_for(
    startup: &Startup,
    scale: Scale,
) -> Result<(FontSystem, (u32, u32)), CoreError> {
    let fonts = startup.load_fonts(scale)?;
    let size = startup.surface_size(&fonts, scale);
    Ok((fonts, size))
}

/// The window state for the real client area.
pub(crate) fn create_window(
    startup: Startup,
    pane: Pane,
    fonts: FontSystem,
    surface: SurfaceSize,
) -> TerminalWindow {
    TerminalWindow::create_with_fonts(startup, pane, fonts, surface)
}

/// A pane that shows why the program could not start (spec 8.5: "a spawn
/// failure shows the error in the window instead of closing it").
pub(crate) fn failed_pane(
    startup: &Startup,
    options: &LaunchOptions,
    error: &CoreError,
    waker: Arc<dyn Waker>,
) -> Pane {
    startup.failed_pane(options, error, waker)
}

/// The window replaced its backend (device recreated after a loss): the
/// renderer's GPU-side state is invalidated so the atlas is uploaded again.
pub(crate) fn backend_replaced(terminal: &mut TerminalWindow) {
    terminal.gpu_reset();
}

/// A horizontal wheel step (`WM_MOUSEHWHEEL`) as core input. `columns` is
/// positive to the right, as Windows reports it; the core's
/// `ScrollInput::columns` is positive to the left.
pub(crate) fn horizontal_scroll(
    columns: f64,
    x: f64,
    y: f64,
    mods: hermitty_core::input::Modifiers,
    precise: bool,
) -> Option<ScrollInput> {
    Some(ScrollInput {
        lines: 0.0,
        columns: -columns,
        x,
        y,
        mods,
        precise,
    })
}
