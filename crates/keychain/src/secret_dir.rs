//! `<state>/secrets/`: the directory the `file` and `systemd-creds`
//! backends keep their files in (`docs/specs/remote-sessions.md` 18.1,
//! 18.3).
//!
//! - The state directory must be ours, a real directory (not a symbolic
//!   link) and not writable by group or others; `secrets/` is created
//!   0700 and must be ours, a real directory, with no group or other
//!   permission at all. Anything else is refused, naming the path, and
//!   nothing is repaired.
//! - Every file is opened relative to the checked directory's descriptor
//!   with `O_NOFOLLOW`, so a symbolic link planted in `secrets/` is
//!   refused rather than followed, and no path is checked and then
//!   reopened. A file must be a regular file, ours, with no group or
//!   other permission; it is written 0600 through a temporary file and an
//!   atomic rename.
//! - File names: `<service>~<name><ext>` with every byte outside
//!   `[A-Za-z0-9._-]` (and a leading `.`) written as `%XX`, so the mapping
//!   is one-to-one, `~` separates the two parts, no entry starts with `.`
//!   (temporary files do), and a name never contains `/`. A pair whose
//!   file name would exceed 255 bytes is refused.

use std::io::{Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use zeroize::Zeroizing;

use crate::KeychainError;

/// The directory under the state directory.
pub const DIR_NAME: &str = "secrets";
/// Longest file name.
const NAME_MAX: usize = 255;

static TEMP: AtomicU64 = AtomicU64::new(0);

fn push_enc(out: &mut String, s: &str) {
    for (i, b) in s.bytes().enumerate() {
        let plain = b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || (b == b'.' && i > 0);
        if plain {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
}

/// The file name prefix of every entry of `service`.
pub(crate) fn service_prefix(service: &str) -> String {
    let mut s = String::new();
    push_enc(&mut s, service);
    s.push('~');
    s
}

/// The file name of `(service, name)` with extension `ext`.
pub(crate) fn file_name(service: &str, name: &str, ext: &str) -> Result<String, KeychainError> {
    let mut s = service_prefix(service);
    push_enc(&mut s, name);
    s.push_str(ext);
    if s.len() > NAME_MAX {
        return Err(KeychainError::Invalid(
            "the service and name are too long for a file name".into(),
        ));
    }
    Ok(s)
}

fn failed(path: &Path, what: &str) -> KeychainError {
    KeychainError::Failed(format!("{}: {what}", path.display()))
}

fn io_failed(path: &Path, e: Errno) -> KeychainError {
    if e == Errno::LOOP {
        return failed(path, "is a symbolic link; refused");
    }
    failed(path, &std::io::Error::from(e).to_string())
}

fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// `<state>/secrets/`.
#[derive(Clone, Debug)]
pub struct SecretDir {
    state: PathBuf,
    dir: PathBuf,
}

impl SecretDir {
    /// The secrets directory of `state_dir`.
    pub fn new(state_dir: &Path) -> Self {
        Self {
            state: state_dir.to_path_buf(),
            dir: state_dir.join(DIR_NAME),
        }
    }

    /// Its path.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    fn open_checked(path: &Path, at: Option<&OwnedFd>, name: &str) -> Result<OwnedFd, Errno> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match at {
            Some(fd) => rustix::fs::openat(fd, name, flags, Mode::empty()),
            None => rustix::fs::open(path, flags, Mode::empty()),
        }
    }

    /// Opens and checks the directory; `None` when it does not exist and
    /// `create` is false.
    fn open(&self, create: bool) -> Result<Option<OwnedFd>, KeychainError> {
        if !self.state.is_absolute() {
            return Err(failed(&self.state, "the state directory is not absolute"));
        }
        let state = Self::open_checked(&self.state, None, "").map_err(|e| match e {
            Errno::NOTDIR => failed(&self.state, "is not a directory (or is a symbolic link)"),
            e => io_failed(&self.state, e),
        })?;
        let st = rustix::fs::fstat(&state).map_err(|e| io_failed(&self.state, e))?;
        if st.st_uid != uid() {
            return Err(failed(&self.state, "is not owned by this user"));
        }
        if st.st_mode & 0o022 != 0 {
            return Err(failed(&self.state, "is writable by group or others"));
        }
        let dir = match Self::open_checked(&self.dir, Some(&state), DIR_NAME) {
            Ok(fd) => fd,
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(Errno::NOENT) => {
                match rustix::fs::mkdirat(&state, DIR_NAME, Mode::from_raw_mode(0o700)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(e) => return Err(io_failed(&self.dir, e)),
                }
                Self::open_checked(&self.dir, Some(&state), DIR_NAME)
                    .map_err(|e| io_failed(&self.dir, e))?
            }
            Err(Errno::NOTDIR) => {
                return Err(failed(
                    &self.dir,
                    "is not a directory (or is a symbolic link)",
                ));
            }
            Err(e) => return Err(io_failed(&self.dir, e)),
        };
        let st = rustix::fs::fstat(&dir).map_err(|e| io_failed(&self.dir, e))?;
        if st.st_uid != uid() {
            return Err(failed(&self.dir, "is not owned by this user"));
        }
        if st.st_mode & 0o077 != 0 {
            return Err(failed(
                &self.dir,
                "has group or other permissions (it must be 0700)",
            ));
        }
        Ok(Some(dir))
    }

    /// Checks (and creates) the directory.
    pub fn check(&self) -> Result<(), KeychainError> {
        self.open(true).map(|_| ())
    }

    /// The contents of `file`, at most `cap` bytes; `None` when absent.
    pub(crate) fn read(
        &self,
        file: &str,
        cap: usize,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeychainError> {
        let Some(dir) = self.open(false)? else {
            return Ok(None);
        };
        let path = self.dir.join(file);
        let fd = match rustix::fs::openat(
            &dir,
            file,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(io_failed(&path, e)),
        };
        let st = rustix::fs::fstat(&fd).map_err(|e| io_failed(&path, e))?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(failed(&path, "is not a regular file; refused"));
        }
        if st.st_uid != uid() {
            return Err(failed(&path, "is not owned by this user; refused"));
        }
        if st.st_mode & 0o077 != 0 {
            return Err(failed(
                &path,
                "has group or other permissions (it must be 0600); refused",
            ));
        }
        if u64::try_from(st.st_size).unwrap_or(u64::MAX) > cap as u64 {
            return Err(failed(&path, "is too large; refused"));
        }
        let mut buf = Zeroizing::new(Vec::new());
        std::fs::File::from(fd)
            .take(cap as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| failed(&path, &e.to_string()))?;
        if buf.len() > cap {
            return Err(failed(&path, "is too large; refused"));
        }
        Ok(Some(buf))
    }

    /// Whether `file` exists (as anything). Used by the Linux-only
    /// `systemd_creds` store.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn exists(&self, file: &str) -> bool {
        let Ok(Some(dir)) = self.open(false) else {
            return false;
        };
        rustix::fs::statat(&dir, file, AtFlags::SYMLINK_NOFOLLOW).is_ok()
    }

    /// Replaces `file` with `data`, 0600, atomically.
    pub(crate) fn write(&self, file: &str, data: &[u8]) -> Result<(), KeychainError> {
        let dir = self
            .open(true)?
            .ok_or_else(|| failed(&self.dir, "missing"))?;
        let path = self.dir.join(file);
        let temp = format!(
            ".tmp-{}-{}",
            std::process::id(),
            TEMP.fetch_add(1, Ordering::Relaxed)
        );
        let fd = rustix::fs::openat(
            &dir,
            temp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|e| io_failed(&path, e))?;
        let written = (|| {
            rustix::fs::fchmod(&fd, Mode::from_raw_mode(0o600))?;
            let mut f = std::fs::File::from(fd);
            f.write_all(data)
                .map_err(|e| e.raw_os_error().map_or(Errno::IO, Errno::from_raw_os_error))?;
            f.sync_all()
                .map_err(|e| e.raw_os_error().map_or(Errno::IO, Errno::from_raw_os_error))?;
            rustix::fs::renameat(&dir, temp.as_str(), &dir, file)?;
            rustix::fs::fsync(&dir)
        })();
        if let Err(e) = written {
            let _ = rustix::fs::unlinkat(&dir, temp.as_str(), AtFlags::empty());
            return Err(io_failed(&path, e));
        }
        Ok(())
    }

    /// Removes `file`; whether it existed.
    pub(crate) fn remove(&self, file: &str) -> Result<bool, KeychainError> {
        let Some(dir) = self.open(false)? else {
            return Ok(false);
        };
        match rustix::fs::unlinkat(&dir, file, AtFlags::empty()) {
            Ok(()) => Ok(true),
            Err(Errno::NOENT) => Ok(false),
            Err(e) => Err(io_failed(&self.dir.join(file), e)),
        }
    }

    /// The entry names (not temporary files).
    pub(crate) fn list(&self) -> Result<Vec<String>, KeychainError> {
        let Some(dir) = self.open(false)? else {
            return Ok(Vec::new());
        };
        let entries = rustix::fs::Dir::read_from(&dir).map_err(|e| io_failed(&self.dir, e))?;
        let mut out = Vec::new();
        for e in entries {
            let e = e.map_err(|e| io_failed(&self.dir, e))?;
            if let Ok(n) = e.file_name().to_str()
                && !n.starts_with('.')
            {
                out.push(n.to_owned());
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_one_to_one_and_safe() {
        assert_eq!(
            file_name("io.example.App.plugin.a", "token", ".secret").unwrap(),
            "io.example.App.plugin.a~token.secret"
        );
        assert_eq!(
            file_name(".hidden", "a~b/c d", ".cred").unwrap(),
            "%2Ehidden~a%7Eb%2Fc%20d.cred"
        );
        assert_ne!(
            file_name("a~b", "c", "").unwrap(),
            file_name("a", "b~c", "").unwrap()
        );
        assert_eq!(file_name("ü", "x", "").unwrap(), "%C3%BC~x");
        assert!(file_name(&"s".repeat(200), &"n".repeat(60), ".secret").is_err());
        assert!(service_prefix("a").starts_with("a~"));
    }
}
