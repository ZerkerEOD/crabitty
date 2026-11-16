//! What the window draws and feeds input to.
//!
//! The window talks to its content only through [`Content`], whose methods
//! are exactly the [`TerminalWindow`] methods the spec names (section 10.1:
//! `render`, `surface_changed`, `handle_input`, `on_wake`, clipboard
//! answers, `shutdown`). `TerminalWindow` implements it directly, so the real
//! terminal drops in unchanged once work package K fills in the core.
//!
//! [`Placeholder`] draws a synthetic frame (background, a cell-sized block
//! where the cursor would be, and a status strip) without fonts or a pane.
//! It is what the window shows when the pane cannot start (spec 8.5: "a
//! spawn failure shows the error in the window instead of closing it"; the
//! text of the error goes to standard error until the core can draw text
//! without a pane), and what the window smoke tests draw while the core is
//! a stub.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use hermitty_core::render::{
    Backend, BackendError, Frame, GridGeometry, Pass, RectInstance, RectKind, SurfaceSize,
};
use hermitty_core::{ClipboardToken, Host, InputEvent, PromptId, RenderReport, TerminalWindow};
use hermitty_render_gl::{GlBackend, GlTarget};

/// The window's content (UI thread only).
pub(crate) trait Content {
    /// Surface size or scale changed.
    fn surface_changed(&mut self, host: &mut dyn Host, surface: SurfaceSize);
    /// One translated input event.
    fn handle_input(&mut self, host: &mut dyn Host, event: InputEvent);
    /// The waker fired or a scheduled wake is due.
    fn on_wake(&mut self, host: &mut dyn Host, now: Instant);
    /// Draws one frame on GTK's current context.
    fn render(
        &mut self,
        backend: &mut GlBackend,
        target: GlTarget,
        now: Instant,
    ) -> Result<RenderReport, BackendError>;
    /// Current layout, when there is a grid.
    fn geometry(&self) -> Option<GridGeometry>;
    /// `mouse.scroll_lines`.
    fn scroll_lines(&self) -> u16;
    /// Answer to [`Host::read_clipboard`].
    fn clipboard_text(&mut self, token: ClipboardToken, text: Option<String>);
    /// Answer to [`Host::ask_clipboard_read`].
    fn answer_clipboard_prompt(&mut self, id: PromptId, allow: bool);
    /// The window is closing.
    fn shutdown(&mut self);
}

impl Content for TerminalWindow {
    fn surface_changed(&mut self, host: &mut dyn Host, surface: SurfaceSize) {
        TerminalWindow::surface_changed(self, host, surface);
    }
    fn handle_input(&mut self, host: &mut dyn Host, event: InputEvent) {
        TerminalWindow::handle_input(self, host, event);
    }
    fn on_wake(&mut self, host: &mut dyn Host, now: Instant) {
        TerminalWindow::on_wake(self, host, now);
    }
    fn render(
        &mut self,
        backend: &mut GlBackend,
        target: GlTarget,
        now: Instant,
    ) -> Result<RenderReport, BackendError> {
        TerminalWindow::render(self, backend, target, now)
    }
    fn geometry(&self) -> Option<GridGeometry> {
        Some(TerminalWindow::geometry(self))
    }
    fn scroll_lines(&self) -> u16 {
        self.config().mouse.scroll_lines
    }
    fn clipboard_text(&mut self, token: ClipboardToken, text: Option<String>) {
        TerminalWindow::clipboard_text(self, token, text);
    }
    fn answer_clipboard_prompt(&mut self, id: PromptId, allow: bool) {
        TerminalWindow::answer_clipboard_prompt(self, id, allow);
    }
    fn shutdown(&mut self) {
        TerminalWindow::shutdown(self);
    }
}

/// Premultiplied sRGB colours of the placeholder.
const BACKGROUND: [u8; 4] = [0x1e, 0x1e, 0x2e, 0xff];
const BLOCK: [u8; 4] = [0xcd, 0xd6, 0xf4, 0xff];
const STRIP_OK: [u8; 4] = [0x89, 0xb4, 0xfa, 0xff];
const STRIP_ERROR: [u8; 4] = [0xf3, 0x8b, 0xa8, 0xff];

/// Placeholder cell size in logical pixels (a typical 11 pt monospace cell).
const CELL: (f32, f32) = (9.0, 18.0);
const PADDING: f32 = 2.0;

/// A record of what reached the content, shared with the smoke tests.
pub(crate) type InputLog = Rc<RefCell<Vec<InputEvent>>>;

/// Clipboard answers that reached the content (smoke tests).
pub(crate) type ClipboardLog = Rc<RefCell<Vec<(ClipboardToken, Option<String>)>>>;

/// The synthetic content.
#[derive(Debug)]
pub(crate) struct Placeholder {
    surface: Option<SurfaceSize>,
    error: bool,
    log: InputLog,
    clipboard: ClipboardLog,
    rects: Vec<RectInstance>,
}

impl Placeholder {
    /// `error`: the pane failed (red strip) rather than a plain test frame.
    pub(crate) fn new(error: bool, log: InputLog) -> Self {
        Self {
            surface: None,
            error,
            log,
            clipboard: ClipboardLog::default(),
            rects: Vec::new(),
        }
    }

    /// Records clipboard answers in `log`.
    pub(crate) fn with_clipboard_log(mut self, log: ClipboardLog) -> Self {
        self.clipboard = log;
        self
    }
}

/// The placeholder's instances for a surface (pure; unit tested).
fn placeholder_rects(surface: SurfaceSize, error: bool, out: &mut Vec<RectInstance>) {
    out.clear();
    let s = if surface.scale.0.is_finite() && surface.scale.0 > 0.0 {
        surface.scale.0
    } else {
        1.0
    };
    let (w, h) = (surface.width as f32, surface.height as f32);
    let pad = (PADDING * s).round();
    let (cw, ch) = ((CELL.0 * s).round(), (CELL.1 * s).round());
    let solid = |rect: [f32; 4], color: [u8; 4]| RectInstance {
        rect,
        color,
        kind: RectKind::Solid as u32,
        param: [0.0; 2],
    };
    // Cursor block at cell (0, 0).
    out.push(solid([pad, pad, cw, ch], BLOCK));
    // Status strip along the bottom, one cell high.
    let strip = ch.min(h);
    out.push(solid(
        [0.0, h - strip, w, strip],
        if error { STRIP_ERROR } else { STRIP_OK },
    ));
}

impl Content for Placeholder {
    fn surface_changed(&mut self, host: &mut dyn Host, surface: SurfaceSize) {
        self.surface = Some(surface);
        host.request_redraw();
    }
    fn handle_input(&mut self, _host: &mut dyn Host, event: InputEvent) {
        self.log.borrow_mut().push(event);
    }
    fn on_wake(&mut self, _host: &mut dyn Host, _now: Instant) {}
    fn render(
        &mut self,
        backend: &mut GlBackend,
        target: GlTarget,
        _now: Instant,
    ) -> Result<RenderReport, BackendError> {
        let Some(surface) = self.surface else {
            return Ok(RenderReport::default());
        };
        placeholder_rects(surface, self.error, &mut self.rects);
        let passes = [Pass {
            below: &self.rects,
            glyphs: &[],
            above: &[],
        }];
        let frame = Frame {
            size: [surface.width, surface.height],
            clear: BACKGROUND,
            reset_atlas: false,
            new_pages: &[],
            uploads: &[],
            passes: &passes,
        };
        backend.draw(&frame, target)?;
        Ok(RenderReport {
            drew: true,
            first_content: false,
            wake_at: None,
        })
    }
    fn geometry(&self) -> Option<GridGeometry> {
        None
    }
    fn scroll_lines(&self) -> u16 {
        3
    }
    fn clipboard_text(&mut self, token: ClipboardToken, text: Option<String>) {
        self.clipboard.borrow_mut().push((token, text));
    }
    fn answer_clipboard_prompt(&mut self, _id: PromptId, _allow: bool) {}
    fn shutdown(&mut self) {}
}

/// The placeholder's colours, for the smoke tests' read-back check.
pub(crate) const PLACEHOLDER_COLOURS: [[u8; 4]; 3] = [BACKGROUND, BLOCK, STRIP_OK];

/// The initial logical window size before the core can measure a font:
/// 80 x 24 placeholder cells plus padding.
pub(crate) const INITIAL_LOGICAL_SIZE: (i32, i32) = (
    (80.0 * CELL.0 + 2.0 * PADDING) as i32,
    (24.0 * CELL.1 + 2.0 * PADDING) as i32,
);

#[cfg(test)]
mod tests {
    use hermitty_text::Scale;

    use super::*;

    #[test]
    fn placeholder_scales_with_the_surface() {
        let mut out = Vec::new();
        let s = SurfaceSize {
            width: 1000,
            height: 500,
            scale: Scale(1.25),
        };
        placeholder_rects(s, false, &mut out);
        assert_eq!(out.len(), 2);
        // 2 * 1.25 = 2.5 rounds to 3 (half away from zero); 9 * 1.25 = 11.25.
        assert_eq!(out[0].rect, [3.0, 3.0, 11.0, 23.0]);
        assert_eq!(out[1].rect, [0.0, 477.0, 1000.0, 23.0]);
        assert_eq!(out[1].color, STRIP_OK);
        placeholder_rects(
            SurfaceSize {
                scale: Scale(f32::NAN),
                ..s
            },
            true,
            &mut out,
        );
        assert_eq!(out[0].rect, [2.0, 2.0, 9.0, 18.0]);
        assert_eq!(out[1].color, STRIP_ERROR);
    }

    #[test]
    fn initial_size() {
        assert_eq!(INITIAL_LOGICAL_SIZE, (724, 436));
    }
}
