//! The state-file discipline of spec 4.2 (the Phase 5 rules of
//! `remote-sessions.md` 18.1, as the daemon's persistence code applies
//! them):
//!
//! - The directory must be a directory, not a symbolic link, ours, and
//!   not writable by group or others; a missing one is created 0700.
//!   Existing directories are checked, never repaired.
//! - A file is opened without following a symbolic link and without
//!   blocking on a planted FIFO, and must then be a regular file owned by
//!   us with no group or other permission bits; it is size-capped before
//!   it is read.
//! - Writes go to a new file (`create_new`, mode 0600, so never through a
//!   planted link) in the same directory, synced, renamed over the target
//!   (a rename replaces a link itself, never its target), then the
//!   directory is synced.
//!
//! Ownership and modes are Unix checks; on Windows the link refusal and
//! the regular-file check apply (type-checked only).

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::Path;

use crate::PairError;

/// The largest state file read or written (4.2: 256 KiB).
pub const FILE_MAX: usize = 256 << 10;

fn refused(path: &Path, why: &str) -> PairError {
    PairError::Refused(format!("{}: {why}", path.display()))
}

#[cfg(unix)]
fn my_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// Checks an existing directory.
pub(crate) fn check_dir(dir: &Path) -> Result<(), PairError> {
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

/// Creates `dir` (and missing parents) 0700 when absent, then checks it.
fn ensure_dir(dir: &Path) -> Result<(), PairError> {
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

/// Checks an open file: regular, ours, no group or other permissions.
fn check_open_file(path: &Path, f: &File) -> Result<u64, PairError> {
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
    }
    Ok(m.len())
}

#[cfg(unix)]
fn open_nofollow(path: &Path) -> Result<Option<File>, PairError> {
    use rustix::fs::{Mode, OFlags};
    match rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(File::from(fd))),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(rustix::io::Errno::LOOP) => Err(refused(path, "a symbolic link")),
        Err(e) => Err(PairError::Io(io::Error::from(e))),
    }
}

#[cfg(not(unix))]
fn open_nofollow(path: &Path) -> Result<Option<File>, PairError> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(PairError::Io(e)),
        Ok(m) if m.file_type().is_symlink() => return Err(refused(path, "a symbolic link")),
        Ok(_) => {}
    }
    Ok(Some(File::open(path)?))
}

/// Reads a whole private state file of at most [`FILE_MAX`] bytes; `None`
/// when it does not exist.
pub(crate) fn read(path: &Path) -> Result<Option<Vec<u8>>, PairError> {
    let dir = parent(path);
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        _ => check_dir(dir)?,
    }
    let Some(f) = open_nofollow(path)? else {
        return Ok(None);
    };
    let len = check_open_file(path, &f)?;
    if len > FILE_MAX as u64 {
        return Err(refused(path, "larger than 256 KiB"));
    }
    let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    f.take(FILE_MAX as u64 + 1).read_to_end(&mut out)?;
    if out.len() > FILE_MAX {
        return Err(refused(path, "larger than 256 KiB"));
    }
    Ok(Some(out))
}

/// Writes `bytes` to `path` atomically with mode 0600 (see the module
/// documentation).
pub(crate) fn write(path: &Path, bytes: &[u8]) -> Result<(), PairError> {
    if bytes.len() > FILE_MAX {
        return Err(PairError::Invalid("state file (larger than 256 KiB)"));
    }
    let dir = parent(path);
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Err(PairError::Invalid("state file name"));
    };
    ensure_dir(dir)?;
    let r: [u8; 8] = crabitty_crypto::random().map_err(|_| PairError::Invalid("random source"))?;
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
        return Err(PairError::Io(e));
    }
    Ok(())
}
