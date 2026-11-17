//! The pairing proof and the signed statements of 7.3, 7.4 and 7.7: each
//! is the spec's concatenation, nothing else (vectors in
//! `tests/fixtures/proofs.json`), with the checks the daemon and the
//! device run on them.

use hermitty_crypto::{KeyId, PublicKey, SIGNATURE_LEN, context, hmac_sha256, hmac_verify};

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
    hmac_sha256(secret, &pair_message(inv_id, device, exporter))
}

fn pair_message(inv_id: &[u8; 16], device: &PublicKey, exporter: &[u8; 32]) -> Vec<u8> {
    let mut m = prefixed(context::mac::PAIR);
    m.extend_from_slice(inv_id);
    m.extend_from_slice(&device.sec1());
    m.extend_from_slice(exporter);
    m
}

/// Whether `proof` is [`pair_proof`] of these inputs, compared in
/// constant time (7.3 step 4).
#[must_use]
pub fn pair_proof_verify(
    secret: &[u8],
    inv_id: &[u8; 16],
    device: &PublicKey,
    exporter: &[u8; 32],
    proof: &[u8; 32],
) -> bool {
    hmac_verify(secret, &pair_message(inv_id, device, exporter), proof)
}

/// A fixed-form signature from a wire field: exactly 64 bytes.
fn sig64(sig: &[u8]) -> Option<&[u8; SIGNATURE_LEN]> {
    sig.try_into().ok()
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

/// Whether `sig` (a wire field) is `device`'s signature of
/// [`enroll_ssh_message`] (7.4).
#[must_use]
pub fn enroll_ssh_verify(nonce: &[u8; 32], daemon: &KeyId, device: &PublicKey, sig: &[u8]) -> bool {
    sig64(sig).is_some_and(|s| {
        hermitty_crypto::verify(device, &enroll_ssh_message(nonce, daemon, device), s)
    })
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

/// Whether `sig_new` (a wire field) is the new key's signature of
/// [`rotate_device_message`] (7.7; the daemon checks it on a connection
/// authenticated by `old`).
#[must_use]
pub fn rotate_device_verify(
    daemon: &KeyId,
    old: &KeyId,
    new: &PublicKey,
    exporter: &[u8; 32],
    sig_new: &[u8],
) -> bool {
    sig64(sig_new).is_some_and(|s| {
        hermitty_crypto::verify(new, &rotate_device_message(daemon, old, new, exporter), s)
    })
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

/// Whether a `DaemonRotation` is signed by both keys over
/// [`rotate_daemon_message`] (7.7): `old` is the pinned key, `next` the
/// announced one. A device stores `next` as a second pin only when this
/// holds.
#[must_use]
pub fn daemon_rotation_verify(
    old: &PublicKey,
    next: &PublicKey,
    sig_old: &[u8],
    sig_next: &[u8],
) -> bool {
    if old == next {
        return false;
    }
    let m = rotate_daemon_message(&old.key_id(), &next.key_id());
    let (Some(so), Some(sn)) = (sig64(sig_old), sig64(sig_next)) else {
        return false;
    };
    // Both checks run whatever the first answers.
    let a = hermitty_crypto::verify(old, &m, so);
    let b = hermitty_crypto::verify(next, &m, sn);
    a & b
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
        assert_ne!(p, pair_proof(&[9; 32], &[2; 16], &dev, &[2; 32]));
        assert!(pair_proof_verify(&[9; 32], &[1; 16], &dev, &[2; 32], &p));
        let mut bad = p;
        bad[0] ^= 1;
        assert!(!pair_proof_verify(&[9; 32], &[1; 16], &dev, &[2; 32], &bad));
        assert!(!pair_proof_verify(&[9; 32], &[1; 16], &dev, &[3; 32], &p));
    }

    #[test]
    fn signatures_check_every_field() {
        let daemon = Identity::generate().unwrap();
        let dev = Identity::generate().unwrap();
        let did = daemon.key_id();
        let m = enroll_ssh_message(&[1; 32], &did, &dev.public());
        let sig = dev.sign(&m);
        assert!(enroll_ssh_verify(&[1; 32], &did, &dev.public(), &sig));
        assert!(!enroll_ssh_verify(&[2; 32], &did, &dev.public(), &sig));
        assert!(!enroll_ssh_verify(
            &[1; 32],
            &KeyId([0; 16]),
            &dev.public(),
            &sig
        ));
        assert!(!enroll_ssh_verify(
            &[1; 32],
            &did,
            &dev.public(),
            &sig[..63]
        ));
        assert!(!enroll_ssh_verify(&[1; 32], &did, &daemon.public(), &sig));

        let new = Identity::generate().unwrap();
        let m = rotate_device_message(&did, &dev.key_id(), &new.public(), &[5; 32]);
        let sig = new.sign(&m);
        assert!(rotate_device_verify(
            &did,
            &dev.key_id(),
            &new.public(),
            &[5; 32],
            &sig
        ));
        assert!(!rotate_device_verify(
            &did,
            &dev.key_id(),
            &new.public(),
            &[6; 32],
            &sig
        ));
        assert!(!rotate_device_verify(
            &did,
            &new.key_id(),
            &new.public(),
            &[5; 32],
            &sig
        ));
        // Signed by the old key instead of the new one.
        let old_sig = dev.sign(&m);
        assert!(!rotate_device_verify(
            &did,
            &dev.key_id(),
            &new.public(),
            &[5; 32],
            &old_sig
        ));

        let next = Identity::generate().unwrap();
        let m = rotate_daemon_message(&did, &next.key_id());
        let (so, sn) = (daemon.sign(&m), next.sign(&m));
        assert!(daemon_rotation_verify(
            &daemon.public(),
            &next.public(),
            &so,
            &sn
        ));
        assert!(!daemon_rotation_verify(
            &daemon.public(),
            &next.public(),
            &sn,
            &so
        ));
        assert!(!daemon_rotation_verify(
            &daemon.public(),
            &next.public(),
            &so,
            &so
        ));
        assert!(!daemon_rotation_verify(
            &next.public(),
            &daemon.public(),
            &so,
            &sn
        ));
        assert!(!daemon_rotation_verify(
            &daemon.public(),
            &next.public(),
            &so,
            &[]
        ));
        let m_self = rotate_daemon_message(&did, &did);
        let s = daemon.sign(&m_self);
        assert!(!daemon_rotation_verify(
            &daemon.public(),
            &daemon.public(),
            &s,
            &s
        ));
    }
}
