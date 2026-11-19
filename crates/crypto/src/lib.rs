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
//! Every primitive is aws-lc-rs's: ECDSA P-256 with SHA-256 and fixed
//! `r ‖ s` signatures (`ECDSA_P256_SHA256_FIXED[_SIGNING]`), PKCS#8 v1
//! import and export, ChaCha20-Poly1305 and SHA-256. Nothing here
//! implements a primitive itself.
//!
//! Secrets: a private key lives inside aws-lc (freed with its own
//! clearing); the PKCS#8 bytes [`Identity::pkcs8`] returns are the
//! caller's to wipe (wrap them in [`zeroize::Zeroizing`]); every copy this
//! crate makes of a secret (key bytes, opened plaintext on failure, the
//! hex text a [`KeychainStore`] passes to the keychain) is wiped on drop.

#![forbid(unsafe_code)]

use std::sync::Mutex;

use aws_lc_rs::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _,
    ParsedPublicKey,
};
use zeroize::{Zeroize as _, Zeroizing};

pub use zeroize;

pub mod context;
#[doc(hidden)]
pub mod fuzz;
mod kdf;
mod signer;

pub use kdf::{ct_eq, ed25519_verify, hkdf_sha256, hmac_sha256, hmac_verify, sha1_legacy};
pub use signer::KeySigner;

/// Length of a SEC1 uncompressed P-256 point.
pub const SEC1_LEN: usize = 65;
/// Length of a fixed-format P-256 signature (`r ‖ s`).
pub const SIGNATURE_LEN: usize = 64;
/// Version byte of a sealed blob (spec 15.3).
pub const SEAL_VERSION: u8 = 0x01;
/// Nonce length of ChaCha20-Poly1305.
pub const NONCE_LEN: usize = 12;
/// Tag length of ChaCha20-Poly1305.
pub const TAG_LEN: usize = 16;
/// The shortest sealed blob: version, nonce and tag around an empty
/// plaintext.
pub const SEAL_OVERHEAD: usize = 1 + NONCE_LEN + TAG_LEN;
/// At most this many seals per key (ADR 0113). The caller counts: the
/// daemon seals two notices per watch and re-seals only when the host's
/// label or tags change (spec 15.3), far below this bound.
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
    /// Not implemented by this build.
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

/// SHA-256.
#[must_use]
pub fn sha256(b: &[u8]) -> [u8; 32] {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, b);
    let mut out = [0; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// `N` bytes from the system's random source (relay `K_notify`, watch
/// handles).
pub fn random<const N: usize>() -> Result<[u8; N], CryptoError> {
    let mut b = [0u8; N];
    aws_lc_rs::rand::fill(&mut b).map_err(|_| CryptoError::Provider("random source".into()))?;
    Ok(b)
}

/// A key id: the first 16 bytes of SHA-256 of the SEC1 point (spec 15.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyId(pub [u8; 16]);

impl KeyId {
    /// 32 lowercase hex digits.
    #[must_use]
    pub fn hex(&self) -> String {
        hex(&self.0)
    }

    /// The id of a SEC1 point.
    #[must_use]
    pub fn of_sec1(point: &[u8; SEC1_LEN]) -> Self {
        let mut id = [0; 16];
        id.copy_from_slice(&sha256(point)[..16]);
        Self(id)
    }
}

fn hex(b: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for &x in b {
        s.push(char::from(DIGITS[usize::from(x >> 4)]));
        s.push(char::from(DIGITS[usize::from(x & 15)]));
    }
    s
}

fn unhex(s: &str) -> Option<Zeroizing<Vec<u8>>> {
    fn digit(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        }
    }
    let b = s.as_bytes();
    let (pairs, rest) = b.as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    let mut out = Zeroizing::new(Vec::with_capacity(pairs.len()));
    for pair in pairs {
        out.push(digit(pair[0])? << 4 | digit(pair[1])?);
    }
    Some(out)
}

/// The total length (header included) of the DER SEQUENCE that `der`
/// starts with, from its definite length (short form, or long form in one
/// or two bytes, minimal as DER requires).
fn der_sequence_len(der: &[u8]) -> Option<usize> {
    if *der.first()? != 0x30 {
        return None;
    }
    let first = *der.get(1)?;
    let (header, len): (usize, usize) = match first {
        0..=0x7f => (2, usize::from(first)),
        0x81 => {
            let n = *der.get(2)?;
            (n >= 0x80).then_some((3, usize::from(n)))?
        }
        0x82 => {
            let n = usize::from(*der.get(2)?) << 8 | usize::from(*der.get(3)?);
            (n >= 0x100).then_some((4, n))?
        }
        _ => return None,
    };
    header.checked_add(len)
}

/// A P-256 public key: a point checked to lie on the curve.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PublicKey {
    point: [u8; SEC1_LEN],
}

impl PublicKey {
    /// From a 65-byte SEC1 uncompressed point. Refuses any other length or
    /// encoding (compressed points, DER) and any point that is not on
    /// P-256 (aws-lc parses and checks the point).
    pub fn from_sec1(b: &[u8]) -> Result<Self, CryptoError> {
        let point: [u8; SEC1_LEN] = b
            .try_into()
            .map_err(|_| CryptoError::Invalid("public key length"))?;
        if point[0] != 0x04 {
            return Err(CryptoError::Invalid("public key encoding"));
        }
        ParsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point)
            .map_err(|_| CryptoError::Invalid("public key (not a P-256 point)"))?;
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

/// A P-256 identity (private key), held inside aws-lc.
pub struct Identity {
    pair: EcdsaKeyPair,
    public: PublicKey,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("key_id", &self.public.key_id().hex())
            .finish_non_exhaustive()
    }
}

impl Identity {
    fn of_pair(pair: EcdsaKeyPair) -> Result<Self, CryptoError> {
        let point = pair.public_key().as_ref();
        let public = PublicKey {
            point: point
                .try_into()
                .map_err(|_| CryptoError::Provider("unexpected public key length".into()))?,
        };
        Ok(Self { pair, public })
    }

    /// A new random identity (aws-lc's key generation and random source).
    pub fn generate() -> Result<Self, CryptoError> {
        let pair = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING)
            .map_err(|_| CryptoError::Provider("P-256 key generation".into()))?;
        Self::of_pair(pair)
    }

    /// From PKCS#8 DER (v1, or v2 with the public key, as aws-lc accepts
    /// them). Refuses keys of other curves or algorithms and malformed or
    /// trailing bytes.
    pub fn from_pkcs8(der: &[u8]) -> Result<Self, CryptoError> {
        // aws-lc parses one DER element and ignores what follows it; the
        // outer SEQUENCE must span the input exactly.
        if der_sequence_len(der) != Some(der.len()) {
            return Err(CryptoError::Invalid("PKCS#8 P-256 private key"));
        }
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, der)
            .map_err(|_| CryptoError::Invalid("PKCS#8 P-256 private key"))?;
        Self::of_pair(pair)
    }

    /// PKCS#8 v1 DER of the private key. A secret: the caller wipes it
    /// (wrap it in [`zeroize::Zeroizing`]). Empty if aws-lc cannot encode
    /// the key, which never imports.
    #[must_use]
    pub fn pkcs8(&self) -> Vec<u8> {
        // `Document` wipes its own buffer when dropped.
        self.pair
            .to_pkcs8v1()
            .map(|d| d.as_ref().to_vec())
            .unwrap_or_default()
    }

    /// Its key id.
    #[must_use]
    pub fn key_id(&self) -> KeyId {
        self.public.key_id()
    }

    /// Its public key.
    #[must_use]
    pub fn public(&self) -> PublicKey {
        self.public.clone()
    }

    /// ECDSA P-256 with SHA-256 over `m`, fixed `r ‖ s` (randomised). If
    /// aws-lc fails to sign (it has no documented failure for a valid key)
    /// the result is all zeros, which never verifies; see
    /// [`Identity::try_sign`] to see the failure.
    #[must_use]
    pub fn sign(&self, m: &[u8]) -> [u8; SIGNATURE_LEN] {
        self.try_sign(m).unwrap_or([0; SIGNATURE_LEN])
    }

    /// [`Identity::sign`], reporting a provider failure.
    pub fn try_sign(&self, m: &[u8]) -> Result<[u8; SIGNATURE_LEN], CryptoError> {
        let sig = self
            .pair
            .sign(&SystemRandom::new(), m)
            .map_err(|_| CryptoError::Provider("ECDSA signing".into()))?;
        sig.as_ref()
            .try_into()
            .map_err(|_| CryptoError::Provider("unexpected signature length".into()))
    }

    /// The identity stored under `(service, name)`, or a new one stored
    /// there (spec 18.4: created on first need). Stored bytes that do not
    /// import are an error and are never overwritten.
    pub fn load_or_create(
        store: &dyn KeyStore,
        service: &str,
        name: &str,
    ) -> Result<Self, CryptoError> {
        if let Some(der) = store.get(service, name)? {
            let der = Zeroizing::new(der);
            return Self::from_pkcs8(&der)
                .map_err(|_| CryptoError::Store(format!("{service}/{name} is not a P-256 key")));
        }
        let id = Self::generate()?;
        let der = Zeroizing::new(id.pkcs8());
        if der.is_empty() {
            return Err(CryptoError::Provider("PKCS#8 export".into()));
        }
        store.put(service, name, &der)?;
        Ok(id)
    }
}

/// Verifies a fixed-format P-256 SHA-256 signature. `false` for any
/// malformed or wrong signature (including all zeros and out-of-range
/// `r` or `s`).
#[must_use]
pub fn verify(k: &PublicKey, m: &[u8], s: &[u8; SIGNATURE_LEN]) -> bool {
    ParsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, k.point)
        .is_ok_and(|p| p.verify_sig(m, s).is_ok())
}

fn aead_key(k: &[u8; 32]) -> Option<LessSafeKey> {
    UnboundKey::new(&CHACHA20_POLY1305, k)
        .ok()
        .map(LessSafeKey::new)
}

/// `0x01 ‖ nonce ‖ ciphertext ‖ tag` with a random nonce (spec 15.3):
/// ChaCha20-Poly1305 under `k` with `aad` as associated data. Empty
/// (which never opens) if the random source or the cipher fails.
#[must_use]
pub fn seal(k: &[u8; 32], aad: &[u8], p: &[u8]) -> Vec<u8> {
    let mut nonce = [0; NONCE_LEN];
    if aws_lc_rs::rand::fill(&mut nonce).is_err() {
        return Vec::new();
    }
    seal_with_nonce(k, &nonce, aad, p)
}

/// [`seal`] with a given nonce, for fixtures only: a nonce must never be
/// used twice with one key.
#[must_use]
pub fn seal_with_nonce(k: &[u8; 32], nonce: &[u8; NONCE_LEN], aad: &[u8], p: &[u8]) -> Vec<u8> {
    let Some(key) = aead_key(k) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(SEAL_OVERHEAD + p.len());
    out.push(SEAL_VERSION);
    out.extend_from_slice(nonce);
    let mut body = Zeroizing::new(p.to_vec());
    match key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(*nonce),
        Aad::from(aad),
        &mut *body,
    ) {
        Ok(()) => {
            out.extend_from_slice(&body);
            out
        }
        Err(_) => Vec::new(),
    }
}

/// Opens a sealed blob: `None` unless the version is [`SEAL_VERSION`], the
/// blob is long enough, and the tag authenticates the ciphertext and `aad`
/// under `k`. Nothing of a failed opening is returned.
#[must_use]
pub fn open(k: &[u8; 32], aad: &[u8], c: &[u8]) -> Option<Vec<u8>> {
    if c.len() < SEAL_OVERHEAD || c[0] != SEAL_VERSION {
        return None;
    }
    let nonce: [u8; NONCE_LEN] = c[1..=NONCE_LEN].try_into().ok()?;
    let key = aead_key(k)?;
    let mut body = c[1 + NONCE_LEN..].to_vec();
    let n = match key.open_in_place(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(aad),
        &mut body,
    ) {
        Ok(plain) => plain.len(),
        Err(_) => {
            body.zeroize();
            return None;
        }
    };
    // Drop the tag (zeroised first, as it shares the buffer).
    body[n..].zeroize();
    body.truncate(n);
    Some(body)
}

/// A SHA-256 hash chain over records (spec 16.5: the access log). Each
/// record carries the hash of the record before it (all zeros for the
/// first); a record's hash is SHA-256 of its exact bytes, which include
/// that predecessor hash, so changing, dropping, inserting or reordering a
/// record breaks every later link.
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

    /// Appends a record written with [`HashChain::head`] as its
    /// predecessor; returns its hash, the new head.
    pub fn push(&mut self, record: &[u8]) -> [u8; 32] {
        self.head = sha256(record);
        self.head
    }

    /// Follows a record read back: `prev` is the predecessor hash the
    /// record carries. Refused (and the chain unchanged) unless `prev` is
    /// the head; otherwise the record is appended and its hash returned.
    pub fn follow(&mut self, prev: &[u8; 32], record: &[u8]) -> Result<[u8; 32], CryptoError> {
        if *prev != self.head {
            return Err(CryptoError::Invalid("hash chain link"));
        }
        Ok(self.push(record))
    }

    /// Checks a sequence of `(carried predecessor, record bytes)` from
    /// `start`: the chain after the last record, or the index of the first
    /// record whose link is broken.
    pub fn verify<'a>(
        start: [u8; 32],
        records: impl IntoIterator<Item = ([u8; 32], &'a [u8])>,
    ) -> Result<Self, u64> {
        let mut chain = Self::new(start);
        for (i, (prev, record)) in records.into_iter().enumerate() {
            chain.follow(&prev, record).map_err(|_| i as u64)?;
        }
        Ok(chain)
    }
}

/// Where private keys and `K_notify` keys are kept, by `(service, name)`;
/// backed by the keychain crate's headless chain (spec 18.3) through
/// [`KeychainStore`].
pub trait KeyStore: Send + Sync {
    /// The bytes stored under `(service, name)`.
    fn get(&self, service: &str, name: &str) -> Result<Option<Vec<u8>>, CryptoError>;
    /// Stores bytes (replacing).
    fn put(&self, service: &str, name: &str, value: &[u8]) -> Result<(), CryptoError>;
    /// Removes an entry (no error when absent).
    fn delete(&self, service: &str, name: &str) -> Result<(), CryptoError>;
}

/// A [`KeyStore`] over a keychain (normally
/// [`crabitty_keychain::headless_chain`]). Keychains store text, so the
/// bytes are kept as lowercase hex; a stored value that is not exactly
/// that is an error, never an empty key.
pub struct KeychainStore {
    keychain: Box<dyn crabitty_keychain::Keychain>,
}

impl std::fmt::Debug for KeychainStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeychainStore").finish_non_exhaustive()
    }
}

impl KeychainStore {
    /// Over `keychain`.
    #[must_use]
    pub fn new(keychain: Box<dyn crabitty_keychain::Keychain>) -> Self {
        Self { keychain }
    }
}

fn store_err(e: &crabitty_keychain::KeychainError) -> CryptoError {
    CryptoError::Store(e.to_string())
}

impl KeyStore for KeychainStore {
    fn get(&self, service: &str, name: &str) -> Result<Option<Vec<u8>>, CryptoError> {
        let Some(text) = self
            .keychain
            .get(service, name)
            .map_err(|e| store_err(&e))?
        else {
            return Ok(None);
        };
        let text = Zeroizing::new(text);
        let bytes = unhex(&text).ok_or(CryptoError::Invalid("stored key encoding"))?;
        Ok(Some(bytes.to_vec()))
    }

    fn put(&self, service: &str, name: &str, value: &[u8]) -> Result<(), CryptoError> {
        let text = Zeroizing::new(hex(value));
        self.keychain
            .set(service, name, &text)
            .map_err(|e| store_err(&e))
    }

    fn delete(&self, service: &str, name: &str) -> Result<(), CryptoError> {
        self.keychain
            .delete(service, name)
            .map_err(|e| store_err(&e))
    }
}

type Entries = Vec<((String, String), Zeroizing<Vec<u8>>)>;

/// A [`KeyStore`] in memory (tests and short-lived tools); wiped on drop.
#[derive(Default)]
pub struct MemoryKeyStore {
    entries: Mutex<Entries>,
}

impl std::fmt::Debug for MemoryKeyStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryKeyStore").finish_non_exhaustive()
    }
}

impl MemoryKeyStore {
    /// Whether any stored value contains `needle` (tests: a secret that
    /// must be stored nowhere).
    #[must_use]
    pub fn any_value_contains(&self, needle: &[u8]) -> bool {
        let g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        !needle.is_empty()
            && g.iter()
                .any(|(_, v)| v.windows(needle.len()).any(|w| w == needle))
    }
}

impl KeyStore for MemoryKeyStore {
    fn get(&self, service: &str, name: &str) -> Result<Option<Vec<u8>>, CryptoError> {
        let g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        Ok(g.iter()
            .find(|((s, n), _)| s == service && n == name)
            .map(|(_, v)| v.to_vec()))
    }

    fn put(&self, service: &str, name: &str, value: &[u8]) -> Result<(), CryptoError> {
        let mut g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|((s, n), _)| !(s == service && n == name));
        g.push((
            (service.to_owned(), name.to_owned()),
            Zeroizing::new(value.to_vec()),
        ));
        Ok(())
    }

    fn delete(&self, service: &str, name: &str) -> Result<(), CryptoError> {
        let mut g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|((s, n), _)| !(s == service && n == name));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn random_bytes_differ() {
        let a = super::random::<32>().unwrap();
        let b = super::random::<32>().unwrap();
        assert_ne!(a, b);
        assert_eq!(super::random::<16>().unwrap().len(), 16);
    }

    use super::*;

    #[test]
    fn sha256_and_key_ids() {
        assert_eq!(
            KeyId(sha256(b"abc")[..16].try_into().unwrap()).hex(),
            "ba7816bf8f01cfea414140de5dae2223"
        );
        let id = Identity::generate().unwrap();
        let point = id.public().sec1();
        let k = PublicKey::from_sec1(&point).unwrap();
        assert_eq!(k.sec1(), point);
        assert_eq!(k.key_id(), id.key_id());
        assert_eq!(k.key_id().hex().len(), 32);
        assert!(PublicKey::from_sec1(&point[..64]).is_err());
        let mut p = point;
        p[0] = 2;
        assert!(PublicKey::from_sec1(&p).is_err());
    }

    #[test]
    fn hex_round_trip_and_refusals() {
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(unhex(&hex(&all)).unwrap().as_slice(), all.as_slice());
        assert!(unhex("abc").is_none());
        assert!(unhex("AB").is_none());
        assert!(unhex("zz").is_none());
        assert_eq!(unhex("").unwrap().len(), 0);
    }

    #[test]
    fn der_sequence_lengths() {
        assert_eq!(der_sequence_len(&[0x30, 0x00]), Some(2));
        assert_eq!(der_sequence_len(&[0x30, 0x7f]), Some(0x81));
        assert_eq!(der_sequence_len(&[0x30, 0x81, 0x87]), Some(0x8a));
        assert_eq!(der_sequence_len(&[0x30, 0x81, 0x10]), None, "not minimal");
        assert_eq!(der_sequence_len(&[0x30, 0x82, 0x01, 0x00]), Some(0x104));
        assert_eq!(der_sequence_len(&[0x30, 0x82, 0x00, 0x90]), None);
        assert_eq!(der_sequence_len(&[0x30, 0x80]), None, "indefinite");
        assert_eq!(der_sequence_len(&[0x30, 0x83, 1, 0, 0]), None);
        assert_eq!(der_sequence_len(&[0x31, 0x00]), None);
        assert_eq!(der_sequence_len(&[0x30]), None);
        assert_eq!(der_sequence_len(&[]), None);
        let id = Identity::generate().unwrap();
        let der = Zeroizing::new(id.pkcs8());
        assert_eq!(der_sequence_len(&der), Some(der.len()));
    }

    #[test]
    fn debug_shows_no_secret() {
        let id = Identity::generate().unwrap();
        let d = format!("{id:?}");
        assert!(d.contains(&id.key_id().hex()), "{d}");
        let der = Zeroizing::new(id.pkcs8());
        assert!(!d.contains(&hex(&der[der.len() - 8..])));
    }
}
