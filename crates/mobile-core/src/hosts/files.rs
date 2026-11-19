//! The state-file discipline of mobile spec 6.3 (Phase 6 spec 4.2, the
//! rules the pairing crate's `daemons.json` code applies on the desktop):
//!
//! - A directory must be a directory, not a symbolic link, owned by the
//!   state directory's owner and not writable by group or others; a
//!   missing one is created 0700. Existing directories are checked, never
//!   repaired.
//! - A file must be a regular file (never a link, FIFO, socket or device),
//!   owned by the state directory's owner, with no group or other
//!   permission bits, and within its size cap. It is examined without
//!   following a link (`symlink_metadata`), then opened, and the opened
//!   file must be the very file examined (same device and inode): a link
//!   or a file swapped in between is refused. A planted FIFO is refused by
//!   the first examination, before any open could block on it.
//! - Writes go to a new file (`create_new`, mode 0600, so never through a
//!   planted link) in the same directory, synced, renamed over the target
//!   (a rename replaces a link itself, never its target), then the
//!   directory is synced.
//! - A damaged, planted, linked, foreign or oversized file is refused and
//!   never repaired: the caller turns the feature off and shows the reason.
//!
//! The phone core links no `rustix` or `libc` (its manifest is
//! integration-owned), so "ours" is "owned by the user that owns the
//! state directory" (the app's private directory, which the platform
//! creates for the app) rather than a `getuid` comparison, and the open is
//! a plain open checked against the examination instead of `O_NOFOLLOW |
//! O_NONBLOCK`. The remaining window: a FIFO swapped in between the
//! examination and the open (only by someone who can already write into
//! the 0700 directory) makes the open wait for a writer.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

/// The cap of every file this module owns (6.3: ≤ 64 KiB).
pub const FILE_CAP: usize = 64 << 10;

/// Why a file was refused or could not be written. The text names the
/// file and the reason, never its contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileError(pub String);

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn label(path: &Path) -> String {
    path.file_name().map_or_else(
        || "state file".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    )
}

fn refused(path: &Path, why: &str) -> FileError {
    FileError(format!("{}: {why}", label(path)))
}

fn io_error(path: &Path, e: &io::Error) -> FileError {
    FileError(format!("{}: {}", label(path), e.kind()))
}

/// The owner every file and directory must have (Unix): the owner of the
/// state root. `None` off Unix or when the root does not exist yet.
#[derive(Clone, Copy, Debug)]
pub struct Owner(#[allow(dead_code)] Option<u32>);

impl Owner {
    /// The owner of `root` (the state directory).
    #[must_use]
    pub fn of(root: &Path) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self(std::fs::symlink_metadata(root).ok().map(|m| m.uid()))
        }
        #[cfg(not(unix))]
        {
            let _ = root;
            Self(None)
        }
    }

    #[cfg(unix)]
    fn check(self, path: &Path, uid: u32) -> Result<(), FileError> {
        match self.0 {
            Some(o) if o != uid => Err(refused(path, "owned by another user")),
            _ => Ok(()),
        }
    }
}

/// Checks an existing directory (never repairs it).
pub fn check_dir(dir: &Path, owner: Owner) -> Result<(), FileError> {
    let m = std::fs::symlink_metadata(dir).map_err(|e| io_error(dir, &e))?;
    if m.file_type().is_symlink() {
        return Err(refused(dir, "a symbolic link"));
    }
    if !m.is_dir() {
        return Err(refused(dir, "not a directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        owner.check(dir, m.uid())?;
        if m.mode() & 0o022 != 0 {
            return Err(refused(dir, "writable by group or others"));
        }
    }
    #[cfg(not(unix))]
    let _ = owner;
    Ok(())
}

/// Creates `dir` (and missing parents) 0700 when absent, then checks it.
pub fn ensure_dir(dir: &Path, owner: Owner) -> Result<(), FileError> {
    match std::fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut b = std::fs::DirBuilder::new();
            b.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                b.mode(0o700);
            }
            b.create(dir).map_err(|e| io_error(dir, &e))?;
        }
        Err(e) => return Err(io_error(dir, &e)),
    }
    check_dir(dir, owner)
}

fn parent(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Reads a whole private file of at most `cap` bytes; `None` when it (or
/// its directory) does not exist.
pub fn read(path: &Path, cap: usize, owner: Owner) -> Result<Option<Vec<u8>>, FileError> {
    let dir = parent(path);
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(&dir, &e)),
        Ok(_) => check_dir(&dir, owner)?,
    }
    let before = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(path, &e)),
        Ok(m) => m,
    };
    if before.file_type().is_symlink() {
        return Err(refused(path, "a symbolic link"));
    }
    if !before.is_file() {
        return Err(refused(path, "not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        owner.check(path, before.uid())?;
        if before.mode() & 0o077 != 0 {
            return Err(refused(path, "readable or writable by group or others"));
        }
    }
    if before.len() > cap as u64 {
        return Err(refused(path, "larger than its cap"));
    }
    let f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(path, &e)),
    };
    let after = f.metadata().map_err(|e| io_error(path, &e))?;
    if !after.is_file() {
        return Err(refused(path, "not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if (after.dev(), after.ino()) != (before.dev(), before.ino()) {
            return Err(refused(path, "replaced while being opened"));
        }
    }
    let mut out = Vec::with_capacity(usize::try_from(after.len()).unwrap_or(0).min(cap));
    f.take(cap as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| io_error(path, &e))?;
    if out.len() > cap {
        return Err(refused(path, "larger than its cap"));
    }
    Ok(Some(out))
}

/// Writes `bytes` to `path` atomically with mode 0600 (see the module
/// documentation).
pub fn write(path: &Path, bytes: &[u8], cap: usize, owner: Owner) -> Result<(), FileError> {
    if bytes.len() > cap {
        return Err(refused(path, "larger than its cap"));
    }
    let dir = parent(path);
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Err(FileError("state file: no name".to_owned()));
    };
    ensure_dir(&dir, owner)?;
    let r: [u8; 8] =
        crabitty_crypto::random().map_err(|_| FileError(format!("{name}: no random source")))?;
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
        File::open(&dir)?.sync_all()?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(io_error(path, &e));
    }
    Ok(())
}

/// Removes `path` if it exists (a link is removed itself, never its
/// target). The directory is checked first.
pub fn remove(path: &Path, owner: Owner) -> Result<(), FileError> {
    let dir = parent(path);
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_error(&dir, &e)),
        Ok(_) => check_dir(&dir, owner)?,
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error(path, &e)),
    }
}

/// Removes a directory tree the core owns ("Forget all hosts and keys",
/// 6.4). A link in its place is removed itself, never followed.
pub fn remove_tree(dir: &Path) -> Result<(), FileError> {
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error(dir, &e)),
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(dir).map_err(|e| io_error(dir, &e)),
        Ok(_) => std::fs::remove_file(dir).map_err(|e| io_error(dir, &e)),
    }
}
