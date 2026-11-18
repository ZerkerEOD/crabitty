//! Mask patterns and the penalty rules of ISO/IEC 18004 (data masking:
//! the eight mask pattern conditions and the evaluation of masking
//! results).

/// Whether mask `mask` (0 to 7) inverts the module at column `x`, row `y`.
pub(crate) fn inverts(mask: u8, x: usize, y: usize) -> bool {
    let (i, j) = (y, x);
    match mask & 7 {
        0 => (i + j) % 2 == 0,
        1 => i % 2 == 0,
        2 => j % 3 == 0,
        3 => (i + j) % 3 == 0,
        4 => (i / 2 + j / 3) % 2 == 0,
        5 => (i * j) % 2 + (i * j) % 3 == 0,
        6 => ((i * j) % 2 + (i * j) % 3) % 2 == 0,
        _ => ((i + j) % 2 + (i * j) % 3) % 2 == 0,
    }
}

/// Penalty weights N1 to N4.
const N1: u32 = 3;
const N2: u32 = 3;
const N3: u32 = 40;
const N4: u32 = 10;

/// The total penalty of a finished symbol (`dark` row by row, `size`
/// modules per side): the four rules of the standard.
///
/// 1. Each run of five or more same-coloured modules in a row or column
///    scores N1 plus one per module beyond five.
/// 2. Each 2 × 2 block of one colour scores N2 (blocks may overlap).
/// 3. Each dark:light:dark:light:dark run sequence in the ratio
///    1:1:3:1:1 in a row or column, preceded or followed by a light run
///    at least four times the unit, scores N3. Our reading of the
///    standard's text: the ratio is one of run lengths (a pattern scaled
///    by a whole factor counts), the area outside the symbol is light
///    (the quiet zone, which joins a light run at the symbol's edge), and
///    a pattern with light on both sides counts once. With it our mask
///    choice equals `qrencode`'s on eleven of the twelve golden fixtures
///    (`tests/golden.rs`); the exact one-module-pattern reading matched
///    four.
/// 4. N4 for each full 5 % by which the dark proportion departs from 50 %.
pub(crate) fn penalty(dark: &[bool], size: usize) -> u32 {
    let at = |x: usize, y: usize| dark[y * size + x];
    let mut score = 0;
    let mut runs: Vec<(bool, usize)> = Vec::with_capacity(size + 2);
    for horizontal in [true, false] {
        for a in 0..size {
            let line = |b: usize| if horizontal { at(b, a) } else { at(a, b) };
            // Rule 1.
            let mut run = 1;
            for b in 1..=size {
                if b < size && line(b) == line(b - 1) {
                    run += 1;
                } else {
                    if run >= 5 {
                        score += N1 + (run - 5);
                    }
                    run = 1;
                }
            }
            // Rule 3, on the line's runs with the light quiet zone as an
            // unbounded light run at each end.
            runs.clear();
            runs.push((false, usize::MAX));
            for b in 0..size {
                match runs.last_mut() {
                    Some((c, n)) if *c == line(b) => *n = n.saturating_add(1),
                    _ => runs.push((line(b), 1)),
                }
            }
            runs.push((false, usize::MAX));
            score += N3 * finder_like(&runs);
        }
    }
    // Rule 2.
    for y in 0..size - 1 {
        for x in 0..size - 1 {
            let c = at(x, y);
            if at(x + 1, y) == c && at(x, y + 1) == c && at(x + 1, y + 1) == c {
                score += N2;
            }
        }
    }
    // Rule 4.
    let total = (size * size) as u64;
    let dark_count = dark.iter().filter(|d| **d).count() as u64;
    let k = (20 * dark_count).abs_diff(10 * total) / total;
    score + N4 * k as u32
}

/// Rule 3's count over one line's runs `(dark, length)`, which alternate
/// in colour and start and end with an unbounded light run.
fn finder_like(runs: &[(bool, usize)]) -> u32 {
    let mut count = 0;
    for i in 3..runs.len().saturating_sub(3) {
        let (dark, centre) = runs[i];
        let unit = runs[i - 1].1;
        if !dark || centre != unit.saturating_mul(3) {
            continue;
        }
        if [runs[i - 2].1, runs[i + 1].1, runs[i + 2].1] != [unit; 3] {
            continue;
        }
        let light = unit.saturating_mul(4);
        if runs[i - 3].1 >= light || runs[i + 3].1 >= light {
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_conditions_at_known_modules() {
        // Mask 0 inverts the top-left module, mask 1 every even row, mask
        // 2 every third column.
        assert!(inverts(0, 0, 0));
        assert!(!inverts(0, 1, 0));
        assert!(inverts(1, 5, 2) && !inverts(1, 5, 3));
        assert!(inverts(2, 3, 1) && !inverts(2, 4, 1));
        assert!(inverts(4, 3, 2) && !inverts(4, 3, 0));
        // (i·j) mod 2 + (i·j) mod 3 = 0 at i·j = 6.
        assert!(inverts(5, 2, 3) && !inverts(5, 1, 1));
    }

    #[test]
    fn penalty_of_an_all_light_square() {
        // 21 × 21 light: each of 42 lines is one run of 21 (3 + 16),
        // 400 2 × 2 blocks (3 each), no finder-like pattern, 0 % dark
        // (10 × 10).
        let size = 21;
        let p = penalty(&vec![false; size * size], size);
        assert_eq!(p, 42 * 19 + 400 * 3 + 100);
    }

    #[test]
    fn finder_like_runs() {
        let l = |n| (false, n);
        let d = |n| (true, n);
        let edge = (false, usize::MAX);
        // 1:1:3:1:1 after the quiet zone counts.
        assert_eq!(finder_like(&[edge, d(1), l(1), d(3), l(1), d(1), edge]), 1);
        // Scaled by two, with four units (8 modules) of light after.
        let scaled = [
            edge,
            d(1),
            l(4),
            d(2),
            l(2),
            d(6),
            l(2),
            d(2),
            l(8),
            d(1),
            edge,
        ];
        assert_eq!(finder_like(&scaled), 1);
        // Light of fewer than four units on both sides does not count.
        let short = [
            edge,
            d(1),
            l(3),
            d(1),
            l(1),
            d(3),
            l(1),
            d(1),
            l(3),
            d(1),
            edge,
        ];
        assert_eq!(finder_like(&short), 0);
        // Wrong ratio.
        assert_eq!(finder_like(&[edge, d(1), l(1), d(2), l(1), d(1), edge]), 0);
    }

    #[test]
    fn penalty_counts_a_finder_like_row_once() {
        // A 11 × 11 checkerboard has no runs, no blocks, and is
        // near 50 % dark; one row rewritten as 0000 1011101 gains rule 3.
        let size = 11;
        let mut d: Vec<bool> = (0..size * size)
            .map(|i| (i / size + i % size) % 2 == 0)
            .collect();
        let base = penalty(&d, size);
        let row = [
            false, false, false, false, true, false, true, true, true, false, true,
        ];
        d[5 * size..6 * size].copy_from_slice(&row);
        let p = penalty(&d, size);
        assert!(p >= base + N3, "{base} -> {p}");
    }
}
