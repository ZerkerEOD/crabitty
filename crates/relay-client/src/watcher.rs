//! The watcher: one relay's inbox for a device key (spec 15.1, 15.4). It
//! long-polls, opens the notices of the watches it holds, turns them into
//! `host.unreachable` and `host.recovered` facts, acknowledges them, and
//! reports a relay it has not reached for 10 minutes. A state machine over
//! an injected [`Clock`]: the daemon's watcher thread for that relay calls
//! [`Watcher::step`] whenever [`Watcher::next_due_ms`] has come and raises
//! the returned events on its bus.
//!
//! What a hostile relay can do here is what the threat model accepts
//! (B5/B6): delay, suppress, or replay a watch's sealed notice with a
//! new `fired_at`. It cannot forge a notice (AEAD under `K_notify` with
//! the handle in the associated data), swap kinds (the sealed kind must
//! equal the clear one), raise anything for a handle the watcher does not
//! hold, make the watcher spin (polls are spaced), grow its memory
//! (pages and deduplication sets are capped), or put its own text into an
//! event or an error.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use crabitty_crypto::Identity;

use crate::answers::{self, NoticeKind, expect_status};
use crate::notice::{NoticeHost, NotifyKey, open_notice};
use crate::{Clock, Exchange, RelayError, RelayUrl, Role, Sequencer, SignedCall};

/// Long-poll wait in seconds (spec 15.4).
pub const POLL_WAIT_S: u64 = 25;
/// A relay not reached for this long is reported (spec 15.4).
pub const RELAY_DOWN_AFTER_MS: u64 = 10 * 60 * 1000;
/// Shortest gap between the starts of two polls that returned nothing
/// (a relay answering long polls at once cannot make the watcher spin).
pub const MIN_GAP_EMPTY_MS: u64 = 5_000;
/// Shortest gap between the starts of two polls that returned notices.
pub const MIN_GAP_MS: u64 = 1_000;
/// Retry delay after the first failure; it doubles up to
/// [`MAX_RETRY_MS`].
pub const FIRST_RETRY_MS: u64 = 5_000;
/// Longest retry delay.
pub const MAX_RETRY_MS: u64 = 60_000;
/// `fired_at` values remembered per watch for deduplication.
pub const SEEN_PER_WATCH: usize = 32;

/// A watch this watcher holds (from `WatchGranted`, spec 15.2).
#[derive(Clone, Debug)]
pub struct HeldWatch {
    /// The watch's handle.
    pub handle: [u8; 16],
    /// Its notice key.
    pub key: NotifyKey,
    /// The watched host's id (a notice for another host id is dropped).
    pub host_id: String,
    /// The watched host's label at grant time.
    pub host_label: String,
    /// The watched host's deadline in seconds.
    pub deadline_s: u32,
}

/// What a watcher reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatcherEvent {
    /// `host.unreachable` (spec 12.2).
    Unreachable {
        /// Watch handle.
        handle: [u8; 16],
        /// The host, from the sealed notice (sanitised).
        host: NoticeHost,
        /// The relay's firing time (Unix ms).
        fired_at: u64,
        /// The watch's deadline.
        deadline_s: u32,
    },
    /// `host.recovered` (spec 12.2).
    Recovered {
        /// Watch handle.
        handle: [u8; 16],
        /// The host, from the sealed notice (sanitised).
        host: NoticeHost,
        /// The relay's firing time (Unix ms).
        fired_at: u64,
        /// The difference of the two `fired_at` values, when this watcher
        /// saw the `unreachable` one.
        down_ms: Option<u64>,
    },
    /// The relay has not been reached for 10 minutes (a local diagnostic,
    /// not a host event; spec 15.4). Raised once per outage.
    RelayDown {
        /// Last successful exchange (wall clock, Unix ms), if any.
        last_ok_ms: Option<u64>,
        /// The latest failure.
        error: RelayError,
    },
    /// The relay answers again after [`WatcherEvent::RelayDown`].
    RelayRestored {
        /// How long it was not reached (monotonic ms).
        down_ms: u64,
    },
}

/// A held watch as status shows it (`WatchInfo`, 26.2.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchView {
    /// Handle.
    pub handle: [u8; 16],
    /// Host id.
    pub host_id: String,
    /// Host label.
    pub host_label: String,
    /// Currently reported unreachable.
    pub unreachable: bool,
    /// When the relay's monitoring of the host ends (Unix ms, the relay's
    /// clock), from the last inbox answer's `service_ends`
    /// (supporter-services spec 9.8, 10.1): the watched daemon's relay
    /// grant runs out. `None` when the relay listed nothing for this
    /// watch.
    pub service_ends_ms: Option<u64>,
}

struct WatchState {
    held: HeldWatch,
    unreachable_since: Option<u64>,
    seen: VecDeque<u64>,
    service_ends_ms: Option<u64>,
}

/// A device key's client for one relay's inbox.
pub struct Watcher {
    relay: RelayUrl,
    id: Arc<Identity>,
    seqs: Arc<Sequencer>,
    clock: Arc<dyn Clock>,
    watches: HashMap<[u8; 16], WatchState>,
    after: u64,
    ack_through: Option<u64>,
    wait_s: u64,
    next_poll_mono: u64,
    last_ok_mono: u64,
    last_ok_wall: Option<u64>,
    down_reported: bool,
    failures: u32,
}

impl std::fmt::Debug for Watcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watcher")
            .field("relay", &self.relay.origin())
            .field("device", &self.id.key_id().hex())
            .field("watches", &self.watches.len())
            .field("after", &self.after)
            .field("ack_through", &self.ack_through)
            .field("failures", &self.failures)
            .finish_non_exhaustive()
    }
}

impl Watcher {
    /// A watcher of `relay`'s inbox for the device key `id`.
    #[must_use]
    pub fn new(
        relay: RelayUrl,
        id: Arc<Identity>,
        seqs: Arc<Sequencer>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let now = clock.mono_ms();
        Self {
            relay,
            id,
            seqs,
            clock,
            watches: HashMap::new(),
            after: 0,
            ack_through: None,
            wait_s: POLL_WAIT_S,
            next_poll_mono: now,
            last_ok_mono: now,
            last_ok_wall: None,
            down_reported: false,
            failures: 0,
        }
    }

    /// Sets the long-poll wait (at most 25 s; tests use 0).
    pub fn set_wait(&mut self, s: u64) {
        self.wait_s = s.min(POLL_WAIT_S);
    }

    /// The relay.
    #[must_use]
    pub fn relay(&self) -> &RelayUrl {
        &self.relay
    }

    /// Holds a watch (replacing one with the same handle).
    pub fn hold(&mut self, w: HeldWatch) {
        self.watches.insert(
            w.handle,
            WatchState {
                held: w,
                unreachable_since: None,
                seen: VecDeque::new(),
                service_ends_ms: None,
            },
        );
    }

    /// Stops holding a watch; its notices are dropped from now on.
    pub fn release(&mut self, handle: &[u8; 16]) -> bool {
        self.watches.remove(handle).is_some()
    }

    /// The watches held.
    #[must_use]
    pub fn watches(&self) -> Vec<WatchView> {
        let mut v: Vec<WatchView> = self
            .watches
            .values()
            .map(|s| WatchView {
                handle: s.held.handle,
                host_id: s.held.host_id.clone(),
                host_label: s.held.host_label.clone(),
                unreachable: s.unreachable_since.is_some(),
                service_ends_ms: s.service_ends_ms,
            })
            .collect();
        v.sort_by_key(|w| w.handle);
        v
    }

    /// The held watches whose monitoring ends (handle and Unix ms), from
    /// the last inbox answer, in handle order. The daemon raises a local
    /// diagnostic for each (spec 9.8): a silent stop must never be
    /// mistaken for "host is fine".
    #[must_use]
    pub fn service_ends(&self) -> Vec<([u8; 16], u64)> {
        let mut v: Vec<([u8; 16], u64)> = self
            .watches
            .values()
            .filter_map(|s| s.service_ends_ms.map(|e| (s.held.handle, e)))
            .collect();
        v.sort_unstable();
        v
    }

    /// The inbox cursor: notices up to it were received.
    #[must_use]
    pub fn cursor(&self) -> u64 {
        self.after
    }

    /// The last successful exchange (wall clock, Unix ms).
    #[must_use]
    pub fn last_ok_ms(&self) -> Option<u64> {
        self.last_ok_wall
    }

    /// Whether the relay is reported down (10 minutes without a
    /// successful exchange).
    #[must_use]
    pub fn relay_down(&self) -> bool {
        self.down_reported
    }

    /// When the next step is due (monotonic ms).
    #[must_use]
    pub fn next_due_ms(&self) -> u64 {
        self.next_poll_mono
    }

    fn call(&self) -> SignedCall<'_> {
        SignedCall {
            relay: &self.relay,
            id: &*self.id,
            seqs: &self.seqs,
            clock: &*self.clock,
            role: Role::Device,
        }
    }

    /// One long poll (`GET /v1/inbox?after=N&wait=S`): opens the notices
    /// of held watches and returns their events, in cursor order. Notices
    /// for other handles, that do not open, whose sealed kind differs from
    /// the clear kind, or that were already seen (same handle and
    /// `fired_at`) are dropped without an event. A malformed page is
    /// refused whole and the cursor does not move. The received notices
    /// are acknowledged by the next [`Watcher::ack`].
    pub fn poll_inbox(&mut self, ex: &dyn Exchange) -> Result<Vec<WatcherEvent>, RelayError> {
        let target = format!("/v1/inbox?after={}&wait={}", self.after, self.wait_s);
        let a = self.call().send(ex, "GET", &target, Vec::new())?;
        expect_status(&a, 200)?;
        let page = answers::parse_inbox(&a.body, self.after)?;
        // Each answer carries the whole current list (10.1): a watch it
        // does not name has no end (any more: its daemon renewed).
        for w in self.watches.values_mut() {
            w.service_ends_ms = page
                .service_ends
                .iter()
                .find(|e| e.handle == w.held.handle)
                .map(|e| e.ends_ms);
        }
        let mut events = Vec::new();
        for n in page.notices {
            let Some(w) = self.watches.get_mut(&n.handle) else {
                continue;
            };
            if w.seen.contains(&n.fired_at) {
                continue;
            }
            let Some(notice) = open_notice(&w.held.key, &n.handle, &n.sealed) else {
                continue;
            };
            if notice.kind != n.kind || notice.host.id != w.held.host_id {
                continue;
            }
            if w.seen.len() == SEEN_PER_WATCH {
                w.seen.pop_front();
            }
            w.seen.push_back(n.fired_at);
            events.push(match n.kind {
                NoticeKind::Unreachable => {
                    w.unreachable_since = Some(n.fired_at);
                    WatcherEvent::Unreachable {
                        handle: n.handle,
                        host: notice.host,
                        fired_at: n.fired_at,
                        deadline_s: w.held.deadline_s,
                    }
                }
                NoticeKind::Recovered => WatcherEvent::Recovered {
                    handle: n.handle,
                    host: notice.host,
                    fired_at: n.fired_at,
                    down_ms: w
                        .unreachable_since
                        .take()
                        .map(|s| n.fired_at.saturating_sub(s)),
                },
            });
        }
        if page.next > self.after {
            self.after = page.next;
            self.ack_through = Some(page.next);
        }
        Ok(events)
    }

    /// Acknowledges the received notices (`DELETE /v1/inbox?through=N`),
    /// if any are unacknowledged.
    pub fn ack(&mut self, ex: &dyn Exchange) -> Result<(), RelayError> {
        let Some(through) = self.ack_through else {
            return Ok(());
        };
        let target = format!("/v1/inbox?through={through}");
        let a = self.call().send(ex, "DELETE", &target, Vec::new())?;
        expect_status(&a, 204)?;
        if self.ack_through == Some(through) {
            self.ack_through = None;
        }
        Ok(())
    }

    /// One cycle: the pending acknowledgement, then a poll. Failures are
    /// counted, retried with a growing delay, and reported once as
    /// [`WatcherEvent::RelayDown`] after 10 minutes without a success.
    pub fn step(&mut self, ex: &dyn Exchange) -> Vec<WatcherEvent> {
        let started = self.clock.mono_ms();
        let result = self.ack(ex).and_then(|()| self.poll_inbox(ex));
        let now = self.clock.mono_ms();
        match result {
            Ok(mut events) => {
                if self.down_reported {
                    self.down_reported = false;
                    events.push(WatcherEvent::RelayRestored {
                        down_ms: now.saturating_sub(self.last_ok_mono),
                    });
                }
                self.failures = 0;
                self.last_ok_mono = now;
                self.last_ok_wall = Some(self.clock.wall_ms());
                let gap = if events.is_empty() && self.ack_through.is_none() {
                    MIN_GAP_EMPTY_MS
                } else {
                    MIN_GAP_MS
                };
                self.next_poll_mono = now.max(started.saturating_add(gap));
                events
            }
            Err(error) => {
                self.failures = self.failures.saturating_add(1);
                let delay = FIRST_RETRY_MS
                    .saturating_mul(1 << (self.failures - 1).min(4))
                    .min(MAX_RETRY_MS);
                self.next_poll_mono = now.saturating_add(delay);
                if !self.down_reported
                    && now.saturating_sub(self.last_ok_mono) >= RELAY_DOWN_AFTER_MS
                {
                    self.down_reported = true;
                    return vec![WatcherEvent::RelayDown {
                        last_ok_ms: self.last_ok_wall,
                        error,
                    }];
                }
                Vec::new()
            }
        }
    }
}
