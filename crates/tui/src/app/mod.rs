//! The in-terminal client application (spec 9.3 to 9.6; WP-TUIC): prefix
//! keys and their dispatch, the status line's content, the tray band,
//! copy mode and search, mouse handling, detach, askpass prompts before
//! and during the alternate screen, and restoring the outer terminal on
//! every exit path. (The nesting check of spec 8.3 is the control
//! commands' `ctl::run::attach_nesting` in the session executable.)
//!
//! - [`link`]: the client's view of a session link ([`ClientLink`]); the
//!   session executable adapts an attached session to it.
//! - [`state`]: the state machine ([`App`]): updates in, frames out.
//! - [`run`]: the event loop on the process's terminal.
//! - [`term`]: raw mode, size and the restore guarantees.
//! - [`console`]: a Windows console's key records as the bytes a terminal
//!   sends.
//! - [`actions`], [`status`], [`tray`], [`copy`], [`prompt`]: the parts.
//! - [`history`]: the History screen (`prefix h`): the audit log's history
//!   search, drawn over the panes.
//! - [`bar`]: the status line's figures, times and commands.
//! - [`programs`]: the list of programs that control the session.
//! - [`reload`]: which settings follow the config file while attached.

pub mod actions;
pub mod bar;
pub mod console;
pub mod copy;
pub mod history;
pub mod link;

pub mod programs;
pub mod prompt;
pub mod reload;
pub mod run;
pub mod state;
pub mod status;
pub mod term;
pub mod tray;

#[cfg(test)]
mod exit_tests;
#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod tests;

pub use link::{AppPane, ClientLink, Cmd, Update};
pub use run::{RunOptions, run};
pub use state::{App, AppConfig, Reloaded};

/// The default prefix key (spec 9.4).
pub const DEFAULT_PREFIX: &str = "ctrl+b";

/// Why the client stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    /// The user detached (exit status 0).
    Detached,
    /// The session ended; the last pane's exit code (spec 8.4).
    SessionEnded(Option<i32>),
    /// The link closed for another reason (kicked, the daemon stopped, the
    /// transport gave up); the text says why.
    Closed(String),
    /// A failure, with a message for standard error.
    Failed(String),
    /// The user picked another session in the session picker (spec 9.4
    /// `prefix s`): this attachment was detached; the caller attaches to
    /// the named session.
    Switch(String),
    /// Another account's session, and that account ended this one's
    /// access (detached it, or took it off its list). Exit status 0, as
    /// for any detach by another; the text says who.
    Removed(String),
    /// The session went on elsewhere or ended because of something asked
    /// for on purpose: it was brought into another session, or every
    /// session was ended from this client. Exit status 0; the text says
    /// where it is now or what ended.
    Away(String),
}

impl Exit {
    /// The process exit status (spec 8.4): 0 on detach, the last pane's
    /// code when the session ended, 1 otherwise.
    #[must_use]
    pub fn code(&self) -> u8 {
        match self {
            Self::Detached | Self::Switch(_) | Self::Removed(_) | Self::Away(_) => 0,
            Self::SessionEnded(c) => c.map_or(0, |c| (c & 0xff) as u8),
            Self::Closed(_) | Self::Failed(_) => 1,
        }
    }

    /// A line for standard error, if any.
    #[must_use]
    pub fn message(&self) -> Option<String> {
        match self {
            Self::Detached | Self::SessionEnded(_) | Self::Switch(_) => None,
            Self::Closed(m) => Some(format!("the session link closed: {m}")),
            Self::Failed(m) | Self::Removed(m) | Self::Away(m) => Some(m.clone()),
        }
    }
}
