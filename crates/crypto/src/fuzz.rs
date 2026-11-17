//! Fuzz target body (`docs/specs/supporter-services.md` 23.4, principle
//! 9), shared by the cargo-fuzz binary in `fuzz/` and the crate's stable
//! replay test over `fuzz/seeds/` and `fuzz/regressions/`. Every parser
//! and verifier of this crate takes the same hostile bytes; none may
//! panic, and each answer is checked against what it claims.

use crate::{
    Identity, PublicKey, SEAL_OVERHEAD, ct_eq, der_sequence_len, ed25519_verify, hex, hkdf_sha256,
    hmac_sha256, hmac_verify, kdf::small_order, open, seal_with_nonce, unhex, verify,
};

/// The sealing key the target opens with (seeds carry blobs sealed with
/// it).
pub const FUZZ_KEY: [u8; 32] = [0x42; 32];
/// The associated data the target opens with.
pub const FUZZ_AAD: &[u8] = b"fuzz aad";

/// Hostile input to every parser and verifier: SEC1 points, PKCS#8 DER
/// (and its outer-length check), sealed blobs, stored-key hex, Ed25519
/// `public ‖ signature ‖ message`, P-256 `point ‖ signature ‖ message`,
/// and HMAC/HKDF over arbitrary splits.
pub fn crypto_inputs(data: &[u8]) {
    if let Ok(k) = PublicKey::from_sec1(data) {
        assert_eq!(k.sec1().as_slice(), data);
    }
    if let Some(n) = der_sequence_len(data) {
        assert!(n >= 2);
    }
    if let Ok(id) = Identity::from_pkcs8(data) {
        let sig = id.sign(data);
        assert!(verify(&id.public(), data, &sig));
    }
    if let Some(plain) = open(&FUZZ_KEY, FUZZ_AAD, data) {
        // Only an authentic blob opens, and it re-seals to itself.
        assert_eq!(plain.len() + SEAL_OVERHEAD, data.len());
        let nonce = data[1..13].try_into().unwrap_or([0; 12]);
        assert_eq!(seal_with_nonce(&FUZZ_KEY, &nonce, FUZZ_AAD, &plain), data);
    }
    if let Ok(text) = std::str::from_utf8(data)
        && let Some(bytes) = unhex(text)
    {
        assert_eq!(hex(&bytes), text);
    }
    if let (Some(public), Some(sig)) = (data.get(..32), data.get(32..96)) {
        let public: [u8; 32] = public.try_into().unwrap_or([0; 32]);
        let sig: [u8; 64] = sig.try_into().unwrap_or([0; 64]);
        let ok = ed25519_verify(&public, &data[96..], &sig);
        assert!(!(ok && small_order(&public)));
    }
    if let (Some(point), Some(sig)) = (data.get(..65), data.get(65..129))
        && let Ok(k) = PublicKey::from_sec1(point)
    {
        let sig: [u8; 64] = sig.try_into().unwrap_or([0; 64]);
        let _ = verify(&k, &data[129..], &sig);
    }
    let split = usize::from(data.first().copied().unwrap_or(0)).min(data.len());
    let (key, m) = data.split_at(split);
    let tag = hmac_sha256(key, m);
    assert!(hmac_verify(key, m, &tag));
    assert!(ct_eq(&tag, &hmac_sha256(key, m)));
    if let Some(t) = m.get(..32) {
        let t: [u8; 32] = t.try_into().unwrap_or([0; 32]);
        assert_eq!(
            hmac_verify(key, &m[32..], &t),
            t == hmac_sha256(key, &m[32..])
        );
    }
    let _ = hkdf_sha256(key, m, data);
}
