//! Starting the session daemon when the person logs in, on every system:
//! a user unit enabled in the user manager (Linux), an agent in
//! `~/Library/LaunchAgents` (macOS), a value under the account's `Run`
//! key (Windows). The command `sessiond --at-login on|off|status` and the
//! setting `[sessiond] start_at_login` both come here.
//!
//! Not built yet: every call says so.

/// What the system does at login now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// The daemon is started at login.
    pub on: bool,
    /// A sentence when the system's state differs from what was asked
    /// (for example, turned off in the system's own settings).
    pub note: Option<String>,
}

const NOT_BUILT: &str = "starting at login is not built yet";

/// Starts the daemon at login from now on (`true`), or no longer
/// (`false`).
pub fn set(on: bool) -> Result<(), String> {
    // r6: G fills this
    let _ = on;
    Err(NOT_BUILT.into())
}

/// Whether the daemon is started at login.
pub fn status() -> Result<Status, String> {
    // r6: G fills this
    Err(NOT_BUILT.into())
}
