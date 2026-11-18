//! Function patterns, format and version information, codeword
//! placement (ISO/IEC 18004: symbol structure, finder, separator, timing
//! and alignment patterns, the dark module, format and version
//! information and their BCH codes, the placement of codewords in
//! two-module-wide columns).
//!
//! Coordinates are `(x, y)`: column, row, from the top left.

use crate::tables;

/// A symbol under construction: module colours and which modules belong
/// to function patterns (and are therefore not masked or filled).
#[derive(Clone)]
pub(crate) struct Grid {
    pub(crate) size: usize,
    pub(crate) dark: Vec<bool>,
    pub(crate) function: Vec<bool>,
}

impl Grid {
    fn put(&mut self, x: usize, y: usize, dark: bool) {
        let i = y * self.size + x;
        self.dark[i] = dark;
        self.function[i] = true;
    }

    /// The function patterns of `version` drawn, the format and version
    /// information areas reserved (light; [`place_format`] and
    /// [`place_version`] fill them).
    pub(crate) fn new(version: u8) -> Self {
        let size = tables::side(version);
        let mut g = Self {
            size,
            dark: vec![false; size * size],
            function: vec![false; size * size],
        };
        // Timing patterns: row 6 and column 6, dark on even indices.
        for i in 0..size {
            g.put(6, i, i % 2 == 0);
            g.put(i, 6, i % 2 == 0);
        }
        // Finder patterns with their separators (the ring at distance 4,
        // where it falls inside the symbol).
        for (cx, cy) in [(3, 3), (size - 4, 3), (3, size - 4)] {
            for dy in -4isize..=4 {
                for dx in -4isize..=4 {
                    let (x, y) = (cx as isize + dx, cy as isize + dy);
                    if x < 0 || y < 0 || x >= size as isize || y >= size as isize {
                        continue;
                    }
                    let d = dx.abs().max(dy.abs());
                    g.put(x as usize, y as usize, d != 2 && d != 4);
                }
            }
        }
        // Alignment patterns at every pair of centres except the three
        // that would overlap a finder pattern.
        let centres = tables::alignment(version);
        if let (Some(&first), Some(&last)) = (centres.first(), centres.last()) {
            for &cy in centres {
                for &cx in centres {
                    let corner = (cx == first && cy == first)
                        || (cx == last && cy == first)
                        || (cx == first && cy == last);
                    if corner {
                        continue;
                    }
                    for dy in -2isize..=2 {
                        for dx in -2isize..=2 {
                            let d = dx.abs().max(dy.abs());
                            let x = (isize::from(cx) + dx) as usize;
                            let y = (isize::from(cy) + dy) as usize;
                            g.put(x, y, d != 1);
                        }
                    }
                }
            }
        }
        // Format information areas, and the dark module beside the lower
        // copy.
        for copy in format_positions(size) {
            for (x, y) in copy {
                g.put(x, y, false);
            }
        }
        g.put(8, size - 8, true);
        if version >= 7 {
            for copy in version_positions(size) {
                for (x, y) in copy {
                    g.put(x, y, false);
                }
            }
        }
        g
    }
}

/// Where bit `i` (0 = least significant) of the 15-bit format information
/// goes, in each of its two copies: around the top-left finder, and split
/// between the top-right and bottom-left finders.
pub(crate) fn format_positions(size: usize) -> [[(usize, usize); 15]; 2] {
    let mut a = [(0, 0); 15];
    let mut b = [(0, 0); 15];
    for (i, (pa, pb)) in a.iter_mut().zip(b.iter_mut()).enumerate() {
        *pa = match i {
            0..=5 => (8, i),
            6 => (8, 7),
            7 => (8, 8),
            8 => (7, 8),
            _ => (14 - i, 8),
        };
        *pb = if i < 8 {
            (size - 1 - i, 8)
        } else {
            (8, size - 15 + i)
        };
    }
    [a, b]
}

/// Where bit `i` (0 = least significant) of the 18-bit version information
/// goes: the 3 × 6 block left of the top-right finder and the 6 × 3 block
/// above the bottom-left finder (versions 7 and up).
pub(crate) fn version_positions(size: usize) -> [[(usize, usize); 18]; 2] {
    let mut a = [(0, 0); 18];
    let mut b = [(0, 0); 18];
    for (i, (pa, pb)) in a.iter_mut().zip(b.iter_mut()).enumerate() {
        *pa = (size - 11 + i % 3, i / 3);
        *pb = (i / 3, size - 11 + i % 3);
    }
    [a, b]
}

/// The remainder of `value` (already shifted left by the degree of
/// `generator`) divided by `generator` over GF(2).
fn bch_remainder(mut value: u32, generator: u32) -> u32 {
    let deg = 31 - generator.leading_zeros();
    while value != 0 && 31 - value.leading_zeros() >= deg {
        value ^= generator << (31 - value.leading_zeros() - deg);
    }
    value
}

/// The BCH(15, 5) generator x^10 + x^8 + x^5 + x^4 + x^2 + x + 1.
const FORMAT_GENERATOR: u32 = 0b101_0011_0111;
/// The mask XORed onto the format information.
pub(crate) const FORMAT_MASK: u16 = 0b101_0100_0001_0010;
/// The BCH(18, 6) generator x^12 + x^11 + x^10 + x^9 + x^8 + x^5 + x^2 + 1.
const VERSION_GENERATOR: u32 = 0b1_1111_0010_0101;

/// The 15-bit format information of `level` (two bits) and `mask`
/// (three bits), BCH-coded and masked.
pub(crate) fn format_bits(level: u8, mask: u8) -> u16 {
    let data = u32::from(level & 3) << 3 | u32::from(mask & 7);
    let word = data << 10 | bch_remainder(data << 10, FORMAT_GENERATOR);
    (word as u16) ^ FORMAT_MASK
}

/// The 18-bit version information of `version`.
pub(crate) fn version_bits(version: u8) -> u32 {
    let data = u32::from(version);
    data << 12 | bch_remainder(data << 12, VERSION_GENERATOR)
}

/// Writes the format information into both copies.
pub(crate) fn place_format(g: &mut Grid, bits: u16) {
    for copy in format_positions(g.size) {
        for (i, (x, y)) in copy.into_iter().enumerate() {
            g.dark[y * g.size + x] = bits >> i & 1 == 1;
        }
    }
}

/// Writes the version information into both blocks (versions 7 and up).
pub(crate) fn place_version(g: &mut Grid, version: u8) {
    if version < 7 {
        return;
    }
    let bits = version_bits(version);
    for copy in version_positions(g.size) {
        for (i, (x, y)) in copy.into_iter().enumerate() {
            g.dark[y * g.size + x] = bits >> i & 1 == 1;
        }
    }
}

/// The non-function modules in placement order: two-module columns from
/// the right edge, upwards then downwards in turn, the right module of a
/// pair before the left, skipping the vertical timing column. Codeword
/// bits fill them most significant bit first; modules left over are the
/// remainder bits (light before masking).
pub(crate) fn data_positions(g: &Grid) -> Vec<(usize, usize)> {
    let size = g.size;
    let mut out = Vec::with_capacity(size * size);
    let mut right = size - 1;
    let mut upward = true;
    loop {
        if right == 6 {
            right = 5;
        }
        for k in 0..size {
            let y = if upward { size - 1 - k } else { k };
            for x in [right, right - 1] {
                if !g.function[y * size + x] {
                    out.push((x, y));
                }
            }
        }
        upward = !upward;
        if right < 3 {
            break;
        }
        right -= 2;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The standard's remainder bits per version (the modules left after
    /// the last codeword).
    fn remainder_bits(v: u8) -> usize {
        match v {
            1 | 7..=13 => 0,
            2..=6 => 7,
            14..=20 => 3,
            _ => 4,
        }
    }

    #[test]
    fn data_modules_equal_codewords_plus_remainder_bits() {
        for v in 1..=25u8 {
            let g = Grid::new(v);
            let free = g.function.iter().filter(|f| !**f).count();
            let positions = data_positions(&g);
            assert_eq!(positions.len(), free, "version {v}");
            let want = tables::blocks(v).total() * 8 + remainder_bits(v);
            assert_eq!(free, want, "version {v}");
        }
    }

    #[test]
    fn placement_visits_each_free_module_once() {
        let g = Grid::new(10);
        let mut seen = vec![false; g.size * g.size];
        for (x, y) in data_positions(&g) {
            assert!(!seen[y * g.size + x]);
            seen[y * g.size + x] = true;
        }
    }

    #[test]
    fn format_and_version_codes() {
        // The standard's worked values: level M with mask 101 is
        // 100000011001110 after masking; version 7 is
        // 000111110010010100.
        assert_eq!(format_bits(0b00, 0b101), 0b100_0000_1100_1110);
        assert_eq!(version_bits(7), 0b00_0111_1100_1001_0100);
    }

    #[test]
    fn the_dark_module_and_the_timing_patterns() {
        let g = Grid::new(1);
        assert!(g.dark[(g.size - 8) * g.size + 8]);
        for i in 8..g.size - 8 {
            assert_eq!(g.dark[6 * g.size + i], i % 2 == 0);
            assert_eq!(g.dark[i * g.size + 6], i % 2 == 0);
        }
    }
}
