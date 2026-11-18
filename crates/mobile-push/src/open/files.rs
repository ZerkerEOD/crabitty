//! The state-file discipline of the phone (mobile spec 6.3, Phase 6 spec
//! 17): a file is read only when it is a regular file (never through a
//! link), at most its cap; it is written atomically (a temporary file in
//! the same directory, flushed, then renamed over the old one). A damaged
//! file is refused and never repaired.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

/// The phone's own state directory under `<state>` (6.3).
pub const MOBILE_DIR: &str = "mobile";

/// `<state>/mobile/<name>`.
#[must_use]
pub fn path(state_dir: &Path, name: &str) -> PathBuf {
    state_dir.join(MOBILE_DIR).join(name)
}

/// The file's bytes; `Ok(None)` when it does not exist. A link, a
/// directory, a device or a file over `cap` bytes is `InvalidData`.
pub fn read(p: &Path, cap: usize) -> io::Result<Option<Vec<u8>>> {
    let meta = match fs::symlink_metadata(p) {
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
    if meta.len() > cap as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "over its cap"));
    }
    let f = fs::File::open(p)?;
    let mut out = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    // `take` keeps a file that grew after the check within the cap.
    f.take(cap as u64 + 1).read_to_end(&mut out)?;
    if out.len() > cap {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "over its cap"));
    }
    Ok(Some(out))
}

/// Writes `bytes` to `p` atomically, creating its directory (0700 on
/// Unix) when absent. A link where the file should be is replaced by the
/// rename, never followed.
pub fn write_atomic(p: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = p
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no directory"))?;
    create_dir(dir)?;
    let name = p
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".tmp-{}", std::process::id()));
    let tmp = dir.join(tmp_name);
    let _ = fs::remove_file(&tmp);
    let result = (|| {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, p)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Creates `dir` and its parents (0700 on Unix); refuses a link.
pub fn create_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_dir() => return Ok(()),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a directory",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        b.mode(0o700);
    }
    b.create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "mpush-files-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn reads_regular_files_within_the_cap_only() {
        let d = temp("read");
        let p = path(&d, "a.json");
        assert_eq!(read(&p, 10).unwrap(), None);
        write_atomic(&p, b"12345").unwrap();
        assert_eq!(read(&p, 10).unwrap().unwrap(), b"12345");
        assert!(read(&p, 4).is_err());
        #[cfg(unix)]
        {
            let l = path(&d, "link.json");
            std::os::unix::fs::symlink(&p, &l).unwrap();
            assert!(read(&l, 10).is_err(), "a link is refused");
            // Writing over a link replaces the link, never the target.
            write_atomic(&l, b"x").unwrap();
            assert_eq!(read(&p, 10).unwrap().unwrap(), b"12345");
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(read(&d.join(MOBILE_DIR), 10).is_err(), "a directory");
        let _ = fs::remove_dir_all(&d);
    }
}
