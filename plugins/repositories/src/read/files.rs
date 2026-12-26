//! The screen's own folder and files: made for this account alone,
//! replaced whole by a rename, read with a size limit.

use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

/// The screen's state folder (`<state>/repositories`); `None` when this
/// account has no state folder.
#[must_use]
pub fn state_folder() -> Option<PathBuf> {
    crabitty_config::dirs::AppDirs::from_env().map(|d| d.state.join("repositories"))
}

/// Makes `dir` (and its parents) for this account alone. A link or
/// something that is not a folder is refused.
///
/// # Errors
/// When it cannot be made, or something else is there.
pub fn make_private(dir: &Path) -> io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)?;
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::other("it is not a folder"));
    }
    Ok(())
}

/// The empty folder given to git in place of a repository's hooks: made
/// 0700 below `state`, and refused when anything is in it.
///
/// # Errors
/// When it cannot be made or is not empty.
pub fn empty_folder(state: &Path) -> io::Result<PathBuf> {
    make_private(state)?;
    let dir = state.join("empty");
    make_private(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    if std::fs::read_dir(&dir)?.next().is_some() {
        return Err(io::Error::other("it is not empty"));
    }
    Ok(dir)
}

/// Reads a regular file of at most `max` bytes; `None` for anything else.
#[must_use]
pub fn read(path: &Path, max: u64) -> Option<Vec<u8>> {
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut out = Vec::new();
    let file = std::fs::File::open(path).ok()?;
    file.take(max + 1).read_to_end(&mut out).ok()?;
    (out.len() as u64 <= max).then_some(out)
}

/// Replaces `dir/name` with `bytes` (0600), by a rename.
///
/// # Errors
/// When the folder or the file cannot be written.
pub fn replace(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    make_private(dir)?;
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    // Left by a process with this number that did not end well.
    let _ = std::fs::remove_file(&tmp);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let written = (|| {
        let mut f = o.open(&tmp)?;
        f.write_all(bytes)?;
        f.flush()?;
        drop(f);
        std::fs::rename(&tmp, dir.join(name))
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

#[cfg(test)]
pub(crate) mod testing {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A folder for one test, removed with it.
    pub struct Temp(PathBuf);

    impl Temp {
        /// Makes it.
        pub fn new(name: &str) -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let base = std::fs::canonicalize(std::env::temp_dir()).expect("a temporary folder");
            // Windows' long form is not what a person writes.
            let base = PathBuf::from(
                base.to_string_lossy()
                    .strip_prefix(r"\\?\")
                    .map_or_else(|| base.to_string_lossy().into_owned(), str::to_owned),
            );
            let dir = base.join(format!("reposcreen-{}-{n}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("the test's folder");
            Self(dir)
        }

        /// Its path.
        pub fn path(&self) -> &Path {
            &self.0
        }

        /// Makes a folder below it (`a/b/c`).
        pub fn dir(&self, rel: &str) -> PathBuf {
            let p = rel.split('/').fold(self.0.clone(), |p, c| p.join(c));
            std::fs::create_dir_all(&p).expect("a folder of the test");
            p
        }

        /// Writes a file below it, with its folders.
        pub fn file(&self, rel: &str, text: &str) -> PathBuf {
            let p = rel.split('/').fold(self.0.clone(), |p, c| p.join(c));
            std::fs::create_dir_all(p.parent().expect("a parent")).expect("a folder of the test");
            std::fs::write(&p, text).expect("a file of the test");
            p
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::Temp;
    use super::*;

    // Broken, hook files put into our folder would run with every git
    // command of the screen.
    #[test]
    fn the_empty_folder_is_private_and_empty() {
        let t = Temp::new("empty");
        let state = t.path().join("s");
        let dir = empty_folder(&state).expect("made");
        assert_eq!(dir, state.join("empty"));
        assert!(empty_folder(&state).is_ok(), "a second time");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for d in [&state, &dir] {
                let mode = std::fs::metadata(d).expect("made").permissions().mode();
                assert_eq!(mode & 0o777, 0o700);
            }
        }
        std::fs::write(dir.join("post-checkout"), "x").expect("written");
        assert!(empty_folder(&state).is_err());
    }

    // Broken, the kept answers would be readable by other accounts, a half
    // written file could be left, or a huge file would be read whole.
    #[test]
    fn files_are_replaced_whole_and_read_with_a_limit() {
        let t = Temp::new("files");
        let dir = t.path().join("s");
        replace(&dir, "a.json", b"one").expect("written");
        replace(&dir, "a.json", b"two").expect("replaced");
        assert_eq!(read(&dir.join("a.json"), 3).as_deref(), Some(&b"two"[..]));
        assert_eq!(read(&dir.join("a.json"), 2), None);
        assert_eq!(read(&dir.join("none"), 9), None);
        assert_eq!(read(&dir, 9), None, "a folder is not a file");
        assert_eq!(std::fs::read_dir(&dir).expect("there").count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(dir.join("a.json")).expect("there");
            assert_eq!(m.permissions().mode() & 0o777, 0o600);
        }
    }
}
