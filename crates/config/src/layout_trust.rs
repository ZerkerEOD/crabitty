//! Which layout files from outside the user's own layouts folder were
//! trusted (`docs/specs/window-restore.md` section 6.6).
//!
//! A record ties a file's canonical path to the exact bytes that were
//! shown: change one byte, or put the same bytes somewhere else, and the
//! file is not trusted. The store is one private file in the state
//! folder. It is read with the private-file checks: not a symbolic link,
//! a regular file, owned by this user, closed to group and others, within
//! a size cap, and decoded exactly. A store that fails a check is refused
//! and left as it is; it is never repaired or rewritten. Forgetting
//! everything removes the file without reading it, which is the way out
//! of a refused store.
//!
//! The store holds at most [`MAX_RECORDS`] records, one per path; the
//! oldest go first. Writes replace the file in one step (temporary file,
//! mode 0600, sync, rename, sync of the folder). A change reads the store,
//! changes the list and writes it back; it holds a lock on the private
//! file [`LOCK_FILE`] beside the store for that long, so two processes
//! that change the store at the same moment both leave their change. The
//! lock is waited for for [`LOCK_WAIT`] at most; after that the change is
//! refused ([`TrustError::Busy`]) and nothing is written.

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The store's file name inside the state folder.
pub const STORE_FILE: &str = "layout-trust";
/// The file a change to the store holds a lock on, beside the store. It
/// is empty and stays where it is.
pub const LOCK_FILE: &str = ".layout-trust.lock";
/// How long a change waits for another process's change to end.
pub const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
/// Records kept; trusting one more drops the oldest.
pub const MAX_RECORDS: usize = 256;
/// Bytes of a record's path text; a longer path is cut for display (its
/// hash still covers all of it).
pub const MAX_PATH_BYTES: usize = 4096;

const MAGIC: &[u8; 8] = b"LAYTRUST";
const VERSION: u32 = 1;
/// Magic, version, body length, SHA-256 of the body.
const HEADER_BYTES: usize = 8 + 4 + 4 + 32;
/// The largest body: the record count, and per record two hashes, the
/// path with its length and the time.
const MAX_BODY_BYTES: usize = 3 + MAX_RECORDS * (64 + 3 + MAX_PATH_BYTES + 10);
const MAX_STORE_BYTES: usize = HEADER_BYTES + MAX_BODY_BYTES;

/// SHA-256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// A hash as 64 lowercase hexadecimal digits.
pub fn hex(hash: &[u8; 32]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in hash {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    out
}

/// What trust is about: one file at one place with one content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustKey {
    /// SHA-256 of the canonical path's bytes.
    pub path_hash: [u8; 32],
    /// SHA-256 of the file's bytes.
    pub file_hash: [u8; 32],
    /// The canonical path as text, for lists.
    pub path: String,
}

impl TrustKey {
    /// The key for the file at `canonical` holding `bytes`. `canonical`
    /// must be the canonical path (`std::fs::canonicalize`), and `bytes`
    /// the very bytes that are parsed, shown and applied: read the file
    /// once.
    pub fn new(canonical: &Path, bytes: &[u8]) -> Self {
        Self {
            path_hash: path_hash(canonical),
            file_hash: sha256(bytes),
            path: path_text(canonical),
        }
    }
}

fn path_hash(canonical: &Path) -> [u8; 32] {
    sha256(canonical.as_os_str().as_encoded_bytes())
}

fn path_text(canonical: &Path) -> String {
    let text = canonical.to_string_lossy();
    let mut end = text.len().min(MAX_PATH_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// One trusted file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustRecord {
    /// SHA-256 of the canonical path's bytes.
    pub path_hash: [u8; 32],
    /// SHA-256 of the file's bytes when it was trusted.
    pub file_hash: [u8; 32],
    /// The canonical path as text. Show it with
    /// [`shown_path`](crate::layout::shown_path): it came from a file
    /// name.
    pub path: String,
    /// When it was trusted, in seconds since 1970.
    pub time: u64,
}

/// Why the store on disk was not used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It is a symbolic link, or not a regular file.
    NotAFile,
    /// It belongs to another user.
    Owner,
    /// Group or others can read or write it.
    Mode,
    /// It is larger than a store can be.
    TooLarge,
    /// It was written by a newer version.
    Version,
    /// Its content is not what was written.
    Damaged,
}

/// A trust store operation that did not happen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustError {
    /// The store on disk failed a check and was left as it is.
    Refused(Refusal),
    /// The file system said no.
    Io {
        /// What was being done.
        what: &'static str,
        /// What went wrong.
        kind: std::io::ErrorKind,
    },
    /// Another process was changing the store for longer than
    /// [`LOCK_WAIT`]; nothing was changed.
    Busy,
}

impl std::fmt::Display for TrustError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let why = match self {
            Self::Io { what, kind } => return write!(f, "cannot {what}: {kind}"),
            Self::Busy => {
                return f.write_str(
                    "another program is changing the list of trusted layout files; nothing was changed",
                );
            }
            Self::Refused(Refusal::NotAFile) => "it is a link or not a regular file",
            Self::Refused(Refusal::Owner) => "it belongs to another user",
            Self::Refused(Refusal::Mode) => "other users can read or write it",
            Self::Refused(Refusal::TooLarge) => "it is too large",
            Self::Refused(Refusal::Version) => "it was written by a newer version",
            Self::Refused(Refusal::Damaged) => "its content is damaged",
        };
        write!(f, "the list of trusted layout files was not used: {why}")
    }
}

impl std::error::Error for TrustError {}

fn io(what: &'static str) -> impl Fn(std::io::Error) -> TrustError {
    move |e| TrustError::Io {
        what,
        kind: e.kind(),
    }
}

/// Opens `path` for reading without waiting (a pipe under the name cannot
/// stall the caller) and, with `no_follow`, without following a symbolic
/// link in the last part.
#[cfg(unix)]
pub(crate) fn open_for_reading(path: &Path, no_follow: bool) -> std::io::Result<File> {
    use rustix::fs::{Mode, OFlags};
    // NOCTTY: a terminal device under the name never becomes this
    // process's controlling terminal.
    let mut flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY;
    if no_follow {
        flags |= OFlags::NOFOLLOW;
    }
    let fd = rustix::fs::open(path, flags, Mode::empty())?;
    Ok(File::from(fd))
}

/// Opens `path` for reading; with `no_follow`, refuses a symbolic link.
#[cfg(not(unix))]
pub(crate) fn open_for_reading(path: &Path, no_follow: bool) -> std::io::Result<File> {
    if no_follow && std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    File::open(path)
}

/// The owner and mode checks of a private file.
#[cfg(unix)]
fn check_private(meta: &std::fs::Metadata) -> Result<(), Refusal> {
    use std::os::unix::fs::MetadataExt as _;
    if meta.uid() != rustix::process::getuid().as_raw() {
        return Err(Refusal::Owner);
    }
    if meta.mode() & 0o077 != 0 {
        return Err(Refusal::Mode);
    }
    Ok(())
}

/// Other systems have no owner and mode bits to check here; the store is
/// as private as the state folder it is in.
#[cfg(not(unix))]
fn check_private(_meta: &std::fs::Metadata) -> Result<(), Refusal> {
    Ok(())
}

/// The trust store of one state folder.
#[derive(Clone, Debug)]
pub struct TrustStore {
    path: PathBuf,
}

impl TrustStore {
    /// The store in `state_dir`. Nothing is read or created yet.
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join(STORE_FILE),
        }
    }

    /// The store's file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Every record, oldest first. No store is an empty list.
    pub fn list(&self) -> Result<Vec<TrustRecord>, TrustError> {
        // A link is told apart from a missing file before the open, whose
        // error for a link differs between systems; the open then refuses
        // a link that appears in between.
        match std::fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io("read the list of trusted layout files")(e)),
            Ok(meta) if !meta.file_type().is_file() => {
                return Err(TrustError::Refused(Refusal::NotAFile));
            }
            Ok(_) => {}
        }
        let file = match open_for_reading(&self.path, true) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(TrustError::Refused(Refusal::NotAFile)),
        };
        let meta = file
            .metadata()
            .map_err(io("read the list of trusted layout files"))?;
        if !meta.file_type().is_file() {
            return Err(TrustError::Refused(Refusal::NotAFile));
        }
        check_private(&meta).map_err(TrustError::Refused)?;
        if meta.len() > MAX_STORE_BYTES as u64 {
            return Err(TrustError::Refused(Refusal::TooLarge));
        }
        let mut bytes = Vec::new();
        file.take(MAX_STORE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(io("read the list of trusted layout files"))?;
        decode(&bytes).map_err(TrustError::Refused)
    }

    /// Whether this file, at this path with these bytes, was trusted.
    pub fn is_trusted(&self, key: &TrustKey) -> Result<bool, TrustError> {
        Ok(self
            .list()?
            .iter()
            .any(|r| r.path_hash == key.path_hash && r.file_hash == key.file_hash))
    }

    /// Records the file as trusted at time `now` (seconds since 1970). An
    /// earlier record for the same path is replaced; past
    /// [`MAX_RECORDS`], the oldest records are dropped. A store that fails
    /// its checks is not written over: the error comes back instead.
    pub fn trust(&self, key: &TrustKey, now: u64) -> Result<(), TrustError> {
        let _lock = self.lock()?;
        let mut records = self.list()?;
        records.retain(|r| r.path_hash != key.path_hash);
        records.push(TrustRecord {
            path_hash: key.path_hash,
            file_hash: key.file_hash,
            path: key.path.clone(),
            time: now,
        });
        let extra = records.len().saturating_sub(MAX_RECORDS);
        records.drain(..extra);
        self.write(&records)
    }

    /// Forgets the file at `canonical`, whatever its content was. Says
    /// whether there was a record.
    pub fn forget(&self, canonical: &Path) -> Result<bool, TrustError> {
        let hash = path_hash(canonical);
        if !self.exists() {
            return Ok(false);
        }
        let _lock = self.lock()?;
        let mut records = self.list()?;
        let before = records.len();
        records.retain(|r| r.path_hash != hash);
        if records.len() == before {
            return Ok(false);
        }
        self.write(&records)?;
        Ok(true)
    }

    /// Forgets every file by removing the store, without reading it. Says
    /// whether there was a store. A link under the store's name is
    /// removed, never what it points at. The lock is taken when it can be
    /// (so a change another process is in the middle of cannot bring the
    /// records back), but the store is removed without it too: this is
    /// the way out when nothing else works.
    pub fn forget_all(&self) -> Result<bool, TrustError> {
        let _lock = if self.exists() {
            self.lock().ok()
        } else {
            None
        };
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io("remove the list of trusted layout files")(e)),
        }
    }

    /// Whether anything is under the store's name (a link counts).
    fn exists(&self) -> bool {
        std::fs::symlink_metadata(&self.path).is_ok()
    }

    /// Takes the lock a change holds from its read to its write; it is
    /// let go when the returned file is dropped (or the process ends).
    /// The state folder is made if it is missing.
    fn lock(&self) -> Result<File, TrustError> {
        let what = "lock the list of trusted layout files";
        let dir = self.path.parent().unwrap_or(Path::new("."));
        create_private_dir(dir).map_err(io(what))?;
        let file = open_lock_file(&dir.join(LOCK_FILE)).map_err(io(what))?;
        let give_up = std::time::Instant::now() + LOCK_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= give_up {
                        return Err(TrustError::Busy);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(io(what)(e)),
            }
        }
    }

    fn write(&self, records: &[TrustRecord]) -> Result<(), TrustError> {
        let what = "write the list of trusted layout files";
        let bytes = encode(records).ok_or(TrustError::Io {
            what,
            kind: std::io::ErrorKind::InvalidData,
        })?;
        let dir = self.path.parent().unwrap_or(Path::new("."));
        create_private_dir(dir).map_err(io(what))?;
        let temp = dir.join(format!(".{STORE_FILE}.{:016x}.tmp", random()));
        let written = (|| {
            let mut file = create_private(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temp, &self.path)?;
            sync_dir(dir)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        written.map_err(io(what))
    }
}

/// A number no other writer is likely to pick, from the standard
/// library's per-process hash seed. The temporary file is created with
/// "must not exist", so a guessed name makes the write fail, not follow.
fn random() -> u64 {
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.finish()
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(unix)]
fn create_private(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(not(unix))]
fn create_private(path: &Path) -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

/// Opens the lock file, making it (mode 0600) when it is missing. A link
/// under its name is refused, and nothing is ever written to it.
#[cfg(unix)]
fn open_lock_file(path: &Path) -> std::io::Result<File> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::WRONLY
        | OFlags::CREATE
        | OFlags::NOFOLLOW
        | OFlags::NONBLOCK
        | OFlags::NOCTTY
        | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::RUSR | Mode::WUSR)?;
    Ok(File::from(fd))
}

#[cfg(not(unix))]
fn open_lock_file(path: &Path) -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The bytes of a store that holds `records`; `None` when they cannot be
/// written down. The store writes these; tests and the fuzz target build
/// stores with it.
pub fn encode_store(records: &[TrustRecord]) -> Option<Vec<u8>> {
    encode(records)
}

/// The records in the bytes of a store, or why the bytes are not one.
/// This is the decoding step of [`TrustStore::list`] alone, without the
/// checks on the file; tests and the fuzz target feed it arbitrary bytes.
pub fn decode_store(bytes: &[u8]) -> Result<Vec<TrustRecord>, Refusal> {
    decode(bytes)
}

fn encode(records: &[TrustRecord]) -> Option<Vec<u8>> {
    let body = postcard::to_stdvec(records).ok()?;
    let len = u32::try_from(body.len()).ok()?;
    let mut out = Vec::with_capacity(HEADER_BYTES + body.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&sha256(&body));
    out.extend_from_slice(&body);
    Some(out)
}

/// Decodes a store: magic, version, length, hash, then the records with
/// nothing left over, then the bounds on what they hold.
fn decode(bytes: &[u8]) -> Result<Vec<TrustRecord>, Refusal> {
    if bytes.len() > MAX_STORE_BYTES {
        return Err(Refusal::TooLarge);
    }
    let (header, body) = bytes
        .split_at_checked(HEADER_BYTES)
        .ok_or(Refusal::Damaged)?;
    if &header[..8] != MAGIC {
        return Err(Refusal::Damaged);
    }
    let word = |at: usize| {
        let mut four = [0u8; 4];
        four.copy_from_slice(&header[at..at + 4]);
        u32::from_le_bytes(four)
    };
    match word(8) {
        VERSION => {}
        0 => return Err(Refusal::Damaged),
        _ => return Err(Refusal::Version),
    }
    if usize::try_from(word(12)) != Ok(body.len()) || header[16..] != sha256(body) {
        return Err(Refusal::Damaged);
    }
    let (records, rest) =
        postcard::take_from_bytes::<Vec<TrustRecord>>(body).map_err(|_| Refusal::Damaged)?;
    let sound = rest.is_empty()
        && records.len() <= MAX_RECORDS
        && records.iter().all(|r| r.path.len() <= MAX_PATH_BYTES);
    if sound {
        Ok(records)
    } else {
        Err(Refusal::Damaged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(n: u8) -> TrustRecord {
        TrustRecord {
            path_hash: [n; 32],
            file_hash: [n ^ 0xff; 32],
            path: format!("/somewhere/{n}.toml"),
            time: u64::from(n),
        }
    }

    #[test]
    fn a_store_decodes_to_what_was_encoded() {
        let records = vec![record(1), record(2)];
        let bytes = encode(&records).unwrap();
        assert_eq!(decode(&bytes), Ok(records));
        assert_eq!(decode(&encode(&[]).unwrap()), Ok(Vec::new()));
    }

    #[test]
    fn every_changed_byte_and_every_cut_is_refused() {
        let bytes = encode(&[record(1), record(2)]).unwrap();
        for at in 0..bytes.len() {
            let mut changed = bytes.clone();
            changed[at] ^= 1;
            assert!(decode(&changed).is_err(), "byte {at}");
            assert!(decode(&bytes[..at]).is_err(), "cut at {at}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert_eq!(decode(&longer), Err(Refusal::Damaged));
    }

    #[test]
    fn a_newer_version_is_named_as_such() {
        let mut bytes = encode(&[record(1)]).unwrap();
        bytes[8] = 2;
        assert_eq!(decode(&bytes), Err(Refusal::Version));
    }

    #[test]
    fn a_well_formed_store_past_the_bounds_is_refused() {
        let many: Vec<TrustRecord> = (0..=MAX_RECORDS).map(|n| record(n as u8)).collect();
        assert_eq!(decode(&encode(&many).unwrap()), Err(Refusal::Damaged));
        let mut long = record(1);
        long.path = "a".repeat(MAX_PATH_BYTES + 1);
        assert_eq!(decode(&encode(&[long]).unwrap()), Err(Refusal::Damaged));
        let mut longest = record(1);
        longest.path = "a".repeat(MAX_PATH_BYTES);
        let full: Vec<TrustRecord> = vec![longest; MAX_RECORDS];
        let bytes = encode(&full).unwrap();
        assert!(bytes.len() <= MAX_STORE_BYTES);
        assert_eq!(decode(&bytes), Ok(full));
    }

    #[test]
    fn the_hash_of_nothing_is_the_known_one() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
