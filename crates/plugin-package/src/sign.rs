//! Signing (`+plugin sign`, spec 7.4): minisign's pre-hashed format,
//! implemented from the published format description
//! (jedisct1.github.io/minisign, "Signature format", "Public key format",
//! "Secret key format"; read 2026-11-16) over `ed25519-dalek` and
//! `blake2`. Verification stays with `minisign-verify`
//! ([`crate::signature`]); the tests verify every signature made here with
//! it.
//!
//! - Public key: `base64("Ed" || key_id[8] || ed25519_pk[32])`.
//! - Signature file: an untrusted comment line, `base64("ED" ||
//!   key_id || ed25519(BLAKE2b-512(file)))`, the trusted comment line,
//!   and `base64(ed25519(signature[64] || trusted_comment))`.
//! - Secret key file: `base64("Ed" || kdf || "B2" || salt[32] ||
//!   opslimit[8] || memlimit[8] || key_id[8] || sk[64] || checksum[32])`
//!   with `checksum = BLAKE2b-256("Ed" || key_id || sk)` and `sk = seed ||
//!   pk`. Only unencrypted keys (`kdf` = two zero bytes, as `minisign -G
//!   -W` writes them) are read; an scrypt-encrypted key (`kdf` = `Sc`) is
//!   refused with a message saying so (no password prompt in v1).

use blake2::{Blake2b256, Blake2b512, Digest};
use ed25519_dalek::{Signer, SigningKey};

/// Why signing failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignError {
    /// The secret key file does not parse or its checksum is wrong.
    BadKey(String),
    /// The key is encrypted (scrypt); not supported.
    EncryptedKey,
    /// A comment contains a line break.
    BadComment,
}

impl std::fmt::Display for SignError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadKey(m) => write!(f, "secret key: {m}"),
            Self::EncryptedKey => f.write_str(
                "the secret key is password-protected; this tool reads only unencrypted \
                 minisign keys (`minisign -G -W`)",
            ),
            Self::BadComment => f.write_str("a comment may not contain a line break"),
        }
    }
}

impl std::error::Error for SignError {}

/// A minisign secret key.
#[derive(Clone)]
pub struct SecretKey {
    key_id: [u8; 8],
    signing: SigningKey,
}

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretKey")
            .field("key_id", &self.key_id_hex())
            .finish_non_exhaustive()
    }
}

const SK_LEN: usize = 2 + 2 + 2 + 32 + 8 + 8 + 8 + 64 + 32;

impl SecretKey {
    /// A key from a 32-byte Ed25519 seed and a key id (tests and fixtures;
    /// real keys come from `minisign -G -W`).
    pub fn from_seed(seed: [u8; 32], key_id: [u8; 8]) -> Self {
        Self {
            key_id,
            signing: SigningKey::from_bytes(&seed),
        }
    }

    /// The key id as minisign prints it (upper-case hex of the
    /// little-endian number).
    pub fn key_id_hex(&self) -> String {
        format!("{:016X}", u64::from_le_bytes(self.key_id))
    }

    /// Parses an unencrypted minisign secret key file.
    pub fn parse(text: &str) -> Result<Self, SignError> {
        if text.len() > 4096 {
            return Err(SignError::BadKey("too large".into()));
        }
        let line = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("untrusted comment:"))
            .ok_or_else(|| SignError::BadKey("no key line".into()))?;
        let b = b64_decode(line).ok_or_else(|| SignError::BadKey("not base64".into()))?;
        if b.len() != SK_LEN || &b[0..2] != b"Ed" || &b[4..6] != b"B2" {
            return Err(SignError::BadKey(
                "not a minisign Ed25519 secret key".into(),
            ));
        }
        match &b[2..4] {
            [0, 0] => {}
            b"Sc" => return Err(SignError::EncryptedKey),
            _ => return Err(SignError::BadKey("unknown key derivation".into())),
        }
        let keynum = &b[54..];
        let mut key_id = [0u8; 8];
        key_id.copy_from_slice(&keynum[..8]);
        let sk = &keynum[8..72];
        let chk = &keynum[72..104];
        if Self::checksum(&key_id, sk)[..] != chk[..] {
            return Err(SignError::BadKey("checksum mismatch".into()));
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&sk[..32]);
        let key = Self::from_seed(seed, key_id);
        if key.signing.verifying_key().as_bytes()[..] != sk[32..] {
            return Err(SignError::BadKey("public half does not match".into()));
        }
        Ok(key)
    }

    fn checksum(key_id: &[u8; 8], sk: &[u8]) -> [u8; 32] {
        let mut h = Blake2b256::new();
        h.update(b"Ed");
        h.update(key_id);
        h.update(sk);
        h.finalize().into()
    }

    fn sk_bytes(&self) -> [u8; 64] {
        let mut sk = [0u8; 64];
        sk[..32].copy_from_slice(self.signing.as_bytes());
        sk[32..].copy_from_slice(self.signing.verifying_key().as_bytes());
        sk
    }

    /// The unencrypted secret key file (for test fixtures).
    pub fn to_file(&self) -> String {
        let sk = self.sk_bytes();
        let mut b = Vec::with_capacity(SK_LEN);
        b.extend_from_slice(b"Ed");
        b.extend_from_slice(&[0, 0]);
        b.extend_from_slice(b"B2");
        b.extend_from_slice(&[0u8; 48]);
        b.extend_from_slice(&self.key_id);
        b.extend_from_slice(&sk);
        b.extend_from_slice(&Self::checksum(&self.key_id, &sk));
        format!(
            "untrusted comment: minisign secret key {} (unencrypted)\n{}\n",
            self.key_id_hex(),
            b64_encode(&b)
        )
    }

    /// The public key, base64 (`RW…`), as `--key` and publisher lists
    /// take it.
    pub fn public_key(&self) -> String {
        let mut b = b"Ed".to_vec();
        b.extend_from_slice(&self.key_id);
        b.extend_from_slice(self.signing.verifying_key().as_bytes());
        b64_encode(&b)
    }

    /// The public key file.
    pub fn public_key_file(&self) -> String {
        format!(
            "untrusted comment: minisign public key {}\n{}\n",
            self.key_id_hex(),
            self.public_key()
        )
    }

    /// A pre-hashed minisign signature of `data` with `trusted_comment`.
    pub fn sign(
        &self,
        data: &[u8],
        trusted_comment: &str,
        untrusted_comment: &str,
    ) -> Result<String, SignError> {
        if [trusted_comment, untrusted_comment]
            .iter()
            .any(|c| c.contains(['\n', '\r']))
        {
            return Err(SignError::BadComment);
        }
        let hash = Blake2b512::digest(data);
        let sig = self.signing.sign(&hash).to_bytes();
        let mut line = b"ED".to_vec();
        line.extend_from_slice(&self.key_id);
        line.extend_from_slice(&sig);
        let mut global = sig.to_vec();
        global.extend_from_slice(trusted_comment.as_bytes());
        let gsig = self.signing.sign(&global).to_bytes();
        Ok(format!(
            "untrusted comment: {untrusted_comment}\n{}\ntrusted comment: {trusted_comment}\n{}\n",
            b64_encode(&line),
            b64_encode(&gsig)
        ))
    }
}

/// Signs a package: reads its manifest (the archive must pass
/// [`crate::archive::scan`]) and puts the statement for its id and
/// version in the trusted comment.
pub fn sign_package(archive: &[u8], key: &SecretKey) -> Result<String, crate::store::InstallError> {
    use crate::store::InstallError;
    let scan = crate::archive::scan(archive, &crate::archive::Limits::default())
        .map_err(|e| InstallError::Archive(e.to_string()))?;
    let m = hermitty_plugin_api::Manifest::parse(&scan.manifest).map_err(InstallError::Manifest)?;
    let statement = crate::signature::Statement {
        id: m.id,
        version: m.version,
    };
    key.sign(
        archive,
        &statement.to_comment(),
        &format!("signature from minisign secret key {}", key.key_id_hex()),
    )
    .map_err(|e| InstallError::Archive(e.to_string()))
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Strict standard base64 with padding; `None` on anything else.
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.as_bytes();
    if !s.len().is_multiple_of(4) {
        return None;
    }
    let val = |c: u8| B64.iter().position(|&x| x == c).map(|p| p as u32);
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    for (ci, chunk) in s.chunks(4).enumerate() {
        let last = ci + 1 == s.len() / 4;
        let pad = chunk.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut n = 0u32;
        for &c in &chunk[..4 - pad] {
            n = (n << 6) | val(c)?;
        }
        n <<= 6 * pad as u32;
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&bytes[..3 - pad]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trip() {
        for n in 0..10 {
            let data: Vec<u8> = (0..n).map(|i| (i * 37) as u8).collect();
            assert_eq!(b64_decode(&b64_encode(&data)).unwrap(), data);
        }
        assert!(b64_decode("abc").is_none());
        assert!(b64_decode("a=bc").is_none());
        assert!(b64_decode("ab!c").is_none());
    }

    #[test]
    fn key_file_round_trip_and_verify() {
        let k = SecretKey::from_seed([7; 32], [1, 2, 3, 4, 5, 6, 7, 8]);
        let back = SecretKey::parse(&k.to_file()).unwrap();
        assert_eq!(back.public_key(), k.public_key());
        let sig = k.sign(b"data", "trusted", "untrusted").unwrap();
        let (i, c) = crate::signature::verify_detached(b"data", &sig, &[&k.public_key()]).unwrap();
        assert_eq!((i, c.as_str()), (0, "trusted"));
        assert!(k.sign(b"d", "a\nb", "u").is_err());
        // A flipped checksum byte.
        let mut f = k.to_file();
        let line = f.lines().nth(1).unwrap().to_owned();
        let mut raw = b64_decode(&line).unwrap();
        raw[SK_LEN - 1] ^= 1;
        f = f.replace(&line, &b64_encode(&raw));
        assert!(matches!(SecretKey::parse(&f), Err(SignError::BadKey(_))));
        // Encrypted.
        raw[SK_LEN - 1] ^= 1;
        raw[2..4].copy_from_slice(b"Sc");
        assert_eq!(
            SecretKey::parse(&format!("untrusted comment: x\n{}\n", b64_encode(&raw))).unwrap_err(),
            SignError::EncryptedKey
        );
    }
}
