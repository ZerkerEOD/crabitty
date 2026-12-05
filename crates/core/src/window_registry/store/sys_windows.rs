//! The private files of the window registry on Windows.
//!
//! The Unix form keeps a record private with modes and owners (a folder
//! of this user with mode 0700, files of this user with mode 0600). This
//! crate allows no `unsafe`, so it cannot read a file's owner or its
//! access list (`GetSecurityInfo` is a raw call). What it does instead,
//! and what stays open, beside each check:
//!
//! - The folder is made under the state folder the config crate resolves
//!   (`%LOCALAPPDATA%\<dir>\state`), inside the account's own profile. A
//!   new folder and every file in it take their access list from there:
//!   by Windows' default only the account, SYSTEM and the Administrators
//!   group have access to a profile's local application data. **Not
//!   checked:** that this access list is still the default. An account
//!   that was given access to the profile's folder (by an administrator,
//!   or by the person) could read a record (folder paths) or put one
//!   there. A record put there is read as untrusted all the same: every
//!   check of `decode`, and a restore starts nothing but a profile's own
//!   program in a folder that exists.
//! - **Not checked:** a file's owner. Besides the missing raw call, a file
//!   an elevated administrator's process makes belongs to the
//!   Administrators group by default, not to the account, so an owner
//!   check would refuse the elevated window's own records.
//! - A reparse point (a symbolic link, a junction, a mount point) is
//!   refused at the registry's folder, at the state folder and at the
//!   application's folder above it (the folders this program makes), and
//!   at every file: a file is opened with `FILE_FLAG_OPEN_REPARSE_POINT`,
//!   so the link itself is opened, and refused when its attributes say
//!   reparse point. This stops a link that sends a write elsewhere or a
//!   read of a file chosen by whoever made the link. The folders above
//!   the application's folder (`%LOCALAPPDATA%`, the profile) are the
//!   profile's and are not looked at: a person may have moved them on
//!   purpose.
//! - Only a regular file is read, at most 1 MiB, from the handle that was
//!   opened (a pipe or a device cannot be a name in a folder).
//! - A new file is made with "must not exist" (`CREATE_NEW`), never
//!   through a link, written, flushed (`FlushFileBuffers`) and renamed
//!   over the name (`MoveFileExW` replaces the name, and a link at the
//!   name itself, never its target). **Not done:** a flush of the folder
//!   after the rename; the standard library has no way to open a folder
//!   for that, and NTFS logs the rename in its journal.
//! - The lock is `LockFileEx` (`File::try_lock`), held for as long as the
//!   process lives. Once it is held, the name is opened again and locked
//!   through that second handle: Windows refuses a second lock on the same
//!   range of the same file, even in the same process ("LockFileEx"), so a
//!   refusal proves that the name still leads to the locked file, and a
//!   lock that is granted proves that the file was deleted and made again
//!   in between (the race the Unix form closes by comparing inode
//!   numbers).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use super::refused;
use crate::window_registry::MAX_FILE_BYTES;

/// `FILE_FLAG_OPEN_REPARSE_POINT` (Microsoft Learn, "CreateFileW"): a
/// reparse point is opened itself, not followed.
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
/// `FILE_ATTRIBUTE_REPARSE_POINT` (Microsoft Learn, "File Attribute
/// Constants").
const ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Who a file of the registry must belong to: nothing is compared on
/// Windows (see the module's text).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Owner;

/// This process's account, as far as the registry looks at it.
pub(crate) fn own() -> Owner {
    Owner
}

/// Whether `m` (read without following a link) is a reparse point.
pub(crate) fn is_reparse(m: &fs::Metadata) -> bool {
    m.file_type().is_symlink() || m.file_attributes() & ATTRIBUTE_REPARSE_POINT != 0
}

/// A real folder at `dir`, not a reparse point.
fn check_folder(dir: &Path) -> io::Result<()> {
    let m = fs::symlink_metadata(dir)?;
    if is_reparse(&m) || !m.is_dir() {
        return Err(refused("the folder is not a folder"));
    }
    Ok(())
}

/// Makes the registry's folder `dir` under `state_dir` if it is missing,
/// then checks it, the state folder and the application's folder above
/// it: real folders, none a reparse point.
pub(crate) fn open_folder(state_dir: &Path, dir: &Path, _owner: Owner) -> io::Result<()> {
    let app = state_dir.parent().filter(|p| !p.as_os_str().is_empty());
    // Nothing is made through a link: the folders above are looked at
    // first, where they exist.
    for d in [app, Some(state_dir)].into_iter().flatten() {
        if fs::symlink_metadata(d).is_ok() {
            check_folder(d)?;
        }
    }
    match fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(dir)?,
        Err(e) => return Err(e),
    }
    check_folder(dir)?;
    check_folder(state_dir)?;
    if let Some(app) = app {
        check_folder(app)?;
    }
    Ok(())
}

/// Nothing: a folder cannot be flushed through the standard library on
/// Windows (see the module's text).
pub(crate) fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// Opens `path` without following a reparse point and checks what was
/// opened: a regular file, not a reparse point.
fn open_checked(options: &mut OpenOptions, path: &Path) -> io::Result<(File, fs::Metadata)> {
    let file = options.custom_flags(OPEN_REPARSE_POINT).open(path)?;
    let m = file.metadata()?;
    if is_reparse(&m) {
        return Err(refused("a link"));
    }
    if !m.is_file() {
        return Err(refused("not a regular file"));
    }
    Ok((file, m))
}

/// Opens `path` for reading, never through a reparse point: a regular
/// file, with its metadata from the handle that was opened.
pub(crate) fn open_read(path: &Path) -> io::Result<(File, fs::Metadata)> {
    open_checked(OpenOptions::new().read(true), path)
}

/// Writes `bytes` to a new temporary file beside `name` and flushes it to
/// disk; the caller renames it. The file is made fresh (never an existing
/// one, never through a link).
pub(crate) fn write_tmp(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    let mut r = [0u8; 8];
    getrandom::getrandom(&mut r).map_err(|_| io::Error::other("no random bytes"))?;
    let tmp = dir.join(format!(".{name}.{:016x}.tmp", u64::from_le_bytes(r)));
    let (mut file, _) = open_checked(OpenOptions::new().write(true).create_new(true), &tmp)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(tmp)
}

/// Reads a regular file of at most 1 MiB, never through a link.
pub(crate) fn read_private(path: &Path, _owner: Owner) -> io::Result<Vec<u8>> {
    let (file, m) = open_read(path)?;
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
/// process holds it. Once the lock is held the name is opened again and
/// locked through that handle too: the refusal shows that the name still
/// leads to the locked file (see the module's text).
pub(crate) fn take_lock(path: &Path, _owner: Owner) -> io::Result<Option<File>> {
    for _ in 0..4 {
        let (file, _) = open_checked(OpenOptions::new().read(true).write(true).create(true), path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        let again = match open_read(path) {
            Ok((again, _)) => again,
            // The name went in between: the next round makes it again.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        match again.try_lock() {
            Err(fs::TryLockError::WouldBlock) => return Ok(Some(file)),
            // Another file is at the name now: that lock is let go with
            // its handle, and the next round takes the name's file.
            Ok(()) => {}
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
    Err(refused("the folder"))
}
