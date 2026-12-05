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

/// `YYYY-MM-DD HH:MM:SS UTC` of a wall-clock time (details and exports).
pub fn format_utc(ms: u64) -> String {
    let (y, mo, d) = civil(day_of(ms));
    let s = (ms % DAY_MS) / 1000;
    format!(
        "{y:04}-{mo:02}-{d:02} {:02}:{:02}:{:02} UTC",
        s / 3600,
        (s / 60) % 60,
        s % 60
    )
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Times as a person reads them: local time when the zone is known (the
/// sandbox lets this plugin read `/etc/localtime`; the host passes no `TZ`),
/// else UTC labelled as such.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalTime {
    zone: Option<crabitty_notify::Zone>,
}

impl LocalTime {
    /// The system's zone, or UTC when it cannot be read.
    pub fn system() -> Self {
        #[cfg(unix)]
        {
            let zone = std::fs::read("/etc/localtime")
                .ok()
                .and_then(|b| crabitty_notify::Zone::from_tzif(&b));
            Self { zone }
        }
        // Windows: the system's time-zone settings, with daylight time.
        #[cfg(not(unix))]
        {
            Self {
                zone: crabitty_notify::Zone::try_local(),
            }
        }
    }

    /// Zone unknown: UTC, labelled.
    pub fn unknown() -> Self {
        Self { zone: None }
    }

    /// A fixed offset east of UTC (tests).
    pub fn fixed(offset_s: i32) -> Self {
        Self {
            zone: Some(crabitty_notify::Zone::fixed(offset_s)),
        }
    }

    /// Whether times are local (else UTC).
    pub fn known(&self) -> bool {
        self.zone.is_some()
    }

    fn offset_ms(&self, utc_ms: u64) -> i64 {
        self.zone
            .as_ref()
            .map_or(0, |z| i64::from(z.offset_at((utc_ms / 1000) as i64)) * 1000)
    }

    /// The wall-clock reading (ms) in this zone at `utc_ms`.
    fn wall(&self, utc_ms: u64) -> u64 {
        (utc_ms as i64 + self.offset_ms(utc_ms)).max(0) as u64
    }

    fn suffix(&self) -> &'static str {
        if self.known() { "" } else { " UTC" }
    }

    /// `13:12` today, `19 Nov 13:12` this year, `19 Nov 2025 13:12` before.
    pub fn short(&self, t: u64, now: u64) -> String {
        let w = self.wall(t);
        let n = self.wall(now);
        let m = (w % DAY_MS) / 60_000;
        let hm = format!("{:02}:{:02}", m / 60, m % 60);
        let (y, mo, d) = civil(day_of(w));
        let (ny, _, _) = civil(day_of(n));
        let s = if day_of(w) == day_of(n) {
            hm
        } else if y == ny {
            format!("{d} {} {hm}", MONTHS[(mo - 1) as usize % 12])
        } else {
            format!("{d} {} {y} {hm}", MONTHS[(mo - 1) as usize % 12])
        };
        format!("{s}{}", self.suffix())
    }

    /// `13:40` when `t` is on the same day as `since`, else as [`Self::short`].
    pub fn short_after(&self, t: u64, since: u64, now: u64) -> String {
        if day_of(self.wall(t)) == day_of(self.wall(since)) {
            let m = (self.wall(t) % DAY_MS) / 60_000;
            format!("{:02}:{:02}{}", m / 60, m % 60, self.suffix())
        } else {
            self.short(t, now)
        }
    }

    /// A day heading: `Today`, `Yesterday`, else `19 Nov 2026`.
    pub fn day(&self, t: u64, now: u64) -> String {
        let d = day_of(self.wall(t));
        let n = day_of(self.wall(now));
        let s = if d == n {
            "Today".to_owned()
        } else if d + 1 == n {
            "Yesterday".to_owned()
        } else {
            let (y, mo, dd) = civil(d);
            format!("{dd} {} {y}", MONTHS[(mo - 1) as usize % 12])
        };
        if self.known() {
            s
        } else {
            format!("{s} (UTC)")
        }
    }

    /// `20 Nov 2026 13:12:31`, local (details).
    pub fn full(&self, t: u64) -> String {
        let w = self.wall(t);
        let (y, mo, d) = civil(day_of(w));
        let s = (w % DAY_MS) / 1000;
        format!(
            "{d} {} {y} {:02}:{:02}:{:02}{}",
            MONTHS[(mo - 1) as usize % 12],
            s / 3600,
            (s / 60) % 60,
            s % 60,
            self.suffix()
        )
    }

    /// `20 Nov 2026`, local (a date in a sentence).
    pub fn date(&self, t: u64) -> String {
        let (y, mo, d) = civil(day_of(self.wall(t)));
        format!(
            "{d} {} {y}{}",
            MONTHS[(mo - 1) as usize % 12],
            self.suffix()
        )
    }

    /// `YYYY-MM-DD HH:MM` in this zone (the filter form).
    pub fn input(&self, t: u64) -> String {
        let w = self.wall(t);
        let (y, mo, d) = civil(day_of(w));
        let m = (w % DAY_MS) / 60_000;
        format!("{y:04}-{mo:02}-{d:02} {:02}:{:02}", m / 60, m % 60)
    }

    /// The UTC instant of a wall-clock reading in this zone.
    pub fn to_utc(&self, wall_ms: u64) -> u64 {
        let first = (wall_ms as i64 - self.offset_ms(wall_ms)).max(0) as u64;
        (wall_ms as i64 - self.offset_ms(first)).max(0) as u64
    }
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
            format_utc(20_773 * DAY_MS + 3_723_000),
            "2026-11-16 01:02:03 UTC"
        );
    }

    #[test]
    fn local_times() {
        // 2026-11-16 23:30 UTC is 2026-11-17 00:30 at UTC+1.
        let t = 20_773 * DAY_MS + 23 * 3_600_000 + 30 * 60_000;
        let now = t + 3_600_000;
        let cet = LocalTime::fixed(3600);
        assert_eq!(cet.short(t, now), "00:30");
        assert_eq!(cet.day(t, now), "Today");
        assert_eq!(cet.day(t, now + DAY_MS), "Yesterday");
        assert_eq!(cet.day(t, now + 3 * DAY_MS), "17 Nov 2026");
        assert_eq!(cet.short(t, now + 3 * DAY_MS), "17 Nov 00:30");
        assert_eq!(cet.short(t, now + 400 * DAY_MS), "17 Nov 2026 00:30");
        assert_eq!(cet.full(t), "17 Nov 2026 00:30:00");
        assert_eq!(cet.input(t), "2026-11-17 00:30");
        assert_eq!(cet.to_utc(t + 3_600_000), t);
        let utc = LocalTime::unknown();
        assert_eq!(utc.short(t, t), "23:30 UTC");
        assert_eq!(utc.day(t, t), "Today (UTC)");
        assert_eq!(utc.short_after(t + 60_000, t, t), "23:31 UTC");
        assert_eq!(utc.to_utc(t), t);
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
