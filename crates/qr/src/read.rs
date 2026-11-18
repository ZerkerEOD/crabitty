//! A reader for symbols this crate makes, for self-checks: the fuzz
//! target, the tests and a renderer's screenshot test (spec 7.8, 23.4,
//! 27.3 GUI6). It decodes the format and version information (nearest
//! valid BCH codeword, up to three bit errors), removes the mask, reads
//! the codewords in placement order, de-interleaves the blocks, checks
//! that every block is a Reed-Solomon codeword (all syndromes zero; it
//! corrects nothing) and parses one byte-mode segment. Level M only.

use crate::matrix::{self, Grid};
use crate::{QrMatrix, mask, rs, tables};

/// The decoded format information.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    /// The two-bit error-correction level indicator (`0b00` is M).
    pub level: u8,
    /// The mask pattern, 0 to 7.
    pub mask: u8,
}

/// Why reading failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// The side is not 21 + 4 × (version − 1) for a version of 1 to 25.
    Size,
    /// Neither copy of the format information is within three bit errors
    /// of a valid one.
    Format,
    /// The version information disagrees with the size or is unreadable.
    Version,
    /// The error-correction level is not M.
    Level,
    /// The block with this index is not a Reed-Solomon codeword.
    Block(usize),
    /// The data is not one byte-mode segment that fits the codewords.
    Segment,
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Size => f.write_str("not a symbol size of versions 1 to 25"),
            Self::Format => f.write_str("format information unreadable"),
            Self::Version => f.write_str("version information unreadable or wrong"),
            Self::Level => f.write_str("error-correction level is not M"),
            Self::Block(i) => write!(f, "block {i} fails the Reed-Solomon check"),
            Self::Segment => f.write_str("not one byte-mode segment"),
        }
    }
}

impl std::error::Error for ReadError {}

fn read_bits<const N: usize>(m: &QrMatrix, positions: &[(usize, usize); N]) -> u32 {
    positions
        .iter()
        .enumerate()
        .fold(0, |a, (i, &(x, y))| a | u32::from(m.get(x, y)) << i)
}

/// The format information of `m`, from whichever copy decodes (the one
/// around the top-left finder first).
#[must_use]
pub fn format(m: &QrMatrix) -> Option<Format> {
    if m.size < tables::side(1) {
        return None;
    }
    for copy in matrix::format_positions(m.size) {
        let got = read_bits(m, &copy);
        let best = (0u8..32)
            .map(|d| {
                let word = u32::from(matrix::format_bits(d >> 3, d & 7));
                ((word ^ got).count_ones(), d)
            })
            .min();
        if let Some((dist, d)) = best
            && dist <= 3
        {
            return Some(Format {
                level: d >> 3,
                mask: d & 7,
            });
        }
    }
    None
}

/// The version of `m`: from its size, and for versions 7 and up also from
/// the version information, which must agree.
#[must_use]
pub fn version(m: &QrMatrix) -> Option<u8> {
    if m.size < 21 || !(m.size - 17).is_multiple_of(4) || m.size > tables::side(crate::MAX_VERSION)
    {
        return None;
    }
    let v = u8::try_from((m.size - 17) / 4).ok()?;
    if v < 7 {
        return Some(v);
    }
    for copy in matrix::version_positions(m.size) {
        let got = read_bits(m, &copy);
        let best = (7u8..=40)
            .map(|c| ((matrix::version_bits(c) ^ got).count_ones(), c))
            .min();
        if let Some((dist, c)) = best
            && dist <= 3
        {
            return (c == v).then_some(v);
        }
    }
    None
}

/// The data codewords of `m` (level M), every block checked.
///
/// # Errors
/// [`ReadError`] says which step failed.
pub fn codewords(m: &QrMatrix) -> Result<Vec<u8>, ReadError> {
    let v = version(m).ok_or(if format(m).is_some() {
        ReadError::Version
    } else {
        ReadError::Size
    })?;
    let f = format(m).ok_or(ReadError::Format)?;
    if f.level != tables::EC_LEVEL_M {
        return Err(ReadError::Level);
    }
    let g = Grid::new(v);
    let blocks = tables::blocks(v);
    let mut stream = vec![0u8; blocks.total()];
    for (k, (x, y)) in matrix::data_positions(&g)
        .into_iter()
        .take(stream.len() * 8)
        .enumerate()
    {
        let bit = m.get(x, y) ^ mask::inverts(f.mask, x, y);
        stream[k / 8] |= u8::from(bit) << (7 - k % 8);
    }
    // De-interleave: data codewords column by column (the longer blocks
    // last), then the error-correction codewords.
    let n = blocks.count();
    let mut split: Vec<Vec<u8>> = (0..n)
        .map(|i| Vec::with_capacity(blocks.data_len(i) + blocks.ec_per_block))
        .collect();
    let mut it = stream.into_iter();
    for k in 0..=blocks.g1_data {
        for (i, b) in split.iter_mut().enumerate() {
            if k < blocks.data_len(i) {
                b.push(it.next().ok_or(ReadError::Segment)?);
            }
        }
    }
    for _ in 0..blocks.ec_per_block {
        for b in &mut split {
            b.push(it.next().ok_or(ReadError::Segment)?);
        }
    }
    let mut data = Vec::with_capacity(blocks.data_total());
    for (i, b) in split.iter().enumerate() {
        if !rs::syndromes_zero(b, blocks.ec_per_block) {
            return Err(ReadError::Block(i));
        }
        data.extend_from_slice(&b[..blocks.data_len(i)]);
    }
    Ok(data)
}

/// The bytes of the one byte-mode segment in `m` (level M).
///
/// # Errors
/// [`ReadError`] says which step failed.
pub fn data(m: &QrMatrix) -> Result<Vec<u8>, ReadError> {
    let cw = codewords(m)?;
    let v = version(m).ok_or(ReadError::Version)?;
    let bit = |k: usize| cw[k / 8] >> (7 - k % 8) & 1;
    let field =
        |from: usize, n: usize| (from..from + n).fold(0usize, |a, k| a << 1 | usize::from(bit(k)));
    let total = cw.len() * 8;
    let count_bits = tables::count_bits(v);
    if total < 4 + count_bits || field(0, 4) != 0b0100 {
        return Err(ReadError::Segment);
    }
    let len = field(4, count_bits);
    let start = 4 + count_bits;
    if start + 8 * len > total {
        return Err(ReadError::Segment);
    }
    Ok((0..len).map(|i| field(start + 8 * i, 8) as u8).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every set of at most `k` positions out of `n`.
    fn error_patterns(n: usize, k: usize) -> Vec<u32> {
        (0u32..1 << n)
            .filter(|p| p.count_ones() as usize <= k)
            .collect()
    }

    fn with_format(level: u8, mask_id: u8) -> QrMatrix {
        let mut g = Grid::new(1);
        matrix::place_format(&mut g, matrix::format_bits(level, mask_id));
        QrMatrix {
            size: g.size,
            modules: g.dark,
        }
    }

    #[test]
    fn format_codes_are_seven_apart() {
        let words: Vec<u16> = (0u8..32)
            .map(|d| matrix::format_bits(d >> 3, d & 7))
            .collect();
        for (i, a) in words.iter().enumerate() {
            for b in &words[i + 1..] {
                assert!((a ^ b).count_ones() >= 7);
            }
        }
    }

    #[test]
    fn version_codes_are_eight_apart() {
        let words: Vec<u32> = (7u8..=40).map(matrix::version_bits).collect();
        for (i, a) in words.iter().enumerate() {
            for b in &words[i + 1..] {
                assert!((a ^ b).count_ones() >= 8);
            }
        }
    }

    #[test]
    fn format_round_trips_through_three_bit_errors() {
        let size = tables::side(1);
        let [a, b] = matrix::format_positions(size);
        for d in 0u8..32 {
            let (level, mask_id) = (d >> 3, d & 7);
            let want = Format {
                level,
                mask: mask_id,
            };
            let clean = with_format(level, mask_id);
            for p in error_patterns(15, 3) {
                let mut m = clean.clone();
                for (i, &(x, y)) in a.iter().enumerate() {
                    if p >> i & 1 == 1 {
                        m.set(x, y, !m.get(x, y));
                    }
                }
                assert_eq!(format(&m), Some(want), "{d} {p:#x}");
            }
            // The first copy destroyed: the second one answers.
            let mut m = clean.clone();
            for &(x, y) in &a[..8] {
                m.set(x, y, !m.get(x, y));
            }
            assert_eq!(format(&m), Some(want), "{d}, second copy");
            // Both copies destroyed: nothing.
            for &(x, y) in &b[..8] {
                m.set(x, y, !m.get(x, y));
            }
            let got = format(&m);
            assert!(got.is_none() || got != Some(want), "{d}, both copies");
        }
    }

    #[test]
    fn version_round_trips_through_three_bit_errors() {
        for v in 7..=crate::MAX_VERSION {
            let mut g = Grid::new(v);
            matrix::place_version(&mut g, v);
            let clean = QrMatrix {
                size: g.size,
                modules: g.dark,
            };
            let [a, _] = matrix::version_positions(clean.size);
            // Every error of up to three bits in the first block, in a
            // sample of patterns (all 988 of them for version 7).
            let step = if v == 7 { 1 } else { 37 };
            for p in error_patterns(18, 3).into_iter().step_by(step) {
                let mut m = clean.clone();
                for (i, &(x, y)) in a.iter().enumerate() {
                    if p >> i & 1 == 1 {
                        m.set(x, y, !m.get(x, y));
                    }
                }
                assert_eq!(version(&m), Some(v), "{v} {p:#x}");
            }
        }
    }

    #[test]
    fn hostile_matrices_never_panic() {
        let mut x = 0x2545_F491u32;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        for size in [0, 1, 20, 21, 22, 25, 45, 57, 117, 121] {
            for _ in 0..20 {
                let mut m = QrMatrix::new(size);
                for y in 0..size {
                    for x in 0..size {
                        m.set(x, y, next() & 1 == 1);
                    }
                }
                let _ = format(&m);
                let _ = version(&m);
                let _ = data(&m);
            }
        }
    }
}
