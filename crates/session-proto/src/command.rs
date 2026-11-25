//! Command records (feature `COMMANDS`): what a pane's shell reported about
//! the commands it ran, as the daemon keeps it and answers it in
//! `CommandsReply`.
//!
//! Everything in a record is a claim of whatever wrote to the pane. A
//! program whose output holds the same marks produces the same records as
//! the shell. A receiver shows a record; it never decides a right from one,
//! never runs its text and never opens its folder because a record named
//! it.
//!
//! Bodies are postcard with frozen structs, as in [`crate::msg`]: the order
//! of the fields and of the variants here is the wire order.

use serde::{Deserialize, Serialize};

use crate::ids::Instance;

/// Most records one pane keeps, and most a `CommandsReply` carries.
pub const RECORDS_MAX: usize = 128;
/// Most bytes of one record's `command`, and of its `cwd`.
pub const COMMAND_TEXT_MAX: usize = 4096;
/// Most bytes of `command` and `cwd` together over the records of one
/// pane, and so of one `CommandsReply`.
pub const COMMAND_TEXT_TOTAL_MAX: usize = 64 << 10;
/// Most bytes of `CallError.message`.
pub const CALL_MESSAGE_MAX: usize = 256;

/// One command of a pane, from the mark that started its output to the
/// mark, or the event, that ended it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CommandRec {
    /// The record's id, from the daemon's one id counter: a larger id is a
    /// later record, and an id is never used twice.
    pub id: u64,
    /// The pane instance the command ran in.
    pub instance: Instance,
    /// Running, or how it ended.
    pub state: CommandState,
    /// The command line as the screen showed it, sanitised, at most
    /// [`COMMAND_TEXT_MAX`] bytes. `None` when the shell reported no
    /// command line start.
    pub command: Option<String>,
    /// The pane's folder when the command started, at most
    /// [`COMMAND_TEXT_MAX`] bytes. `None` when it is unknown or was
    /// reported for another machine.
    pub cwd: Option<String>,
    /// The exit code the shell reported, if it reported one.
    pub exit_code: Option<i32>,
    /// Wall clock at the start, in milliseconds since the Unix epoch.
    pub started_ms: u64,
    /// Wall clock at the end, for a record that is not running.
    pub ended_ms: Option<u64>,
    /// How long the command ran, in milliseconds, by a clock that does not
    /// jump; for a record that is not running.
    pub duration_ms: Option<u64>,
    /// The alternate screen was entered while the command ran.
    pub alt_screen: bool,
    /// Where the command's rows are now.
    pub rows: CommandRows,
}

/// Whether a command runs, or how its record was closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CommandState {
    /// The shell reported a start and no end yet.
    Running,
    /// The shell reported the end.
    Finished,
    /// A new prompt or a new start arrived with no end reported.
    Superseded,
    /// The pane's program ended while the command ran.
    PaneExited,
}

/// The rows of a command in the pane's scrollback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CommandRows {
    /// The rows are stored: row ids of geometry epoch `epoch`, from `first`
    /// up to and not including `end`.
    Known {
        /// The geometry epoch the row ids belong to.
        epoch: u64,
        /// The first row.
        first: u64,
        /// One past the last row.
        end: u64,
        /// The start left the scrollback: `first` is the oldest row kept.
        clipped: bool,
    },
    /// The rows are not there.
    Lost(RowsLost),
}

/// Why a record has no rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RowsLost {
    /// They left the scrollback at its limits.
    Evicted,
    /// They were erased or overwritten.
    Erased,
    /// The daemon did not follow them.
    Untracked,
}

/// How much a pane's shell reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MarkLevel {
    /// No mark seen.
    #[default]
    None,
    /// Prompt marks only: where a prompt is, not when a command runs.
    Prompt,
    /// Start or end marks seen: commands have records.
    Full,
}

/// Why a call was refused (`CallError.name`). For programs; the text for a
/// person is `CallError.message`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Refusal {
    /// The connection's rights do not cover this call.
    Forbidden,
    /// No such pane in this session, or no such record.
    NotFound,
    /// A field has a value that is not allowed.
    Invalid,
    /// Over a size limit.
    TooLarge,
    /// Too many pending calls or prompts.
    Limit,
    /// Over a rate. Try later.
    Limited,
    /// This daemon does not have this part yet.
    Unsupported,
    /// The pane's program has ended.
    PaneExited,
    /// The pane shows the alternate screen.
    AltScreen,
    /// The pane's shell reports no marks.
    NoIntegration,
    /// The pane is not at a prompt.
    NotAtPrompt,
    /// The prompt's line is not empty.
    LineNotEmpty,
    /// Another call holds the pane.
    Busy,
    /// The shell never reported a start.
    NotStarted,
    /// Rows asked for are gone.
    Gap,
    /// A person refused.
    Denied,
    /// Nobody is there to approve.
    NoApprover,
    /// Nobody answered in time.
    ApprovalTimeout,
    /// The pane is held.
    Held,
    /// The caller cancelled.
    Cancelled,
    /// It failed for another reason.
    Failed,
}

impl Refusal {
    /// Every refusal, in wire order.
    pub const ALL: [Self; 21] = [
        Self::Forbidden,
        Self::NotFound,
        Self::Invalid,
        Self::TooLarge,
        Self::Limit,
        Self::Limited,
        Self::Unsupported,
        Self::PaneExited,
        Self::AltScreen,
        Self::NoIntegration,
        Self::NotAtPrompt,
        Self::LineNotEmpty,
        Self::Busy,
        Self::NotStarted,
        Self::Gap,
        Self::Denied,
        Self::NoApprover,
        Self::ApprovalTimeout,
        Self::Held,
        Self::Cancelled,
        Self::Failed,
    ];

    /// The name programs read (JSON and command output).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::Invalid => "invalid",
            Self::TooLarge => "too_large",
            Self::Limit => "limit",
            Self::Limited => "limited",
            Self::Unsupported => "unsupported",
            Self::PaneExited => "pane_exited",
            Self::AltScreen => "alt_screen",
            Self::NoIntegration => "no_integration",
            Self::NotAtPrompt => "not_at_prompt",
            Self::LineNotEmpty => "line_not_empty",
            Self::Busy => "busy",
            Self::NotStarted => "not_started",
            Self::Gap => "gap",
            Self::Denied => "denied",
            Self::NoApprover => "no_approver",
            Self::ApprovalTimeout => "approval_timeout",
            Self::Held => "held",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_names_are_distinct_snake_case() {
        let mut seen = std::collections::BTreeSet::new();
        for r in Refusal::ALL {
            let n = r.name();
            assert!(n.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
            assert!(seen.insert(n), "{n}");
        }
        assert_eq!(seen.len(), 21);
    }
}
