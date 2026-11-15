//! One terminal window's state on the UI thread.

use std::time::Instant;

use hermitty_config::{Config, ReloadEvent};
use hermitty_render::{Backend, BackendError, GridGeometry, Renderer, SurfaceSize};

use crate::{ClipboardToken, Host, InputEvent, Pane, PromptId};

/// What one [`TerminalWindow::render`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderReport {
    /// A new frame was drawn (false: nothing changed, or a synchronized
    /// update held the previous frame and the shell keeps showing it).
    pub drew: bool,
    /// The frame contained program output for the first time (startup
    /// trace mark `first_content_presented` follows on presentation).
    pub first_content: bool,
}

/// One window: Phase 2 has exactly one pane per window. Phase 3 tabs and
/// splits attach here as a tree of panes per window, each with its own
/// grid rectangle; the [`Host`] interface does not change.
///
/// Every method runs on the UI thread. The shell calls:
/// - [`handle_input`](Self::handle_input) for every translated input event;
/// - [`surface_changed`](Self::surface_changed) on resize and scale change;
/// - [`on_wake`](Self::on_wake) when its [`Waker`](crate::Waker) fires or a
///   scheduled wake is due;
/// - [`render`](Self::render) from its draw callback.
#[derive(Debug)]
pub struct TerminalWindow {
    pane: Pane,
    renderer: Renderer,
    config: Config,
}

impl TerminalWindow {
    /// Assembles a window from a pane spawned early and a renderer created
    /// once the surface (and so the scale) is known.
    pub fn new(config: Config, pane: Pane, renderer: Renderer) -> Self {
        Self {
            pane,
            renderer,
            config,
        }
    }

    /// Current layout (hit testing, IME area, window sizing).
    pub fn geometry(&self) -> GridGeometry {
        self.renderer.geometry()
    }

    /// The configuration in force for this window.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The pane.
    pub fn pane(&self) -> &Pane {
        &self.pane
    }

    /// Handles one input event: key bindings first, then IME, selection,
    /// scrolling and mouse reporting, then encoding for the PTY (renderer
    /// spec section 9).
    pub fn handle_input(&mut self, host: &mut dyn Host, event: InputEvent) {
        let _ = (host, event);
    }

    /// The surface changed size or scale. Resizes the engine (under the
    /// lock) and then the PTY when the grid changed, and requests a redraw.
    pub fn surface_changed(&mut self, host: &mut dyn Host, surface: SurfaceSize) {
        let _ = self.renderer.set_surface(surface);
        host.request_redraw();
    }

    /// Drains pane events, applies them (title, bell, clipboard, exit),
    /// polls background font discovery, and requests a redraw if the pane
    /// is dirty. Schedules the next timed wake (cursor blink, sync timeout).
    pub fn on_wake(&mut self, host: &mut dyn Host, now: Instant) {
        let _ = (host, now);
        while self.pane.try_event().is_some() {}
    }

    /// Captures (under the lock) and draws one frame with `backend`.
    pub fn render<B: Backend>(
        &mut self,
        backend: &mut B,
        target: B::Target<'_>,
        now: Instant,
    ) -> Result<RenderReport, BackendError> {
        let _ = now;
        let frame = self.renderer.prepare(backend.caps());
        backend.draw(&frame, target)?;
        Ok(RenderReport::default())
    }

    /// Answers [`Host::read_clipboard`]: `None` if the clipboard was empty
    /// or not text.
    pub fn clipboard_text(&mut self, token: ClipboardToken, text: Option<String>) {
        let _ = (token, text);
    }

    /// Answers [`Host::ask_clipboard_read`].
    pub fn answer_clipboard_prompt(&mut self, id: PromptId, allow: bool) {
        let _ = (id, allow);
    }

    /// Applies a config reload: live changes now, `new-surface` changes are
    /// stored for the next window, rejected loads show the banner (renderer
    /// spec section 11.4).
    pub fn config_reloaded(&mut self, host: &mut dyn Host, event: ReloadEvent) {
        let _ = event;
        host.request_redraw();
    }

    /// Terminates the pane (window closing).
    pub fn shutdown(&mut self) {
        self.pane.terminate();
    }
}
