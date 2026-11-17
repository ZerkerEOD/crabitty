//! Push (`docs/specs/supporter-services.md` 10.3): `K_push`, the sealed
//! payload and trial decryption. [`k_push`] and [`PushPayload`] are WP-0's;
//! sealing, opening, registration, sending and grant enrolment (10.1) are
//! WP-RELAYC6's (the stubs answer [`RelayError::Invalid`] with
//! [`NOT_BUILT`], or nothing).

use hermitty_crypto::{context, hkdf_sha256};

use crate::RelayError;

/// The text of every WP-0 stub's error here.
pub const NOT_BUILT: &str = "push is not built yet (WP-0 skeleton; WP-RELAYC6)";

/// The most keys a device tries per payload (10.3).
pub const MAX_TRIAL_KEYS: usize = 128;

/// `K_push = HKDF-SHA256(K_notify(epoch), salt: none, info =
/// PROTOCOL_CONTEXT ‖ " push key v1", 32)` (10.3). Complete.
#[must_use]
pub fn k_push(k_notify: &[u8; 32]) -> [u8; 32] {
    hkdf_sha256(k_notify, &[], &context::ctx(context::kdf::PUSH_KEY))
}

/// A push payload's plaintext (10.3; at most 512 bytes of JSON). Never
/// command or output text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushPayload {
    /// The event's ULID.
    pub id: String,
    /// The event type.
    pub kind: String,
    /// The session's name (at most 64 bytes).
    pub session: String,
    /// The title (at most 80 bytes).
    pub title: String,
    /// When (Unix ms).
    pub at_ms: u64,
}

/// `0x01 ‖ nonce ‖ ChaCha20-Poly1305(K_push, nonce, JSON, aad =
/// PROTOCOL_CONTEXT ‖ " push v1" ‖ 0x00 ‖ push_id)`. Stub.
pub fn seal_push(k: &[u8; 32], push_id: &[u8; 16], p: &PushPayload) -> Result<Vec<u8>, RelayError> {
    let _ = (k, push_id, p);
    Err(RelayError::Invalid(NOT_BUILT))
}

/// Trial-decrypts `sealed` with each of `keys` (at most
/// [`MAX_TRIAL_KEYS`]). Stub: nothing opens.
#[must_use]
pub fn open_push(keys: &[[u8; 32]], push_id: &[u8; 16], sealed: &[u8]) -> Option<PushPayload> {
    let _ = (keys, push_id, sealed);
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn k_push_is_a_function_of_k_notify() {
        assert_eq!(k_push(&[1; 32]), k_push(&[1; 32]));
        assert_ne!(k_push(&[1; 32]), k_push(&[2; 32]));
        assert_ne!(k_push(&[1; 32]), [1; 32]);
    }
}
