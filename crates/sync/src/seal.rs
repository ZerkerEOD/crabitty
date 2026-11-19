//! Blob sealing (spec 11.1): `0x01 ‖ nonce ‖ ChaCha20-Poly1305(blob key,
//! nonce, zstd(plaintext), aad = PROTOCOL_CONTEXT ‖ " sync v1" ‖ 0x00 ‖ ns
//! ‖ blob id ‖ version (u64 BE) ‖ epoch (u32 BE))`, the blob key
//! `HKDF-SHA256(K_sync, salt: none, info = PROTOCOL_CONTEXT ‖ " sync blob
//! v1" ‖ 0x00 ‖ blob id)`; decompression bounded by 1 MiB and 1:256.
//!
//! The AAD binds the namespace, the blob id, the version and the epoch, so
//! a server cannot move a blob to another id, namespace or epoch, or
//! relabel an old version with a newer number: the only rollback left is
//! offering an old (blob, version) pair, which [`crate::SyncState`] and the
//! client refuse by version.

use std::io::Read as _;

use crabitty_crypto::zeroize::Zeroizing;
use crabitty_crypto::{NONCE_LEN, SEAL_OVERHEAD, context, hkdf_sha256};
use ruzstd::decoding::StreamingDecoder;
use ruzstd::encoding::{CompressionLevel, compress};

use crate::client::MAX_BLOB;
use crate::{SyncError, SyncKey};

/// Largest plaintext (11.1: 1 MiB).
pub const MAX_PLAINTEXT: usize = 1 << 20;
/// Largest decompression ratio (the Phase 5 cap, 1:256).
pub const MAX_RATIO: usize = 256;
/// Smallest decoder window ruzstd's fastest level declares.
const MIN_WINDOW: u64 = 128 << 10;
/// Largest decoder window accepted.
const MAX_WINDOW: u64 = 8 << 20;

fn blob_key(k: &SyncKey, id: &[u8; 16]) -> Zeroizing<[u8; 32]> {
    let mut info = context::ctx(context::kdf::SYNC_BLOB);
    info.push(0);
    info.extend_from_slice(id);
    Zeroizing::new(hkdf_sha256(k.key(), &[], &info))
}

/// The AEAD associated data of a blob version (11.1).
#[must_use]
pub(crate) fn aad(ns: &[u8; 16], id: &[u8; 16], version: u64, epoch: u32) -> Vec<u8> {
    let mut a = context::ctx(context::aad::SYNC);
    a.push(0);
    a.extend_from_slice(ns);
    a.extend_from_slice(id);
    a.extend_from_slice(&version.to_be_bytes());
    a.extend_from_slice(&epoch.to_be_bytes());
    a
}

/// Seals one blob version with a random nonce. Refuses a plaintext over
/// [`MAX_PLAINTEXT`], version 0 (the server stores versions from 1), a
/// version above 2^63 − 1 (the server's bound), and a result over
/// the server's blob bound.
pub fn seal_blob(
    k: &SyncKey,
    id: &[u8; 16],
    version: u64,
    plaintext: &[u8],
) -> Result<Vec<u8>, SyncError> {
    let nonce: [u8; NONCE_LEN] =
        crabitty_crypto::random().map_err(|_| SyncError::Invalid("random source"))?;
    seal_blob_with_nonce(k, id, version, plaintext, &nonce)
}

/// [`seal_blob`] with a given nonce, for fixtures only: a nonce must never
/// be used twice with one blob key.
pub fn seal_blob_with_nonce(
    k: &SyncKey,
    id: &[u8; 16],
    version: u64,
    plaintext: &[u8],
    nonce: &[u8; NONCE_LEN],
) -> Result<Vec<u8>, SyncError> {
    if plaintext.len() > MAX_PLAINTEXT {
        return Err(SyncError::Invalid("blob plaintext (over 1 MiB)"));
    }
    if version == 0 || version > crate::client::MAX_VERSION {
        return Err(SyncError::Invalid("blob version"));
    }
    let mut packed = Zeroizing::new(Vec::with_capacity(plaintext.len() / 2 + 64));
    compress(plaintext, &mut *packed, CompressionLevel::Fastest);
    // What `open_blob` would refuse is never sealed: the 1:256 ratio cap
    // applies to honest blobs too (a very repetitive file cannot sync).
    if plaintext.len() > packed.len().saturating_mul(MAX_RATIO) {
        return Err(SyncError::Invalid(
            "blob plaintext (compresses beyond 1:256)",
        ));
    }
    if packed.len() + SEAL_OVERHEAD > MAX_BLOB {
        return Err(SyncError::Invalid(
            "blob (over the server's bound once sealed)",
        ));
    }
    let key = blob_key(k, id);
    let out =
        crabitty_crypto::seal_with_nonce(&key, nonce, &aad(&k.ns, id, version, k.epoch), &packed);
    if out.is_empty() {
        return Err(SyncError::Invalid("blob (the cipher failed)"));
    }
    Ok(out)
}

/// Opens one blob version: `Invalid` unless the framing, the tag (over the
/// namespace, id, version and the key's epoch) and the bounded
/// decompression all succeed. Nothing of a failed opening is returned.
pub fn open_blob(
    k: &SyncKey,
    id: &[u8; 16],
    version: u64,
    sealed: &[u8],
) -> Result<Vec<u8>, SyncError> {
    if sealed.len() < SEAL_OVERHEAD || sealed.len() > MAX_BLOB {
        return Err(SyncError::Invalid("blob (length)"));
    }
    let key = blob_key(k, id);
    let packed = Zeroizing::new(
        crabitty_crypto::open(&key, &aad(&k.ns, id, version, k.epoch), sealed)
            .ok_or(SyncError::Invalid("blob (does not open)"))?,
    );
    decompress(&packed)
}

/// Decompresses exactly one zstd frame into at most `min(1 MiB, input ×
/// 256)` bytes.
pub(crate) fn decompress(input: &[u8]) -> Result<Vec<u8>, SyncError> {
    const BAD: SyncError = SyncError::Invalid("blob (compression)");
    let limit = MAX_PLAINTEXT.min(input.len().saturating_mul(MAX_RATIO));
    let mut src = input;
    let window = (limit as u64).clamp(MIN_WINDOW, MAX_WINDOW);
    let mut dec = StreamingDecoder::new_with_max_window_size(&mut src, window).map_err(|_| BAD)?;
    let mut out = Vec::new();
    let mut chunk = [0u8; 16 << 10];
    loop {
        let n = dec.read(&mut chunk).map_err(|_| BAD)?;
        if n == 0 {
            break;
        }
        if out.len() + n > limit {
            return Err(BAD);
        }
        out.extend_from_slice(&chunk[..n]);
    }
    drop(dec);
    if !src.is_empty() {
        return Err(BAD);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob_id;

    fn key() -> SyncKey {
        SyncKey::new([7; 32], 3, [9; 16])
    }

    #[test]
    fn round_trip_and_binding() {
        let k = key();
        let id = blob_id(&k, "config");
        let s = seal_blob(&k, &id, 4, b"font.size = 12\n").unwrap();
        assert_eq!(s[0], 0x01);
        assert_eq!(open_blob(&k, &id, 4, &s).unwrap(), b"font.size = 12\n");
        // Another version, id, namespace, epoch or key: refused.
        assert!(open_blob(&k, &id, 5, &s).is_err());
        assert!(open_blob(&k, &blob_id(&k, "theme:a"), 4, &s).is_err());
        assert!(open_blob(&SyncKey::new([7; 32], 3, [8; 16]), &id, 4, &s).is_err());
        assert!(open_blob(&SyncKey::new([7; 32], 4, [9; 16]), &id, 4, &s).is_err());
        assert!(open_blob(&SyncKey::new([6; 32], 3, [9; 16]), &id, 4, &s).is_err());
        let mut t = s.clone();
        let last = t.len() - 1;
        t[last] ^= 1;
        assert!(open_blob(&k, &id, 4, &t).is_err());
        // Random nonces: two seals differ.
        assert_ne!(s, seal_blob(&k, &id, 4, b"font.size = 12\n").unwrap());
    }

    #[test]
    fn bounds() {
        let k = key();
        let id = [1; 16];
        assert!(seal_blob(&k, &id, 0, b"x").is_err());
        assert!(seal_blob(&k, &id, crate::client::MAX_VERSION + 1, b"x").is_err());
        assert!(seal_blob(&k, &id, crate::client::MAX_VERSION, b"x").is_ok());
        assert!(seal_blob(&k, &id, 1, &vec![0; MAX_PLAINTEXT + 1]).is_err());
        // A full-size plaintext that compresses within 1:256.
        let mut text = Vec::with_capacity(MAX_PLAINTEXT);
        let mut x: u32 = 1;
        while text.len() < MAX_PLAINTEXT {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            text.push(b'a' + (x >> 16) as u8 % 26);
        }
        let big = seal_blob(&k, &id, 1, &text).unwrap();
        assert_eq!(open_blob(&k, &id, 1, &big).unwrap(), text);
        // One that compresses beyond it is refused at sealing, never
        // produced unopenable.
        assert!(seal_blob(&k, &id, 1, &vec![b'a'; MAX_PLAINTEXT]).is_err());
        let empty = seal_blob(&k, &id, 1, b"").unwrap();
        assert!(empty.len() >= crate::client::MIN_BLOB);
        assert_eq!(open_blob(&k, &id, 1, &empty).unwrap(), b"");
        assert!(open_blob(&k, &id, 1, &[1; 10]).is_err());
    }

    #[test]
    fn ratio_and_size_bombs_are_refused() {
        // A frame that decompresses beyond 1:256 of its size.
        let mut packed = Vec::new();
        compress(
            &vec![0u8; 512 << 10][..],
            &mut packed,
            CompressionLevel::Fastest,
        );
        assert!(packed.len() * MAX_RATIO < 512 << 10, "{}", packed.len());
        assert!(decompress(&packed).is_err());
        // Trailing bytes and a second frame are refused.
        let mut one = Vec::new();
        compress(&b"abc"[..], &mut one, CompressionLevel::Fastest);
        assert_eq!(decompress(&one).unwrap(), b"abc");
        let mut two = one.clone();
        two.extend_from_slice(&one);
        assert!(decompress(&two).is_err());
        assert!(decompress(&[]).is_err());
    }
}
