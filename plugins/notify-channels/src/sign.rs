//! The generic webhook's signature (remote-sessions spec 14.2):
//!
//! ```text
//! X-<Brand>-Timestamp: <Unix seconds, decimal>
//! X-<Brand>-Signature: sha256=<hex HMAC-SHA256(secret, timestamp "." body)>
//! ```
//!
//! HMAC is RFC 2104 over SHA-256 (FIPS 180-4), with the key as the
//! secret's UTF-8 bytes; the signed message is the timestamp's decimal
//! digits, one `.`, and the exact body bytes. Receivers recompute it,
//! compare in constant time and reject timestamps more than 5 minutes
//! away from their clock. `WEBHOOK.md` next to this crate's manifest is
//! the receiver's description.

use sha2::{Digest, Sha256};

/// SHA-256's block size in bytes.
const BLOCK: usize = 64;

/// HMAC-SHA256 (RFC 2104; test vectors RFC 4231).
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&sha256(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner.as_slice());
    let mut out = [0u8; 32];
    out.copy_from_slice(outer.finalize().as_slice());
    k.fill(0);
    out
}

/// SHA-256.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(Sha256::digest(data).as_slice());
    out
}

/// The timestamp header's name: `X-<Brand>-Timestamp`.
pub fn timestamp_header() -> String {
    format!("X-{}-Timestamp", crabitty_brand::PROTOCOL_HEADER_PREFIX)
}

/// The signature header's name: `X-<Brand>-Signature`.
pub fn signature_header() -> String {
    format!("X-{}-Signature", crabitty_brand::PROTOCOL_HEADER_PREFIX)
}

/// The signature header's value for a body sent at `timestamp_s`:
/// `sha256=` and 64 lower-case hex digits.
pub fn signature(secret: &[u8], timestamp_s: u64, body: &[u8]) -> String {
    let mut msg = Vec::with_capacity(body.len() + 21);
    msg.extend_from_slice(timestamp_s.to_string().as_bytes());
    msg.push(b'.');
    msg.extend_from_slice(body);
    format!("sha256={}", crate::text::hex(&hmac_sha256(secret, &msg)))
}

/// What a receiver does (and the tests do): recompute the signature and
/// compare it in constant time; refuse a timestamp more than `window_s`
/// seconds from `now_s`.
pub fn verify(
    secret: &[u8],
    timestamp: &str,
    signature_value: &str,
    body: &[u8],
    now_s: u64,
    window_s: u64,
) -> bool {
    let Ok(ts) = timestamp.parse::<u64>() else {
        return false;
    };
    if !timestamp.bytes().all(|b| b.is_ascii_digit()) || ts.abs_diff(now_s) > window_s {
        return false;
    }
    let want = signature(secret, ts, body);
    let (a, b) = (want.as_bytes(), signature_value.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
