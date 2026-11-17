//! Byte-mode segment, Reed-Solomon codewords and version choice
//! (ISO/IEC 18004: data encodation in 8-bit byte mode, the terminator and
//! pad codewords, division into blocks, interleaving, masking).

use crate::matrix::{self, Grid};
use crate::{QrError, QrMatrix, mask, rs, tables};

/// The smallest version that holds `len` bytes in one byte-mode segment.
pub(crate) fn version_for(len: usize) -> Option<u8> {
    (1..=crate::MAX_VERSION).find(|&v| tables::byte_capacity(v) >= len)
}

/// Appends the low `n` bits of `value`, most significant first.
fn push_bits(bits: &mut Vec<bool>, value: usize, n: usize) {
    for i in (0..n).rev() {
        bits.push(value >> i & 1 == 1);
    }
}

/// The data codewords of `version`: mode indicator 0100, the character
/// count, the bytes, up to four terminator zeros, zeros to a byte
/// boundary, then the pad codewords 0xEC and 0x11 in turn.
fn data_codewords(data: &[u8], version: u8) -> Vec<u8> {
    let capacity = tables::blocks(version).data_total();
    let mut bits = Vec::with_capacity(capacity * 8);
    push_bits(&mut bits, 0b0100, 4);
    push_bits(&mut bits, data.len(), tables::count_bits(version));
    for &b in data {
        push_bits(&mut bits, usize::from(b), 8);
    }
    let terminator = (capacity * 8 - bits.len()).min(4);
    bits.extend(std::iter::repeat_n(false, terminator));
    bits.resize(bits.len().div_ceil(8) * 8, false);
    let mut out: Vec<u8> = bits
        .chunks(8)
        .map(|c| c.iter().fold(0u8, |a, &b| a << 1 | u8::from(b)))
        .collect();
    for pad in [0xEC, 0x11].into_iter().cycle() {
        if out.len() >= capacity {
            break;
        }
        out.push(pad);
    }
    out
}

/// Splits the data codewords into blocks, adds each block's
/// error-correction codewords and interleaves: the first data codeword of
/// every block, then the second, ..., then the error-correction codewords
/// the same way.
fn interleave(data: &[u8], version: u8) -> Vec<u8> {
    let blocks = tables::blocks(version);
    let mut split = Vec::with_capacity(blocks.count());
    let mut at = 0;
    for i in 0..blocks.count() {
        let len = blocks.data_len(i);
        split.push(&data[at..at + len]);
        at += len;
    }
    let ec: Vec<Vec<u8>> = split
        .iter()
        .map(|d| rs::ec_codewords(d, blocks.ec_per_block))
        .collect();
    let mut out = Vec::with_capacity(blocks.total());
    for k in 0..=blocks.g1_data {
        for d in &split {
            if let Some(&c) = d.get(k) {
                out.push(c);
            }
        }
    }
    for k in 0..blocks.ec_per_block {
        for e in &ec {
            out.push(e[k]);
        }
    }
    out
}

/// The symbol of `version` with every codeword placed and no mask applied
/// (format information still empty).
pub(crate) fn unmasked(data: &[u8], version: u8) -> Grid {
    let codewords = interleave(&data_codewords(data, version), version);
    let mut g = Grid::new(version);
    let positions = matrix::data_positions(&g);
    for (k, (x, y)) in positions.into_iter().enumerate() {
        let bit = codewords
            .get(k / 8)
            .is_some_and(|c| c >> (7 - k % 8) & 1 == 1);
        g.dark[y * g.size + x] = bit;
    }
    g
}

/// `g` with `mask` applied to the non-function modules and the format and
/// version information written.
fn masked(g: &Grid, version: u8, mask_id: u8) -> Grid {
    let mut out = g.clone();
    for y in 0..g.size {
        for x in 0..g.size {
            let i = y * g.size + x;
            if !g.function[i] && mask::inverts(mask_id, x, y) {
                out.dark[i] = !out.dark[i];
            }
        }
    }
    matrix::place_format(&mut out, matrix::format_bits(tables::EC_LEVEL_M, mask_id));
    matrix::place_version(&mut out, version);
    out
}

fn finish(g: Grid) -> QrMatrix {
    QrMatrix {
        size: g.size,
        modules: g.dark,
    }
}

pub(crate) fn encode(data: &[u8]) -> Result<QrMatrix, QrError> {
    let version = version_for(data.len()).ok_or(QrError::TooLong)?;
    let base = unmasked(data, version);
    let mut best: Option<(u32, Grid)> = None;
    for m in 0..8 {
        let g = masked(&base, version, m);
        let p = mask::penalty(&g.dark, g.size);
        // Ties keep the lower mask number.
        if best.as_ref().is_none_or(|(b, _)| p < *b) {
            best = Some((p, g));
        }
    }
    let (_, g) = best.expect("eight masks tried");
    Ok(finish(g))
}

pub(crate) fn encode_with_mask(data: &[u8], mask_id: u8) -> Result<QrMatrix, QrError> {
    let version = version_for(data.len()).ok_or(QrError::TooLong)?;
    Ok(finish(masked(
        &unmasked(data, version),
        version,
        mask_id & 7,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_switch_at_the_capacities() {
        assert_eq!(version_for(0), Some(1));
        assert_eq!(version_for(14), Some(1));
        assert_eq!(version_for(15), Some(2));
        assert_eq!(version_for(180), Some(9));
        assert_eq!(version_for(181), Some(10));
        assert_eq!(version_for(997), Some(25));
        assert_eq!(version_for(998), None);
    }

    #[test]
    fn padding_alternates_after_the_terminator() {
        // "A" in version 1: 0100 00000001 01000001 0000 then pad bytes.
        let cw = data_codewords(b"A", 1);
        assert_eq!(cw.len(), 16);
        assert_eq!(&cw[..4], &[0x40, 0x14, 0x10, 0xEC]);
        assert_eq!(&cw[4..6], &[0x11, 0xEC]);
    }

    #[test]
    fn a_full_symbol_has_no_terminator_room() {
        // 14 bytes fill version 1 exactly (4 + 8 + 112 = 124 bits of 128):
        // a 4-bit terminator and no pad codeword.
        let cw = data_codewords(&[0xFF; 14], 1);
        assert_eq!(cw.len(), 16);
        assert_eq!(cw[15], 0xF0);
    }
}
