//! Start-up hardening (spec 4.3): the uid rule, `PR_SET_DUMPABLE 0`, `RLIMIT_CORE 0`, `umask 077`, inherited descriptors closed, `SIGPIPE` ignored; directory checks (spec 18.1).
//!
//! Owner: WP-DAEMON (spec 26.3).
//!
//! - [`check_uids`] refuses a process whose real and effective uids
//!   differ (`crabitty_privilege::uid`). Root itself may run a service of
//!   its own; what changes then is in [`crate::root`].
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
//!   0700. The daemon refuses to start otherwise, naming the path. As
//!   root every folder from `/` down passes the chain check instead, and
//!   missing ones are made only after the existing part passed.

use std::path::{Path, PathBuf};

use crate::DaemonError;

/// The uid rule on two values: real and effective uid must agree (no
/// set-user-id start, no half-changed identity).
pub fn uid_rule(u: crabitty_privilege::uid::Uids) -> Result<(), DaemonError> {
    crabitty_privilege::uid::rule(u).map_err(DaemonError::Privilege)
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

/// The uid rule applied to this process. Windows has no uids: it passes.
pub fn check_uids() -> Result<(), DaemonError> {
    match crabitty_privilege::uid::current() {
        Some(u) => uid_rule(u),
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

/// A detached daemon's standard output and error go to `/dev/null`: the
/// first statement after a successful bind (`actor::run_daemon`, the
/// upgradable `upgrade::run::run`), never under `--foreground`, where a
/// unit's journal takes the output. Before the bind a refusal still
/// reaches whoever started the daemon (a terminal, or the starting
/// client's pipe); from the bind on a client can connect and then closes
/// that pipe, so nothing may be written to it after this point. Nothing
/// is written between the bind and this call. Best effort: a failure
/// leaves the streams as they were. Elsewhere: nothing.
pub fn quiet_standard_streams() {
    #[cfg(unix)]
    if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
        let _ = rustix::stdio::dup2_stdout(&null);
        let _ = rustix::stdio::dup2_stderr(&null);
    }
}

/// Descriptors above 2 this process holds (Linux: `/proc/self/fd`; macOS:
/// `/dev/fd`, not run on a Mac yet; the listing's own descriptor is left
/// out). Elsewhere: none known.
#[must_use]
pub fn inherited_fds() -> Vec<i32> {
    #[cfg(target_os = "linux")]
    {
        open_fds_in(Path::new("/proc/self/fd"))
    }
    // macOS's `/dev/fd` is its descriptor file system (`fdesc`), which
    // lists every open descriptor of the process that reads it, not only 0
    // to 2 as FreeBSD's does without `fdescfs` (from memory of `fd(4)`;
    // not verified on a Mac).
    #[cfg(target_os = "macos")]
    {
        open_fds_in(Path::new("/dev/fd"))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Vec::new()
    }
}

/// The descriptors above 2 a folder of descriptor numbers lists for this
/// process, ascending; nothing when it cannot be read. The listing's own
/// descriptor is open while the folder is read and closed after: it is
/// dropped by asking again for each number whether it still exists.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_fds_in(dir: &Path) -> Vec<i32> {
    let mut fds: Vec<i32> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
            .filter(|&n| n > 2)
            .collect(),
        Err(_) => Vec::new(),
    };
    // The directory listing's descriptor was closed when `rd` dropped.
    fds.retain(|n| dir.join(n.to_string()).exists());
    fds.sort_unstable();
    fds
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
///
/// As root each of them passes the chain check from `/` down first and
/// missing folders are made only below folders that passed
/// ([`ensure_root_dirs`]); a failure is [`DaemonError::Privilege`] naming
/// the first component that failed.
pub fn check_daemon_dirs(state: &Path) -> Result<Vec<PathBuf>, DaemonError> {
    let dirs = [
        state.to_path_buf(),
        state.join("sessiond"),
        state.join("secrets"),
    ];
    #[cfg(unix)]
    if crabitty_privilege::uid::is_root() {
        ensure_root_dirs(&dirs, &crabitty_privilege::chain::Policy::root())?;
        return Ok(dirs.to_vec());
    }
    for d in &dirs {
        ensure_private_dir(d).map_err(|_| DaemonError::UnsafePath(d.clone()))?;
    }
    Ok(dirs.to_vec())
}

/// The state folders of a root service under `policy` (root's; tests
/// pass their own): each through `crabitty_privilege::chain::
/// ensure_dir_chain`, then the leaf checks of [`check_dir`] (mode without
/// group or other write, ours).
#[cfg(unix)]
pub fn ensure_root_dirs(
    dirs: &[PathBuf],
    policy: &crabitty_privilege::chain::Policy,
) -> Result<(), DaemonError> {
    for d in dirs {
        crabitty_privilege::chain::ensure_dir_chain(d, policy)
            .map_err(|e| DaemonError::Privilege(crate::root::untrusted(&e)))?;
        check_dir(d).map_err(|_| DaemonError::UnsafePath(d.clone()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn differing_uids_are_refused_and_root_alone_is_not() {
        use crabitty_privilege::uid::Uids;
        let both = |real, effective| uid_rule(Uids { real, effective });
        // Root with both uids 0 may start (what changes is in `root`).
        assert!(both(0, 0).is_ok());
        assert!(both(1000, 1000).is_ok());
        for (r, e) in [(1000, 0), (0, 1000), (1000, 1001)] {
            match both(r, e) {
                Err(DaemonError::Privilege(m)) => {
                    assert!(m.contains(&format!("(real {r}, effective {e})")), "{m}");
                }
                other => panic!("{other:?}"),
            }
        }
        // The test runner is not a set-user-id program.
        assert!(check_uids().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn root_state_folders_are_made_only_below_folders_that_pass() {
        use std::os::unix::fs::PermissionsExt as _;
        let me = current_euid().unwrap();
        let policy = crabitty_privilege::chain::Policy::executable(me);
        let root = tmp("rootdirs");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        if crabitty_privilege::chain::check_dir_chain(&root, &policy).is_err() {
            eprintln!("skipped: the temporary folder's chain does not pass here");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let state = root.join("home").join("state");
        let dirs = [state.clone(), state.join("sessiond"), state.join("secrets")];
        ensure_root_dirs(&dirs, &policy).unwrap();
        for d in &dirs {
            let mode = std::fs::metadata(d).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", d.display());
        }
        // A folder above that others can write: refused, named, and the
        // missing folder below is not made.
        std::fs::remove_dir(state.join("secrets")).unwrap();
        std::fs::set_permissions(root.join("home"), std::fs::Permissions::from_mode(0o777))
            .unwrap();
        match ensure_root_dirs(&dirs, &policy) {
            Err(DaemonError::Privilege(m)) => {
                assert!(m.contains(&root.join("home").display().to_string()), "{m}");
            }
            other => panic!("{other:?}"),
        }
        assert!(!state.join("secrets").exists());
        std::fs::set_permissions(root.join("home"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        std::fs::remove_dir_all(&root).unwrap();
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

    /// The listing macOS reads, run here too: Linux has `/dev/fd` as a link
    /// to `/proc/self/fd`. Written to run unchanged on both.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn dev_fd_lists_open_descriptors_above_two() {
        if !Path::new("/dev/fd").exists() {
            eprintln!("skipped: this system has no /dev/fd");
            return;
        }
        let f = std::fs::File::open("/dev/null").unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&f);
        let fds = open_fds_in(Path::new("/dev/fd"));
        assert!(fds.contains(&fd), "{fds:?} lacks {fd}");
        assert!(fds.iter().all(|&n| n > 2));
        assert!(fds.windows(2).all(|w| w[0] < w[1]), "{fds:?}");
        // (Not checked after `drop`: tests on other threads may reuse the
        // number at once.)
        drop(f);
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
