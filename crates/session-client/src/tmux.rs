//! The GUI's tmux sessions over SSH pipes (spec 11.1 placement 1;
//! WP-TMUXI, wave 3): a `SessionLink` over `ssh -T … -- tmux -C attach`
//! with the `tmux-cc` crate.
//!
//! WP-0 skeleton: refused.

use hermitty_session_transport::SshTarget;

/// Attaches a tmux session over SSH as a session link.
///
/// WP-0 skeleton: refused (WP-TMUXI).
pub fn attach_tmux(
    target: &SshTarget,
    session: Option<&str>,
) -> Result<Box<dyn hermitty_core::session::SessionLink>, String> {
    let _ = (target, session);
    Err("tmux sessions are not implemented yet".into())
}
