//! Phase 6 primitives (`docs/specs/supporter-services.md` 27.2.1; ADR
//! 0113: aws-lc-rs is the only provider): HMAC-SHA256, HKDF-SHA256,
//! Ed25519 verification, SHA-1 for the WebSocket handshake only, and a
//! constant-time comparison. Thin wrappers over aws-lc-rs; the RFC 4231,
//! RFC 5869 and RFC 8032 test vectors are in `tests/rfc_vectors.rs`.

use aws_lc_rs::{constant_time, digest, hkdf, hmac, signature};

/// HMAC-SHA256 of `m` under `key` (RFC 2104). Keys longer than the
/// 64-byte block are hashed first, as RFC 2104 says.
#[must_use]
pub fn hmac_sha256(key: &[u8], m: &[u8]) -> [u8; 32] {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let tag = hmac::sign(&k, m);
    let mut out = [0; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

/// Whether `tag` is HMAC-SHA256 of `m` under `key`, compared in constant
/// time (aws-lc's `CRYPTO_memcmp`). Only the full 32-byte tag is
/// accepted: there is no truncated-tag check, by type.
#[must_use]
pub fn hmac_verify(key: &[u8], m: &[u8], tag: &[u8; 32]) -> bool {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::verify(&k, m, tag).is_ok()
}

/// The output length of [`hkdf_sha256`].
struct Len32;

impl hkdf::KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

/// HKDF-SHA256 (RFC 5869), 32 bytes of output (one HMAC block, `T(1)`).
/// An empty `salt` is the RFC's "not provided" (2.2: a string of HashLen
/// zeros, which HMAC's key padding makes identical to an empty key); the
/// spec's "salt: none" is `&[]`. `info` is used exactly as given: callers
/// pass the full context (`context::ctx(..)` and any fields after it).
#[must_use]
pub fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(ikm);
    let mut out = [0; 32];
    let info = [info];
    // 32 bytes is far below HKDF's limit of 255 × 32 and `fill` gets
    // exactly the length `expand` was given, so aws-lc-rs's own checks
    // cannot fail; only aws-lc's C `HKDF` could, and it has no failure
    // for these inputs. Should it fail anyway the output must not be a
    // value both ends could agree on (all zeros would be a known key for
    // an AEAD), so it is fresh random bytes that no peer derives: sealing
    // and MAC checks then fail closed.
    let ok = prk
        .expand(&info, Len32)
        .and_then(|okm| okm.fill(&mut out))
        .is_ok();
    if !ok {
        // Both the KDF and the random source failing leaves no output
        // that is not a known key, so that (input-independent, never
        // observed: aws-lc's `RAND_bytes` aborts rather than fail) ends
        // here.
        assert!(
            aws_lc_rs::rand::fill(&mut out).is_ok(),
            "HKDF and the random source both failed"
        );
    }
    out
}

/// Encodings of the Ed25519 points of small order (dividing the cofactor
/// 8), with the sign bit cleared: the five y coordinates of those points
/// (0, 1, p − 1 and the two order-8 ones) and the non-canonical encodings
/// p and p + 1 of y = 0 and y = 1. A public key equal to one of them
/// lets anyone "sign" (the identity key verifies `R` = identity, `S` = 0
/// for every message under aws-lc's cofactorless check). Each entry was
/// checked by computing `[8]P` (scratch script, CRYPTO6 report).
const SMALL_ORDER: [[u8; 32]; 7] = [
    // y = 0 (order 4).
    [0; 32],
    // y = 1, the identity (order 1).
    [
        1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0,
    ],
    // Order 8.
    [
        0x26, 0xe8, 0x95, 0x8f, 0xc2, 0xb2, 0x27, 0xb0, 0x45, 0xc3, 0xf4, 0x89, 0xf2, 0xef, 0x98,
        0xf0, 0xd5, 0xdf, 0xac, 0x05, 0xd3, 0xc6, 0x33, 0x39, 0xb1, 0x38, 0x02, 0x88, 0x6d, 0x53,
        0xfc, 0x05,
    ],
    // Order 8.
    [
        0xc7, 0x17, 0x6a, 0x70, 0x3d, 0x4d, 0xd8, 0x4f, 0xba, 0x3c, 0x0b, 0x76, 0x0d, 0x10, 0x67,
        0x0f, 0x2a, 0x20, 0x53, 0xfa, 0x2c, 0x39, 0xcc, 0xc6, 0x4e, 0xc7, 0xfd, 0x77, 0x92, 0xac,
        0x03, 0x7a,
    ],
    // y = p − 1 (order 2).
    [
        0xec, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x7f,
    ],
    // y = p, a non-canonical 0.
    [
        0xed, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x7f,
    ],
    // y = p + 1, a non-canonical 1.
    [
        0xee, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x7f,
    ],
];

/// Whether `public` encodes a point of small order (any sign bit).
pub(crate) fn small_order(public: &[u8; 32]) -> bool {
    let mut y = *public;
    y[31] &= 0x7f;
    SMALL_ORDER.contains(&y)
}

/// Whether `sig` is a valid Ed25519 signature (RFC 8032 5.1.7) of `m` by
/// `public`. Used for grant fixtures and self-tests only, never as an
/// authorisation input on a client (spec 9.2).
///
/// Strictness (aws-lc 0.47.0's `ed25519_verify_internal`, read in the
/// cached source): `S` must be below the group order `L` and the top
/// three bits of the last byte clear (a non-canonical `S + L` is
/// refused); the check is cofactorless and compares the encoding of
/// `[S]B − [k]A` with the signature's `R` bytes, so a non-canonical `R`
/// never verifies. aws-lc accepts public keys of small order; this
/// function refuses them (`SMALL_ORDER`), so no key verifies a signature
/// that its holder did not make.
#[must_use]
pub fn ed25519_verify(public: &[u8; 32], m: &[u8], sig: &[u8; 64]) -> bool {
    !small_order(public)
        && signature::UnparsedPublicKey::new(&signature::ED25519, public)
            .verify(m, sig)
            .is_ok()
}

/// SHA-1. Only for `Sec-WebSocket-Accept` (RFC 6455 4.2.2), which fixes
/// the hash; never for anything that needs collision resistance.
#[must_use]
pub fn sha1_legacy(b: &[u8]) -> [u8; 20] {
    let d = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, b);
    let mut out = [0; 20];
    out.copy_from_slice(d.as_ref());
    out
}

/// `a == b` in time independent of the contents (aws-lc's
/// `CRYPTO_memcmp`), not of the lengths: unequal lengths answer `false`
/// at once, so compare values whose length is public (a MAC, a token of
/// fixed size). Use it for every comparison of a secret, a MAC or a
/// bearer token.
#[must_use]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    constant_time::verify_slices_are_equal(a, b).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_round_trip_and_tamper() {
        let t = hmac_sha256(b"k", b"m");
        assert!(hmac_verify(b"k", b"m", &t));
        assert!(!hmac_verify(b"k", b"n", &t));
        assert!(!hmac_verify(b"j", b"m", &t));
    }

    #[test]
    fn sha1_of_the_rfc_6455_example() {
        // RFC 6455 1.3: the accept value of "dGhlIHNhbXBsZSBub25jZQ=="
        // is base64("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=").
        let d = sha1_legacy(b"dGhlIHNhbXBsZSBub25jZQ==258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        assert_eq!(
            d,
            [
                0xb3, 0x7a, 0x4f, 0x2c, 0xc0, 0x62, 0x4f, 0x16, 0x90, 0xf6, 0x46, 0x06, 0xcf, 0x38,
                0x59, 0x45, 0xb2, 0xbe, 0xc4, 0xea
            ]
        );
    }

    #[test]
    fn hkdf_differs_by_info_and_ct_eq_compares() {
        assert_ne!(hkdf_sha256(b"k", b"", b"a"), hkdf_sha256(b"k", b"", b"b"));
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }

    #[test]
    fn ed25519_refuses_garbage() {
        assert!(!ed25519_verify(&[0; 32], b"m", &[0; 64]));
    }

    #[test]
    fn small_order_table_ignores_the_sign_bit_only() {
        for e in SMALL_ORDER {
            assert!(small_order(&e));
            let mut s = e;
            s[31] |= 0x80;
            assert!(small_order(&s));
            let mut other = e;
            other[1] ^= 1;
            assert!(!small_order(&other));
        }
    }
}
