//! The daemon-to-client caps of spec 6.13 that the decoder cannot apply
//! because they concern a connection, not a message: `Notify` at most 30
//! per minute, one `ConfirmRequest` and one `ClipboardRead` at a time
//! ("drop and count"). The daemon is untrusted input for the client
//! (threat model B2, client view).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// What a link refused or dropped from its daemon, for diagnostics and
/// tests. Violations are counted; the first one's text is kept (spec 6.13:
/// logged once per connection).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkStats {
    /// `Notify` over 30 per minute.
    pub notify_dropped: u64,
    /// `ConfirmRequest` while one was unanswered (or for a read-only link).
    pub confirm_dropped: u64,
    /// `ClipboardRead` while one was unanswered.
    pub clipboard_read_dropped: u64,
    /// `ClipboardRead` refused at once because the link is read-only.
    pub clipboard_read_refused: u64,
    /// Layout documents refused (invalid; spec 6.4, 6.13).
    pub layouts_refused: u64,
    /// Layout documents ignored as stale (`RevisionGate`).
    pub layouts_stale: u64,
    /// `PaneMeta` refused (invalid, or for an unknown pane).
    pub meta_refused: u64,
    /// Snapshots refused (over the cap or malformed).
    pub snapshots_refused: u64,
    /// History pages refused.
    pub pages_refused: u64,
    /// Blobs refused (outstanding cap, out of order, hash mismatch).
    pub blobs_refused: u64,
    /// Messages for unknown panes, channels or prompts.
    pub unknown_dropped: u64,
    /// Input dropped (read-only link, or while reconnecting).
    pub input_dropped: u64,
    /// Requests sent for the folders of the session's panes (the window's
    /// record).
    pub folder_requests: u64,
    /// The first violation, for the log.
    pub first_violation: Option<String>,
}

impl LinkStats {
    /// Remembers the first violation's text.
    pub(crate) fn note(&mut self, what: impl FnOnce() -> String) {
        if self.first_violation.is_none() {
            self.first_violation = Some(what());
        }
    }
}

/// One outstanding prompt of a kind.
#[derive(Clone, Copy, Debug)]
struct Pending {
    id: u64,
    since: Instant,
}

/// Rate and one-at-a-time state.
#[derive(Debug)]
pub(crate) struct Guard {
    notify: VecDeque<Instant>,
    notify_per_min: usize,
    confirm: Option<Pending>,
    clipboard: Option<Pending>,
    expiry: Duration,
}

impl Guard {
    pub(crate) fn new(notify_per_min: u32, expiry: Duration) -> Self {
        Self {
            notify: VecDeque::new(),
            notify_per_min: notify_per_min as usize,
            confirm: None,
            clipboard: None,
            expiry,
        }
    }

    /// Whether a `Notify` arriving now is within 30 per minute.
    pub(crate) fn notify(&mut self, now: Instant) -> bool {
        while let Some(t) = self.notify.front() {
            if now.duration_since(*t) >= Duration::from_secs(60) {
                self.notify.pop_front();
            } else {
                break;
            }
        }
        if self.notify.len() >= self.notify_per_min {
            return false;
        }
        self.notify.push_back(now);
        true
    }

    /// A `ConfirmRequest` arrives: shown only when none is outstanding.
    pub(crate) fn confirm_begin(&mut self, id: u64, now: Instant) -> bool {
        begin(&mut self.confirm, id, now, self.expiry)
    }

    /// The user answered prompt `id`: sent only when it is the outstanding
    /// one.
    pub(crate) fn confirm_end(&mut self, id: u64) -> bool {
        end(&mut self.confirm, id)
    }

    /// A `ClipboardRead` arrives: prompted only when none is outstanding.
    pub(crate) fn clipboard_begin(&mut self, id: u64, now: Instant) -> bool {
        begin(&mut self.clipboard, id, now, self.expiry)
    }

    /// The user answered read `id`.
    pub(crate) fn clipboard_end(&mut self, id: u64) -> bool {
        end(&mut self.clipboard, id)
    }

    /// Forgets the prompts (a new connection).
    pub(crate) fn reset_prompts(&mut self) {
        self.confirm = None;
        self.clipboard = None;
    }
}

/// An unanswered prompt older than `expiry` no longer blocks the next one
/// (the daemon has given up on it: 30 s for clipboard reads, spec 6.4); its
/// late answer is still accepted only while it is the outstanding one.
fn begin(slot: &mut Option<Pending>, id: u64, now: Instant, expiry: Duration) -> bool {
    if let Some(p) = slot
        && now.duration_since(p.since) < expiry
    {
        return false;
    }
    *slot = Some(Pending { id, since: now });
    true
}

fn end(slot: &mut Option<Pending>, id: u64) -> bool {
    match slot {
        Some(p) if p.id == id => {
            *slot = None;
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_is_thirty_per_minute() {
        let mut g = Guard::new(30, Duration::from_secs(30));
        let t0 = Instant::now();
        for i in 0..30 {
            assert!(g.notify(t0 + Duration::from_millis(i)));
        }
        assert!(!g.notify(t0 + Duration::from_secs(1)));
        assert!(g.notify(t0 + Duration::from_secs(61)));
    }

    #[test]
    fn prompts_are_one_at_a_time_and_expire() {
        let mut g = Guard::new(30, Duration::from_secs(30));
        let t0 = Instant::now();
        assert!(g.confirm_begin(1, t0));
        assert!(!g.confirm_begin(2, t0));
        assert!(!g.confirm_end(2));
        assert!(g.confirm_end(1));
        assert!(!g.confirm_end(1));
        assert!(g.clipboard_begin(5, t0));
        assert!(!g.clipboard_begin(6, t0 + Duration::from_secs(29)));
        assert!(g.clipboard_begin(7, t0 + Duration::from_secs(31)));
        assert!(!g.clipboard_end(5));
        assert!(g.clipboard_end(7));
    }
}
