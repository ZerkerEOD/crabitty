//! The pairing proof and the signed statements of 7.3, 7.4 and 7.7.
//! Complete (WP-0): each is the spec's concatenation, nothing else; the
//! fixtures are WP-PAIRF's.

use hermitty_crypto::{KeyId, PublicKey, context, hmac_sha256};

fn prefixed(suffix: &str) -> Vec<u8> {
    let mut m = context::ctx(suffix);
    m.push(0);
    m
}

/// `HMAC-SHA256(secret, PROTOCOL_CONTEXT ‖ " pair v1" ‖ 0x00 ‖ inv_id ‖
/// device SEC1 point ‖ exporter("pair v1", 32))` (7.3). The short-code
/// form passes its 16-byte secret (7.6).
#[must_use]
pub fn pair_proof(
    secret: &[u8],
    inv_id: &[u8; 16],
    device: &PublicKey,
    exporter: &[u8; 32],
) -> [u8; 32] {
    let mut m = prefixed(context::mac::PAIR);
    m.extend_from_slice(inv_id);
    m.extend_from_slice(&device.sec1());
    m.extend_from_slice(exporter);
    hmac_sha256(secret, &m)
}

/// What the device signs in the SSH bootstrap (7.4):
/// `PROTOCOL_CONTEXT ‖ " enroll ssh v1" ‖ 0x00 ‖ nonce ‖ daemon key id ‖
/// device SEC1 point`.
#[must_use]
pub fn enroll_ssh_message(nonce: &[u8; 32], daemon: &KeyId, device: &PublicKey) -> Vec<u8> {
    let mut m = prefixed(context::sig::ENROLL_SSH);
    m.extend_from_slice(nonce);
    m.extend_from_slice(&daemon.0);
    m.extend_from_slice(&device.sec1());
    m
}

/// What the new device key signs (7.7): `PROTOCOL_CONTEXT ‖
/// " rotate-device v1" ‖ 0x00 ‖ daemon key id ‖ old key id ‖ new SEC1
/// point ‖ exporter("rotate v1", 32)`.
#[must_use]
pub fn rotate_device_message(
    daemon: &KeyId,
    old: &KeyId,
    new: &PublicKey,
    exporter: &[u8; 32],
) -> Vec<u8> {
    let mut m = prefixed(context::sig::ROTATE_DEVICE);
    m.extend_from_slice(&daemon.0);
    m.extend_from_slice(&old.0);
    m.extend_from_slice(&new.sec1());
    m.extend_from_slice(exporter);
    m
}

/// What both daemon keys sign (7.7): `PROTOCOL_CONTEXT ‖
/// " rotate-daemon v1" ‖ 0x00 ‖ old key id ‖ next key id`.
#[must_use]
pub fn rotate_daemon_message(old: &KeyId, next: &KeyId) -> Vec<u8> {
    let mut m = prefixed(context::sig::ROTATE_DAEMON);
    m.extend_from_slice(&old.0);
    m.extend_from_slice(&next.0);
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermitty_crypto::Identity;

    #[test]
    fn layouts_follow_the_spec() {
        let dev = Identity::generate().unwrap().public();
        let ctx_len = |s: &str| context::ctx(s).len() + 1;
        let m = enroll_ssh_message(&[1; 32], &KeyId([2; 16]), &dev);
        assert_eq!(m.len(), ctx_len(context::sig::ENROLL_SSH) + 32 + 16 + 65);
        let m = rotate_device_message(&KeyId([1; 16]), &KeyId([2; 16]), &dev, &[3; 32]);
        assert_eq!(
            m.len(),
            ctx_len(context::sig::ROTATE_DEVICE) + 16 + 16 + 65 + 32
        );
        let m = rotate_daemon_message(&KeyId([1; 16]), &KeyId([2; 16]));
        assert_eq!(&m[m.len() - 32..m.len() - 16], &[1; 16]);
        // The proof depends on every input.
        let p = pair_proof(&[9; 32], &[1; 16], &dev, &[2; 32]);
        assert_ne!(p, pair_proof(&[9; 32], &[1; 16], &dev, &[3; 32]));
        assert_ne!(p, pair_proof(&[8; 32], &[1; 16], &dev, &[2; 32]));
        assert_ne!(p, pair_proof(&[9; 16], &[1; 16], &dev, &[2; 32]));
    }
}
