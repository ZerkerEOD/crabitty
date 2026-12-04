//! Points, pixels and the window's sharpness (renderer spec section 7.1).
//! Pure code.
//!
//! AppKit measures in points; a window's `backingScaleFactor` (1 or 2 on
//! the screens Apple ships, possibly other values on others) says how many
//! physical pixels a point is on the screen the window is on. The terminal's
//! view is flipped (`isFlipped` is YES), so its y axis runs down from the
//! top, as the core's does; the renderer works in physical pixels.

use crabitty_core::Scale;
use crabitty_core::render::SurfaceSize;

/// A usable backing scale: anything not finite or not positive is 1.
pub(crate) fn scale(backing: f64) -> f64 {
    if backing.is_finite() && backing > 0.0 {
        backing
    } else {
        1.0
    }
}

/// Points to whole physical pixels (rounded, at least 1).
pub(crate) fn pixels(points: f64, backing: f64) -> u32 {
    let v = (points.max(0.0) * scale(backing)).round();
    if v >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        (v as u32).max(1)
    }
}

/// Physical pixels to points.
pub(crate) fn points(pixels: f64, backing: f64) -> f64 {
    pixels / scale(backing)
}

/// The renderer's surface for a view of `width` by `height` points.
pub(crate) fn surface(width: f64, height: f64, backing: f64) -> SurfaceSize {
    SurfaceSize {
        width: pixels(width, backing),
        height: pixels(height, backing),
        scale: Scale(scale(backing) as f32),
    }
}

/// A point in the (flipped) view to the core's physical pixels.
pub(crate) fn to_pixels(x: f64, y: f64, backing: f64) -> (f64, f64) {
    let s = scale(backing);
    (x * s, y * s)
}

/// The rectangle the input method places its window under: the core's
/// cell rectangle `[x, y, width, height]` in physical pixels, as
/// (x, y, width, height) points in the flipped view.
pub(crate) fn ime_rect(rect: [u32; 4], backing: f64) -> (f64, f64, f64, f64) {
    let s = scale(backing);
    (
        f64::from(rect[0]) / s,
        f64::from(rect[1]) / s,
        f64::from(rect[2]) / s,
        f64::from(rect[3]) / s,
    )
}

/// The title a window shows: control characters dropped (a program
/// chooses the title), at most 256 characters, the product name when
/// nothing is left.
pub(crate) fn window_title(title: &str) -> String {
    let t: String = title
        .chars()
        .filter(|c| !c.is_control())
        .take(256)
        .collect();
    if t.trim().is_empty() {
        crabitty_brand::PRODUCT_NAME.to_owned()
    } else {
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn points_and_pixels_at_one_and_two() {
        assert_eq!(pixels(100.0, 1.0), 100);
        assert_eq!(pixels(100.0, 2.0), 200);
        assert_eq!(pixels(100.5, 2.0), 201);
        assert_eq!(pixels(0.0, 2.0), 1);
        assert_eq!(points(200.0, 2.0), 100.0);
        assert_eq!(to_pixels(10.0, 20.5, 2.0), (20.0, 41.0));
    }

    #[test]
    fn a_broken_scale_is_one() {
        assert_eq!(scale(0.0), 1.0);
        assert_eq!(scale(-2.0), 1.0);
        assert_eq!(scale(f64::NAN), 1.0);
        assert_eq!(pixels(50.0, f64::INFINITY), 50);
    }

    #[test]
    fn the_surface_carries_the_scale() {
        let s = surface(640.0, 400.0, 2.0);
        assert_eq!((s.width, s.height), (1280, 800));
        assert_eq!(s.scale, Scale(2.0));
        let s = surface(640.0, 400.0, 1.5);
        assert_eq!((s.width, s.height), (960, 600));
    }

    #[test]
    fn the_ime_rectangle_is_in_points() {
        assert_eq!(ime_rect([20, 40, 16, 32], 2.0), (10.0, 20.0, 8.0, 16.0));
    }

    #[test]
    fn titles_lose_control_characters_and_are_bounded() {
        assert_eq!(window_title("vim \u{1b}[31m"), "vim [31m");
        assert_eq!(window_title(""), crabitty_brand::PRODUCT_NAME);
        assert_eq!(window_title(" \n "), crabitty_brand::PRODUCT_NAME);
        assert_eq!(window_title(&"x".repeat(1000)).chars().count(), 256);
    }
}
