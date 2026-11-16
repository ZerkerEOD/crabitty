//! Test-only minisign signing (Ed25519 over BLAKE2b-512, pre-hashed
//! format, trusted comment covered by the global signature), as the
//! format is documented at jedisct1.github.io/minisign. Shared by the unit
//! tests and the golden-fixture test (`tests/golden.rs`, by path).

#![allow(dead_code)]

use blake2::{Blake2b512, Digest};
use ed25519_dalek::{Signer, SigningKey};

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub fn b64(data: &[u8]) -> String {
    let mut out = String::new();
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

/// A minisign key pair for tests.
pub struct TestKey {
    sk: SigningKey,
    id: [u8; 8],
}

impl TestKey {
    /// From a 32-byte Ed25519 seed and an 8-byte key id.
    pub fn from_seed(seed: [u8; 32], id: [u8; 8]) -> Self {
        Self {
            sk: SigningKey::from_bytes(&seed),
            id,
        }
    }

    /// A key whose seed and id are `n` repeated.
    pub fn simple(n: u8) -> Self {
        Self::from_seed([n; 32], [n; 8])
    }

    /// The public key, minisign base64 (`RW…`).
    pub fn public(&self) -> String {
        let mut b = b"Ed".to_vec();
        b.extend_from_slice(&self.id);
        b.extend_from_slice(self.sk.verifying_key().as_bytes());
        b64(&b)
    }

    /// A detached minisign signature file over `data`.
    pub fn sign(&self, data: &[u8], trusted_comment: &str) -> String {
        let hash = Blake2b512::digest(data);
        let sig = self.sk.sign(&hash).to_bytes();
        let mut line = b"ED".to_vec();
        line.extend_from_slice(&self.id);
        line.extend_from_slice(&sig);
        let mut global = sig.to_vec();
        global.extend_from_slice(trusted_comment.as_bytes());
        let gsig = self.sk.sign(&global).to_bytes();
        format!(
            "untrusted comment: signature from a throwaway test key\n{}\ntrusted comment: {trusted_comment}\n{}\n",
            b64(&line),
            b64(&gsig)
        )
    }
}
