//! Finding and running the product's own command line from the screen:
//! the session program for `new-tab`, `split`, `agents runs` and
//! `history search`, the launcher for a new window.
//! r10: scan fills this.

use std::path::PathBuf;

/// The product's programs, found from this program's own path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Product {
    /// The session program (run with `ctl` first); `None` when not found.
    pub session: Option<PathBuf>,
    /// The program that opens a window (on Windows the console one).
    pub launcher: Option<PathBuf>,
}

impl Product {
    /// Looks beside this program, then in `PATH`.
    pub fn find() -> Self {
        todo!("r10: scan fills this")
    }
}

/// The session and pane this program runs in, from the pane's variables;
/// `None` in a plain window or another terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InSession {
    /// The pane's id, for `split -t`.
    pub pane: String,
}

impl InSession {
    /// Reads the variables.
    pub fn from_env() -> Option<Self> {
        todo!("r10: scan fills this")
    }
}
