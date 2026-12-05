//! Civil time without a time-zone crate: RFC 3339 for the envelope's
//! `time` (spec 12.1) and local wall-clock time for rules' `time_window`
//! (spec 13.1).
//!
//! A [`Zone`] answers "what is the UTC offset at this instant". It is
//! built from a fixed offset, a POSIX `TZ` string (as in the `TZ`
//! environment variable and the footer of a TZif file) or a TZif file
//! (RFC 8536, the format of `/etc/localtime` and the zoneinfo database).
//! [`Zone::local`] reads the system's zone: on Unix from `TZ` or
//! `/etc/localtime`, on Windows from `GetDynamicTimeZoneInformation` (the
//! zone's standard and daylight offsets and its rules for changing between
//! them, [`Zone::from_windows`]). [`Zone::try_local`] says when no zone
//! could be read.
//!
//! The notify crate re-exports this crate as its `time` module; the core
//! uses it for the times a person reads, without linking the notify crate
//! (which the core and the Linux launcher never link).

// Denied everywhere but in `windows.rs`, the one call into the system
// (`GetDynamicTimeZoneInformation`), whose blocks carry a `// SAFETY:`
// argument.
#![deny(unsafe_code)]

use std::sync::{Arc, OnceLock};

#[cfg(windows)]
mod windows;

/// Seconds in a day.
const DAY: i64 = 86_400;
/// The last millisecond of year 9999 (the envelope's `time` range).
pub const MAX_TIME_MS: u64 = 253_402_300_799_999;

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant's
/// `days_from_civil`).
#[must_use]
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of a day number (inverse of [`days_from_civil`]).
#[must_use]
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if is_leap(y) => 29,
        _ => 28,
    }
}

/// Day of the week of a day number: 0 Sunday … 6 Saturday.
#[must_use]
pub fn weekday(days: i64) -> u32 {
    (days + 4).rem_euclid(7) as u32
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` for milliseconds since the epoch (clamped to
/// [`MAX_TIME_MS`]).
#[must_use]
pub fn format_rfc3339(ms: u64) -> String {
    let ms = ms.min(MAX_TIME_MS);
    let secs = (ms / 1000) as i64;
    let (y, mo, d) = civil_from_days(secs.div_euclid(DAY));
    let s = secs.rem_euclid(DAY);
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        s / 3600,
        s / 60 % 60,
        s % 60,
        ms % 1000
    )
}

/// Parses an RFC 3339 date-time (`Z` or a numeric offset; 0 to 9
/// fractional digits, kept to the millisecond) into milliseconds since the
/// epoch. Refuses anything before 1970 or after year 9999.
#[must_use]
pub fn parse_rfc3339(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 20 || b.len() > 40 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<u32> {
        let mut v = 0u32;
        for &c in b.get(r)? {
            if !c.is_ascii_digit() {
                return None;
            }
            v = v * 10 + u32::from(c - b'0');
        }
        Some(v)
    };
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (y, mo, d) = (i64::from(num(0..4)?), num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || d == 0 || d > days_in_month(y, mo) || h > 23 || mi > 59 || se > 59
    {
        return None;
    }
    let mut i = 19;
    let mut frac_ms = 0u64;
    if b[i] == b'.' {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            if i - start < 3 {
                frac_ms = frac_ms * 10 + u64::from(b[i] - b'0');
            }
            i += 1;
        }
        let n = i - start;
        if n == 0 || n > 9 {
            return None;
        }
        for _ in n..3 {
            frac_ms *= 10;
        }
    }
    let offset_s: i64 = match b.get(i..)? {
        b"Z" => 0,
        [sign @ (b'+' | b'-'), ..] if b.len() - i == 6 && b[i + 3] == b':' => {
            let (oh, om) = (num(i + 1..i + 3)?, num(i + 4..i + 6)?);
            if oh > 23 || om > 59 {
                return None;
            }
            let o = i64::from(oh * 3600 + om * 60);
            if *sign == b'+' { o } else { -o }
        }
        _ => return None,
    };
    let secs = days_from_civil(y, mo, d) * DAY + i64::from(h * 3600 + mi * 60 + se) - offset_s;
    let ms = u64::try_from(secs).ok()?.checked_mul(1000)? + frac_ms;
    (ms <= MAX_TIME_MS).then_some(ms)
}

/// A rule of a POSIX `TZ` string saying on which day a change happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DayRule {
    /// `Jn`: 1..=365, February 29 never counted.
    Julian1(u16),
    /// `n`: 0..=365, February 29 counted.
    Julian0(u16),
    /// `Mm.w.d`: day `d` (0 Sunday) of week `w` (5 = last) of month `m`.
    Month(u32, u32, u32),
    /// Day `d` of month `m` (a Windows rule given as a date; a day past
    /// the month's end is its last day).
    Date(u32, u32),
}

impl DayRule {
    /// Day number (since the epoch) of this rule's day in year `y`.
    fn day(self, y: i64) -> i64 {
        let jan1 = days_from_civil(y, 1, 1);
        match self {
            Self::Julian1(n) => {
                let n = i64::from(n);
                jan1 + n - 1 + i64::from(is_leap(y) && n >= 60)
            }
            Self::Julian0(n) => jan1 + i64::from(n),
            Self::Month(m, w, d) => {
                let first = days_from_civil(y, m, 1);
                let delta = (i64::from(d) - i64::from(weekday(first))).rem_euclid(7);
                let mut day = first + delta + 7 * (i64::from(w) - 1);
                let last = first + i64::from(days_in_month(y, m)) - 1;
                while day > last {
                    day -= 7;
                }
                day
            }
            Self::Date(m, d) => days_from_civil(y, m, d.min(days_in_month(y, m))),
        }
    }
}

/// A change of offset: its day and its local time in seconds.
type Change = (DayRule, i32);

/// A parsed POSIX `TZ` string.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Posix {
    /// Standard offset east of UTC, seconds.
    std: i32,
    /// Daylight time: its offset east and the start and end rules with
    /// their local times in seconds.
    dst: Option<(i32, Change, Change)>,
}

impl Posix {
    fn parse(s: &str) -> Option<Self> {
        let mut p = PosixParser {
            b: s.as_bytes(),
            i: 0,
        };
        p.name()?;
        let std = -p.offset(24)?;
        if p.done() {
            return Some(Self { std, dst: None });
        }
        p.name()?;
        let dst_off = if p.peek().is_some_and(|c| c != b',') {
            -p.offset(24)?
        } else {
            std + 3600
        };
        let (start, end) = if p.done() {
            // POSIX leaves the default rule to the implementation; this
            // is the common one (United States since 2007).
            (
                (DayRule::Month(3, 2, 0), 7200),
                (DayRule::Month(11, 1, 0), 7200),
            )
        } else {
            p.expect(b',')?;
            let s = p.rule()?;
            p.expect(b',')?;
            let e = p.rule()?;
            (s, e)
        };
        p.done().then_some(Self {
            std,
            dst: Some((dst_off, start, end)),
        })
    }

    fn offset_at(&self, t: i64) -> i32 {
        let Some((dst, (sr, st), (er, et))) = self.dst else {
            return self.std;
        };
        let (y, _, _) = civil_from_days((t + i64::from(self.std)).div_euclid(DAY));
        let start = sr.day(y) * DAY + i64::from(st) - i64::from(self.std);
        let end = er.day(y) * DAY + i64::from(et) - i64::from(dst);
        let in_dst = if start < end {
            start <= t && t < end
        } else {
            !(end <= t && t < start)
        };
        if in_dst { dst } else { self.std }
    }
}

struct PosixParser<'a> {
    b: &'a [u8],
    i: usize,
}

impl PosixParser<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    fn done(&self) -> bool {
        self.i == self.b.len()
    }
    fn expect(&mut self, c: u8) -> Option<()> {
        (self.peek()? == c).then(|| self.i += 1)
    }
    fn name(&mut self) -> Option<()> {
        let start = self.i;
        if self.peek()? == b'<' {
            self.i += 1;
            while self.peek()? != b'>' {
                let c = self.peek()?;
                if !(c.is_ascii_alphanumeric() || c == b'+' || c == b'-') {
                    return None;
                }
                self.i += 1;
            }
            self.i += 1;
            return (self.i - start >= 5).then_some(());
        }
        while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
            self.i += 1;
        }
        (self.i - start >= 3).then_some(())
    }
    fn number(&mut self, max: u32) -> Option<u32> {
        let start = self.i;
        let mut v = 0u32;
        while let Some(c) = self.peek().filter(u8::is_ascii_digit) {
            v = v.checked_mul(10)? + u32::from(c - b'0');
            self.i += 1;
            if self.i - start > 3 {
                return None;
            }
        }
        (self.i > start && v <= max).then_some(v)
    }
    /// `[+-]hh[:mm[:ss]]` in seconds (west-positive as written).
    fn offset(&mut self, max_h: u32) -> Option<i32> {
        let neg = match self.peek()? {
            b'+' => {
                self.i += 1;
                false
            }
            b'-' => {
                self.i += 1;
                true
            }
            _ => false,
        };
        let mut v = self.number(max_h)? * 3600;
        for mul in [60, 1] {
            if self.peek() == Some(b':') {
                self.i += 1;
                v += self.number(59)? * mul;
            } else {
                break;
            }
        }
        let v = v as i32;
        Some(if neg { -v } else { v })
    }
    fn rule(&mut self) -> Option<Change> {
        let d = match self.peek()? {
            b'J' => {
                self.i += 1;
                let n = self.number(365)?;
                (n >= 1).then_some(DayRule::Julian1(n as u16))?
            }
            b'M' => {
                self.i += 1;
                let m = self.number(12)?;
                self.expect(b'.')?;
                let w = self.number(5)?;
                self.expect(b'.')?;
                let d = self.number(6)?;
                (m >= 1 && w >= 1).then_some(DayRule::Month(m, w, d))?
            }
            _ => DayRule::Julian0(self.number(365)? as u16),
        };
        let t = if self.peek() == Some(b'/') {
            self.i += 1;
            self.offset(167)?
        } else {
            7200
        };
        Some((d, t))
    }
}

/// A date of a Windows time-zone rule (the fields of `SYSTEMTIME` that
/// `GetDynamicTimeZoneInformation` fills). With `year` 0 the rule recurs:
/// `day` is the week of `month` (1 to 4, 5 the last) and `day_of_week` the
/// day in it (0 Sunday); otherwise `day` is the day of the month. `month`
/// 0 means the zone has no daylight time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WindowsDate {
    /// 0 for a rule that recurs every year, else the year it is for.
    pub year: u16,
    /// 1 to 12; 0 when the zone has no daylight time.
    pub month: u16,
    /// 0 (Sunday) to 6, for a recurring rule.
    pub day_of_week: u16,
    /// The week of the month (1 to 5, 5 the last) for a recurring rule,
    /// else the day of the month.
    pub day: u16,
    /// Local hour of the change.
    pub hour: u16,
    /// Local minute of the change.
    pub minute: u16,
    /// Local second of the change.
    pub second: u16,
}

/// What Windows says of the machine's zone (`DYNAMIC_TIME_ZONE_INFORMATION`).
/// Biases are minutes west of UTC, as Windows gives them: UTC is local
/// time plus `bias` plus `standard_bias` (or `daylight_bias` in daylight
/// time).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WindowsZone {
    /// Minutes west of UTC.
    pub bias: i32,
    /// Added to `bias` in standard time (usually 0).
    pub standard_bias: i32,
    /// Added to `bias` in daylight time (usually -60).
    pub daylight_bias: i32,
    /// When daylight time ends, in local daylight time.
    pub standard_date: WindowsDate,
    /// When daylight time starts, in local standard time.
    pub daylight_date: WindowsDate,
    /// "Adjust for daylight saving time automatically" is off: standard
    /// time all year.
    pub dynamic_daylight_time_disabled: bool,
}

/// A change of a Windows rule as a POSIX one; none when the date is not a
/// valid rule.
fn windows_change(d: &WindowsDate) -> Option<Change> {
    if !(1..=12).contains(&d.month) || d.hour > 23 || d.minute > 59 || d.second > 59 {
        return None;
    }
    let rule = if d.year == 0 {
        if !(1..=5).contains(&d.day) || d.day_of_week > 6 {
            return None;
        }
        DayRule::Month(
            u32::from(d.month),
            u32::from(d.day),
            u32::from(d.day_of_week),
        )
    } else {
        if !(1..=31).contains(&d.day) {
            return None;
        }
        DayRule::Date(u32::from(d.month), u32::from(d.day))
    };
    let t = i32::from(d.hour) * 3600 + i32::from(d.minute) * 60 + i32::from(d.second);
    Some((rule, t))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ZoneKind {
    Fixed(i32),
    Posix(Posix),
    Table {
        /// Offset before the first transition.
        initial: i32,
        /// (UTC second of the transition, offset from then on), ascending.
        transitions: Vec<(i64, i32)>,
        /// Rule for instants after the last transition.
        tail: Option<Posix>,
    },
}

/// A time zone: the UTC offset at any instant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zone(ZoneKind);

/// Most transitions read from a TZif file (the zoneinfo database has a
/// few hundred per zone).
const TZIF_MAX_TRANSITIONS: usize = 4096;
/// Largest TZif file read.
const TZIF_MAX_BYTES: usize = 256 << 10;

impl Zone {
    /// UTC.
    #[must_use]
    pub fn utc() -> Self {
        Self(ZoneKind::Fixed(0))
    }

    /// A fixed offset east of UTC, in seconds (clamped to ±26 h).
    #[must_use]
    pub fn fixed(offset_s: i32) -> Self {
        Self(ZoneKind::Fixed(offset_s.clamp(-26 * 3600, 26 * 3600)))
    }

    /// A POSIX `TZ` string such as `CET-1CEST,M3.5.0,M10.5.0/3`.
    #[must_use]
    pub fn from_posix(s: &str) -> Option<Self> {
        Posix::parse(s).map(|p| Self(ZoneKind::Posix(p)))
    }

    /// A Windows zone ([`WindowsZone`], what `GetDynamicTimeZoneInformation`
    /// gives): its standard offset, and its daylight offset with the rules
    /// of when it starts and ends (a rule given for one year is used for
    /// every year). Standard time all year when the zone has no daylight
    /// time, when automatic daylight time is turned off, or when its rules
    /// are not valid ones. None when an offset is beyond ±26 hours.
    #[must_use]
    pub fn from_windows(z: &WindowsZone) -> Option<Self> {
        let offset = |extra: i32| -> Option<i32> {
            let east = z.bias.checked_add(extra)?.checked_mul(-60)?;
            (-26 * 3600..=26 * 3600).contains(&east).then_some(east)
        };
        let std = offset(z.standard_bias)?;
        if z.dynamic_daylight_time_disabled
            || z.daylight_date.month == 0
            || z.standard_date.month == 0
        {
            return Some(Self(ZoneKind::Fixed(std)));
        }
        let rules = offset(z.daylight_bias)
            .zip(windows_change(&z.daylight_date))
            .zip(windows_change(&z.standard_date));
        Some(Self(match rules {
            Some(((dst, start), end)) if dst != std => ZoneKind::Posix(Posix {
                std,
                dst: Some((dst, start, end)),
            }),
            _ => ZoneKind::Fixed(std),
        }))
    }

    /// A TZif file (RFC 8536, versions 1 to 4).
    #[must_use]
    pub fn from_tzif(b: &[u8]) -> Option<Self> {
        if b.len() > TZIF_MAX_BYTES {
            return None;
        }
        let hdr = |at: usize| -> Option<(u8, [usize; 6])> {
            let h = b.get(at..at + 44)?;
            if &h[..4] != b"TZif" {
                return None;
            }
            let mut c = [0usize; 6];
            for (k, v) in c.iter_mut().enumerate() {
                let o = 20 + 4 * k;
                *v = u32::from_be_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]) as usize;
            }
            Some((h[4], c))
        };
        let block_len = |c: &[usize; 6], tsize: usize| -> Option<usize> {
            let [isut, isstd, leap, time, typ, chr] = *c;
            if time > TZIF_MAX_TRANSITIONS || typ == 0 || typ > 256 || leap > 1000 {
                return None;
            }
            Some(time * tsize + time + typ * 6 + chr + leap * (tsize + 4) + isstd + isut)
        };
        let (version, c1) = hdr(0)?;
        let mut at = 44;
        let (c, tsize) = if version >= b'2' {
            at += block_len(&c1, 4)?;
            let (_, c2) = hdr(at)?;
            at += 44;
            (c2, 8)
        } else {
            (c1, 4)
        };
        let [_, _, _, timecnt, typecnt, _] = c;
        let data = b.get(at..at + block_len(&c, tsize)?)?;
        let times = &data[..timecnt * tsize];
        let idx = &data[timecnt * tsize..timecnt * (tsize + 1)];
        let types = &data[timecnt * (tsize + 1)..timecnt * (tsize + 1) + typecnt * 6];
        let offset_of = |i: usize| -> Option<i32> {
            let t = types.get(i * 6..i * 6 + 4)?;
            let o = i32::from_be_bytes([t[0], t[1], t[2], t[3]]);
            (-26 * 3600..=26 * 3600).contains(&o).then_some(o)
        };
        let mut transitions = Vec::with_capacity(timecnt);
        for k in 0..timecnt {
            let t = &times[k * tsize..(k + 1) * tsize];
            let at = if tsize == 8 {
                i64::from_be_bytes([t[0], t[1], t[2], t[3], t[4], t[5], t[6], t[7]])
            } else {
                i64::from(i32::from_be_bytes([t[0], t[1], t[2], t[3]]))
            };
            if transitions.last().is_some_and(|&(p, _)| p >= at) {
                return None;
            }
            transitions.push((at, offset_of(usize::from(idx[k]))?));
        }
        let mut tail = None;
        if tsize == 8 {
            let rest = &b[at + data.len()..];
            if let Some(r) = rest.strip_prefix(b"\n")
                && let Some(end) = r.iter().position(|&c| c == b'\n')
                && end > 0
            {
                tail = Posix::parse(std::str::from_utf8(&r[..end]).ok()?);
            }
        }
        Some(Self(ZoneKind::Table {
            initial: offset_of(0)?,
            transitions,
            tail,
        }))
    }

    /// The system's local zone. Unix: `TZ` (a POSIX string, a zone name
    /// under `/usr/share/zoneinfo` or an absolute path), else
    /// `/etc/localtime`. Windows: `GetDynamicTimeZoneInformation`
    /// ([`Zone::from_windows`]). Else UTC.
    #[must_use]
    pub fn local() -> Self {
        Self::try_local().unwrap_or_else(Self::utc)
    }

    /// [`Zone::local`], or `None` when no zone could be read, so that a
    /// caller can say the time it shows is UTC.
    #[must_use]
    pub fn try_local() -> Option<Self> {
        #[cfg(windows)]
        {
            windows::machine_zone().and_then(|z| Self::from_windows(&z))
        }
        #[cfg(not(windows))]
        {
            Self::try_local_unix()
        }
    }

    /// [`Zone::try_local`] outside Windows.
    #[cfg(not(windows))]
    fn try_local_unix() -> Option<Self> {
        #[cfg(unix)]
        {
            let read =
                |p: &std::path::Path| std::fs::read(p).ok().and_then(|b| Self::from_tzif(&b));
            if let Ok(tz) = std::env::var("TZ")
                && !tz.is_empty()
            {
                let tz = tz.strip_prefix(':').unwrap_or(&tz);
                if let Some(z) = Self::from_posix(tz) {
                    return Some(z);
                }
                let path = if tz.starts_with('/') {
                    std::path::PathBuf::from(tz)
                } else {
                    std::path::Path::new("/usr/share/zoneinfo").join(tz)
                };
                if !tz.split('/').any(|c| c == "..")
                    && let Some(z) = read(&path)
                {
                    return Some(z);
                }
            }
            if let Some(z) = read(std::path::Path::new("/etc/localtime")) {
                return Some(z);
            }
        }
        None
    }

    /// The process-wide local zone, read once.
    #[must_use]
    pub fn local_shared() -> Arc<Self> {
        static LOCAL: OnceLock<Arc<Zone>> = OnceLock::new();
        LOCAL.get_or_init(|| Arc::new(Self::local())).clone()
    }

    /// [`Zone::try_local`] for the whole process, read once.
    #[must_use]
    pub fn try_local_shared() -> Option<Arc<Self>> {
        static LOCAL: OnceLock<Option<Arc<Zone>>> = OnceLock::new();
        LOCAL
            .get_or_init(|| Self::try_local().map(Arc::new))
            .clone()
    }

    /// Offset east of UTC in seconds at the UTC instant `t` (seconds).
    #[must_use]
    pub fn offset_at(&self, t: i64) -> i32 {
        match &self.0 {
            ZoneKind::Fixed(o) => *o,
            ZoneKind::Posix(p) => p.offset_at(t),
            ZoneKind::Table {
                initial,
                transitions,
                tail,
            } => match transitions.partition_point(|&(at, _)| at <= t) {
                0 => *initial,
                n if n == transitions.len() => tail
                    .as_ref()
                    .map_or(transitions[n - 1].1, |p| p.offset_at(t)),
                n => transitions[n - 1].1,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for d in [-800_000, -1, 0, 1, 59, 60, 365, 10_957, 20_773, 2_932_896] {
            let (y, m, dd) = civil_from_days(d);
            assert_eq!(days_from_civil(y, m, dd), d);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(weekday(0), 4);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
    }

    #[test]
    fn rfc3339() {
        let ms = parse_rfc3339("2026-11-16T14:03:07.412Z").unwrap();
        assert_eq!(format_rfc3339(ms), "2026-11-16T14:03:07.412Z");
        assert_eq!(parse_rfc3339("2026-11-16T15:03:07.4123+01:00"), Some(ms));
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("9999-12-31T23:59:59.999Z"), Some(MAX_TIME_MS));
        for bad in [
            "",
            "1969-12-31T23:59:59Z",
            "2026-02-29T00:00:00Z",
            "2026-11-16 14:03:07Z",
            "2026-11-16T24:00:00Z",
            "2026-11-16T14:03:07.Z",
            "2026-11-16T14:03:07.1234567890Z",
            "2026-11-16T14:03:07+0100",
            "2026-11-16T14:03:07z",
            "+026-11-16T14:03:07Z",
            "2026-11-16T14:03:07Zjunk",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
        }
        assert_eq!(format_rfc3339(u64::MAX), "9999-12-31T23:59:59.999Z");
    }

    #[test]
    fn posix_rules() {
        let z = Zone::from_posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        let at = |y: i64, m: u32, d: u32, h: i64, mi: i64| {
            days_from_civil(y, m, d) * DAY + h * 3600 + mi * 60
        };
        // 2026: DST from 29 March 01:00 UTC to 25 October 01:00 UTC.
        assert_eq!(z.offset_at(at(2026, 3, 29, 0, 59)), 3600);
        assert_eq!(z.offset_at(at(2026, 3, 29, 1, 0)), 7200);
        assert_eq!(z.offset_at(at(2026, 10, 25, 0, 59)), 7200);
        assert_eq!(z.offset_at(at(2026, 10, 25, 1, 0)), 3600);
        let ny = Zone::from_posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
        // 8 March 2026 02:00 EST = 07:00 UTC.
        assert_eq!(ny.offset_at(at(2026, 3, 8, 6, 59)), -5 * 3600);
        assert_eq!(ny.offset_at(at(2026, 3, 8, 7, 0)), -4 * 3600);
        // No rules: the common default ones.
        assert_eq!(Zone::from_posix("EST5EDT"), Some(ny));
        // Southern hemisphere: DST across the new year.
        let syd = Zone::from_posix("AEST-10AEDT,M10.1.0,M4.1.0/3").unwrap();
        assert_eq!(syd.offset_at(at(2026, 1, 15, 0, 0)), 11 * 3600);
        assert_eq!(syd.offset_at(at(2026, 6, 15, 0, 0)), 10 * 3600);
        let q = Zone::from_posix("<+0330>-3:30").unwrap();
        assert_eq!(q.offset_at(0), 3 * 3600 + 1800);
        for bad in [
            "",
            "X1",
            "CET",
            "CET-1CEST,M3.5.0",
            "CET-1CEST,M13.5.0,M10.5.0",
            "UTC0ju",
            "UTC0JUNK,M3",
        ] {
            assert_eq!(Zone::from_posix(bad), None, "{bad}");
        }
    }

    /// A recurring Windows rule: `week` of `month`, on `dow`, at `hour`.
    fn rule(month: u16, week: u16, dow: u16, hour: u16) -> WindowsDate {
        WindowsDate {
            month,
            day: week,
            day_of_week: dow,
            hour,
            ..WindowsDate::default()
        }
    }

    /// Central Europe as Windows describes it ("W. Europe Standard Time").
    fn windows_berlin() -> WindowsZone {
        WindowsZone {
            bias: -60,
            standard_bias: 0,
            daylight_bias: -60,
            standard_date: rule(10, 5, 0, 3),
            daylight_date: rule(3, 5, 0, 2),
            dynamic_daylight_time_disabled: false,
        }
    }

    fn utc_at(y: i64, m: u32, d: u32, h: i64, mi: i64) -> i64 {
        days_from_civil(y, m, d) * DAY + h * 3600 + mi * 60
    }

    /// Broken, a Windows machine would show times an hour off in summer
    /// (or in winter), change at the wrong instant, or get the sign of
    /// Windows' minutes-west bias backwards.
    #[test]
    fn windows_zone_in_and_out_of_daylight_time() {
        let z = Zone::from_windows(&windows_berlin()).unwrap();
        let cet = Zone::from_posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        for t in [
            utc_at(2026, 1, 15, 12, 0),
            utc_at(2026, 3, 29, 0, 59),
            utc_at(2026, 3, 29, 1, 0),
            utc_at(2026, 7, 1, 12, 0),
            utc_at(2026, 10, 25, 0, 59),
            utc_at(2026, 10, 25, 1, 0),
            utc_at(2027, 3, 28, 1, 0),
        ] {
            assert_eq!(z.offset_at(t), cet.offset_at(t), "{t}");
        }
        assert_eq!(z.offset_at(utc_at(2026, 3, 29, 0, 59)), 3600);
        assert_eq!(z.offset_at(utc_at(2026, 3, 29, 1, 0)), 7200);
        assert_eq!(z.offset_at(utc_at(2026, 10, 25, 0, 59)), 7200);
        assert_eq!(z.offset_at(utc_at(2026, 10, 25, 1, 0)), 3600);

        // "Eastern Standard Time": west of UTC, second Sunday of March to
        // first Sunday of November.
        let ny = Zone::from_windows(&WindowsZone {
            bias: 300,
            standard_bias: 0,
            daylight_bias: -60,
            standard_date: rule(11, 1, 0, 2),
            daylight_date: rule(3, 2, 0, 2),
            dynamic_daylight_time_disabled: false,
        })
        .unwrap();
        assert_eq!(ny.offset_at(utc_at(2026, 3, 8, 6, 59)), -5 * 3600);
        assert_eq!(ny.offset_at(utc_at(2026, 3, 8, 7, 0)), -4 * 3600);
        assert_eq!(ny.offset_at(utc_at(2026, 11, 1, 5, 59)), -4 * 3600);
        assert_eq!(ny.offset_at(utc_at(2026, 11, 1, 6, 0)), -5 * 3600);

        // "AUS Eastern Standard Time": daylight time across the new year.
        let syd = Zone::from_windows(&WindowsZone {
            bias: -600,
            standard_bias: 0,
            daylight_bias: -60,
            standard_date: rule(4, 1, 0, 3),
            daylight_date: rule(10, 1, 0, 2),
            dynamic_daylight_time_disabled: false,
        })
        .unwrap();
        assert_eq!(syd.offset_at(utc_at(2026, 1, 15, 0, 0)), 11 * 3600);
        assert_eq!(syd.offset_at(utc_at(2026, 6, 15, 0, 0)), 10 * 3600);
    }

    /// Broken, a zone without daylight time, or a machine with automatic
    /// daylight time turned off, would still jump an hour twice a year;
    /// a rule given as a date would be ignored; an absurd bias would be
    /// shown.
    #[test]
    fn windows_zone_without_daylight_time_dates_and_absurd_values() {
        let july = utc_at(2026, 7, 1, 12, 0);
        let off = WindowsZone {
            dynamic_daylight_time_disabled: true,
            ..windows_berlin()
        };
        assert_eq!(Zone::from_windows(&off).unwrap().offset_at(july), 3600);
        // "India Standard Time": no daylight dates at all.
        let india = WindowsZone {
            bias: -330,
            ..WindowsZone::default()
        };
        assert_eq!(Zone::from_windows(&india), Some(Zone::fixed(19_800)));
        // Rules given as dates of one year.
        let dated = WindowsZone {
            standard_date: WindowsDate {
                year: 2026,
                day: 25,
                ..rule(10, 0, 0, 3)
            },
            daylight_date: WindowsDate {
                year: 2026,
                day: 29,
                ..rule(3, 0, 0, 2)
            },
            ..windows_berlin()
        };
        let z = Zone::from_windows(&dated).unwrap();
        assert_eq!(z.offset_at(utc_at(2026, 3, 29, 0, 59)), 3600);
        assert_eq!(z.offset_at(utc_at(2026, 3, 29, 1, 0)), 7200);
        assert_eq!(z.offset_at(utc_at(2026, 10, 25, 1, 0)), 3600);
        // A rule that is not one: standard time all year.
        let broken = WindowsZone {
            daylight_date: rule(13, 5, 0, 2),
            ..windows_berlin()
        };
        assert_eq!(Zone::from_windows(&broken), Some(Zone::fixed(3600)));
        // Offsets beyond 26 hours, or overflowing: no zone.
        for bias in [27 * 60, -27 * 60, i32::MAX, i32::MIN] {
            let z = WindowsZone {
                bias,
                ..WindowsZone::default()
            };
            assert_eq!(Zone::from_windows(&z), None, "{bias}");
        }
    }

    /// Broken, a Windows machine would show its times in UTC with "UTC"
    /// after them instead of its own local time.
    #[cfg(windows)]
    #[test]
    fn windows_reads_the_machine_zone() {
        assert!(Zone::try_local().is_some());
    }

    /// A version-2 TZif file built by hand: one transition and a footer.
    fn tzif() -> Vec<u8> {
        let mut b = Vec::new();
        let header = |b: &mut Vec<u8>, v: u8, time: u32, typ: u32, chr: u32| {
            b.extend_from_slice(b"TZif");
            b.push(v);
            b.extend_from_slice(&[0; 15]);
            for c in [0, 0, 0, time, typ, chr] {
                b.extend_from_slice(&c.to_be_bytes());
            }
        };
        header(&mut b, b'2', 0, 1, 4);
        b.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        b.extend_from_slice(b"UTC\0");
        header(&mut b, b'2', 1, 2, 8);
        b.extend_from_slice(&1_000_000i64.to_be_bytes());
        b.push(1);
        b.extend_from_slice(&0i32.to_be_bytes());
        b.extend_from_slice(&[0, 0]);
        b.extend_from_slice(&3600i32.to_be_bytes());
        b.extend_from_slice(&[0, 4]);
        b.extend_from_slice(b"UTC\0CET\0");
        b.extend_from_slice(b"\nCET-1CEST,M3.5.0,M10.5.0/3\n");
        b
    }

    #[test]
    fn tzif_file() {
        let z = Zone::from_tzif(&tzif()).unwrap();
        assert_eq!(z.offset_at(0), 0);
        assert_eq!(z.offset_at(1_000_000), 3600);
        let july_2026 = days_from_civil(2026, 7, 1) * DAY;
        assert_eq!(z.offset_at(july_2026), 7200);
        let t = tzif();
        for cut in 0..t.len() - 30 {
            let _ = Zone::from_tzif(&t[..cut]);
        }
        assert!(Zone::from_tzif(b"TZif").is_none());
        let _ = Zone::local();
    }
}
