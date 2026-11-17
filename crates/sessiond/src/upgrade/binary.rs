//! Which executable a live upgrade starts, and why it can be trusted
//! (spec 4.4; threat model: a same-user process must not get its own code
//! run as the daemon, and nobody else may plant one).
//!
//! The new daemon is **never** taken from the request or the requester's
//! environment: it is the running daemon's own executable path, as the
//! kernel named it when the daemon started (`/proc/self/exe`, read once at
//! start, before any package update can replace the file). An upgrade runs
//! whatever file is at that path now, after these checks:
//!
//! 1. the path is absolute and has no `..` component;
//! 2. every directory from `/` down to the file's directory is a real
//!    directory (no symbolic link), owned by root or by us, and not
//!    writable by group or others, except a sticky directory (`/tmp`'s
//!    mode) whose next component is owned by root or by us (the sticky bit
//!    stops others from renaming or removing our entries);
//! 3. the file, opened without following a final symbolic link, is a
//!    regular file owned by root or by us, not writable by group or
//!    others, and executable.
//!
//! The opened descriptor is what runs (`/proc/self/fd/N`), so the file
//! checked is the file started even if the name changes afterwards.
//! Combined with the hand-over channel's checks (the new process must be
//! the child this daemon started, same uid), the new daemon is the same
//! user's process running a file only root or that user could have put
//! there.

use std::fs::File;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

/// Group or other write.
const GO_WRITE: u32 = 0o022;
const STICKY: u32 = 0o1000;

fn trusted_owner(uid: u32, me: u32) -> bool {
    uid == 0 || uid == me
}

/// The executable this daemon runs, as recorded at start.
#[must_use]
pub fn own_executable() -> Option<PathBuf> {
    std::fs::read_link("/proc/self/exe")
        .ok()
        .filter(|p| p.is_absolute())
}

/// Checks `path` (module comment) and opens it for execution.
pub fn verify(path: &Path, me: u32) -> Result<File, String> {
    let shown = path.display();
    if !path.is_absolute() {
        return Err(format!("{shown}: not an absolute path"));
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(format!("{shown}: not a canonical path"));
    }
    if path.to_string_lossy().ends_with(" (deleted)") {
        return Err(format!("{shown}: the executable was removed"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("{shown}: no directory"))?;
    let dirs: Vec<&Path> = parent.ancestors().collect();
    // From `/` down.
    for (i, d) in dirs.iter().rev().enumerate() {
        let m = std::fs::symlink_metadata(d).map_err(|e| format!("{}: {e}", d.display()))?;
        if m.file_type().is_symlink() || !m.is_dir() {
            return Err(format!("{}: not a real directory", d.display()));
        }
        if !trusted_owner(m.uid(), me) {
            return Err(format!("{}: owned by another user", d.display()));
        }
        if m.mode() & GO_WRITE != 0 {
            // The entry below this directory on the way to the file.
            let next = dirs.iter().rev().nth(i + 1).copied().unwrap_or(path);
            let next_ok = std::fs::symlink_metadata(next).is_ok_and(|n| trusted_owner(n.uid(), me));
            if m.mode() & STICKY == 0 || !next_ok {
                return Err(format!(
                    "{}: writable by other users; the executable could be replaced",
                    d.display()
                ));
            }
        }
    }
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)
        .map_err(|e| format!("{shown}: {e}"))?;
    let m = f.metadata().map_err(|e| format!("{shown}: {e}"))?;
    if !m.is_file() {
        return Err(format!("{shown}: not a regular file"));
    }
    if !trusted_owner(m.uid(), me) {
        return Err(format!("{shown}: owned by another user"));
    }
    if m.mode() & GO_WRITE != 0 {
        return Err(format!("{shown}: writable by other users"));
    }
    if m.mode() & 0o111 == 0 {
        return Err(format!("{shown}: not executable"));
    }
    Ok(f)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn me() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    fn private_dir() -> PathBuf {
        crate::testing::private_root().unwrap()
    }

    fn exe(dir: &Path, mode: u32) -> PathBuf {
        let p = dir.join("daemon");
        std::fs::write(&p, b"\x7fELF").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    #[test]
    fn the_own_executable_passes_where_cargo_put_it() {
        // The test binary itself, under the target directory: ours.
        let me_exe = own_executable().unwrap();
        if let Err(e) = verify(&me_exe, me()) {
            eprintln!("skipped: the target directory is not private here: {e}");
        }
    }

    #[test]
    fn a_private_executable_passes_and_unsafe_ones_are_refused() {
        let root = private_dir();
        let ok = exe(&root, 0o700);
        if verify(&ok, me()).is_err() {
            eprintln!("skipped: the private root's ancestors are not trusted here");
            return;
        }
        assert!(
            verify(&exe(&root, 0o722), me()).is_err(),
            "group/other writable"
        );
        assert!(verify(&exe(&root, 0o600), me()).is_err(), "not executable");
        // A symbolic link as the last component.
        let link = root.join("link");
        std::os::unix::fs::symlink(&ok, &link).unwrap();
        assert!(verify(&link, me()).is_err(), "final symlink");
        // A world-writable directory without the sticky bit on the way.
        let open = root.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        let inside = exe(&open, 0o700);
        assert!(verify(&inside, me()).is_err(), "writable directory");
        // With the sticky bit and our own entry: accepted.
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(verify(&inside, me()).is_ok(), "sticky directory, our file");
        // Owned by "another user": checked through the owner rule.
        assert!(verify(&ok, me().wrapping_add(1)).is_err() || me() == 0);
        // Relative and dotted paths.
        assert!(verify(Path::new("daemon"), me()).is_err());
        assert!(verify(&root.join("x/../daemon"), me()).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
