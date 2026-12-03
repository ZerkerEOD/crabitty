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
// A service that runs as root.
pub mod root;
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

// Phase 6 (supporter-services spec 27.3); they meet only through the
// ports of `msg` and the actor's dispatch (`actor::phase6`).
// WP-DEVICES (wave 2).
pub mod devices;
// WP-LISTEN (wave 2).
pub mod listen;
// WP-BROKERD (wave 3).
pub mod broker;
// WP-DIAL (wave 3).
pub mod dial;
// WP-SERVICES (wave 3).
pub mod push;
pub mod services;
// WP-SYNCD (wave 3).
pub mod managed;
pub mod sync;
// Command records (session control, C1).
pub mod commands;
pub mod control;
// Sharing sessions with other accounts of the same machine.
pub mod sharing;

#[cfg(all(test, unix))]
mod socket_tests;

#[cfg(all(test, unix))]
mod services_tests;

#[cfg(all(test, unix))]
mod roles_tests;

#[cfg(all(test, target_os = "linux"))]
mod sharing_tests;

pub use msg::{DaemonError, DaemonOptions};

/// The features of the commands of programs that drive sessions (the names
/// `features` prints) whose handling this build of the service does not
/// have yet: their requests are answered `Error{Unsupported}`
/// (`actor::NOT_BUILT_YET`). The command line's feature table may not list
/// a name that is still here; a test of the session executable checks it.
/// A handler that is built takes its names out.
pub const STUBBED: &[&str] = &[
    // `actor/manage.rs`.
    "kill.pane",
    "kill.grace",
    "new.json",
    "new.size",
    "new.on_exit",
    "new_tab",
    "split",
    "forget",
    // `actor/facts.rs`.
    "ls.pane_facts",
    // `actor/capture2.rs`.
    "capture.styled",
    "capture.history",
    "send.keys",
    // `actor/screen_watch.rs`.
    "stream",
];

/// Runs the daemon until it exits (idle, `kill-server`, a signal):
/// [`upgrade::run_daemon`] (a daemon able to hand over on Linux,
/// [`actor::run_daemon`] elsewhere).
pub fn run(o: DaemonOptions) -> Result<(), DaemonError> {
    upgrade::run_daemon(o)
}
