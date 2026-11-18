//! The device side's known-daemons file, `<state>/device/daemons.json`
//! (supporter-services 7.3 step 5, 7.9 step 3, 6.5 item 3, 17), through
//! `hermitty_pairing::KnownDaemons` (the 4.2 file discipline). DIAL is its
//! writer: every change is a read, a change and an atomic write under one
//! lock, so a change made by another process between two changes is kept.
//! A refused file (damaged, planted, linked, foreign) is never repaired:
//! dialling then pins only the key the client named, and nothing is
//! stored.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use hermitty_crypto::{KeyId, PublicKey};
use hermitty_pairing::{KnownDaemon, KnownDaemons, PairError};
use hermitty_session_tls::PinnedKeys;

/// The file's name in `<state>/device`.
pub const KNOWN_FILE: &str = "daemons.json";

/// The known-daemons file and its writer lock.
#[derive(Debug)]
pub struct KnownStore {
    path: PathBuf,
    lock: Mutex<()>,
}

fn lock(m: &Mutex<()>) -> MutexGuard<'_, ()> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl KnownStore {
    /// The file `<device_dir>/daemons.json`.
    #[must_use]
    pub fn new(device_dir: PathBuf) -> Self {
        Self {
            path: device_dir.join(KNOWN_FILE),
            lock: Mutex::new(()),
        }
    }

    /// The file's path.
    #[must_use]
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// The whole list (a missing file is empty).
    pub fn load(&self) -> Result<KnownDaemons, PairError> {
        let _g = lock(&self.lock);
        KnownDaemons::load(&self.path)
    }

    /// The daemon pinned by `id` (its key or its announced next key).
    pub fn lookup(&self, id: &KeyId) -> Result<Option<KnownDaemon>, PairError> {
        Ok(self.load()?.lookup(id).cloned())
    }

    /// Runs `f` on the list and writes it when `f` says so, under the lock.
    fn change<T>(
        &self,
        f: impl FnOnce(&mut KnownDaemons) -> Result<(bool, T), PairError>,
    ) -> Result<T, PairError> {
        let _g = lock(&self.lock);
        let mut k = KnownDaemons::load(&self.path)?;
        let (write, out) = f(&mut k)?;
        if write {
            k.save(&self.path)?;
        }
        Ok(out)
    }

    /// The pins for a dial to the daemon whose key the client named (6.5
    /// item 3): `Rotating { current, next }` while a verified next key is
    /// stored, else that key alone. A daemon not in the file is pinned by
    /// the named key only.
    pub fn pins(&self, named: &PublicKey) -> PinnedKeys {
        match self.lookup(&named.key_id()) {
            Ok(Some(d)) => match d.next_key {
                Some(next) => PinnedKeys::Rotating {
                    current: d.key,
                    next,
                },
                None => PinnedKeys::One(d.key),
            },
            _ => PinnedKeys::One(named.clone()),
        }
    }

    /// Stores `next` as the second pin of the daemon whose current key is
    /// `current` (a verified `DaemonRotation`, 6.5 item 3). `Ok(false)`
    /// when that daemon is not in the file.
    pub fn store_next(&self, current: &PublicKey, next: &PublicKey) -> Result<bool, PairError> {
        let id = current.key_id();
        self.change(|k| {
            let Some(d) = k.daemons.iter_mut().find(|d| d.key.key_id() == id) else {
                return Ok((false, false));
            };
            if d.next_key.as_ref() == Some(next) {
                return Ok((false, true));
            }
            d.next_key = Some(next.clone());
            Ok((true, true))
        })
    }

    /// A handshake presented the stored next key: it becomes the only pin
    /// (6.5 item 3). `Ok(false)` when no entry announced that key.
    pub fn promote(&self, presented: &PublicKey) -> Result<bool, PairError> {
        self.change(|k| {
            let Some(d) = k
                .daemons
                .iter_mut()
                .find(|d| d.next_key.as_ref() == Some(presented))
            else {
                return Ok((false, false));
            };
            d.key = presented.clone();
            d.next_key = None;
            Ok((true, true))
        })
    }

    /// The stored `K_notify` epoch of the daemon with key `key`, if known.
    pub fn epoch(&self, key: &PublicKey) -> Result<Option<u32>, PairError> {
        let id = key.key_id();
        Ok(self
            .load()?
            .daemons
            .iter()
            .find(|d| d.key.key_id() == id)
            .map(|d| d.notify_epoch))
    }

    /// Records a new `K_notify` epoch (10.2; only forward): `Ok(false)` for
    /// an unknown daemon or an epoch not above the stored one.
    pub fn set_epoch(&self, key: &PublicKey, epoch: u32) -> Result<bool, PairError> {
        let id = key.key_id();
        self.change(|k| {
            let Some(d) = k.daemons.iter_mut().find(|d| d.key.key_id() == id) else {
                return Ok((false, false));
            };
            if epoch <= d.notify_epoch {
                return Ok((false, false));
            }
            d.notify_epoch = epoch;
            Ok((true, true))
        })
    }

    /// Records a new hosted route for the daemon whose current key is
    /// `daemon` (a renewed ticket named another routing id, 8.4). Refused
    /// when the URL does not pass the file's checks.
    pub fn set_broker(
        &self,
        daemon: &KeyId,
        url: &str,
        routing_id: [u8; 16],
    ) -> Result<bool, PairError> {
        self.change(|k| {
            let Some(d) = k.daemons.iter_mut().find(|d| d.key.key_id() == *daemon) else {
                return Ok((false, false));
            };
            d.broker = Some((url.to_owned(), routing_id));
            Ok((true, true))
        })
    }

    /// Marks the daemon pinned by `id` (its key or its announced next key)
    /// "daemon key changed" (6.5 item 3, 7.7), with the key it presented
    /// when known; the first mark is kept. `Ok(false)` when that daemon is
    /// not in the file.
    pub fn mark_key_changed(
        &self,
        id: &KeyId,
        presented: Option<KeyId>,
        at_ms: u64,
    ) -> Result<bool, PairError> {
        self.change(|k| {
            let Some(d) = k.daemons.iter_mut().find(|d| {
                d.key.key_id() == *id || d.next_key.as_ref().is_some_and(|n| n.key_id() == *id)
            }) else {
                return Ok((false, false));
            };
            if d.key_changed.is_some() {
                return Ok((false, true));
            }
            d.key_changed = Some(hermitty_pairing::KeyChanged { presented, at_ms });
            Ok((true, true))
        })
    }

    /// Records that the daemon with current key `daemon` registered the
    /// device key `device` (a `RotateDeviceKey` it answered `Done`, 7.7);
    /// `None` clears it (the device identity is that key now).
    pub fn set_device_key(
        &self,
        daemon: &KeyId,
        device: Option<KeyId>,
    ) -> Result<bool, PairError> {
        self.change(|k| {
            let Some(d) = k.daemons.iter_mut().find(|d| d.key.key_id() == *daemon) else {
                return Ok((false, false));
            };
            if d.device_key == device {
                return Ok((false, true));
            }
            d.device_key = device;
            Ok((true, true))
        })
    }

    /// After the device identity became `new` (7.7): entries that recorded
    /// `new` as their device key now use the identity (their mark is
    /// cleared); the others keep what they recorded.
    pub fn device_key_promoted(&self, new: &KeyId) -> Result<(), PairError> {
        self.change(|k| {
            let mut changed = false;
            for d in &mut k.daemons {
                if d.device_key.as_ref() == Some(new) {
                    d.device_key = None;
                    changed = true;
                }
            }
            Ok((changed, ()))
        })
    }

    /// Adds a newly paired daemon (7.9 step 3), replacing an entry with the
    /// same key. Refused (`Ok(Err(id))`, nothing written) when another
    /// entry with a different key shares one of its endpoints or its
    /// broker routing id: the daemon is already known with another key
    /// (7.9 step 5, `Exists`).
    pub fn add(&self, d: KnownDaemon) -> Result<Result<(), KeyId>, PairError> {
        self.change(|k| {
            if let Some(other) = conflict(k, &d) {
                return Ok((false, Err(other)));
            }
            k.upsert(d)?;
            Ok((true, Ok(())))
        })
    }

    /// Whether a daemon at these endpoints or this broker route is already
    /// in the file with a key other than `key`.
    pub fn conflicts(
        &self,
        key: &PublicKey,
        endpoints: &[String],
        routing_id: Option<[u8; 16]>,
    ) -> Result<bool, PairError> {
        let probe = KnownDaemon {
            key: key.clone(),
            next_key: None,
            name: String::new(),
            endpoints: endpoints.to_vec(),
            broker: routing_id.map(|r| (String::new(), r)),
            role: hermitty_pairing::Role::ReadOnly,
            notify_epoch: 0,
            key_changed: None,
            device_key: None,
        };
        Ok(conflict(&self.load()?, &probe).is_some())
    }
}

/// The key id of another entry that names the same daemon (an endpoint
/// or the routing id) under a different key.
fn conflict(k: &KnownDaemons, d: &KnownDaemon) -> Option<KeyId> {
    let id = d.key.key_id();
    k.daemons
        .iter()
        .filter(|o| o.key.key_id() != id && o.next_key.as_ref() != Some(&d.key))
        .find(|o| {
            o.endpoints.iter().any(|e| d.endpoints.contains(e))
                || matches!((&o.broker, &d.broker), (Some((_, a)), Some((_, b))) if a == b)
        })
        .map(|o| o.key.key_id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermitty_crypto::Identity;
    use hermitty_pairing::Role;

    fn key() -> PublicKey {
        Identity::generate().unwrap().public()
    }

    fn entry(k: &PublicKey, ep: &str) -> KnownDaemon {
        KnownDaemon {
            key: k.clone(),
            next_key: None,
            name: "host".into(),
            endpoints: vec![ep.into()],
            broker: None,
            role: Role::ReadWrite,
            notify_epoch: 1,
            key_changed: None,
            device_key: None,
        }
    }

    fn store() -> (KnownStore, PathBuf) {
        let root = crate::testing::private_root().unwrap();
        (KnownStore::new(root.join("device")), root)
    }

    #[test]
    fn pins_follow_the_rotation_states() {
        let (s, root) = store();
        let (a, next, stranger) = (key(), key(), key());
        // Unknown: the named key only.
        assert_eq!(s.pins(&stranger), PinnedKeys::One(stranger.clone()));
        assert_eq!(s.add(entry(&a, "127.0.0.1:1")).unwrap(), Ok(()));
        assert_eq!(s.pins(&a), PinnedKeys::One(a.clone()));
        // A verified next key: both, whichever the client names.
        assert!(s.store_next(&a, &next).unwrap());
        let both = PinnedKeys::Rotating {
            current: a.clone(),
            next: next.clone(),
        };
        assert_eq!(s.pins(&a), both);
        assert_eq!(s.pins(&next), both);
        // The next key presented: the only pin from now on.
        assert!(s.promote(&next).unwrap());
        assert_eq!(s.pins(&next), PinnedKeys::One(next.clone()));
        assert!(!s.promote(&next).unwrap());
        assert!(!s.store_next(&stranger, &a).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn epochs_only_go_forward() {
        let (s, root) = store();
        let a = key();
        assert!(!s.set_epoch(&a, 2).unwrap(), "unknown daemon");
        s.add(entry(&a, "127.0.0.1:1")).unwrap().unwrap();
        assert_eq!(s.epoch(&a).unwrap(), Some(1));
        assert!(!s.set_epoch(&a, 1).unwrap());
        assert!(s.set_epoch(&a, 2).unwrap());
        assert!(!s.set_epoch(&a, 2).unwrap());
        assert_eq!(s.epoch(&a).unwrap(), Some(2));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_same_endpoint_under_another_key_is_refused() {
        let (s, root) = store();
        let (a, b) = (key(), key());
        s.add(entry(&a, "127.0.0.1:1")).unwrap().unwrap();
        assert!(s.conflicts(&b, &["127.0.0.1:1".into()], None).unwrap());
        assert!(!s.conflicts(&a, &["127.0.0.1:1".into()], None).unwrap());
        assert_eq!(s.add(entry(&b, "127.0.0.1:1")).unwrap(), Err(a.key_id()));
        // Pairing the same key again replaces its entry.
        let mut again = entry(&a, "127.0.0.1:2");
        again.notify_epoch = 1;
        assert_eq!(s.add(again).unwrap(), Ok(()));
        assert_eq!(s.load().unwrap().daemons.len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_file_is_refused_and_never_repaired() {
        use std::os::unix::fs::PermissionsExt as _;
        let (s, root) = store();
        std::fs::create_dir_all(root.join("device")).unwrap();
        std::fs::set_permissions(root.join("device"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        std::fs::write(s.path(), b"{}").unwrap();
        std::fs::set_permissions(s.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        let a = key();
        assert!(s.load().is_err());
        assert!(s.add(entry(&a, "127.0.0.1:1")).is_err());
        assert_eq!(s.pins(&a), PinnedKeys::One(a.clone()));
        assert_eq!(std::fs::read(s.path()).unwrap(), b"{}");
        std::fs::remove_dir_all(root).unwrap();
    }
}
