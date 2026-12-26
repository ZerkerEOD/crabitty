//! Procedural chrome icons (daily-driver spec 4.3): coverage masks drawn
//! from geometry, like the text crate's box drawing. No icon font, no icon
//! theme, no file is read.
//!
//! Every icon fills a `side` × `side` square. Shapes are defined on the unit
//! square and sampled 4 × 4 times per pixel; strokes are `stroke` pixels
//! wide, one weight for every icon of a frame (the renderer ties it to the
//! surface scale, not to the icon's size, so a caption glyph is no heavier
//! than a tab's close button). All arithmetic is `f32` with `+ - * /`,
//! `sqrt`, `floor`, `round` and the remainder of whole numbers only (each
//! exact or correctly rounded), so masks are identical on every platform. Straight edges of the status
//! icons are moved onto whole pixels (`Geo::edge`, `Geo::mid`) so they
//! stay crisp at 9 to 24 pixels.

use crate::ChromeIcon;

/// Samples per pixel along each axis.
const SS: u32 = 4;

/// The coverage mask of `icon` in a `side` × `side` square with strokes
/// `stroke` pixels wide (at least 1, at most half the side), rows top to
/// bottom.
pub(crate) fn icon_mask(icon: ChromeIcon, side: u16, stroke: u16) -> Vec<u8> {
    let n = u32::from(side.max(1));
    let s = n as f32;
    let geo = Geo::new(side, stroke);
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

/// Stroke width `t` and half width `h`, in unit-square coordinates; the
/// side `n` in pixels, and whether the stroke is an odd number of pixels.
struct Geo {
    t: f32,
    h: f32,
    n: f32,
    odd: bool,
}

impl Geo {
    fn new(side: u16, stroke: u16) -> Self {
        let s = f32::from(side.max(1));
        let stroke = f32::from(stroke).clamp(1.0, (s / 2.0).max(1.0));
        Self {
            t: stroke / s,
            h: stroke / s / 2.0,
            n: s,
            odd: stroke.round() as u32 % 2 == 1,
        }
    }

    /// `v` moved to the nearest pixel edge.
    fn edge(&self, v: f32) -> f32 {
        (v * self.n + 0.5).floor() / self.n
    }

    /// The centre of a stroke near `v` whose sides fall on pixel edges.
    fn mid(&self, v: f32) -> f32 {
        if self.odd {
            ((v * self.n).floor() + 0.5) / self.n
        } else {
            self.edge(v)
        }
    }

    /// The robot's visor, one wide slot on whole pixels: cut out of
    /// [`ChromeIcon::Robot`], drawn by [`ChromeIcon::RobotEyes`]. Two
    /// pixels high at the least; below five pixels there is no room for
    /// it and the helmet stays whole.
    fn robot_eyes(&self, x: f32, y: f32) -> bool {
        let top = self.edge(ROBOT_VISOR_TOP);
        let high = self.edge(ROBOT_VISOR).max(2.0 / self.n);
        let side = self.edge(ROBOT_VISOR_SIDE);
        self.n >= 5.0 && in_box(x, y, [side, top, 1.0 - side, top + high])
    }
}

/// Where the robot's visor starts, how high it is, and how far it stays
/// from the sides (of the side).
const ROBOT_VISOR_TOP: f32 = 0.48;
const ROBOT_VISOR: f32 = 0.14;
const ROBOT_VISOR_SIDE: f32 = 0.26;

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

/// Whether `(x, y)` is in the box `x0..x1` × `y0..y1`.
fn in_box(x: f32, y: f32, [x0, y0, x1, y1]: [f32; 4]) -> bool {
    (x0..x1).contains(&x) && (y0..y1).contains(&y)
}

/// Whether `(x, y)` is in the box `b` with its corners rounded by `r`.
fn rounded(x: f32, y: f32, b: [f32; 4], r: f32) -> bool {
    let near = (x.max(b[0] + r).min(b[2] - r), y.max(b[1] + r).min(b[3] - r));
    in_box(x, y, b) && dist(x, y, near) <= r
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
            ChromeIcon::Check => {
                // As heavy as the magnifier's handle.
                let w = 1.5 * h;
                let (a, b, c) = ((0.08 + w, 0.5), (0.38, 0.82 - w), (0.92 - w, 0.18));
                seg(x, y, a, b) <= w || seg(x, y, b, c) <= w
            }
            ChromeIcon::Cross => {
                // Shorter than `Close`, half as heavy again.
                let w = 1.5 * h;
                let (a, b) = (0.08 + w, 0.92 - w);
                seg(x, y, (a, a), (b, b)) <= w || seg(x, y, (b, a), (a, b)) <= w
            }
            ChromeIcon::Robot => {
                // A helmet: a dome on straight sides, an ear piece on each
                // side; the visor is a hole for `RobotEyes`.
                let (l, top) = (self.edge(0.14), self.edge(0.1));
                let r = 0.5 - l;
                let cy = top + r;
                let dome = y < cy && dist(x, y, (0.5, cy)) <= r;
                let lower = in_box(x, y, [l, cy - 0.01, 1.0 - l, self.edge(0.94)]);
                let ear = self.edge(0.02);
                let ears = in_box(x, y, [ear, self.edge(0.44), 1.0 - ear, self.edge(0.7)]);
                (dome || lower || ears) && !self.robot_eyes(x, y)
            }
            ChromeIcon::RobotEyes => self.robot_eyes(x, y),
            ChromeIcon::Shield => {
                // Straight sides, then (1 - k²) of the half width k of the
                // way down to the point, as four lines each side.
                let (l, top) = (self.mid(0.14), self.mid(0.08));
                let r = 1.0 - l;
                let (m, b, w) = (0.46, 0.94 - h, r - 0.5);
                let mut on = seg(x, y, (l, top), (r, top)) <= h
                    || seg(x, y, (l, top), (l, m)) <= h
                    || seg(x, y, (r, top), (r, m)) <= h;
                let mut was = w;
                for k in [0.25f32, 0.5, 0.75, 1.0] {
                    let (y0, y1) = (m + (b - m) * (k - 0.25), m + (b - m) * k);
                    let now = w * (1.0 - k * k);
                    on = on
                        || seg(x, y, (0.5 + was, y0), (0.5 + now, y1)) <= h
                        || seg(x, y, (0.5 - was, y0), (0.5 - now, y1)) <= h;
                    was = now;
                }
                on
            }
            ChromeIcon::Record => {
                let d = dist(x, y, (0.5, 0.5));
                (d - 0.5 + h).abs() <= h || d <= 0.24
            }
            ChromeIcon::Plug => {
                // Two prongs, a body narrowing to the cord, the cord.
                let p = self.mid(0.36);
                let (top, bottom, neck) = (self.edge(0.3), self.edge(0.62), self.edge(0.8));
                let prongs = ((x - p).abs() <= h || (x - (1.0 - p)).abs() <= h)
                    && (self.edge(0.04)..top).contains(&y);
                let side = self.edge(0.18);
                let body = rounded(x, y, [side, top, 1.0 - side, bottom], 0.1);
                // Half width 0.32 at the body, 0.12 at the neck.
                let taper = (bottom - 0.01..neck).contains(&y)
                    && (x - 0.5).abs() * (neck - bottom)
                        <= 0.32 * (neck - bottom) - 0.2 * (y - bottom);
                let cord = (x - self.mid(0.5)).abs() <= h && (self.edge(0.7)..1.0).contains(&y);
                prongs || body || taper || cord
            }
            ChromeIcon::People => {
                // Two heads and shoulders; the shoulders behind stop a
                // stroke away from the ones in front.
                let bottom = self.edge(0.94);
                let (fx, bx) = (self.mid(0.34), self.mid(0.76));
                let (front_top, back_top) = (self.edge(0.62), self.edge(0.52));
                let (fh, bh) = (fx.min(0.31), (1.0 - bx).min(0.23));
                let shoulders = |cx: f32, top: f32, half: f32, grow: f32| {
                    let b = [cx - half - grow, top - grow, cx + half + grow, 1.4];
                    rounded(x, y, b, half + grow)
                };
                let front = dist(x, y, (fx, 0.37)) <= 0.15
                    || (shoulders(fx, front_top, fh, 0.0) && y < bottom);
                let back = dist(x, y, (bx, 0.29)) <= 0.12
                    || (shoulders(bx, back_top, bh, 0.0)
                        && y < bottom
                        && !shoulders(fx, front_top, fh, t));
                front || back
            }
            ChromeIcon::Lock => {
                // A shackle (half a ring on two legs) over a body with a
                // keyhole.
                let l = self.mid(0.28);
                let r = 0.5 - l;
                let cy = self.mid(0.08) + r;
                let body = [
                    self.edge(0.12),
                    self.edge(0.46),
                    1.0 - self.edge(0.12),
                    self.edge(0.94),
                ];
                let arc = y <= cy && (dist(x, y, (0.5, cy)) - r).abs() <= h;
                let legs = ((x - l).abs() <= h || (x - (1.0 - l)).abs() <= h)
                    && (cy..body[1]).contains(&y);
                let m = self.mid(0.5);
                let hole = in_box(x, y, [m - h, self.edge(0.6), m + h, self.edge(0.78)]);
                arc || legs || (in_box(x, y, body) && !hole)
            }
            ChromeIcon::Alert => {
                // A filled triangle with the mark cut out of it; below five
                // pixels the mark would take the whole triangle.
                let (apex, base) = (self.edge(0.04), self.edge(0.94));
                let tri = (apex..base).contains(&y)
                    && (x - 0.5).abs() <= 0.5 * (y - apex) / (base - apex);
                let dot = self.edge(0.74);
                let mark = self.n >= 5.0
                    && (x - self.mid(0.5)).abs() <= h
                    && ((self.edge(0.38)..self.edge(0.66)).contains(&y)
                        || (dot..dot + t).contains(&y));
                tri && !mark
            }
            ChromeIcon::Badge => {
                // As large as fits around its centre, 0.18 at the most.
                let c = (self.mid(0.82), self.mid(0.18));
                dist(x, y, c) <= 0.18f32.min(1.0 - c.0).min(c.1)
            }
            ChromeIcon::Branch => {
                // A trunk between two dots, and a third dot beside it whose
                // line comes straight down, then slants into the trunk.
                let (l, r) = (self.mid(0.26), self.mid(0.76));
                let dot = 0.15;
                let (top, side, bottom) = (0.17, 0.27, 0.83);
                dist(x, y, (l, top)) <= dot
                    || dist(x, y, (l, bottom)) <= dot
                    || dist(x, y, (r, side)) <= dot
                    || seg(x, y, (l, top), (l, bottom)) <= h
                    || seg(x, y, (r, side), (r, 0.46)) <= h
                    || seg(x, y, (r, 0.46), (l, 0.68)) <= h
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [ChromeIcon; 22] = [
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
        ChromeIcon::Check,
        ChromeIcon::Cross,
        ChromeIcon::Robot,
        ChromeIcon::RobotEyes,
        ChromeIcon::Shield,
        ChromeIcon::Record,
        ChromeIcon::Plug,
        ChromeIcon::People,
        ChromeIcon::Lock,
        ChromeIcon::Alert,
        ChromeIcon::Badge,
        ChromeIcon::Branch,
    ];

    /// The icons of the status pills.
    const STATUS: [ChromeIcon; 12] = [
        ChromeIcon::Check,
        ChromeIcon::Cross,
        ChromeIcon::Robot,
        ChromeIcon::RobotEyes,
        ChromeIcon::Shield,
        ChromeIcon::Record,
        ChromeIcon::Plug,
        ChromeIcon::People,
        ChromeIcon::Lock,
        ChromeIcon::Alert,
        ChromeIcon::Badge,
        ChromeIcon::Branch,
    ];

    /// The sides and strokes the pills draw at the usual scales (the
    /// renderer gives the side the stroke's parity).
    const PILL_SIZES: [(u16, u16); 8] = [
        (9, 1),
        (11, 1),
        (13, 1),
        (15, 1),
        (14, 2),
        (18, 2),
        (20, 2),
        (24, 2),
    ];

    fn at(m: &[u8], side: u16, x: u16, y: u16) -> u8 {
        m[usize::from(y) * usize::from(side) + usize::from(x)]
    }

    #[test]
    fn every_icon_draws_inside_its_square_at_every_size() {
        for side in [1u16, 5, 8, 10, 13, 16, 24, 40] {
            for icon in ALL {
                // The visor needs five pixels.
                if icon == ChromeIcon::RobotEyes && side < 5 {
                    continue;
                }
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

    /// Every status icon has ink at 10, 13 and 20 pixels, and no part of
    /// its shape lies outside the unit square. If one did, the edge of the
    /// square would cut it off, or a mask would be empty.
    #[test]
    fn status_icons_have_ink_and_stay_in_their_square() {
        for (side, stroke) in [(10u16, 1u16), (13, 1), (20, 2)] {
            let geo = Geo::new(side, stroke);
            for icon in STATUS {
                let m = icon_mask(icon, side, stroke);
                assert!(m.iter().any(|&c| c > 0), "{icon:?} at {side} is empty");
                for i in -40..=240 {
                    let v = i as f32 / 200.0;
                    for o in [-0.04f32, -0.001, 1.001, 1.04] {
                        assert!(
                            !geo.inside(icon, o, v) && !geo.inside(icon, v, o),
                            "{icon:?} at {side} reaches outside its square near ({o}, {v})"
                        );
                    }
                }
            }
        }
    }

    /// The robot's visor lies inside the helmet's outline box, is drawn
    /// whole, and shares no pixel with the helmet. If they shared one, the
    /// red would be drawn over body ink there (a smudge); if it lay
    /// elsewhere, the two layers would not register.
    #[test]
    fn the_robots_visor_fills_the_hole_in_the_helmet() {
        let ink_box = |m: &[u8], side: u16| {
            let mut b = [side, side, 0, 0];
            for y in 0..side {
                for x in 0..side {
                    if at(m, side, x, y) > 0 {
                        b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
                    }
                }
            }
            b
        };
        for (side, stroke) in PILL_SIZES {
            let head = icon_mask(ChromeIcon::Robot, side, stroke);
            let eyes = icon_mask(ChromeIcon::RobotEyes, side, stroke);
            assert!(eyes.iter().any(|&c| c > 0), "no visor at {side}");
            let (h, e) = (ink_box(&head, side), ink_box(&eyes, side));
            assert!(
                e[0] >= h[0] && e[1] >= h[1] && e[2] <= h[2] && e[3] <= h[3],
                "visor {e:?} outside the helmet {h:?} at {side}"
            );
            for (i, (&a, &b)) in head.iter().zip(&eyes).enumerate() {
                assert!(a == 0 || b == 0, "pixel {i} is in both layers at {side}");
            }
            assert!(
                eyes.iter().all(|&c| c == 0 || c == 255),
                "the visor is not on whole pixels at {side}"
            );
        }
    }

    /// The badge keeps to the top right quarter, so it marks the corner of
    /// the icon under it and never covers its middle.
    #[test]
    fn badge_stays_in_the_top_right_quarter() {
        for (side, stroke) in PILL_SIZES {
            let m = icon_mask(ChromeIcon::Badge, side, stroke);
            assert!(m.iter().any(|&c| c > 0), "no badge at {side}");
            for y in 0..side {
                for x in 0..side {
                    if at(&m, side, x, y) > 0 {
                        assert!(
                            2 * x >= side && 2 * (y + 1) <= side,
                            "badge ink at ({x}, {y}) of {side}"
                        );
                    }
                }
            }
        }
    }

    /// `Cross` (disconnected) carries more ink than `Close` at every pill
    /// size. If it did not, it would read as a tab's close button.
    #[test]
    fn cross_is_heavier_than_close() {
        let ink = |m: Vec<u8>| m.iter().map(|&c| u32::from(c)).sum::<u32>();
        for (side, stroke) in PILL_SIZES {
            let cross = ink(icon_mask(ChromeIcon::Cross, side, stroke));
            let close = ink(icon_mask(ChromeIcon::Close, side, stroke));
            assert!(cross > close, "{side}: cross {cross}, close {close}");
        }
    }

    /// The branch icon keeps its three dots apart and its trunk whole at
    /// every pill size. If a dot ran into another, or the trunk broke, it
    /// would read as a blot or as two loose marks.
    #[test]
    fn the_branch_shows_three_dots_and_a_trunk() {
        for (side, stroke) in PILL_SIZES {
            let m = icon_mask(ChromeIcon::Branch, side, stroke);
            let px = |v: f32| (v * f32::from(side)) as u16;
            let trunk = px(0.26);
            for y in px(0.17)..=px(0.83) {
                assert!(
                    at(&m, side, trunk, y) >= 128,
                    "the trunk breaks at {y} of {side}"
                );
            }
            // The dot beside the trunk is there, with a gap between them.
            assert!(at(&m, side, px(0.76), px(0.27)) >= 200, "{side}");
            let row = px(0.27);
            assert!(
                (trunk..px(0.76)).any(|x| at(&m, side, x, row) == 0),
                "the dots run together at {side}"
            );
            // Nothing beside the foot of the trunk.
            assert_eq!(at(&m, side, px(0.76), px(0.9)), 0, "{side}");
        }
    }

    #[test]
    fn masks_are_deterministic() {
        for icon in ALL {
            assert_eq!(icon_mask(icon, 17, 2), icon_mask(icon, 17, 2));
        }
    }
}
