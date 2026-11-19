//! The sync requests' sequence numbers, persisted (supporter-services 11.4
//! as amended at J1: the sync server tracks one seq per key id across
//! every route and a refused request still consumes its seq, so a counter
//! that went back after a restart would be refused as `replay` until it
//! caught up). `<state>/device/sync-seq.json`, 0600, written atomically;
//! a block of [`SEQ_BLOCK`] numbers is reserved per write, so most
//! requests write nothing. A damaged file is refused (never repaired) and
//! turns sync off, as every Phase 6 state file (spec 17).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use crabitty_crypto::KeyId;
use crabitty_relay_client::SeqStore;
use serde::{Deserialize, Serialize};

/// The file name inside `<state>/device`.
pub const SEQ_FILE: &str = "sync-seq.json";
/// Numbers reserved per write.
pub const SEQ_BLOCK: u64 = 64;
/// Largest file read.
const MAX_FILE: usize = 16 << 10;
/// Most keys kept (a device rotates its key rarely).
const MAX_KEYS: usize = 64;

#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SeqFile {
    v: u32,
    /// Key id (32 hex) → the highest seq reserved.
    seq: BTreeMap<String, u64>,
}

/// A [`SeqStore`] over `<dir>/sync-seq.json`.
pub struct FileSeqStore {
    dir: PathBuf,
    cache: Mutex<Option<SeqFile>>,
}

impl std::fmt::Debug for FileSeqStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileSeqStore")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl FileSeqStore {
    /// The store in `dir` (created 0700 on the first write).
    #[must_use]
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            cache: Mutex::new(None),
        }
    }

    /// Reads the file (or the cached copy); a missing file is empty.
    fn current(&self, cache: &mut Option<SeqFile>) -> Result<SeqFile, String> {
        if let Some(c) = cache {
            return Ok(c.clone());
        }
        let path = self.dir.join(SEQ_FILE);
        let absent = matches!(
            std::fs::symlink_metadata(&path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound
        );
        let f = if absent {
            SeqFile {
                v: 1,
                seq: BTreeMap::new(),
            }
        } else {
            let b = crate::persist::read_private(&path, MAX_FILE).map_err(|e| e.to_string())?;
            let f: SeqFile = serde_json::from_slice(&b)
                .map_err(|_| format!("{}: damaged (refused)", path.display()))?;
            if f.v != 1 || f.seq.len() > MAX_KEYS {
                return Err(format!("{}: damaged (refused)", path.display()));
            }
            f
        };
        *cache = Some(f.clone());
        Ok(f)
    }
}

impl SeqStore for FileSeqStore {
    fn load(&self, key: &KeyId) -> Result<u64, String> {
        let mut c = self.cache.lock().map_err(|_| "seq store poisoned")?;
        Ok(self
            .current(&mut c)?
            .seq
            .get(&key.hex())
            .copied()
            .unwrap_or(0))
    }

    fn store(&self, key: &KeyId, seq: u64) -> Result<(), String> {
        let mut c = self.cache.lock().map_err(|_| "seq store poisoned")?;
        let mut f = self.current(&mut c)?;
        let k = key.hex();
        let high = f.seq.get(&k).copied().unwrap_or(0);
        if seq <= high {
            return Ok(());
        }
        f.seq.insert(k, seq.saturating_add(SEQ_BLOCK - 1));
        while f.seq.len() > MAX_KEYS {
            // The smallest counters belong to keys long unused.
            let Some(oldest) = f
                .seq
                .iter()
                .filter(|(n, _)| **n != key.hex())
                .min_by_key(|(_, v)| **v)
                .map(|(n, _)| n.clone())
            else {
                break;
            };
            f.seq.remove(&oldest);
        }
        let bytes = serde_json::to_vec(&f).map_err(|e| e.to_string())?;
        crate::persist::ensure_private_dir(&self.dir).map_err(|e| e.to_string())?;
        crate::persist::write_atomic(&self.dir, SEQ_FILE, &bytes).map_err(|e| e.to_string())?;
        *c = Some(f);
        Ok(())
    }
}
