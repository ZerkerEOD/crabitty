//! The session daemon (`docs/specs/remote-sessions.md` 3.3, 4, 5, 12 to
//! 16).
//!
//! One daemon per user per host, never root. Threads (spec 3.3): one
//! session actor owning every session model, client registry and timer
//! ([`msg::ActorMsg`] is its queue); per pane the core's pane threads; per
//! connection a reader and a scheduler; one bus thread with delivery
//! workers; the headless plugin host's threads; one relay-agent thread and
//! one watcher thread per watched relay. Input never passes through the
//! actor.
//!
//! Ownership (spec 26.1, 26.3): this file and [`msg`] are the integration
//! owner's (new actor messages and seams are requested from them). The
//! modules below belong to the packages named on each; they meet only
//! through [`msg`].
//!
//! WP-0 skeleton: every module is a stub; [`run`] refuses to start.

#![forbid(unsafe_code)]

pub mod msg;

#[doc(hidden)]
pub mod fuzz;

// WP-DAEMON (wave 2).
pub mod actor;
pub mod clients;
pub mod hardening;
pub mod intents;
pub mod limits;
pub mod panes;
pub mod sessions;
pub mod sizing;
pub mod testing;
// WP-STREAM (wave 2).
pub mod conn;
pub mod credits;
pub mod stream;
// WP-PERSIST (wave 2).
pub mod access_log;
pub mod persist;
// WP-PHOST (wave 2).
pub mod plugins;
// WP-EVENTS (wave 2).
pub mod events;
// WP-RELAYD (wave 3).
pub mod relay;
// WP-TMUXI (wave 3).
pub mod tmux;
// WP-UPGRADE (wave 4).
pub mod upgrade;

pub use msg::{DaemonError, DaemonOptions};

/// Runs the daemon until it exits (idle, `kill-server`, a signal).
///
/// WP-0 skeleton: refuses with [`DaemonError::Unsupported`] (WP-DAEMON).
pub fn run(o: DaemonOptions) -> Result<(), DaemonError> {
    let _ = o;
    Err(DaemonError::Unsupported("the session daemon (WP-DAEMON)"))
}
