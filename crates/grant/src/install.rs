//! Install ids (spec 4.1, 14.2, 17): 16 random bytes per installation,
//! created at first need, never derived from a key or from hardware, so
//! the entitlement side cannot link a device to its grant subject.
//!
//! The file holds 32 lowercase hex digits and a newline (33 bytes; not a
//! secret). It follows the Phase 5 file discipline (remote-sessions spec
//! 18.1; supporter-services spec 17): the directory must be ours, not a
//! symbolic link and not writable by group or others (created 0700 when
//! missing); the file is read without following links and only when it is
//! a regular file, ours and private (no group or other bits); it is
//! created atomically (a new 0600 file in the same directory, written and
//! synced, then hard-linked to the name, which fails rather than replace
//! anything already there). A planted, linked, loose or damaged file is
//! refused, never repaired or replaced: the caller turns off the feature
//! that needs it (17).

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::Path;

/// The file's exact length: 32 hex digits and a newline.
const FILE_LEN: usize = 33;

fn refused(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("install id {}: {why}", path.display()),
    )
}

fn with_path(path: &Path, e: &io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("install id {}: {e}", path.display()))
}

#[cfg(unix)]
fn my_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Creates `dir` (and missing parents) with mode 0700, then checks it.
fn ensure_dir(dir: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(dir).is_err() {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            b.mode(0o700);
        }
        b.create(dir).map_err(|e| with_path(dir, &e))?;
    }
    let m = std::fs::symlink_metadata(dir).map_err(|e| with_path(dir, &e))?;
    if m.file_type().is_symlink() {
        return Err(refused(dir, "the directory is a symbolic link"));
    }
    if !m.is_dir() {
        return Err(refused(dir, "not a directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if m.uid() != my_uid() {
            return Err(refused(dir, "the directory is owned by another user"));
        }
        if m.mode() & 0o022 != 0 {
            return Err(refused(dir, "the directory is writable by group or others"));
        }
    }
    Ok(())
}

/// Opens `path` for reading without following a symbolic link (and
/// without blocking on a planted FIFO).
fn open_nofollow(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags};
        match rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => Ok(File::from(fd)),
            Err(e) if e == rustix::io::Errno::LOOP => Err(refused(path, "a symbolic link")),
            Err(e) => Err(io::Error::from(e)),
        }
    }
    #[cfg(not(unix))]
    {
        let m = std::fs::symlink_metadata(path)?;
        if m.file_type().is_symlink() {
            return Err(refused(path, "a symbolic link"));
        }
        File::open(path)
    }
}

/// Reads an existing install id file; `NotFound` when there is none.
fn read_existing(path: &Path) -> io::Result<[u8; 16]> {
    let f = open_nofollow(path)?;
    let m = f.metadata().map_err(|e| with_path(path, &e))?;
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
    if m.len() != FILE_LEN as u64 {
        return Err(refused(path, "damaged (length)"));
    }
    let mut b = Vec::with_capacity(FILE_LEN);
    f.take(FILE_LEN as u64 + 1)
        .read_to_end(&mut b)
        .map_err(|e| with_path(path, &e))?;
    decode(&b).ok_or_else(|| refused(path, "damaged (content)"))
}

/// 32 lowercase hex digits and `\n`.
fn decode(b: &[u8]) -> Option<[u8; 16]> {
    let (hex, nl) = b.split_at_checked(FILE_LEN - 1)?;
    if nl != b"\n" {
        return None;
    }
    hermitty_relay_client::encoding::hex_decode::<16>(std::str::from_utf8(hex).ok()?)
}

fn encode(id: &[u8; 16]) -> Vec<u8> {
    let mut b = hermitty_relay_client::encoding::hex_encode(id).into_bytes();
    b.push(b'\n');
    b
}

/// Creates the file with a fresh id unless one appears meanwhile; returns
/// the id the file holds afterwards.
fn create(dir: &Path, path: &Path) -> io::Result<[u8; 16]> {
    let id = hermitty_crypto::random::<16>()
        .map_err(|e| io::Error::other(format!("install id: no random source: {e}")))?;
    let tag = hermitty_crypto::random::<8>()
        .map_err(|e| io::Error::other(format!("install id: no random source: {e}")))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("install-id");
    let tmp = dir.join(format!(
        ".{name}.{}.tmp",
        hermitty_relay_client::encoding::hex_encode(&tag)
    ));
    let written = (|| -> io::Result<()> {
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
        f.write_all(&encode(&id))?;
        f.sync_all()
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(with_path(path, &e));
    }
    // A hard link never replaces an existing name (a link planted between
    // the read and here stays, and is then refused by the read below).
    let linked = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => {
            #[cfg(unix)]
            if let Ok(d) = File::open(dir) {
                let _ = d.sync_all();
            }
            Ok(id)
        }
        // Another process created it first: theirs is the id.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => read_existing(path),
        Err(e) => Err(with_path(path, &e)),
    }
}

pub(crate) fn install_id(path: &Path) -> io::Result<[u8; 16]> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .ok_or_else(|| refused(path, "no directory"))?;
    ensure_dir(dir)?;
    match read_existing(path) {
        Ok(id) => Ok(id),
        Err(e) if e.kind() == io::ErrorKind::NotFound => create(dir, path),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_encoding_is_strict() {
        let id = [0xab; 16];
        assert_eq!(decode(&encode(&id)), Some(id));
        let good = encode(&id);
        assert_eq!(good.len(), FILE_LEN);
        let mut upper = good.clone();
        upper[0] = b'A';
        assert_eq!(decode(&upper), None);
        assert_eq!(decode(&good[..32]), None);
        let mut crlf = good[..32].to_vec();
        crlf.extend_from_slice(b"\r\n");
        assert_eq!(decode(&crlf), None);
    }
}
