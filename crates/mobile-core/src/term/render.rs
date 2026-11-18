//! The render glue (mobile spec 11.5, 12.1, 13): an attachment is the
//! surface's `FrameSource`. The render thread captures the pane on screen
//! under its terminal lock (the render spec's two-step capture) and
//! prepares the frame after unlocking.

use std::sync::atomic::Ordering;
use std::time::Instant;

use hermitty_mobile_surface::FrameSource;
use hermitty_render::{BackendCaps, GridGeometry, PreparedFrame, Renderer, ViewInput};

use super::dial::lock;
use super::session::Inner;

impl FrameSource for Inner {
    fn dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
            || self.view_gen.load(Ordering::Acquire) != self.drawn_gen.load(Ordering::Acquire)
    }

    fn draw<'r>(
        &self,
        renderer: &'r mut Renderer,
        caps: BackendCaps,
        now: Instant,
    ) -> Option<PreparedFrame<'r>> {
        // Cleared before the capture: a wake during it draws again.
        self.dirty.store(false, Ordering::Release);
        let generation = self.view_gen.load(Ordering::Acquire);
        {
            let m = lock(&self.model);
            let pane = m.focused().and_then(|p| m.panes.get(&p))?;
            if self.drawn_gen.swap(generation, Ordering::AcqRel) != generation {
                // Another pane (or a new mirror of it) under the same view:
                // every row is captured again.
                renderer.retain_views(&[]);
            }
            let view = ViewInput {
                scroll_back: 0,
                selection: &[],
                preedit: None,
                banner: None,
                focused: true,
                cursor_blink_on: true,
                highlights: &[],
            };
            let mut t = pane.lock();
            renderer.capture(&mut t, &view, now);
        }
        Some(renderer.prepare_frame(caps))
    }

    fn set_geometry(&self, geometry: GridGeometry) {
        Inner::set_geometry(self, geometry);
    }
}
