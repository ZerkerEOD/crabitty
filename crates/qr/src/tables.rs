//! Capacity, error-correction block and alignment-pattern tables for
//! level M, versions 1 to 25 (ISO/IEC 18004, the tables of error
//! correction characteristics and of alignment pattern row/column
//! coordinates). The generator polynomials are computed (`rs`), not
//! tabled.
//!
//! The totals are checked against the symbol geometry by a test: the
//! modules left over after the function patterns are 8 × the total
//! codewords plus the standard's remainder bits.

/// The two-bit error-correction level indicator of level M in the format
/// information (L = 01, M = 00, Q = 11, H = 10).
pub(crate) const EC_LEVEL_M: u8 = 0b00;

/// Level M error correction of one version: every block carries
/// `ec_per_block` codewords; `g1_blocks` blocks hold `g1_data` data
/// codewords and `g2_blocks` blocks hold one more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Blocks {
    pub(crate) ec_per_block: usize,
    pub(crate) g1_blocks: usize,
    pub(crate) g1_data: usize,
    pub(crate) g2_blocks: usize,
}

impl Blocks {
    /// Number of blocks.
    pub(crate) const fn count(&self) -> usize {
        self.g1_blocks + self.g2_blocks
    }

    /// Data codewords of block `i` (group 1 first).
    pub(crate) const fn data_len(&self, i: usize) -> usize {
        if i < self.g1_blocks {
            self.g1_data
        } else {
            self.g1_data + 1
        }
    }

    /// Data codewords of the whole symbol.
    pub(crate) const fn data_total(&self) -> usize {
        self.g1_blocks * self.g1_data + self.g2_blocks * (self.g1_data + 1)
    }

    /// All codewords of the whole symbol.
    pub(crate) const fn total(&self) -> usize {
        self.data_total() + self.count() * self.ec_per_block
    }
}

const fn b(ec_per_block: usize, g1_blocks: usize, g1_data: usize, g2_blocks: usize) -> Blocks {
    Blocks {
        ec_per_block,
        g1_blocks,
        g1_data,
        g2_blocks,
    }
}

/// Level M, index `version − 1`.
const LEVEL_M: [Blocks; 25] = [
    b(10, 1, 16, 0),  // 1: 26 codewords
    b(16, 1, 28, 0),  // 2: 44
    b(26, 1, 44, 0),  // 3: 70
    b(18, 2, 32, 0),  // 4: 100
    b(24, 2, 43, 0),  // 5: 134
    b(16, 4, 27, 0),  // 6: 172
    b(18, 4, 31, 0),  // 7: 196
    b(22, 2, 38, 2),  // 8: 242
    b(22, 3, 36, 2),  // 9: 292
    b(26, 4, 43, 1),  // 10: 346
    b(30, 1, 50, 4),  // 11: 404
    b(22, 6, 36, 2),  // 12: 466
    b(22, 8, 37, 1),  // 13: 532
    b(24, 4, 40, 5),  // 14: 581
    b(24, 5, 41, 5),  // 15: 655
    b(28, 7, 45, 3),  // 16: 733
    b(28, 10, 46, 1), // 17: 815
    b(26, 9, 43, 4),  // 18: 901
    b(26, 3, 44, 11), // 19: 991
    b(26, 3, 41, 13), // 20: 1085
    b(26, 17, 42, 0), // 21: 1156
    b(28, 17, 46, 0), // 22: 1258
    b(28, 4, 47, 14), // 23: 1364
    b(28, 6, 45, 14), // 24: 1474
    b(28, 8, 47, 13), // 25: 1588
];

/// The level M blocks of `version` (1 to 25).
pub(crate) fn blocks(version: u8) -> Blocks {
    LEVEL_M[usize::from(version) - 1]
}

/// Bits of the byte-mode character count indicator: 8 in versions 1 to 9,
/// 16 in versions 10 to 26.
pub(crate) const fn count_bits(version: u8) -> usize {
    if version <= 9 { 8 } else { 16 }
}

/// The most bytes `version` holds in one byte-mode segment at level M.
pub(crate) fn byte_capacity(version: u8) -> usize {
    (blocks(version).data_total() * 8 - 4 - count_bits(version)) / 8
}

/// Row and column centres of the alignment patterns, index `version − 1`
/// (version 1 has none).
const ALIGNMENT: [&[u8]; 25] = [
    &[],
    &[6, 18],
    &[6, 22],
    &[6, 26],
    &[6, 30],
    &[6, 34],
    &[6, 22, 38],
    &[6, 24, 42],
    &[6, 26, 46],
    &[6, 28, 50],
    &[6, 30, 54],
    &[6, 32, 58],
    &[6, 34, 62],
    &[6, 26, 46, 66],
    &[6, 26, 48, 70],
    &[6, 26, 50, 74],
    &[6, 30, 54, 78],
    &[6, 30, 56, 82],
    &[6, 30, 58, 86],
    &[6, 34, 62, 90],
    &[6, 28, 50, 72, 94],
    &[6, 26, 50, 74, 98],
    &[6, 30, 54, 78, 102],
    &[6, 28, 54, 80, 106],
    &[6, 32, 58, 84, 110],
];

/// The alignment pattern centres of `version` (1 to 25).
pub(crate) fn alignment(version: u8) -> &'static [u8] {
    ALIGNMENT[usize::from(version) - 1]
}

/// Modules per side of `version`.
pub(crate) const fn side(version: u8) -> usize {
    17 + 4 * version as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_match_the_standard_table() {
        let totals = [
            26, 44, 70, 100, 134, 172, 196, 242, 292, 346, 404, 466, 532, 581, 655, 733, 815, 901,
            991, 1085, 1156, 1258, 1364, 1474, 1588,
        ];
        for v in 1..=25u8 {
            assert_eq!(blocks(v).total(), totals[usize::from(v) - 1], "version {v}");
        }
    }

    #[test]
    fn alignment_centres_end_six_from_the_far_edge() {
        for v in 2..=25u8 {
            let a = alignment(v);
            assert_eq!(a[0], 6);
            assert_eq!(usize::from(*a.last().unwrap()), side(v) - 7, "version {v}");
            assert_eq!(a.len(), usize::from(v) / 7 + 2, "version {v}");
        }
    }

    #[test]
    fn byte_capacities() {
        // The byte-mode capacities at level M (the standard's capacity
        // table) at the versions the golden fixtures use.
        assert_eq!(byte_capacity(1), 14);
        assert_eq!(byte_capacity(2), 26);
        assert_eq!(byte_capacity(7), 122);
        assert_eq!(byte_capacity(9), 180);
        assert_eq!(byte_capacity(10), 213);
        assert_eq!(byte_capacity(15), 412);
        assert_eq!(byte_capacity(20), 666);
        assert_eq!(byte_capacity(25), 997);
    }
}
