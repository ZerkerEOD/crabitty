//! The strict encodings of spec 15.3.1: base64url without padding,
//! lowercase hex and canonical decimal. Decoders refuse every
//! non-canonical form (padding, the standard alphabet, whitespace,
//! non-zero trailing bits, uppercase hex, signs and leading zeros), so a
//! value has exactly one accepted spelling on both sides.

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Base64url without padding (RFC 4648 section 5).
#[must_use]
pub fn b64_encode(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    let (chunks, rest) = b.as_chunks::<3>();
    for c in chunks {
        let n = u32::from(c[0]) << 16 | u32::from(c[1]) << 8 | u32::from(c[2]);
        for shift in [18, 12, 6, 0] {
            out.push(char::from(B64[(n >> shift & 63) as usize]));
        }
    }
    match *rest {
        [a] => {
            let n = u32::from(a) << 16;
            out.push(char::from(B64[(n >> 18 & 63) as usize]));
            out.push(char::from(B64[(n >> 12 & 63) as usize]));
        }
        [a, b] => {
            let n = u32::from(a) << 16 | u32::from(b) << 8;
            out.push(char::from(B64[(n >> 18 & 63) as usize]));
            out.push(char::from(B64[(n >> 12 & 63) as usize]));
            out.push(char::from(B64[(n >> 6 & 63) as usize]));
        }
        _ => {}
    }
    out
}

fn b64_value(c: u8) -> Option<u32> {
    Some(u32::from(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'-' => 62,
        b'_' => 63,
        _ => return None,
    }))
}

/// Decodes base64url without padding; `None` for any other alphabet,
/// padding, whitespace, an impossible length (one character left over)
/// or non-zero trailing bits.
#[must_use]
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let (quads, rest) = b.as_chunks::<4>();
    let mut out = Vec::with_capacity(b.len() / 4 * 3 + 2);
    for q in quads {
        let n = b64_value(q[0])? << 18
            | b64_value(q[1])? << 12
            | b64_value(q[2])? << 6
            | b64_value(q[3])?;
        out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8]);
    }
    match *rest {
        [] => {}
        [a, b] => {
            let (a, b) = (b64_value(a)?, b64_value(b)?);
            if b & 0x0f != 0 {
                return None;
            }
            out.push((a << 2 | b >> 4) as u8);
        }
        [a, b, c] => {
            let (a, b, c) = (b64_value(a)?, b64_value(b)?, b64_value(c)?);
            if c & 0x03 != 0 {
                return None;
            }
            let n = a << 12 | b << 6 | c;
            out.extend_from_slice(&[(n >> 10) as u8, (n >> 2) as u8]);
        }
        _ => return None,
    }
    Some(out)
}

/// Decodes base64url that must hold exactly `n` bytes.
#[must_use]
pub fn b64_decode_len(s: &str, n: usize) -> Option<Vec<u8>> {
    if s.len() != (n * 8).div_ceil(6) {
        return None;
    }
    b64_decode(s).filter(|b| b.len() == n)
}

/// Lowercase hex.
#[must_use]
pub fn hex_encode(b: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for &x in b {
        s.push(char::from(DIGITS[usize::from(x >> 4)]));
        s.push(char::from(DIGITS[usize::from(x & 15)]));
    }
    s
}

/// Decodes exactly `N` bytes of lowercase hex (uppercase refused).
#[must_use]
pub fn hex_decode<const N: usize>(s: &str) -> Option<[u8; N]> {
    fn digit(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        }
    }
    let b = s.as_bytes();
    if b.len() != 2 * N {
        return None;
    }
    let mut out = [0; N];
    for (o, pair) in out.iter_mut().zip(b.as_chunks::<2>().0) {
        *o = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(out)
}

/// Parses a `u64` in decimal ASCII without sign or leading zeros (`0`
/// itself allowed), as headers carry it.
#[must_use]
pub fn parse_decimal(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 20 || (b[0] == b'0' && b.len() > 1) {
        return None;
    }
    let mut v: u64 = 0;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(u64::from(c - b'0'))?;
    }
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_round_trip_and_rfc_vectors() {
        // RFC 4648 section 10, in the URL alphabet without padding.
        for (plain, enc) in [
            ("", ""),
            ("f", "Zg"),
            ("fo", "Zm8"),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg"),
            ("fooba", "Zm9vYmE"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(b64_encode(plain.as_bytes()), enc);
            assert_eq!(b64_decode(enc).unwrap(), plain.as_bytes());
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(b64_decode(&b64_encode(&all)).unwrap(), all);
        assert_eq!(b64_encode(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn base64url_refuses_non_canonical_forms() {
        for bad in [
            "Zg==", "Zg=", "Z", "Zm9vY", "+/8", "/w", "Zm 9v", "Zm9v\n", "Zh", "Zm9", "ÿÿ",
        ] {
            assert_eq!(b64_decode(bad), None, "{bad:?}");
        }
        assert_eq!(b64_decode("Zm8").unwrap(), b"fo");
        assert!(b64_decode_len("Zm8", 2).is_some());
        assert!(b64_decode_len("Zm8", 3).is_none());
    }

    #[test]
    fn hex_and_decimal_are_strict() {
        assert_eq!(hex_decode::<2>("0aff"), Some([0x0a, 0xff]));
        assert_eq!(hex_decode::<2>("0AFF"), None);
        assert_eq!(hex_decode::<2>("0aff0"), None);
        assert_eq!(hex_decode::<2>("0ag0"), None);
        assert_eq!(hex_encode(&[0x0a, 0xff]), "0aff");
        assert_eq!(parse_decimal("0"), Some(0));
        assert_eq!(parse_decimal("18446744073709551615"), Some(u64::MAX));
        for bad in [
            "",
            "01",
            "-1",
            "+1",
            "1.0",
            "18446744073709551616",
            " 1",
            "1e3",
        ] {
            assert_eq!(parse_decimal(bad), None, "{bad:?}");
        }
    }
}
