//! Word-at-a-time scan for runs of printable ASCII (0x20..=0x7E), the ground
//! state fast path (spec section 3, "ASCII fast path").
//!
//! The byte tests are the classic SWAR "has less than" / "has more than"
//! expressions on a little-endian `u64`. For each byte `b` of `x`:
//! - `(x - 0x20 * L) & !x & H` flags `b < 0x20`;
//! - `((x + 0x01 * L) | x) & H` flags `b > 0x7E`;
//!
//! where `L = 0x0101…01` and `H = 0x8080…80`. Borrows and carries only travel
//! from a flagged byte towards higher bytes, so the lowest flagged byte (the
//! first in memory) is always exact; bytes above it may be false positives,
//! which do not matter because the scan stops at the first one.

const L: u64 = 0x0101_0101_0101_0101;
const H: u64 = 0x8080_8080_8080_8080;

/// Non-zero high bits mark bytes outside 0x20..=0x7E; the lowest is exact.
#[inline(always)]
fn non_printable(x: u64) -> u64 {
    let below = x.wrapping_sub(L * 0x20) & !x;
    let above = x.wrapping_add(L) | x;
    (below | above) & H
}

/// Length of the leading run of bytes in 0x20..=0x7E.
#[inline]
pub(super) fn printable_run(bytes: &[u8]) -> usize {
    let (pairs, rest) = bytes.as_chunks::<16>();
    let mut n = 0;
    for pair in pairs {
        let (a, b) = pair.split_first_chunk::<8>().unwrap_or((&[0; 8], &[]));
        let b = b.first_chunk::<8>().unwrap_or(&[0; 8]);
        let ma = non_printable(u64::from_le_bytes(*a));
        let mb = non_printable(u64::from_le_bytes(*b));
        if ma | mb != 0 {
            return if ma != 0 {
                n + (ma.trailing_zeros() / 8) as usize
            } else {
                n + 8 + (mb.trailing_zeros() / 8) as usize
            };
        }
        n += 16;
    }
    let (words, rest) = rest.as_chunks::<8>();
    for w in words {
        let m = non_printable(u64::from_le_bytes(*w));
        if m != 0 {
            return n + (m.trailing_zeros() / 8) as usize;
        }
        n += 8;
    }
    n + rest
        .iter()
        .take_while(|b| (0x20..=0x7e).contains(*b))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive(bytes: &[u8]) -> usize {
        bytes
            .iter()
            .take_while(|b| (0x20..=0x7e).contains(*b))
            .count()
    }

    #[test]
    fn every_byte_value_at_every_position() {
        for len in 0..40 {
            for pos in 0..len {
                for b in 0..=255u8 {
                    let mut v = vec![b'a'; len];
                    v[pos] = b;
                    // Also a non-printable after it, to catch false positives
                    // reported below the first true one.
                    if pos + 1 < len {
                        v[pos + 1] = 0xff;
                    }
                    assert_eq!(
                        printable_run(&v),
                        naive(&v),
                        "len {len} pos {pos} byte {b:#x}"
                    );
                }
            }
        }
    }

    #[test]
    fn mask_is_exact_per_byte() {
        for b in 0..=255u8 {
            let x = u64::from_le_bytes([b, b'a', b'a', b'a', b'a', b'a', b'a', b'a']);
            let flagged = non_printable(x) & 0x80 != 0;
            assert_eq!(flagged, !(0x20..=0x7e).contains(&b), "{b:#x}");
        }
    }
}
