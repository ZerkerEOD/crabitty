//! Startup stage times the shell observes (renderer spec section 12).
//!
//! The marks also go to `hermitty_core::trace` (the versioned trace of ADR
//! 0117, written with `--startup-trace`); these copies exist only so the
//! smoke-test driver can report the split. Nothing is printed in normal
//! runs.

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
        let t0 = std::env::var(hermitty_core::trace::t0_env_var())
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
}
