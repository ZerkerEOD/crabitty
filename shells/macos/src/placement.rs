//! Where a window is on the screens, as the record of windows keeps it on
//! macOS (`window_registry::Desktop::Macos`), and whether a recorded place
//! can be used again. Pure code; `mac::place` reads and sets the frames.
//!
//! - A screen is named by its display number (`display-<n>`, the
//!   `NSScreenNumber` of its device description): plain letters and digits,
//!   as a record's monitor name must be. The person sees the screen's own
//!   name (`localizedName`).
//! - A window's place is its frame's bottom left corner and its size, in
//!   points of AppKit's screen coordinates. Every window on macOS floats.
//! - A recorded corner is used again only when at least [`MIN_SEEN`]
//!   points of the window in each direction land on a screen that is there
//!   now; otherwise the window opens centred.

/// The part of a window, in points each way, that must land on a screen.
pub(crate) const MIN_SEEN: f64 = 48.0;

/// A rectangle `x, y, width, height` in screen points.
pub(crate) type Frame = [f64; 4];

/// The record's name of the screen with display number `n`.
pub(crate) fn connector(n: u32) -> String {
    format!("display-{n}")
}

/// The recorded corner of a frame (rounded to whole points).
pub(crate) fn position(frame: Frame) -> (i32, i32) {
    (round(frame[0]), round(frame[1]))
}

/// The recorded size of a frame (whole points, at least 1).
pub(crate) fn size(frame: Frame) -> (u32, u32) {
    let w = frame[2].round().clamp(1.0, f64::from(u32::MAX));
    let h = frame[3].round().clamp(1.0, f64::from(u32::MAX));
    (w as u32, h as u32)
}

fn round(v: f64) -> i32 {
    v.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Whether a window of `size` (width, height) with its corner at `at`
/// shows at least [`MIN_SEEN`] points each way on one of `screens` (their
/// visible frames).
pub(crate) fn lands(at: (i32, i32), size: (f64, f64), screens: &[Frame]) -> bool {
    let (x, y) = (f64::from(at.0), f64::from(at.1));
    screens.iter().any(|s| {
        let w = (x + size.0).min(s[0] + s[2]) - x.max(s[0]);
        let h = (y + size.1).min(s[1] + s[3]) - y.max(s[1]);
        w >= MIN_SEEN && h >= MIN_SEEN
    })
}

/// The largest of `screens` in pixels at `scale` (a restored window is
/// never made larger), or `None` without screens.
pub(crate) fn largest(screens: &[Frame], scale: f64) -> Option<(u32, u32)> {
    screens
        .iter()
        .map(|s| {
            (
                (s[2] * scale).round().max(1.0) as u32,
                (s[3] * scale).round().max(1.0) as u32,
            )
        })
        .max_by_key(|(w, h)| u64::from(*w) * u64::from(*h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_core::window_registry::place_name_ok;

    #[test]
    fn screen_names_are_plain() {
        assert_eq!(connector(1), "display-1");
        assert!(place_name_ok(&connector(4_294_967_295)));
    }

    #[test]
    fn a_frame_is_recorded_in_whole_points() {
        assert_eq!(position([10.4, -20.6, 300.0, 200.0]), (10, -21));
        assert_eq!(size([0.0, 0.0, 640.5, 0.2]), (641, 1));
    }

    #[test]
    fn a_corner_is_used_only_where_the_window_shows() {
        let screens = [[0.0, 0.0, 1440.0, 875.0], [1440.0, 0.0, 1920.0, 1055.0]];
        assert!(lands((100, 100), (800.0, 600.0), &screens));
        // On the second screen.
        assert!(lands((2000, 300), (800.0, 600.0), &screens));
        // Off every screen.
        assert!(!lands((5000, 5000), (800.0, 600.0), &screens));
        // Only a sliver on the edge.
        assert!(!lands((1420, 100), (20.0, 600.0), &[screens[0]]));
        assert!(!lands((0, 0), (800.0, 600.0), &[]));
    }

    #[test]
    fn the_largest_screen_in_pixels() {
        let screens = [[0.0, 0.0, 1440.0, 875.0], [0.0, 0.0, 1920.0, 1055.0]];
        assert_eq!(largest(&screens, 2.0), Some((3840, 2110)));
        assert_eq!(largest(&[], 1.0), None);
    }
}
