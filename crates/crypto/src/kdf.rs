//! Phase 6 primitives (`docs/specs/supporter-services.md` 27.2.1; ADR
//! 0113: aws-lc-rs is the only provider): HMAC-SHA256, HKDF-SHA256,
//! Ed25519 verification, SHA-1 for the WebSocket handshake only, and a
//! constant-time comparison. Thin wrappers over aws-lc-rs; the test vectors
//! of RFC 4231, RFC 5869 and RFC 8032 are WP-CRYPTO6's.

use aws_lc_rs::{constant_time, digest, hkdf, hmac, signature};

/// HMAC-SHA256 of `m` under `key` (RFC 2104).
#[must_use]
pub fn hmac_sha256(key: &[u8], m: &[u8]) -> [u8; 32] {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let tag = hmac::sign(&k, m);
    let mut out = [0; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

/// Whether `tag` is HMAC-SHA256 of `m` under `key`, compared in constant
/// time.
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

/// HKDF-SHA256 (RFC 5869), 32 bytes of output. An empty `salt` is the
/// RFC's "not provided" (HMAC pads the key with zeros either way).
#[must_use]
pub fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(ikm);
    let mut out = [0; 32];
    let info = [info];
    // 32 bytes is far below HKDF's limit of 255 × 32, so neither step can
    // fail; on an impossible failure the output stays all zeros, which the
    // callers' AEAD and MAC checks then refuse.
    if let Ok(okm) = prk.expand(&info, Len32) {
        let _ = okm.fill(&mut out);
    }
    out
}

/// Whether `sig` is a valid Ed25519 signature (RFC 8032) of `m` by
/// `public`. Used for grant fixtures and self-tests only, never as an
/// authorisation input on a client (spec 9.2).
#[must_use]
pub fn ed25519_verify(public: &[u8; 32], m: &[u8], sig: &[u8; 64]) -> bool {
    signature::UnparsedPublicKey::new(&signature::ED25519, public)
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

/// `a == b` in time independent of the contents (not of the lengths).
#[must_use]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    #[allow(deprecated)]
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
}
