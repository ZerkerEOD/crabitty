//! Identity keys, signatures, sealing and hash chains for the session
//! daemon (`docs/specs/remote-sessions.md` 15.3, 16.5, 18.4; the owner
//! spec's `crypto/`; ADR 0113: aws-lc-rs is the single provider).
//!
//! Linked only by the daemon side (`relay-client`, `sessiond` and the
//! session executable); never by the GUI,
//! the launcher or the plugin tool (`just session-guards`). aws-lc-sys
//! cannot be built for Windows from Linux (its C sources need the Windows
//! headers), so this crate and its dependents are type-checked for Windows
//! only by Windows CI (ADR 0130, "aws-lc-sys and Windows").
//!
//! WP-0 skeleton: [`sha256`], [`KeyId`] and the SEC1 length checks are
//! complete; key generation, signing, verification and sealing answer
//! "not implemented" (or fail closed: [`verify`] is `false`, [`open`] is
//! `None`) until WP-CRYPTO implements them.

#![forbid(unsafe_code)]

/// Length of a SEC1 uncompressed P-256 point.
pub const SEC1_LEN: usize = 65;
/// Length of a fixed-format P-256 signature (`r ‖ s`).
pub const SIGNATURE_LEN: usize = 64;
/// Version byte of a sealed blob (spec 15.3).
pub const SEAL_VERSION: u8 = 0x01;
/// Nonce length of ChaCha20-Poly1305.
pub const NONCE_LEN: usize = 12;
/// At most this many seals per key (ADR 0113).
pub const MAX_SEALS_PER_KEY: u64 = 1 << 24;

/// Why a cryptographic operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CryptoError {
    /// Malformed key, signature or encoding.
    Invalid(&'static str),
    /// The provider failed (random source, key generation).
    Provider(String),
    /// The key store failed.
    Store(String),
    /// Not implemented by this build (WP-0 skeleton).
    Unsupported(&'static str),
}

impl std::fmt::Display for CryptoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(w) => write!(f, "invalid {w}"),
            Self::Provider(m) => write!(f, "cryptography failed: {m}"),
            Self::Store(m) => write!(f, "key store failed: {m}"),
            Self::Unsupported(w) => write!(f, "not implemented yet: {w}"),
        }
    }
}

impl std::error::Error for CryptoError {}

/// SHA-256 (complete).
#[must_use]
pub fn sha256(b: &[u8]) -> [u8; 32] {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, b);
    let mut out = [0; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// A key id: the first 16 bytes of SHA-256 of the SEC1 point (spec 15.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyId(pub [u8; 16]);

impl KeyId {
    /// 32 lowercase hex digits (complete).
    #[must_use]
    pub fn hex(&self) -> String {
        use std::fmt::Write;
        self.0.iter().fold(String::with_capacity(32), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
    }

    /// The id of a SEC1 point (complete).
    #[must_use]
    pub fn of_sec1(point: &[u8; SEC1_LEN]) -> Self {
        let mut id = [0; 16];
        id.copy_from_slice(&sha256(point)[..16]);
        Self(id)
    }
}

/// A P-256 public key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PublicKey {
    point: [u8; SEC1_LEN],
}

impl PublicKey {
    /// From a 65-byte SEC1 uncompressed point.
    ///
    /// WP-0 skeleton: checks the length and the `0x04` prefix only;
    /// WP-CRYPTO adds the on-curve check.
    pub fn from_sec1(b: &[u8]) -> Result<Self, CryptoError> {
        let point: [u8; SEC1_LEN] = b
            .try_into()
            .map_err(|_| CryptoError::Invalid("public key length"))?;
        if point[0] != 0x04 {
            return Err(CryptoError::Invalid("public key encoding"));
        }
        Ok(Self { point })
    }

    /// The SEC1 point.
    #[must_use]
    pub fn sec1(&self) -> [u8; SEC1_LEN] {
        self.point
    }

    /// Its key id.
    #[must_use]
    pub fn key_id(&self) -> KeyId {
        KeyId::of_sec1(&self.point)
    }
}

/// A P-256 identity (private key).
#[derive(Debug)]
pub struct Identity {
    _skeleton: (),
}

impl Identity {
    /// A new random identity. WP-0 skeleton: refused.
    pub fn generate() -> Result<Self, CryptoError> {
        Err(CryptoError::Unsupported("identity generation (WP-CRYPTO)"))
    }

    /// From PKCS#8 DER. WP-0 skeleton: refused.
    pub fn from_pkcs8(der: &[u8]) -> Result<Self, CryptoError> {
        let _ = der;
        Err(CryptoError::Unsupported("PKCS#8 import (WP-CRYPTO)"))
    }

    /// PKCS#8 DER. WP-0 skeleton: unreachable in practice (no identity
    /// can be made); empty.
    #[must_use]
    pub fn pkcs8(&self) -> Vec<u8> {
        Vec::new()
    }

    /// Its key id. WP-0 skeleton: zero.
    #[must_use]
    pub fn key_id(&self) -> KeyId {
        KeyId([0; 16])
    }

    /// Its public key. WP-0 skeleton: unreachable in practice; a point
    /// that verifies nothing.
    #[must_use]
    pub fn public(&self) -> PublicKey {
        let mut point = [0; SEC1_LEN];
        point[0] = 0x04;
        PublicKey { point }
    }

    /// ECDSA P-256 SHA-256, fixed `r ‖ s`. WP-0 skeleton: unreachable in
    /// practice; zeros, which never verify.
    #[must_use]
    pub fn sign(&self, m: &[u8]) -> [u8; SIGNATURE_LEN] {
        let _ = m;
        [0; SIGNATURE_LEN]
    }
}

/// Verifies a fixed-format signature. WP-0 skeleton: always `false`.
#[must_use]
pub fn verify(k: &PublicKey, m: &[u8], s: &[u8; SIGNATURE_LEN]) -> bool {
    let _ = (k, m, s);
    false
}

/// `0x01 ‖ nonce ‖ ciphertext ‖ tag` with a random nonce (spec 15.3).
/// WP-0 skeleton: empty (which never opens).
#[must_use]
pub fn seal(k: &[u8; 32], aad: &[u8], p: &[u8]) -> Vec<u8> {
    let _ = (k, aad, p);
    Vec::new()
}

/// [`seal`] with a given nonce, for fixtures only. WP-0 skeleton: empty.
#[must_use]
pub fn seal_with_nonce(k: &[u8; 32], nonce: &[u8; NONCE_LEN], aad: &[u8], p: &[u8]) -> Vec<u8> {
    let _ = (k, nonce, aad, p);
    Vec::new()
}

/// Opens a sealed blob. WP-0 skeleton: always `None`.
#[must_use]
pub fn open(k: &[u8; 32], aad: &[u8], c: &[u8]) -> Option<Vec<u8>> {
    let _ = (k, aad, c);
    None
}

/// A SHA-256 hash chain over records (spec 16.5: the access log).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HashChain {
    head: [u8; 32],
}

impl HashChain {
    /// A chain whose previous hash is `head` (all zeros for a new log).
    #[must_use]
    pub fn new(head: [u8; 32]) -> Self {
        Self { head }
    }

    /// The hash the next record carries as its predecessor.
    #[must_use]
    pub fn head(&self) -> [u8; 32] {
        self.head
    }
}

/// Where private keys and `K_notify` keys are kept, by `(service, name)`;
/// backed by the keychain crate's headless chain (spec 18.3). WP-CRYPTO
/// implements it over the keychain (with `default-features = false`, so
/// the daemon's graph has no `gio`).
pub trait KeyStore: Send + Sync {
    /// The bytes stored under `(service, name)`.
    fn get(&self, service: &str, name: &str) -> Result<Option<Vec<u8>>, CryptoError>;
    /// Stores bytes (replacing).
    fn put(&self, service: &str, name: &str, value: &[u8]) -> Result<(), CryptoError>;
    /// Removes an entry (no error when absent).
    fn delete(&self, service: &str, name: &str) -> Result<(), CryptoError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_and_key_ids() {
        assert_eq!(
            KeyId(sha256(b"abc")[..16].try_into().unwrap()).hex(),
            "ba7816bf8f01cfea414140de5dae2223"
        );
        let mut point = [7u8; SEC1_LEN];
        point[0] = 4;
        let k = PublicKey::from_sec1(&point).unwrap();
        assert_eq!(k.sec1(), point);
        assert_eq!(k.key_id().hex().len(), 32);
        assert!(PublicKey::from_sec1(&point[..64]).is_err());
        point[0] = 2;
        assert!(PublicKey::from_sec1(&point).is_err());
    }

    #[test]
    fn skeleton_fails_closed() {
        assert!(Identity::generate().is_err());
        let mut point = [0u8; SEC1_LEN];
        point[0] = 4;
        let k = PublicKey::from_sec1(&point).unwrap();
        assert!(!verify(&k, b"m", &[0; SIGNATURE_LEN]));
        assert_eq!(open(&[0; 32], b"", &seal(&[0; 32], b"", b"x")), None);
    }
}
