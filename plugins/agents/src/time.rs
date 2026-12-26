//! Timestamps in agent files: RFC 3339 (`2026-11-17T09:30:00.123Z`,
//! `+01:00` offsets) to milliseconds since the Unix epoch. Anything else is
//! `None`; a transcript entry without a time is still shown.

fn num(b: &[u8]) -> Option<u64> {
    if b.is_empty() || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    b.iter().try_fold(0u64, |a, d| {
        a.checked_mul(10)?.checked_add(u64::from(d - b'0'))
    })
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(y: i64, m: u64, d: u64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Milliseconds in a day.
pub const DAY_MS: u64 = 86_400_000;
/// The last time taken from a file (the year 9999): a larger number is
/// no time.
pub const MAX_MS: u64 = 253_402_300_799_999;

/// The calendar month (UTC) of a time, as `YYYYMM` (Howard Hinnant's
/// `civil_from_days`).
pub fn month_of(ms: u64) -> u32 {
    let z = i64::try_from(ms.min(MAX_MS) / DAY_MS).unwrap_or(0) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    u32::try_from(y * 100 + m).unwrap_or(0)
}

/// The first millisecond after the month `yyyymm`; `None` when it names
/// no month from 1970 to 9999.
pub fn month_end_ms(yyyymm: u32) -> Option<u64> {
    let (y, m) = (yyyymm / 100, yyyymm % 100);
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) {
        return None;
    }
    let (y, m) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    u64::try_from(days_from_civil(i64::from(y), u64::from(m), 1))
        .ok()
        .map(|d| d * DAY_MS)
}

/// Parses an RFC 3339 date-time; `None` for anything else or a time
/// before 1970.
pub fn parse_rfc3339(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 20 || b.len() > 64 {
        return None;
    }
    if b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') || b[13] != b':' {
        return None;
    }
    if b[16] != b':' {
        return None;
    }
    let (y, mo, d) = (num(&b[0..4])?, num(&b[5..7])?, num(&b[8..10])?);
    let (h, mi, se) = (num(&b[11..13])?, num(&b[14..16])?, num(&b[17..19])?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut i = 19;
    let mut ms = 0u64;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return None;
        }
        let frac = &b[start..i.min(start + 3)];
        ms = num(frac)? * 10u64.pow(3 - frac.len() as u32);
    }
    let offset_s: i64 = match b.get(i)? {
        b'Z' | b'z' if i + 1 == b.len() => 0,
        sign @ (b'+' | b'-') if i + 6 == b.len() && b[i + 3] == b':' => {
            let oh = num(&b[i + 1..i + 3])? as i64;
            let om = num(&b[i + 4..i + 6])? as i64;
            if oh > 23 || om > 59 {
                return None;
            }
            let o = oh * 3600 + om * 60;
            if *sign == b'+' { o } else { -o }
        }
        _ => return None,
    };
    let days = days_from_civil(y as i64, mo, d);
    let secs = days * 86_400 + (h * 3600 + mi * 60 + se) as i64 - offset_s;
    u64::try_from(secs)
        .ok()
        .and_then(|s| s.checked_mul(1000))
        .and_then(|v| v.checked_add(ms))
}

#[cfg(test)]
mod tests {
    use super::parse_rfc3339 as p;

    #[test]
    fn known_instants() {
        assert_eq!(p("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(p("2026-11-17T09:30:00.123Z"), Some(1_794_907_800_123));
        assert_eq!(p("2026-11-17T10:30:00.123+01:00"), Some(1_794_907_800_123));
        assert_eq!(p("2026-11-17T09:30:00.123456789Z"), Some(1_794_907_800_123));
        assert_eq!(p("2000-02-29T00:00:00Z"), Some(951_782_400_000));
    }

    /// Broken, a run would go into another month's file, or a file would
    /// be removed a month early or late.
    #[test]
    fn months() {
        use super::{MAX_MS, month_end_ms, month_of};
        assert_eq!(month_of(0), 197_001);
        assert_eq!(month_of(p("2026-12-31T23:59:59Z").unwrap()), 202_612);
        assert_eq!(month_of(p("2027-01-01T00:00:00Z").unwrap()), 202_701);
        assert_eq!(month_of(p("2028-02-29T12:00:00Z").unwrap()), 202_802);
        assert_eq!(month_of(p("2028-03-01T00:00:00Z").unwrap()), 202_803);
        assert_eq!(month_of(u64::MAX), 999_912);
        assert_eq!(month_of(MAX_MS), 999_912);
        assert_eq!(month_end_ms(202_612), p("2027-01-01T00:00:00Z"));
        assert_eq!(month_end_ms(202_802), p("2028-03-01T00:00:00Z"));
        for bad in [0, 202_600, 202_613, 196_912, u32::MAX] {
            assert_eq!(month_end_ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn junk_is_none() {
        for s in [
            "",
            "yesterday",
            "2026-13-01T00:00:00Z",
            "2026-11-17T09:30:00",
            "2026-11-17T09:30:00.Z",
            "1969-12-31T23:59:59Z",
            "2026-11-17T09:30:00+0100",
            "99999-11-17T09:30:00Z",
        ] {
            assert_eq!(p(s), None, "{s}");
        }
    }
}
