//! The `KeySigner` seam (`docs/specs/supporter-services.md` 4.1, 27.2.1;
//! ADR 0113 3.4): a P-256 key that signs but need not export its private
//! half, so a hardware-backed key (Secure Enclave, TPM) plugs in later at
//! the one place that takes it. Complete (WP-0).

use crate::{CryptoError, Identity, KeyId, PublicKey, SIGNATURE_LEN};

/// A P-256 key that signs with ECDSA over SHA-256, fixed `r ‖ s` form.
pub trait KeySigner: Send + Sync {
    /// The public key.
    fn public(&self) -> PublicKey;
    /// Its key id.
    fn key_id(&self) -> KeyId;
    /// ECDSA P-256 with SHA-256 over `m`, fixed `r ‖ s`.
    fn sign(&self, m: &[u8]) -> Result<[u8; SIGNATURE_LEN], CryptoError>;
}

impl KeySigner for Identity {
    fn public(&self) -> PublicKey {
        Identity::public(self)
    }

    fn key_id(&self) -> KeyId {
        Identity::key_id(self)
    }

    fn sign(&self, m: &[u8]) -> Result<[u8; SIGNATURE_LEN], CryptoError> {
        self.try_sign(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_identity_signs_through_the_seam() {
        let id = Identity::generate().unwrap();
        let s: &dyn KeySigner = &id;
        let sig = s.sign(b"m").unwrap();
        assert!(crate::verify(&s.public(), b"m", &sig));
        assert_eq!(s.key_id(), id.key_id());
    }
}
