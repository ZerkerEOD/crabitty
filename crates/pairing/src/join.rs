//! The join wrap (spec 11.3), with vectors in
//! `tests/fixtures/join_wraps.json`.
//!
//! `wrap = 0x01 ‖ nonce ‖ ChaCha20-Poly1305(HKDF-SHA256(j, info =
//! PROTOCOL_CONTEXT ‖ " sync join v1", 32), nonce, ns ‖ epoch (u32 BE) ‖
//! K_sync, aad = PROTOCOL_CONTEXT ‖ " sync join v1" ‖ 0x00 ‖ aad_id)`, where
//! `aad_id` is the invitation id (pairing) or the mailbox id (re-join).

use hermitty_crypto::zeroize::Zeroizing;
use hermitty_crypto::{SEAL_OVERHEAD, context, hkdf_sha256, open, seal};

/// The plaintext: `ns (16) ‖ epoch (4) ‖ K_sync (32)`.
const PLAIN_LEN: usize = 16 + 4 + 32;
/// A wrap's length: `0x01 ‖ nonce (12) ‖ ciphertext (52) ‖ tag (16)`, 81
/// bytes (within `JoinDeposit`'s 256 and the mailbox's 512).
pub const JOIN_WRAP_LEN: usize = SEAL_OVERHEAD + PLAIN_LEN;

fn key(j: &[u8; 32]) -> Zeroizing<[u8; 32]> {
    Zeroizing::new(hkdf_sha256(j, &[], &context::ctx(context::kdf::SYNC_JOIN)))
}

fn aad(aad_id: &[u8; 16]) -> Vec<u8> {
    let mut a = context::ctx(context::aad::SYNC_JOIN);
    a.push(0);
    a.extend_from_slice(aad_id);
    a
}

/// Wraps `ns`, `epoch` and `k_sync` under the join secret `j` (a random
/// nonce). Empty if the random source fails (which never unwraps).
#[must_use]
pub fn join_wrap(
    j: &[u8; 32],
    aad_id: &[u8; 16],
    ns: &[u8; 16],
    epoch: u32,
    k_sync: &[u8; 32],
) -> Vec<u8> {
    let mut p = Zeroizing::new(Vec::with_capacity(PLAIN_LEN));
    p.extend_from_slice(ns);
    p.extend_from_slice(&epoch.to_be_bytes());
    p.extend_from_slice(k_sync);
    seal(&key(j), &aad(aad_id), &p)
}

/// [`join_wrap`] with a fixed nonce, for the fixtures only.
#[cfg(test)]
pub(crate) fn join_wrap_with_nonce(
    j: &[u8; 32],
    aad_id: &[u8; 16],
    ns: &[u8; 16],
    epoch: u32,
    k_sync: &[u8; 32],
    nonce: &[u8; 12],
) -> Vec<u8> {
    let mut p = Zeroizing::new(Vec::with_capacity(PLAIN_LEN));
    p.extend_from_slice(ns);
    p.extend_from_slice(&epoch.to_be_bytes());
    p.extend_from_slice(k_sync);
    hermitty_crypto::seal_with_nonce(&key(j), nonce, &aad(aad_id), &p)
}

/// Unwraps a join wrap: `(ns, epoch, K_sync)`, or `None` for a wrong
/// secret, id, length or a damaged wrap. Anything but [`JOIN_WRAP_LEN`]
/// bytes is refused before any copy.
#[must_use]
pub fn join_unwrap(
    j: &[u8; 32],
    aad_id: &[u8; 16],
    wrap: &[u8],
) -> Option<([u8; 16], u32, Zeroizing<[u8; 32]>)> {
    if wrap.len() != JOIN_WRAP_LEN {
        return None;
    }
    let p = Zeroizing::new(open(&key(j), &aad(aad_id), wrap)?);
    if p.len() != PLAIN_LEN {
        return None;
    }
    let mut ns = [0; 16];
    ns.copy_from_slice(&p[..16]);
    let epoch = u32::from_be_bytes([p[16], p[17], p[18], p[19]]);
    let mut k = Zeroizing::new([0u8; 32]);
    k.copy_from_slice(&p[20..]);
    Some((ns, epoch, k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_round_trip_and_binding() {
        let w = join_wrap(&[1; 32], &[2; 16], &[3; 16], 7, &[4; 32]);
        assert_eq!(w.len(), 1 + 12 + PLAIN_LEN + 16);
        assert_eq!(w.len(), JOIN_WRAP_LEN);
        assert!(w.len() <= 256);
        let (ns, epoch, k) = join_unwrap(&[1; 32], &[2; 16], &w).unwrap();
        assert_eq!((ns, epoch, *k), ([3; 16], 7, [4; 32]));
        assert!(join_unwrap(&[9; 32], &[2; 16], &w).is_none());
        assert!(join_unwrap(&[1; 32], &[9; 16], &w).is_none());
        let mut bad = w.clone();
        bad[20] ^= 1;
        assert!(join_unwrap(&[1; 32], &[2; 16], &bad).is_none());
        assert!(join_unwrap(&[1; 32], &[2; 16], &w[..w.len() - 1]).is_none());
        let mut long = w.clone();
        long.push(0);
        assert!(join_unwrap(&[1; 32], &[2; 16], &long).is_none());
        // Two wraps of the same values differ (random nonces).
        assert_ne!(w, join_wrap(&[1; 32], &[2; 16], &[3; 16], 7, &[4; 32]));
    }
}
