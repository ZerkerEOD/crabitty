//! The device registry (spec 4.2) and the device's known daemons (7.3):
//! the in-memory models, their strict JSON (`WIRE.md`) and their files.
//!
//! Both files follow the 4.2 discipline (`file`): version 1, unknown
//! fields refused, every field checked (canonical lowercase hex, base64url
//! SEC1 points on the curve, key ids that match their keys, clean names,
//! bounded lists, no duplicate keys), at most 256 KiB, read without
//! following links and only when ours and private, written atomically
//! with mode 0600; a damaged or planted file is refused and never
//! repaired. [`Registry::save`] refuses a model it would refuse to load.

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use crabitty_crypto::{KeyId, PublicKey, SEC1_LEN};
use crabitty_grant::{Service, ServiceUrl};
use crabitty_session_proto::text::{HOST_LABEL_MAX, NAME_MAX, is_clean};
use serde::{Deserialize, Serialize};

use crate::{PairError, Platform, Role, file};

/// The most devices per daemon (a technical bound, 4.2).
pub const MAX_DEVICES: usize = 64;
/// The most known daemons per device (7.3).
pub const MAX_KNOWN_DAEMONS: usize = 256;
/// The most burned invitation ids kept (4.2).
pub const BURNED_MAX: usize = 256;
/// How long a burned invitation id is kept (4.2 as amended at J1: one
/// day; an invitation lives at most 600 s, 7.1).
pub const BURNED_KEEP_MS: u64 = 24 * 60 * 60 * 1000;
/// The most denied ticket ids kept (4.2).
pub const DENIED_MAX: usize = 1024;
/// The most direct endpoints of a known daemon (as in the URI, 7.2).
const KNOWN_ENDPOINTS_MAX: usize = 4;
/// The longest relay or broker URL kept.
const URL_MAX: usize = 2048;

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

/// One registry entry (4.2).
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
    /// The daemon announced `notify_epoch` and the device has not
    /// acknowledged it (`NotifyEpochAck`; supporter-services 10.2 as
    /// amended in Phase 7): notices and pushes are sealed with the
    /// previous epoch's key until it does. Written only when set, so a
    /// file without it is byte-for-byte the earlier format.
    pub epoch_unacked: bool,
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

    /// The `K_notify` epoch notices and pushes to this device are sealed
    /// with (supporter-services 10.2 as amended in Phase 7): the current
    /// one once the device acknowledged it, else the previous one (both
    /// ends keep it). 0: no `K_notify` (paired over SSH).
    #[must_use]
    pub fn sealing_epoch(&self) -> u32 {
        if self.epoch_unacked && self.notify_epoch > 1 {
            self.notify_epoch - 1
        } else {
            self.notify_epoch
        }
    }

    /// Checks what the file format requires of an entry.
    fn check(&self) -> Result<(), PairError> {
        if !is_clean(&self.name, NAME_MAX) {
            return Err(PairError::Invalid("device name (unclean or over 64 bytes)"));
        }
        if !(self.added_by == "local" || self.added_by == "ssh" || is_hex(&self.added_by, 32)) {
            return Err(PairError::Invalid("device added_by"));
        }
        if let Some(p) = &self.push {
            check_url(&p.relay_url, Service::Relay)?;
        }
        if self.next_key.as_ref().is_some_and(|k| *k == self.key) {
            return Err(PairError::Invalid("device next key (equals its key)"));
        }
        Ok(())
    }
}

/// A daemon key rotation in progress (7.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonRotation {
    /// The next key's id.
    pub next_key_id: KeyId,
    /// When it was announced (Unix ms).
    pub announced_ms: u64,
    /// The registered devices that acknowledged the next key (`RotationAck`;
    /// at most [`MAX_DEVICES`], each once; J2). Written only when not empty,
    /// so a file without acknowledgements is byte-for-byte the earlier
    /// format.
    pub acked: Vec<KeyId>,
}

/// A burned invitation id and when it was burned (4.2 as amended at J1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BurnedInvitation {
    /// The invitation id.
    pub id: [u8; 16],
    /// When it was burned (Unix ms).
    pub at_ms: u64,
}

/// A daemon's registry (4.2).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Registry {
    /// The devices (at most [`MAX_DEVICES`]).
    pub devices: Vec<DeviceEntry>,
    /// Burned invitation ids with their time (at most [`BURNED_MAX`];
    /// [`Registry::prune_burned`] drops those older than a day).
    pub invitations_burned: Vec<BurnedInvitation>,
    /// The broker routing id (8.3).
    pub routing_id: Option<[u8; 16]>,
    /// Denied ticket ids with their expiry (at most [`DENIED_MAX`]).
    pub denied_tickets: Vec<([u8; 16], u64)>,
    /// A daemon key rotation in progress.
    pub daemon_rotation: Option<DaemonRotation>,
}

impl Registry {
    /// Loads `devices.json` with the file discipline of 4.2. A missing file
    /// (or directory) is an empty registry.
    pub fn load(path: &Path) -> Result<Self, PairError> {
        match file::read(path)? {
            None => Ok(Self::default()),
            Some(b) => Self::from_json(&b)
                .map_err(|e| PairError::Refused(format!("{}: {e}", path.display()))),
        }
    }

    /// Writes `devices.json` atomically, 0600. Refuses a registry that
    /// [`Registry::from_json`] would refuse.
    pub fn save(&self, path: &Path) -> Result<(), PairError> {
        file::write(path, &self.to_json()?)
    }

    /// Parses and checks a file body (fuzzed as `registry_file`).
    pub fn from_json(b: &[u8]) -> Result<Self, PairError> {
        if b.len() > file::FILE_MAX {
            return Err(PairError::Invalid("registry (larger than 256 KiB)"));
        }
        let f: RegistryFile =
            serde_json::from_slice(b).map_err(|_| PairError::Invalid("registry (not its JSON)"))?;
        if f.v != 1 {
            return Err(PairError::Invalid("registry (unknown version)"));
        }
        let mut devices = Vec::with_capacity(f.devices.len().min(MAX_DEVICES));
        if f.devices.len() > MAX_DEVICES {
            return Err(PairError::Invalid("registry (more than 64 devices)"));
        }
        for d in &f.devices {
            devices.push(d.to_entry()?);
        }
        if f.invitations_burned.len() > BURNED_MAX || f.denied_tickets.len() > DENIED_MAX {
            return Err(PairError::Invalid("registry (list too long)"));
        }
        let r = Self {
            devices,
            invitations_burned: f
                .invitations_burned
                .iter()
                .map(|b| {
                    Ok(BurnedInvitation {
                        id: unhex16(&b.id)?,
                        at_ms: b.at_ms,
                    })
                })
                .collect::<Result<_, PairError>>()?,
            routing_id: f.routing_id.as_deref().map(unhex16).transpose()?,
            denied_tickets: f
                .denied_tickets
                .iter()
                .map(|t| Ok((unhex16(&t.tid)?, t.exp_ms)))
                .collect::<Result<_, PairError>>()?,
            daemon_rotation: f
                .daemon_rotation
                .as_ref()
                .map(|r| {
                    Ok::<_, PairError>(DaemonRotation {
                        next_key_id: KeyId(unhex16(&r.next_key_id)?),
                        announced_ms: r.announced_ms,
                        acked: r
                            .acked
                            .iter()
                            .map(|h| Ok(KeyId(unhex16(h)?)))
                            .collect::<Result<_, PairError>>()?,
                    })
                })
                .transpose()?,
        };
        r.check()?;
        Ok(r)
    }

    /// The file body (pretty JSON); refuses a registry that does not pass
    /// the checks of [`Registry::from_json`].
    pub fn to_json(&self) -> Result<Vec<u8>, PairError> {
        self.check()?;
        let f = RegistryFile {
            v: 1,
            devices: self.devices.iter().map(DeviceJson::of).collect(),
            invitations_burned: self
                .invitations_burned
                .iter()
                .map(|b| BurnedJson {
                    id: hex(&b.id),
                    at_ms: b.at_ms,
                })
                .collect(),
            routing_id: self.routing_id.as_ref().map(|b| hex(b)),
            denied_tickets: self
                .denied_tickets
                .iter()
                .map(|(t, e)| DeniedJson {
                    tid: hex(t),
                    exp_ms: *e,
                })
                .collect(),
            daemon_rotation: self.daemon_rotation.as_ref().map(|r| RotationJson {
                next_key_id: r.next_key_id.hex(),
                announced_ms: r.announced_ms,
                acked: r.acked.iter().map(KeyId::hex).collect(),
            }),
        };
        let b = serde_json::to_vec_pretty(&f).map_err(|_| PairError::Invalid("registry"))?;
        if b.len() > file::FILE_MAX {
            return Err(PairError::Invalid("registry (larger than 256 KiB)"));
        }
        Ok(b)
    }

    fn check(&self) -> Result<(), PairError> {
        if self.devices.len() > MAX_DEVICES {
            return Err(PairError::Invalid("registry (more than 64 devices)"));
        }
        if self.invitations_burned.len() > BURNED_MAX || self.denied_tickets.len() > DENIED_MAX {
            return Err(PairError::Invalid("registry (list too long)"));
        }
        for (i, d) in self.devices.iter().enumerate() {
            d.check()?;
            let id = d.key_id();
            if self.devices[..i].iter().any(|o| o.key_id() == id) {
                return Err(PairError::Invalid("registry (a device key twice)"));
            }
        }
        if let Some(r) = &self.daemon_rotation {
            if r.acked.len() > MAX_DEVICES {
                return Err(PairError::Invalid("registry (list too long)"));
            }
            for (i, a) in r.acked.iter().enumerate() {
                if r.acked[..i].contains(a) {
                    return Err(PairError::Invalid("registry (an acknowledgement twice)"));
                }
            }
        }
        Ok(())
    }

    /// Adds a device; refused when its key is present, the registry is
    /// full or the entry would not pass the file's checks.
    pub fn add(&mut self, e: DeviceEntry) -> Result<(), PairError> {
        e.check()?;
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

    /// Replaces device `old`'s key with `new` in place (7.7: the entry,
    /// role and history stay); refused when `old` is absent or `new` is
    /// already registered.
    pub fn rotate_key(&mut self, old: &KeyId, new: PublicKey) -> Result<(), PairError> {
        if self.lookup(&new.key_id()).is_some() {
            return Err(PairError::Invalid("device already registered"));
        }
        let d = self
            .devices
            .iter_mut()
            .find(|d| d.key_id() == *old)
            .ok_or(PairError::Invalid("device not registered"))?;
        d.key = new;
        d.next_key = None;
        Ok(())
    }

    /// Records a burned invitation id at `now_ms` (4.2 as amended at J1):
    /// first drops the entries older than a day ([`Registry::prune_burned`]),
    /// then, beyond [`BURNED_MAX`], the oldest.
    pub fn burn(&mut self, inv_id: [u8; 16], now_ms: u64) {
        self.prune_burned(now_ms);
        if !self.is_burned(&inv_id) {
            self.invitations_burned.push(BurnedInvitation {
                id: inv_id,
                at_ms: now_ms,
            });
        }
        if self.invitations_burned.len() > BURNED_MAX {
            // Oldest first (stable: equal times keep their order).
            self.invitations_burned.sort_by_key(|b| b.at_ms);
            let extra = self.invitations_burned.len() - BURNED_MAX;
            self.invitations_burned.drain(..extra);
        }
    }

    /// Drops the burned ids older than [`BURNED_KEEP_MS`] at `now_ms` (the
    /// daemon runs it on every load and every burn, 4.2).
    pub fn prune_burned(&mut self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(BURNED_KEEP_MS);
        self.invitations_burned.retain(|b| b.at_ms >= cutoff);
    }

    /// Whether `inv_id` is a recorded burned id.
    #[must_use]
    pub fn is_burned(&self, inv_id: &[u8; 16]) -> bool {
        self.invitations_burned.iter().any(|b| b.id == *inv_id)
    }

    /// Denies a ticket id until `exp_ms`, after dropping expired entries;
    /// refused (never silently dropped) when [`DENIED_MAX`] live entries
    /// remain.
    pub fn deny_ticket(
        &mut self,
        tid: [u8; 16],
        exp_ms: u64,
        now_ms: u64,
    ) -> Result<(), PairError> {
        self.prune_denied(now_ms);
        if self.denied_tickets.iter().any(|(t, _)| *t == tid) {
            return Ok(());
        }
        if self.denied_tickets.len() >= DENIED_MAX {
            return Err(PairError::Invalid("deny list full (1 024 tickets)"));
        }
        self.denied_tickets.push((tid, exp_ms));
        Ok(())
    }

    /// Drops denied tickets whose expiry has passed.
    pub fn prune_denied(&mut self, now_ms: u64) {
        self.denied_tickets.retain(|(_, e)| *e > now_ms);
    }
}

/// One daemon a device paired with (7.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownDaemon {
    /// The daemon key.
    pub key: PublicKey,
    /// The announced next key (7.7).
    pub next_key: Option<PublicKey>,
    /// Its name (at most 255 bytes, clean).
    pub name: String,
    /// Its direct endpoints (at most 4; `ip:port`, `[ipv6]:port` or a
    /// host name the user typed with a short code, 7.6).
    pub endpoints: Vec<String>,
    /// Its broker route: URL (without credential) and routing id.
    pub broker: Option<(String, [u8; 16])>,
    /// The role it gave this device.
    pub role: Role,
    /// The current `K_notify` epoch for this daemon (10.2; the key itself
    /// is in the key store, 4.1).
    pub notify_epoch: u32,
    /// "Daemon key changed" (6.5 item 3, 7.7): every dial to it fails
    /// until this device pairs again (pairing replaces the entry). Kept in
    /// the file so a restart of the local daemon does not forget it.
    pub key_changed: Option<KeyChanged>,
    /// The device key this daemon has registered, when it is not the
    /// device identity: the pending next key of a `devices rotate-key`
    /// that reached this daemon (7.7). `None`: the device identity.
    pub device_key: Option<KeyId>,
}

/// A "daemon key changed" mark of a known daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyChanged {
    /// The key the daemon presented, when the failure named one.
    pub presented: Option<KeyId>,
    /// When it was seen (Unix ms).
    pub at_ms: u64,
}

impl KnownDaemon {
    /// A newly paired daemon: no next key, epoch 0, no marks.
    #[must_use]
    pub fn new(key: PublicKey, name: String, role: Role) -> Self {
        Self {
            key,
            next_key: None,
            name,
            endpoints: Vec::new(),
            broker: None,
            role,
            notify_epoch: 0,
            key_changed: None,
            device_key: None,
        }
    }

    fn check(&self) -> Result<(), PairError> {
        if !is_clean(&self.name, HOST_LABEL_MAX) {
            return Err(PairError::Invalid(
                "daemon name (unclean or over 255 bytes)",
            ));
        }
        if self.endpoints.len() > KNOWN_ENDPOINTS_MAX {
            return Err(PairError::Invalid("daemon endpoints (more than 4)"));
        }
        if self.endpoints.iter().any(|e| {
            e.is_empty() || e.len() > HOST_LABEL_MAX || !e.bytes().all(|b| b.is_ascii_graphic())
        }) {
            return Err(PairError::Invalid("daemon endpoint"));
        }
        if let Some((url, _)) = &self.broker {
            check_url(url, Service::Tunnel)?;
        }
        if self.next_key.as_ref().is_some_and(|k| *k == self.key) {
            return Err(PairError::Invalid("daemon next key (equals its key)"));
        }
        Ok(())
    }
}

/// The device side's `daemons.json` (7.3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KnownDaemons {
    /// The daemons (at most [`MAX_KNOWN_DAEMONS`]).
    pub daemons: Vec<KnownDaemon>,
}

impl KnownDaemons {
    /// Loads `daemons.json` with the file discipline of 4.2. A missing
    /// file (or directory) is an empty list.
    pub fn load(path: &Path) -> Result<Self, PairError> {
        match file::read(path)? {
            None => Ok(Self::default()),
            Some(b) => Self::from_json(&b)
                .map_err(|e| PairError::Refused(format!("{}: {e}", path.display()))),
        }
    }

    /// Writes `daemons.json` atomically, 0600. Refuses a list that
    /// [`KnownDaemons::from_json`] would refuse.
    pub fn save(&self, path: &Path) -> Result<(), PairError> {
        file::write(path, &self.to_json()?)
    }

    /// Parses and checks a file body (fuzzed as `registry_file`).
    pub fn from_json(b: &[u8]) -> Result<Self, PairError> {
        if b.len() > file::FILE_MAX {
            return Err(PairError::Invalid("known daemons (larger than 256 KiB)"));
        }
        let f: KnownFile = serde_json::from_slice(b)
            .map_err(|_| PairError::Invalid("known daemons (not their JSON)"))?;
        if f.v != 1 {
            return Err(PairError::Invalid("known daemons (unknown version)"));
        }
        if f.daemons.len() > MAX_KNOWN_DAEMONS {
            return Err(PairError::Invalid("known daemons (more than 256)"));
        }
        let mut daemons = Vec::with_capacity(f.daemons.len());
        for d in &f.daemons {
            let key = key_of(&d.key, &d.key_id)?;
            daemons.push(KnownDaemon {
                key,
                next_key: d.next_key.as_deref().map(sec1).transpose()?,
                name: d.name.clone(),
                endpoints: d.endpoints.clone(),
                broker: d
                    .broker
                    .as_ref()
                    .map(|b| Ok::<_, PairError>((b.url.clone(), unhex16(&b.routing_id)?)))
                    .transpose()?,
                role: role_of(&d.role)?,
                notify_epoch: d.notify_epoch,
                key_changed: d
                    .key_changed
                    .as_ref()
                    .map(|c| {
                        Ok::<_, PairError>(KeyChanged {
                            presented: c
                                .presented_key_id
                                .as_deref()
                                .map(unhex16)
                                .transpose()?
                                .map(KeyId),
                            at_ms: c.at_ms,
                        })
                    })
                    .transpose()?,
                device_key: d
                    .device_key_id
                    .as_deref()
                    .map(unhex16)
                    .transpose()?
                    .map(KeyId),
            });
        }
        let k = Self { daemons };
        k.check()?;
        Ok(k)
    }

    /// The file body (pretty JSON); refuses a list that does not pass the
    /// checks of [`KnownDaemons::from_json`].
    pub fn to_json(&self) -> Result<Vec<u8>, PairError> {
        self.check()?;
        let f = KnownFile {
            v: 1,
            daemons: self
                .daemons
                .iter()
                .map(|d| KnownJson {
                    key: b64(&d.key.sec1()),
                    key_id: d.key.key_id().hex(),
                    next_key: d.next_key.as_ref().map(|k| b64(&k.sec1())),
                    name: d.name.clone(),
                    endpoints: d.endpoints.clone(),
                    broker: d.broker.as_ref().map(|(u, r)| BrokerJson {
                        url: u.clone(),
                        routing_id: hex(r),
                    }),
                    role: role_name(d.role).to_owned(),
                    notify_epoch: d.notify_epoch,
                    key_changed: d.key_changed.map(|c| KeyChangedJson {
                        presented_key_id: c.presented.map(|k| k.hex()),
                        at_ms: c.at_ms,
                    }),
                    device_key_id: d.device_key.map(|k| k.hex()),
                })
                .collect(),
        };
        let b = serde_json::to_vec_pretty(&f).map_err(|_| PairError::Invalid("known daemons"))?;
        if b.len() > file::FILE_MAX {
            return Err(PairError::Invalid("known daemons (larger than 256 KiB)"));
        }
        Ok(b)
    }

    fn check(&self) -> Result<(), PairError> {
        if self.daemons.len() > MAX_KNOWN_DAEMONS {
            return Err(PairError::Invalid("known daemons (more than 256)"));
        }
        for (i, d) in self.daemons.iter().enumerate() {
            d.check()?;
            let id = d.key.key_id();
            if self.daemons[..i].iter().any(|o| o.key.key_id() == id) {
                return Err(PairError::Invalid("known daemons (a daemon key twice)"));
            }
        }
        Ok(())
    }

    /// The daemon pinned by `id` (its key or its announced next key).
    #[must_use]
    pub fn lookup(&self, id: &KeyId) -> Option<&KnownDaemon> {
        self.daemons.iter().find(|d| {
            d.key.key_id() == *id || d.next_key.as_ref().is_some_and(|k| k.key_id() == *id)
        })
    }

    /// Adds `d`, or replaces the entry with the same key (pairing again);
    /// refused when the list is full or the entry would not pass the
    /// file's checks.
    pub fn upsert(&mut self, d: KnownDaemon) -> Result<(), PairError> {
        d.check()?;
        let id = d.key.key_id();
        if let Some(e) = self.daemons.iter_mut().find(|e| e.key.key_id() == id) {
            *e = d;
            return Ok(());
        }
        if self.daemons.len() >= MAX_KNOWN_DAEMONS {
            return Err(PairError::Invalid("known daemons full (256)"));
        }
        self.daemons.push(d);
        Ok(())
    }

    /// Removes the daemon whose current key has id `id`.
    pub fn remove(&mut self, id: &KeyId) -> Option<KnownDaemon> {
        let i = self.daemons.iter().position(|d| d.key.key_id() == *id)?;
        Some(self.daemons.remove(i))
    }
}

// ---------------------------------------------------------------- JSON

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistryFile {
    v: u32,
    devices: Vec<DeviceJson>,
    invitations_burned: Vec<BurnedJson>,
    routing_id: Option<String>,
    denied_tickets: Vec<DeniedJson>,
    daemon_rotation: Option<RotationJson>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceJson {
    key: String,
    key_id: String,
    name: String,
    platform: String,
    role: String,
    added_by: String,
    added_ms: u64,
    expires_ms: Option<u64>,
    last_seen_ms: Option<u64>,
    install_id: String,
    notify_epoch: u32,
    epoch_started_ms: u64,
    push: Option<PushJson>,
    next_key: Option<String>,
    // Added in Phase 7; absent in older files and while acknowledged.
    #[serde(default, skip_serializing_if = "is_false")]
    epoch_unacked: bool,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's signature
fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PushJson {
    push_id: String,
    relay_url: String,
    enabled: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BurnedJson {
    id: String,
    at_ms: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeniedJson {
    tid: String,
    exp_ms: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RotationJson {
    next_key_id: String,
    announced_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    acked: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KnownFile {
    v: u32,
    daemons: Vec<KnownJson>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KnownJson {
    key: String,
    key_id: String,
    next_key: Option<String>,
    name: String,
    endpoints: Vec<String>,
    broker: Option<BrokerJson>,
    role: String,
    notify_epoch: u32,
    // Added after Phase 6; absent in older files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_changed: Option<KeyChangedJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_key_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyChangedJson {
    presented_key_id: Option<String>,
    at_ms: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BrokerJson {
    url: String,
    routing_id: String,
}

impl DeviceJson {
    fn of(d: &DeviceEntry) -> Self {
        Self {
            key: b64(&d.key.sec1()),
            key_id: d.key_id().hex(),
            name: d.name.clone(),
            platform: platform_name(d.platform).to_owned(),
            role: role_name(d.role).to_owned(),
            added_by: d.added_by.clone(),
            added_ms: d.added_ms,
            expires_ms: d.expires_ms,
            last_seen_ms: d.last_seen_ms,
            install_id: hex(&d.install_id),
            notify_epoch: d.notify_epoch,
            epoch_started_ms: d.epoch_started_ms,
            push: d.push.as_ref().map(|p| PushJson {
                push_id: hex(&p.push_id),
                relay_url: p.relay_url.clone(),
                enabled: p.enabled,
            }),
            next_key: d.next_key.as_ref().map(|k| b64(&k.sec1())),
            epoch_unacked: d.epoch_unacked,
        }
    }

    fn to_entry(&self) -> Result<DeviceEntry, PairError> {
        Ok(DeviceEntry {
            key: key_of(&self.key, &self.key_id)?,
            name: self.name.clone(),
            platform: platform_of(&self.platform)?,
            role: role_of(&self.role)?,
            added_by: self.added_by.clone(),
            added_ms: self.added_ms,
            expires_ms: self.expires_ms,
            last_seen_ms: self.last_seen_ms,
            install_id: unhex16(&self.install_id)?,
            notify_epoch: self.notify_epoch,
            epoch_started_ms: self.epoch_started_ms,
            epoch_unacked: self.epoch_unacked,
            push: self
                .push
                .as_ref()
                .map(|p| {
                    Ok::<_, PairError>(PushEntry {
                        push_id: unhex16(&p.push_id)?,
                        relay_url: p.relay_url.clone(),
                        enabled: p.enabled,
                    })
                })
                .transpose()?,
            next_key: self.next_key.as_deref().map(sec1).transpose()?,
        })
    }
}

// ---------------------------------------------------------------- fields

fn is_hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn hex(b: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for &x in b {
        s.push(char::from(DIGITS[usize::from(x >> 4)]));
        s.push(char::from(DIGITS[usize::from(x & 15)]));
    }
    s
}

/// 32 lowercase hex digits to 16 bytes.
fn unhex16(s: &str) -> Result<[u8; 16], PairError> {
    if !is_hex(s, 32) {
        return Err(PairError::Invalid("hex id (32 lowercase digits)"));
    }
    let d = |c: u8| {
        if c.is_ascii_digit() {
            c - b'0'
        } else {
            c - b'a' + 10
        }
    };
    let b = s.as_bytes();
    let mut out = [0u8; 16];
    for (i, o) in out.iter_mut().enumerate() {
        *o = d(b[2 * i]) << 4 | d(b[2 * i + 1]);
    }
    Ok(out)
}

fn b64(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

/// A base64url (no padding) SEC1 point on P-256.
fn sec1(s: &str) -> Result<PublicKey, PairError> {
    // 65 bytes are 87 characters.
    if s.len() != SEC1_LEN.div_ceil(3) * 4 - 1 {
        return Err(PairError::Invalid("public key (length)"));
    }
    let b = URL_SAFE_NO_PAD
        .decode(s)
        .map_err(|_| PairError::Invalid("public key (base64url)"))?;
    PublicKey::from_sec1(&b).map_err(|_| PairError::Invalid("public key (not a P-256 point)"))
}

/// A key and its recorded id, which must match.
fn key_of(key: &str, key_id: &str) -> Result<PublicKey, PairError> {
    let k = sec1(key)?;
    if KeyId(unhex16(key_id)?) != k.key_id() {
        return Err(PairError::Invalid("key id (does not match the key)"));
    }
    Ok(k)
}

fn check_url(u: &str, kind: Service) -> Result<(), PairError> {
    if u.len() > URL_MAX {
        return Err(PairError::Invalid("service URL (too long)"));
    }
    match ServiceUrl::parse_with(u, kind, true) {
        Ok(p) if p.credential().is_none() => Ok(()),
        Ok(_) => Err(PairError::Invalid("service URL (carries a credential)")),
        Err(_) => Err(PairError::Invalid("service URL")),
    }
}

pub(crate) fn role_name(r: Role) -> &'static str {
    match r {
        Role::ReadOnly => "read-only",
        Role::ReadWrite => "read-write",
        Role::Admin => "admin",
    }
}

fn role_of(s: &str) -> Result<Role, PairError> {
    Ok(match s {
        "read-only" => Role::ReadOnly,
        "read-write" => Role::ReadWrite,
        "admin" => Role::Admin,
        _ => return Err(PairError::Invalid("role")),
    })
}

fn platform_name(p: Platform) -> &'static str {
    match p {
        Platform::Linux => "linux",
        Platform::Windows => "windows",
        Platform::Macos => "macos",
        Platform::Ios => "ios",
        Platform::Android => "android",
        Platform::Other => "other",
    }
}

fn platform_of(s: &str) -> Result<Platform, PairError> {
    Ok(match s {
        "linux" => Platform::Linux,
        "windows" => Platform::Windows,
        "macos" => Platform::Macos,
        "ios" => Platform::Ios,
        "android" => Platform::Android,
        "other" => Platform::Other,
        _ => return Err(PairError::Invalid("platform")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_crypto::Identity;

    pub(crate) fn entry() -> DeviceEntry {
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
            epoch_unacked: false,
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

    /// Supporter-services 10.2 as amended in Phase 7: an unacknowledged
    /// epoch is written (and seals with the previous epoch); an
    /// acknowledged one leaves the file as the earlier format wrote it.
    #[test]
    fn an_unacknowledged_epoch_is_kept_in_the_file_only_while_set() {
        let mut r = Registry::default();
        let mut e = entry();
        e.notify_epoch = 3;
        r.add(e.clone()).unwrap();
        let plain = r.to_json().unwrap();
        assert!(!String::from_utf8_lossy(&plain).contains("epoch_unacked"));
        assert_eq!(e.sealing_epoch(), 3);
        r.devices[0].epoch_unacked = true;
        let b = r.to_json().unwrap();
        assert!(String::from_utf8_lossy(&b).contains("\"epoch_unacked\": true"));
        let back = Registry::from_json(&b).unwrap();
        assert!(back.devices[0].epoch_unacked);
        assert_eq!(back.devices[0].sealing_epoch(), 2);
        assert!(!Registry::from_json(&plain).unwrap().devices[0].epoch_unacked);
        // Epoch 1 has no previous epoch: it seals itself.
        e.notify_epoch = 1;
        e.epoch_unacked = true;
        assert_eq!(e.sealing_epoch(), 1);
    }

    #[test]
    fn add_refuses_what_the_file_refuses() {
        let mut r = Registry::default();
        let mut e = entry();
        e.name = "a\u{202e}b".into();
        assert!(r.add(e).is_err());
        let mut e = entry();
        e.name = "x".repeat(65);
        assert!(r.add(e).is_err());
        let mut e = entry();
        e.added_by = "someone".into();
        assert!(r.add(e).is_err());
        let mut e = entry();
        e.push = Some(PushEntry {
            push_id: [1; 16],
            relay_url: "https://key@relay.example".into(),
            enabled: true,
        });
        assert!(r.add(e).is_err());
        assert!(r.devices.is_empty());
    }

    #[test]
    fn rotation_burn_and_deny() {
        let mut r = Registry::default();
        let e = entry();
        let old = e.key_id();
        r.add(e).unwrap();
        let new = Identity::generate().unwrap().public();
        r.rotate_key(&old, new.clone()).unwrap();
        assert!(r.lookup(&old).is_none());
        assert!(r.lookup(&new.key_id()).is_some());
        assert!(
            r.rotate_key(&old, Identity::generate().unwrap().public())
                .is_err()
        );

        let id = |i: usize| {
            let mut b = [0u8; 16];
            b[0] = (i % 256) as u8;
            b[1] = (i / 256) as u8;
            b
        };
        // The 256 bound: the oldest go first.
        for i in 0..=BURNED_MAX {
            r.burn(id(i), 1_000 + i as u64);
        }
        assert_eq!(r.invitations_burned.len(), BURNED_MAX);
        assert_eq!(r.invitations_burned[0].id, id(1));
        assert!(!r.is_burned(&id(0)));
        assert!(r.is_burned(&id(BURNED_MAX)));
        // Burning again keeps one entry.
        r.burn(id(BURNED_MAX), 2_000);
        assert_eq!(r.invitations_burned.len(), BURNED_MAX);
        // The day rule: everything older than a day goes at the next burn.
        r.burn(id(999), 1_000 + BURNED_MAX as u64 + BURNED_KEEP_MS);
        assert_eq!(r.invitations_burned.len(), 2);
        assert!(r.is_burned(&id(999)) && r.is_burned(&id(BURNED_MAX)));
        r.prune_burned(u64::MAX);
        assert!(r.invitations_burned.is_empty());
        // A burst within the day still ends at 256.
        for i in 0..1000 {
            r.burn(id(i), 5_000);
        }
        assert_eq!(r.invitations_burned.len(), BURNED_MAX);
        assert!(r.is_burned(&id(999)) && !r.is_burned(&id(0)));

        for i in 0..DENIED_MAX {
            r.deny_ticket(
                [
                    (i % 256) as u8,
                    (i / 256) as u8,
                    1,
                    1,
                    1,
                    1,
                    1,
                    1,
                    1,
                    1,
                    1,
                    1,
                    1,
                    1,
                    1,
                    1,
                ],
                10,
                0,
            )
            .unwrap();
        }
        assert!(r.deny_ticket([9; 16], 10, 0).is_err());
        // Expired entries make room.
        r.deny_ticket([9; 16], 20, 10).unwrap();
        assert_eq!(r.denied_tickets, vec![([9; 16], 20)]);
    }

    #[test]
    fn known_daemons_operations() {
        let mut k = KnownDaemons::default();
        let key = Identity::generate().unwrap().public();
        let next = Identity::generate().unwrap().public();
        let d = KnownDaemon {
            key: key.clone(),
            next_key: Some(next.clone()),
            name: "build box".into(),
            endpoints: vec!["100.64.0.7:7420".into()],
            broker: None,
            role: Role::ReadWrite,
            notify_epoch: 1,
            key_changed: None,
            device_key: None,
        };
        k.upsert(d.clone()).unwrap();
        assert_eq!(k.lookup(&key.key_id()), Some(&d));
        assert_eq!(k.lookup(&next.key_id()), Some(&d));
        let mut d2 = d.clone();
        d2.notify_epoch = 2;
        k.upsert(d2).unwrap();
        assert_eq!(k.daemons.len(), 1);
        assert_eq!(k.daemons[0].notify_epoch, 2);
        let mut bad = d.clone();
        bad.endpoints = vec!["a b".into()];
        assert!(k.upsert(bad).is_err());
        assert!(k.remove(&key.key_id()).is_some());
        assert!(k.daemons.is_empty());
    }

    #[test]
    fn known_daemon_marks_round_trip_and_old_files_stay_valid() {
        let key = Identity::generate().unwrap().public();
        let mut d = KnownDaemon::new(key.clone(), "box".into(), Role::Admin);
        // A file written before the marks existed has neither field.
        let old = KnownDaemons {
            daemons: vec![d.clone()],
        }
        .to_json()
        .unwrap();
        let text = String::from_utf8(old.clone()).unwrap();
        assert!(!text.contains("key_changed") && !text.contains("device_key_id"));
        assert_eq!(KnownDaemons::from_json(&old).unwrap().daemons[0], d);
        d.key_changed = Some(KeyChanged {
            presented: Some(KeyId([7; 16])),
            at_ms: 5,
        });
        d.device_key = Some(KeyId([8; 16]));
        let k = KnownDaemons { daemons: vec![d] };
        let b = k.to_json().unwrap();
        assert_eq!(KnownDaemons::from_json(&b).unwrap(), k);
        // An unknown key in the mark is refused like any other.
        let bad = String::from_utf8(b)
            .unwrap()
            .replace("\"at_ms\": 5", "\"at_ms\": 5, \"x\": 1");
        assert!(KnownDaemons::from_json(bad.as_bytes()).is_err());
    }
}
