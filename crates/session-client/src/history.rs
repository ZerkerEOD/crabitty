//! History paging for mirrors (spec 6.6; WP-MIRROR): which rows to ask
//! for as the user scrolls, stale epochs after a reflow, and the request
//! rate (one request in flight per pane; the connection's own 20 per second
//! cap of spec 6.13 is the client's).
//!
//! A mirror holds the newest rows of a pane's scrollback (the snapshot's
//! `snapshot_history_rows`, then whatever was paged in). The pager asks for
//! the [`PAGE_ROWS`] rows older than the oldest one held once the view
//! comes within [`PREFETCH_ROWS`] of it, in the geometry epoch the mirror
//! holds. An answer for another epoch (`stale`) or for rows nobody asked
//! for is refused; after a stale answer the pager waits for the epoch to
//! move on before asking again.

/// Rows per request (at most 2000, spec 6.6).
pub const PAGE_ROWS: u32 = 2000;

/// Rows from the oldest held row at which the next page is fetched.
pub const PREFETCH_ROWS: u64 = 200;

/// A request in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InFlight {
    epoch: u64,
    before_row: u64,
    max_rows: u32,
}

/// What to do with a `HistoryPage` (see [`HistoryPager::answer`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageCheck {
    /// It answers the request in flight: prepend it.
    Accept,
    /// The daemon's epoch moved on (`stale`): dropped; the pager asks again
    /// in the new epoch.
    Stale,
    /// Not the answer to the request in flight: refused (spec 6.13).
    Unsolicited,
}

/// Paging state of one mirror.
#[derive(Clone, Debug, Default)]
pub struct HistoryPager {
    epoch: u64,
    oldest: u64,
    /// Rows the daemon holds older than `oldest` (last known; the daemon's
    /// scrollback caps only lower it). `None`: unknown.
    older: Option<u64>,
    in_flight: Option<InFlight>,
    /// A stale answer arrived for this epoch: do not ask in it again.
    stale_epoch: Option<u64>,
    /// The mirror's own scrollback caps are reached: prepending adds
    /// nothing more.
    full: bool,
}

impl HistoryPager {
    /// A pager for a mirror restored from a snapshot: the geometry epoch
    /// and oldest row id it holds, and the rows the daemon holds that are
    /// older still. Forgets any request in flight.
    #[must_use]
    pub fn new(epoch: u64, oldest: u64, older_on_daemon: u64) -> Self {
        Self {
            epoch,
            oldest,
            older: Some(older_on_daemon),
            ..Self::default()
        }
    }

    /// The mirror's engine now holds rows from `oldest` in `epoch` (after
    /// records: resizes move the epoch, scrolling past the caps moves the
    /// oldest row).
    pub fn held(&mut self, epoch: u64, oldest: u64) {
        if epoch != self.epoch {
            self.stale_epoch = None;
            self.full = false;
        }
        self.epoch = epoch;
        self.oldest = oldest;
    }

    /// Whether the daemon is known to hold no rows older than the mirror's.
    #[must_use]
    pub fn complete(&self) -> bool {
        self.older == Some(0)
    }

    /// Rows the daemon holds older than the mirror's oldest (last known).
    #[must_use]
    pub fn older_on_daemon(&self) -> Option<u64> {
        self.older
    }

    /// Whether a request is in flight.
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// The next request `(epoch, before_row, max_rows)` when the view
    /// reaches `view_top_row`, if one is due: the view is within
    /// [`PREFETCH_ROWS`] of the oldest held row, nothing is in flight, and
    /// older rows may exist.
    #[must_use]
    pub fn want(&mut self, view_top_row: u64) -> Option<(u64, u64, u32)> {
        if self.in_flight.is_some()
            || self.complete()
            || self.full
            || self.stale_epoch == Some(self.epoch)
            || view_top_row >= self.oldest.saturating_add(PREFETCH_ROWS)
        {
            return None;
        }
        let max_rows = self
            .older
            .map_or(PAGE_ROWS, |n| PAGE_ROWS.min(u32::try_from(n).unwrap_or(u32::MAX)));
        let f = InFlight {
            epoch: self.epoch,
            before_row: self.oldest,
            max_rows,
        };
        self.in_flight = Some(f);
        Some((f.epoch, f.before_row, f.max_rows))
    }

    /// A `HistoryPage{epoch, first_row, stale}` with `rows` rows arrived.
    /// Only an answer to the request in flight is taken: a stale one, or
    /// one in its epoch, ending right before the row asked about and no
    /// longer than asked.
    pub fn answer(&mut self, epoch: u64, first_row: u64, rows: usize, stale: bool) -> PageCheck {
        let Some(f) = self.in_flight else {
            return PageCheck::Unsolicited;
        };
        if stale {
            // The page's epoch is the daemon's (the one that moved on), so
            // it is not compared; a forged `stale` only delays paging.
            let _ = epoch;
            self.in_flight = None;
            self.stale_epoch = Some(f.epoch);
            return PageCheck::Stale;
        }
        let end = u64::try_from(rows)
            .ok()
            .and_then(|n| first_row.checked_add(n));
        if epoch != f.epoch || end != Some(f.before_row) || rows > f.max_rows as usize {
            return PageCheck::Unsolicited;
        }
        self.in_flight = None;
        PageCheck::Accept
    }

    /// An accepted page of `rows` rows was prepended: `added` of them were
    /// kept (fewer when the mirror's own caps are reached), and the daemon
    /// holds `older_remaining` rows older still.
    pub fn prepended(&mut self, rows: usize, added: usize, older_remaining: u64) {
        self.older = Some(older_remaining);
        if added < rows {
            self.full = true;
        }
    }

    /// Forgets the request in flight (a refused answer, a reconnect).
    pub fn cancel(&mut self) {
        self.in_flight = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_near_the_oldest_row_one_page_at_a_time() {
        let mut p = HistoryPager::new(3, 5000, 4500);
        assert_eq!(p.want(5200), None, "not near the oldest row yet");
        assert_eq!(p.want(5199), Some((3, 5000, 2000)));
        assert_eq!(p.want(5000), None, "one in flight");
        assert_eq!(p.answer(3, 3000, 2000, false), PageCheck::Accept);
        p.prepended(2000, 2000, 2500);
        p.held(3, 3000);
        assert_eq!(p.want(3000), Some((3, 3000, 2000)));
        assert_eq!(p.answer(3, 1000, 2000, false), PageCheck::Accept);
        p.prepended(2000, 2000, 500);
        p.held(3, 1000);
        assert_eq!(p.want(1000), Some((3, 1000, 500)), "only what is left");
        assert_eq!(p.answer(3, 500, 500, false), PageCheck::Accept);
        p.prepended(500, 500, 0);
        p.held(3, 500);
        assert!(p.complete());
        assert_eq!(p.want(0), None);
    }

    #[test]
    fn refuses_answers_nobody_asked_for() {
        let mut p = HistoryPager::new(1, 100, 1000);
        assert_eq!(p.answer(1, 0, 100, false), PageCheck::Unsolicited);
        assert!(p.want(100).is_some());
        // Wrong epoch, not adjacent, too long.
        assert_eq!(p.answer(2, 0, 100, false), PageCheck::Unsolicited);
        assert_eq!(p.answer(1, 0, 99, false), PageCheck::Unsolicited);
        assert_eq!(p.answer(1, 0, 100, false), PageCheck::Accept);
        assert!(p.want(0).is_some());
        let mut q = HistoryPager::new(1, 3000, 5000);
        assert!(q.want(3000).is_some());
        assert_eq!(q.answer(1, 999, 2001, false), PageCheck::Unsolicited);
    }

    #[test]
    fn a_stale_answer_waits_for_the_next_epoch() {
        let mut p = HistoryPager::new(7, 100, 50);
        assert!(p.want(100).is_some());
        assert_eq!(p.answer(8, 0, 0, true), PageCheck::Stale);
        assert_eq!(p.answer(8, 0, 0, true), PageCheck::Unsolicited);
        assert_eq!(p.want(100), None, "same epoch: would be stale again");
        p.held(8, 40);
        assert_eq!(p.want(40), Some((8, 40, 50)));
    }

    #[test]
    fn stops_when_the_local_caps_are_full() {
        let mut p = HistoryPager::new(0, 100, 1000);
        assert!(p.want(100).is_some());
        assert_eq!(p.answer(0, 0, 100, false), PageCheck::Accept);
        p.prepended(100, 30, 900);
        assert_eq!(p.want(0), None);
        p.cancel();
        assert!(!p.in_flight());
        assert_eq!(p.older_on_daemon(), Some(900));
    }
}
