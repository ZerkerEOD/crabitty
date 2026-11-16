//! The hash chain and checkpoint signatures (FORMAT.md sections 2 and 2.1).
//!
//! Each record carries the SHA-256 of the previous record's line (without
//! its line feed) in `prev`; `segment` and `checkpoint` records are signed
//! with Ed25519 over a context string and the SHA-256 of their unsigned
//! form.

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

/// A record's hash.
pub type Hash = [u8; 32];

/// `prev` of the very first record.
pub const GENESIS: Hash = [0; 32];

/// Context prefix of the signed message.
pub const SIGN_CONTEXT: &[u8] = b"audit-log checkpoint v1\n";

/// How a signed line ends when it carries no signature.
pub const UNSIGNED_TAIL: &str = ",\"sig\":null}";

/// SHA-256 of a line (without its line feed).
pub fn hash(line: &[u8]) -> Hash {
    Sha256::digest(line).into()
}

/// SHA-256 of a line, lower-case hex.
pub fn link(line: &[u8]) -> String {
    hex(&hash(line))
}

/// Lower-case hex.
pub fn hex(bytes: &[u8]) -> String {
    const D: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(D[(b >> 4) as usize] as char);
        s.push(D[(b & 15) as usize] as char);
    }
    s
}

/// Decodes exactly `N` bytes of lower-case hex.
pub fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let b = s.as_bytes();
    if b.len() != N * 2 {
        return None;
    }
    let val = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = (val(b[2 * i])? << 4) | val(b[2 * i + 1])?;
    }
    Some(out)
}

/// The message a signed record's signature covers: the context, then the
/// SHA-256 of the unsigned form.
pub fn signed_message(unsigned_line: &[u8]) -> Vec<u8> {
    let mut m = SIGN_CONTEXT.to_vec();
    m.extend_from_slice(&hash(unsigned_line));
    m
}

/// A per-installation signing key.
#[derive(Clone)]
pub struct Signer {
    key: SigningKey,
}

impl std::fmt::Debug for Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the secret half.
        f.debug_struct("Signer")
            .field("public", &self.public_hex())
            .finish()
    }
}

impl Signer {
    /// From the 32-byte seed.
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self {
            key: SigningKey::from_bytes(seed),
        }
    }

    /// A new key from the operating system's random generator.
    pub fn generate() -> Result<Self, String> {
        let mut seed = [0u8; 32];
        getrandom::getrandom(&mut seed).map_err(|e| format!("no random source: {e}"))?;
        let s = Self::from_seed(&seed);
        seed.fill(0);
        Ok(s)
    }

    /// The seed (for the keychain only).
    pub fn seed(&self) -> [u8; 32] {
        self.key.to_bytes()
    }

    /// The public key.
    pub fn public(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    /// The public key, hex.
    pub fn public_hex(&self) -> String {
        hex(&self.public())
    }

    /// Signs a line given in its unsigned form (ending in
    /// [`UNSIGNED_TAIL`]) and returns the signed line.
    pub fn sign_line(&self, unsigned_line: &str) -> String {
        let sig = self.key.sign(&signed_message(unsigned_line.as_bytes()));
        let cut = unsigned_line
            .strip_suffix("null}")
            .unwrap_or(unsigned_line)
            .len();
        let mut out = String::with_capacity(cut + 131);
        out.push_str(&unsigned_line[..cut]);
        out.push('"');
        out.push_str(&hex(&sig.to_bytes()));
        out.push_str("\"}");
        out
    }
}

/// Why a signature does not verify.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SigError {
    /// The key is not a valid Ed25519 point.
    BadKey,
    /// The signature does not verify.
    Invalid,
}

/// The unsigned form of a signed line, if it ends like one with a
/// signature (`,"sig":"<128 hex>"}`).
pub fn unsigned_form(line: &[u8]) -> Option<Vec<u8>> {
    let tail = 131; // '"' + 128 hex + '"' + '}'
    let head = line.len().checked_sub(tail)?;
    let (a, b) = line.split_at(head);
    if !a.ends_with(b",\"sig\":") || b[0] != b'"' || b[129] != b'"' || b[130] != b'}' {
        return None;
    }
    let mut u = a.to_vec();
    u.extend_from_slice(b"null}");
    Some(u)
}

/// Checks a signed line's signature against `key`.
pub fn verify_line(line: &[u8], key: &[u8; 32], sig: &[u8; 64]) -> Result<(), SigError> {
    let vk = VerifyingKey::from_bytes(key).map_err(|_| SigError::BadKey)?;
    let unsigned = unsigned_form(line).ok_or(SigError::Invalid)?;
    let sig = Signature::from_bytes(sig);
    vk.verify_strict(&signed_message(&unsigned), &sig)
        .map_err(|_| SigError::Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips() {
        let h = hash(b"x");
        assert_eq!(unhex::<32>(&hex(&h)), Some(h));
        assert_eq!(unhex::<2>("0A00"), None);
        assert_eq!(unhex::<2>("0a0"), None);
        assert_eq!(
            link(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn signs_and_verifies_lines() {
        let s = Signer::from_seed(&[7; 32]);
        let u = format!(
            "{{\"v\":1,\"kind\":\"checkpoint\",\"key\":\"{}\"{UNSIGNED_TAIL}",
            s.public_hex()
        );
        let line = s.sign_line(&u);
        assert_eq!(unsigned_form(line.as_bytes()).unwrap(), u.as_bytes());
        let sig: [u8; 64] = unhex(&line[line.len() - 130..line.len() - 2]).unwrap();
        assert_eq!(verify_line(line.as_bytes(), &s.public(), &sig), Ok(()));
        let other = Signer::from_seed(&[8; 32]);
        assert_eq!(
            verify_line(line.as_bytes(), &other.public(), &sig),
            Err(SigError::Invalid)
        );
        let tampered = line.replace("checkpoint", "checkpoinT");
        assert_eq!(
            verify_line(tampered.as_bytes(), &s.public(), &sig),
            Err(SigError::Invalid)
        );
        assert!(format!("{s:?}").contains(&s.public_hex()));
    }
}
