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
//!
//! Every `// INTEGRATION:` comment names the core item that replaces the
//! seam next to it once the core additions land; each seam is one small
//! function or alias so the switch is a local edit.

use std::sync::Arc;

use hermitty_core::render::SurfaceSize;
use hermitty_core::{
    CoreError, LaunchOptions, Pane, PaneEvent, PaneSource, ScrollInput, Startup, TerminalWindow,
    Waker,
};
use hermitty_text::FontSystem;

// INTEGRATION: `hermitty_core::Scale` (core re-export of
// `hermitty_text::Scale`) replaces this alias.
pub(crate) type Scale = hermitty_text::Scale;

// INTEGRATION: `hermitty_core::ExitStatus` (core re-export of
// `hermitty_pty::ExitStatus`) replaces this alias; the shell's direct
// dependency on the pty crate then goes.
pub(crate) type ExitStatus = hermitty_pty::ExitStatus;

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

/// A source with no program behind it.
#[derive(Debug)]
struct NoProgram;

impl PaneSource for NoProgram {
    fn write(&self, _bytes: Vec<u8>) {}
    fn resize(&self, _size: hermitty_pty::WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> hermitty_vt_core::config::EngineRole {
        hermitty_vt_core::config::EngineRole::Owner
    }
}

/// A pane that shows why the program could not start (spec 8.5: "a spawn
/// failure shows the error in the window instead of closing it"). The
/// error is posted as `PaneEvent::Failed`, which the core shows as the
/// exit banner.
///
/// INTEGRATION: the core-provided pane that shows a spawn failure as text
/// replaces this function body.
pub(crate) fn failed_pane(
    startup: &Startup,
    options: &LaunchOptions,
    error: &CoreError,
    waker: Arc<dyn Waker>,
) -> Pane {
    let engine = startup.pane_options(options, &[]).engine;
    let terminal = hermitty_vt_core::Terminal::new(engine);
    let (pane, mut input) = Pane::from_source(terminal, Arc::new(NoProgram), waker);
    input.post(PaneEvent::Failed(format!(
        "Cannot start the program: {error}"
    )));
    input.end_of_output();
    pane
}

/// The window replaced its backend (device recreated after a loss).
/// `TerminalWindow::render` already reset the old backend and invalidated
/// the renderer's GPU state when it returned `Lost`, so today nothing else
/// is needed; a backend replaced for another reason needs the core call.
///
/// INTEGRATION: `terminal.gpu_reset()` (`TerminalWindow::gpu_reset`).
pub(crate) fn backend_replaced(terminal: &mut TerminalWindow) {
    let _ = terminal;
}

/// A horizontal wheel step (`WM_MOUSEHWHEEL`) as core input, `columns`
/// positive to the right. `None` today: the core's `ScrollInput` has no
/// horizontal amount yet, so the message is left to default processing.
///
/// INTEGRATION: `ScrollInput { columns, lines: 0.0, x, y, mods, precise }`
/// (`ScrollInput::columns`).
pub(crate) fn horizontal_scroll(
    columns: f64,
    x: f64,
    y: f64,
    mods: hermitty_core::input::Modifiers,
    precise: bool,
) -> Option<ScrollInput> {
    let _ = (columns, x, y, mods, precise);
    None
}
