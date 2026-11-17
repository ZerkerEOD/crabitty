//! The listener's technical bounds (supporter-services spec 6.3; not
//! supporter caps): token buckets per source address and global, the
//! bounded address table they live in, and counting gates for concurrent
//! work. Everything takes the time as an argument, so tests drive it with
//! a held clock.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// A rate: `per_minute` tokens a minute, at most `burst` saved up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rate {
    /// Tokens added per minute.
    pub per_minute: u32,
    /// The bucket's size (a fresh source may do this many at once).
    pub burst: u32,
}

/// Every bound of the listener (spec 6.3, and our choices where it is
/// silent). [`NetLimits::default`] is the spec; tests lower some.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetLimits {
    /// Concurrent TLS handshakes (6.3: 32). More are closed at once.
    pub max_handshakes: usize,
    /// Handshakes started per source address (6.3: 10 a minute, burst 20).
    pub per_addr_handshakes: Rate,
    /// Handshakes started by everyone together (our choice: 300 a minute,
    /// burst 64), so many sources cannot keep the pool busy for ever.
    pub global_handshakes: Rate,
    /// The handshake deadline (5.1, 6.3: 10 s).
    pub handshake_timeout: Duration,
    /// Unpaired connections per source address (6.3: 5 a minute).
    pub per_addr_unpaired: Rate,
    /// Concurrent unpaired connections (our choice: 8; 7.1 allows at most
    /// 4 open invitations, so more pairings at once cannot all succeed).
    pub max_unpaired: usize,
    /// How long an unpaired connection may take for its hello and its one
    /// `PairRequest` (6.3, 7.3: 10 s).
    pub unpaired_lifetime: Duration,
    /// Live connections per device key (6.3: 8).
    pub per_device: usize,
    /// Source addresses the rate tables remember (our choice: 1,024; the
    /// least recently used goes first).
    pub addr_table: usize,
    /// The interval of the failure summary (6.3: 10 minutes).
    pub summary_every: Duration,
}

impl Default for NetLimits {
    fn default() -> Self {
        Self {
            max_handshakes: 32,
            per_addr_handshakes: Rate {
                per_minute: 10,
                burst: 20,
            },
            global_handshakes: Rate {
                per_minute: 300,
                burst: 64,
            },
            handshake_timeout: hermitty_session_tls::TlsProfile::HANDSHAKE_TIMEOUT,
            per_addr_unpaired: Rate {
                per_minute: 5,
                burst: 5,
            },
            max_unpaired: 8,
            unpaired_lifetime: Duration::from_secs(10),
            per_device: 8,
            addr_table: 1024,
            summary_every: Duration::from_secs(600),
        }
    }
}

/// One token bucket, in thousandths of a token.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bucket {
    milli: u64,
    at: Instant,
}

impl Bucket {
    fn full(r: Rate, now: Instant) -> Self {
        Self {
            milli: u64::from(r.burst) * 1000,
            at: now,
        }
    }

    fn refill(&mut self, r: Rate, now: Instant) {
        let cap = u64::from(r.burst) * 1000;
        if self.milli >= cap || r.per_minute == 0 {
            self.milli = self.milli.min(cap);
            self.at = now;
            return;
        }
        let dt = now.saturating_duration_since(self.at).as_nanos();
        // per_minute tokens a minute: per_minute thousandths every 60 ms.
        let per = u128::from(r.per_minute);
        let add = per * dt / 60_000_000;
        let sum = u128::from(self.milli) + add;
        if sum >= u128::from(cap) {
            self.milli = cap;
            self.at = now;
        } else {
            self.milli = u64::try_from(sum).unwrap_or(cap);
            // Advance only by the time the added thousandths took, so the
            // remainder counts at the next refill.
            let used = (add * 60_000_000).div_ceil(per);
            self.at += Duration::from_nanos(u64::try_from(used).unwrap_or(u64::MAX));
        }
    }

    /// Takes a token if there is one.
    pub(crate) fn take(&mut self, r: Rate, now: Instant) -> bool {
        self.refill(r, now);
        if self.milli >= 1000 {
            self.milli -= 1000;
            true
        } else {
            false
        }
    }

    fn is_full(&self, r: Rate, now: Instant) -> bool {
        let mut b = *self;
        b.refill(r, now);
        b.milli >= u64::from(r.burst) * 1000
    }
}

/// A global bucket.
#[derive(Debug)]
pub(crate) struct Global {
    rate: Rate,
    bucket: Bucket,
}

impl Global {
    pub(crate) fn new(rate: Rate, now: Instant) -> Self {
        Self {
            rate,
            bucket: Bucket::full(rate, now),
        }
    }

    pub(crate) fn take(&mut self, now: Instant) -> bool {
        self.bucket.take(self.rate, now)
    }
}

/// The key of a source: an IPv4 address (an IPv4-mapped IPv6 address
/// counts as its IPv4 address), or an IPv6 address's /64 (one host
/// usually holds a whole /64, so per-address limits on full IPv6
/// addresses would be no limit; our choice).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SourceKey {
    V4([u8; 4]),
    V6([u8; 8]),
}

impl SourceKey {
    pub(crate) fn of(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => Self::V4(v4.octets()),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => Self::V4(v4.octets()),
                None => {
                    let o = v6.octets();
                    let mut p = [0u8; 8];
                    p.copy_from_slice(&o[..8]);
                    Self::V6(p)
                }
            },
        }
    }
}

/// Buckets per source with at most `cap` entries. When full, buckets that
/// have refilled completely (as good as absent) go first, then the least
/// recently used one. Evicting gives that source a fresh bucket, which is
/// no more than a source with that many addresses gets anyway, and the
/// global bucket still applies.
#[derive(Debug)]
pub(crate) struct AddrTable {
    rate: Rate,
    cap: usize,
    map: HashMap<SourceKey, Bucket>,
}

impl AddrTable {
    pub(crate) fn new(rate: Rate, cap: usize) -> Self {
        Self {
            rate,
            cap: cap.max(1),
            map: HashMap::new(),
        }
    }

    /// Takes a token for `ip`.
    pub(crate) fn take(&mut self, ip: IpAddr, now: Instant) -> bool {
        let k = SourceKey::of(ip);
        if !self.map.contains_key(&k) && self.map.len() >= self.cap {
            self.evict(now);
        }
        let rate = self.rate;
        self.map
            .entry(k)
            .or_insert_with(|| Bucket::full(rate, now))
            .take(rate, now)
    }

    fn evict(&mut self, now: Instant) {
        let rate = self.rate;
        self.map.retain(|_, b| !b.is_full(rate, now));
        if self.map.len() >= self.cap
            && let Some(oldest) = self.map.iter().min_by_key(|(_, b)| b.at).map(|(k, _)| *k)
        {
            self.map.remove(&oldest);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }
}

/// At most `max` holders at once; a [`Slot`] releases on drop.
#[derive(Clone, Debug)]
pub(crate) struct Gate {
    used: Arc<AtomicUsize>,
    max: usize,
}

impl Gate {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            used: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    pub(crate) fn enter(&self) -> Option<Slot> {
        let mut n = self.used.load(Ordering::Acquire);
        loop {
            if n >= self.max {
                return None;
            }
            match self
                .used
                .compare_exchange(n, n + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(Slot(Arc::clone(&self.used))),
                Err(v) => n = v,
            }
        }
    }

    pub(crate) fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }
}

/// A held place in a [`Gate`].
#[derive(Debug)]
pub(crate) struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn a_bucket_allows_its_burst_then_its_rate() {
        let r = Rate {
            per_minute: 10,
            burst: 20,
        };
        let t0 = Instant::now();
        let mut t = AddrTable::new(r, 16);
        for i in 0..20 {
            assert!(t.take(ip("192.0.2.1"), t0), "{i}");
        }
        assert!(!t.take(ip("192.0.2.1"), t0));
        // Another source has its own bucket.
        assert!(t.take(ip("192.0.2.2"), t0));
        // One token every 6 s.
        assert!(!t.take(ip("192.0.2.1"), t0 + Duration::from_millis(5_900)));
        assert!(t.take(ip("192.0.2.1"), t0 + Duration::from_millis(6_000)));
        assert!(!t.take(ip("192.0.2.1"), t0 + Duration::from_millis(6_100)));
        // A long pause refills to the burst, not beyond.
        let later = t0 + Duration::from_secs(3600);
        for _ in 0..20 {
            assert!(t.take(ip("192.0.2.1"), later));
        }
        assert!(!t.take(ip("192.0.2.1"), later));
    }

    #[test]
    fn mapped_addresses_and_ipv6_prefixes_share_a_bucket() {
        let r = Rate {
            per_minute: 5,
            burst: 5,
        };
        let t0 = Instant::now();
        let mut t = AddrTable::new(r, 16);
        for _ in 0..3 {
            assert!(t.take(ip("192.0.2.1"), t0));
        }
        for _ in 0..2 {
            assert!(t.take(ip("::ffff:192.0.2.1"), t0));
        }
        assert!(!t.take(ip("192.0.2.1"), t0));
        for i in 0..5u16 {
            assert!(t.take(
                IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 1, 2, i, i, i, i)),
                t0
            ));
        }
        assert!(!t.take(ip("2001:db8:1:2:ffff::1"), t0));
        assert!(t.take(ip("2001:db8:1:3::1"), t0));
    }

    #[test]
    fn the_table_is_bounded_and_evicts_refilled_then_oldest() {
        let r = Rate {
            per_minute: 1,
            burst: 1,
        };
        let t0 = Instant::now();
        let mut t = AddrTable::new(r, 4);
        for i in 0..4u8 {
            assert!(t.take(
                IpAddr::from([10, 0, 0, i]),
                t0 + Duration::from_secs(u64::from(i))
            ));
        }
        assert_eq!(t.len(), 4);
        // A storm of new sources never grows the table.
        for i in 0..1000u32 {
            let _ = t.take(IpAddr::from(i.to_be_bytes()), t0 + Duration::from_secs(10));
            assert!(t.len() <= 4);
        }
        // After a minute every bucket refilled: the next new source evicts
        // those first.
        let mut t = AddrTable::new(r, 2);
        assert!(t.take(ip("10.0.0.1"), t0));
        assert!(t.take(ip("10.0.0.2"), t0 + Duration::from_secs(30)));
        assert!(t.take(ip("10.0.0.3"), t0 + Duration::from_secs(61)));
        // 10.0.0.1 refilled and was dropped; 10.0.0.2 is still drained.
        assert!(!t.take(ip("10.0.0.2"), t0 + Duration::from_secs(62)));
    }

    #[test]
    fn a_gate_counts_its_holders() {
        let g = Gate::new(2);
        let a = g.enter().unwrap();
        let b = g.enter().unwrap();
        assert!(g.enter().is_none());
        assert_eq!(g.used(), 2);
        drop(a);
        let c = g.enter().unwrap();
        drop((b, c));
        assert_eq!(g.used(), 0);
    }

    #[test]
    fn the_global_bucket_limits_everyone() {
        let t0 = Instant::now();
        let mut g = Global::new(
            Rate {
                per_minute: 60,
                burst: 3,
            },
            t0,
        );
        assert!(g.take(t0) && g.take(t0) && g.take(t0));
        assert!(!g.take(t0));
        assert!(g.take(t0 + Duration::from_secs(1)));
    }
}
