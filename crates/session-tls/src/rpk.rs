//! Raw public keys (RFC 7250) for both ends: the P-256 SubjectPublicKeyInfo
//! encoding, and the private key behind the `KeySigner` seam as a rustls
//! signing key (spec 4.1, 5.1). Built from WP-0's RPK spike.

use std::sync::Arc;

use crabitty_crypto::{KeySigner, PublicKey};
use rustls::pki_types::{CertificateDer, SubjectPublicKeyInfoDer};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{SignatureAlgorithm, SignatureScheme};

use crate::TlsProfile;

/// DER of a P-256 SubjectPublicKeyInfo up to the point (RFC 5480):
/// SEQUENCE { SEQUENCE { id-ecPublicKey, prime256v1 }, BIT STRING (0 unused
/// bits) }, followed by the 65-byte SEC1 point.
const SPKI_P256_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

/// The SPKI of a P-256 key (91 bytes).
pub(crate) fn spki(k: &PublicKey) -> Vec<u8> {
    let mut v = SPKI_P256_PREFIX.to_vec();
    v.extend_from_slice(&k.sec1());
    v
}

/// The P-256 key in an SPKI, or `None` for anything else (another curve
/// or algorithm, trailing bytes, a point not on the curve).
pub(crate) fn key_of_spki(der: &[u8]) -> Option<PublicKey> {
    let point = der.strip_prefix(&SPKI_P256_PREFIX[..])?;
    PublicKey::from_sec1(point).ok()
}

fn der_integer(out: &mut Vec<u8>, x: &[u8]) {
    let first = x.iter().position(|&b| b != 0).unwrap_or(x.len() - 1);
    let x = &x[first..];
    let pad = x[0] & 0x80 != 0;
    out.push(0x02);
    // At most 33 bytes: always fits.
    out.push((x.len() + usize::from(pad)) as u8);
    if pad {
        out.push(0);
    }
    out.extend_from_slice(x);
}

/// A fixed `r ‖ s` ECDSA signature as the DER `Ecdsa-Sig-Value` TLS uses
/// (minimal integers; at most 72 bytes, so the short length form).
pub(crate) fn fixed_to_der(sig: &[u8; 64]) -> Vec<u8> {
    let mut body = Vec::with_capacity(70);
    der_integer(&mut body, &sig[..32]);
    der_integer(&mut body, &sig[32..]);
    let mut out = Vec::with_capacity(body.len() + 2);
    out.push(0x30);
    out.push(body.len() as u8);
    out.extend(body);
    out
}

/// The private key as rustls sees it: signs only with
/// `ecdsa_secp256r1_sha256`, through the seam (the key never leaves it).
struct RpkKey {
    signer: Arc<dyn KeySigner>,
    spki: Vec<u8>,
}

// No key material here, but say nothing about the key either.
impl std::fmt::Debug for RpkKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RpkKey")
    }
}

impl SigningKey for RpkKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered
            .contains(&TlsProfile::SIGNATURE_SCHEME)
            .then(|| Box::new(RpkSigner(Arc::clone(&self.signer))) as Box<dyn Signer>)
    }

    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(SubjectPublicKeyInfoDer::from(self.spki.as_slice()))
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ECDSA
    }
}

struct RpkSigner(Arc<dyn KeySigner>);

impl std::fmt::Debug for RpkSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RpkSigner")
    }
}

impl Signer for RpkSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        self.0
            .sign(message)
            .map(|s| fixed_to_der(&s))
            .map_err(|_| rustls::Error::General("signing with the identity key failed".into()))
    }

    fn scheme(&self) -> SignatureScheme {
        TlsProfile::SIGNATURE_SCHEME
    }
}

/// The "certificate" (the SPKI, RFC 7250) and signing key of one end.
pub(crate) fn certified(signer: Arc<dyn KeySigner>) -> Arc<CertifiedKey> {
    let spki = spki(&signer.public());
    let cert = CertificateDer::from(spki.clone());
    Arc::new(CertifiedKey::new(
        vec![cert],
        Arc::new(RpkKey { signer, spki }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_der_re_encoding_of_fixed_signatures_is_minimal() {
        let mut sig = [0u8; 64];
        sig[31] = 1; // r = 1
        sig[32] = 0x80; // s has its top bit set: needs a 0x00 pad
        let der = fixed_to_der(&sig);
        assert_eq!(&der[..5], &[0x30, 3 + 35, 0x02, 0x01, 0x01]);
        assert_eq!(&der[5..8], &[0x02, 0x21, 0x00]);
        assert_eq!(der.len(), 2 + 3 + 35);
        // Both integers at their largest: 2 × (2 + 33) = 70, short form.
        let der = fixed_to_der(&[0xff; 64]);
        assert_eq!(&der[..2], &[0x30, 70]);
        // Zero is one zero byte.
        let der = fixed_to_der(&[0; 64]);
        assert_eq!(der, [0x30, 6, 2, 1, 0, 2, 1, 0]);
    }

    #[test]
    fn spki_round_trips_and_refuses_anything_else() {
        let id = crabitty_crypto::Identity::generate().unwrap();
        let k = id.public();
        let s = spki(&k);
        assert_eq!(s.len(), 91);
        assert_eq!(key_of_spki(&s), Some(k));
        let mut trailing = s.clone();
        trailing.push(0);
        assert_eq!(key_of_spki(&trailing), None);
        assert_eq!(key_of_spki(&s[..90]), None);
        let mut off_curve = s.clone();
        off_curve[90] ^= 1;
        assert_eq!(key_of_spki(&off_curve), None);
        let mut other_curve = s;
        other_curve[24] ^= 1;
        assert_eq!(key_of_spki(&other_curve), None);
    }
}
