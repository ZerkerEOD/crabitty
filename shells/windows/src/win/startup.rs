//! The seam to the core's start-up work (renderer spec section 12): load
//! the configuration (startup cache or TOML), spawn the pane, load the
//! primary face, create the renderer and the `TerminalWindow`.
//!
//! That work is terminal logic shared with the GTK shell, so it belongs in
//! the core crate (spec section 3: "shells contain no terminal logic").
//! The core's fixed Phase 2 interface does not have it yet; this module
//! mirrors the API the shell needs, with the method names and signatures
//! proposed for `hermitty_core::startup::Startup` (work package W report).
//! Once the core provides it, this file becomes a re-export.

use std::sync::Arc;

use hermitty_core::render::SurfaceSize;
use hermitty_core::{CoreError, LaunchOptions, TerminalWindow, Waker};
use hermitty_text::Scale;

/// Start-up state between `main` and the first frame.
pub(crate) struct Startup {
    options: LaunchOptions,
    waker: Arc<dyn Waker>,
}

impl Startup {
    /// Loads the configuration and spawns the pane on its threads, in
    /// parallel with window creation. Marks `config_loaded` and
    /// `pty_spawned`. A failed spawn is kept and shown in the window.
    pub(crate) fn begin(options: &LaunchOptions, waker: Arc<dyn Waker>) -> Self {
        Self {
            options: options.clone(),
            waker,
        }
    }

    /// Loads the primary face at `scale` (marks `primary_font_ready`) and
    /// returns the surface size in physical pixels that holds
    /// `window.columns` by `window.rows` plus padding.
    pub(crate) fn initial_surface_size(&mut self, scale: Scale) -> Result<(u32, u32), CoreError> {
        let _ = (&self.options, &self.waker, scale);
        Err(CoreError::Unimplemented("hermitty_core::startup"))
    }

    /// Creates the renderer for `surface` and the window.
    pub(crate) fn into_window(self, surface: SurfaceSize) -> Result<TerminalWindow, CoreError> {
        let _ = surface;
        Err(CoreError::Unimplemented("hermitty_core::startup"))
    }
}
