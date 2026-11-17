//! Crockford Base32 with the mod-37 check symbol, written from Douglas
//! Crockford's published description ("Base 32", crockford.com/base32):
//!
//! - 32 symbols `0123456789ABCDEFGHJKMNPQRSTVWXYZ` (no `I`, `L`, `O`, `U`)
//!   for the values 0 to 31; each symbol carries 5 bits, most significant
//!   first.
//! - Decoding is case-insensitive, reads `I` and `L` as `1` and `O` as
//!   `0`, and ignores hyphens.
//! - The optional check symbol is the encoded number modulo 37, written
//!   with the 32 symbols plus `*`, `~`, `$`, `=` and `U` for 32 to 36.
//!
//! Our choices (`WIRE.md`): bytes are a big-endian bit string padded with
//! zero bits at the end to a whole symbol (a decoder refuses non-zero pad
//! bits); the "number" the check symbol covers is the value of the data
//! symbols as written (pad bits included); the check symbol is always
//! present and last; groups of five symbols are joined by hyphens.

use hermitty_crypto::zeroize::Zeroizing;

use crate::PairError;

/// The 32 data symbols.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// The five extra check symbols (values 32 to 36).
const CHECK_EXTRA: &[u8; 5] = b"*~$=U";
/// Symbols per hyphen-separated group.
pub(crate) const GROUP: usize = 5;

/// A data symbol's value (case-insensitive, `I`/`L` as 1, `O` as 0).
fn data_value(c: u8) -> Option<u8> {
    let c = c.to_ascii_uppercase();
    let c = match c {
        b'I' | b'L' => b'1',
        b'O' => b'0',
        _ => c,
    };
    ALPHABET
        .iter()
        .position(|&a| a == c)
        .and_then(|p| u8::try_from(p).ok())
}

/// A check symbol's value: a data symbol's, or 32 to 36.
fn check_value(c: u8) -> Option<u8> {
    data_value(c).or_else(|| {
        let c = c.to_ascii_uppercase();
        CHECK_EXTRA
            .iter()
            .position(|&a| a == c)
            .and_then(|p| u8::try_from(p + 32).ok())
    })
}

/// The check value of a run of 5-bit symbol values: their number modulo
/// 37.
fn mod37(values: &[u8]) -> u8 {
    let mut r: u32 = 0;
    for &v in values {
        r = (r * 32 + u32::from(v)) % 37;
    }
    // r < 37.
    u8::try_from(r).unwrap_or(0)
}

/// The number of data symbols that carry `n` bytes.
pub(crate) const fn symbols_for(n: usize) -> usize {
    (n * 8).div_ceil(5)
}

/// Encodes `bytes` as grouped symbols with the check symbol last.
pub(crate) fn encode(bytes: &[u8]) -> Zeroizing<String> {
    let mut values = Zeroizing::new(Vec::with_capacity(symbols_for(bytes.len()) + 1));
    let mut acc: u32 = 0;
    let mut nbits = 0u32;
    for &b in bytes {
        acc = (acc << 8 | u32::from(b)) & 0x1fff;
        nbits += 8;
        while nbits >= 5 {
            nbits -= 5;
            values.push(((acc >> nbits) & 31) as u8);
        }
    }
    if nbits > 0 {
        values.push(((acc << (5 - nbits)) & 31) as u8);
    }
    let check = mod37(&values);
    values.push(check);
    let total = values.len();
    let mut out = Zeroizing::new(String::with_capacity(total + total / GROUP));
    for (i, &v) in values.iter().enumerate() {
        if i > 0 && i % GROUP == 0 {
            out.push('-');
        }
        let sym = if v < 32 {
            ALPHABET[usize::from(v)]
        } else {
            CHECK_EXTRA[usize::from(v - 32)]
        };
        out.push(char::from(sym));
    }
    out
}

/// Decodes a code carrying exactly `n` bytes: hyphens ignored anywhere,
/// at most `max_len` bytes of input, exactly the right number of symbols,
/// zero pad bits, and the check symbol verified.
pub(crate) fn decode(s: &str, n: usize, max_len: usize) -> Result<Zeroizing<Vec<u8>>, PairError> {
    if s.len() > max_len {
        return Err(PairError::Invalid("code (too long)"));
    }
    let want = symbols_for(n);
    let mut values = Zeroizing::new(Vec::with_capacity(want + 1));
    for &c in s.as_bytes() {
        if c == b'-' {
            continue;
        }
        if values.len() > want {
            return Err(PairError::Invalid("code (too many symbols)"));
        }
        let v = if values.len() == want {
            check_value(c)
        } else {
            data_value(c)
        };
        values.push(v.ok_or(PairError::Invalid("code (not a code symbol)"))?);
    }
    if values.len() != want + 1 {
        return Err(PairError::Invalid("code (too few symbols)"));
    }
    let check = values[want];
    if mod37(&values[..want]) != check {
        return Err(PairError::Invalid("code (check symbol)"));
    }
    let mut out = Zeroizing::new(Vec::with_capacity(n));
    let mut acc: u32 = 0;
    let mut nbits = 0u32;
    for &v in &values[..want] {
        acc = (acc << 5 | u32::from(v)) & 0x1fff;
        nbits += 5;
        if nbits >= 8 {
            nbits -= 8;
            out.push(((acc >> nbits) & 0xff) as u8);
        }
    }
    // The pad bits left over must be zero (one spelling per value).
    if nbits > 0 && acc & ((1 << nbits) - 1) != 0 {
        return Err(PairError::Invalid("code (pad bits)"));
    }
    if out.len() != n {
        return Err(PairError::Invalid("code (length)"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbol_tables_follow_the_description() {
        assert_eq!(ALPHABET.len(), 32);
        for c in *b"ILOU" {
            assert!(!ALPHABET.contains(&c));
        }
        assert_eq!(data_value(b'i'), Some(1));
        assert_eq!(data_value(b'L'), Some(1));
        assert_eq!(data_value(b'o'), Some(0));
        assert_eq!(data_value(b'z'), Some(31));
        assert_eq!(data_value(b'U'), None);
        assert_eq!(check_value(b'u'), Some(36));
        assert_eq!(check_value(b'*'), Some(32));
        assert_eq!(check_value(b'='), Some(35));
        assert_eq!(check_value(b'!'), None);
    }

    #[test]
    fn small_numbers_match_hand_computation() {
        // One byte 0x00: symbols "00" (8 bits + 2 pad), check 0.
        assert_eq!(&*encode(&[0]), "000");
        // 0xFF: 11111 111(00) = 31, 28 → "ZW"; number 31*32+28 = 1020,
        // 1020 mod 37 = 21 → "N".
        assert_eq!(&*encode(&[0xff]), "ZWN");
        assert_eq!(&**decode("zwn", 1, 16).unwrap(), &[0xff]);
        // A non-zero pad bit is another spelling: refused.
        assert!(decode("ZXP", 1, 16).is_err());
    }

    #[test]
    fn round_trips_every_length() {
        for n in 0..64usize {
            let b: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            let e = encode(&b);
            assert_eq!(&**decode(&e, n, 256).unwrap(), &b[..], "{n}");
            assert_eq!(e.replace('-', "").len(), symbols_for(n) + 1);
        }
    }
}
