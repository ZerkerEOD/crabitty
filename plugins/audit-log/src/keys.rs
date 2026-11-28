//! The per-installation signing key, behind a small trait: the service
//! implements it over the plugin API's `secrets` interface (the OS keychain;
//! `service::RpcSecrets`), tests over memory. The key is never written to a
//! file: when the keychain is unavailable the log continues unsigned and
//! says so in a gap record.

use std::collections::BTreeMap;

use crate::chain::{self, Signer};

/// Keychain entry of the signing key: `ed25519:<64 hex digits of the
/// seed>`.
pub const KEY_NAME: &str = "signing-key-v1";
/// Keychain entry of the version 1 log's latest checkpoint:
/// `<seq>:<hash>` (kept for checking the sealed `log/`).
pub const ANCHOR_NAME: &str = "anchor-v1";
/// Keychain entry of the main version 2 chain's latest checkpoint.
pub const ANCHOR_V2_NAME: &str = "anchor-v2";

/// A keychain scoped to this plugin.
pub trait KeyStore {
    /// A secret by name; `Err` when the keychain cannot be used.
    fn get(&mut self, name: &str) -> Result<Option<String>, String>;
    /// Stores a secret.
    fn set(&mut self, name: &str, value: &str) -> Result<(), String>;
}

/// In memory (tests), optionally failing every call.
#[derive(Clone, Debug, Default)]
pub struct MemoryKeyStore {
    /// Stored values.
    pub map: BTreeMap<String, String>,
    /// When set, every call fails with this.
    pub fail: Option<String>,
}

impl KeyStore for MemoryKeyStore {
    fn get(&mut self, name: &str) -> Result<Option<String>, String> {
        if let Some(e) = &self.fail {
            return Err(e.clone());
        }
        Ok(self.map.get(name).cloned())
    }
    fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
        if let Some(e) = &self.fail {
            return Err(e.clone());
        }
        self.map.insert(name.to_owned(), value.to_owned());
        Ok(())
    }
}

/// What loading the key gave.
#[derive(Debug)]
pub enum KeyState {
    /// The stored key.
    Loaded(Signer),
    /// A new key, stored (first start, or the stored value was unreadable:
    /// the reason).
    Created(Signer, Option<String>),
    /// No key: the reason (for the gap record).
    Unavailable(String),
}

impl KeyState {
    /// The signer, if any.
    pub fn signer(&self) -> Option<Signer> {
        match self {
            Self::Loaded(s) | Self::Created(s, _) => Some(s.clone()),
            Self::Unavailable(_) => None,
        }
    }
}

fn parse_key(v: &str) -> Option<Signer> {
    let hex = v.strip_prefix("ed25519:")?;
    chain::unhex::<32>(hex).map(|seed| Signer::from_seed(&seed))
}

/// Loads the key, creating and storing one on first use.
pub fn load_or_create(ks: &mut dyn KeyStore) -> KeyState {
    let unreadable = match ks.get(KEY_NAME) {
        Err(e) => return KeyState::Unavailable(format!("keychain unavailable: {e}")),
        Ok(Some(v)) => match parse_key(&v) {
            Some(s) => return KeyState::Loaded(s),
            None => Some("the stored signing key was unreadable; a new key was created".to_owned()),
        },
        Ok(None) => None,
    };
    let s = match Signer::generate() {
        Ok(s) => s,
        Err(e) => return KeyState::Unavailable(e),
    };
    let value = format!("ed25519:{}", chain::hex(&s.seed()));
    match ks.set(KEY_NAME, &value) {
        Ok(()) => KeyState::Created(s, unreadable),
        // An unsaved key would sign with a key nobody can keep: unsigned.
        Err(e) => KeyState::Unavailable(format!("could not store a new signing key: {e}")),
    }
}

/// Reads the anchor stored under `name`.
pub fn load_anchor(ks: &mut dyn KeyStore, name: &str) -> Option<(u64, chain::Hash)> {
    ks.get(name)
        .ok()
        .flatten()
        .and_then(|v| crate::verify::parse_anchor(&v))
}

/// Stores the anchor under `name`; failures are ignored (the keychain may
/// be gone).
pub fn store_anchor(ks: &mut dyn KeyStore, name: &str, seq: u64, hash: &chain::Hash) {
    let _ = ks.set(name, &format!("{seq}:{}", chain::hex(hash)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_once_then_loads() {
        let mut ks = MemoryKeyStore::default();
        let KeyState::Created(a, None) = load_or_create(&mut ks) else {
            panic!("expected a new key");
        };
        let KeyState::Loaded(b) = load_or_create(&mut ks) else {
            panic!("expected the stored key");
        };
        assert_eq!(a.public(), b.public());
        assert!(ks.map[KEY_NAME].starts_with("ed25519:"));
        ks.map.insert(KEY_NAME.into(), "garbage".into());
        assert!(matches!(
            load_or_create(&mut ks),
            KeyState::Created(_, Some(_))
        ));
        ks.fail = Some("no secret service".into());
        assert!(matches!(load_or_create(&mut ks), KeyState::Unavailable(_)));
        store_anchor(&mut ks, ANCHOR_V2_NAME, 1, &[0; 32]);
        ks.fail = None;
        store_anchor(&mut ks, ANCHOR_V2_NAME, 5, &[1; 32]);
        assert_eq!(load_anchor(&mut ks, ANCHOR_V2_NAME), Some((5, [1; 32])));
        assert_eq!(load_anchor(&mut ks, ANCHOR_NAME), None);
    }
}
