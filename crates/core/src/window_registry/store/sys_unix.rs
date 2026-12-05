//! The private files of the window registry on Linux and macOS: a folder
//! of this user with mode 0700, files of this user with mode 0600, opened
//! without following a link and without blocking, and a lock taken with
//! `flock` whose name is looked up again once it is held.

use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};

use super::refused;
use crate::window_registry::MAX_FILE_BYTES;

/// Who a file of the registry must belong to: a user id.
pub(crate) type Owner = u32;

/// This process's user.
pub(crate) fn own() -> Owner {
    rustix::process::getuid().as_raw()
}

/// Makes the registry's folder `dir` under `state_dir` if it is missing
/// (mode 0700), then checks it: a real folder of `owner` with no bit for
/// anyone else.
pub(crate) fn open_folder(_state_dir: &Path, dir: &Path, owner: Owner) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            // The mask of the process may have removed bits, never
            // added one; make the mode exact.
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        Err(e) => return Err(e),
    }
    let m = fs::symlink_metadata(dir)?;
    if m.file_type().is_symlink() || !m.is_dir() {
        return Err(refused("the folder is not a folder"));
    }
    if m.uid() != owner {
        return Err(refused("the folder belongs to another user"));
    }
    if m.mode() & 0o077 != 0 {
        return Err(refused("the folder is open to other users"));
    }
    Ok(())
}

/// Flushes the folder `dir` to disk, after a rename in it.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Writes `bytes` to a new temporary file beside `name` and flushes it to
/// disk; the caller renames it. The file is made fresh (never an existing
/// one, never through a link), mode 0600.
pub(crate) fn write_tmp(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    let mut r = [0u8; 8];
    getrandom::getrandom(&mut r).map_err(|_| io::Error::other("no random bytes"))?;
    let tmp = dir.join(format!(".{name}.{:016x}.tmp", u64::from_le_bytes(r)));
    let fd = rustix::fs::open(
        &tmp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    let mut file = File::from(fd);
    let written = file
        .set_permissions(fs::Permissions::from_mode(0o600))
        .and_then(|()| file.write_all(bytes))
        .and_then(|()| file.sync_all());
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(tmp)
}

/// Checks an open file: a regular file of `uid` with no bit for anyone
/// else.
fn check_file(m: &fs::Metadata, uid: u32) -> io::Result<()> {
    if !m.is_file() {
        return Err(refused("not a regular file"));
    }
    if m.uid() != uid {
        return Err(refused("another user's file"));
    }
    if m.mode() & 0o077 != 0 {
        return Err(refused("open to other users"));
    }
    Ok(())
}

/// Opens `path` for reading without following a link and without
/// blocking on a pipe or a device.
fn open_private_read(path: &Path) -> io::Result<File> {
    match rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(File::from(fd)),
        Err(rustix::io::Errno::LOOP) => Err(refused("a link")),
        Err(e) => Err(e.into()),
    }
}

/// Reads a private file of at most 1 MiB.
pub(crate) fn read_private(path: &Path, uid: Owner) -> io::Result<Vec<u8>> {
    let file = open_private_read(path)?;
    let m = file.metadata()?;
    check_file(&m, uid)?;
    if m.len() > MAX_FILE_BYTES as u64 {
        return Err(refused("too large"));
    }
    let mut out = Vec::new();
    file.take(MAX_FILE_BYTES as u64 + 1).read_to_end(&mut out)?;
    if out.len() > MAX_FILE_BYTES {
        return Err(refused("too large"));
    }
    Ok(out)
}

/// Opens (making it if missing) and locks a lock file. `None`: another
/// process holds it. The name is looked up again once the lock is held,
/// so a file that was deleted and made again in between is not mistaken
/// for the one that is locked.
pub(crate) fn take_lock(path: &Path, uid: Owner) -> io::Result<Option<File>> {
    for _ in 0..4 {
        let fd = match rustix::fs::open(
            path,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::LOOP) => return Err(refused("a link")),
            Err(e) => return Err(e.into()),
        };
        let file = File::from(fd);
        let m = file.metadata()?;
        check_file(&m, uid)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        match fs::symlink_metadata(path) {
            Ok(now) if now.dev() == m.dev() && now.ino() == m.ino() => return Ok(Some(file)),
            _ => {}
        }
    }
    Err(refused("the folder"))
}
