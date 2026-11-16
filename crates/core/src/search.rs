//! Search over scrollback and screen (`docs/specs/daily-driver.md`
//! section 5; ADR 0126).
//!
//! A search runs on its own thread per pane. It reads rows in batches under
//! the pane's terminal lock (at most [`BATCH_ROWS`] rows per lock, so the
//! IO thread and the UI never wait more than about a millisecond), copies
//! their text with `RowRef::text_mapped` (the vt-core addition), joins
//! soft-wrapped rows into logical lines, matches outside the lock and
//! streams [`Match`]es back to the UI thread through the waker. Matches are
//! addressed by `RowId` and column, so new output and scrolling do not move
//! them; rows that leave the scrollback drop their matches, and a reflow
//! (new geometry epoch) restarts the search.
//!
//! **Skeleton status.** Types fixed; [`Query::compile`] accepts plain
//! queries only and [`Searcher::start`] returns
//! [`SearchError::NotImplemented`] until work package WP-F.

use hermitty_config::model::SearchCase;
use hermitty_vt_core::grid::RowId;

/// Rows read per lock acquisition.
pub const BATCH_ROWS: usize = 1024;

/// Longest logical line matched across soft wraps, in rows; longer lines
/// are matched in overlapping windows of this many rows.
pub const MAX_LOGICAL_ROWS: usize = 64;

/// Longest query, in bytes.
pub const MAX_QUERY_BYTES: usize = 1024;

/// Compiled-program size limit for regular expressions (the `regex`
/// crate's `size_limit` and `dfa_size_limit`).
pub const REGEX_SIZE_LIMIT: usize = 1 << 20;

/// What the user typed and how to match it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    /// The text.
    pub text: String,
    /// Case rule (`search.case`).
    pub case: SearchCase,
    /// Regular expression (`search.regex`, or the toggle in the bar).
    pub regex: bool,
}

/// A point in a pane's history: a row that keeps its id while it scrolls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TextPoint {
    /// Row.
    pub row: RowId,
    /// Column.
    pub col: u16,
}

/// One match, `start` inclusive to `end` exclusive (may span rows of one
/// logical line).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Match {
    /// First cell.
    pub start: TextPoint,
    /// One past the last cell.
    pub end: TextPoint,
}

/// Progress of a running search.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchStatus {
    /// Matches found so far.
    pub found: u32,
    /// The count stopped at `search.max_matches`.
    pub capped: bool,
    /// Every row has been scanned once.
    pub complete: bool,
}

/// Why a query cannot run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchError {
    /// Empty or longer than [`MAX_QUERY_BYTES`].
    BadQuery,
    /// The regular expression does not compile (message for the bar).
    Regex(String),
    /// Skeleton: not implemented yet.
    NotImplemented,
}

impl std::fmt::Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadQuery => f.write_str("empty or too long"),
            Self::Regex(m) => write!(f, "invalid regular expression: {m}"),
            Self::NotImplemented => f.write_str("not implemented yet"),
        }
    }
}

impl std::error::Error for SearchError {}

impl Query {
    /// Whether matching ignores case: `Smart` ignores it unless the text has
    /// an upper-case letter.
    pub fn ignores_case(&self) -> bool {
        match self.case {
            SearchCase::Sensitive => false,
            SearchCase::Insensitive => true,
            SearchCase::Smart => !self.text.chars().any(char::is_uppercase),
        }
    }

    /// Checks the query (length; with `regex`, that it compiles within
    /// [`REGEX_SIZE_LIMIT`]).
    ///
    /// Skeleton: length check only; regular expressions are
    /// [`SearchError::NotImplemented`].
    pub fn compile(&self) -> Result<(), SearchError> {
        if self.text.is_empty() || self.text.len() > MAX_QUERY_BYTES {
            return Err(SearchError::BadQuery);
        }
        if self.regex {
            return Err(SearchError::NotImplemented);
        }
        Ok(())
    }
}

/// A running search of one pane.
#[derive(Debug, Default)]
pub struct Searcher {
    matches: Vec<Match>,
    status: SearchStatus,
    current: Option<usize>,
}

impl Searcher {
    /// Starts searching the pane's terminal for `query`, newest rows first.
    ///
    /// Skeleton: [`SearchError::NotImplemented`].
    pub fn start(
        terminal: std::sync::Arc<std::sync::Mutex<hermitty_vt_core::Terminal>>,
        query: Query,
        max_matches: u32,
        waker: std::sync::Arc<dyn crate::Waker>,
    ) -> Result<Self, SearchError> {
        let _ = (terminal, query.compile()?, max_matches, waker);
        Err(SearchError::NotImplemented)
    }

    /// Takes results the thread produced since the last call (UI thread, on
    /// wake). Returns whether anything changed.
    pub fn poll(&mut self) -> bool {
        false
    }

    /// Progress.
    pub fn status(&self) -> SearchStatus {
        self.status
    }

    /// Matches found so far, oldest first.
    pub fn matches(&self) -> &[Match] {
        &self.matches
    }

    /// The current match.
    pub fn current(&self) -> Option<Match> {
        self.current.and_then(|i| self.matches.get(i).copied())
    }

    /// Moves to the next (`forward`, towards newer output) or previous
    /// match, wrapping when `wrap`; returns the new current match, which the
    /// window scrolls into view and selects.
    ///
    /// Skeleton: `None`.
    pub fn step(&mut self, forward: bool, wrap: bool) -> Option<Match> {
        let _ = (forward, wrap);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(text: &str, case: SearchCase) -> Query {
        Query {
            text: text.into(),
            case,
            regex: false,
        }
    }

    #[test]
    fn smart_case() {
        assert!(q("error", SearchCase::Smart).ignores_case());
        assert!(!q("Error", SearchCase::Smart).ignores_case());
        assert!(q("Error", SearchCase::Insensitive).ignores_case());
        assert!(!q("error", SearchCase::Sensitive).ignores_case());
        assert_eq!(
            q("", SearchCase::Smart).compile(),
            Err(SearchError::BadQuery)
        );
    }
}
