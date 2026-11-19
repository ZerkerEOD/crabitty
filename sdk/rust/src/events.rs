//! Terminal events (WIT interface `events`, spec 6.5). Subscribe in
//! `activate`; batches arrive through [`crate::Plugin::on_events`]. A
//! plugin that does not keep up loses events and gets [`Event::Lost`].
//!
//! | Kind | Capability |
//! |---|---|
//! | `PANES`, `PANE_STATE`, `BELL` | `terminal.info` |
//! | `COMMANDS` | `terminal.commands` (high risk) |
//! | `OUTPUT` | `scrollback.read` (high risk) |
//! | `RECORDING` | `terminal.record` (high risk) |
//! | `SETTINGS`, `APPEARANCE` | none |

use crate::error::{Result, r};
use crate::generated::crabitty::plugin::events as wit;
use crate::types::PaneId;

pub use wit::{Command, Event, Kinds, LostEvents, OutputLines, RecordedOutput};

/// Replaces this plugin's subscription with `kinds` for every pane. A
/// kind without its capability fails the whole call with `denied`.
pub fn subscribe(kinds: Kinds) -> Result<()> {
    r(wit::subscribe(kinds, None))
}

/// Replaces this plugin's subscription; the pane-scoped kinds only for
/// `panes`.
pub fn subscribe_panes(kinds: Kinds, panes: &[PaneId]) -> Result<()> {
    r(wit::subscribe(kinds, Some(panes)))
}

/// Stops every subscription.
pub fn unsubscribe() -> Result<()> {
    r(wit::subscribe(Kinds::empty(), None))
}

impl Command {
    /// Whether the command failed (a non-zero exit status was reported).
    pub fn failed(&self) -> bool {
        matches!(self.exit_code, Some(c) if c != 0)
    }
}
