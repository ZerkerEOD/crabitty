//! Wheel acceleration (`mouse.scroll_acceleration`): how much farther a
//! notch of the mouse wheel goes when the wheel turns quickly.
//!
//! [`WheelPace`] keeps how fast the notches have been coming, smoothed
//! over the last few, and turns it into a factor for the next notch. It
//! has no clock of its own: the caller gives the time of each event, so a
//! test gives its own times. Only the wheel is paced; a touchpad already
//! moves as far as the fingers do and is never accelerated here.
//!
//! The rule: a pause of more than [`PAUSE`] or a change of direction
//! starts again from nothing, and that notch is not multiplied. Otherwise
//! the pace is [`KEEP`] of the old pace plus the rest of the notches per
//! second since the last event (the time held at least [`MIN_GAP`], the
//! rate at most [`RATE_CAP`]). Up
//! to [`SLOW`] notches a second nothing changes; from there the factor
//! rises in a straight line to the most allowed at [`FAST`] notches a
//! second, and stays there above it.

use std::time::{Duration, Instant};

/// A pause longer than this ends a turn of the wheel: the next notch
/// starts from nothing, as when you stop and start scrolling again.
const PAUSE: Duration = Duration::from_millis(250);

/// The shortest time counted between two events: notches that arrive
/// together (or with a clock that did not move) feel like a very fast turn,
/// not an endless one.
const MIN_GAP: f64 = 0.004;

/// How much of the old pace is kept at each notch: a single quick flick
/// does not jump straight to the fastest speed.
const KEEP: f64 = 0.6;

/// Notches a second up to which the wheel moves as without acceleration:
/// turning it at an ordinary reading pace feels exactly as before.
const SLOW: f64 = 6.0;

/// Notches a second from which a notch goes the farthest allowed: spinning
/// the wheel hard crosses long output quickly.
const FAST: f64 = 30.0;

/// The fastest turn one event counts as, in notches a second: twice
/// [`FAST`]. One very short gap (two notches handled together, or many
/// notches in one event) then cannot take the wheel from rest to the
/// farthest distance; it takes a second quick notch.
const RATE_CAP: f64 = 2.0 * FAST;

/// How fast the wheel has been turning (see the module).
#[derive(Clone, Debug, Default)]
pub(super) struct WheelPace {
    /// When the last notch came, and whether it went up (positive).
    last: Option<(Instant, bool)>,
    /// Notches a second, smoothed; 0 after a pause or a change of direction.
    pace: f64,
}

impl WheelPace {
    /// The factor for `notches` wheel notches at `now` (their sign is the
    /// direction), with `max` the most a notch may be multiplied by
    /// (`mouse.scroll_acceleration`; at most 1 means off). Always at least
    /// 1 and at most `max`, and finite whatever comes in.
    pub(super) fn factor(&mut self, now: Instant, notches: f64, max: f64) -> f64 {
        if !notches.is_finite() || notches == 0.0 {
            return 1.0;
        }
        let up = notches > 0.0;
        let gap = match self.last {
            Some((at, was_up)) if was_up == up => match now.checked_duration_since(at) {
                Some(d) if d > PAUSE => None,
                Some(d) => Some(d.as_secs_f64().max(MIN_GAP)),
                // The clock went backwards: as fast as is counted.
                None => Some(MIN_GAP),
            },
            _ => None,
        };
        self.last = Some((now, up));
        // Off: nothing is remembered but the time and the direction, so a
        // switch to on starts from nothing.
        let on = max.is_finite() && max > 1.0;
        let Some(gap) = gap.filter(|_| on) else {
            self.pace = 0.0;
            return 1.0;
        };
        let rate = (notches.abs() / gap).min(RATE_CAP);
        self.pace = (KEEP * self.pace + (1.0 - KEEP) * rate).clamp(0.0, RATE_CAP);
        if self.pace <= SLOW {
            return 1.0;
        }
        // Finite: the pace is at most `RATE_CAP` and `max` is finite.
        let f = 1.0 + (max - 1.0) * ((self.pace - SLOW) / (FAST - SLOW));
        f.clamp(1.0, max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Notches of one step each, `every` apart, from `start`; the factor of
    /// each.
    fn turn(p: &mut WheelPace, start: Instant, every: Duration, n: u32, max: f64) -> Vec<f64> {
        (0..n)
            .map(|i| p.factor(start + every * i, 1.0, max))
            .collect()
    }

    #[test]
    fn slow_notches_are_never_multiplied() {
        // Broken, this shows a wheel turned at a reading pace (5 notches a
        // second) that already scrolls farther than without acceleration.
        let mut p = WheelPace::default();
        let f = turn(&mut p, Instant::now(), Duration::from_millis(200), 50, 10.0);
        assert!(f.iter().all(|&x| x == 1.0), "{f:?}");
    }

    #[test]
    fn fast_notches_reach_the_most_allowed() {
        // Broken, this shows a wheel spun hard (40 notches a second) that
        // never goes as far as the setting allows, or goes farther.
        let mut p = WheelPace::default();
        let f = turn(&mut p, Instant::now(), Duration::from_millis(25), 20, 4.0);
        assert_eq!(f[0], 1.0, "the first notch of a turn");
        assert_eq!(*f.last().unwrap(), 4.0, "{f:?}");
        assert!(f.iter().all(|&x| (1.0..=4.0).contains(&x)), "{f:?}");
        // It rises, it does not jump.
        assert!(f[1] < 4.0, "{f:?}");
    }

    #[test]
    fn a_middle_pace_gives_a_middle_factor() {
        // Broken, this shows the factor between the slow and the fast pace
        // not rising in a straight line: at 18 notches a second, halfway
        // between 6 and 30, a most of 4 gives 2.5.
        let mut p = WheelPace::default();
        let f = turn(
            &mut p,
            Instant::now(),
            Duration::from_micros(55_556),
            60,
            4.0,
        );
        let last = *f.last().unwrap();
        assert!(last > 1.0 && last < 4.0, "{f:?}");
        assert!((last - 2.5).abs() < 1e-3, "{last}");
    }

    #[test]
    fn a_pause_starts_again_from_nothing() {
        // Broken, this shows a notch after a pause of 300 ms still carried
        // by the speed of the turn before it.
        let mut p = WheelPace::default();
        let start = Instant::now();
        let f = turn(&mut p, start, Duration::from_millis(25), 10, 4.0);
        assert_eq!(*f.last().unwrap(), 4.0);
        let after = start + Duration::from_millis(25) * 9 + Duration::from_millis(300);
        assert_eq!(p.factor(after, 1.0, 4.0), 1.0);
        // The next quick notch starts low again.
        let next = p.factor(after + Duration::from_millis(25), 1.0, 4.0);
        assert!(next < 4.0, "{next}");
    }

    #[test]
    fn a_change_of_direction_starts_again_from_nothing() {
        // Broken, this shows the wheel turned back after a fast turn
        // jumping as far as the fast turn went.
        let mut p = WheelPace::default();
        let start = Instant::now();
        let f = turn(&mut p, start, Duration::from_millis(25), 10, 4.0);
        assert_eq!(*f.last().unwrap(), 4.0);
        let back = start + Duration::from_millis(250);
        assert_eq!(p.factor(back, -1.0, 4.0), 1.0);
        let next = p.factor(back + Duration::from_millis(25), -1.0, 4.0);
        assert!(next > 1.0 && next < 4.0, "{next}");
    }

    #[test]
    fn never_above_the_most_allowed() {
        // Broken, this shows a factor above `max` for many notches in one
        // event or at the shortest time apart.
        let mut p = WheelPace::default();
        let start = Instant::now();
        for i in 0..200u32 {
            let f = p.factor(start + Duration::from_millis(u64::from(i)), 50.0, 3.0);
            assert!((1.0..=3.0).contains(&f), "{i}: {f}");
        }
        let f = p.factor(start + Duration::from_millis(200), 1e300, 3.0);
        assert!((1.0..=3.0).contains(&f), "{f}");
    }

    #[test]
    fn the_same_time_twice_and_time_going_back_are_finite() {
        // Broken, this shows a division by a zero or negative time: an
        // endless or undefined factor.
        let mut p = WheelPace::default();
        let t = Instant::now() + Duration::from_secs(1);
        assert_eq!(p.factor(t, 1.0, 5.0), 1.0);
        let same = p.factor(t, 1.0, 5.0);
        assert!(same.is_finite() && (1.0..=5.0).contains(&same), "{same}");
        let back = p.factor(t - Duration::from_millis(100), 1.0, 5.0);
        assert!(back.is_finite() && (1.0..=5.0).contains(&back), "{back}");
    }

    #[test]
    fn hostile_amounts_and_limits_give_one() {
        // Broken, this shows NaN, an infinite or a zero amount, or a NaN or
        // infinite limit, coming back as a factor that is not 1.
        let mut p = WheelPace::default();
        let t = Instant::now();
        let amounts = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -0.0];
        for (i, notches) in amounts.into_iter().enumerate() {
            let at = t + Duration::from_millis(5 * i as u64);
            assert_eq!(p.factor(at, notches, 4.0), 1.0, "{notches}");
        }
        let limits = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -3.0];
        for (i, max) in limits.into_iter().enumerate() {
            let at = t + Duration::from_millis(100 + 5 * i as u64);
            assert_eq!(p.factor(at, 1.0, max), 1.0, "{max}");
        }
    }

    #[test]
    fn off_answers_one_and_a_switch_to_on_starts_from_nothing() {
        // Broken, this shows acceleration at 1 (off) still multiplying, or
        // a pace measured while it was off making the first notch after
        // switching it on jump to the most allowed.
        let mut p = WheelPace::default();
        let start = Instant::now();
        let f = turn(&mut p, start, Duration::from_millis(10), 30, 1.0);
        assert!(f.iter().all(|&x| x == 1.0), "{f:?}");
        let on = p.factor(start + Duration::from_millis(300), 1.0, 4.0);
        assert!(on < 4.0, "{on}");
        // The turn goes on at the same speed: now it is as far as allowed.
        let on = p.factor(start + Duration::from_millis(310), 1.0, 4.0);
        assert_eq!(on, 4.0);
    }

    #[test]
    fn one_short_gap_does_not_reach_the_most_allowed_from_rest() {
        // Broken, this shows two notches handled a millisecond apart (a
        // busy window, or a wheel that sends two at once) jumping straight
        // to the farthest distance, where it takes a second quick notch.
        for notches in [1.0, 2.0, 50.0] {
            let mut p = WheelPace::default();
            let t = Instant::now();
            assert_eq!(p.factor(t, notches, 4.0), 1.0);
            let second = p.factor(t + Duration::from_millis(1), notches, 4.0);
            assert!(second > 1.0 && second < 4.0, "{notches}: {second}");
            let third = p.factor(t + Duration::from_millis(2), notches, 4.0);
            assert_eq!(third, 4.0, "{notches}");
        }
    }
}
