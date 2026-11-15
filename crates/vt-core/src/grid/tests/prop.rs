//! Deterministic pseudo-random operation sequences with invariant checks
//! after every operation. The generator is a tiny xorshift (no dependency);
//! the same driver is meant to seed the `grid_ops` fuzz target.

use super::*;
use crate::grid::ops::Anchor;
use crate::grid::{Color, HyperlinkId, LineAttr, PromptKind, PromptMark};

/// xorshift64* (Vigna). Deterministic on every platform.
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub(crate) fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform-ish in `0..n` (`n > 0`).
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    /// A coordinate: usually inside `0..n`, sometimes just outside or wild.
    pub(crate) fn coord(&mut self, n: u16) -> u16 {
        match self.below(16) {
            0 => u16::MAX - self.below(3) as u16,
            1 => n.saturating_add(self.below(3) as u16),
            _ => self.below(u64::from(n)) as u16,
        }
    }

    pub(crate) fn pick<T: Copy>(&mut self, v: &[T]) -> T {
        v[self.below(v.len() as u64) as usize]
    }
}

const CHARS: &[char] = &['a', 'Z', '\u{4E2D}', '\u{1F600}', '\u{301}', ' ', '\u{E9}'];

/// Applies one random operation. Returns the active row it targeted, if the
/// operation is a single-row edit that must leave that row damaged.
pub(crate) fn random_op(g: &mut Grid, rng: &mut Rng, styles: &mut Vec<StyleId>) -> Option<u16> {
    let size = g.size();
    let (cols, rows) = (size.cols, size.rows);
    let style = rng.pick(styles);
    let region = |rng: &mut Rng| {
        if rng.below(3) == 0 {
            Region::full(size)
        } else {
            let top = rng.coord(rows);
            let left = rng.coord(cols);
            Region {
                top,
                bottom: top.saturating_add(rng.below(u64::from(rows) + 1) as u16),
                left,
                right: left.saturating_add(rng.below(u64::from(cols) + 1) as u16),
            }
        }
    };
    let row = rng.coord(rows);
    let col = rng.coord(cols);
    let n = if rng.below(8) == 0 {
        u16::MAX
    } else {
        rng.below(u64::from(cols.max(rows)) + 2) as u16
    };
    let in_range = row < rows && col < cols;
    match rng.below(26) {
        0..=3 => {
            let len = rng.below(u64::from(cols) + 3) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| 0x20 + rng.below(0x60) as u8).collect();
            let right = rng.coord(cols);
            let w = g.write_ascii(row, col, right, &bytes, style);
            return (w > 0).then_some(row);
        }
        4..=6 => {
            let c = rng.pick(CHARS);
            let width = rng.below(3) as u8;
            let flags = CellFlags::from_bits(rng.below(64) as u16);
            g.write_char(row, col, c, width, style, flags);
        }
        7 => {
            let c = rng.pick(CHARS);
            let max = rng.below(6) as usize;
            if g.append_to_cluster(row, col, c, max) {
                return Some(row);
            }
        }
        8 => {
            let right = rng.coord(cols);
            if g.widen_cluster(row, col, right) {
                return Some(row);
            }
        }
        9 => g.set_wrap_spacer(row, col, style),
        10 => g.set_wrapped(row, rng.below(2) == 0),
        11 | 12 => {
            let end = col.saturating_add(rng.below(u64::from(cols) + 2) as u16);
            g.erase(row, col..end, style, rng.below(3) == 0);
            return (in_range && end > col).then_some(row);
        }
        13 => {
            let right = rng.coord(cols);
            g.insert_blanks(row, col, right, n, style);
        }
        14 => {
            let right = rng.coord(cols);
            g.delete_cells(row, col, right, n, style);
        }
        15 | 16 => g.scroll_up(region(rng), n, style),
        17 => g.scroll_down(region(rng), n, style),
        18 => g.delete_lines(region(rng), n, style),
        19 => {
            let attr = rng.pick(&[
                LineAttr::Single,
                LineAttr::DoubleWidth,
                LineAttr::DoubleHeightTop,
                LineAttr::DoubleHeightBottom,
            ]);
            g.set_line_attr(row, attr);
        }
        20 => {
            let end = col.saturating_add(rng.below(u64::from(cols) + 2) as u16);
            let link = HyperlinkId::new(rng.below(4) as u32);
            g.set_hyperlink(row, col..end, link);
        }
        21 => g.add_prompt_mark(
            row,
            PromptMark {
                kind: PromptKind::PromptStart,
                col,
                exit_code: None,
            },
        ),
        22 => {
            // A new style; old ones become garbage over time.
            let i = rng.next() as u32;
            let id = g.intern_style(&Style {
                fg: Color::Rgb(i as u8, (i >> 8) as u8, (i >> 16) as u8),
                ..Style::DEFAULT
            });
            if styles.len() < 6 {
                styles.push(id);
            } else {
                let k = rng.below(styles.len() as u64) as usize;
                styles[k] = id;
            }
            let want = Color::Rgb(i as u8, (i >> 8) as u8, (i >> 16) as u8);
            assert_eq!(g.styles().get(id).fg, want);
        }
        23 => {
            if rng.below(4) == 0 {
                let size = Size::new(
                    1 + rng.below(u64::from(cols) + 6) as u16,
                    1 + rng.below(u64::from(rows) + 6) as u16,
                );
                let mut anchors = [
                    Anchor {
                        row: rng.coord(rows),
                        col: rng.coord(cols),
                    },
                    Anchor {
                        row: rng.coord(rows),
                        col: rng.coord(cols),
                    },
                ];
                g.resize(size, &mut anchors);
                for a in anchors {
                    assert!(a.row < g.size().rows && a.col < g.size().cols);
                }
                assert!(g.damage().is_full());
            }
        }
        24 => match rng.below(8) {
            0 => g.clear_history(),
            1 => g.reset(),
            2 => g.set_history_limits(rng.below(40) as u32, rng.below(1 << 14)),
            3 => g.collect_styles(),
            _ => g.clear_damage(),
        },
        _ => {
            let r = region(rng);
            g.insert_lines(r, n, style);
        }
    }
    None
}

fn run(seed: u64, kind: Screen, steps: usize) {
    let mut rng = Rng::new(seed);
    let size = Size::new(1 + rng.below(12) as u16, 1 + rng.below(8) as u16);
    let mut g = Grid::new(kind, size);
    g.set_history_limits(30, 1 << 16);
    let mut styles = vec![StyleId::DEFAULT];
    for step in 0..steps {
        let before = g.clone();
        let touched = random_op(&mut g, &mut rng, &mut styles);
        if let Err(e) = g.check() {
            panic!("seed {seed} step {step}: {e}\nbefore: {before:?}\nafter: {g:?}");
        }
        if let Some(row) = touched {
            assert!(
                g.damage().is_row_damaged(row),
                "seed {seed} step {step}: row {row} not damaged"
            );
        }
        // Explicit collections and RIS may free ids the driver still holds;
        // the executor re-interns after those. Keep only live ids.
        styles.retain(|s| g.styles().contains(*s));
        if styles.is_empty() {
            styles.push(StyleId::DEFAULT);
        }
    }
}

#[test]
fn random_op_sequences_keep_invariants_primary() {
    for seed in 0..300 {
        run(seed, Screen::Primary, 400);
    }
}

#[test]
fn random_op_sequences_keep_invariants_alternate() {
    for seed in 1000..1150 {
        run(seed, Screen::Alternate, 400);
    }
}
