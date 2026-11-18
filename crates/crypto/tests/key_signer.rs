//! The `KeySigner` seam (`docs/specs/supporter-services.md` 4.1, 27.2.1;
//! ADR 0113 3.4) and the strictness of P-256 verification behind it.

use std::sync::Arc;

use hermitty_crypto::{
    CryptoError, Identity, KeyId, KeySigner, PublicKey, SIGNATURE_LEN, context, verify,
};

/// A signer that never exports its key, standing in for a Secure Enclave
/// or TPM key: only the trait reaches it.
struct Sealed {
    inner: Identity,
}

impl KeySigner for Sealed {
    fn public(&self) -> PublicKey {
        self.inner.public()
    }
    fn key_id(&self) -> KeyId {
        self.inner.key_id()
    }
    fn sign(&self, m: &[u8]) -> Result<[u8; SIGNATURE_LEN], CryptoError> {
        self.inner.try_sign(m)
    }
}

/// A hardware key that is gone (unplugged, user refused): every call
/// fails, and callers see the error rather than a signature.
struct Gone(Identity);

impl KeySigner for Gone {
    fn public(&self) -> PublicKey {
        self.0.public()
    }
    fn key_id(&self) -> KeyId {
        self.0.key_id()
    }
    fn sign(&self, _: &[u8]) -> Result<[u8; SIGNATURE_LEN], CryptoError> {
        Err(CryptoError::Provider("hardware key unavailable".into()))
    }
}

fn signers() -> Vec<Arc<dyn KeySigner>> {
    vec![
        Arc::new(Identity::generate().unwrap()),
        Arc::new(Sealed {
            inner: Identity::generate().unwrap(),
        }),
    ]
}

#[test]
fn signatures_through_the_seam_verify_under_its_public_key_only() {
    let all = signers();
    for (i, s) in all.iter().enumerate() {
        let k = s.public();
        assert_eq!(s.key_id(), k.key_id(), "key id is the public key's");
        assert_eq!(s.key_id(), KeyId::of_sec1(&k.sec1()));
        let m = b"through the seam";
        let sig = s.sign(m).unwrap();
        assert!(verify(&k, m, &sig));
        // Randomised: a second signature differs and verifies too.
        let sig2 = s.sign(m).unwrap();
        assert_ne!(sig, sig2);
        assert!(verify(&k, m, &sig2));
        // Wrong key.
        for (j, o) in all.iter().enumerate() {
            if i != j {
                assert!(!verify(&o.public(), m, &sig));
            }
        }
        // Altered message.
        assert!(!verify(&k, b"through the seaM", &sig));
        assert!(!verify(&k, b"through the seam ", &sig));
        assert!(!verify(&k, b"", &sig));
    }
}

#[test]
fn a_signer_is_shared_across_threads() {
    let s: Arc<dyn KeySigner> = Arc::new(Identity::generate().unwrap());
    let handles: Vec<_> = (0..4u8)
        .map(|t| {
            let s = Arc::clone(&s);
            std::thread::spawn(move || {
                let m = [t; 33];
                (m, s.sign(&m).unwrap())
            })
        })
        .collect();
    for h in handles {
        let (m, sig) = h.join().unwrap();
        assert!(verify(&s.public(), &m, &sig));
    }
}

#[test]
fn a_failing_signer_reports_its_error() {
    let g: Arc<dyn KeySigner> = Arc::new(Gone(Identity::generate().unwrap()));
    assert!(matches!(g.sign(b"m"), Err(CryptoError::Provider(_))));
}

/// `Debug` of an identity and of the errors this crate makes shows no
/// private-key bytes (the PKCS#8 DER's private scalar).
#[test]
fn no_key_material_in_debug_or_errors() {
    let id = Identity::generate().unwrap();
    let der = hermitty_crypto::zeroize::Zeroizing::new(id.pkcs8());
    let shown = format!("{id:?}");
    // The P-256 PKCS#8 v1 DER holds the 32-byte private scalar after the
    // `04 20` OCTET STRING header; no 8-byte window of it may appear in
    // hex in the Debug text.
    let at = der
        .windows(2)
        .position(|w| w == [0x04, 0x20])
        .expect("private key octet string");
    let scalar = &der[at + 2..at + 34];
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    for w in scalar.windows(8) {
        assert!(!shown.contains(&hex(w)));
        assert!(!shown.to_ascii_lowercase().contains(&hex(w)));
    }
    let e = Identity::from_pkcs8(&der[..der.len() - 1]).unwrap_err();
    for text in [format!("{e}"), format!("{e:?}")] {
        for w in scalar.windows(8) {
            assert!(!text.contains(&hex(w)), "{text}");
        }
    }
}

/// A signature over one context never verifies as another (spec 3.4,
/// 27.2.2): the context, then 0x00, then the fields.
#[test]
fn signatures_are_bound_to_their_context() {
    let s = Identity::generate().unwrap();
    let fields = [7u8; 42];
    let msg = |suffix: &str| {
        let mut m = context::ctx(suffix);
        m.push(0);
        m.extend_from_slice(&fields);
        m
    };
    let sig = KeySigner::sign(&s, &msg(context::sig::BROKER_TICKET)).unwrap();
    assert!(verify(&s.public(), &msg(context::sig::BROKER_TICKET), &sig));
    for (use_, suffix) in context::ALL {
        if *use_ == "signature" && *suffix != context::sig::BROKER_TICKET {
            assert!(!verify(&s.public(), &msg(suffix), &sig), "{suffix}");
        }
    }
}

/// The P-256 group order `n`, big-endian (SEC 2 2.4.2).
const N: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xbc, 0xe6, 0xfa, 0xad, 0xa7, 0x17, 0x9e, 0x84, 0xf3, 0xb9, 0xca, 0xc2, 0xfc, 0x63, 0x25, 0x51,
];

/// `a − b` over 32 big-endian bytes, `a ≥ b`.
fn sub_be(a: &[u8; 32], b: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    let mut borrow = 0i16;
    for i in (0..32).rev() {
        let mut d = i16::from(a[i]) - i16::from(b[i]) - borrow;
        borrow = 0;
        if d < 0 {
            d += 256;
            borrow = 1;
        }
        out[i] = d as u8;
    }
    assert_eq!(borrow, 0);
    out
}

/// Whether big-endian `a < b`.
fn lt_be(a: &[u8], b: &[u8; 32]) -> bool {
    a < b.as_slice()
}

/// The fixed `r ‖ s` form: both halves in `[1, n − 1]`; zero or `n` in
/// either half is refused. aws-lc does not enforce low `s`: `(r, n − s)`
/// verifies too (ECDSA's inherent malleability), so nothing may use the
/// signature bytes as an identifier (tickets carry a ticket id, signed
/// requests a sequence number; dedupe by those).
#[test]
fn ecdsa_range_and_malleability() {
    let s = Identity::generate().unwrap();
    let k = s.public();
    let m = b"range";
    for _ in 0..8 {
        let sig = KeySigner::sign(&s, m).unwrap();
        let (r, ss) = sig.split_at(32);
        assert!(r.iter().any(|&b| b != 0) && lt_be(r, &N), "r in range");
        assert!(ss.iter().any(|&b| b != 0) && lt_be(ss, &N), "s in range");
        let mut t = sig;
        t[..32].fill(0);
        assert!(!verify(&k, m, &t), "r = 0");
        let mut t = sig;
        t[32..].fill(0);
        assert!(!verify(&k, m, &t), "s = 0");
        let mut t = sig;
        t[..32].copy_from_slice(&N);
        assert!(!verify(&k, m, &t), "r = n");
        let mut t = sig;
        t[32..].copy_from_slice(&N);
        assert!(!verify(&k, m, &t), "s = n");
        let mut t = sig;
        t[32..].copy_from_slice(&sub_be(&N, ss));
        assert!(verify(&k, m, &t), "(r, n - s) verifies: malleable");
    }
}
