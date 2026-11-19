//! The known-daemons file, `<state>/device/daemons.json` (mobile spec
//! 6.3; Phase 6 spec 7.3 step 5, 7.9 step 3, 6.5 item 3, 17), through
//! `crabitty_pairing::KnownDaemons` (the 4.2 file discipline). The agent is
//! its only writer on a phone: every change is a read, a change and an
//! atomic write under one lock. A refused file (damaged, planted, linked,
//! foreign) is never repaired: connecting and pairing then fail with a
//! storage error and nothing is stored.
//!
//! The same operations as the desktop dialler's file (`sessiond::dial::
//! known`), including the persisted "daemon key changed" mark and the
//! `device_key_id` field, which the phone keeps as it finds it (a phone
//! never rotates its own key, mobile spec 1.3).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crabitty_crypto::{KeyId, PublicKey};
use crabitty_pairing::{KnownDaemon, KnownDaemons, PairError};
use crabitty_session_tls::PinnedKeys;

/// The file's name in `<state>/device`.
pub(crate) const KNOWN_FILE: &str = "daemons.json";

/// The known-daemons file and its writer lock.
#[derive(Debug)]
pub(crate) struct KnownStore {
    path: PathBuf,
    lock: Mutex<()>,
}

fn lock(m: &Mutex<()>) -> MutexGuard<'_, ()> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl KnownStore {
    /// The file `<device_dir>/daemons.json`.
    pub(crate) fn new(device_dir: &Path) -> Self {
        Self {
            path: device_dir.join(KNOWN_FILE),
            lock: Mutex::new(()),
        }
    }

    /// The whole list (a missing file is empty).
    pub(crate) fn load(&self) -> Result<KnownDaemons, PairError> {
        let _g = lock(&self.lock);
        KnownDaemons::load(&self.path)
    }

    /// The daemon pinned by `id` (its key or its announced next key).
    pub(crate) fn lookup(&self, id: &KeyId) -> Result<Option<KnownDaemon>, PairError> {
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

    /// The pins of a known daemon (6.5 item 3): `Rotating { current,
    /// next }` while a verified next key is stored, else its key.
    pub(crate) fn pins_of(d: &KnownDaemon) -> PinnedKeys {
        match &d.next_key {
            Some(next) => PinnedKeys::Rotating {
                current: d.key.clone(),
                next: next.clone(),
            },
            None => PinnedKeys::One(d.key.clone()),
        }
    }

    /// Stores `next` as the second pin of the daemon whose current key is
    /// `current` (a verified `DaemonRotation`). `Ok(false)` when that
    /// daemon is not in the file.
    pub(crate) fn store_next(
        &self,
        current: &PublicKey,
        next: &PublicKey,
    ) -> Result<bool, PairError> {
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
    /// (6.5 item 3). Returns the old key and the entry's epoch; `None`
    /// when no entry announced that key.
    pub(crate) fn promote(&self, presented: &PublicKey) -> Result<Option<(KeyId, u32)>, PairError> {
        self.change(|k| {
            let Some(d) = k
                .daemons
                .iter_mut()
                .find(|d| d.next_key.as_ref() == Some(presented))
            else {
                return Ok((false, None));
            };
            let old = d.key.key_id();
            d.key = presented.clone();
            d.next_key = None;
            Ok((true, Some((old, d.notify_epoch))))
        })
    }

    /// Records a new `K_notify` epoch (only forward): `Ok(false)` for an
    /// unknown daemon or an epoch not above the stored one.
    pub(crate) fn set_epoch(&self, key: &KeyId, epoch: u32) -> Result<bool, PairError> {
        self.change(|k| {
            let Some(d) = k.daemons.iter_mut().find(|d| d.key.key_id() == *key) else {
                return Ok((false, false));
            };
            if epoch <= d.notify_epoch {
                return Ok((false, false));
            }
            d.notify_epoch = epoch;
            Ok((true, true))
        })
    }

    /// Records the hosted route of the daemon whose current key is
    /// `daemon` (a renewed ticket, 7.4). Refused when the URL does not pass
    /// the file's checks.
    pub(crate) fn set_broker(
        &self,
        daemon: &KeyId,
        url: &str,
        routing_id: [u8; 16],
    ) -> Result<bool, PairError> {
        self.change(|k| {
            let Some(d) = k.daemons.iter_mut().find(|d| d.key.key_id() == *daemon) else {
                return Ok((false, false));
            };
            if d.broker
                .as_ref()
                .is_some_and(|(u, r)| u == url && *r == routing_id)
            {
                return Ok((false, true));
            }
            d.broker = Some((url.to_owned(), routing_id));
            Ok((true, true))
        })
    }

    /// Marks the daemon pinned by `id` (its key or its announced next key)
    /// "daemon key changed" (6.5), with the key it presented when known;
    /// the first mark is kept. `Ok(false)` when that daemon is not in the
    /// file.
    pub(crate) fn mark_key_changed(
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
            d.key_changed = Some(crabitty_pairing::KeyChanged { presented, at_ms });
            Ok((true, true))
        })
    }

    /// Adds a newly paired daemon, replacing an entry with the same key.
    /// Refused (`Ok(Err(id))`, nothing written) when another entry with a
    /// different key shares one of its endpoints or its routing id: the
    /// daemon is already known with another key (`Exists`).
    pub(crate) fn add(&self, d: KnownDaemon) -> Result<Result<(), KeyId>, PairError> {
        self.change(|k| {
            if let Some(other) = conflict(k, &d) {
                return Ok((false, Err(other)));
            }
            k.upsert(d)?;
            Ok((true, Ok(())))
        })
    }

    /// Whether a daemon at these endpoints or this routing id is already
    /// in the file under a key other than `key`.
    pub(crate) fn conflicts(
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
            role: crabitty_pairing::Role::ReadOnly,
            notify_epoch: 0,
            key_changed: None,
            device_key: None,
        };
        Ok(conflict(&self.load()?, &probe).is_some())
    }

    /// Removes the daemon pinned by `id` (its key or its announced next
    /// key) and returns it.
    pub(crate) fn remove(&self, id: &KeyId) -> Result<Option<KnownDaemon>, PairError> {
        self.change(|k| {
            let Some(i) = k.daemons.iter().position(|d| {
                d.key.key_id() == *id || d.next_key.as_ref().is_some_and(|n| n.key_id() == *id)
            }) else {
                return Ok((false, None));
            };
            Ok((true, Some(k.daemons.remove(i))))
        })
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
    use crate::testutil::{TempDir, key};
    use crabitty_pairing::Role;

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

    #[test]
    fn pins_follow_the_rotation_states() {
        let dir = TempDir::new();
        let s = KnownStore::new(&dir.0.join("device"));
        let (a, next, stranger) = (key(), key(), key());
        assert_eq!(s.add(entry(&a, "127.0.0.1:1")).unwrap(), Ok(()));
        let d = s.lookup(&a.key_id()).unwrap().unwrap();
        assert_eq!(KnownStore::pins_of(&d), PinnedKeys::One(a.clone()));
        assert!(s.store_next(&a, &next).unwrap());
        let both = PinnedKeys::Rotating {
            current: a.clone(),
            next: next.clone(),
        };
        // Found by either key.
        let d = s.lookup(&next.key_id()).unwrap().unwrap();
        assert_eq!(KnownStore::pins_of(&d), both);
        assert_eq!(s.promote(&next).unwrap(), Some((a.key_id(), 1)));
        let d = s.lookup(&next.key_id()).unwrap().unwrap();
        assert_eq!(KnownStore::pins_of(&d), PinnedKeys::One(next.clone()));
        assert!(s.lookup(&a.key_id()).unwrap().is_none());
        assert_eq!(s.promote(&next).unwrap(), None);
        assert!(!s.store_next(&stranger, &a).unwrap());
    }

    #[test]
    fn epochs_only_go_forward_and_marks_persist() {
        let dir = TempDir::new();
        let s = KnownStore::new(&dir.0.join("device"));
        let a = key();
        assert!(!s.set_epoch(&a.key_id(), 2).unwrap(), "unknown daemon");
        s.add(entry(&a, "127.0.0.1:1")).unwrap().unwrap();
        assert!(!s.set_epoch(&a.key_id(), 1).unwrap());
        assert!(s.set_epoch(&a.key_id(), 2).unwrap());
        assert!(!s.set_epoch(&a.key_id(), 2).unwrap());
        assert!(
            s.mark_key_changed(&a.key_id(), Some(KeyId([3; 16])), 5)
                .unwrap()
        );
        // The first mark is kept; a new store (a restart) reads it.
        assert!(s.mark_key_changed(&a.key_id(), None, 9).unwrap());
        let again = KnownStore::new(&dir.0.join("device"));
        let d = again.lookup(&a.key_id()).unwrap().unwrap();
        assert_eq!(d.notify_epoch, 2);
        assert_eq!(
            d.key_changed,
            Some(crabitty_pairing::KeyChanged {
                presented: Some(KeyId([3; 16])),
                at_ms: 5
            })
        );
    }

    #[test]
    fn the_same_endpoint_under_another_key_is_refused() {
        let dir = TempDir::new();
        let s = KnownStore::new(&dir.0.join("device"));
        let (a, b) = (key(), key());
        s.add(entry(&a, "127.0.0.1:1")).unwrap().unwrap();
        assert!(s.conflicts(&b, &["127.0.0.1:1".into()], None).unwrap());
        assert!(!s.conflicts(&a, &["127.0.0.1:1".into()], None).unwrap());
        assert_eq!(s.add(entry(&b, "127.0.0.1:1")).unwrap(), Err(a.key_id()));
        // Pairing the same key again replaces its entry.
        assert_eq!(s.add(entry(&a, "127.0.0.1:2")).unwrap(), Ok(()));
        assert_eq!(s.load().unwrap().daemons.len(), 1);
        assert!(s.remove(&a.key_id()).unwrap().is_some());
        assert!(s.remove(&a.key_id()).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_file_is_refused_and_never_repaired() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new();
        let dev = dir.0.join("device");
        let s = KnownStore::new(&dev);
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::set_permissions(&dev, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dev.join(KNOWN_FILE);
        std::fs::write(&path, b"{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(s.load().is_err());
        assert!(s.add(entry(&key(), "127.0.0.1:1")).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
    }
}
