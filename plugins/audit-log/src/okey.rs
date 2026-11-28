//! The output key (FORMAT.md section 9.3): 32 random bytes in the plugin's
//! keyring entry [`KEY_NAME`], read through the host's `secrets` calls like
//! the signing key ([`crate::keys`]). Each frame is sealed with a key
//! derived for that frame (HKDF-SHA256 over the frame id), so no key seals
//! more than one frame; each spool chunk with a key derived for its spool
//! file. A key that could not be stored is never used: output is then
//! stored unencrypted, and the status says so.

use crabitty_crypto::zeroize::Zeroizing;

use crate::frames::ID_LEN;
use crate::keys::KeyStore;

/// Keyring entry of the output key: `chacha20poly1305:<64 hex digits>`.
pub const KEY_NAME: &str = "output-key-v1";
const PREFIX: &str = "chacha20poly1305:";

/// The output key.
pub struct OutputKey(Zeroizing<[u8; 32]>);

impl std::fmt::Debug for OutputKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OutputKey(..)")
    }
}

impl Clone for OutputKey {
    fn clone(&self) -> Self {
        Self(Zeroizing::new(*self.0))
    }
}

impl OutputKey {
    /// From raw bytes (tests).
    pub fn from_bytes(k: [u8; 32]) -> Self {
        Self(Zeroizing::new(k))
    }

    fn derived(&self, info: &[u8]) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(crabitty_crypto::hkdf_sha256(&*self.0, &[], info))
    }

    fn frame_key(&self, id: &[u8; ID_LEN]) -> Zeroizing<[u8; 32]> {
        let mut info = b"audit-log output frame v1\0".to_vec();
        info.extend_from_slice(id);
        self.derived(&info)
    }

    fn spool_key(&self, spool: &str) -> Zeroizing<[u8; 32]> {
        let mut info = b"audit-log output spool v1\0".to_vec();
        info.extend_from_slice(spool.as_bytes());
        self.derived(&info)
    }

    /// Whether sealing and opening work with this key here (a self-test
    /// at start: the cryptography runs inside the plugin's sandbox).
    pub fn works(&self) -> bool {
        let id = [0x5a; ID_LEN];
        let sealed = self.seal_frame(&id, b"self-test", b"self-test");
        !sealed.is_empty()
            && self.open_frame(&id, b"self-test", &sealed).as_deref() == Some(&b"self-test"[..])
    }

    /// Seals a frame's compressed events (empty when sealing failed).
    pub fn seal_frame(&self, id: &[u8; ID_LEN], aad: &[u8], plain: &[u8]) -> Vec<u8> {
        crabitty_crypto::seal(&self.frame_key(id), aad, plain)
    }

    /// Opens a sealed frame payload.
    pub fn open_frame(&self, id: &[u8; ID_LEN], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        crabitty_crypto::open(&self.frame_key(id), aad, sealed)
    }

    fn spool_aad(spool: &str, chunk: u32) -> Vec<u8> {
        let mut a = b"audit-log output spool v1\0".to_vec();
        a.extend_from_slice(spool.as_bytes());
        a.extend_from_slice(&chunk.to_le_bytes());
        a
    }

    /// Seals chunk number `chunk` of the spool file `spool`.
    pub fn seal_spool(&self, spool: &str, chunk: u32, plain: &[u8]) -> Vec<u8> {
        crabitty_crypto::seal(
            &self.spool_key(spool),
            &Self::spool_aad(spool, chunk),
            plain,
        )
    }

    /// Opens chunk number `chunk` of the spool file `spool`.
    pub fn open_spool(&self, spool: &str, chunk: u32, sealed: &[u8]) -> Option<Vec<u8>> {
        crabitty_crypto::open(
            &self.spool_key(spool),
            &Self::spool_aad(spool, chunk),
            sealed,
        )
    }
}

/// What asking the keyring for the output key gave.
#[derive(Debug)]
pub enum KeyState {
    /// The stored key, or a new one that was stored.
    Ready(OutputKey),
    /// No key can be used: why (for the plugin's log).
    Unavailable(String),
}

impl KeyState {
    /// The key, if one can be used.
    pub fn key(&self) -> Option<&OutputKey> {
        match self {
            Self::Ready(k) => Some(k),
            Self::Unavailable(_) => None,
        }
    }
}

fn parse(v: &str) -> Option<OutputKey> {
    crate::chain::unhex::<32>(v.strip_prefix(PREFIX)?).map(OutputKey::from_bytes)
}

/// The stored output key, never making one (a reader): `None` when the
/// keyring cannot be reached, holds none, or holds one that cannot be read.
pub fn load(ks: &mut dyn KeyStore) -> Option<OutputKey> {
    let v = Zeroizing::new(ks.get(KEY_NAME).ok()??);
    parse(&v)
}

/// Loads the output key, making and storing one when there is none. A
/// stored value that cannot be read is not replaced (frames sealed with it
/// may still be read by a fixed keyring): output is then stored
/// unencrypted.
pub fn load_or_create(ks: &mut dyn KeyStore) -> KeyState {
    match ks.get(KEY_NAME) {
        Err(e) => return KeyState::Unavailable(format!("keychain unavailable: {e}")),
        Ok(Some(v)) => {
            let v = Zeroizing::new(v);
            return match parse(&v) {
                Some(k) => KeyState::Ready(k),
                None => KeyState::Unavailable("the stored output key is unreadable".into()),
            };
        }
        Ok(None) => {}
    }
    let mut k = [0u8; 32];
    if let Err(e) = getrandom::getrandom(&mut k) {
        return KeyState::Unavailable(format!("no random source: {e}"));
    }
    let key = OutputKey::from_bytes(k);
    crabitty_crypto::zeroize::Zeroize::zeroize(&mut k);
    let value = Zeroizing::new(format!("{PREFIX}{}", crate::chain::hex(&key.0[..])));
    match ks.set(KEY_NAME, &value) {
        Ok(()) => KeyState::Ready(key),
        // A key nobody can keep would make the output unreadable later.
        Err(e) => KeyState::Unavailable(format!("could not store a new output key: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::MemoryKeyStore;

    #[test]
    fn made_once_then_loaded_and_never_without_storing() {
        let mut ks = MemoryKeyStore::default();
        let KeyState::Ready(a) = load_or_create(&mut ks) else {
            panic!("a new key");
        };
        let KeyState::Ready(b) = load_or_create(&mut ks) else {
            panic!("the stored key");
        };
        assert_eq!(*a.0, *b.0);
        assert_eq!(load(&mut ks).map(|k| *k.0), Some(*a.0));
        assert!(load(&mut MemoryKeyStore::default()).is_none(), "never made");
        let s = a.seal_frame(&[1; 16], b"aad", b"plain");
        assert_eq!(
            b.open_frame(&[1; 16], b"aad", &s).as_deref(),
            Some(&b"plain"[..])
        );
        assert!(b.open_frame(&[2; 16], b"aad", &s).is_none());
        assert!(b.open_frame(&[1; 16], b"other", &s).is_none());
        let c = a.seal_spool("x.part", 3, b"p");
        assert!(a.open_spool("x.part", 4, &c).is_none());
        assert_eq!(a.open_spool("x.part", 3, &c).as_deref(), Some(&b"p"[..]));
        ks.map.insert(KEY_NAME.into(), "garbage".into());
        assert!(matches!(load_or_create(&mut ks), KeyState::Unavailable(_)));
        assert_eq!(ks.map[KEY_NAME], "garbage");
        let mut down = MemoryKeyStore {
            fail: Some("no keyring".into()),
            ..MemoryKeyStore::default()
        };
        assert!(matches!(
            load_or_create(&mut down),
            KeyState::Unavailable(_)
        ));
    }
}
