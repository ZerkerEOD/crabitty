//! Time: the wall clock written into records and a monotonic clock for
//! intervals and clock-jump detection, behind a trait so tests can move
//! both; and UTC calendar days for segment names and retention.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Milliseconds in a day.
pub const DAY_MS: u64 = 86_400_000;

/// A source of time.
pub trait Clock: Send {
    /// Wall clock, ms since the Unix epoch.
    fn now_ms(&self) -> u64;
    /// Monotonic time since an arbitrary start.
    fn mono(&self) -> Duration;
}

/// The system's clocks.
#[derive(Debug)]
pub struct SystemClock(Instant);

impl Default for SystemClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }
    fn mono(&self) -> Duration {
        self.0.elapsed()
    }
}

/// A clock tests drive: both clocks advance together with
/// [`ManualClock::advance`]; [`ManualClock::jump_wall`] moves only the
/// wall clock.
#[derive(Clone, Debug, Default)]
pub struct ManualClock {
    wall: Arc<AtomicU64>,
    mono: Arc<AtomicU64>,
}

impl ManualClock {
    /// Starting at `wall_ms`.
    pub fn new(wall_ms: u64) -> Self {
        let c = Self::default();
        c.wall.store(wall_ms, Ordering::SeqCst);
        c
    }

    /// Moves both clocks forward.
    pub fn advance(&self, ms: u64) {
        self.wall.fetch_add(ms, Ordering::SeqCst);
        self.mono.fetch_add(ms, Ordering::SeqCst);
    }

    /// Sets the wall clock only (a clock jump).
    pub fn jump_wall(&self, wall_ms: u64) {
        self.wall.store(wall_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.wall.load(Ordering::SeqCst)
    }
    fn mono(&self) -> Duration {
        Duration::from_millis(self.mono.load(Ordering::SeqCst))
    }
}

/// Days since the Unix epoch.
pub fn day_of(ms: u64) -> u64 {
    ms / DAY_MS
}

/// (year, month, day) of a day number (days since 1970-01-01), by the
/// proleptic Gregorian calendar (the well-known civil-from-days
/// computation on 400-year eras).
pub fn civil(days: u64) -> (u64, u64, u64) {
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y.max(0) as u64, m as u64, d as u64)
}

/// `YYYYMMDD` of a day number.
pub fn yyyymmdd(days: u64) -> String {
    let (y, m, d) = civil(days);
    format!("{y:04}{m:02}{d:02}")
}

/// Day number of a `YYYYMMDD` string (inverse of [`yyyymmdd`]).
pub fn parse_yyyymmdd(s: &str) -> Option<u64> {
    if s.len() != 8 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let y: i64 = s[..4].parse().ok()?;
    let m: i64 = s[4..6].parse().ok()?;
    let d: i64 = s[6..].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // days-from-civil, the inverse of `civil`.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let days = u64::try_from(days).ok()?;
    (yyyymmdd(days) == s).then_some(days)
}

/// `YYYY-MM-DD HH:MM:SSZ` of a wall-clock time.
pub fn format_ms(ms: u64) -> String {
    let (y, mo, d) = civil(day_of(ms));
    let s = (ms % DAY_MS) / 1000;
    format!(
        "{y:04}-{mo:02}-{d:02} {:02}:{:02}:{:02}Z",
        s / 3600,
        (s / 60) % 60,
        s % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar() {
        assert_eq!(yyyymmdd(0), "19700101");
        // 2026-11-16 is day 20 773.
        assert_eq!(yyyymmdd(20_773), "20261116");
        assert_eq!(parse_yyyymmdd("20261116"), Some(20_773));
        assert_eq!(yyyymmdd(11_016), "20000229");
        for d in (0..80_000).step_by(37) {
            assert_eq!(parse_yyyymmdd(&yyyymmdd(d)), Some(d));
        }
        assert_eq!(parse_yyyymmdd("20260230"), None);
        assert_eq!(parse_yyyymmdd("2026111x"), None);
        assert_eq!(
            format_ms(20_773 * DAY_MS + 3_723_000),
            "2026-11-16 01:02:03Z"
        );
    }

    #[test]
    fn manual_clock() {
        let c = ManualClock::new(1000);
        c.advance(5);
        assert_eq!((c.now_ms(), c.mono()), (1005, Duration::from_millis(5)));
        c.jump_wall(1);
        assert_eq!((c.now_ms(), c.mono()), (1, Duration::from_millis(5)));
    }
}
