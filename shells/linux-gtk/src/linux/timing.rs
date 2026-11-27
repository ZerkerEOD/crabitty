//! Startup stage times the shell observes (renderer spec section 12).
//!
//! The marks also go to `crabitty_core::trace` (the versioned trace of ADR
//! 0117, written with `--startup-trace`); these copies exist only so the
//! smoke-test driver can report the split. Nothing is printed in normal
//! runs.

use std::cell::Cell;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// Where `first_frame_presented` came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresentSource {
    /// `GdkFrameTimings::presentation_time` (Wayland `wp_presentation`, X11
    /// Present).
    Feedback,
    /// No feedback: the first frame-clock tick after the frame.
    Swap,
    /// No tick at all: the frame clock did not run (a desktop that does
    /// not draw the window sends no frame callback), and the watch ended
    /// by its timer. Not a presentation.
    Timer,
}

impl PresentSource {
    /// The source as the startup trace names it.
    pub(crate) const fn trace_name(self, wayland: bool) -> &'static str {
        match (self, wayland) {
            (Self::Feedback, true) => "wp_presentation",
            (Self::Feedback, false) => "x11_frame_timings",
            (Self::Swap, _) => "swap",
            (Self::Timer, _) => "timer",
        }
    }
}

/// A tick gives up waiting for complete frame timings after this long and
/// takes the tick's own time.
pub(crate) const PRESENT_GIVE_UP: Duration = Duration::from_millis(500);

/// The watch of a first presentation ends by the clock this long after it
/// was armed when no tick ended it: twice [`PRESENT_GIVE_UP`], so that on a
/// desktop that draws the window a tick has ended it first.
pub(crate) const PRESENT_TIMER: Duration = Duration::from_secs(1);

/// A window that has been mapped this long without having reported its
/// first frame reports it all the same (GTK's documents do not say that a
/// first frame is drawn for a window the desktop never asks to draw).
pub(crate) const MAPPED_GUARD: Duration = Duration::from_secs(5);

/// How a watch of a first presentation ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ending {
    /// A tick found the frame's timings complete.
    Complete,
    /// A tick came after [`PRESENT_GIVE_UP`] without complete timings.
    GaveUp,
    /// No tick ended it before [`PRESENT_TIMER`].
    Timer,
}

/// The decision of one watch: the first of a tick with complete timings,
/// a tick after the give-up, and the timer, exactly once.
#[derive(Debug, Default)]
pub(crate) struct PresentWatch {
    ended: Cell<bool>,
}

impl PresentWatch {
    /// Whether the watch has ended.
    pub(crate) fn ended(&self) -> bool {
        self.ended.get()
    }

    /// A tick, `elapsed` after the watch was armed.
    pub(crate) fn tick(&self, elapsed: Duration, complete: bool) -> Option<Ending> {
        if self.ended.get() {
            return None;
        }
        let ending = if complete {
            Ending::Complete
        } else if elapsed > PRESENT_GIVE_UP {
            Ending::GaveUp
        } else {
            return None;
        };
        self.ended.set(true);
        Some(ending)
    }

    /// The timer fired.
    pub(crate) fn timer(&self) -> Option<Ending> {
        (!self.ended.replace(true)).then_some(Ending::Timer)
    }
}

/// Instants of the startup stages, all on the monotonic clock.
#[derive(Clone, Debug, Default)]
pub(crate) struct Stages {
    /// `run` entered.
    pub run: Option<Instant>,
    /// Milliseconds from the harness's spawn time (`<ENV_PREFIX>_TRACE_T0_NS`,
    /// `CLOCK_MONOTONIC`) to `run`, when the harness set it.
    pub t0_to_run_ms: Option<f64>,
    /// Pane spawn attempted (in parallel with toolkit init).
    pub pty_spawned: Option<Instant>,
    /// `gtk::init` returned.
    pub toolkit_init: Option<Instant>,
    /// Primary font loaded and `TerminalWindow` built.
    pub fonts_ready: Option<Instant>,
    /// Window, area and controllers built.
    pub window_built: Option<Instant>,
    /// The window was presented (`gtk_window_present` returned).
    pub window_presented: Option<Instant>,
    /// GtkGLArea `realize` reached our handler (GTK's context exists).
    pub gl_context: Option<Instant>,
    /// GL context and backend ready.
    pub window_realized: Option<Instant>,
    /// First `render` finished drawing.
    pub first_frame_submitted: Option<Instant>,
    /// First frame on screen.
    pub first_frame_presented: Option<(Instant, PresentSource)>,
    /// First frame with program output on screen.
    pub first_content_presented: Option<(Instant, PresentSource)>,
}

impl Stages {
    /// Stages starting now. Reads the harness's t0 if present.
    pub(crate) fn start() -> Self {
        let run = Instant::now();
        // GLib's monotonic clock is CLOCK_MONOTONIC on Linux, the clock
        // the harness stamps t0 with (ADR 0117).
        let now_ns = i128::from(gtk4::glib::monotonic_time()) * 1000;
        let t0 = std::env::var(crabitty_core::trace::t0_env_var())
            .ok()
            .and_then(|v| v.trim().parse::<i128>().ok());
        Self {
            run: Some(run),
            t0_to_run_ms: t0.map(|t0| (now_ns - t0) as f64 / 1e6),
            ..Self::default()
        }
    }

    /// `stage <name> <ms>` lines, relative to the harness's t0 when known,
    /// else to `run`.
    pub(crate) fn summary(&self) -> String {
        let mut out = String::new();
        let Some(t0) = self.run else {
            return out;
        };
        let base = self.t0_to_run_ms.unwrap_or(0.0);
        if self.t0_to_run_ms.is_some() {
            let _ = writeln!(out, "stage run {base:.2}");
        }
        let ms = |t: Instant| base + t.saturating_duration_since(t0).as_secs_f64() * 1e3;
        let mut line = |name: &str, t: Option<Instant>, extra: &str| {
            if let Some(t) = t {
                let _ = writeln!(out, "stage {name} {:.2}{extra}", ms(t));
            }
        };
        line("pty_spawned", self.pty_spawned, "");
        line("toolkit_init", self.toolkit_init, "");
        line("fonts_ready", self.fonts_ready, "");
        line("window_built", self.window_built, "");
        line("window_presented", self.window_presented, "");
        line("gl_context", self.gl_context, "");
        line("window_realized", self.window_realized, "");
        line("first_frame_submitted", self.first_frame_submitted, "");
        for (name, p) in [
            ("first_frame_presented", self.first_frame_presented),
            ("first_content_presented", self.first_content_presented),
        ] {
            if let Some((t, src)) = p {
                line(
                    name,
                    Some(t),
                    match src {
                        PresentSource::Feedback => " feedback",
                        PresentSource::Swap => " swap",
                        PresentSource::Timer => " timer",
                    },
                );
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn summary_is_relative_to_run() {
        let t0 = Instant::now();
        let s = Stages {
            run: Some(t0),
            t0_to_run_ms: None,
            toolkit_init: Some(t0 + Duration::from_millis(7)),
            first_frame_presented: Some((t0 + Duration::from_millis(40), PresentSource::Swap)),
            ..Stages::default()
        };
        assert_eq!(
            s.summary(),
            "stage toolkit_init 7.00\nstage first_frame_presented 40.00 swap\n"
        );
        assert_eq!(Stages::default().summary(), "");
    }

    #[test]
    fn a_watch_ended_by_its_timer_says_so_in_the_summary() {
        let t0 = Instant::now();
        let s = Stages {
            run: Some(t0),
            first_frame_presented: Some((t0 + Duration::from_secs(1), PresentSource::Timer)),
            ..Stages::default()
        };
        assert_eq!(s.summary(), "stage first_frame_presented 1000.00 timer\n");
        assert_eq!(PresentSource::Timer.trace_name(true), "timer");
        assert_eq!(PresentSource::Timer.trace_name(false), "timer");
        assert_eq!(PresentSource::Swap.trace_name(true), "swap");
        assert_eq!(PresentSource::Feedback.trace_name(true), "wp_presentation");
        assert_eq!(
            PresentSource::Feedback.trace_name(false),
            "x11_frame_timings"
        );
    }

    #[test]
    fn complete_timings_end_the_watch_at_once_and_only_once() {
        let w = PresentWatch::default();
        assert_eq!(
            w.tick(Duration::from_millis(16), true),
            Some(Ending::Complete)
        );
        assert!(w.ended());
        assert_eq!(w.tick(Duration::from_millis(32), true), None);
        assert_eq!(w.timer(), None);
    }

    #[test]
    fn a_tick_after_the_give_up_ends_the_watch() {
        let w = PresentWatch::default();
        assert_eq!(w.tick(Duration::from_millis(16), false), None);
        assert_eq!(w.tick(PRESENT_GIVE_UP, false), None);
        assert!(!w.ended());
        assert_eq!(
            w.tick(PRESENT_GIVE_UP + Duration::from_millis(1), false),
            Some(Ending::GaveUp)
        );
        assert_eq!(w.timer(), None);
    }

    #[test]
    fn without_a_tick_the_timer_ends_the_watch_once() {
        let w = PresentWatch::default();
        assert_eq!(w.timer(), Some(Ending::Timer));
        assert_eq!(w.timer(), None);
        // A tick that comes late changes nothing.
        assert_eq!(w.tick(Duration::from_secs(3), true), None);
    }

    #[test]
    fn the_timer_comes_after_any_tick_that_could_report_a_presentation() {
        // On a desktop that draws, ticks come every frame; a tick after
        // the give-up ends the watch, so the timer must be later than it.
        assert!(PRESENT_TIMER >= PRESENT_GIVE_UP * 2);
        // The guard on a mapped window comes after the timer.
        assert!(MAPPED_GUARD > PRESENT_TIMER);
    }
}
