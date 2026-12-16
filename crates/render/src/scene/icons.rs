//! Procedural chrome icons (daily-driver spec 4.3): coverage masks drawn
//! from geometry, like the text crate's box drawing. No icon font, no icon
//! theme, no file is read.
//!
//! Every icon fills a `side` × `side` square. Shapes are defined on the unit
//! square and sampled 4 × 4 times per pixel; strokes are `stroke` pixels
//! wide, one weight for every icon of a frame (the renderer ties it to the
//! surface scale, not to the icon's size, so a caption glyph is no heavier
//! than a tab's close button). All arithmetic is `f32` with `+ - * /` and
//! `sqrt` only, so masks are identical on every platform.

use crate::ChromeIcon;

/// Samples per pixel along each axis.
const SS: u32 = 4;

/// The coverage mask of `icon` in a `side` × `side` square with strokes
/// `stroke` pixels wide (at least 1, at most half the side), rows top to
/// bottom.
pub(crate) fn icon_mask(icon: ChromeIcon, side: u16, stroke: u16) -> Vec<u8> {
    let n = u32::from(side.max(1));
    let s = n as f32;
    let stroke = f32::from(stroke).clamp(1.0, (s / 2.0).max(1.0));
    let geo = Geo {
        t: stroke / s,
        h: stroke / s / 2.0,
    };
    let mut out = Vec::with_capacity((n * n) as usize);
    for py in 0..n {
        for px in 0..n {
            let mut hits = 0u32;
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = (px as f32 + (sx as f32 + 0.5) / SS as f32) / s;
                    let y = (py as f32 + (sy as f32 + 0.5) / SS as f32) / s;
                    if geo.inside(icon, x, y) {
                        hits += 1;
                    }
                }
            }
            out.push(((hits * 255 + SS * SS / 2) / (SS * SS)) as u8);
        }
    }
    out
}

/// Stroke width `t` and half width `h`, in unit-square coordinates.
struct Geo {
    t: f32,
    h: f32,
}

/// Distance from `(x, y)` to the segment `a`–`b`.
fn seg(x: f32, y: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let k = if len2 > 0.0 {
        (((x - a.0) * dx + (y - a.1) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (ex, ey) = (x - (a.0 + k * dx), y - (a.1 + k * dy));
    (ex * ex + ey * ey).sqrt()
}

/// Distance from `(x, y)` to the point `c`.
fn dist(x: f32, y: f32, c: (f32, f32)) -> f32 {
    let (dx, dy) = (x - c.0, y - c.1);
    (dx * dx + dy * dy).sqrt()
}

/// Whether `(x, y)` is on the outline of the box `x0..x1` × `y0..y1`.
fn outline(x: f32, y: f32, [x0, y0, x1, y1]: [f32; 4], t: f32) -> bool {
    let inside = x >= x0 && x < x1 && y >= y0 && y < y1;
    let hole = x >= x0 + t && x < x1 - t && y >= y0 + t && y < y1 - t;
    inside && !hole
}

impl Geo {
    fn inside(&self, icon: ChromeIcon, x: f32, y: f32) -> bool {
        let (t, h) = (self.t, self.h);
        match icon {
            ChromeIcon::Close => {
                let (a, b) = (h, 1.0 - h);
                seg(x, y, (a, a), (b, b)) <= h || seg(x, y, (b, a), (a, b)) <= h
            }
            ChromeIcon::Maximize => outline(x, y, [0.0, 0.0, 1.0, 1.0], t),
            ChromeIcon::Restore => {
                let front = [0.0, 0.25, 0.75, 1.0];
                let in_front = x < front[2] && y >= front[1];
                outline(x, y, front, t) || (!in_front && outline(x, y, [0.25, 0.0, 1.0, 0.75], t))
            }
            ChromeIcon::Minimize => (y - 0.5).abs() <= h,
            ChromeIcon::Add => (y - 0.5).abs() <= h || (x - 0.5).abs() <= h,
            ChromeIcon::ChevronDown => {
                let tip = (0.5, 0.72);
                seg(x, y, (h, 0.28), tip) <= h || seg(x, y, tip, (1.0 - h, 0.28)) <= h
            }
            ChromeIcon::Bell => {
                // Dome, a body widening towards the rim, the rim, the clapper.
                let dome = dist(x, y, (0.5, 0.32)) <= 0.22;
                let body = (0.32..=0.72).contains(&y) && {
                    let k = (y - 0.32) / 0.4;
                    (x - 0.5).abs() <= 0.22 + 0.14 * k * k
                };
                let rim = (0.68..=0.78).contains(&y) && (x - 0.5).abs() <= 0.42;
                let clapper = dist(x, y, (0.5, 0.86)) <= 0.1;
                dome || body || rim || clapper
            }
            ChromeIcon::Activity => dist(x, y, (0.5, 0.5)) <= 0.32,
            ChromeIcon::Search => {
                let ring = (dist(x, y, (0.4, 0.4)) - 0.32 + h).abs() <= h;
                let end = 1.0 - 1.5 * h;
                ring || seg(x, y, (0.64, 0.64), (end, end)) <= 1.5 * h
            }
            ChromeIcon::Eye => {
                // An almond outline between two parabolic lids, and a
                // filled pupil.
                let u = (x - 0.5) / 0.5;
                let lid = 0.34 * (1.0 - u * u);
                let outline = u.abs() <= 1.0 && ((y - 0.5).abs() - lid).abs() <= h;
                outline || dist(x, y, (0.5, 0.5)) <= 0.17
            }
            // Stand-in shapes until the round's render lane draws them.
            ChromeIcon::Check
            | ChromeIcon::Cross
            | ChromeIcon::Robot
            | ChromeIcon::RobotEyes
            | ChromeIcon::Shield
            | ChromeIcon::Record
            | ChromeIcon::Plug
            | ChromeIcon::People
            | ChromeIcon::Lock
            | ChromeIcon::Alert
            | ChromeIcon::Badge => dist(x, y, (0.5, 0.5)) <= 0.4,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [ChromeIcon; 10] = [
        ChromeIcon::Close,
        ChromeIcon::Maximize,
        ChromeIcon::Restore,
        ChromeIcon::Minimize,
        ChromeIcon::Add,
        ChromeIcon::ChevronDown,
        ChromeIcon::Bell,
        ChromeIcon::Activity,
        ChromeIcon::Search,
        ChromeIcon::Eye,
    ];

    fn at(m: &[u8], side: u16, x: u16, y: u16) -> u8 {
        m[usize::from(y) * usize::from(side) + usize::from(x)]
    }

    #[test]
    fn every_icon_draws_inside_its_square_at_every_size() {
        for side in [1u16, 5, 8, 10, 13, 16, 24, 40] {
            for icon in ALL {
                let m = icon_mask(icon, side, (side / 10).max(1));
                assert_eq!(m.len(), usize::from(side) * usize::from(side));
                assert!(m.iter().any(|&c| c > 0), "{icon:?} at {side} is empty");
                if side >= 8 {
                    assert!(m.contains(&0), "{icon:?} at {side} fills its square");
                }
            }
        }
    }

    #[test]
    fn shapes() {
        let s = 20;
        // Close: both diagonals, centre on, edge midpoints off; symmetric.
        let c = icon_mask(ChromeIcon::Close, s, 2);
        assert_eq!(at(&c, s, 10, 10), 255);
        assert!(at(&c, s, 0, 0) > 128 && at(&c, s, 19, 0) > 128);
        assert_eq!(at(&c, s, 10, 0), 0);
        for y in 0..s {
            for x in 0..s {
                assert_eq!(at(&c, s, x, y), at(&c, s, s - 1 - x, y));
            }
        }
        // Maximize: a 2 px outline.
        let m = icon_mask(ChromeIcon::Maximize, s, 2);
        assert_eq!((at(&m, s, 0, 10), at(&m, s, 1, 10)), (255, 255));
        assert_eq!(at(&m, s, 2, 10), 0);
        assert_eq!(at(&m, s, 10, 19), 255);
        // Minimize: one horizontal bar across the middle.
        let m = icon_mask(ChromeIcon::Minimize, s, 2);
        assert_eq!((at(&m, s, 0, 9), at(&m, s, 19, 10)), (255, 255));
        assert_eq!(at(&m, s, 10, 5), 0);
        // Add: a cross.
        let m = icon_mask(ChromeIcon::Add, s, 2);
        assert_eq!((at(&m, s, 10, 0), at(&m, s, 0, 10)), (255, 255));
        assert_eq!(at(&m, s, 3, 3), 0);
        // Activity: a dot.
        let m = icon_mask(ChromeIcon::Activity, s, 2);
        assert_eq!((at(&m, s, 10, 10), at(&m, s, 0, 0)), (255, 0));
        // Restore: the front square's bottom-left and the back square's
        // top-right corner are drawn; the back square is hidden behind the
        // front one.
        let m = icon_mask(ChromeIcon::Restore, s, 2);
        assert_eq!((at(&m, s, 0, 19), at(&m, s, 19, 0)), (255, 255));
        assert_eq!(at(&m, s, 5, 9), 0);
    }

    /// The stroke is the caller's, not a function of the size: a 1 px
    /// cross is 1 px wide in a 9 px and in a 33 px square.
    #[test]
    fn stroke_weight_does_not_grow_with_the_side() {
        for side in [9u16, 33] {
            let m = icon_mask(ChromeIcon::Add, side, 1);
            let mid = side / 2;
            let column: Vec<u8> = (0..side).map(|y| at(&m, side, 1, y)).collect();
            assert_eq!(
                column.iter().filter(|&&c| c > 0).count(),
                1,
                "{side}: {column:?}"
            );
            assert_eq!(at(&m, side, 1, mid), 255, "odd side, odd stroke: crisp");
        }
        let m = icon_mask(ChromeIcon::Maximize, 20, 2);
        assert_eq!((at(&m, 20, 1, 10), at(&m, 20, 2, 10)), (255, 0));
    }

    #[test]
    fn masks_are_deterministic() {
        for icon in ALL {
            assert_eq!(icon_mask(icon, 17, 2), icon_mask(icon, 17, 2));
        }
    }
}
