//! The in-terminal client application (spec 9.3 to 9.6; WP-TUIC): prefix
//! keys and their defaults, the status line's content, the tray band,
//! copy mode and search, mouse handling, detach, askpass prompts before
//! and during the alternate screen, and restoring the outer terminal on
//! every exit path.
//!
//! WP-0 skeleton: refuses to run.

/// The default prefix key (spec 9.4).
pub const DEFAULT_PREFIX: &str = "ctrl+b";

/// Why the client stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    /// The user detached (exit status 0).
    Detached,
    /// The session ended; the last pane's exit code (spec 8.4).
    SessionEnded(Option<i32>),
    /// A failure, with a message for standard error.
    Failed(String),
}

/// Runs the client on the process's terminal.
///
/// WP-0 skeleton: fails at once (WP-TUIC).
#[must_use]
pub fn run() -> Exit {
    Exit::Failed("the in-terminal client is not implemented yet".into())
}
