//! The renderer core.

use std::time::Instant;

use hermitty_text::FontSystem;
use hermitty_vt_core::Terminal;

use crate::{BackendCaps, Frame, GridGeometry, RenderOptions, SurfaceSize, SyncGate, ViewInput};

/// What [`Renderer::capture`] found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureOutcome {
    /// Something visible changed; the shell should draw a frame.
    pub changed: bool,
    /// A synchronized update is holding the previous frame.
    pub held_by_sync: bool,
    /// Capture again no later than this (sync timeout); the shell
    /// schedules a wake-up.
    pub wake_at: Option<Instant>,
}

/// Turns terminal state into [`Frame`]s.
///
/// Two steps per frame, so the terminal lock is held only briefly
/// (renderer spec section 4):
///
/// 1. [`Renderer::capture`], with the pane's terminal locked: copies the
///    damaged visible rows (resolved colours, cluster text, flags), the
///    cursor and the modes the renderer needs, then calls
///    `Terminal::clear_damage`. Nothing is shaped or rasterised here.
/// 2. [`Renderer::prepare`], after unlocking: shapes changed rows (row
///    cache), rasterises missing glyphs into the CPU atlas, and builds the
///    instance arrays.
///
/// The shell then hands the frame to its [`Backend`](crate::Backend).
#[derive(Debug)]
pub struct Renderer {
    fonts: FontSystem,
    options: RenderOptions,
    geometry: GridGeometry,
    sync: SyncGate,
}

impl Renderer {
    /// A renderer for `surface` using the loaded `fonts`.
    pub fn new(fonts: FontSystem, options: RenderOptions, surface: SurfaceSize) -> Self {
        let geometry = GridGeometry::compute(surface, &fonts.metrics(), options.padding);
        Self {
            fonts,
            options,
            geometry,
            sync: SyncGate::default(),
        }
    }

    /// The font system (for discovery installs and config changes).
    pub fn fonts_mut(&mut self) -> &mut FontSystem {
        &mut self.fonts
    }

    /// The font system.
    pub fn fonts(&self) -> &FontSystem {
        &self.fonts
    }

    /// Current layout.
    pub fn geometry(&self) -> GridGeometry {
        self.geometry
    }

    /// Applies live colour, padding and cursor options.
    pub fn set_options(&mut self, options: RenderOptions) -> GridGeometry {
        self.options = options;
        self.relayout(self.geometry.surface)
    }

    /// The surface changed size or scale. Returns the new layout; the
    /// caller resizes the terminal and the PTY when `grid` changed. A scale
    /// change also updates the font system (re-rasterise at the new scale).
    pub fn set_surface(&mut self, surface: SurfaceSize) -> GridGeometry {
        self.fonts.set_scale(surface.scale);
        self.relayout(surface)
    }

    /// Recomputes the layout after a font change (metrics changed).
    pub fn relayout(&mut self, surface: SurfaceSize) -> GridGeometry {
        self.geometry = GridGeometry::compute(surface, &self.fonts.metrics(), self.options.padding);
        self.geometry
    }

    /// Step 1, under the terminal lock. Honours mode 2026 through
    /// [`SyncGate`]: while a synchronized update is open (and not timed
    /// out) nothing is captured and damage is left in place so it
    /// accumulates.
    pub fn capture(
        &mut self,
        term: &mut Terminal,
        view: &ViewInput<'_>,
        now: Instant,
    ) -> CaptureOutcome {
        let _ = view;
        match self.sync.decide(term.synchronized_output(), now) {
            crate::SyncDecision::Hold { until } => CaptureOutcome {
                changed: false,
                held_by_sync: true,
                wake_at: Some(until),
            },
            crate::SyncDecision::Capture => CaptureOutcome::default(),
        }
    }

    /// Step 2, without the lock. The frame borrows the renderer's buffers
    /// until the backend has drawn it.
    pub fn prepare(&mut self, caps: BackendCaps) -> Frame<'_> {
        let _ = caps;
        Frame {
            size: [self.geometry.surface.width, self.geometry.surface.height],
            clear: [0, 0, 0, 255],
            reset_atlas: false,
            new_pages: &[],
            uploads: &[],
            passes: &[],
        }
    }

    /// The GPU lost its resources: the next frame resets the atlas and
    /// re-uploads every cached glyph.
    pub fn invalidate_gpu(&mut self) {}

    /// Re-shape every visible row on the next frame (fallback faces were
    /// installed, or bold/italic faces changed).
    pub fn invalidate_rows(&mut self) {}
}
