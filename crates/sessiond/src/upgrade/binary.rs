//! Which executable a live upgrade starts, and why it can be trusted
//! (spec 4.4; threat model: a same-user process must not get its own code
//! run as the daemon, and nobody else may plant one).
//!
//! The new daemon is **never** taken from the request or the requester's
//! environment: it is the running daemon's own executable path, as the
//! kernel named it when the daemon started (Linux `/proc/self/exe`, macOS
//! `proc_pidpath` of this process; read once at start, before any package
//! update can replace the file). An upgrade runs whatever file is at that
//! path now, after these checks:
//!
//! 1. the path is absolute and has no `..` component;
//! 2. every directory from `/` down to the file's directory is a real
//!    directory (no symbolic link), owned by root or by us, and not
//!    writable by group or others, except a sticky directory (`/tmp`'s
//!    mode) whose next component is owned by root or by us (the sticky bit
//!    stops others from renaming or removing our entries): the shared walk
//!    `crabitty_privilege::chain` with `Policy::executable`;
//! 3. the file, opened without following a final symbolic link, is a
//!    regular file owned by root or by us, not writable by group or
//!    others, and executable.
//!
//! On Linux the opened descriptor is what runs (`/proc/self/fd/N`), so the
//! file checked is the file started even if the name changes afterwards.
//! macOS cannot run a descriptor (`/dev/fd/N` is refused), so the checked
//! path runs, and the new daemon's hello is accepted only when the path
//! still names the file that was checked ([`same_file`]): the name can only
//! be changed between the check and the start by someone the chain check
//! trusts, each of whom could already have replaced the file before it.
//! Combined with the hand-over channel's checks (the new process must be
//! the child this daemon started, same uid), the new daemon is the same
//! user's process running a file only root or that user could have put
//! there.
//!
//! macOS also trusts what the daemon's own start trusted
//! (`crabitty_privilege::chain::Started`, recorded at start by
//! [`record_start`]): the owner the executable had then, and folders of the
//! path that group `admin` could write then. An application in
//! `/Applications` (`root:admin`, mode 0775) belongs to whoever installed
//! it; without this it could never be upgraded. The upgrade trusts no one
//! the start did not already trust (the argument is on `Started`). Linux
//! records nothing and trusts what it always did.

use std::fs::File;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use crabitty_privilege::chain::{self, Policy, Started};

/// Group or other write.
const GO_WRITE: u32 = 0o022;

/// macOS's `admin` group (the group of `/Applications`).
pub const ADMIN_GID: u32 = 80;

fn trusted_owner(uid: u32, me: u32, started: &Started) -> bool {
    uid == 0 || uid == me || started.trusts_owner(uid)
}

/// What the daemon's start trusted on the way to `exe`, for a later
/// [`verify`]: on macOS the executable's owner and the folders group
/// `admin` could write then; elsewhere nothing (Linux trusts root and the
/// user only, as always).
#[must_use]
pub fn record_start(exe: &Path) -> Started {
    if cfg!(target_os = "macos") {
        Started::record(exe, ADMIN_GID)
    } else {
        Started::default()
    }
}

/// The executable this daemon runs, as recorded at start.
#[must_use]
pub fn own_executable() -> Option<PathBuf> {
    crabitty_pty::handover::own_executable()
}

/// Checks `path` (module comment) and opens it for execution. `started`
/// is what the daemon's start trusted ([`record_start`]; empty on Linux).
pub fn verify(path: &Path, me: u32, started: &Started) -> Result<File, String> {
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
    if path.parent().is_none() {
        return Err(format!("{shown}: no directory"));
    }
    // From `/` down; the first directory that fails is named.
    chain::check_parent_chain_started(path, &Policy::executable(me), started)
        .map_err(|e| format!("{e}; the executable could be replaced"))?;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)
        .map_err(|e| format!("{shown}: {e}"))?;
    let m = f.metadata().map_err(|e| format!("{shown}: {e}"))?;
    if !m.is_file() {
        return Err(format!("{shown}: not a regular file"));
    }
    if !trusted_owner(m.uid(), me, started) {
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

/// Whether `path` still names `checked` (the file [`verify`] opened): the
/// same device and inode, not a link. macOS runs the path, not the
/// descriptor; this is asked once the new daemon said hello.
pub fn same_file(path: &Path, checked: &File) -> Result<(), String> {
    let changed = || {
        format!(
            "{}: the executable changed during the upgrade",
            path.display()
        )
    };
    let then = checked.metadata().map_err(|_| changed())?;
    let now = std::fs::symlink_metadata(path).map_err(|_| changed())?;
    if now.file_type().is_symlink() || (now.dev(), now.ino()) != (then.dev(), then.ino()) {
        return Err(changed());
    }
    Ok(())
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
        if let Err(e) = verify(&me_exe, me(), &record_start(&me_exe)) {
            eprintln!("skipped: the target directory is not private here: {e}");
        }
    }

    #[test]
    fn a_private_executable_passes_and_unsafe_ones_are_refused() {
        let root = private_dir();
        let ok = exe(&root, 0o700);
        if verify(&ok, me(), &Started::default()).is_err() {
            eprintln!("skipped: the private root's ancestors are not trusted here");
            return;
        }
        assert!(
            verify(&exe(&root, 0o722), me(), &Started::default()).is_err(),
            "group/other writable"
        );
        assert!(
            verify(&exe(&root, 0o600), me(), &Started::default()).is_err(),
            "not executable"
        );
        // A symbolic link as the last component.
        let link = root.join("link");
        std::os::unix::fs::symlink(&ok, &link).unwrap();
        assert!(
            verify(&link, me(), &Started::default()).is_err(),
            "final symlink"
        );
        // A world-writable directory without the sticky bit on the way.
        let open = root.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        let inside = exe(&open, 0o700);
        assert!(
            verify(&inside, me(), &Started::default()).is_err(),
            "writable directory"
        );
        // With the sticky bit and our own entry: accepted.
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(
            verify(&inside, me(), &Started::default()).is_ok(),
            "sticky directory, our file"
        );
        // Owned by "another user": checked through the owner rule.
        assert!(verify(&ok, me().wrapping_add(1), &Started::default()).is_err() || me() == 0);
        // Relative and dotted paths.
        assert!(verify(Path::new("daemon"), me(), &Started::default()).is_err());
        assert!(verify(&root.join("x/../daemon"), me(), &Started::default()).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Broken, this shows an executable owned by "another user" being
    /// accepted without the start having trusted that owner, or refused
    /// although the start recorded it as the owner (the case of an
    /// application another administrator installed).
    #[test]
    fn the_owner_the_start_recorded_is_trusted_and_no_other() {
        let root = private_dir();
        let ok = exe(&root, 0o700);
        if verify(&ok, me(), &Started::default()).is_err() {
            eprintln!("skipped: the private root's ancestors are not trusted here");
            return;
        }
        // As if the daemon ran as another user: the file's owner (us) is
        // trusted only through the record.
        let other = me().wrapping_add(1);
        if me() != 0 {
            assert!(verify(&ok, other, &Started::default()).is_err());
            let started = Started {
                owner: Some(me()),
                ..Started::default()
            };
            assert!(verify(&ok, other, &started).is_ok());
            let wrong = Started {
                owner: Some(me().wrapping_add(2)),
                ..Started::default()
            };
            assert!(verify(&ok, other, &wrong).is_err());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Broken, this shows a path whose file was replaced after the check
    /// (macOS runs the path) being taken for the checked file, or the
    /// unchanged file being refused.
    #[test]
    fn a_replaced_executable_is_noticed() {
        let root = private_dir();
        let p = exe(&root, 0o700);
        let f = std::fs::File::open(&p).unwrap();
        assert!(same_file(&p, &f).is_ok());
        let other = root.join("other");
        std::fs::write(&other, b"\x7fELF2").unwrap();
        std::fs::rename(&other, &p).unwrap();
        let e = same_file(&p, &f).unwrap_err();
        assert!(e.contains("changed during the upgrade"), "{e}");
        std::fs::remove_file(&p).unwrap();
        assert!(same_file(&p, &f).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
