//! Start-up hardening (spec 4.3): refuse root, `PR_SET_DUMPABLE 0`, `RLIMIT_CORE 0`, `umask 077`, inherited descriptors closed, `SIGPIPE` ignored; directory checks (spec 18.1).
//!
//! Owner: WP-DAEMON (spec 26.3).
//!
//! - [`refuse_root`] is the policy (uid 0 refused); [`check_not_root`]
//!   applies it to this process.
//! - [`harden_process`] makes the process-local changes. `SIGPIPE` needs
//!   nothing: the Rust runtime of every Unix executable already ignores it
//!   before `main` (std's documented default, changed only by the unstable
//!   `-Zon-broken-pipe`), so a write to a closed socket is an error, never
//!   a signal.
//! - Closing inherited descriptors needs `close(2)` on a raw number, which
//!   has no safe wrapper; the session executable does it (its
//!   `daemon.rs`, one `unsafe` block with its argument) from the list
//!   [`inherited_fds`] gives.
//! - [`check_dir`] and [`check_daemon_dirs`] are the directory checks of
//!   18.1: every directory the daemon uses must be ours, not a symbolic
//!   link and not writable by group or others; missing ones are created
//!   0700. The daemon refuses to start otherwise, naming the path.

use std::path::{Path, PathBuf};

use crate::DaemonError;

/// The root policy (spec 4.3): uid 0 is refused (no setuid, no
/// capabilities, no privileged helper anywhere).
pub fn refuse_root(euid: u32) -> Result<(), DaemonError> {
    if euid == 0 {
        Err(DaemonError::Root)
    } else {
        Ok(())
    }
}

/// This process's effective uid (Unix).
#[must_use]
pub fn current_euid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(rustix::process::geteuid().as_raw())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Refuses to run as root (spec 4.3). Windows' elevated-token check is not
/// built in this package (it needs a token query through FFI; see the
/// package report): on Windows this passes.
pub fn check_not_root() -> Result<(), DaemonError> {
    match current_euid() {
        Some(uid) => refuse_root(uid),
        None => Ok(()),
    }
}

/// One step of [`harden_process`] and how it went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// What (`"dumpable"`, `"core-limit"`, `"umask"`).
    pub what: &'static str,
    /// `Err` with the reason when the call failed (logged; the daemon
    /// still starts: none of these is a boundary, spec 4.3).
    pub result: Result<(), String>,
}

/// The process-local hardening of spec 4.3: no core dumps (`PR_SET_DUMPABLE
/// 0` on Linux, `RLIMIT_CORE 0`) and `umask 077`. Returns what was done.
#[must_use]
pub fn harden_process() -> Vec<Step> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut out = Vec::new();
    #[cfg(target_os = "linux")]
    out.push(Step {
        what: "dumpable",
        result: rustix::process::set_dumpable_behavior(
            rustix::process::DumpableBehavior::NotDumpable,
        )
        .map_err(|e| e.to_string()),
    });
    #[cfg(unix)]
    {
        out.push(Step {
            what: "core-limit",
            result: rustix::process::setrlimit(
                rustix::process::Resource::Core,
                rustix::process::Rlimit {
                    current: Some(0),
                    maximum: Some(0),
                },
            )
            .map_err(|e| e.to_string()),
        });
        rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
        out.push(Step {
            what: "umask",
            result: Ok(()),
        });
    }
    out
}

/// Descriptors above 2 this process holds (Linux: `/proc/self/fd`; the
/// listing's own descriptor is left out). Elsewhere: none known.
#[must_use]
pub fn inherited_fds() -> Vec<i32> {
    #[cfg(target_os = "linux")]
    {
        let mut fds: Vec<i32> = match std::fs::read_dir("/proc/self/fd") {
            Ok(rd) => rd
                .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
                .filter(|&n| n > 2)
                .collect(),
            Err(_) => Vec::new(),
        };
        // The directory listing's descriptor was closed when `rd` dropped.
        fds.retain(|n| Path::new(&format!("/proc/self/fd/{n}")).exists());
        fds.sort_unstable();
        fds
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Why a directory failed the checks of 18.1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirProblem {
    /// A symbolic link (refused, never followed).
    Symlink,
    /// Not a directory.
    NotDirectory,
    /// Owned by another uid.
    NotOurs(u32),
    /// Writable by group or others (the mode).
    Writable(u32),
    /// Could not be read or created (the error).
    Io(String),
}

/// Checks one directory with `lstat` (spec 18.1): a real directory, ours,
/// not writable by group or others. Windows: exists and is a directory
/// (the profile directory's ACL is the boundary there; type-checked only).
pub fn check_dir(path: &Path) -> Result<(), DirProblem> {
    let md = std::fs::symlink_metadata(path).map_err(|e| DirProblem::Io(e.to_string()))?;
    if md.file_type().is_symlink() {
        return Err(DirProblem::Symlink);
    }
    if !md.is_dir() {
        return Err(DirProblem::NotDirectory);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let Some(uid) = current_euid()
            && md.uid() != uid
        {
            return Err(DirProblem::NotOurs(md.uid()));
        }
        if md.mode() & 0o022 != 0 {
            return Err(DirProblem::Writable(md.mode() & 0o7777));
        }
    }
    Ok(())
}

/// Creates `path` (0700) and its missing parents, then [`check_dir`]s it.
/// An existing directory is never repaired: a bad one is refused.
pub fn ensure_private_dir(path: &Path) -> Result<(), DirProblem> {
    if std::fs::symlink_metadata(path).is_err() {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            b.mode(0o700);
        }
        b.create(path).map_err(|e| DirProblem::Io(e.to_string()))?;
    }
    check_dir(path)
}

/// The daemon's directories under the state directory (spec 18.1):
/// `<state>`, `<state>/sessiond` and `<state>/secrets`, created 0700 when
/// missing and checked. Returns them in that order; the first failure is
/// [`DaemonError::UnsafePath`] naming the path.
pub fn check_daemon_dirs(state: &Path) -> Result<Vec<PathBuf>, DaemonError> {
    let dirs = [
        state.to_path_buf(),
        state.join("sessiond"),
        state.join("secrets"),
    ];
    for d in &dirs {
        ensure_private_dir(d).map_err(|_| DaemonError::UnsafePath(d.clone()))?;
    }
    Ok(dirs.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uid_zero_is_refused() {
        assert!(matches!(refuse_root(0), Err(DaemonError::Root)));
        assert!(refuse_root(1000).is_ok());
        assert!(refuse_root(1).is_ok());
        // The test runner is never root on the CI host; if it were, the
        // daemon would refuse it and this says so.
        if current_euid().is_some_and(|u| u != 0) {
            assert!(check_not_root().is_ok());
        }
    }

    #[cfg(unix)]
    fn tmp(tag: &str) -> PathBuf {
        let mut b = [0u8; 8];
        getrandom::getrandom(&mut b).unwrap();
        let p = std::env::temp_dir().join(format!("sd-hard-{tag}-{}", u64::from_le_bytes(b)));
        std::fs::create_dir(&p).unwrap();
        p
    }

    #[cfg(unix)]
    #[test]
    fn directory_checks_refuse_links_files_and_writable_modes() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tmp("dirs");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = root.join("state");
        let made = check_daemon_dirs(&state).unwrap();
        assert_eq!(made.len(), 3);
        for d in &made {
            let mode = std::fs::metadata(d).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", d.display());
        }
        // Group-writable: refused, never repaired.
        std::fs::set_permissions(
            state.join("secrets"),
            std::fs::Permissions::from_mode(0o770),
        )
        .unwrap();
        match check_daemon_dirs(&state) {
            Err(DaemonError::UnsafePath(p)) => assert_eq!(p, state.join("secrets")),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            check_dir(&state.join("secrets")),
            Err(DirProblem::Writable(0o770))
        );
        std::fs::set_permissions(
            state.join("secrets"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        // A symbolic link in place of a directory: refused.
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::remove_dir(state.join("sessiond")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, state.join("sessiond")).unwrap();
        assert_eq!(check_dir(&state.join("sessiond")), Err(DirProblem::Symlink));
        assert!(matches!(
            check_daemon_dirs(&state),
            Err(DaemonError::UnsafePath(p)) if p == state.join("sessiond")
        ));
        // A file: refused.
        std::fs::remove_file(state.join("sessiond")).unwrap();
        std::fs::write(state.join("sessiond"), b"x").unwrap();
        assert_eq!(
            check_dir(&state.join("sessiond")),
            Err(DirProblem::NotDirectory)
        );
        // Others' write bit on the state directory itself.
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o757)).unwrap();
        assert!(matches!(check_dir(&state), Err(DirProblem::Writable(_))));
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inherited_fds_lists_open_descriptors_above_two() {
        let f = std::fs::File::open("/proc/self/status").unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&f);
        let fds = inherited_fds();
        assert!(fds.contains(&fd), "{fds:?} lacks {fd}");
        assert!(fds.iter().all(|&n| n > 2));
        // (Not checked after `drop`: tests on other threads may reuse the
        // number at once.)
        drop(f);
    }

    /// The process hardening, checked in a child process so the test
    /// runner's own umask and dump flag stay as they were: the child is
    /// this test binary re-run with one test and a marker variable.
    #[cfg(target_os = "linux")]
    #[test]
    fn harden_process_sets_dumpable_core_limit_and_umask() {
        const MARK: &str = "SESSIOND_HARDENING_CHILD";
        if std::env::var_os(MARK).is_some() {
            let steps = harden_process();
            assert!(steps.iter().all(|s| s.result.is_ok()), "{steps:?}");
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            assert!(
                status
                    .lines()
                    .any(|l| l.split_whitespace().collect::<Vec<_>>() == ["Umask:", "0077"]),
                "{status}"
            );
            let limits = std::fs::read_to_string("/proc/self/limits").unwrap();
            let core = limits
                .lines()
                .find(|l| l.starts_with("Max core file size"))
                .unwrap();
            let cols: Vec<&str> = core.split_whitespace().collect();
            assert_eq!(&cols[4..6], ["0", "0"], "{core}");
            assert_eq!(
                rustix::process::dumpable_behavior().unwrap(),
                rustix::process::DumpableBehavior::NotDumpable
            );
            // A closed descriptor is no longer listed. Checked here, in a
            // child running this one test, where no other test thread can
            // reuse the number between the close and the listing.
            let f = std::fs::File::open("/proc/self/status").unwrap();
            let fd = std::os::fd::AsRawFd::as_raw_fd(&f);
            assert!(inherited_fds().contains(&fd));
            drop(f);
            assert!(
                !inherited_fds().contains(&fd),
                "a closed descriptor is still listed"
            );
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args([
                "--exact",
                "hardening::tests::harden_process_sets_dumpable_core_limit_and_umask",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(MARK, "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    }
}
