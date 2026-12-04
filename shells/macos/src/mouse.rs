//! Mouse buttons, click counts and scrolling (renderer spec section 9.3).
//! Pure code.
//!
//! - Buttons: AppKit's `buttonNumber` (0 left, 1 right, 2 middle, 3 and 4
//!   the side buttons).
//! - Clicks: AppKit counts them (`clickCount`, with the system's double-click
//!   time and distance); the core wants 1, 2 or 3, so a fourth click starts
//!   over at one.
//! - Scrolling: `scrollingDeltaY` is in lines for a wheel and in points for
//!   a precise device (trackpad, Magic Mouse: `hasPreciseScrollingDeltas`).
//!   Positive is towards the top of the content in both cases, natural
//!   scrolling included (AppKit has already turned the delta round), which is
//!   the core's sense: positive lines are towards older output. A wheel's
//!   lines are multiplied by the configured lines per notch; a precise
//!   delta is divided by the cell height in points, keeping the remainder,
//!   so slow trackpad movement still scrolls.

use crabitty_core::input::{Modifiers, MouseButton};
use crabitty_core::{PointerShape, ProgramPointer, ScrollInput};

/// The `NSCursor` class method for a pointer shape; `None` hides the
/// pointer until the mouse moves. AppKit has no public wait, progress,
/// help, move or zoom pointers: those show the arrow.
pub(crate) fn cursor(shape: PointerShape) -> Option<&'static str> {
    use ProgramPointer as P;
    Some(match shape {
        PointerShape::Hidden => return None,
        PointerShape::Text => "IBeamCursor",
        PointerShape::Default => "arrowCursor",
        PointerShape::Link => "pointingHandCursor",
        PointerShape::ColResize => "resizeLeftRightCursor",
        PointerShape::RowResize => "resizeUpDownCursor",
        PointerShape::Program(p) => match p {
            P::Text => "IBeamCursor",
            P::VerticalText => "IBeamCursorForVerticalLayout",
            P::Pointer => "pointingHandCursor",
            P::Crosshair | P::Cell => "crosshairCursor",
            P::Grab => "openHandCursor",
            P::Grabbing | P::Move => "closedHandCursor",
            P::NotAllowed | P::NoDrop => "operationNotAllowedCursor",
            P::ColResize | P::EwResize => "resizeLeftRightCursor",
            P::RowResize | P::NsResize => "resizeUpDownCursor",
            P::ContextMenu => "contextualMenuCursor",
            P::Alias => "dragLinkCursor",
            P::Copy => "dragCopyCursor",
            P::Default | P::Wait | P::Progress | P::Help | P::ZoomIn | P::ZoomOut => "arrowCursor",
        },
    })
}

/// The button for AppKit's `buttonNumber`.
pub(crate) fn button(number: isize) -> Option<MouseButton> {
    Some(match number {
        0 => MouseButton::Left,
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        3 => MouseButton::Back,
        4 => MouseButton::Forward,
        _ => return None,
    })
}

/// The core's click count (1 to 3) for AppKit's `clickCount`.
pub(crate) fn clicks(count: isize) -> u8 {
    if count <= 0 {
        return 1;
    }
    // 1, 2, 3, then 1 again.
    u8::try_from((count - 1) % 3 + 1).unwrap_or(1)
}

/// One scroll event as AppKit reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct RawScroll {
    /// `scrollingDeltaX`.
    pub dx: f64,
    /// `scrollingDeltaY`.
    pub dy: f64,
    /// `hasPreciseScrollingDeltas`.
    pub precise: bool,
}

/// Turns scroll events into the core's lines and columns, keeping what is
/// left of a cell between precise events. A gesture's end or a change of
/// direction drops the remainder.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ScrollAccumulator {
    rest_y: f64,
    rest_x: f64,
}

impl ScrollAccumulator {
    /// The scroll input for one event at (`x`, `y`) physical pixels, or
    /// `None` when it adds up to less than a cell. `cell` is the cell size in
    /// points (width, height); `lines` the configured lines per wheel notch.
    pub(crate) fn feed(
        &mut self,
        raw: RawScroll,
        cell: (f64, f64),
        lines: u16,
        at: (f64, f64),
        mods: Modifiers,
    ) -> Option<ScrollInput> {
        let finite = |v: f64| if v.is_finite() { v } else { 0.0 };
        let (dx, dy) = (finite(raw.dx), finite(raw.dy));
        let (lines_y, columns) = if raw.precise {
            let (cw, ch) = (cell.0.max(1.0), cell.1.max(1.0));
            if dy != 0.0 && self.rest_y != 0.0 && dy.signum() != self.rest_y.signum() {
                self.rest_y = 0.0;
            }
            if dx != 0.0 && self.rest_x != 0.0 && dx.signum() != self.rest_x.signum() {
                self.rest_x = 0.0;
            }
            self.rest_y += dy / ch;
            self.rest_x += dx / cw;
            let y = self.rest_y.trunc();
            let x = self.rest_x.trunc();
            self.rest_y -= y;
            self.rest_x -= x;
            (y, x)
        } else {
            self.reset();
            let n = f64::from(lines.max(1));
            (dy * n, dx * n)
        };
        if lines_y == 0.0 && columns == 0.0 {
            return None;
        }
        Some(ScrollInput {
            lines: lines_y,
            columns,
            x: at.0,
            y: at.1,
            mods,
            precise: raw.precise,
        })
    }

    /// Drops what is left of a cell (a gesture ended).
    pub(crate) fn reset(&mut self) {
        self.rest_y = 0.0;
        self.rest_x = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pointer_shape_has_a_cursor_or_hides() {
        assert_eq!(cursor(PointerShape::Hidden), None);
        assert_eq!(cursor(PointerShape::Text), Some("IBeamCursor"));
        assert_eq!(cursor(PointerShape::Link), Some("pointingHandCursor"));
        assert_eq!(
            cursor(PointerShape::Program(ProgramPointer::Wait)),
            Some("arrowCursor")
        );
    }

    #[test]
    fn buttons_and_click_counts() {
        assert_eq!(button(0), Some(MouseButton::Left));
        assert_eq!(button(1), Some(MouseButton::Right));
        assert_eq!(button(2), Some(MouseButton::Middle));
        assert_eq!(button(3), Some(MouseButton::Back));
        assert_eq!(button(4), Some(MouseButton::Forward));
        assert_eq!(button(5), None);
        assert_eq!(
            [0, 1, 2, 3, 4, 5, 6, 7].map(clicks),
            [1, 1, 2, 3, 1, 2, 3, 1]
        );
    }

    #[test]
    fn a_wheel_notch_scrolls_the_configured_lines() {
        let mut a = ScrollAccumulator::default();
        let s = a
            .feed(
                RawScroll {
                    dx: 0.0,
                    dy: 1.0,
                    precise: false,
                },
                (8.0, 16.0),
                3,
                (10.0, 20.0),
                Modifiers::NONE,
            )
            .unwrap();
        assert_eq!(s.lines, 3.0);
        assert_eq!(s.columns, 0.0);
        assert!(!s.precise);
        assert_eq!((s.x, s.y), (10.0, 20.0));
        let s = a
            .feed(
                RawScroll {
                    dx: 0.0,
                    dy: -2.0,
                    precise: false,
                },
                (8.0, 16.0),
                3,
                (0.0, 0.0),
                Modifiers::NONE,
            )
            .unwrap();
        assert_eq!(s.lines, -6.0);
    }

    #[test]
    fn a_trackpad_scrolls_whole_cells_and_keeps_the_rest() {
        let mut a = ScrollAccumulator::default();
        let p = |dy| RawScroll {
            dx: 0.0,
            dy,
            precise: true,
        };
        let f = |a: &mut ScrollAccumulator, dy| {
            a.feed(p(dy), (8.0, 16.0), 3, (0.0, 0.0), Modifiers::NONE)
                .map(|s| s.lines)
        };
        assert_eq!(f(&mut a, 10.0), None);
        assert_eq!(f(&mut a, 10.0), Some(1.0));
        assert_eq!(f(&mut a, 30.0), Some(2.0));
        // Turning round drops the rest of the other way.
        assert_eq!(f(&mut a, -10.0), None);
        assert_eq!(f(&mut a, -10.0), Some(-1.0));
        a.reset();
        assert_eq!(f(&mut a, 15.0), None);
    }

    #[test]
    fn horizontal_scrolling_is_columns_positive_to_the_left() {
        let mut a = ScrollAccumulator::default();
        let s = a
            .feed(
                RawScroll {
                    dx: 1.0,
                    dy: 0.0,
                    precise: false,
                },
                (8.0, 16.0),
                1,
                (0.0, 0.0),
                Modifiers::SHIFT,
            )
            .unwrap();
        assert_eq!(s.columns, 1.0);
        assert_eq!(s.lines, 0.0);
        assert_eq!(s.mods, Modifiers::SHIFT);
    }

    #[test]
    fn nonsense_deltas_scroll_nothing() {
        let mut a = ScrollAccumulator::default();
        let raw = RawScroll {
            dx: f64::NAN,
            dy: f64::INFINITY,
            precise: true,
        };
        assert!(
            a.feed(raw, (8.0, 16.0), 3, (0.0, 0.0), Modifiers::NONE)
                .is_none()
        );
    }
}
