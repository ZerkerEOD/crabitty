//! `<state>/device/sync.json` (spec 11.2): `ns`, the epoch and per blob the
//! logical name, id, highest version seen and the hashes of what was last
//! applied and uploaded; the file discipline of 4.2 (the Phase 5 rules of
//! `remote-sessions.md` 18.1, as the pairing crate's state files follow
//! them):
//!
//! - The directory must be a directory, not a symbolic link, ours, and not
//!   writable by group or others; a missing one is created 0700. Existing
//!   directories are checked, never repaired.
//! - The file is opened without following a symbolic link and without
//!   blocking on a planted FIFO, and must then be a regular file owned by
//!   us, with one link, no group or other permission bits, and at most
//!   [`STATE_FILE_MAX`] bytes.
//! - Writes go to a new file (`create_new`, mode 0600) in the same
//!   directory, synced, renamed over the target, then the directory is
//!   synced.
//! - The JSON is strict: exactly the fields below, no duplicates, lowercase
//!   hex, canonical integers. A damaged or refused file is reported and
//!   never repaired (the caller turns sync off and says why).
//!
//! ```text
//! { "v": 1, "ns": <32 hex>, "epoch": u32,
//!   "blobs": [ { "name": <logical name>, "id": <32 hex>, "version": u64,
//!                "applied": <64 hex> | null, "uploaded": <64 hex> | null } ] }
//! ```
//!
//! `version` is the highest version seen of the blob (the rollback floor,
//! 11.1); `applied` is SHA-256 of the plaintext of the version this device
//! and the server last shared (applied from the server, or uploaded by this
//! device), the base of the conflict rules ([`crate::plan`]); `uploaded` is
//! SHA-256 of the plaintext this device last uploaded. Ownership and modes
//! are Unix checks; on Windows the link refusal and the regular-file check
//! apply (type-checked only).

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::Path;

use hermitty_relay_client::answers::json_shape_ok;
use hermitty_relay_client::encoding::{hex_decode, hex_encode};
use serde::{Deserialize, Serialize};

use crate::client::{MAX_LIST_ENTRIES, MAX_VERSION, RESERVED_NS};
use crate::{Logical, SyncError, SyncKey, blob_id};

/// The largest `sync.json` read or written (4.2: 256 KiB).
pub const STATE_FILE_MAX: usize = 256 << 10;
/// Most blob records (the server's technical cap of live blobs).
pub const MAX_RECORDS: usize = MAX_LIST_ENTRIES;

/// One blob's record (11.2).
#[derive(Clone, PartialEq, Eq)]
pub struct BlobRecord {
    /// Its logical name (a valid [`Logical`]).
    pub logical: String,
    /// Its blob id.
    pub id: [u8; 16],
    /// The highest version seen.
    pub version: u64,
    /// SHA-256 of the plaintext both sides last shared, if any.
    pub applied: Option<[u8; 32]>,
    /// SHA-256 of the plaintext this device last uploaded, if any.
    pub uploaded: Option<[u8; 32]>,
}

impl std::fmt::Debug for BlobRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlobRecord")
            .field("logical", &self.logical)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// The device's sync state. `Debug` shows neither the namespace id nor
/// any hash.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SyncState {
    /// The namespace id.
    pub ns: [u8; 16],
    /// The current key epoch.
    pub epoch: u32,
    /// The blob records, in the order kept in the file.
    pub blobs: Vec<BlobRecord>,
}

impl std::fmt::Debug for SyncState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncState")
            .field("epoch", &self.epoch)
            .field("blobs", &self.blobs)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileJson {
    v: u32,
    ns: String,
    epoch: u32,
    blobs: Vec<RecordJson>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordJson {
    name: String,
    id: String,
    version: u64,
    applied: Option<String>,
    uploaded: Option<String>,
}

fn hash_field(h: Option<&String>) -> Result<Option<[u8; 32]>, SyncError> {
    h.map(|s| hex_decode::<32>(s).ok_or(SyncError::Invalid("sync state (hash)")))
        .transpose()
}

impl SyncState {
    /// A fresh state for a key (no blobs yet).
    #[must_use]
    pub fn for_key(k: &SyncKey) -> Self {
        Self {
            ns: k.ns,
            epoch: k.epoch,
            blobs: Vec::new(),
        }
    }

    /// Parses `sync.json` (strict; see the module documentation).
    pub fn from_json(b: &[u8]) -> Result<Self, SyncError> {
        if b.len() > STATE_FILE_MAX {
            return Err(SyncError::Invalid("sync state (over 256 KiB)"));
        }
        if !json_shape_ok(b, 3) {
            return Err(SyncError::Invalid("sync state (JSON structure)"));
        }
        let f: FileJson =
            serde_json::from_slice(b).map_err(|_| SyncError::Invalid("sync state (JSON)"))?;
        if f.v != 1 {
            return Err(SyncError::Invalid("sync state (version)"));
        }
        let ns = hex_decode::<16>(&f.ns).ok_or(SyncError::Invalid("sync state (namespace)"))?;
        if ns == RESERVED_NS {
            return Err(SyncError::Invalid("sync state (namespace)"));
        }
        if f.blobs.len() > MAX_RECORDS {
            return Err(SyncError::Invalid("sync state (too many blobs)"));
        }
        let mut blobs: Vec<BlobRecord> = Vec::with_capacity(f.blobs.len());
        for r in &f.blobs {
            Logical::parse(&r.name).map_err(|_| SyncError::Invalid("sync state (name)"))?;
            let id = hex_decode::<16>(&r.id).ok_or(SyncError::Invalid("sync state (blob id)"))?;
            if r.version > MAX_VERSION {
                return Err(SyncError::Invalid("sync state (version)"));
            }
            if blobs.iter().any(|b| b.logical == r.name || b.id == id) {
                return Err(SyncError::Invalid("sync state (repeated blob)"));
            }
            blobs.push(BlobRecord {
                logical: r.name.clone(),
                id,
                version: r.version,
                applied: hash_field(r.applied.as_ref())?,
                uploaded: hash_field(r.uploaded.as_ref())?,
            });
        }
        Ok(Self {
            ns,
            epoch: f.epoch,
            blobs,
        })
    }

    /// The file's bytes (the inverse of [`SyncState::from_json`]).
    pub fn to_json(&self) -> Result<Vec<u8>, SyncError> {
        if self.ns == RESERVED_NS {
            return Err(SyncError::Invalid("sync state (namespace)"));
        }
        if self.blobs.len() > MAX_RECORDS {
            return Err(SyncError::Invalid("sync state (too many blobs)"));
        }
        let f = FileJson {
            v: 1,
            ns: hex_encode(&self.ns),
            epoch: self.epoch,
            blobs: self
                .blobs
                .iter()
                .map(|b| RecordJson {
                    name: b.logical.clone(),
                    id: hex_encode(&b.id),
                    version: b.version,
                    applied: b.applied.map(|h| hex_encode(&h)),
                    uploaded: b.uploaded.map(|h| hex_encode(&h)),
                })
                .collect(),
        };
        let mut out =
            serde_json::to_vec(&f).map_err(|_| SyncError::Invalid("sync state (encoding)"))?;
        out.push(b'\n');
        // A state that does not read back is never written.
        if out.len() > STATE_FILE_MAX || Self::from_json(&out).ok().as_ref() != Some(self) {
            return Err(SyncError::Invalid("sync state (does not round-trip)"));
        }
        Ok(out)
    }

    /// Loads `sync.json`; a missing file is an error here (see
    /// [`SyncState::load_opt`]).
    pub fn load(path: &Path) -> Result<Self, SyncError> {
        Self::load_opt(path)?.ok_or(SyncError::Invalid("sync state (absent)"))
    }

    /// Loads `sync.json`, or `None` when it (or its directory) does not
    /// exist. A planted, linked, foreign, too open, oversized or damaged
    /// file is refused.
    pub fn load_opt(path: &Path) -> Result<Option<Self>, SyncError> {
        match read(path)? {
            None => Ok(None),
            Some(b) => Self::from_json(&b).map(Some),
        }
    }

    /// Writes `sync.json` atomically, 0600.
    pub fn save(&self, path: &Path) -> Result<(), SyncError> {
        write(path, &self.to_json()?)
    }

    /// The record of a logical name.
    #[must_use]
    pub fn record(&self, logical: &str) -> Option<&BlobRecord> {
        self.blobs.iter().find(|b| b.logical == logical)
    }

    /// The record of a blob id.
    #[must_use]
    pub fn record_by_id(&self, id: &[u8; 16]) -> Option<&BlobRecord> {
        self.blobs.iter().find(|b| &b.id == id)
    }

    /// The record of a logical name, created (version 0, no hashes) with
    /// its id under `k` when absent.
    pub fn record_mut(&mut self, k: &SyncKey, logical: &str) -> Result<&mut BlobRecord, SyncError> {
        Logical::parse(logical)?;
        let i = match self.blobs.iter().position(|b| b.logical == logical) {
            Some(i) => i,
            None => {
                if self.blobs.len() >= MAX_RECORDS {
                    return Err(SyncError::Invalid("sync state (too many blobs)"));
                }
                self.blobs.push(BlobRecord {
                    logical: logical.to_owned(),
                    id: blob_id(k, logical),
                    version: 0,
                    applied: None,
                    uploaded: None,
                });
                self.blobs.len() - 1
            }
        };
        Ok(&mut self.blobs[i])
    }

    /// Whether every record's id is its name's id under `k` and the
    /// namespace and epoch are `k`'s (a state written for another key is
    /// refused rather than mixed).
    #[must_use]
    pub fn matches_key(&self, k: &SyncKey) -> bool {
        self.ns == k.ns
            && self.epoch == k.epoch
            && self
                .blobs
                .iter()
                .all(|b| b.id == blob_id(k, &b.logical))
    }

    /// The rollback rule (11.1): `offered` below the highest version seen
    /// of `id` is refused and nothing changes; otherwise the floor rises
    /// to it. An unknown id has floor 0.
    pub fn observe(&mut self, id: &[u8; 16], offered: u64) -> Result<(), SyncError> {
        if let Some(r) = self.blobs.iter_mut().find(|b| &b.id == id) {
            if offered < r.version {
                return Err(SyncError::Rollback {
                    seen: r.version,
                    offered,
                });
            }
            r.version = offered;
        }
        Ok(())
    }
}

// ------------------------------------------------------------ the file

fn refused(path: &Path, why: &str) -> SyncError {
    SyncError::Refused(format!("{}: {why}", path.display()))
}

#[cfg(unix)]
fn my_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

fn check_dir(dir: &Path) -> Result<(), SyncError> {
    let m = std::fs::symlink_metadata(dir)?;
    if m.file_type().is_symlink() {
        return Err(refused(dir, "a symbolic link"));
    }
    if !m.is_dir() {
        return Err(refused(dir, "not a directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if m.uid() != my_uid() {
            return Err(refused(dir, "owned by another user"));
        }
        if m.mode() & 0o022 != 0 {
            return Err(refused(dir, "writable by group or others"));
        }
    }
    Ok(())
}

fn ensure_dir(dir: &Path) -> Result<(), SyncError> {
    if std::fs::symlink_metadata(dir).is_err() {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            b.mode(0o700);
        }
        b.create(dir)?;
    }
    check_dir(dir)
}

fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

fn check_open_file(path: &Path, f: &File) -> Result<u64, SyncError> {
    let m = f.metadata()?;
    if !m.is_file() {
        return Err(refused(path, "not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if m.uid() != my_uid() {
            return Err(refused(path, "owned by another user"));
        }
        if m.mode() & 0o077 != 0 {
            return Err(refused(path, "readable or writable by group or others"));
        }
        if m.nlink() != 1 {
            return Err(refused(path, "has another hard link"));
        }
    }
    Ok(m.len())
}

#[cfg(unix)]
fn open_nofollow(path: &Path) -> Result<Option<File>, SyncError> {
    use rustix::fs::{Mode, OFlags};
    match rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(File::from(fd))),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(rustix::io::Errno::LOOP) => Err(refused(path, "a symbolic link")),
        Err(e) => Err(SyncError::Io(io::Error::from(e))),
    }
}

#[cfg(not(unix))]
fn open_nofollow(path: &Path) -> Result<Option<File>, SyncError> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(SyncError::Io(e)),
        Ok(m) if m.file_type().is_symlink() => return Err(refused(path, "a symbolic link")),
        Ok(_) => {}
    }
    Ok(Some(File::open(path)?))
}

fn read(path: &Path) -> Result<Option<Vec<u8>>, SyncError> {
    let dir = parent(path);
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        _ => check_dir(dir)?,
    }
    let Some(f) = open_nofollow(path)? else {
        return Ok(None);
    };
    let len = check_open_file(path, &f)?;
    if len > STATE_FILE_MAX as u64 {
        return Err(refused(path, "larger than 256 KiB"));
    }
    let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    f.take(STATE_FILE_MAX as u64 + 1).read_to_end(&mut out)?;
    if out.len() > STATE_FILE_MAX {
        return Err(refused(path, "larger than 256 KiB"));
    }
    Ok(Some(out))
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), SyncError> {
    if bytes.len() > STATE_FILE_MAX {
        return Err(SyncError::Invalid("sync state (larger than 256 KiB)"));
    }
    let dir = parent(path);
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Err(SyncError::Invalid("sync state file name"));
    };
    ensure_dir(dir)?;
    // Never replace a planted directory, FIFO or foreign file: what is
    // there now must be absent or a file this process may read.
    if let Some(f) = open_nofollow(path)? {
        check_open_file(path, &f)?;
    }
    let r: [u8; 8] =
        hermitty_crypto::random().map_err(|_| SyncError::Invalid("random source"))?;
    let tmp = dir.join(format!(".{name}.{:016x}.tmp", u64::from_le_bytes(r)));
    let res = (|| -> io::Result<()> {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)?;
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(SyncError::Io(e));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> SyncState {
        let k = SyncKey::new([5; 32], 2, [6; 16]);
        let mut s = SyncState::for_key(&k);
        s.record_mut(&k, "config").unwrap().version = 3;
        let t = s.record_mut(&k, "theme:dark.toml").unwrap();
        t.version = 1;
        t.applied = Some([1; 32]);
        t.uploaded = Some([2; 32]);
        s
    }

    #[test]
    fn json_round_trip_and_strictness() {
        let s = sample();
        let b = s.to_json().unwrap();
        assert_eq!(SyncState::from_json(&b).unwrap(), s);
        let text = String::from_utf8(b).unwrap();
        for bad in [
            text.replacen("\"v\":1", "\"v\":2", 1),
            text.replacen("\"epoch\":2", "\"epoch\":2,\"x\":1", 1),
            text.replacen("\"epoch\":2", "\"epoch\":2,\"epoch\":3", 1),
            text.replacen("\"version\":3", "\"version\":-3", 1),
            text.replacen("\"name\":\"config\"", "\"name\":\"local\"", 1),
            text.replacen("\"name\":\"config\"", "\"name\":\"theme:dark.toml\"", 1),
            text.replacen(&hex_encode(&[6; 16]), &hex_encode(&[0; 16]), 1),
            text.replacen(&hex_encode(&[6; 16]), &"0A".repeat(16), 1),
            text.replacen(&hex_encode(&[1; 32]), "01", 1),
        ] {
            assert!(SyncState::from_json(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn rollback_is_refused_and_the_floor_rises() {
        let mut s = sample();
        let id = s.record("config").unwrap().id;
        assert!(matches!(
            s.observe(&id, 2),
            Err(SyncError::Rollback {
                seen: 3,
                offered: 2
            })
        ));
        assert_eq!(s.record("config").unwrap().version, 3);
        s.observe(&id, 3).unwrap();
        s.observe(&id, 7).unwrap();
        assert_eq!(s.record("config").unwrap().version, 7);
        assert!(s.observe(&id, 6).is_err());
        assert!(s.matches_key(&SyncKey::new([5; 32], 2, [6; 16])));
        assert!(!s.matches_key(&SyncKey::new([5; 32], 3, [6; 16])));
        assert!(!s.matches_key(&SyncKey::new([4; 32], 2, [6; 16])));
    }

    #[test]
    fn debug_hides_the_namespace() {
        let d = format!("{:?}", sample());
        assert!(!d.contains("6, 6") && !d.contains("060606"));
    }
}
