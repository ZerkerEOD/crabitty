//! Rate limiters and the store's resource limiter (spec 4.6).

use std::time::{Duration, Instant};

/// UI and log host calls per second per plugin.
pub const UI_CALLS_PER_SECOND: u32 = 200;
/// Log lines per second per plugin.
pub const LOG_LINES_PER_SECOND: u32 = 100;
/// Status updates per second per item (extra updates are coalesced).
pub const STATUS_PER_SECOND: u32 = 10;
/// Longest log line kept (bytes).
pub const MAX_LOG_LINE: usize = 4096;
/// Lines of a plugin's own log kept in memory.
pub const LOG_LINES_KEPT: usize = 1000;

/// A token bucket: `rate` tokens per second, at most `rate` stored (one
/// second of burst).
#[derive(Clone, Debug)]
pub struct RateLimiter {
    rate: f64,
    tokens: f64,
    last: Instant,
}

impl RateLimiter {
    /// `rate` per second, starting full.
    pub fn new(rate: u32) -> Self {
        Self {
            rate: f64::from(rate.max(1)),
            tokens: f64::from(rate.max(1)),
            last: Instant::now(),
        }
    }

    fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + dt * self.rate).min(self.rate);
        self.last = now;
    }

    /// Takes one token if there is one.
    pub fn allow_at(&mut self, now: Instant) -> bool {
        self.refill(now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// [`Self::allow_at`] now.
    pub fn allow(&mut self) -> bool {
        self.allow_at(Instant::now())
    }

    /// How long until a token is available (zero when one is).
    pub fn wait_at(&mut self, now: Instant) -> Duration {
        self.refill(now);
        if self.tokens >= 1.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64((1.0 - self.tokens) / self.rate)
        }
    }
}

/// Which store limit a plugin ran into (for the failure message).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitHit {
    /// Linear memory.
    Memory,
    /// Table elements.
    Table,
}

/// The store's [`wasmtime::ResourceLimiter`]: memory, tables, instances
/// (spec 4.6). Growth past a limit fails (the guest sees `memory.grow`
/// return -1; Rust and Go then abort, which traps), and the hit is
/// recorded so the failure says "memory limit" rather than a bare trap.
#[derive(Debug)]
pub struct StoreLimiter {
    /// Bytes of linear memory per memory.
    pub memory: usize,
    /// Elements per table.
    pub table_elements: usize,
    /// Instances per store.
    pub instances: usize,
    /// Tables per store.
    pub tables: usize,
    /// Memories per store.
    pub memories: usize,
    /// The last limit hit.
    pub hit: Option<LimitHit>,
}

impl StoreLimiter {
    /// The limits of [`crate::runtime::Limits`].
    pub fn new(memory: usize) -> Self {
        Self {
            memory,
            table_elements: crate::runtime::MAX_TABLE_ELEMENTS,
            instances: crate::runtime::MAX_INSTANCES,
            tables: crate::runtime::MAX_TABLES,
            memories: crate::runtime::MAX_MEMORIES,
            hit: None,
        }
    }
}

impl wasmtime::ResourceLimiter for StoreLimiter {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > self.memory {
            self.hit = Some(LimitHit::Memory);
            return Ok(false);
        }
        Ok(true)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > self.table_elements {
            self.hit = Some(LimitHit::Table);
            return Ok(false);
        }
        Ok(true)
    }

    fn instances(&self) -> usize {
        self.instances
    }

    fn tables(&self) -> usize {
        self.tables
    }

    fn memories(&self) -> usize {
        self.memories
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_refills() {
        let t = Instant::now();
        let mut r = RateLimiter::new(10);
        r.last = t;
        for _ in 0..10 {
            assert!(r.allow_at(t));
        }
        assert!(!r.allow_at(t));
        assert!(r.wait_at(t) > Duration::ZERO);
        assert!(r.allow_at(t + Duration::from_millis(100)));
        assert!(!r.allow_at(t + Duration::from_millis(100)));
        // Never more than one second of burst.
        let later = t + Duration::from_secs(60);
        let n = (0..100).filter(|_| r.allow_at(later)).count();
        assert_eq!(n, 10);
    }

    #[test]
    fn limiter_records_hits() {
        use wasmtime::ResourceLimiter as _;
        let mut l = StoreLimiter::new(1 << 20);
        assert!(l.memory_growing(0, 1 << 20, None).unwrap());
        assert!(!l.memory_growing(0, (1 << 20) + 1, None).unwrap());
        assert_eq!(l.hit, Some(LimitHit::Memory));
        assert!(!l.table_growing(0, 200_000, None).unwrap());
        assert_eq!(l.hit, Some(LimitHit::Table));
    }
}
