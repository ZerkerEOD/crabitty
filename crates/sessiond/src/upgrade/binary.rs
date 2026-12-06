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
//!    others, and executable;
//! 4. when the file's own folder lets other accounts add names (the sticky
//!    exception of 2), the file has exactly one name. The sticky bit keeps
//!    others from removing our entry, but once that entry is gone (an
//!    install removed or replaced it) anyone who may write the folder can
//!    put a new name there, and a hard link to a file of root's or ours
//!    would pass 3. A file with a single name in such a folder was made
//!    there by root or by us.
//!
//! The path is normally the clean one the kernel gave at start: an install
//! that later replaced the file does not change it, and the upgrade then
//! starts the installed file. Linux appends " (deleted)" to
//! `/proc/self/exe` when the file was already unlinked at start (an install
//! that ran while the daemon started). That suffix is taken off
//! ([`live_path`]) and the name checked like any other: whatever is there
//! now was put there by someone the checks above trust, exactly as for a
//! file an install replaced after the start, so nobody new is trusted. A
//! name that really ends in " (deleted)" and is the file this process runs
//! is kept as it is.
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
//!
//! Every refusal is a sentence a person reads (the window shows it as it
//! is, `sessiond --upgrade` prints it): what is wrong with the program
//! file, and what to do. The daemon serves on after each of them. A Mac
//! app whose daemon was started from a copy that has since gone (a disk
//! image that was ejected, or the temporary copy macOS makes of an app
//! opened from where it was downloaded) is told to open the app from
//! Applications.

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
    let path = crabitty_pty::handover::own_executable();
    report_running_file(path.as_deref());
    path
}

/// Device and inode of the file this process runs, where the system can
/// tell even after the file's name was removed (Linux: `/proc/self/exe`
/// names the running file itself); elsewhere `None`.
fn running_file() -> Option<(u64, u64)> {
    if cfg!(target_os = "linux") {
        let m = std::fs::metadata("/proc/self/exe").ok()?;
        Some((m.dev(), m.ino()))
    } else {
        None
    }
}

/// Debug builds only (tests of an upgrade after an install): appends
/// `<pid> <device> <inode>` of the file this process runs to the file
/// `<ENV_PREFIX>_TEST_UPGRADE_EXE` names. Linux reports the running file
/// itself; macOS the file at the path the system gave (it starts a new
/// daemon by that path and checks after the hello that the path still
/// names the file it checked, [`same_file`]). The daemon is not dumpable,
/// so a test cannot read either from outside.
fn report_running_file(path: Option<&Path>) {
    use std::io::Write as _;
    if !cfg!(debug_assertions) {
        return;
    }
    let Some(out) = std::env::var_os(format!("{}_TEST_UPGRADE_EXE", crabitty_brand::ENV_PREFIX))
    else {
        return;
    };
    let id = running_file().or_else(|| {
        let m = std::fs::metadata(path?).ok()?;
        Some((m.dev(), m.ino()))
    });
    let Some((dev, ino)) = id else {
        return;
    };
    let line = format!("{} {dev} {ino}\n", std::process::id());
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(out)
        .and_then(|mut f| f.write_all(line.as_bytes()));
}

/// The suffix Linux appends to `/proc/self/exe` when the running file's
/// name was removed.
const REMOVED: &str = " (deleted)";

/// The name an upgrade checks for `recorded` (module comment): `recorded`
/// itself, unless it ends in " (deleted)" and is not the running file
/// (`running`: its device and inode, where known), in which case the name
/// without the suffix.
fn live_path(recorded: &Path, running: Option<(u64, u64)>) -> PathBuf {
    use std::os::unix::ffi::OsStrExt as _;
    let Some(stem) = recorded
        .as_os_str()
        .as_bytes()
        .strip_suffix(REMOVED.as_bytes())
    else {
        return recorded.to_path_buf();
    };
    // A file that really has this name and is the one running.
    if let Ok(m) = std::fs::symlink_metadata(recorded)
        && running.is_none_or(|r| r == (m.dev(), m.ino()))
    {
        return recorded.to_path_buf();
    }
    PathBuf::from(std::ffi::OsStr::from_bytes(stem))
}

/// Whether `path` lies in the temporary copy macOS makes of an app opened
/// from where it was downloaded ("App Translocation": a folder named
/// `AppTranslocation` under `/private/var/folders`).
fn translocated(path: &Path) -> bool {
    path.starts_with("/private/var/folders")
        && path
            .components()
            .any(|c| c.as_os_str() == "AppTranslocation")
}

/// The end of a refusal that leaves everything as it was.
fn serves_on() -> &'static str {
    "Nothing was changed: the session daemon goes on serving your sessions, and it uses the \
     installed program the next time it starts."
}

/// The refusal for a program file that is no longer where the daemon was
/// started from (or, on macOS, lies in a temporary copy of the app).
fn gone(path: &Path, mac: bool) -> String {
    let p = path.display();
    let name = crabitty_brand::PRODUCT_NAME;
    if !mac {
        return format!(
            "The session daemon's program {p} is no longer there, so the session daemon cannot \
             be updated while it runs. Install {name} to the same place again and try again, \
             or let your sessions end: the session daemon then starts from the installed \
             program the next time."
        );
    }
    let start = if translocated(path) {
        format!(
            "The session daemon was started from a temporary copy that macOS made of {name} \
             ({p}), so it cannot be updated while it runs."
        )
    } else {
        format!(
            "The session daemon was started from {p}, which is no longer there, so it cannot \
             be updated while it runs."
        )
    };
    format!(
        "{start} Quit {name} and open it again from Applications. Your sessions keep running \
         on the older build; once they have ended, the session daemon starts from Applications."
    )
}

/// Checks the program file at `path` (module comment) and opens it for
/// execution. `started` is what the daemon's start trusted
/// ([`record_start`]; empty on Linux). Each error is a sentence a person
/// reads.
pub fn verify(path: &Path, me: u32, started: &Started) -> Result<File, String> {
    verify_running(path, me, started, running_file(), cfg!(target_os = "macos"))
}

/// [`verify`] with the running file's identity (`running`, for
/// [`live_path`]) and the system's wording (`mac`) given.
fn verify_running(
    recorded: &Path,
    me: u32,
    started: &Started,
    running: Option<(u64, u64)>,
    mac: bool,
) -> Result<File, String> {
    let name = crabitty_brand::PRODUCT_NAME;
    let plain = |p: &Path| {
        p.is_absolute()
            && p.parent().is_some()
            && !p
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    };
    let not_plain = || {
        format!(
            "The session daemon's program path {} is not a plain absolute path, so it cannot \
             start that program again. {}",
            recorded.display(),
            serves_on()
        )
    };
    if !plain(recorded) {
        return Err(not_plain());
    }
    // Taking off " (deleted)" may leave `..` as the last name.
    let path = live_path(recorded, running);
    if !plain(&path) {
        return Err(not_plain());
    }
    let shown = path.display();
    if mac && translocated(&path) {
        return Err(gone(&path, true));
    }
    // From `/` down; the first folder that fails is named.
    match chain::check_parent_chain_started(&path, &Policy::executable(me), started) {
        Ok(()) => {}
        Err(chain::ChainError {
            problem: chain::Problem::Missing,
            ..
        }) => return Err(gone(&path, mac)),
        Err(e) => {
            return Err(format!(
                "The session daemon was not updated, because {e}: it only starts a program \
                 whose folders no other account can change. {}",
                serves_on()
            ));
        }
    }
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(gone(&path, mac)),
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
            return Err(format!(
                "{shown} is a symbolic link, and the session daemon only starts its program \
                 from the file itself. {}",
                serves_on()
            ));
        }
        Err(e) => {
            return Err(format!(
                "The session daemon's program {shown} cannot be opened ({e}). {}",
                serves_on()
            ));
        }
    };
    let m = f.metadata().map_err(|e| {
        format!(
            "The session daemon's program {shown} cannot be checked ({e}). {}",
            serves_on()
        )
    })?;
    if !m.is_file() {
        return Err(format!("{shown} is not a program file. {}", serves_on()));
    }
    if !trusted_owner(m.uid(), me, started) {
        return Err(format!(
            "{shown} belongs to another account, so the session daemon does not start it. \
             Install {name} again from your own account, then try again."
        ));
    }
    if m.mode() & GO_WRITE != 0 {
        return Err(format!(
            "{shown} can be changed by other accounts, so the session daemon does not start it. \
             Make it changeable by you alone (chmod go-w), then try again."
        ));
    }
    if m.mode() & 0o111 == 0 {
        return Err(format!(
            "{shown} is not marked as a program that can be run, so the session daemon does not \
             start it. Install {name} again, then try again."
        ));
    }
    if m.nlink() != 1 && others_add_names(&path, started) {
        return Err(format!(
            "{shown} has more than one name, in a folder where other accounts can add names, so \
             the session daemon cannot tell who put it there and does not start it. Install \
             {name} in a folder only you or the system can change, then try again."
        ));
    }
    Ok(f)
}

/// Whether accounts the start did not trust may add names to the folder of
/// `path` (module comment, rule 4): it is writable by group or others,
/// which the chain check accepts only for a sticky folder, and not one
/// whose group the start already trusted (`Started`, macOS).
fn others_add_names(path: &Path, started: &Started) -> bool {
    let Some(dir) = path.parent() else {
        return true;
    };
    let Ok(m) = std::fs::symlink_metadata(dir) else {
        return true;
    };
    let meta = chain::Meta::of(&m);
    meta.mode & GO_WRITE != 0 && !started.trusts_group_write(dir, &meta)
}

/// Whether `path` still names `checked` (the file [`verify`] opened): the
/// same device and inode, not a link. macOS runs the path, not the
/// descriptor; this is asked once the new daemon said hello.
pub fn same_file(path: &Path, checked: &File) -> Result<(), String> {
    let changed = || {
        format!(
            "{} was replaced while the session daemon was being updated, so the update stopped \
             and the session daemon goes on serving your sessions. Try again.",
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

    /// By its real path: `/tmp` is a link on macOS, which the check
    /// refuses, so the tests would skip there.
    fn private_dir() -> PathBuf {
        crate::testing::private_root()
            .unwrap()
            .canonicalize()
            .unwrap()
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
        assert!(e.contains("was replaced while the session daemon"), "{e}");
        std::fs::remove_file(&p).unwrap();
        assert!(same_file(&p, &f).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn id_of(p: &Path) -> (u64, u64) {
        let m = std::fs::symlink_metadata(p).unwrap();
        (m.dev(), m.ino())
    }

    fn id_open(f: &File) -> (u64, u64) {
        let m = f.metadata().unwrap();
        (m.dev(), m.ino())
    }

    /// No file in these tests: the running file is "elsewhere".
    const ELSEWHERE: Option<(u64, u64)> = Some((u64::MAX, u64::MAX));

    /// Broken, this shows the name Linux gives a daemon whose program file
    /// was removed (" (deleted)" at the end) still being refused although
    /// a trusted file sits at the name without the suffix; a link, a file
    /// of an account that is not trusted, or nothing at that name being
    /// accepted (or refused without saying what to do); or a file that
    /// really has the suffix in its name and is the running one being
    /// passed over.
    #[test]
    fn a_removed_programs_name_is_checked_without_its_suffix() {
        let root = private_dir();
        let ok = exe(&root, 0o700);
        if verify(&ok, me(), &Started::default()).is_err() {
            eprintln!("skipped: the private root's ancestors are not trusted here");
            return;
        }
        let none = Started::default();
        let recorded = root.join("daemon (deleted)");
        let f = verify_running(&recorded, me(), &none, ELSEWHERE, false).unwrap();
        assert_eq!(
            id_open(&f),
            id_of(&ok),
            "the name without the suffix is opened"
        );

        // Taking the suffix off never yields `..`.
        let e =
            verify_running(&root.join(".. (deleted)"), me(), &none, ELSEWHERE, false).unwrap_err();
        assert!(e.contains("not a plain absolute path"), "{e}");

        // Nothing at the name: the sentence says what to do.
        std::fs::remove_file(&ok).unwrap();
        let e = verify_running(&recorded, me(), &none, ELSEWHERE, false).unwrap_err();
        assert!(e.contains("is no longer there"), "{e}");
        assert!(
            e.contains(&format!(
                "Install {} to the same place again",
                crabitty_brand::PRODUCT_NAME
            )),
            "{e}"
        );
        let e = verify_running(&recorded, me(), &none, ELSEWHERE, true).unwrap_err();
        assert!(
            e.contains(&format!(
                "Quit {} and open it again from Applications.",
                crabitty_brand::PRODUCT_NAME
            )),
            "{e}"
        );

        // A link at the name: refused, even to a trusted file.
        let target = root.join("target");
        std::fs::write(&target, b"\x7fELF").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&target, &ok).unwrap();
        let e = verify_running(&recorded, me(), &none, ELSEWHERE, false).unwrap_err();
        assert!(e.contains("symbolic link"), "{e}");
        std::fs::remove_file(&ok).unwrap();

        // A daemon of another account: our file is not its own.
        let ok = exe(&root, 0o700);
        if me() != 0 {
            assert!(
                verify_running(&recorded, me().wrapping_add(1), &none, ELSEWHERE, false).is_err()
            );
        }

        // A file that really has the suffix in its name: kept when it is
        // the running file, passed over when it is not.
        std::fs::write(&recorded, b"\x7fELF-real").unwrap();
        std::fs::set_permissions(&recorded, std::fs::Permissions::from_mode(0o700)).unwrap();
        let running = Some(id_of(&recorded));
        let f = verify_running(&recorded, me(), &none, running, false).unwrap();
        assert_eq!(id_open(&f), id_of(&recorded));
        let f = verify_running(&recorded, me(), &none, ELSEWHERE, false).unwrap();
        assert_eq!(id_open(&f), id_of(&ok));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Broken, this shows a program file with a second name in a folder
    /// where other accounts may add names (a sticky folder such as /tmp)
    /// being started: there a hard link made by anyone to a file of root's
    /// or ours would pass every other check once our own name was removed.
    /// Also shows the same file refused in a folder only we can write.
    #[test]
    fn a_program_with_two_names_where_others_add_names_is_refused() {
        let root = private_dir();
        let ok = exe(&root, 0o700);
        if verify(&ok, me(), &Started::default()).is_err() {
            eprintln!("skipped: the private root's ancestors are not trusted here");
            return;
        }
        let none = Started::default();
        let open = root.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let inside = exe(&open, 0o700);
        assert!(verify(&inside, me(), &none).is_ok(), "one name");
        let twin = open.join("twin");
        std::fs::hard_link(&inside, &twin).unwrap();
        for p in [&inside, &twin] {
            let e = verify(p, me(), &none).unwrap_err();
            assert!(e.contains("more than one name"), "{e}");
        }
        // The removed-name case in that folder: the same rule.
        let recorded = open.join("daemon (deleted)");
        let e = verify_running(&recorded, me(), &none, ELSEWHERE, false).unwrap_err();
        assert!(e.contains("more than one name"), "{e}");
        std::fs::remove_file(&twin).unwrap();
        assert!(verify_running(&recorded, me(), &none, ELSEWHERE, false).is_ok());
        // In a folder only we can write, a second name changes nothing.
        std::fs::hard_link(&ok, root.join("twin")).unwrap();
        assert!(verify(&ok, me(), &none).is_ok(), "a private folder");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Broken, this shows a Mac daemon started from the temporary copy
    /// macOS makes of a downloaded app being started again from there (the
    /// older build) instead of the person being told to open the app from
    /// Applications, or an ordinary path taken for such a copy.
    #[test]
    fn a_daemon_from_a_temporary_copy_of_the_app_is_told_to_open_it_from_applications() {
        let copy = Path::new(
            "/private/var/folders/ab/cd0123/T/AppTranslocation/0A1B2C3D/d/App.app/Contents/MacOS/daemon",
        );
        assert!(translocated(copy));
        assert!(!translocated(Path::new(
            "/Applications/App.app/Contents/MacOS/daemon"
        )));
        assert!(!translocated(Path::new("/tmp/AppTranslocation/daemon")));
        let e = verify_running(copy, me(), &Started::default(), None, true).unwrap_err();
        let name = crabitty_brand::PRODUCT_NAME;
        assert!(e.contains("a temporary copy that macOS made"), "{e}");
        assert!(
            e.contains(&format!("Quit {name} and open it again from Applications.")),
            "{e}"
        );
        // Elsewhere the same path is simply missing, with the wording of
        // that system.
        let e = gone(copy, false);
        assert!(!e.contains("Applications"), "{e}");
    }
}
