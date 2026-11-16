//! An in-process daemon for tests (spec 23.3): a private socket in a
//! temporary directory (`<P>_SESSIOND_SOCKET`), private config, state and
//! secrets directories, the `test` channel enabled, fixture programs in
//! panes. Never the user's runtime directory, bus or keyring.
//!
//! Owner: WP-DAEMON (spec 26.3). WP-0 skeleton: refuses to start.

use std::path::PathBuf;

use crate::DaemonError;

/// A running test daemon; dropping it stops the daemon and removes its
/// directories.
#[derive(Debug)]
pub struct TestDaemon {
    /// The daemon's socket.
    pub socket: PathBuf,
    /// The temporary root (config, state, secrets, runtime).
    pub root: PathBuf,
}

impl TestDaemon {
    /// Starts a daemon in a fresh temporary directory.
    ///
    /// WP-0 skeleton: refused (WP-DAEMON).
    pub fn start() -> Result<Self, DaemonError> {
        Err(DaemonError::Unsupported("the test daemon (WP-DAEMON)"))
    }
}
