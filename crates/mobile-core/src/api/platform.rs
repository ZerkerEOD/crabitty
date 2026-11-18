//! Adapters from the foreign traits to the workspace's traits (mobile spec
//! 6.1, 6.2, 7.6, 11.3; W0 complete).

use std::sync::{Arc, Mutex, PoisonError};

use hermitty_crypto::{CryptoError, KeyId, KeySigner, PublicKey, SIGNATURE_LEN};
use hermitty_keychain::{Keychain, KeychainError};
use hermitty_mobile_net::{CertificateDer, ChainVerifier};
use hermitty_mobile_push::PushKeyStore;

use super::error::{CoreError, PlatformError};
use super::traits::{PlatformKeyStore, PlatformSigner, PlatformTrust};
use super::types::HardwareLevel;

/// The device key's alias in the platform keystore (6.1).
pub const DEVICE_KEY_ALIAS: &str = "device-identity";

// --------------------------------------------------------------- key store

/// `hermitty_keychain::Keychain` over the shell's [`PlatformKeyStore`]
/// (6.2); `hermitty_crypto::KeychainStore` sits on top as on the desktop.
pub struct ForeignKeychain(pub Arc<dyn PlatformKeyStore>);

fn keychain_error(e: PlatformError) -> KeychainError {
    match e {
        PlatformError::Unavailable { detail: message } => KeychainError::Unavailable(message),
        PlatformError::Cancelled => KeychainError::Cancelled,
        PlatformError::Denied { detail: message } => KeychainError::Locked(message),
        PlatformError::Failed { detail: message } => KeychainError::Failed(message),
    }
}

impl Keychain for ForeignKeychain {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, KeychainError> {
        hermitty_keychain::check(service, Some(name))?;
        self.0
            .get(service.to_owned(), name.to_owned())
            .map_err(keychain_error)
    }

    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), KeychainError> {
        hermitty_keychain::check(service, Some(name))?;
        self.0
            .set(service.to_owned(), name.to_owned(), value.to_owned())
            .map_err(keychain_error)
    }

    fn delete(&self, service: &str, name: &str) -> Result<(), KeychainError> {
        hermitty_keychain::check(service, Some(name))?;
        self.0
            .delete(service.to_owned(), name.to_owned())
            .map_err(keychain_error)
    }

    fn purge(&self, service: &str) -> Result<usize, KeychainError> {
        hermitty_keychain::check(service, None)?;
        self.0
            .purge(service.to_owned())
            .map(|n| n as usize)
            .map_err(keychain_error)
    }
}

/// The push crate's read-only key store over [`PlatformKeyStore`] (11.3:
/// the core's `open_push` adapts its store).
pub struct PushStoreAdapter(pub Arc<dyn PlatformKeyStore>);

impl PushKeyStore for PushStoreAdapter {
    fn get(&self, service: String, name: String) -> Option<String> {
        self.0.get(service, name).ok().flatten()
    }
}

// ------------------------------------------------------------------ signer

/// The device key (6.1), created on first use: `KeySigner::public` is
/// infallible, so the key is ensured once ([`DeviceSigner::signer`]) and a
/// [`ForeignSigner`] with its public key is handed out from then on.
pub struct DeviceSigner {
    platform: Arc<dyn PlatformSigner>,
    ready: Mutex<Option<Arc<ForeignSigner>>>,
}

impl DeviceSigner {
    /// Over the shell's signer; creates nothing yet.
    #[must_use]
    pub fn new(platform: Arc<dyn PlatformSigner>) -> Self {
        Self {
            platform,
            ready: Mutex::new(None),
        }
    }

    /// The signer, creating the device key if absent.
    pub fn signer(&self) -> Result<Arc<dyn KeySigner>, CoreError> {
        let mut ready = self.ready.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(s) = ready.as_ref() {
            return Ok(Arc::clone(s) as Arc<dyn KeySigner>);
        }
        let point = self.platform.ensure_key(DEVICE_KEY_ALIAS.to_owned())?;
        let public = PublicKey::from_sec1(&point)
            .map_err(|_| CoreError::platform("the keystore returned an invalid public key"))?;
        let s = Arc::new(ForeignSigner {
            platform: Arc::clone(&self.platform),
            alias: DEVICE_KEY_ALIAS,
            public,
        });
        *ready = Some(Arc::clone(&s));
        Ok(s)
    }

    /// The shell's signer (hardware level, deletion).
    #[must_use]
    pub fn platform(&self) -> &Arc<dyn PlatformSigner> {
        &self.platform
    }

    /// Deletes the device key ("Forget all hosts and keys", 6.4).
    pub fn delete(&self) -> Result<(), CoreError> {
        let mut ready = self.ready.lock().unwrap_or_else(PoisonError::into_inner);
        *ready = None;
        self.platform.delete_key(DEVICE_KEY_ALIAS.to_owned())?;
        Ok(())
    }
}

/// `KeySigner` over [`PlatformSigner`]: the platform signs, the core
/// converts its DER signature to the fixed `r ‖ s` form.
pub struct ForeignSigner {
    platform: Arc<dyn PlatformSigner>,
    alias: &'static str,
    public: PublicKey,
}

impl KeySigner for ForeignSigner {
    fn public(&self) -> PublicKey {
        self.public.clone()
    }

    fn key_id(&self) -> KeyId {
        self.public.key_id()
    }

    fn sign(&self, m: &[u8]) -> Result<[u8; SIGNATURE_LEN], CryptoError> {
        let der = self
            .platform
            .sign(self.alias.to_owned(), m.to_vec())
            .map_err(|e| CryptoError::Provider(e.to_string()))?;
        der_to_fixed(&der).ok_or(CryptoError::Invalid("platform signature"))
    }
}

/// An ECDSA P-256 signature from DER (`SEQUENCE { INTEGER r, INTEGER s }`)
/// to 64 bytes `r ‖ s`; `None` for anything else.
#[must_use]
pub fn der_to_fixed(der: &[u8]) -> Option<[u8; SIGNATURE_LEN]> {
    fn len(b: &[u8]) -> Option<(usize, &[u8])> {
        match *b.first()? {
            n @ 0..=0x7F => Some((usize::from(n), &b[1..])),
            0x81 => {
                let n = *b.get(1)?;
                (n >= 0x80).then_some((usize::from(n), &b[2..]))
            }
            _ => None,
        }
    }
    fn integer(b: &[u8]) -> Option<([u8; 32], &[u8])> {
        if *b.first()? != 0x02 {
            return None;
        }
        let (n, rest) = len(&b[1..])?;
        if n == 0 || rest.len() < n {
            return None;
        }
        let (v, rest) = rest.split_at(n);
        // Minimal encoding: a leading zero only before a high bit.
        if v.len() > 1 && v[0] == 0 && v[1] & 0x80 == 0 {
            return None;
        }
        if v[0] & 0x80 != 0 {
            return None;
        }
        let v = if v[0] == 0 { &v[1..] } else { v };
        if v.len() > 32 {
            return None;
        }
        let mut out = [0u8; 32];
        out[32 - v.len()..].copy_from_slice(v);
        Some((out, rest))
    }
    if *der.first()? != 0x30 {
        return None;
    }
    let (n, body) = len(&der[1..])?;
    if body.len() != n {
        return None;
    }
    let (r, rest) = integer(body)?;
    let (s, rest) = integer(rest)?;
    if !rest.is_empty() {
        return None;
    }
    let mut sig = [0u8; SIGNATURE_LEN];
    sig[..32].copy_from_slice(&r);
    sig[32..].copy_from_slice(&s);
    Some(sig)
}

/// The fixed `r ‖ s` form to DER (the inverse of [`der_to_fixed`]; the
/// testing signer uses it to answer as a platform would).
#[must_use]
pub fn fixed_to_der(sig: &[u8; SIGNATURE_LEN]) -> Vec<u8> {
    fn integer(v: &[u8]) -> Vec<u8> {
        let mut v = v;
        while v.len() > 1 && v[0] == 0 {
            v = &v[1..];
        }
        let mut out = vec![0x02];
        if v[0] & 0x80 != 0 {
            out.push(u8::try_from(v.len() + 1).unwrap_or(0));
            out.push(0);
        } else {
            out.push(u8::try_from(v.len()).unwrap_or(0));
        }
        out.extend_from_slice(v);
        out
    }
    let mut body = integer(&sig[..32]);
    body.extend(integer(&sig[32..]));
    let mut der = vec![0x30, u8::try_from(body.len()).unwrap_or(0)];
    der.extend(body);
    der
}

/// The device key's hardware level, `Software` before the key exists.
#[must_use]
pub fn hardware_level(s: &DeviceSigner) -> HardwareLevel {
    s.platform.hardware_level(DEVICE_KEY_ALIAS.to_owned())
}

// ------------------------------------------------------------------- trust

/// `hermitty_mobile_net::ChainVerifier` over [`PlatformTrust`] (7.6).
pub struct ForeignTrust(pub Arc<dyn PlatformTrust>);

impl ChainVerifier for ForeignTrust {
    fn verify(&self, host: &str, chain: &[CertificateDer<'_>]) -> Result<(), String> {
        self.0
            .verify_chain(host.to_owned(), chain.iter().map(|c| c.to_vec()).collect())
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn der_round_trips_and_refuses_junk() {
        for sig in [[0u8; 64], [0xFF; 64], {
            let mut s = [0u8; 64];
            s[5] = 0x80;
            s[40] = 1;
            s
        }] {
            let der = fixed_to_der(&sig);
            assert_eq!(der_to_fixed(&der), Some(sig));
        }
        assert_eq!(der_to_fixed(&[]), None);
        assert_eq!(der_to_fixed(&[0x30, 0x00]), None);
        let mut der = fixed_to_der(&[1; 64]);
        der.push(0);
        assert_eq!(der_to_fixed(&der), None);
        // A non-minimal leading zero.
        assert_eq!(
            der_to_fixed(&[0x30, 0x08, 0x02, 0x02, 0x00, 0x01, 0x02, 0x02, 0x00, 0x01]),
            None
        );
    }

    #[test]
    fn the_foreign_signer_verifies_with_the_crypto_crate() {
        let platform = Arc::new(crate::testing::SoftwareSigner::default());
        let d = DeviceSigner::new(platform);
        let s = d.signer().unwrap();
        let sig = s.sign(b"message").unwrap();
        assert!(hermitty_crypto::verify(&s.public(), b"message", &sig));
        // Cached: the same key.
        assert_eq!(d.signer().unwrap().key_id(), s.key_id());
        d.delete().unwrap();
        assert_ne!(d.signer().unwrap().key_id(), s.key_id());
    }

    #[test]
    fn the_foreign_keychain_checks_and_maps() {
        let store = Arc::new(crate::testing::MemoryKeyStore::default());
        let k = ForeignKeychain(store);
        let svc = format!("{}.relay", hermitty_brand::APP_ID);
        k.set(&svc, "ticket-ab", "v").unwrap();
        assert_eq!(k.get(&svc, "ticket-ab").unwrap().as_deref(), Some("v"));
        assert_eq!(k.purge(&svc).unwrap(), 1);
        assert_eq!(k.get(&svc, "ticket-ab").unwrap(), None);
        assert!(k.get("", "x").is_err());
    }
}
