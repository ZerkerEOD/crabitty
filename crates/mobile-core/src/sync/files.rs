//! The theme-sync module's own files, with the Phase 6 file discipline in
//! the small form a phone needs (mobile spec 6.3): a file is read only if
//! it is a regular file (not a link) under its size cap, written to a new
//! file in the same directory (mode 0600 on Unix), synced and renamed over
//! the target; a damaged file is refused and never repaired.
//!
//! - `<state>/mobile/theme-sync.json`: the sync service URL (without
//!   credential), the `[theme]` choice and font size read from the synced
//!   `config`, the synced theme files, the last round and its error.
//! - `<state>/device/sync-seq.json`: the sync requests' sequence numbers
//!   per device key (the server counts one seq per key across every
//!   route, and a refused request still consumes its number).
//! - `<state>/mobile/themes/<file>`: the synced theme files.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use hermitty_crypto::KeyId;
use hermitty_relay_client::SeqStore;
use serde::{Deserialize, Serialize};

/// Largest `theme-sync.json`.
const STATE_MAX: usize = 64 << 10;
/// Largest `sync-seq.json`.
const SEQ_MAX: usize = 16 << 10;
/// Seq numbers reserved per write (most requests write nothing).
pub(crate) const SEQ_BLOCK: u64 = 64;
/// Most device keys remembered in `sync-seq.json`.
const MAX_SEQ_KEYS: usize = 16;

/// Reads a file of at most `max` bytes: `None` when absent; an error when
/// it is a link, not a regular file, or too large.
pub(crate) fn read_capped(path: &Path, max: usize) -> io::Result<Option<Vec<u8>>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    if meta.len() > max as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too large"));
    }
    let mut f = File::open(path)?;
    let mut out = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    io::Read::take(&mut f, max as u64 + 1).read_to_end(&mut out)?;
    if out.len() > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too large"));
    }
    Ok(Some(out))
}

/// Creates `dir` (0700 on Unix) if absent; refuses a link or a file.
pub(crate) fn ensure_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_dir() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a directory",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut b = fs::DirBuilder::new();
            b.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                b.mode(0o700);
            }
            b.create(dir)
        }
        Err(e) => Err(e),
    }
}

/// Writes `bytes` to `path` atomically (a new 0600 file beside it, synced,
/// renamed over it).
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no directory"))?;
    ensure_dir(dir)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let nonce: [u8; 8] =
        hermitty_crypto::random().map_err(|_| io::Error::other("no random source"))?;
    let tmp = dir.join(format!(
        ".{name}.{}.tmp",
        hermitty_relay_client::encoding::hex_encode(&nonce)
    ));
    let mut o = OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        o.mode(0o600);
    }
    let r = (|| {
        let mut f = o.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

/// Removes a file; absent is fine.
pub(crate) fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// ------------------------------------------------------- theme-sync.json

/// `theme-sync.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModuleState {
    /// Format version (1).
    pub v: u32,
    /// The sync service URL without credential (from the join URI or the
    /// settings).
    pub url: Option<String>,
    /// The synced `config`'s theme (`theme = "name"`, or the dark one of a
    /// pair).
    pub theme: Option<String>,
    /// The light theme of a pair.
    pub theme_light: Option<String>,
    /// The synced `config`'s `[font] size`.
    pub font_size: Option<f32>,
    /// Synced theme files (file names in `themes/`), sorted.
    pub themes: Vec<String>,
    /// The last successful round (ms).
    pub last_round_ms: Option<u64>,
    /// The last round's error (a fixed text).
    pub error: Option<String>,
}

impl ModuleState {
    pub(crate) fn fresh() -> Self {
        Self {
            v: 1,
            ..Self::default()
        }
    }

    /// Loads the file; `Ok(None)` when absent, `Err` when damaged.
    pub(crate) fn load(path: &Path) -> Result<Option<Self>, String> {
        let Some(b) = read_capped(path, STATE_MAX).map_err(|e| format!("theme sync state: {e}"))?
        else {
            return Ok(None);
        };
        let s: Self = serde_json::from_slice(&b)
            .map_err(|_| "theme sync state: damaged (not repaired)".to_owned())?;
        if s.v != 1 || s.themes.len() > hermitty_sync::MAX_THEME_FILES {
            return Err("theme sync state: damaged (not repaired)".into());
        }
        Ok(Some(s))
    }

    pub(crate) fn save(&self, path: &Path) -> Result<(), String> {
        let mut b = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        b.push(b'\n');
        if b.len() > STATE_MAX {
            return Err("theme sync state: too large".into());
        }
        write_atomic(path, &b).map_err(|e| format!("theme sync state: {e}"))
    }
}

// ---------------------------------------------------------- sync-seq.json

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeqFile {
    v: u32,
    /// Key id (32 hex) → the highest seq reserved.
    seq: BTreeMap<String, u64>,
}

/// A [`SeqStore`] over `sync-seq.json`, reserving [`SEQ_BLOCK`] numbers per
/// write.
pub(crate) struct FileSeqStore {
    path: PathBuf,
    /// Per key: (last used, highest reserved on disk).
    cache: Mutex<BTreeMap<KeyId, (u64, u64)>>,
}

impl FileSeqStore {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            cache: Mutex::new(BTreeMap::new()),
        }
    }

    fn read(&self) -> Result<SeqFile, String> {
        match read_capped(&self.path, SEQ_MAX).map_err(|e| format!("sync seq file: {e}"))? {
            None => Ok(SeqFile {
                v: 1,
                ..SeqFile::default()
            }),
            Some(b) => {
                let f: SeqFile = serde_json::from_slice(&b)
                    .map_err(|_| "sync seq file: damaged (not repaired)".to_owned())?;
                if f.v != 1 {
                    return Err("sync seq file: damaged (not repaired)".into());
                }
                Ok(f)
            }
        }
    }
}

impl SeqStore for FileSeqStore {
    fn load(&self, key: &KeyId) -> Result<u64, String> {
        let mut c = self.cache.lock().map_err(|_| "seq store poisoned")?;
        if let Some((used, _)) = c.get(key) {
            return Ok(*used);
        }
        let reserved = self.read()?.seq.get(&key.hex()).copied().unwrap_or(0);
        // Numbers reserved but perhaps unused before a restart are skipped:
        // the counter only grows.
        c.insert(*key, (reserved, reserved));
        Ok(reserved)
    }

    fn store(&self, key: &KeyId, seq: u64) -> Result<(), String> {
        let mut c = self.cache.lock().map_err(|_| "seq store poisoned")?;
        let reserved = c.get(key).map_or(0, |(_, r)| *r);
        if seq > reserved {
            let mut f = self.read()?;
            let top = seq.saturating_add(SEQ_BLOCK);
            f.seq.insert(key.hex(), top);
            while f.seq.len() > MAX_SEQ_KEYS {
                let Some(k) = f.seq.keys().find(|k| **k != key.hex()).cloned() else {
                    break;
                };
                f.seq.remove(&k);
            }
            let mut b = serde_json::to_vec(&f).map_err(|e| e.to_string())?;
            b.push(b'\n');
            write_atomic(&self.path, &b).map_err(|e| format!("sync seq file: {e}"))?;
            c.insert(*key, (seq, top));
        } else {
            c.insert(*key, (seq, reserved));
        }
        Ok(())
    }
}
