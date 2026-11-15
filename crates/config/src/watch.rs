//! Hot reload: watch, debounce, parse, validate, diff, dispatch (spec 5.4).

use std::fmt;
use std::time::Duration;

use crate::{Change, Config, Diagnostic, Sources};

/// Quiet period after the last file event before reloading. Our choice:
/// editors write a file in several steps (truncate, write, rename) within
/// a few milliseconds; 100 ms covers that without a noticeable delay.
pub const DEBOUNCE: Duration = Duration::from_millis(100);

/// The outcome of one reload.
#[derive(Clone, Debug, PartialEq)]
pub enum ReloadEvent {
    /// The new snapshot is in force.
    Applied {
        /// The new configuration.
        config: Box<Config>,
        /// What changed; never empty (no event is sent for no change).
        changes: Vec<Change>,
        /// Warnings to show.
        warnings: Vec<Diagnostic>,
    },
    /// The files are invalid; the previous snapshot stays in force.
    Rejected {
        /// The errors (and warnings) to show.
        diagnostics: Vec<Diagnostic>,
    },
}

/// Watcher failures.
#[derive(Debug)]
#[non_exhaustive]
pub enum WatchError {
    /// Not implemented yet (Phase 2 skeleton).
    Unimplemented,
    /// The platform watcher could not start.
    Backend(String),
}

impl fmt::Display for WatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unimplemented => f.write_str("config watching is not implemented yet"),
            Self::Backend(msg) => write!(f, "cannot watch the config directory: {msg}"),
        }
    }
}

impl std::error::Error for WatchError {}

/// A running watcher on its own thread. Dropping it stops the thread.
#[derive(Debug)]
pub struct Watcher {
    _private: (),
}

impl Watcher {
    /// Watches `sources` starting from `current` (the snapshot in force).
    /// After each debounced burst of events it reloads and calls `on_event`
    /// from the watcher thread; the callback forwards the event to the UI
    /// thread (a channel plus the shell's waker).
    pub fn spawn(
        sources: Sources,
        current: Config,
        on_event: Box<dyn FnMut(ReloadEvent) + Send>,
    ) -> Result<Self, WatchError> {
        let _ = (sources, current, on_event);
        Err(WatchError::Unimplemented)
    }
}
