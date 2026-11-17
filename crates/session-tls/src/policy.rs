//! Rekey and lifetime policy of an established connection (spec 5.1;
//! ADR 0113 6.4): `refresh_traffic_keys()` after [`TlsProfile::REKEY_BYTES`]
//! or [`TlsProfile::REKEY_AFTER`] in either direction, whichever first; the
//! connection closes after [`TlsProfile::MAX_LIFETIME`]. The clock is a
//! seam so tests can move time.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::TlsProfile;

/// The time source of the rekey and lifetime policy.
pub trait Clock: Send + Sync {
    /// Now.
    fn now(&self) -> Instant;
}

/// The monotonic system clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// The policy of one connection. [`ConnPolicy::default`] is the profile's
/// (5.1); tests lower the thresholds and move the clock.
#[derive(Clone)]
pub struct ConnPolicy {
    /// Refresh the traffic keys after this many plaintext bytes in one
    /// direction since the last refresh.
    pub rekey_bytes: u64,
    /// Refresh the traffic keys when this long has passed since the last
    /// refresh (checked on every read and write).
    pub rekey_after: Duration,
    /// Close the connection when this long has passed since the handshake
    /// (checked on every read and write; the attach protocol's keepalive,
    /// Phase 5 spec 6.11, makes sure there is one). See
    /// [`crate::TlsTransport::lifetime_left`] for a caller's own timer.
    pub max_lifetime: Duration,
    /// The clock.
    pub clock: Arc<dyn Clock>,
}

impl Default for ConnPolicy {
    fn default() -> Self {
        Self {
            rekey_bytes: TlsProfile::REKEY_BYTES,
            rekey_after: TlsProfile::REKEY_AFTER,
            max_lifetime: TlsProfile::MAX_LIFETIME,
            clock: Arc::new(SystemClock),
        }
    }
}

impl std::fmt::Debug for ConnPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnPolicy")
            .field("rekey_bytes", &self.rekey_bytes)
            .field("rekey_after", &self.rekey_after)
            .field("max_lifetime", &self.max_lifetime)
            .finish_non_exhaustive()
    }
}

/// What the policy asks for on one read or write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Carry on.
    Go,
    /// Refresh the traffic keys first.
    Rekey,
    /// The connection's lifetime is over: close it.
    Expired,
}

/// The counters the policy decides from (kept under the connection's lock).
#[derive(Debug)]
pub(crate) struct Meter {
    established: Instant,
    last_rekey: Instant,
    sent: u64,
    received: u64,
    pub(crate) key_updates: u64,
    pub(crate) total_sent: u64,
    pub(crate) total_received: u64,
}

impl Meter {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            established: now,
            last_rekey: now,
            sent: 0,
            received: 0,
            key_updates: 0,
            total_sent: 0,
            total_received: 0,
        }
    }

    fn verdict(&self, p: &ConnPolicy, now: Instant) -> Verdict {
        if now.saturating_duration_since(self.established) >= p.max_lifetime {
            Verdict::Expired
        } else if self.sent >= p.rekey_bytes
            || self.received >= p.rekey_bytes
            || now.saturating_duration_since(self.last_rekey) >= p.rekey_after
        {
            Verdict::Rekey
        } else {
            Verdict::Go
        }
    }

    /// The verdict before handing on `n` more plaintext bytes (sending:
    /// `outgoing`). Counts them unless the connection expired.
    ///
    /// Only a write refreshes keys, whichever direction crossed a threshold:
    /// a key update then always travels just before our application data.
    /// rustls refuses more than 32 key updates in a row without
    /// application data in between (`TooManyKeyUpdateRequests`), so a
    /// refresh made on the read path of an end that is only receiving
    /// would end the connection. The other end's writes refresh the
    /// direction it sends in (both ends are ours), and rustls answers a
    /// refresh request only with its next application data.
    pub(crate) fn before(&mut self, p: &ConnPolicy, n: usize, outgoing: bool) -> Verdict {
        let now = p.clock.now();
        let v = match self.verdict(p, now) {
            Verdict::Rekey if !outgoing => Verdict::Go,
            v => v,
        };
        if v == Verdict::Rekey {
            self.rekeyed(now);
        }
        if v != Verdict::Expired {
            let n = n as u64;
            if outgoing {
                self.sent = self.sent.saturating_add(n);
                self.total_sent = self.total_sent.saturating_add(n);
            } else {
                self.received = self.received.saturating_add(n);
                self.total_received = self.total_received.saturating_add(n);
            }
        }
        v
    }

    /// Whether the lifetime is over (no bytes counted).
    pub(crate) fn expired(&self, p: &ConnPolicy) -> bool {
        self.verdict(p, p.clock.now()) == Verdict::Expired
    }

    fn rekeyed(&mut self, now: Instant) {
        self.last_rekey = now;
        self.sent = 0;
        self.received = 0;
        self.key_updates += 1;
    }

    pub(crate) fn lifetime_left(&self, p: &ConnPolicy) -> Duration {
        p.max_lifetime
            .saturating_sub(p.clock.now().saturating_duration_since(self.established))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct Fake(Mutex<Instant>);

    impl Clock for Fake {
        fn now(&self) -> Instant {
            *self.0.lock().unwrap()
        }
    }

    #[test]
    fn rekeys_by_bytes_in_either_direction_and_by_time_and_expires() {
        let t0 = Instant::now();
        let clock = Arc::new(Fake(Mutex::new(t0)));
        let p = ConnPolicy {
            rekey_bytes: 100,
            rekey_after: Duration::from_secs(60),
            max_lifetime: Duration::from_secs(600),
            clock: clock.clone(),
        };
        let mut m = Meter::new(t0);
        assert_eq!(m.before(&p, 100, true), Verdict::Go);
        // 100 sent: the next write rekeys first.
        assert_eq!(m.before(&p, 1, true), Verdict::Rekey);
        assert_eq!(m.key_updates, 1);
        assert_eq!(m.before(&p, 99, false), Verdict::Go);
        // 100 received: reads never refresh; the next write does.
        assert_eq!(m.before(&p, 1, false), Verdict::Go);
        assert_eq!(m.before(&p, 1, false), Verdict::Go);
        assert_eq!(m.key_updates, 1);
        assert_eq!(m.before(&p, 1, true), Verdict::Rekey);
        assert_eq!(m.key_updates, 2);
        *clock.0.lock().unwrap() = t0 + Duration::from_secs(61);
        assert_eq!(m.before(&p, 1, false), Verdict::Go);
        assert_eq!(m.before(&p, 1, true), Verdict::Rekey);
        assert_eq!(m.before(&p, 1, true), Verdict::Go);
        assert_eq!(m.key_updates, 3);
        assert_eq!(m.lifetime_left(&p), Duration::from_secs(539));
        *clock.0.lock().unwrap() = t0 + Duration::from_secs(600);
        assert!(m.expired(&p));
        assert_eq!(m.before(&p, 1, false), Verdict::Expired);
        assert_eq!(m.before(&p, 1, true), Verdict::Expired);
        assert_eq!(m.lifetime_left(&p), Duration::ZERO);
        assert_eq!(m.total_sent, 104);
        assert_eq!(m.total_received, 102);
    }

    #[test]
    fn the_default_is_the_profile() {
        let p = ConnPolicy::default();
        assert_eq!(p.rekey_bytes, 1 << 30);
        assert_eq!(p.rekey_after, Duration::from_secs(3600));
        assert_eq!(p.max_lifetime, Duration::from_secs(86_400));
    }
}
