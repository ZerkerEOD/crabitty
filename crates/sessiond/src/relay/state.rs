//! The relay state file `<state>/sessiond/relay.json` (spec 18.1: relay
//! URL, enrolment, last seq, watches; never a key): written atomically with
//! mode 0600, read without following links and only when it is ours and
//! private (`persist::read_private`), parsed as untrusted (a planted or
//! damaged file is refused, never repaired or overwritten, and the relay
//! agent then stays off: losing the seq counter would lock the key out of
//! its relay, spec 15.3).
//!
//! The persistent [`StateSeqStore`] keeps each key's seq here. It reserves
//! counters in blocks: the stored value is always at least every seq ever
//! sent, so a restart starts above all of them, and the file is written
//! once per [`SEQ_BLOCK`] requests instead of once per request.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use hermitty_crypto::KeyId;
use serde::{Deserialize, Serialize};

/// File name inside `<state>/sessiond/`.
pub const STATE_FILE: &str = "relay.json";
/// Largest state file read back.
pub const STATE_MAX: usize = 256 << 10;
/// Seqs reserved per write of the state file.
pub const SEQ_BLOCK: u64 = 32;
/// Most watches granted (the relay's limit per daemon, 15.5).
pub const MAX_GRANTS: usize = 64;
/// Most watches held as a watcher (`RelayStatusReply.watching`).
pub const MAX_HELD: usize = 256;

/// This daemon's enrolment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enrollment {
    /// The relay's origin (`scheme://host[:port]`).
    pub url: String,
    /// The daemon key's id (32 lowercase hex digits).
    pub key_id: String,
    /// Heartbeat interval the relay accepted.
    pub interval_s: u64,
    /// Deadline the relay accepted.
    pub deadline_s: u64,
}

/// A watch this daemon granted (as the watched host).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    /// Handle (32 lowercase hex digits).
    pub handle: String,
    /// The watcher's device key (base64url SEC1 point).
    pub device: String,
    /// The watcher's label (sanitised, at most 64 bytes).
    pub watcher_label: String,
    /// The host label sealed into the notices.
    pub label: String,
    /// The host tags sealed into the notices.
    pub tags: Vec<String>,
    /// When it was granted (ms).
    pub created_ms: u64,
    /// Supporter-services 10.4: the relay also pushes this watch's notices
    /// to the device (`WatchPaired { push: true }`); kept so that a re-seal
    /// registers the watch again with it. Absent in files without it
    /// (false) and not written when false, so such a file is the Phase 5
    /// one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub push: bool,
}

/// A watch this daemon holds (as a watcher).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Held {
    /// Handle (32 lowercase hex digits).
    pub handle: String,
    /// The watched host's id.
    pub host_id: String,
    /// The watched host's label at grant time.
    pub host_label: String,
    /// The relay's origin, as the user confirmed it.
    pub relay: String,
    /// The watched host's deadline.
    pub deadline_s: u32,
    /// When it was installed (ms).
    pub created_ms: u64,
}

/// The whole file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayState {
    /// Format version (1).
    pub v: u32,
    /// The identity key's id, once it was loaded or created (public; read
    /// at start instead of the key store, which could block, 18.3).
    #[serde(default)]
    pub key_id: Option<String>,
    /// The enrolment, if any.
    #[serde(default)]
    pub enrollment: Option<Enrollment>,
    /// Each key's reserved seq high-water mark (key id hex → seq).
    #[serde(default)]
    pub seq: BTreeMap<String, u64>,
    /// Watches granted.
    #[serde(default)]
    pub grants: Vec<Grant>,
    /// Watches held.
    #[serde(default)]
    pub held: Vec<Held>,
}

fn is_hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

impl RelayState {
    /// Parses and checks a file's bytes: version 1, known fields only,
    /// handles and ids in their canonical hex, origins that parse, at most
    /// [`MAX_GRANTS`] and [`MAX_HELD`] entries.
    ///
    /// # Errors
    /// What is wrong, without the file's text.
    pub fn parse(b: &[u8]) -> Result<Self, &'static str> {
        let s: Self = serde_json::from_slice(b).map_err(|_| "not a relay state file")?;
        if s.v != 1 {
            return Err("unknown relay state version");
        }
        if s.key_id.as_deref().is_some_and(|k| !is_hex(k, 32)) {
            return Err("bad key id");
        }
        if let Some(e) = &s.enrollment
            && (!is_hex(&e.key_id, 32) || hermitty_relay_client::RelayUrl::parse(&e.url).is_err())
        {
            return Err("bad enrolment");
        }
        if s.seq.keys().any(|k| !is_hex(k, 32)) {
            return Err("bad seq entry");
        }
        if s.grants.len() > MAX_GRANTS || s.held.len() > MAX_HELD {
            return Err("too many watches");
        }
        if s.grants.iter().any(|g| !is_hex(&g.handle, 32)) {
            return Err("bad grant");
        }
        if s.held.iter().any(|h| {
            !is_hex(&h.handle, 32)
                || !is_hex(&h.host_id, 16)
                || hermitty_relay_client::RelayUrl::parse(&h.relay).is_err()
        }) {
            return Err("bad held watch");
        }
        Ok(s)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The state file and its in-memory copy. Every change is written before
/// the call returns.
#[derive(Debug)]
pub struct StateFile {
    dir: PathBuf,
    state: Mutex<RelayState>,
}

impl StateFile {
    /// Opens `<dir>/relay.json` (an absent file is an empty state).
    ///
    /// # Errors
    /// The file exists but is unsafe (a link, another owner, loose
    /// permissions), too large or malformed.
    pub fn open(dir: &Path) -> Result<Arc<Self>, String> {
        let path = dir.join(STATE_FILE);
        let state = match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => RelayState {
                v: 1,
                ..RelayState::default()
            },
            _ => {
                let b = crate::persist::read_private(&path, STATE_MAX)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                RelayState::parse(&b).map_err(|e| format!("{}: {e}", path.display()))?
            }
        };
        Ok(Arc::new(Self {
            dir: dir.to_path_buf(),
            state: Mutex::new(state),
        }))
    }

    /// A copy of the state.
    #[must_use]
    pub fn get(&self) -> RelayState {
        lock(&self.state).clone()
    }

    /// Changes the state and writes it; on a failed write the change is
    /// undone and the error returned.
    ///
    /// # Errors
    /// The file could not be written.
    pub fn update<R>(&self, f: impl FnOnce(&mut RelayState) -> R) -> Result<R, String> {
        let mut g = lock(&self.state);
        let before = g.clone();
        let r = f(&mut g);
        if *g == before {
            return Ok(r);
        }
        if let Err(e) = self.write(&g) {
            *g = before;
            return Err(e);
        }
        Ok(r)
    }

    fn write(&self, s: &RelayState) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        crate::persist::write_atomic(&self.dir, STATE_FILE, &bytes).map_err(|e| e.to_string())
    }
}

/// The identity key id recorded in `<state_dir>/sessiond/relay.json`, if
/// any: a file read, never the key store, so the daemon's start never
/// waits for a locked keyring (18.3). A missing, unsafe or malformed file
/// gives `None`.
#[must_use]
pub fn cached_key_id(sessiond_dir: &Path) -> Option<[u8; 16]> {
    let path = sessiond_dir.join(STATE_FILE);
    let b = crate::persist::read_private(&path, STATE_MAX).ok()?;
    let s = RelayState::parse(&b).ok()?;
    hermitty_relay_client::encoding::hex_decode::<16>(s.key_id.as_deref()?)
}

/// [`hermitty_relay_client::SeqStore`] over the state file.
#[derive(Debug)]
pub struct StateSeqStore(pub Arc<StateFile>);

impl hermitty_relay_client::SeqStore for StateSeqStore {
    fn load(&self, key: &KeyId) -> Result<u64, String> {
        Ok(self.0.get().seq.get(&key.hex()).copied().unwrap_or(0))
    }

    fn store(&self, key: &KeyId, seq: u64) -> Result<(), String> {
        let k = key.hex();
        self.0.update(|s| {
            let high = s.seq.get(&k).copied().unwrap_or(0);
            if seq > high {
                s.seq.insert(k, seq.saturating_add(SEQ_BLOCK - 1));
            }
        })
    }
}
