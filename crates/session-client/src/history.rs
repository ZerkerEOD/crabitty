//! History paging for mirrors (spec 6.6; WP-MIRROR): which rows to ask
//! for as the user scrolls, stale epochs after a reflow, and the request
//! rate.
//!
//! WP-0 skeleton: never asks.

/// Rows per request (at most 2000, spec 6.6).
pub const PAGE_ROWS: u32 = 2000;

/// Rows from the oldest held row at which the next page is fetched.
pub const PREFETCH_ROWS: u64 = 200;

/// Paging state of one mirror.
#[derive(Clone, Debug, Default)]
pub struct HistoryPager {
    _skeleton: (),
}

impl HistoryPager {
    /// The next request `(epoch, before_row, max_rows)` when the view
    /// reaches `view_top_row`, if one is due.
    ///
    /// WP-0 skeleton: none.
    #[must_use]
    pub fn want(&mut self, view_top_row: u64) -> Option<(u64, u64, u32)> {
        let _ = view_top_row;
        None
    }
}
