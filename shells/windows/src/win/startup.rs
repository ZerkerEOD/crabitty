//! The core's start-up sequence as the Win32 shell runs it (renderer spec
//! section 12), and the small adapters to core input and GPU reset.
//!
//! Order (`run` in `mod.rs` drives it):
//! 1. `Startup::load` (cache or TOML, marks `config_loaded`); what the
//!    start does with the windows of an earlier run is decided
//!    (`restore::decide`); then [`spawn_first`]: `Startup::spawn_pane`
//!    (marks `pty_spawned`) before any window exists, unless the window is
//!    to be a restored one or a session. A failed spawn becomes a pane
//!    that shows the error ([`failed_pane`]), so the window still opens
//!    (spec 8.5).
//! 2. The shell registers its class (`toolkit_init`) and creates the window.
//! 3. [`fonts_for`]: `Startup::load_fonts` at the window's scale (marks
//!    `primary_font_ready`) and `Startup::surface_size` for the initial
//!    client size; the window is sized, `window_realized` marked.
//! 4. [`create_window`]: `TerminalWindow::create_with_fonts` for the real
//!    client size.

use std::sync::Arc;

use crabitty_core::render::SurfaceSize;
use crabitty_core::{CoreError, LaunchOptions, Pane, ScrollInput, Startup, TerminalWindow, Waker};
use crabitty_text::FontSystem;

pub(crate) type ExitStatus = crabitty_core::ExitStatus;

/// Spawns the first window's pane, as early as possible. A window that is
/// to show a restored record (`restored`) starts nothing: its pane is a
/// placeholder, filled before its first frame. A session window
/// (`--session`, a persistent profile; remote-sessions 8.3, 10.2) spawns
/// nothing either: its pane is a placeholder and the request is returned
/// for `TerminalWindow::open_session_window`.
pub(crate) fn spawn_first(
    startup: &Startup,
    options: &LaunchOptions,
    restored: bool,
    waker: Arc<dyn Waker>,
) -> (Pane, Option<crabitty_core::instance::WindowRequest>) {
    if restored {
        let pane = TerminalWindow::session_placeholder(&startup.config, "", waker);
        return (pane, None);
    }
    if let Some(r) = crabitty_core::instance::launch_session(options, &startup.config) {
        let pane = TerminalWindow::session_placeholder(&startup.config, "", waker);
        return (pane, Some(r));
    }
    // The Win32 shell sets no variables in its own environment for the
    // child to lose (the GTK shell does; spec 10.1).
    let pane = match startup.spawn_pane(options, &[], Arc::clone(&waker)) {
        Ok(p) => p,
        Err(e) => failed_pane(startup, options, &e, waker),
    };
    (pane, None)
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
    mods: crabitty_core::input::Modifiers,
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
