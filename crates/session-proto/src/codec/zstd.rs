//! zstd for frame bodies (spec 6.2, 6.13): `ruzstd` at its fastest level
//! to compress, and a bounded decompressor.
//!
//! The decompressor never produces more than its cap: the output limit is
//! `min(cap, input × max_ratio)` and is checked before every append, so a
//! bomb costs at most that many bytes of memory (plus ruzstd's window,
//! limited to [`window_limit`]). Exactly one frame, no trailing bytes.

use std::io::Read;

use ruzstd::decoding::StreamingDecoder;
use ruzstd::encoding::{CompressionLevel, compress};

use crate::ProtoError;

/// Smallest window the decoder accepts: ruzstd's fastest level declares a
/// 128 KiB window.
const MIN_WINDOW: u64 = 128 << 10;
/// Largest window the decoder accepts (reference zstd at its default
/// levels stays below it for bodies of our sizes).
const MAX_WINDOW: u64 = 8 << 20;

/// The window ruzstd may use for an output of at most `cap` bytes.
fn window_limit(cap: usize) -> u64 {
    (cap as u64).clamp(MIN_WINDOW, MAX_WINDOW)
}

/// Compresses `body` (ruzstd's fastest level).
#[must_use]
pub fn compress_body(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() / 2 + 64);
    compress(body, &mut out, CompressionLevel::Fastest);
    out
}

/// Decompresses one zstd frame `input`, appending to `out`, producing at
/// most `min(cap, input.len() × max_ratio)` bytes. Anything else (a larger
/// output, a malformed frame, a second frame or trailing bytes) is
/// [`ProtoError::Compression`].
pub fn decompress_bounded(
    input: &[u8],
    cap: usize,
    max_ratio: u32,
    out: &mut Vec<u8>,
) -> Result<(), ProtoError> {
    let limit = cap.min(input.len().saturating_mul(max_ratio as usize));
    let mut src = input;
    let mut dec = StreamingDecoder::new_with_max_window_size(&mut src, window_limit(limit))
        .map_err(|_| ProtoError::Compression)?;
    let mut produced = 0usize;
    let mut chunk = [0u8; 16 << 10];
    loop {
        let n = dec.read(&mut chunk).map_err(|_| ProtoError::Compression)?;
        if n == 0 {
            break;
        }
        produced += n;
        if produced > limit {
            return Err(ProtoError::Compression);
        }
        out.extend_from_slice(&chunk[..n]);
    }
    drop(dec);
    if !src.is_empty() {
        return Err(ProtoError::Compression);
    }
    Ok(())
}

#[cfg(test)]
/// A hand-made zstd frame: header with a 128 KiB window and no content
/// size, then `blocks` RLE blocks of 128 KiB of `b'A'` each (4 bytes
/// per block: a 1:32768 ratio).
pub(crate) fn tests_support_rle_bomb(blocks: usize) -> Vec<u8> {
    let mut f = vec![0x28, 0xB5, 0x2F, 0xFD];
    // Frame header descriptor: no content size, no single segment, no
    // checksum, no dictionary.
    f.push(0x00);
    // Window descriptor: exponent 7 (2^(10+7) = 128 KiB), mantissa 0.
    f.push(7 << 3);
    for i in 0..blocks {
        let last = u32::from(i + 1 == blocks);
        // Block header: last, type 1 (RLE), size 128 KiB.
        let h = last | (1 << 1) | ((128u32 << 10) << 3);
        f.extend_from_slice(&h.to_le_bytes()[..3]);
        f.push(b'A');
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_trailing_bytes() {
        let text: Vec<u8> = (0..20_000u32)
            .flat_map(|i| format!("line {i}: drwxr-xr-x  2 user user 4096 file\r\n").into_bytes())
            .collect();
        let c = compress_body(&text);
        assert!(c.len() < text.len() / 4, "{} of {}", c.len(), text.len());
        let mut out = Vec::new();
        decompress_bounded(&c, text.len(), 256, &mut out).unwrap();
        assert_eq!(out, text);

        let mut extra = c.clone();
        extra.push(0);
        assert_eq!(
            decompress_bounded(&extra, text.len(), 256, &mut Vec::new()),
            Err(ProtoError::Compression)
        );
        assert_eq!(
            decompress_bounded(&c, text.len() - 1, 256, &mut Vec::new()),
            Err(ProtoError::Compression)
        );
        assert_eq!(
            decompress_bounded(b"not zstd", 1 << 20, 256, &mut Vec::new()),
            Err(ProtoError::Compression)
        );
    }

    #[test]
    fn a_bomb_stops_at_the_cap_before_allocating_more() {
        // 8 GiB of output from 256 KiB of input.
        let bomb = tests_support_rle_bomb(64 << 10);
        let mut out = Vec::new();
        assert_eq!(
            decompress_bounded(&bomb, 1 << 20, u32::MAX, &mut out),
            Err(ProtoError::Compression)
        );
        assert!(out.len() <= 1 << 20, "{}", out.len());
        assert!(out.capacity() <= 2 << 20, "{}", out.capacity());

        // The ratio cap alone: 4 blocks (512 KiB from 22 bytes).
        let small = tests_support_rle_bomb(4);
        let mut out = Vec::new();
        assert_eq!(
            decompress_bounded(&small, 32 << 20, 256, &mut out),
            Err(ProtoError::Compression)
        );
        assert!(out.len() <= small.len() * 256);
        // Allowed when both caps allow it.
        let mut out = Vec::new();
        decompress_bounded(&small, 32 << 20, u32::MAX, &mut out).unwrap();
        assert_eq!(out.len(), 512 << 10);
        assert!(out.iter().all(|b| *b == b'A'));
    }

    #[test]
    fn a_window_over_the_limit_is_refused_before_decoding() {
        // Window exponent 20: 1 GiB declared.
        let mut f = tests_support_rle_bomb(1);
        f[5] = 20 << 3;
        assert_eq!(
            decompress_bounded(&f, 32 << 20, u32::MAX, &mut Vec::new()),
            Err(ProtoError::Compression)
        );
    }
}
