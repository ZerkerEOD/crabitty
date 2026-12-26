//! What the daemon plugin's `cmdline.rs` asks of its registry, for the
//! clients that compile that file (this window and the phone's core): the
//! registry itself belongs to the service. `tests/sources.rs` holds this
//! copy to the original.

/// The session id of a running program's row while its transcript is not
/// known: `pane-<pane>` in a pane, `pid-<pid>` outside.
pub fn is_placeholder(session_id: &str) -> bool {
    session_id.starts_with("pane-") || session_id.starts_with("pid-")
}
