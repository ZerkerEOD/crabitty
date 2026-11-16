//! `known_hosts` entries (sshd(8) "SSH_KNOWN_HOSTS FILE FORMAT"): an
//! optional marker (`@cert-authority`, `@revoked`), host names (plain,
//! comma-separated, `[host]:port`, or hashed `|1|salt|hash`), the key
//! type, the base64 key, a comment. Public data only.
//!
//! The fingerprint is OpenSSH's default form: `SHA256:` and the unpadded
//! base64 of the SHA-256 of the decoded key blob (ssh-keygen(1) `-l`,
//! `-E sha256`). With the classifier's capture this gives both
//! fingerprints of a changed host key: the one the server sent and the one
//! recorded at the `Offending` line.

use sha2::{Digest, Sha256};

/// One parsed entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// `@cert-authority` or `@revoked`, if present.
    pub marker: Option<String>,
    /// The host-names field as written.
    pub hosts: String,
    /// Key type (`ssh-ed25519`).
    pub key_type: String,
    /// The decoded key blob.
    pub blob: Vec<u8>,
}

impl Entry {
    /// `SHA256:<base64>` of the key.
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.blob)
    }

    /// Whether the host-names field is hashed.
    pub fn hashed(&self) -> bool {
        self.hosts.starts_with("|1|")
    }
}

/// `SHA256:` fingerprint of a key blob.
pub fn fingerprint(blob: &[u8]) -> String {
    let d = Sha256::digest(blob);
    format!("SHA256:{}", base64_encode(&d))
}

/// Parses one line; `None` for comments, blank or malformed lines.
pub fn parse_line(line: &str) -> Option<Entry> {
    let line = line.trim_end_matches(['\r', '\n']);
    let t = line.trim_start();
    if t.is_empty() || t.starts_with('#') || t.len() > 64 << 10 {
        return None;
    }
    let mut it = t.split_whitespace();
    let mut first = it.next()?;
    let marker = if first.starts_with('@') {
        let m = first.to_owned();
        first = it.next()?;
        Some(m)
    } else {
        None
    };
    let key_type = it.next()?;
    let b64 = it.next()?;
    if key_type.len() > 64 || !key_type.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    let blob = base64_decode(b64)?;
    Some(Entry {
        marker,
        hosts: first.to_owned(),
        key_type: key_type.to_owned(),
        blob,
    })
}

/// The entry at line `n` (from 1) of a file.
pub fn entry_at(bytes: &[u8], n: usize) -> Option<Entry> {
    let text = std::str::from_utf8(bytes).ok()?;
    text.split('\n').nth(n.checked_sub(1)?).and_then(parse_line)
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 without padding.
pub fn base64_encode(b: &[u8]) -> String {
    let mut o = String::with_capacity(b.len().div_ceil(3) * 4);
    for chunk in b.chunks(3) {
        let n = chunk.len();
        let v = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..=n {
            o.push(ALPHABET[((v >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    o
}

/// Standard base64 (padding optional); `None` on any other character.
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    if s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = ALPHABET.iter().position(|&a| a == c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trip() {
        for n in 0..40u8 {
            let v: Vec<u8> = (0..n).map(|i| i.wrapping_mul(37)).collect();
            assert_eq!(base64_decode(&base64_encode(&v)).unwrap(), v);
        }
        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(b"Ma"), "TWE");
        assert!(base64_decode("A").is_none());
        assert!(base64_decode("A*BC").is_none());
    }

    #[test]
    fn parses_entries() {
        // A key-shaped base64 blob; the end-to-end test compares real keys'
        // fingerprints with ssh-keygen -l.
        let pk = "AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C7okWi0dh2l9GKJl";
        let line = format!("[127.0.0.1]:2222 ssh-ed25519 {pk} comment\n");
        let e = parse_line(&line).unwrap();
        assert_eq!(e.key_type, "ssh-ed25519");
        assert_eq!(e.hosts, "[127.0.0.1]:2222");
        assert!(e.fingerprint().starts_with("SHA256:") && e.fingerprint().len() == 50);
        let file = format!("# c\n\n@revoked * ssh-ed25519 {pk}\n{line}");
        assert_eq!(
            entry_at(file.as_bytes(), 3).unwrap().marker.as_deref(),
            Some("@revoked")
        );
        assert_eq!(entry_at(file.as_bytes(), 4).unwrap(), e);
        assert!(entry_at(file.as_bytes(), 1).is_none());
        assert!(entry_at(file.as_bytes(), 0).is_none());
        assert!(parse_line("h ssh-ed25519 not*base64").is_none());
    }
}
