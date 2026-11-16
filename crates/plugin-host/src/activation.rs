//! Activation, deactivation and failure handling (spec 4.2, 4.7).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Failures within [`CRASH_WINDOW`] that disable a plugin for the session.
pub const MAX_CRASHES: usize = 3;
/// See [`MAX_CRASHES`].
pub const CRASH_WINDOW: Duration = Duration::from_secs(300);
/// An active plugin with no call for this long is unloaded (its stubs
/// stay; the next activation event loads it again). Plugins with
/// subscriptions, timers or open panels are never unloaded.
pub const IDLE_UNLOAD: Duration = Duration::from_secs(600);

/// Why a plugin instance ended badly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// A WebAssembly trap (bug in the plugin), with wasmtime's message.
    Trap(String),
    /// A call ran past its deadline (epoch interruption).
    Timeout {
        /// The export.
        export: String,
    },
    /// The memory or table limit was hit.
    Limit(String),
    /// `activate` returned an error.
    ActivateFailed(String),
    /// A service process exited or broke the protocol.
    Service(String),
}

impl Failure {
    /// The banner text (plain text; the plugin's name is prefixed by the
    /// core).
    pub fn message(&self) -> String {
        match self {
            Self::Trap(m) => format!("stopped after an internal error ({m})"),
            Self::Timeout { export } => format!("stopped: {export} took too long"),
            Self::Limit(m) => format!("stopped: {m}"),
            Self::ActivateFailed(m) => format!("could not start: {m}"),
            Self::Service(m) => format!("helper process stopped: {m}"),
        }
    }
}

/// The lifecycle of one plugin in this session.
#[derive(Clone, Debug, Default)]
pub struct Lifecycle {
    failures: VecDeque<Instant>,
    /// Disabled for the rest of the session after repeated failures (the
    /// banner offers "Enable again").
    pub suspended: bool,
    /// Last call finished.
    pub last_used: Option<Instant>,
}

impl Lifecycle {
    /// Records a failure at `now`; returns `true` when the plugin is now
    /// suspended. A failed instance is always dropped; whether the next
    /// activation event may load it again is this answer.
    pub fn record_failure(&mut self, now: Instant) -> bool {
        self.failures.push_back(now);
        while self
            .failures
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > CRASH_WINDOW)
        {
            self.failures.pop_front();
        }
        if self.failures.len() >= MAX_CRASHES {
            self.suspended = true;
        }
        self.suspended
    }

    /// The user chose "Enable again".
    pub fn resume(&mut self) {
        self.failures.clear();
        self.suspended = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_strikes_in_five_minutes() {
        let t = Instant::now();
        let mut l = Lifecycle::default();
        assert!(!l.record_failure(t));
        assert!(!l.record_failure(t + Duration::from_secs(10)));
        // The first two fell out of the window: only one failure counts.
        assert!(!l.record_failure(t + Duration::from_secs(400)));
        assert!(!l.record_failure(t + Duration::from_secs(410)));
        assert!(l.record_failure(t + Duration::from_secs(420)));
        l.resume();
        assert!(!l.suspended);
    }
}
