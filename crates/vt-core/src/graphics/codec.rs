//! The two pieces of format knowledge the engine needs without decoding:
//! streaming base64 (RFC 4648 section 4) for chunked payloads, and the PNG
//! IHDR header (PNG specification, "IHDR Image header"), which gives the
//! image size before any decompression.

/// Why a base64 stream was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Base64Error {
    /// A byte outside the alphabet, or data after padding.
    Invalid,
    /// The decoded bytes would exceed the limit.
    TooLarge,
}

/// Incremental base64 decoder: chunks may split a quantum anywhere (the
/// protocol requires chunks to be multiples of 4 except the last; a
/// decoder that carries a partial quantum accepts both).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Base64Stream {
    carry: [u8; 4],
    n: u8,
    /// `=` seen: only more `=` may follow.
    padded: bool,
}

fn val(c: u8) -> Option<u32> {
    Some(u32::from(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    }))
}

impl Base64Stream {
    /// The undecoded characters carried to the next chunk (for snapshots).
    pub(crate) fn carry(&self) -> (&[u8], bool) {
        (&self.carry[..usize::from(self.n)], self.padded)
    }

    /// Rebuilds a stream from [`Base64Stream::carry`]; `None` if the carry
    /// is not a valid partial quantum.
    pub(crate) fn from_carry(carry: &[u8], padded: bool) -> Option<Self> {
        if carry.len() > 3
            || carry.iter().any(|&c| val(c).is_none())
            || (padded && !carry.is_empty())
        {
            return None;
        }
        let mut s = Self {
            n: carry.len() as u8,
            padded,
            ..Self::default()
        };
        s.carry[..carry.len()].copy_from_slice(carry);
        Some(s)
    }

    /// Decodes `input` onto `out`, never letting `out` grow past `limit`.
    pub(crate) fn feed(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
        limit: usize,
    ) -> Result<(), Base64Error> {
        for &c in input {
            if c == b'=' {
                // Padding completes a quantum of 2 or 3 characters.
                if self.n < 2 && !self.padded {
                    return Err(Base64Error::Invalid);
                }
                if !self.padded {
                    self.flush(out, limit)?;
                    self.padded = true;
                }
                continue;
            }
            if self.padded {
                return Err(Base64Error::Invalid);
            }
            if val(c).is_none() {
                return Err(Base64Error::Invalid);
            }
            self.carry[usize::from(self.n)] = c;
            self.n += 1;
            if self.n == 4 {
                self.flush(out, limit)?;
            }
        }
        Ok(())
    }

    /// Decodes a held partial quantum (unpadded input). One character alone
    /// cannot encode a byte.
    pub(crate) fn finish(&mut self, out: &mut Vec<u8>, limit: usize) -> Result<(), Base64Error> {
        if self.n == 1 {
            return Err(Base64Error::Invalid);
        }
        self.flush(out, limit)
    }

    fn flush(&mut self, out: &mut Vec<u8>, limit: usize) -> Result<(), Base64Error> {
        let n = usize::from(self.n);
        if n == 0 {
            return Ok(());
        }
        let bytes = n - 1;
        if out.len() + bytes > limit {
            return Err(Base64Error::TooLarge);
        }
        let mut v = 0u32;
        for (i, &c) in self.carry[..n].iter().enumerate() {
            v |= val(c).unwrap_or(0) << (18 - 6 * i);
        }
        let b = [(v >> 16) as u8, (v >> 8) as u8, v as u8];
        out.extend_from_slice(&b[..bytes]);
        self.n = 0;
        Ok(())
    }
}

/// The PNG signature (PNG specification, "PNG signature").
pub(crate) const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Width and height from a PNG's IHDR chunk, which must directly follow
/// the signature with length 13 (PNG specification, "Chunk ordering":
/// IHDR shall be first). Both must be in `1..=2^31-1`. This reads the
/// header only; the decoder validates the rest.
pub(crate) fn png_size(data: &[u8]) -> Option<(u32, u32)> {
    let h = data.get(..24)?;
    if h[..8] != PNG_SIGNATURE || h[8..12] != [0, 0, 0, 13] || &h[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([h[16], h[17], h[18], h[19]]);
    let v = u32::from_be_bytes([h[20], h[21], h[22], h[23]]);
    let ok = |x: u32| (1..=0x7fff_ffff).contains(&x);
    (ok(w) && ok(v)).then_some((w, v))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(chunks: &[&[u8]]) -> Result<Vec<u8>, Base64Error> {
        let mut s = Base64Stream::default();
        let mut out = Vec::new();
        for c in chunks {
            s.feed(c, &mut out, 1 << 20)?;
        }
        s.finish(&mut out, 1 << 20)?;
        Ok(out)
    }

    #[test]
    fn base64_vectors_rfc4648() {
        // RFC 4648 section 10 test vectors.
        for (enc, plain) in [
            (&b""[..], &b""[..]),
            (b"Zg==", b"f"),
            (b"Zm8=", b"fo"),
            (b"Zm9v", b"foo"),
            (b"Zm9vYg==", b"foob"),
            (b"Zm9vYmE=", b"fooba"),
            (b"Zm9vYmFy", b"foobar"),
        ] {
            assert_eq!(dec(&[enc]).unwrap(), plain);
            // Unpadded and split anywhere.
            let unpadded: Vec<u8> = enc.iter().copied().filter(|&c| c != b'=').collect();
            for k in 0..=unpadded.len() {
                assert_eq!(
                    dec(&[&unpadded[..k], &unpadded[k..]]).unwrap(),
                    plain,
                    "{enc:?} split at {k}"
                );
            }
        }
    }

    #[test]
    fn base64_errors() {
        assert_eq!(dec(&[b"Zm9v!"]), Err(Base64Error::Invalid));
        assert_eq!(dec(&[b"Zg==Zg=="]), Err(Base64Error::Invalid));
        assert_eq!(dec(&[b"Z"]), Err(Base64Error::Invalid));
        assert_eq!(dec(&[b"Z==="]), Err(Base64Error::Invalid));
        let mut s = Base64Stream::default();
        let mut out = Vec::new();
        assert_eq!(s.feed(b"Zm9vYmFy", &mut out, 4), Err(Base64Error::TooLarge));
        assert!(out.len() <= 4);
    }

    #[test]
    fn carry_round_trip() {
        let mut s = Base64Stream::default();
        let mut out = Vec::new();
        s.feed(b"Zm9vY", &mut out, 100).unwrap();
        let (c, p) = s.carry();
        let mut t = Base64Stream::from_carry(c, p).unwrap();
        t.feed(b"g==", &mut out, 100).unwrap();
        assert_eq!(out, b"foob");
        assert!(Base64Stream::from_carry(b"Zm9v", false).is_none());
        assert!(Base64Stream::from_carry(b"!", false).is_none());
    }

    #[test]
    fn png_header() {
        let mut h = PNG_SIGNATURE.to_vec();
        h.extend_from_slice(&[0, 0, 0, 13]);
        h.extend_from_slice(b"IHDR");
        h.extend_from_slice(&640u32.to_be_bytes());
        h.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(png_size(&h), Some((640, 480)));
        assert_eq!(png_size(&h[..23]), None);
        let mut z = h.clone();
        z[19] = 0;
        z[18] = 0;
        z[17] = 0;
        z[16] = 0;
        assert_eq!(png_size(&z), None);
        let mut big = h.clone();
        big[16] = 0x80;
        assert_eq!(png_size(&big), None);
        let mut bad = h;
        bad[0] = 0;
        assert_eq!(png_size(&bad), None);
    }
}
