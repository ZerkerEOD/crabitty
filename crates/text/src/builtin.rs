//! Procedurally drawn glyphs: box drawing (U+2500..U+257F), block elements
//! (U+2580..U+259F) and the Powerline separators U+E0B0..U+E0B3.
//!
//! Font glyphs for these rarely fill the cell exactly at every size and
//! scale, which leaves gaps between rows in TUIs such as htop. Drawing them
//! from the cell metrics guarantees seamless joins (our choice; disabled by
//! `font.builtin_box_drawing = false`).
//!
//! Geometry (our choice, derived from the Unicode character names only):
//! a light line is the font's underline thickness (at least 1 px, at most a
//! quarter cell), a heavy line twice that, and a double line two light lines
//! separated by one light thickness. Lines are centred with integer
//! arithmetic, so a line lands on the same pixels in every cell of a size:
//! that is what makes rows and columns join without gaps. Arcs, diagonals and
//! the Powerline triangles are anti-aliased paths whose straight ends meet
//! the cell edges on the same pixels as the straight lines.

use zeno::{Cap, Command, Fill, Join, Mask, Point, Stroke, Style, Vector};

use crate::{CellMetrics, GlyphFormat, RasterizedGlyph};

/// Whether `c` is drawn procedurally when builtin drawing is enabled.
pub fn is_builtin(c: char) -> bool {
    matches!(c, '\u{2500}'..='\u{259F}' | '\u{E0B0}'..='\u{E0B3}')
}

/// Draws builtin glyph `c` for a cell of `metrics` (two cells when `wide`).
/// The bitmap covers the whole cell: left 0, top at the cell top. `None` for
/// a code point that is not builtin.
pub(crate) fn rasterize(c: char, metrics: &CellMetrics, wide: bool) -> Option<RasterizedGlyph> {
    if !is_builtin(c) {
        return None;
    }
    let mut canvas = Canvas::new(metrics, wide);
    let geo = Geo::new(metrics, canvas.w, canvas.h);
    let cp = u32::from(c);
    match cp {
        0x2504..=0x250B | 0x254C..=0x254F => dashes(&mut canvas, &geo, cp),
        0x256D..=0x2570 => arc(&mut canvas, &geo, cp),
        0x2571..=0x2573 => diagonal(&mut canvas, &geo, cp),
        0x2500..=0x257F => {
            let arms = ARMS[(cp - 0x2500) as usize];
            draw_arms(&mut canvas, &geo, arms);
        }
        0x2580..=0x259F => block(&mut canvas, cp),
        _ => powerline(&mut canvas, &geo, cp),
    }
    Some(canvas.finish(metrics))
}

/// The replacement box drawn for a cluster no face covers: a hollow
/// rectangle inset from the cell edges.
pub(crate) fn replacement_box(metrics: &CellMetrics, wide: bool) -> RasterizedGlyph {
    let mut canvas = Canvas::new(metrics, wide);
    let geo = Geo::new(metrics, canvas.w, canvas.h);
    let t = geo.t1;
    let ix = (canvas.w / 8).max(1);
    let iy = (canvas.h / 8).max(1);
    let (x0, x1, y0, y1) = (ix, canvas.w - ix, iy, canvas.h - iy);
    canvas.rect(x0, y0, x1, y0 + t, 255);
    canvas.rect(x0, y1 - t, x1, y1, 255);
    canvas.rect(x0, y0, x0 + t, y1, 255);
    canvas.rect(x1 - t, y0, x1, y1, 255);
    canvas.finish(metrics)
}

/// A coverage bitmap the size of the cell.
struct Canvas {
    w: i32,
    h: i32,
    px: Vec<u8>,
}

impl Canvas {
    fn new(m: &CellMetrics, wide: bool) -> Self {
        let w = i32::from(m.cell_width.max(1)) * if wide { 2 } else { 1 };
        let h = i32::from(m.cell_height.max(1));
        Self {
            w,
            h,
            px: vec![0; (w * h) as usize],
        }
    }

    /// Fills `[x0, x1) × [y0, y1)` (clipped) with at least `v`.
    fn rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, v: u8) {
        let (x0, x1) = (x0.clamp(0, self.w), x1.clamp(0, self.w));
        let (y0, y1) = (y0.clamp(0, self.h), y1.clamp(0, self.h));
        for y in y0..y1 {
            let row = (y * self.w) as usize;
            for x in x0..x1 {
                let p = &mut self.px[row + x as usize];
                *p = (*p).max(v);
            }
        }
    }

    /// Renders a path (pixel coordinates, y down) with `style`, combining
    /// coverage by maximum.
    fn path(&mut self, cmds: &[Command], style: Style<'_>) {
        let mut buf = vec![0u8; self.px.len()];
        Mask::new(cmds)
            .style(style)
            .size(self.w as u32, self.h as u32)
            .offset(Vector::ZERO)
            .render_into(&mut buf, None);
        for (p, v) in self.px.iter_mut().zip(buf) {
            *p = (*p).max(v);
        }
    }

    fn finish(self, m: &CellMetrics) -> RasterizedGlyph {
        RasterizedGlyph {
            width: self.w as u16,
            height: self.h as u16,
            left: 0,
            top: m.baseline as i16,
            format: GlyphFormat::Mask,
            data: self.px,
        }
    }
}

/// Line geometry for one cell size.
struct Geo {
    w: i32,
    h: i32,
    /// Light thickness.
    t1: i32,
    /// Heavy thickness.
    t2: i32,
    /// Gap between the two lines of a double line.
    gap: i32,
}

/// Arm weights: none, light, heavy, double.
const N: u8 = 0;
const L: u8 = 1;
const H: u8 = 2;
const D: u8 = 3;

/// Arm indices in [`ARMS`] entries.
const UP: usize = 0;
const RIGHT: usize = 1;
const DOWN: usize = 2;
const LEFT: usize = 3;

impl Geo {
    fn new(m: &CellMetrics, w: i32, h: i32) -> Self {
        let cw = i32::from(m.cell_width.max(1));
        let t1 = i32::from(m.underline_thickness)
            .min(cw / 4)
            .min(i32::from(m.cell_height) / 6)
            .max(1);
        Self {
            w,
            h,
            t1,
            t2: t1 * 2,
            gap: t1,
        }
    }

    fn t(&self, weight: u8) -> i32 {
        if weight == H { self.t2 } else { self.t1 }
    }

    /// Rows `[y0, y1)` of a single horizontal line.
    fn hband(&self, weight: u8) -> (i32, i32) {
        let t = self.t(weight);
        let y0 = (self.h - t) / 2;
        (y0, y0 + t)
    }

    /// Columns `[x0, x1)` of a single vertical line.
    fn vband(&self, weight: u8) -> (i32, i32) {
        let t = self.t(weight);
        let x0 = (self.w - t) / 2;
        (x0, x0 + t)
    }

    /// The two lines of a horizontal double line: (top, bottom).
    fn hdouble(&self) -> ((i32, i32), (i32, i32)) {
        let total = 2 * self.t1 + self.gap;
        let y0 = (self.h - total) / 2;
        ((y0, y0 + self.t1), (y0 + self.t1 + self.gap, y0 + total))
    }

    /// The two lines of a vertical double line: (left, right).
    fn vdouble(&self) -> ((i32, i32), (i32, i32)) {
        let total = 2 * self.t1 + self.gap;
        let x0 = (self.w - total) / 2;
        ((x0, x0 + self.t1), (x0 + self.t1 + self.gap, x0 + total))
    }

    /// Left edge of the vertical line of `weight` that a horizontal line
    /// meets; for a double line, its left (`a`) or right line.
    fn v_left(&self, weight: u8, a: bool) -> i32 {
        match weight {
            D if a => self.vdouble().0.0,
            D => self.vdouble().1.0,
            _ => self.vband(weight).0,
        }
    }

    fn v_right(&self, weight: u8, a: bool) -> i32 {
        match weight {
            D if a => self.vdouble().0.1,
            D => self.vdouble().1.1,
            _ => self.vband(weight).1,
        }
    }

    fn h_top(&self, weight: u8, a: bool) -> i32 {
        match weight {
            D if a => self.hdouble().0.0,
            D => self.hdouble().1.0,
            _ => self.hband(weight).0,
        }
    }

    fn h_bottom(&self, weight: u8, a: bool) -> i32 {
        match weight {
            D if a => self.hdouble().0.1,
            D => self.hdouble().1.1,
            _ => self.hband(weight).1,
        }
    }
}

/// Draws the lines from the cell centre to the edges given by `arms`
/// (up, right, down, left).
fn draw_arms(c: &mut Canvas, g: &Geo, arms: [u8; 4]) {
    let [u, r, d, l] = arms;
    let any_v = u != N || d != N;
    let any_h = l != N || r != N;
    let v_double = u == D || d == D;
    let h_double = l == D || r == D;

    // Horizontal arms.
    for (side, w, opposite) in [(RIGHT, r, l), (LEFT, l, r)] {
        if w == N {
            continue;
        }
        if w == D {
            let ((a0, a1), (b0, b1)) = g.hdouble();
            // Line A (top) turns towards the up arm, line B towards down.
            let (a_edge, b_edge) = if side == RIGHT {
                (
                    pick(u, d, g.w / 2, |w, near| g.v_left(w, !near)),
                    pick(d, u, g.w / 2, |w, near| g.v_left(w, !near)),
                )
            } else {
                (
                    pick(u, d, g.w / 2, |w, near| g.v_right(w, near)),
                    pick(d, u, g.w / 2, |w, near| g.v_right(w, near)),
                )
            };
            if side == RIGHT {
                c.rect(a_edge, a0, g.w, a1, 255);
                c.rect(b_edge, b0, g.w, b1, 255);
            } else {
                c.rect(0, a0, a_edge, a1, 255);
                c.rect(0, b0, b_edge, b1, 255);
            }
            continue;
        }
        let (y0, y1) = g.hband(w);
        let straight = |s| {
            if s == RIGHT {
                g.vband(w).0
            } else {
                g.vband(w).1
            }
        };
        let edge = if !any_v {
            straight(side)
        } else if v_double {
            if opposite != N {
                straight(side)
            } else if u != N && d != N {
                // A T into a double line stops at its near line.
                if side == RIGHT {
                    g.v_left(D, false)
                } else {
                    g.v_right(D, true)
                }
            } else if side == RIGHT {
                g.v_left(D, true)
            } else {
                g.v_right(D, false)
            }
        } else if side == RIGHT {
            [u, d]
                .into_iter()
                .filter(|w| *w != N)
                .map(|w| g.vband(w).0)
                .min()
                .unwrap_or(g.w / 2)
        } else {
            [u, d]
                .into_iter()
                .filter(|w| *w != N)
                .map(|w| g.vband(w).1)
                .max()
                .unwrap_or(g.w / 2)
        };
        if side == RIGHT {
            c.rect(edge, y0, g.w, y1, 255);
        } else {
            c.rect(0, y0, edge, y1, 255);
        }
    }

    // Vertical arms.
    for (side, w, opposite) in [(DOWN, d, u), (UP, u, d)] {
        if w == N {
            continue;
        }
        if w == D {
            let ((a0, a1), (b0, b1)) = g.vdouble();
            // Line A (left) turns towards the left arm, line B towards right.
            let (a_edge, b_edge) = if side == DOWN {
                (
                    pick(l, r, g.h / 2, |w, near| g.h_top(w, !near)),
                    pick(r, l, g.h / 2, |w, near| g.h_top(w, !near)),
                )
            } else {
                (
                    pick(l, r, g.h / 2, |w, near| g.h_bottom(w, near)),
                    pick(r, l, g.h / 2, |w, near| g.h_bottom(w, near)),
                )
            };
            if side == DOWN {
                c.rect(a0, a_edge, a1, g.h, 255);
                c.rect(b0, b_edge, b1, g.h, 255);
            } else {
                c.rect(a0, 0, a1, a_edge, 255);
                c.rect(b0, 0, b1, b_edge, 255);
            }
            continue;
        }
        let (x0, x1) = g.vband(w);
        let straight = |s| {
            if s == DOWN {
                g.hband(w).0
            } else {
                g.hband(w).1
            }
        };
        let edge = if !any_h {
            straight(side)
        } else if h_double {
            if opposite != N {
                straight(side)
            } else if l != N && r != N {
                if side == DOWN {
                    g.h_top(D, false)
                } else {
                    g.h_bottom(D, true)
                }
            } else if side == DOWN {
                g.h_top(D, true)
            } else {
                g.h_bottom(D, false)
            }
        } else if side == DOWN {
            [l, r]
                .into_iter()
                .filter(|w| *w != N)
                .map(|w| g.hband(w).0)
                .min()
                .unwrap_or(g.h / 2)
        } else {
            [l, r]
                .into_iter()
                .filter(|w| *w != N)
                .map(|w| g.hband(w).1)
                .max()
                .unwrap_or(g.h / 2)
        };
        if side == DOWN {
            c.rect(x0, edge, x1, g.h, 255);
        } else {
            c.rect(x0, 0, x1, edge, 255);
        }
    }
}

/// Where one line of a double arm ends: at the `near` perpendicular arm if
/// present (`near = true`), else at the `far` one, else at `centre`. The
/// closure maps (perpendicular weight, whether it is the near arm) to the
/// edge; it picks the matching line of a double perpendicular.
fn pick(near: u8, far: u8, centre: i32, edge: impl Fn(u8, bool) -> i32) -> i32 {
    if near != N {
        edge(near, true)
    } else if far != N {
        edge(far, false)
    } else {
        centre
    }
}

/// Dashed lines: U+2504..U+250B (triple and quadruple) and U+254C..U+254F
/// (double).
fn dashes(c: &mut Canvas, g: &Geo, cp: u32) {
    let (count, heavy, vertical) = match cp {
        0x2504 => (3, false, false),
        0x2505 => (3, true, false),
        0x2506 => (3, false, true),
        0x2507 => (3, true, true),
        0x2508 => (4, false, false),
        0x2509 => (4, true, false),
        0x250A => (4, false, true),
        0x250B => (4, true, true),
        0x254C => (2, false, false),
        0x254D => (2, true, false),
        0x254E => (2, false, true),
        _ => (2, true, true),
    };
    let weight = if heavy { H } else { L };
    let len = if vertical { g.h } else { g.w };
    let gap = (len / (count * 4)).max(1);
    for i in 0..count {
        let s = i * len / count + gap / 2;
        let e = (i + 1) * len / count - (gap - gap / 2);
        if vertical {
            let (x0, x1) = g.vband(weight);
            c.rect(x0, s, x1, e, 255);
        } else {
            let (y0, y1) = g.hband(weight);
            c.rect(s, y0, e, y1, 255);
        }
    }
}

/// Light arcs U+256D..U+2570: a quarter circle joining the centre lines.
fn arc(c: &mut Canvas, g: &Geo, cp: u32) {
    let (vx0, vx1) = g.vband(L);
    let (hy0, hy1) = g.hband(L);
    let xc = (vx0 + vx1) as f32 / 2.0;
    let yc = (hy0 + hy1) as f32 / 2.0;
    let (w, h) = (g.w as f32, g.h as f32);
    // Down/up and right/left, per the character names.
    let (down, right) = match cp {
        0x256D => (true, true),
        0x256E => (true, false),
        0x256F => (false, false),
        _ => (false, true),
    };
    let rx = if right { w - xc } else { xc };
    let ry = if down { h - yc } else { yc };
    // The arc ends at least one pixel before the cell edges, so the edge
    // pixels are drawn by the straight segments only and match the lines.
    let r = (rx - 1.0).min(ry - 1.0).min(w / 2.0).max(0.5);
    let sy = if down { 1.0 } else { -1.0 };
    let sx = if right { 1.0 } else { -1.0 };
    // Cubic approximation of a quarter circle.
    let k = 0.552_284_8_f32;
    let start_y = if down { h + 1.0 } else { -1.0 };
    let end_x = if right { w + 1.0 } else { -1.0 };
    let cmds = [
        Command::MoveTo(Point::new(xc, start_y)),
        Command::LineTo(Point::new(xc, yc + sy * r)),
        Command::CurveTo(
            Point::new(xc, yc + sy * r * (1.0 - k)),
            Point::new(xc + sx * r * (1.0 - k), yc),
            Point::new(xc + sx * r, yc),
        ),
        Command::LineTo(Point::new(end_x, yc)),
    ];
    let mut stroke = Stroke::new(g.t1 as f32);
    stroke.cap(Cap::Butt).join(Join::Round);
    c.path(&cmds, Style::Stroke(stroke));
}

/// Light diagonals U+2571..U+2573, extended past the corners so that
/// neighbouring cells continue the line.
fn diagonal(c: &mut Canvas, g: &Geo, cp: u32) {
    let (w, h) = (g.w as f32, g.h as f32);
    let (dx, dy) = (w / h.max(1.0), 1.0);
    let mut stroke = Stroke::new(g.t1 as f32);
    stroke.cap(Cap::Butt);
    if cp == 0x2571 || cp == 0x2573 {
        let cmds = [
            Command::MoveTo(Point::new(w + dx, -dy)),
            Command::LineTo(Point::new(-dx, h + dy)),
        ];
        c.path(&cmds, Style::Stroke(stroke));
    }
    if cp == 0x2572 || cp == 0x2573 {
        let cmds = [
            Command::MoveTo(Point::new(-dx, -dy)),
            Command::LineTo(Point::new(w + dx, h + dy)),
        ];
        c.path(&cmds, Style::Stroke(stroke));
    }
}

/// Block elements U+2580..U+259F. Splits are rounded once and shared by
/// complementary blocks (upper half and lower half tile the cell exactly).
fn block(c: &mut Canvas, cp: u32) {
    let (w, h) = (c.w, c.h);
    // Rows covered by the lower n eighths, and columns by the left n eighths.
    let lower = |n: i32| h - (h * n + 4) / 8;
    let left = |n: i32| (w * n + 4) / 8;
    let mid_y = lower(4);
    let mid_x = left(4);
    match cp {
        0x2580 => c.rect(0, 0, w, mid_y, 255),
        0x2581..=0x2588 => {
            let n = (cp - 0x2580) as i32;
            c.rect(0, lower(n), w, h, 255);
        }
        0x2589..=0x258F => {
            let n = (0x2590 - cp) as i32;
            c.rect(0, 0, left(n), h, 255);
        }
        0x2590 => c.rect(mid_x, 0, w, h, 255),
        0x2591 => c.rect(0, 0, w, h, 64),
        0x2592 => c.rect(0, 0, w, h, 128),
        0x2593 => c.rect(0, 0, w, h, 191),
        0x2594 => c.rect(0, 0, w, h - lower(1), 255),
        0x2595 => c.rect(w - left(1), 0, w, h, 255),
        _ => {
            // Quadrants: bits upper-left, upper-right, lower-left, lower-right.
            let bits: u8 = match cp {
                0x2596 => 0b0010,
                0x2597 => 0b0001,
                0x2598 => 0b1000,
                0x2599 => 0b1011,
                0x259A => 0b1001,
                0x259B => 0b1110,
                0x259C => 0b1101,
                0x259D => 0b0100,
                0x259E => 0b0110,
                _ => 0b0111,
            };
            if bits & 0b1000 != 0 {
                c.rect(0, 0, mid_x, mid_y, 255);
            }
            if bits & 0b0100 != 0 {
                c.rect(mid_x, 0, w, mid_y, 255);
            }
            if bits & 0b0010 != 0 {
                c.rect(0, mid_y, mid_x, h, 255);
            }
            if bits & 0b0001 != 0 {
                c.rect(mid_x, mid_y, w, h, 255);
            }
        }
    }
}

/// Powerline separators: solid triangles U+E0B0 (pointing right) and U+E0B2
/// (pointing left), thin chevrons U+E0B1 and U+E0B3.
fn powerline(c: &mut Canvas, g: &Geo, cp: u32) {
    let (w, h) = (g.w as f32, g.h as f32);
    let (tip, base) = if cp == 0xE0B0 || cp == 0xE0B1 {
        (w, 0.0)
    } else {
        (0.0, w)
    };
    if cp == 0xE0B0 || cp == 0xE0B2 {
        let cmds = [
            Command::MoveTo(Point::new(base, 0.0)),
            Command::LineTo(Point::new(tip, h / 2.0)),
            Command::LineTo(Point::new(base, h)),
            Command::Close,
        ];
        c.path(&cmds, Style::Fill(Fill::NonZero));
    } else {
        let cmds = [
            Command::MoveTo(Point::new(base, -1.0)),
            Command::LineTo(Point::new(tip, h / 2.0)),
            Command::LineTo(Point::new(base, h + 1.0)),
        ];
        let mut stroke = Stroke::new(g.t1 as f32);
        stroke.cap(Cap::Butt).join(Join::Miter);
        c.path(&cmds, Style::Stroke(stroke));
    }
}

/// The arm weights of a line character U+2500..U+257F, for tests.
#[cfg(test)]
pub(crate) fn arms_of(cp: u32) -> [u8; 4] {
    ARMS[(cp - 0x2500) as usize]
}

/// Arms (up, right, down, left) of U+2500..U+257F; entries for dashes, arcs
/// and diagonals are unused (drawn by their own functions).
#[rustfmt::skip]
const ARMS: [[u8; 4]; 128] = [
    // 2500 ─ ━ │ ┃ ┄ ┅ ┆ ┇
    [N,L,N,L], [N,H,N,H], [L,N,L,N], [H,N,H,N], [N;4], [N;4], [N;4], [N;4],
    // 2508 ┈ ┉ ┊ ┋ ┌ ┍ ┎ ┏
    [N;4], [N;4], [N;4], [N;4], [N,L,L,N], [N,H,L,N], [N,L,H,N], [N,H,H,N],
    // 2510 ┐ ┑ ┒ ┓ └ ┕ ┖ ┗
    [N,N,L,L], [N,N,L,H], [N,N,H,L], [N,N,H,H], [L,L,N,N], [L,H,N,N], [H,L,N,N], [H,H,N,N],
    // 2518 ┘ ┙ ┚ ┛ ├ ┝ ┞ ┟
    [L,N,N,L], [L,N,N,H], [H,N,N,L], [H,N,N,H], [L,L,L,N], [L,H,L,N], [H,L,L,N], [L,L,H,N],
    // 2520 ┠ ┡ ┢ ┣ ┤ ┥ ┦ ┧
    [H,L,H,N], [H,H,L,N], [L,H,H,N], [H,H,H,N], [L,N,L,L], [L,N,L,H], [H,N,L,L], [L,N,H,L],
    // 2528 ┨ ┩ ┪ ┫ ┬ ┭ ┮ ┯
    [H,N,H,L], [H,N,L,H], [L,N,H,H], [H,N,H,H], [N,L,L,L], [N,L,L,H], [N,H,L,L], [N,H,L,H],
    // 2530 ┰ ┱ ┲ ┳ ┴ ┵ ┶ ┷
    [N,L,H,L], [N,L,H,H], [N,H,H,L], [N,H,H,H], [L,L,N,L], [L,L,N,H], [L,H,N,L], [L,H,N,H],
    // 2538 ┸ ┹ ┺ ┻ ┼ ┽ ┾ ┿
    [H,L,N,L], [H,L,N,H], [H,H,N,L], [H,H,N,H], [L,L,L,L], [L,L,L,H], [L,H,L,L], [L,H,L,H],
    // 2540 ╀ ╁ ╂ ╃ ╄ ╅ ╆ ╇
    [H,L,L,L], [L,L,H,L], [H,L,H,L], [H,L,L,H], [H,H,L,L], [L,L,H,H], [L,H,H,L], [H,H,L,H],
    // 2548 ╈ ╉ ╊ ╋ ╌ ╍ ╎ ╏
    [L,H,H,H], [H,L,H,H], [H,H,H,L], [H,H,H,H], [N;4], [N;4], [N;4], [N;4],
    // 2550 ═ ║ ╒ ╓ ╔ ╕ ╖ ╗
    [N,D,N,D], [D,N,D,N], [N,D,L,N], [N,L,D,N], [N,D,D,N], [N,N,L,D], [N,N,D,L], [N,N,D,D],
    // 2558 ╘ ╙ ╚ ╛ ╜ ╝ ╞ ╟
    [L,D,N,N], [D,L,N,N], [D,D,N,N], [L,N,N,D], [D,N,N,L], [D,N,N,D], [L,D,L,N], [D,L,D,N],
    // 2560 ╠ ╡ ╢ ╣ ╤ ╥ ╦ ╧
    [D,D,D,N], [L,N,L,D], [D,N,D,L], [D,N,D,D], [N,D,L,D], [N,L,D,L], [N,D,D,D], [L,D,N,D],
    // 2568 ╨ ╩ ╪ ╫ ╬ ╭ ╮ ╯
    [D,L,N,L], [D,D,N,D], [L,D,L,D], [D,L,D,L], [D,D,D,D], [N;4], [N;4], [N;4],
    // 2570 ╰ ╱ ╲ ╳ ╴ ╵ ╶ ╷
    [N;4], [N;4], [N;4], [N;4], [N,N,N,L], [L,N,N,N], [N,L,N,N], [N,N,L,N],
    // 2578 ╸ ╹ ╺ ╻ ╼ ╽ ╾ ╿
    [N,N,N,H], [H,N,N,N], [N,H,N,N], [N,N,H,N], [N,H,N,L], [L,N,H,N], [N,L,N,H], [H,N,L,N],
];
