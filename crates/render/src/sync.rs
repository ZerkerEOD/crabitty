//! Synchronized output (mode 2026) gating.
//!
//! The terminal-wg synchronized-output specification says that while the
//! mode is set "following render calls will keep rendering the last
//! rendered state", and leaves the timeout to the implementer ("there is no
//! real consensus if and if so how long a timeout should be"). vt-core has
//! no clock, so the renderer owns the timeout (vt-core spec section 4).

use std::time::{Duration, Instant};

/// How long a synchronized update may hold the previous frame. Our choice:
/// long enough for a full-screen TUI redraw over a slow SSH link, short
/// enough that a program that never resets the mode does not look frozen.
pub const SYNC_TIMEOUT: Duration = Duration::from_millis(150);

/// What the renderer does this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncDecision {
    /// Capture the terminal state and draw it.
    Capture,
    /// Keep presenting the previous frame; capture again at the latest at
    /// `until` (the caller schedules a wake-up for it).
    Hold {
        /// When the timeout expires.
        until: Instant,
    },
}

/// Tracks one synchronized update window.
#[derive(Clone, Copy, Debug, Default)]
pub struct SyncGate {
    since: Option<Instant>,
}

impl SyncGate {
    /// Decides for the current frame. `active` is
    /// `Terminal::synchronized_output()` read under the same lock as the
    /// capture. After the timeout the gate captures every frame until the
    /// mode is reset; the next set opens a new window (our choice).
    pub fn decide(&mut self, active: bool, now: Instant) -> SyncDecision {
        if !active {
            self.since = None;
            return SyncDecision::Capture;
        }
        let since = *self.since.get_or_insert(now);
        let until = since + SYNC_TIMEOUT;
        if now >= until {
            SyncDecision::Capture
        } else {
            SyncDecision::Hold { until }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_then_times_out_then_resets() {
        let t0 = Instant::now();
        let mut g = SyncGate::default();
        assert_eq!(g.decide(false, t0), SyncDecision::Capture);
        let until = t0 + SYNC_TIMEOUT;
        assert_eq!(g.decide(true, t0), SyncDecision::Hold { until });
        assert_eq!(
            g.decide(true, t0 + Duration::from_millis(10)),
            SyncDecision::Hold { until }
        );
        assert_eq!(g.decide(true, until), SyncDecision::Capture);
        assert_eq!(g.decide(false, until), SyncDecision::Capture);
        let t1 = until + Duration::from_millis(1);
        assert_eq!(
            g.decide(true, t1),
            SyncDecision::Hold {
                until: t1 + SYNC_TIMEOUT
            }
        );
    }
}
