//! A time a person reads: `2026-11-27 14:05` in the machine's own zone,
//! with no zone name, or in UTC with "UTC" after it when the machine's
//! zone cannot be read. Used by the lists and pages that show when
//! something happened or ends (the programs that control a session,
//! tokens, trusted layout files, plugin grants). Anything a program reads
//! (`--json`, logs, the access log, RFC 3339 texts) stays in UTC and does
//! not come here.
//!
//! The zone is a parameter, so that a test never depends on the zone of
//! the machine it runs on: tests use [`ShownZone::of`] with
//! [`Zone::fixed`] or [`Zone::utc`], and [`ShownZone::unread`].

use std::sync::Arc;

pub use crabitty_civil_time::Zone;
use crabitty_civil_time::civil_from_days;

/// The last year shown as a date: a time in a later year is not shown.
const LAST_YEAR: i64 = 9999;

/// The zone a person's times are shown in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShownZone(Option<Arc<Zone>>);

impl ShownZone {
    /// The machine's own zone, read once for the process (on Windows from
    /// the system's time-zone settings, with daylight time); UTC, named,
    /// when it cannot be read.
    #[must_use]
    pub fn machine() -> Self {
        Self(Zone::try_local_shared())
    }

    /// `zone`, shown as the machine's own: without a name.
    #[must_use]
    pub fn of(zone: Zone) -> Self {
        Self(Some(Arc::new(zone)))
    }

    /// No zone could be read: UTC, and the text says so.
    #[must_use]
    pub const fn unread() -> Self {
        Self(None)
    }

    /// `secs` since 1970 as `YYYY-MM-DD HH:MM` in this zone (with ` UTC`
    /// after it for [`ShownZone::unread`]); `None` after year 9999 in
    /// this zone.
    #[must_use]
    pub fn text(&self, secs: u64) -> Option<String> {
        let t = i64::try_from(secs).ok()?;
        let offset = self.0.as_ref().map_or(0, |z| z.offset_at(t));
        let local = t.checked_add(i64::from(offset))?;
        let (days, in_day) = (local.div_euclid(86_400), local.rem_euclid(86_400));
        let (year, month, day) = civil_from_days(days);
        if year > LAST_YEAR {
            return None;
        }
        let named = if self.0.is_some() { "" } else { " UTC" };
        Some(format!(
            "{year:04}-{month:02}-{day:02} {:02}:{:02}{named}",
            in_day / 3600,
            in_day % 3600 / 60
        ))
    }

    /// [`ShownZone::text`] for milliseconds since 1970.
    #[must_use]
    pub fn text_ms(&self, ms: u64) -> Option<String> {
        self.text(ms / 1000)
    }

    /// [`ShownZone::text_ms`], or "an unknown time" after year 9999.
    #[must_use]
    pub fn text_ms_or_unknown(&self, ms: u64) -> String {
        self.text_ms(ms)
            .unwrap_or_else(|| "an unknown time".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOV_27_1405_UTC: u64 = 1_795_788_300;

    #[test]
    fn a_zone_that_was_read_is_shown_without_a_name() {
        let utc = ShownZone::of(Zone::utc());
        assert_eq!(utc.text(NOV_27_1405_UTC).unwrap(), "2026-11-27 14:05");
        let berlin = ShownZone::of(Zone::fixed(3600));
        assert_eq!(berlin.text(NOV_27_1405_UTC).unwrap(), "2026-11-27 15:05");
        let new_york = ShownZone::of(Zone::fixed(-5 * 3600));
        assert_eq!(new_york.text(NOV_27_1405_UTC).unwrap(), "2026-11-27 09:05");
        // Past midnight, and a zone of half hours.
        let kiritimati = ShownZone::of(Zone::fixed(14 * 3600));
        assert_eq!(
            kiritimati.text(NOV_27_1405_UTC).unwrap(),
            "2026-11-28 04:05"
        );
        let delhi = ShownZone::of(Zone::fixed(5 * 3600 + 1800));
        assert_eq!(delhi.text(NOV_27_1405_UTC).unwrap(), "2026-11-27 19:35");
        // A zone with summer time follows its rule.
        let cet = ShownZone::of(Zone::from_posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap());
        assert_eq!(cet.text(NOV_27_1405_UTC).unwrap(), "2026-11-27 15:05");
        assert_eq!(cet.text(1_782_569_100).unwrap(), "2026-06-27 16:05");
    }

    #[test]
    fn a_zone_that_could_not_be_read_falls_back_to_utc_and_says_so() {
        let unread = ShownZone::unread();
        assert_eq!(
            unread.text(NOV_27_1405_UTC).unwrap(),
            "2026-11-27 14:05 UTC"
        );
        assert_eq!(
            unread.text_ms(NOV_27_1405_UTC * 1000 + 999).unwrap(),
            "2026-11-27 14:05 UTC"
        );
    }

    #[test]
    fn the_bounds_are_zero_and_year_9999() {
        let utc = ShownZone::of(Zone::utc());
        assert_eq!(utc.text(0).unwrap(), "1970-01-01 00:00");
        assert_eq!(ShownZone::unread().text(0).unwrap(), "1970-01-01 00:00 UTC");
        // Zero west of UTC is the evening before.
        let west = ShownZone::of(Zone::fixed(-3600));
        assert_eq!(west.text(0).unwrap(), "1969-12-31 23:00");
        let last = 253_402_300_799;
        assert_eq!(utc.text(last).unwrap(), "9999-12-31 23:59");
        assert_eq!(utc.text(last + 1), None);
        // East of UTC the last second of 9999 is already 10000.
        assert_eq!(ShownZone::of(Zone::fixed(3600)).text(last), None);
        assert_eq!(west.text(last + 1).unwrap(), "9999-12-31 23:00");
        assert_eq!(utc.text(u64::MAX), None);
        assert_eq!(utc.text_ms(u64::MAX), None);
        assert_eq!(utc.text_ms_or_unknown(u64::MAX), "an unknown time");
        // Leap days.
        assert_eq!(utc.text(951_782_400).unwrap(), "2000-02-29 00:00");
        assert_eq!(utc.text(4_107_542_400).unwrap(), "2100-03-01 00:00");
    }

    /// Broken, every time a person reads on Windows (the programs that
    /// control a session, tokens, trusted layout files, plugin grants)
    /// would be shown in UTC with "UTC" after it instead of local time.
    #[cfg(windows)]
    #[test]
    fn windows_shows_the_machine_zone() {
        assert_ne!(ShownZone::machine(), ShownZone::unread());
        let shown = ShownZone::machine().text(NOV_27_1405_UTC).unwrap();
        assert!(!shown.ends_with(" UTC"), "{shown}");
    }

    /// A Windows zone (as the system describes it) is shown with its
    /// daylight time, without a name. Broken, a summer time on Windows
    /// would be an hour off.
    #[test]
    fn a_windows_zone_is_shown_in_and_out_of_daylight_time() {
        use crabitty_civil_time::{WindowsDate, WindowsZone};
        let change = |month, week, hour| WindowsDate {
            month,
            day: week,
            hour,
            ..WindowsDate::default()
        };
        let berlin = ShownZone::of(
            Zone::from_windows(&WindowsZone {
                bias: -60,
                standard_bias: 0,
                daylight_bias: -60,
                standard_date: change(10, 5, 3),
                daylight_date: change(3, 5, 2),
                dynamic_daylight_time_disabled: false,
            })
            .unwrap(),
        );
        assert_eq!(berlin.text(NOV_27_1405_UTC).unwrap(), "2026-11-27 15:05");
        assert_eq!(berlin.text(1_782_569_100).unwrap(), "2026-06-27 16:05");
    }
}
