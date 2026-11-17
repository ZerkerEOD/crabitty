//! The device registry (spec 4.2) and the device's known daemons (7.3).
//!
//! WP-0 wrote the entry types and the in-memory operations; the files
//! (`devices.json` and `daemons.json`: strict JSON, versioned, unknown
//! fields refused, read without following links and only when ours and
//! 0600, written atomically, at most 256 KiB, damaged or planted files
//! refused and never repaired) are WP-PAIRF's; [`Registry::load`] and
//! [`Registry::save`] answer [`PairError::NotBuilt`] until then.

use std::path::Path;

use hermitty_crypto::{KeyId, PublicKey};

use crate::{PairError, Platform, Role};

/// The most devices per daemon (a technical bound, 4.2).
pub const MAX_DEVICES: usize = 64;
/// The most known daemons per device (7.3).
pub const MAX_KNOWN_DAEMONS: usize = 256;

/// A device's push target (10.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushEntry {
    /// The relay's push id.
    pub push_id: [u8; 16],
    /// The relay.
    pub relay_url: String,
    /// Pushes enabled.
    pub enabled: bool,
}

/// One registry entry (4.2). Complete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceEntry {
    /// The device key.
    pub key: PublicKey,
    /// Its name (at most 64 bytes, sanitised at entry).
    pub name: String,
    /// Its platform.
    pub platform: Platform,
    /// Its role.
    pub role: Role,
    /// Who added it: a key id in hex, `local` or `ssh`.
    pub added_by: String,
    /// Added (Unix ms).
    pub added_ms: u64,
    /// Expiry (guests), if any.
    pub expires_ms: Option<u64>,
    /// Last seen, if ever.
    pub last_seen_ms: Option<u64>,
    /// Its install id.
    pub install_id: [u8; 16],
    /// The current `K_notify` epoch (10.2).
    pub notify_epoch: u32,
    /// When that epoch began (Unix ms).
    pub epoch_started_ms: u64,
    /// Its push target.
    pub push: Option<PushEntry>,
    /// Its announced next key (device key rotation, 7.7).
    pub next_key: Option<PublicKey>,
}

impl DeviceEntry {
    /// The device key's id.
    #[must_use]
    pub fn key_id(&self) -> KeyId {
        self.key.key_id()
    }
}

/// A daemon key rotation in progress (7.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonRotation {
    /// The next key's id.
    pub next_key_id: KeyId,
    /// When it was announced (Unix ms).
    pub announced_ms: u64,
}

/// A daemon's registry (4.2).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Registry {
    /// The devices (at most [`MAX_DEVICES`]).
    pub devices: Vec<DeviceEntry>,
    /// Burned invitation ids (at most 256, pruned after a day).
    pub invitations_burned: Vec<[u8; 16]>,
    /// The broker routing id (8.3).
    pub routing_id: Option<[u8; 16]>,
    /// Denied ticket ids with their expiry (at most 1 024).
    pub denied_tickets: Vec<([u8; 16], u64)>,
    /// A daemon key rotation in progress.
    pub daemon_rotation: Option<DaemonRotation>,
}

impl Registry {
    /// Loads `devices.json` with the file discipline of 4.2. Stub.
    pub fn load(path: &Path) -> Result<Self, PairError> {
        let _ = path;
        Err(PairError::NotBuilt)
    }

    /// Writes `devices.json` atomically, 0600. Stub.
    pub fn save(&self, path: &Path) -> Result<(), PairError> {
        let _ = path;
        Err(PairError::NotBuilt)
    }

    /// Adds a device; refused when its key is present or the registry is
    /// full.
    pub fn add(&mut self, e: DeviceEntry) -> Result<(), PairError> {
        if self.lookup(&e.key_id()).is_some() {
            return Err(PairError::Invalid("device already registered"));
        }
        if self.devices.len() >= MAX_DEVICES {
            return Err(PairError::Invalid("registry full (64 devices)"));
        }
        self.devices.push(e);
        Ok(())
    }

    /// Removes a device; the entry, if it was present.
    pub fn remove(&mut self, id: &KeyId) -> Option<DeviceEntry> {
        let i = self.devices.iter().position(|d| d.key_id() == *id)?;
        Some(self.devices.remove(i))
    }

    /// Changes a device's role; `false` when it is not present.
    pub fn set_role(&mut self, id: &KeyId, role: Role) -> bool {
        match self.devices.iter_mut().find(|d| d.key_id() == *id) {
            Some(d) => {
                d.role = role;
                true
            }
            None => false,
        }
    }

    /// The entry of a key id.
    #[must_use]
    pub fn lookup(&self, id: &KeyId) -> Option<&DeviceEntry> {
        self.devices.iter().find(|d| d.key_id() == *id)
    }
}

/// One daemon a device paired with (7.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownDaemon {
    /// The daemon key.
    pub key: PublicKey,
    /// The announced next key (7.7).
    pub next_key: Option<PublicKey>,
    /// Its name.
    pub name: String,
    /// Its direct endpoints.
    pub endpoints: Vec<String>,
    /// Its broker route: URL and routing id.
    pub broker: Option<(String, [u8; 16])>,
    /// The role it gave this device.
    pub role: Role,
}

/// The device side's `daemons.json` (7.3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KnownDaemons {
    /// The daemons (at most [`MAX_KNOWN_DAEMONS`]).
    pub daemons: Vec<KnownDaemon>,
}

impl KnownDaemons {
    /// Loads `daemons.json` with the file discipline of 4.2. Stub.
    pub fn load(path: &Path) -> Result<Self, PairError> {
        let _ = path;
        Err(PairError::NotBuilt)
    }

    /// Writes `daemons.json` atomically, 0600. Stub.
    pub fn save(&self, path: &Path) -> Result<(), PairError> {
        let _ = path;
        Err(PairError::NotBuilt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermitty_crypto::Identity;

    fn entry() -> DeviceEntry {
        DeviceEntry {
            key: Identity::generate().unwrap().public(),
            name: "laptop".into(),
            platform: Platform::Linux,
            role: Role::ReadWrite,
            added_by: "local".into(),
            added_ms: 1,
            expires_ms: None,
            last_seen_ms: None,
            install_id: [0; 16],
            notify_epoch: 1,
            epoch_started_ms: 1,
            push: None,
            next_key: None,
        }
    }

    #[test]
    fn in_memory_operations() {
        let mut r = Registry::default();
        let e = entry();
        let id = e.key_id();
        r.add(e.clone()).unwrap();
        assert!(r.add(e).is_err());
        assert!(r.set_role(&id, Role::Admin));
        assert_eq!(r.lookup(&id).unwrap().role, Role::Admin);
        assert!(r.remove(&id).is_some());
        assert!(r.lookup(&id).is_none());
        assert!(!r.set_role(&id, Role::ReadOnly));
        for _ in 0..MAX_DEVICES {
            r.add(entry()).unwrap();
        }
        assert!(r.add(entry()).is_err());
    }
}
