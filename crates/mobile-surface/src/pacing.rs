//! Frame pacing (mobile spec 12.1, 13.2): a frame only on a vsync tick
//! from the shell, only while the surface is visible and has a drawable
//! size, and only when the source is dirty or something forces a redraw
//! (a new source, a resize, a font change, a surface that was out of
//! date). Ticks that arrive while a frame is being drawn are coalesced by
//! the render thread's inbox, so at most one frame is in flight; this
//! state machine also drops stale and repeated ticks.
//!
//! Pure logic, no clock and no GPU: the host tests drive it directly.

/// What became of a frame the pacer allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The frame reached the surface.
    Presented,
    /// The source had nothing to draw.
    Nothing,
    /// The surface was out of date or the GPU lost its resources: draw
    /// again on the next tick even when the source is clean.
    Retry,
    /// A device error: the frame is dropped; the next change draws again.
    Failed,
}

/// The pacing state of one surface.
#[derive(Clone, Debug)]
pub(crate) struct Pacer {
    visible: bool,
    drawable: bool,
    has_source: bool,
    forced: bool,
    last_tick: Option<u64>,
    presented: u64,
}

impl Pacer {
    /// A visible surface of drawable size without a source; the first
    /// frame after a source arrives is forced.
    pub(crate) fn new(drawable: bool) -> Self {
        Self {
            visible: true,
            drawable,
            has_source: false,
            forced: true,
            last_tick: None,
            presented: 0,
        }
    }

    /// `set_visible`: hidden surfaces never draw; showing one again
    /// forces a frame (the content may have changed while hidden).
    pub(crate) fn set_visible(&mut self, visible: bool) {
        if visible && !self.visible {
            self.forced = true;
        }
        self.visible = visible;
    }

    /// Whether the surface has a non-zero size.
    pub(crate) fn set_drawable(&mut self, drawable: bool) {
        self.drawable = drawable;
    }

    /// A source was set or cleared.
    pub(crate) fn set_source(&mut self, present: bool) {
        self.has_source = present;
        self.forced = true;
    }

    /// Geometry, scale, fonts or GPU state changed: the next tick draws.
    pub(crate) fn force(&mut self) {
        self.forced = true;
    }

    /// Whether a redraw is forced.
    #[cfg(test)]
    pub(crate) fn forced(&self) -> bool {
        self.forced
    }

    /// Frames presented so far.
    pub(crate) fn presented(&self) -> u64 {
        self.presented
    }

    /// Whether the tick at `frame_time_nanos` draws. `dirty` asks the
    /// source and is only called when nothing else decides.
    ///
    /// A tick not later than the last accepted one is stale (the shell
    /// posted it before an earlier one was handled) and is dropped. Ticks
    /// while hidden, without a size or without a source are ignored and do
    /// not advance the clock.
    pub(crate) fn on_tick(&mut self, frame_time_nanos: u64, dirty: impl FnOnce() -> bool) -> bool {
        if !self.visible || !self.drawable || !self.has_source {
            return false;
        }
        if self.last_tick.is_some_and(|t| frame_time_nanos <= t) {
            return false;
        }
        self.last_tick = Some(frame_time_nanos);
        self.forced || dirty()
    }

    /// Records the outcome of a frame [`Pacer::on_tick`] allowed.
    pub(crate) fn finished(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Presented => {
                self.forced = false;
                self.presented += 1;
            }
            Outcome::Nothing | Outcome::Failed => self.forced = false,
            Outcome::Retry => self.forced = true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> Pacer {
        let mut p = Pacer::new(true);
        p.set_source(true);
        p
    }

    #[test]
    fn no_frame_without_a_tick_source_size_or_visibility() {
        let mut p = Pacer::new(true);
        assert!(!p.on_tick(1, || true), "no source");
        p.set_source(true);
        p.set_drawable(false);
        assert!(!p.on_tick(2, || true), "zero size");
        p.set_drawable(true);
        p.set_visible(false);
        assert!(!p.on_tick(3, || true), "hidden");
        p.set_visible(true);
        assert!(p.on_tick(4, || false), "forced first frame");
    }

    #[test]
    fn the_first_frame_is_forced_then_only_dirty_ticks_draw() {
        let mut p = ready();
        assert!(p.on_tick(10, || false));
        p.finished(Outcome::Presented);
        assert!(!p.on_tick(20, || false), "clean source, nothing forced");
        assert!(p.on_tick(30, || true), "dirty source");
        p.finished(Outcome::Presented);
        assert_eq!(p.presented(), 2);
    }

    #[test]
    fn dirty_is_not_asked_when_the_frame_is_forced() {
        let mut p = ready();
        assert!(p.on_tick(1, || panic!("must not ask the source")));
    }

    #[test]
    fn stale_and_repeated_ticks_are_dropped() {
        let mut p = ready();
        assert!(p.on_tick(100, || true));
        p.finished(Outcome::Presented);
        assert!(!p.on_tick(100, || true), "same tick");
        assert!(!p.on_tick(90, || true), "older tick");
        assert!(p.on_tick(116, || true));
    }

    #[test]
    fn hidden_ticks_do_not_advance_the_clock() {
        let mut p = ready();
        p.set_visible(false);
        assert!(!p.on_tick(500, || true));
        p.set_visible(true);
        // A tick earlier than the hidden one still draws: it was never
        // accepted.
        assert!(p.on_tick(400, || false), "showing again forces a frame");
    }

    #[test]
    fn showing_again_forces_a_frame() {
        let mut p = ready();
        assert!(p.on_tick(1, || false));
        p.finished(Outcome::Presented);
        p.set_visible(false);
        p.set_visible(true);
        assert!(p.forced());
        assert!(p.on_tick(2, || false));
        // Hiding twice or showing a visible surface forces nothing.
        p.finished(Outcome::Presented);
        p.set_visible(true);
        assert!(!p.forced());
    }

    #[test]
    fn outcomes_set_or_clear_the_force() {
        let mut p = ready();
        assert!(p.on_tick(1, || false));
        p.finished(Outcome::Retry);
        assert!(p.on_tick(2, || false), "an out-of-date surface draws again");
        p.finished(Outcome::Nothing);
        assert!(!p.on_tick(3, || false));
        p.force();
        assert!(p.on_tick(4, || false));
        p.finished(Outcome::Failed);
        assert!(!p.on_tick(5, || false));
        assert_eq!(p.presented(), 0);
    }

    #[test]
    fn a_new_source_forces_a_frame() {
        let mut p = ready();
        assert!(p.on_tick(1, || false));
        p.finished(Outcome::Presented);
        p.set_source(true);
        assert!(p.on_tick(2, || false));
    }
}
