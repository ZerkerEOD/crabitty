//! Startup stage times the shell observes (renderer spec section 12).
//!
//! The marks also go to `hermitty_core::trace` (the versioned trace of ADR
//! 0117); these copies exist so the smoke tests can report the split
//! without depending on the trace writer.

use std::fmt::Write as _;
use std::time::Instant;

/// Where `first_frame_presented` came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresentSource {
    /// `GdkFrameTimings::presentation_time` (Wayland `wp_presentation`, X11
    /// Present).
    Feedback,
    /// No feedback: the first frame-clock tick after the frame.
    Swap,
}

/// Instants of the startup stages, all on the monotonic clock.
#[derive(Clone, Debug, Default)]
pub(crate) struct Stages {
    /// `run` entered.
    pub run: Option<Instant>,
    /// Pane spawn attempted (in parallel with toolkit init).
    pub pty_spawned: Option<Instant>,
    /// `gtk::init` returned.
    pub toolkit_init: Option<Instant>,
    /// GL context and backend ready.
    pub window_realized: Option<Instant>,
    /// First `render` finished drawing.
    pub first_frame_submitted: Option<Instant>,
    /// First frame on screen.
    pub first_frame_presented: Option<(Instant, PresentSource)>,
}

impl Stages {
    /// `name=ms` pairs relative to `run`, one per line.
    pub(crate) fn summary(&self) -> String {
        let mut out = String::new();
        let Some(t0) = self.run else {
            return out;
        };
        let ms = |t: Instant| t.saturating_duration_since(t0).as_secs_f64() * 1e3;
        let mut line = |name: &str, t: Option<Instant>, extra: &str| {
            if let Some(t) = t {
                let _ = writeln!(out, "stage {name} {:.2}{extra}", ms(t));
            }
        };
        line("pty_spawned", self.pty_spawned, "");
        line("toolkit_init", self.toolkit_init, "");
        line("window_realized", self.window_realized, "");
        line("first_frame_submitted", self.first_frame_submitted, "");
        if let Some((t, src)) = self.first_frame_presented {
            line(
                "first_frame_presented",
                Some(t),
                match src {
                    PresentSource::Feedback => " feedback",
                    PresentSource::Swap => " swap",
                },
            );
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
}
