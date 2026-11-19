//! Mouse message decoding, click counting and wheel accumulation
//! (renderer spec section 9.4). Pure code, unit-tested on every platform.
//!
//! Sources (Microsoft Learn, read 2026-11-16): `WM_MOUSEMOVE` and the
//! button messages carry client coordinates as signed 16-bit values in the
//! low and high words of `lParam` (`GET_X_LPARAM`/`GET_Y_LPARAM`; negative
//! on multi-monitor setups and under capture) and `MK_*` flags in `wParam`;
//! `WM_XBUTTONDOWN` names the button in the high word of `wParam`
//! (`XBUTTON1` = 1, `XBUTTON2` = 2); `WM_MOUSEWHEEL` and `WM_MOUSEHWHEEL`
//! carry a signed delta in the high word of `wParam` in multiples or
//! fractions of `WHEEL_DELTA` (120; finer values come from high-resolution
//! devices), positive meaning rotated away from the user, or tilted to the
//! right, and screen coordinates in `lParam`.

use crabitty_core::input::{Modifiers, MouseButton};

/// `WHEEL_DELTA`.
pub(crate) const WHEEL_DELTA: i32 = 120;

const MK_SHIFT: usize = 0x0004;
const MK_CONTROL: usize = 0x0008;

/// Signed client (or screen) coordinates from `lParam`.
pub(crate) fn point_from_lparam(lparam: isize) -> (i32, i32) {
    let l = lparam as usize;
    let x = (l & 0xFFFF) as u16 as i16;
    let y = ((l >> 16) & 0xFFFF) as u16 as i16;
    (i32::from(x), i32::from(y))
}

/// The signed wheel delta from `wParam`.
pub(crate) fn wheel_delta(wparam: usize) -> i16 {
    ((wparam >> 16) & 0xFFFF) as u16 as i16
}

/// Shift and Ctrl from the `MK_*` flags; Alt is not in them (the caller
/// adds it from `GetKeyState(VK_MENU)`).
pub(crate) fn mods_from_wparam(wparam: usize, alt: bool) -> Modifiers {
    let mut m = Modifiers::NONE;
    if wparam & MK_SHIFT != 0 {
        m = m | Modifiers::SHIFT;
    }
    if wparam & MK_CONTROL != 0 {
        m = m | Modifiers::CTRL;
    }
    if alt {
        m = m | Modifiers::ALT;
    }
    m
}

/// The X button of `WM_XBUTTONDOWN`/`WM_XBUTTONUP`.
pub(crate) fn xbutton(wparam: usize) -> Option<MouseButton> {
    match (wparam >> 16) & 0xFFFF {
        1 => Some(MouseButton::Back),
        2 => Some(MouseButton::Forward),
        _ => None,
    }
}

/// Multi-click detection with the system's double-click time and
/// rectangle (`GetDoubleClickTime`, `SM_CXDOUBLECLK`/`SM_CYDOUBLECLK`).
/// The window class does not use `CS_DBLCLKS`, so Windows never sends
/// `WM_LBUTTONDBLCLK`; counting here also yields triple clicks.
#[derive(Debug, Default)]
pub(crate) struct ClickCounter {
    last: Option<(MouseButton, u32, i32, i32)>,
    count: u8,
}

impl ClickCounter {
    /// A press at message time `time` (ms, wrapping). Returns 1, 2 or 3
    /// (cycling back to 1 after a triple click).
    pub(crate) fn press(
        &mut self,
        button: MouseButton,
        time: u32,
        x: i32,
        y: i32,
        double_ms: u32,
        rect: (i32, i32),
    ) -> u8 {
        let continues = self.last.is_some_and(|(b, t, lx, ly)| {
            b == button
                && time.wrapping_sub(t) <= double_ms
                && (x - lx).abs() <= rect.0 / 2
                && (y - ly).abs() <= rect.1 / 2
        });
        self.count = if continues && self.count < 3 {
            self.count + 1
        } else {
            1
        };
        self.last = Some((button, time, x, y));
        self.count
    }
}

/// Turns wheel deltas into whole scroll steps.
///
/// Deltas are scaled by the configured lines per notch and accumulated, so
/// a high-resolution wheel or a touchpad (deltas below 120) scrolls by the
/// same total as a notched wheel; a change of direction drops the
/// remainder. `precise` is set when the delta was not a whole number of
/// notches (the device reports finer than `WHEEL_DELTA`).
#[derive(Debug, Default)]
pub(crate) struct WheelAccumulator {
    acc: i64,
}

/// One accumulated wheel step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WheelSteps {
    /// Whole lines (or columns); positive is up (or right).
    pub lines: i64,
    /// From a high-resolution device.
    pub precise: bool,
}

impl WheelAccumulator {
    /// Adds a delta; returns the whole steps it completes, if any.
    pub(crate) fn push(&mut self, delta: i16, lines_per_notch: u16) -> Option<WheelSteps> {
        let d = i64::from(delta);
        if d == 0 {
            return None;
        }
        if self.acc != 0 && self.acc.signum() != d.signum() {
            self.acc = 0;
        }
        self.acc += d * i64::from(lines_per_notch.max(1));
        let whole = self.acc / i64::from(WHEEL_DELTA);
        self.acc -= whole * i64::from(WHEEL_DELTA);
        (whole != 0).then_some(WheelSteps {
            lines: whole,
            precise: d % i64::from(WHEEL_DELTA) != 0,
        })
    }

    /// Drops any remainder (focus change, pointer left).
    pub(crate) fn reset(&mut self) {
        self.acc = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_lparam(x: i16, y: i16) -> isize {
        ((u32::from(y as u16) << 16) | u32::from(x as u16)) as i32 as isize
    }

    #[test]
    fn points_are_signed() {
        assert_eq!(point_from_lparam(make_lparam(10, 20)), (10, 20));
        assert_eq!(point_from_lparam(make_lparam(-5, -32768)), (-5, -32768));
        assert_eq!(point_from_lparam(make_lparam(32767, 0)), (32767, 0));
    }

    #[test]
    fn wheel_and_buttons() {
        assert_eq!(wheel_delta(((-120i16 as u16 as usize) << 16) | 0x8), -120);
        assert_eq!(wheel_delta(120 << 16), 120);
        assert_eq!(
            mods_from_wparam(MK_SHIFT | MK_CONTROL, true),
            Modifiers(1 | 2 | 4)
        );
        assert_eq!(mods_from_wparam(0x0001, false), Modifiers::NONE);
        assert_eq!(xbutton(1 << 16), Some(MouseButton::Back));
        assert_eq!(xbutton((2 << 16) | 0x20), Some(MouseButton::Forward));
        assert_eq!(xbutton(0), None);
    }

    #[test]
    fn click_counting() {
        let mut c = ClickCounter::default();
        let l = MouseButton::Left;
        assert_eq!(c.press(l, 1000, 10, 10, 500, (4, 4)), 1);
        assert_eq!(c.press(l, 1200, 11, 10, 500, (4, 4)), 2);
        assert_eq!(c.press(l, 1400, 11, 11, 500, (4, 4)), 3);
        assert_eq!(
            c.press(l, 1500, 11, 11, 500, (4, 4)),
            1,
            "cycles after three"
        );
        // Too slow.
        assert_eq!(c.press(l, 2100, 11, 11, 500, (4, 4)), 1);
        // Moved too far.
        assert_eq!(c.press(l, 2200, 20, 11, 500, (4, 4)), 1);
        // Another button.
        assert_eq!(c.press(MouseButton::Right, 2300, 20, 11, 500, (4, 4)), 1);
        // Message time wraps around.
        let mut c = ClickCounter::default();
        c.press(l, u32::MAX - 10, 0, 0, 500, (4, 4));
        assert_eq!(c.press(l, 50, 0, 0, 500, (4, 4)), 2);
    }

    #[test]
    fn wheel_accumulation() {
        let mut w = WheelAccumulator::default();
        // One notch, 3 lines per notch.
        assert_eq!(
            w.push(120, 3),
            Some(WheelSteps {
                lines: 3,
                precise: false
            })
        );
        assert_eq!(w.push(-240, 3).map(|s| s.lines), Some(-6));
        // High-resolution: 30 per event with 1 line per notch: a line
        // every 4 events.
        let mut w = WheelAccumulator::default();
        let got: Vec<_> = (0..8).map(|_| w.push(30, 1)).collect();
        assert_eq!(got.iter().filter(|s| s.is_some()).count(), 2);
        assert!(got[3].is_some_and(|s| s.precise && s.lines == 1));
        // Direction change drops the remainder.
        let mut w = WheelAccumulator::default();
        assert_eq!(w.push(60, 1), None);
        assert_eq!(w.push(-60, 1), None);
        assert_eq!(w.push(-60, 1).map(|s| s.lines), Some(-1));
        w.reset();
        assert_eq!(w.push(0, 3), None);
        // Extreme values do not overflow.
        let mut w = WheelAccumulator::default();
        assert_eq!(w.push(i16::MIN, 100).map(|s| s.lines), Some(-27306));
    }
}
