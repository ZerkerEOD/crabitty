//! DPI and window geometry (renderer spec section 7.1). Pure code.
//!
//! Per-Monitor v2 (manifest, Windows 10 1703+): scale = DPI / 96
//! (`USER_DEFAULT_SCREEN_DPI`). `WM_DPICHANGED` carries the new DPI in
//! both words of `wParam` (X and Y are equal) and a pointer to the
//! suggested window rectangle in `lParam` (Microsoft Learn, read
//! 2026-11-16); the shell applies that rectangle with `SetWindowPos` and
//! then calls `TerminalWindow::surface_changed`.

use hermitty_core::render::SurfaceSize;
// INTEGRATION: `hermitty_core::Scale` replaces this import (and the
// crate's direct dependency on the text crate).
use hermitty_text::Scale;

/// Performance-counter ticks to nanoseconds without overflow (the counter
/// runs at `freq` ticks per second; Microsoft Learn, "Acquiring
/// high-resolution time stamps").
pub(crate) fn ticks_to_ns(ticks: u64, freq: u64) -> u64 {
    if freq == 0 {
        return 0;
    }
    u64::try_from(u128::from(ticks) * 1_000_000_000 / u128::from(freq)).unwrap_or(u64::MAX)
}

/// `USER_DEFAULT_SCREEN_DPI`.
pub(crate) const BASE_DPI: u32 = 96;

/// Physical pixels per logical pixel for a DPI; 0 (an error from
/// `GetDpiForWindow`) means 96.
pub(crate) fn scale_for_dpi(dpi: u32) -> Scale {
    let dpi = if dpi == 0 { BASE_DPI } else { dpi };
    Scale(dpi as f32 / BASE_DPI as f32)
}

/// The new DPI from `WM_DPICHANGED`'s `wParam` (the X DPI, low word).
pub(crate) fn dpi_from_wparam(wparam: usize) -> u32 {
    (wparam & 0xFFFF) as u32
}

/// The surface for a client area of `width` by `height` physical pixels.
pub(crate) fn surface(width: u32, height: u32, dpi: u32) -> SurfaceSize {
    SurfaceSize {
        width,
        height,
        scale: scale_for_dpi(dpi),
    }
}

/// Width and height of a `RECT`-like `left, top, right, bottom`, clamped
/// at 0.
pub(crate) fn rect_size(left: i32, top: i32, right: i32, bottom: i32) -> (u32, u32) {
    (
        (i64::from(right) - i64::from(left)).clamp(0, i64::from(u32::MAX)) as u32,
        (i64::from(bottom) - i64::from(top)).clamp(0, i64::from(u32::MAX)) as u32,
    )
}

/// The IME composition and candidate rectangle in client coordinates,
/// `left, top, right, bottom`, from the core's cursor cell
/// (`x, y, width, height` in physical pixels). The candidate window is
/// placed below the cell and excluded from covering it.
pub(crate) fn ime_rect(cell: [u32; 4]) -> [i32; 4] {
    let c = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
    let [x, y, w, h] = cell.map(c);
    [x, y, x.saturating_add(w), y.saturating_add(h)]
}

/// A window title from the program's title (OSC 0/2, already bounded by
/// vt-core): control characters dropped, empty means the product name.
pub(crate) fn window_title(program: &str) -> String {
    let t: String = program.chars().filter(|c| !c.is_control()).collect();
    if t.trim().is_empty() {
        hermitty_brand::PRODUCT_NAME.to_owned()
    } else {
        t
    }
}

/// Converts a `0xRRGGBB` colour to a `COLORREF` (`0x00BBGGRR`).
pub(crate) fn colorref(r: u8, g: u8, b: u8) -> u32 {
    u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16)
}

/// Whether a background colour is dark (relative luminance below 0.5 in
/// the sRGB approximation with Rec. 709 weights); the title bar then uses
/// dark mode (`DWMWA_USE_IMMERSIVE_DARK_MODE`). Our choice: the caption
/// follows the terminal background rather than the system app theme.
pub(crate) fn is_dark(r: u8, g: u8, b: u8) -> bool {
    let l = 0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b);
    l < 127.5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn performance_counter_to_ns() {
        // 10 MHz is the usual QPC frequency on Windows 10 and 11.
        assert_eq!(ticks_to_ns(10_000_000, 10_000_000), 1_000_000_000);
        assert_eq!(ticks_to_ns(3, 10_000_000), 300);
        assert_eq!(ticks_to_ns(u64::MAX, 1), u64::MAX);
        // Two days of uptime at 10 MHz stays exact.
        let two_days = 2 * 86_400 * 10_000_000;
        assert_eq!(
            ticks_to_ns(two_days, 10_000_000),
            2 * 86_400 * 1_000_000_000
        );
        assert_eq!(ticks_to_ns(5, 0), 0);
    }

    #[test]
    fn dpi_to_scale() {
        assert_eq!(scale_for_dpi(96).0, 1.0);
        assert_eq!(scale_for_dpi(120).0, 1.25);
        assert_eq!(scale_for_dpi(144).0, 1.5);
        assert_eq!(scale_for_dpi(192).0, 2.0);
        assert_eq!(scale_for_dpi(0).0, 1.0);
        assert_eq!(dpi_from_wparam((144 << 16) | 144), 144);
        let s = surface(800, 600, 168);
        assert_eq!((s.width, s.height, s.scale.0), (800, 600, 1.75));
    }

    #[test]
    fn client_rect_to_grid() {
        use hermitty_core::render::GridGeometry;
        use hermitty_text::CellMetrics;
        let m = CellMetrics {
            cell_width: 9,
            cell_height: 19,
            ..CellMetrics::default()
        };
        let (w, h) = rect_size(0, 0, 9 * 80 + 2 * 3, 19 * 24 + 2 * 3);
        let g = GridGeometry::compute(surface(w, h, 120), &m, 2);
        // 2 logical px padding at 1.25 = 2.5, rounded to 3 physical px.
        assert_eq!((g.grid.cols, g.grid.rows), (80, 24));
        assert_eq!(g.origin, (3, 3));
        assert_eq!(rect_size(10, 10, 5, 5), (0, 0));
        assert_eq!(rect_size(i32::MIN, 0, i32::MAX, 1), (u32::MAX, 1));
    }

    #[test]
    fn ime_and_title() {
        assert_eq!(ime_rect([10, 20, 9, 19]), [10, 20, 19, 39]);
        assert_eq!(ime_rect([u32::MAX, 0, 1, 1])[2], i32::MAX);
        assert_eq!(window_title("vim\u{7}x"), "vimx");
        assert_eq!(window_title(" \u{1b}"), hermitty_brand::PRODUCT_NAME);
    }

    #[test]
    fn colours() {
        assert_eq!(colorref(0x12, 0x34, 0x56), 0x0056_3412);
        assert!(is_dark(0, 0, 0));
        assert!(!is_dark(0xe5, 0xe5, 0xe5));
        assert!(is_dark(0x28, 0x2c, 0x34));
    }
}
