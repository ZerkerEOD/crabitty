//! The seam to the core's startup API (work package K).
//!
//! Spec 12 orders startup as: load config, spawn the pane in parallel with
//! toolkit init, and build the renderer (primary font, `Renderer::new`)
//! once the window's surface and scale are known. The core's public API
//! does not have those entry points yet (`Pane::spawn_local` takes engine
//! and PTY types the shell should not assemble itself, and nothing builds
//! a `TerminalWindow` from a config and a surface), so this module is the
//! single place that will call them. Until then [`spawn`] reports the core
//! as unimplemented and the window shows the placeholder with the error
//! (spec 8.5).
//!
//! Signatures requested from work package K (all in `hermitty_core`):
//!
//! ```ignore
//! /// Startup state: config loaded (startup cache or TOML; mark
//! /// `config_loaded`), diagnostics kept for the banner.
//! pub struct Startup { /* config, diagnostics, ... */ }
//! impl Startup {
//!     pub fn load(options: &LaunchOptions) -> Startup;
//!     /// Logical size of `window.columns` x `window.rows` plus padding,
//!     /// from the primary font's metrics at scale 1 (cached path).
//!     pub fn initial_logical_size(&self) -> (u32, u32);
//!     /// `env::child_command` + `Pane::spawn_local` with the engine
//!     /// config from the loaded config; mark `pty_spawned`.
//!     pub fn spawn_pane(&self, options: &LaunchOptions, injected: &[OsString],
//!                       waker: Arc<dyn Waker>) -> Result<Pane, CoreError>;
//!     /// Fonts and renderer for `surface` (mark `primary_font_ready`); a
//!     /// failed pane gives a window that shows the error as text.
//!     pub fn into_window(self, pane: Result<Pane, CoreError>,
//!                        surface: SurfaceSize) -> Result<TerminalWindow, CoreError>;
//! }
//! ```

use std::ffi::OsString;
use std::sync::Arc;

use hermitty_core::{CoreError, LaunchOptions, Waker};

use super::content::Content;

/// A started pane and the loaded config, waiting for a surface. Empty
/// until the core provides [`spawn`]'s building blocks.
#[derive(Debug)]
pub(crate) enum Pending {}

/// Loads the config and spawns the pane (before `gtk::init`).
pub(crate) fn spawn(
    options: &LaunchOptions,
    injected: &[OsString],
    waker: Arc<dyn Waker>,
) -> Result<Pending, CoreError> {
    let _ = (options, injected, waker);
    Err(CoreError::Unimplemented(
        "core startup (config load, pane spawn, renderer construction)",
    ))
}

/// The content for a started pane: builds the `TerminalWindow` on the
/// first `surface_changed` (when the framebuffer size and scale are known).
pub(crate) fn content(pending: Pending) -> Box<dyn Content> {
    match pending {}
}

/// The initial logical window size for a started pane.
pub(crate) fn initial_size(pending: &Pending) -> (i32, i32) {
    match *pending {}
}
