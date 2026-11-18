//! The render glue (mobile spec 11.5, 12.1, 13): an attachment is the
//! surface's `FrameSource`. The render thread captures the pane on screen
//! under its terminal lock (the render spec's two-step capture) and
//! prepares the frame after unlocking.

use std::sync::atomic::Ordering;
use std::time::Instant;

use hermitty_mobile_surface::FrameSource;
use hermitty_render::{BackendCaps, GridGeometry, PreparedFrame, Renderer, ViewInput};
use hermitty_vt_core::grid::RowId;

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
        // The input module's view of the session (scroll position,
        // selection, search, composition; MINPUT's accessors).
        let owner = self.owner();
        let input = owner.as_ref().map(|t| &t.inner.input);
        let preedit = input.and_then(crate::input::SessionInput::preedit);
        {
            let m = lock(&self.model);
            let pane = m.focused().and_then(|p| m.panes.get(&p))?;
            if self.drawn_gen.swap(generation, Ordering::AcqRel) != generation {
                // Another pane (or a new mirror of it) under the same view:
                // every row is captured again.
                renderer.retain_views(&[]);
            }
            let mut t = pane.lock();
            let mut highlights = Vec::new();
            let (scroll_back, selection) = match input {
                Some(i) => {
                    let scrolled = i.scrolled_back(pane, &t);
                    let size = t.size();
                    let bottom = t.grid().active_row_id(0).0;
                    let top = RowId(bottom.saturating_sub(u64::from(scrolled)));
                    let spans = i.selection_spans(pane, &t, top, size.rows, size.cols);
                    i.search_highlights(
                        pane,
                        &t,
                        usize::try_from(scrolled).unwrap_or(usize::MAX),
                        &mut highlights,
                    );
                    (scrolled, spans)
                }
                None => (0, Vec::new()),
            };
            let view = ViewInput {
                scroll_back,
                selection: &selection,
                preedit: preedit.as_ref(),
                banner: None,
                focused: true,
                cursor_blink_on: true,
                highlights: &highlights,
            };
            renderer.capture(&mut t, &view, now);
        }
        if let Some(pt) = input.and_then(crate::input::SessionInput::take_font_size) {
            // Applied by the events thread (not under the render thread's
            // call into this source).
            *lock(&self.font_pending) = Some(pt);
            self.poke();
        }
        Some(renderer.prepare_frame(caps))
    }

    fn set_geometry(&self, geometry: GridGeometry) {
        Inner::set_geometry(self, geometry);
    }
}
