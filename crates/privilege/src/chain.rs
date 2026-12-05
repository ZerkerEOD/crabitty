//! The chain check: whether a path can be trusted by a process that runs
//! with more rights than the accounts that could have written it.
//!
//! Rule for each component, from the root folder down (see [`rule_dir`]
//! and [`rule_file`]):
//!
//! 1. it is not a symbolic link (never followed);
//! 2. it is a folder (the last component of a file: a regular file);
//! 3. it is owned by root, or by the one other uid the [`Policy`] trusts;
//! 4. it has no write bit for group or others. Only a policy that allows
//!    it (the live upgrade's executable) accepts a sticky folder (`/tmp`'s
//!    mode) whose next component is trusted: the sticky bit stops others
//!    from renaming or removing that entry.
//!
//! Folders are checked with `lstat`; a file is opened without following
//! a final link and checked on the open descriptor, so the file checked
//! is the file read. When every folder above a name is owned by a trusted
//! uid and writable by nobody else, nobody else can replace what the name
//! points to between the check and the use.
//!
//! Nothing here makes a folder before the part of the path that exists
//! has passed; [`ensure_dir_chain`] then makes each missing folder alone,
//! mode 0700, and checks it again.
//!
//! [`Started`] widens one walk, the live upgrade's executable check on
//! macOS, by what the start of the process already trusted ([`Started`]
//! says why that adds nobody).

use std::fmt;
use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};

/// Group or other write.
const GO_WRITE: u32 = 0o022;
/// The sticky bit.
const STICKY: u32 = 0o1000;

/// Whom a walk trusts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// The one uid trusted besides root (root's own policy: 0).
    pub also: u32,
    /// Whether a sticky folder writable by others is accepted when its
    /// next component is trusted.
    pub sticky: bool,
}

impl Policy {
    /// A root process: root only, no exception for sticky folders.
    #[must_use]
    pub const fn root() -> Self {
        Self {
            also: 0,
            sticky: false,
        }
    }

    /// The live upgrade's executable: root or `me`, sticky folders
    /// accepted when the next entry is root's or ours.
    #[must_use]
    pub const fn executable(me: u32) -> Self {
        Self {
            also: me,
            sticky: true,
        }
    }

    /// Whether `uid` may own a component.
    #[must_use]
    pub fn trusts(&self, uid: u32) -> bool {
        uid == 0 || uid == self.also
    }
}

/// What a component is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A folder.
    Dir,
    /// A regular file.
    File,
    /// A symbolic link.
    Link,
    /// Anything else (a socket, a device, a pipe).
    Other,
}

/// What the rule looks at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    /// The owner.
    pub uid: u32,
    /// The owning group (read only by a walk with [`Started`]).
    pub gid: u32,
    /// The mode bits (type bits included or not; only the permission and
    /// sticky bits are read).
    pub mode: u32,
    /// What it is.
    pub kind: Kind,
}

impl Meta {
    /// From `lstat` or `fstat` metadata.
    #[must_use]
    pub fn of(m: &Metadata) -> Self {
        let t = m.file_type();
        let kind = if t.is_symlink() {
            Kind::Link
        } else if t.is_dir() {
            Kind::Dir
        } else if t.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        Self {
            uid: m.uid(),
            gid: m.gid(),
            mode: m.mode(),
            kind,
        }
    }
}

/// Group write only (no write for others).
const G_WRITE: u32 = 0o020;
/// Write for others.
const O_WRITE: u32 = 0o002;

/// What the start of a long-running process already trusted on the path
/// of its own executable, recorded once at that start ([`Started::record`])
/// and used again when the process later starts that path anew (the live
/// upgrade on macOS, where an application in `/Applications` belongs to
/// whoever installed it, and `/Applications` itself is `root:admin`, mode
/// 0775).
///
/// A walk with it also trusts:
///
/// - as an owner, [`Started::owner`]: the account that owned the
///   executable when the process started;
/// - a folder writable by its group (never one writable by others) when
///   that folder, with that group, was already writable by the group
///   [`Started::group`] names at the start ([`Started::group_dirs`]).
///
/// Why this trusts no one the start did not already trust: the process
/// runs the file that was at this path when it started. Whoever owned that
/// file then, and every member of a group that could write a folder of the
/// path then, could have put any program there before the start, so the
/// running process may already be theirs. Trusting the same accounts for
/// the same path again gives none of them anything new. A folder that
/// became writable after the start, a folder writable by another group,
/// an owner that changed, and anything writable by others are refused as
/// before.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Started {
    /// The executable's owner at the start.
    pub owner: Option<u32>,
    /// The group whose write bit [`Started::group_dirs`] were recorded
    /// with.
    pub group: Option<u32>,
    /// The folders above the executable that were owned by `group`,
    /// writable by it and not by others at the start.
    pub group_dirs: Vec<PathBuf>,
}

impl Started {
    /// Records what the start trusts on the way to `file` for the group
    /// `group`: the file's owner and the folders above it writable by
    /// `group` only. Nothing is recorded for a path that is not absolute
    /// and canonical; a folder that cannot be read is left out (so it is
    /// not trusted later).
    #[must_use]
    pub fn record(file: &Path, group: u32) -> Self {
        let Ok(mut dirs) = components(file) else {
            return Self::default();
        };
        dirs.pop();
        let owner = std::fs::symlink_metadata(file).ok().map(|m| m.uid());
        let group_dirs = dirs
            .into_iter()
            .filter(|d| {
                std::fs::symlink_metadata(d)
                    .is_ok_and(|m| m.is_dir() && Self::group_only(&Meta::of(&m), group))
            })
            .collect();
        Self {
            owner,
            group: Some(group),
            group_dirs,
        }
    }

    /// Whether `m` is writable by group `group` and not by others.
    fn group_only(m: &Meta, group: u32) -> bool {
        m.gid == group && m.mode & G_WRITE != 0 && m.mode & O_WRITE == 0
    }

    /// Whether `uid` may own a component, besides what the policy trusts.
    #[must_use]
    pub fn trusts_owner(&self, uid: u32) -> bool {
        self.owner == Some(uid)
    }

    /// Whether the folder `path` with metadata `m` was writable by the
    /// recorded group at the start, as it is now.
    #[must_use]
    pub fn trusts_group_write(&self, path: &Path, m: &Meta) -> bool {
        self.group
            .is_some_and(|g| Self::group_only(m, g) && self.group_dirs.iter().any(|d| d == path))
    }
}

/// Why a component failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// It does not exist.
    Missing,
    /// A symbolic link.
    Link,
    /// Not a folder.
    NotDir,
    /// Not a regular file.
    NotFile,
    /// Owned by this other uid.
    Owner(u32),
    /// Writable by group or others (these permission bits).
    Writable(u32),
    /// The path is relative or has `.` or `..` components.
    NotCanonical,
    /// It could not be looked at (the error).
    Io(String),
}

/// The first component that failed, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainError {
    /// The component.
    pub path: PathBuf,
    /// Why.
    pub problem: Problem,
}

impl fmt::Display for ChainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let p = self.path.display();
        match &self.problem {
            Problem::Missing => write!(f, "{p} does not exist"),
            Problem::Link => write!(f, "{p} is a symbolic link"),
            Problem::NotDir => write!(f, "{p} is not a folder"),
            Problem::NotFile => write!(f, "{p} is not a regular file"),
            Problem::Owner(uid) => write!(f, "{p} belongs to another account (user id {uid})"),
            Problem::Writable(mode) => {
                write!(f, "{p} can be changed by other accounts (mode {mode:o})")
            }
            Problem::NotCanonical => {
                write!(f, "{p} is not an absolute path without . or .. in it")
            }
            Problem::Io(e) => write!(f, "{p} cannot be checked: {e}"),
        }
    }
}

impl std::error::Error for ChainError {}

/// The rule for a folder. `next` is the component below it on the way
/// (only read for a policy that accepts sticky folders).
pub fn rule_dir(m: &Meta, next: Option<&Meta>, policy: &Policy) -> Result<(), Problem> {
    match m.kind {
        Kind::Link => return Err(Problem::Link),
        Kind::Dir => {}
        Kind::File | Kind::Other => return Err(Problem::NotDir),
    }
    if !policy.trusts(m.uid) {
        return Err(Problem::Owner(m.uid));
    }
    if m.mode & GO_WRITE != 0 {
        let next_ok = next.is_some_and(|n| policy.trusts(n.uid));
        if !(policy.sticky && m.mode & STICKY != 0 && next_ok) {
            return Err(Problem::Writable(m.mode & 0o7777));
        }
    }
    Ok(())
}

/// The rule for a file (the last component).
pub fn rule_file(m: &Meta, policy: &Policy) -> Result<(), Problem> {
    match m.kind {
        Kind::Link => return Err(Problem::Link),
        Kind::File => {}
        Kind::Dir | Kind::Other => return Err(Problem::NotFile),
    }
    if !policy.trusts(m.uid) {
        return Err(Problem::Owner(m.uid));
    }
    if m.mode & GO_WRITE != 0 {
        return Err(Problem::Writable(m.mode & 0o7777));
    }
    Ok(())
}

/// [`rule_dir`] for the folder `path`, also trusting what the start
/// trusted ([`Started`]).
pub fn rule_dir_started(
    path: &Path,
    m: &Meta,
    next: Option<&Meta>,
    policy: &Policy,
    started: &Started,
) -> Result<(), Problem> {
    match m.kind {
        Kind::Link => return Err(Problem::Link),
        Kind::Dir => {}
        Kind::File | Kind::Other => return Err(Problem::NotDir),
    }
    let trusted = |uid: u32| policy.trusts(uid) || started.trusts_owner(uid);
    if !trusted(m.uid) {
        return Err(Problem::Owner(m.uid));
    }
    if m.mode & GO_WRITE != 0 {
        let group_ok = started.trusts_group_write(path, m);
        let next_ok = next.is_some_and(|n| trusted(n.uid));
        let sticky_ok = policy.sticky && m.mode & STICKY != 0 && next_ok;
        if !(group_ok || sticky_ok) {
            return Err(Problem::Writable(m.mode & 0o7777));
        }
    }
    Ok(())
}

/// [`rule_file`], also trusting the owner the start trusted
/// ([`Started::owner`]). The file itself never gets the group exception.
pub fn rule_file_started(m: &Meta, policy: &Policy, started: &Started) -> Result<(), Problem> {
    match m.kind {
        Kind::Link => return Err(Problem::Link),
        Kind::File => {}
        Kind::Dir | Kind::Other => return Err(Problem::NotFile),
    }
    if !(policy.trusts(m.uid) || started.trusts_owner(m.uid)) {
        return Err(Problem::Owner(m.uid));
    }
    if m.mode & GO_WRITE != 0 {
        return Err(Problem::Writable(m.mode & 0o7777));
    }
    Ok(())
}

fn fail(path: &Path, problem: Problem) -> ChainError {
    ChainError {
        path: path.to_path_buf(),
        problem,
    }
}

/// `path` and its ancestors, from `/` down. Refuses a relative path and
/// one with `.` or `..` components.
fn components(path: &Path) -> Result<Vec<PathBuf>, ChainError> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(fail(path, Problem::NotCanonical));
    }
    let mut v: Vec<PathBuf> = path.ancestors().map(Path::to_path_buf).collect();
    v.reverse();
    Ok(v)
}

fn lstat(p: &Path) -> Result<Option<Meta>, ChainError> {
    match std::fs::symlink_metadata(p) {
        Ok(m) => Ok(Some(Meta::of(&m))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(fail(p, Problem::Io(e.to_string()))),
    }
}

/// Checks the existing folders of `dirs` in order (`after` is the entry
/// below the last one, for the sticky exception). Returns the index of
/// the first missing folder, or `dirs.len()` when all exist.
fn walk(dirs: &[PathBuf], after: Option<&Path>, policy: &Policy) -> Result<usize, ChainError> {
    walk_with(dirs, after, policy, None)
}

/// [`walk`], with what the start trusted when `started` is given.
fn walk_with(
    dirs: &[PathBuf],
    after: Option<&Path>,
    policy: &Policy,
    started: Option<&Started>,
) -> Result<usize, ChainError> {
    for (i, d) in dirs.iter().enumerate() {
        let Some(m) = lstat(d)? else {
            return Ok(i);
        };
        let next = if policy.sticky && m.mode & GO_WRITE != 0 {
            match dirs.get(i + 1).map(PathBuf::as_path).or(after) {
                Some(n) => lstat(n)?,
                None => None,
            }
        } else {
            None
        };
        match started {
            Some(s) => rule_dir_started(d, &m, next.as_ref(), policy, s),
            None => rule_dir(&m, next.as_ref(), policy),
        }
        .map_err(|p| fail(d, p))?;
    }
    Ok(dirs.len())
}

/// Every folder from `/` down to `dir` (included) passes the rule. A
/// missing folder is [`Problem::Missing`], named.
pub fn check_dir_chain(dir: &Path, policy: &Policy) -> Result<(), ChainError> {
    let dirs = components(dir)?;
    let n = walk(&dirs, None, policy)?;
    match dirs.get(n) {
        Some(missing) => Err(fail(missing, Problem::Missing)),
        None => Ok(()),
    }
}

/// [`check_dir_chain`] for the part of `dir` that exists: `Ok(true)` when
/// all of it exists, `Ok(false)` when a folder from some point down is
/// missing (everything above it passed). Makes nothing.
pub fn check_existing_chain(dir: &Path, policy: &Policy) -> Result<bool, ChainError> {
    let dirs = components(dir)?;
    Ok(walk(&dirs, None, policy)? == dirs.len())
}

/// The folders of `dir` from `/` down: the existing part checked first,
/// then each missing folder made alone with mode 0700 and checked. A
/// folder that appears between the check and `mkdir` is checked as found.
pub fn ensure_dir_chain(dir: &Path, policy: &Policy) -> Result<(), ChainError> {
    let dirs = components(dir)?;
    let first_missing = walk(&dirs, None, policy)?;
    for d in &dirs[first_missing..] {
        match DirBuilder::new().mode(0o700).create(d) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(fail(d, Problem::Io(e.to_string()))),
        }
        let m = lstat(d)?.ok_or_else(|| fail(d, Problem::Missing))?;
        rule_dir(&m, None, policy).map_err(|p| fail(d, p))?;
    }
    Ok(())
}

/// The folders above `file` pass the rule, `file` being the entry below
/// the last one (for the sticky exception). A missing folder is
/// [`Problem::Missing`].
pub fn check_parent_chain(file: &Path, policy: &Policy) -> Result<(), ChainError> {
    let mut dirs = components(file)?;
    dirs.pop();
    let n = walk(&dirs, Some(file), policy)?;
    match dirs.get(n) {
        Some(missing) => Err(fail(missing, Problem::Missing)),
        None => Ok(()),
    }
}

/// [`check_parent_chain`], also trusting what the start trusted
/// ([`Started`]).
pub fn check_parent_chain_started(
    file: &Path,
    policy: &Policy,
    started: &Started,
) -> Result<(), ChainError> {
    let mut dirs = components(file)?;
    dirs.pop();
    let n = walk_with(&dirs, Some(file), policy, Some(started))?;
    match dirs.get(n) {
        Some(missing) => Err(fail(missing, Problem::Missing)),
        None => Ok(()),
    }
}

/// Opens `file` for reading after the chain check: the folders above it
/// by `lstat`, then the file opened without following a final link and
/// without waiting (a planted pipe cannot hold the reader) and checked on
/// the open descriptor. `Ok(None)` when the file, or a folder above it,
/// does not exist (everything above that passed).
pub fn open_file(file: &Path, policy: &Policy) -> Result<Option<File>, ChainError> {
    match check_parent_chain(file, policy) {
        Ok(()) => {}
        Err(ChainError {
            problem: Problem::Missing,
            ..
        }) => return Ok(None),
        Err(e) => return Err(e),
    }
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let f = match OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(file)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
            return Err(fail(file, Problem::Link));
        }
        Err(e) => return Err(fail(file, Problem::Io(e.to_string()))),
    };
    let m = f
        .metadata()
        .map_err(|e| fail(file, Problem::Io(e.to_string())))?;
    rule_file(&Meta::of(&m), policy).map_err(|p| fail(file, p))?;
    Ok(Some(f))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn me() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    fn dir(uid: u32, mode: u32) -> Meta {
        Meta {
            uid,
            gid: 0,
            mode,
            kind: Kind::Dir,
        }
    }

    fn file(uid: u32, mode: u32) -> Meta {
        Meta {
            uid,
            gid: 0,
            mode,
            kind: Kind::File,
        }
    }

    const ROOT: Policy = Policy::root();

    #[test]
    fn the_rule_on_metadata_values() {
        // Root's own folders and files.
        assert_eq!(rule_dir(&dir(0, 0o755), None, &ROOT), Ok(()));
        assert_eq!(rule_dir(&dir(0, 0o700), None, &ROOT), Ok(()));
        assert_eq!(rule_file(&file(0, 0o644), &ROOT), Ok(()));
        // Another owner.
        assert_eq!(
            rule_dir(&dir(1000, 0o700), None, &ROOT),
            Err(Problem::Owner(1000))
        );
        assert_eq!(
            rule_file(&file(1000, 0o600), &ROOT),
            Err(Problem::Owner(1000))
        );
        // A write bit for group or others.
        assert_eq!(
            rule_dir(&dir(0, 0o775), None, &ROOT),
            Err(Problem::Writable(0o775))
        );
        assert_eq!(
            rule_dir(&dir(0, 0o757), None, &ROOT),
            Err(Problem::Writable(0o757))
        );
        assert_eq!(
            rule_file(&file(0, 0o664), &ROOT),
            Err(Problem::Writable(0o664))
        );
        // Read and search bits for others are fine.
        assert_eq!(rule_dir(&dir(0, 0o555), None, &ROOT), Ok(()));
        // Links and other kinds.
        let link = Meta {
            uid: 0,
            gid: 0,
            mode: 0o777,
            kind: Kind::Link,
        };
        assert_eq!(rule_dir(&link, None, &ROOT), Err(Problem::Link));
        assert_eq!(rule_file(&link, &ROOT), Err(Problem::Link));
        assert_eq!(rule_dir(&file(0, 0o755), None, &ROOT), Err(Problem::NotDir));
        assert_eq!(rule_file(&dir(0, 0o755), &ROOT), Err(Problem::NotFile));
        let socket = Meta {
            uid: 0,
            gid: 0,
            mode: 0o600,
            kind: Kind::Other,
        };
        assert_eq!(rule_file(&socket, &ROOT), Err(Problem::NotFile));
    }

    #[test]
    fn a_sticky_folder_passes_only_where_the_policy_allows_it() {
        let tmp = dir(0, 0o1777);
        let ours = dir(1000, 0o700);
        let theirs = dir(1001, 0o700);
        // Root's policy: never.
        assert_eq!(
            rule_dir(&tmp, Some(&dir(0, 0o700)), &ROOT),
            Err(Problem::Writable(0o1777))
        );
        // The executable's: when the next entry is trusted.
        let exe = Policy::executable(1000);
        assert_eq!(rule_dir(&tmp, Some(&ours), &exe), Ok(()));
        assert_eq!(rule_dir(&tmp, Some(&dir(0, 0o755)), &exe), Ok(()));
        assert_eq!(
            rule_dir(&tmp, Some(&theirs), &exe),
            Err(Problem::Writable(0o1777))
        );
        assert_eq!(rule_dir(&tmp, None, &exe), Err(Problem::Writable(0o1777)));
        // Writable without the sticky bit: never.
        assert_eq!(
            rule_dir(&dir(0, 0o777), Some(&ours), &exe),
            Err(Problem::Writable(0o777))
        );
        assert!(exe.trusts(0) && exe.trusts(1000) && !exe.trusts(1001));
        assert!(ROOT.trusts(0) && !ROOT.trusts(1000));
    }

    /// Broken, this shows the start's trust reaching someone the start did
    /// not trust: a folder writable by its group that was not recorded, a
    /// recorded folder now writable by others or by another group, an owner
    /// other than the recorded one, or a group-writable executable; or the
    /// recorded owner and folder being refused (an application installed
    /// in `/Applications` could not be upgraded).
    #[test]
    fn the_start_trusts_its_owner_and_its_group_folders_and_no_one_else() {
        let admin = 80;
        let apps = Path::new("/Applications");
        let started = Started {
            owner: Some(501),
            group: Some(admin),
            group_dirs: vec![apps.to_path_buf()],
        };
        // The daemon runs as 502; another administrator (501) installed it.
        let policy = Policy::executable(502);
        let group_dir = |gid: u32, mode: u32| Meta {
            uid: 0,
            gid,
            mode,
            kind: Kind::Dir,
        };
        let check = |p: &Path, m: &Meta| rule_dir_started(p, m, None, &policy, &started);
        // `/Applications` as installed: root, group admin, 0775.
        assert_eq!(check(apps, &group_dir(admin, 0o775)), Ok(()));
        // The same folder without the record: refused as before.
        assert_eq!(
            rule_dir_started(
                apps,
                &group_dir(admin, 0o775),
                None,
                &policy,
                &Started::default()
            ),
            Err(Problem::Writable(0o775))
        );
        assert_eq!(
            rule_dir(&group_dir(admin, 0o775), None, &policy),
            Err(Problem::Writable(0o775))
        );
        // Another folder writable by the group: not recorded, refused.
        assert_eq!(
            check(Path::new("/Users/Shared"), &group_dir(admin, 0o775)),
            Err(Problem::Writable(0o775))
        );
        // Writable by another group, or by others: refused.
        assert_eq!(
            check(apps, &group_dir(20, 0o775)),
            Err(Problem::Writable(0o775))
        );
        assert_eq!(
            check(apps, &group_dir(admin, 0o777)),
            Err(Problem::Writable(0o777))
        );
        // Owned by the recorded owner: trusted; by anyone else: refused.
        assert_eq!(check(Path::new("/A/x.app"), &dir(501, 0o755)), Ok(()));
        assert_eq!(
            check(Path::new("/A/x.app"), &dir(503, 0o755)),
            Err(Problem::Owner(503))
        );
        assert_eq!(
            rule_file_started(&file(501, 0o755), &policy, &started),
            Ok(())
        );
        assert_eq!(
            rule_file_started(&file(502, 0o755), &policy, &started),
            Ok(())
        );
        assert_eq!(
            rule_file_started(&file(503, 0o755), &policy, &started),
            Err(Problem::Owner(503))
        );
        // The executable itself never gets the group exception.
        let mut exe = file(501, 0o775);
        exe.gid = admin;
        assert_eq!(
            rule_file_started(&exe, &policy, &started),
            Err(Problem::Writable(0o775))
        );
        // The sticky exception still needs a trusted next entry.
        let tmp = dir(0, 0o1777);
        assert_eq!(
            rule_dir_started(
                Path::new("/tmp"),
                &tmp,
                Some(&dir(501, 0o700)),
                &policy,
                &started
            ),
            Ok(())
        );
        assert_eq!(
            rule_dir_started(
                Path::new("/tmp"),
                &tmp,
                Some(&dir(503, 0o700)),
                &policy,
                &started
            ),
            Err(Problem::Writable(0o1777))
        );
    }

    #[test]
    fn errors_name_the_path_and_say_why() {
        let e = |problem| {
            ChainError {
                path: PathBuf::from("/home/dana/.config"),
                problem,
            }
            .to_string()
        };
        assert_eq!(
            e(Problem::Owner(1000)),
            "/home/dana/.config belongs to another account (user id 1000)"
        );
        assert_eq!(
            e(Problem::Writable(0o777)),
            "/home/dana/.config can be changed by other accounts (mode 777)"
        );
        assert_eq!(e(Problem::Link), "/home/dana/.config is a symbolic link");
        assert_eq!(e(Problem::Missing), "/home/dana/.config does not exist");
    }

    /// A private folder of this test, under the system's temporary
    /// folder (sticky, so walks here use a policy with the sticky
    /// exception and "trusted = me").
    fn private(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("privilege-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        DirBuilder::new().mode(0o700).create(&p).unwrap();
        p
    }

    fn mine() -> Policy {
        Policy::executable(me())
    }

    /// Whether the folders above the temporary folder pass for us at all
    /// (a host whose temporary folder is not sticky or not root's skips).
    fn usable(base: &Path) -> bool {
        match check_dir_chain(base, &mine()) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("skipped: the temporary folder's chain does not pass here: {e}");
                false
            }
        }
    }

    #[test]
    fn the_walk_passes_a_private_tree_and_names_the_first_bad_component() {
        let base = private("walk");
        if !usable(&base) {
            return;
        }
        let a = base.join("a");
        let b = a.join("b");
        ensure_dir_chain(&b, &mine()).unwrap();
        for d in [&a, &b] {
            let m = std::fs::symlink_metadata(d).unwrap();
            assert!(m.is_dir());
            assert_eq!(m.permissions().mode() & 0o777, 0o700, "{}", d.display());
        }
        assert_eq!(check_dir_chain(&b, &mine()), Ok(()));
        assert_eq!(check_existing_chain(&b, &mine()), Ok(true));
        // A missing folder is named, and the part above it passes.
        let missing = b.join("c").join("d");
        assert_eq!(
            check_dir_chain(&missing, &mine()),
            Err(ChainError {
                path: b.join("c"),
                problem: Problem::Missing
            })
        );
        assert_eq!(check_existing_chain(&missing, &mine()), Ok(false));
        // A group-writable folder on the way: named, and nothing is made
        // below it.
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o770)).unwrap();
        let below = b.join("new");
        assert_eq!(
            ensure_dir_chain(&below, &mine()),
            Err(ChainError {
                path: a.clone(),
                problem: Problem::Writable(0o770)
            })
        );
        assert!(!below.exists(), "a folder was made below a bad one");
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o700)).unwrap();
        // A symbolic link on the way: named, never followed.
        let link = base.join("link");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        assert_eq!(
            check_dir_chain(&link.join("b"), &mine()),
            Err(ChainError {
                path: link.clone(),
                problem: Problem::Link
            })
        );
        assert!(ensure_dir_chain(&link.join("x"), &mine()).is_err());
        assert!(!a.join("x").exists());
        // Relative and dotted paths.
        assert_eq!(
            check_dir_chain(Path::new("rel/dir"), &mine())
                .unwrap_err()
                .problem,
            Problem::NotCanonical
        );
        assert_eq!(
            ensure_dir_chain(&a.join("..").join("a"), &mine())
                .unwrap_err()
                .problem,
            Problem::NotCanonical
        );
        // Another owner, through the policy: a uid that is not ours.
        let other = Policy {
            also: me().wrapping_add(1),
            sticky: true,
        };
        if me() != 0 {
            assert!(matches!(
                check_dir_chain(&b, &other).unwrap_err().problem,
                Problem::Owner(_) | Problem::Writable(_)
            ));
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Broken, this shows the record keeping a folder that was not
    /// writable by its group alone at the start, a walk with the record
    /// refusing a folder it recorded, or a folder that became writable by
    /// others after the start still being trusted.
    #[test]
    fn a_record_keeps_only_folders_writable_by_the_group_alone() {
        let base = private("started");
        if !usable(&base) {
            return;
        }
        let a = base.join("a");
        let b = a.join("b");
        ensure_dir_chain(&b, &mine()).unwrap();
        let exe = b.join("daemon");
        std::fs::write(&exe, b"x").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o770)).unwrap();
        let gid = std::os::unix::fs::MetadataExt::gid(&std::fs::metadata(&a).unwrap());
        assert!(check_parent_chain(&exe, &mine()).is_err(), "group write");
        let started = Started::record(&exe, gid);
        assert_eq!(started.owner, Some(me()));
        assert_eq!(started.group, Some(gid));
        assert_eq!(started.group_dirs, vec![a.clone()]);
        assert_eq!(check_parent_chain_started(&exe, &mine(), &started), Ok(()));
        // Another group's record trusts nothing of it.
        let other = Started::record(&exe, gid.wrapping_add(1));
        assert!(other.group_dirs.is_empty());
        assert!(check_parent_chain_started(&exe, &mine(), &other).is_err());
        // Writable by others after the start: refused.
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            check_parent_chain_started(&exe, &mine(), &started),
            Err(ChainError {
                path: a.clone(),
                problem: Problem::Writable(0o777)
            })
        );
        // A relative path records nothing.
        assert_eq!(
            Started::record(Path::new("rel/daemon"), gid),
            Started::default()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_file_is_opened_only_after_its_chain_and_itself_pass() {
        let base = private("file");
        if !usable(&base) {
            return;
        }
        let f = base.join("config.toml");
        std::fs::write(&f, b"x = 1\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(open_file(&f, &mine()).unwrap().is_some());
        // Missing file, missing folder: nothing to read.
        assert!(
            open_file(&base.join("none.toml"), &mine())
                .unwrap()
                .is_none()
        );
        assert!(
            open_file(&base.join("no").join("x.toml"), &mine())
                .unwrap()
                .is_none()
        );
        // Writable by others: refused.
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(
            open_file(&f, &mine()).unwrap_err(),
            ChainError {
                path: f.clone(),
                problem: Problem::Writable(0o666)
            }
        );
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        // A link as the last component: refused, not followed.
        let link = base.join("link.toml");
        std::os::unix::fs::symlink(&f, &link).unwrap();
        assert_eq!(
            open_file(&link, &mine()).unwrap_err().problem,
            Problem::Link
        );
        // A folder where the file should be.
        let d = base.join("d.toml");
        std::fs::create_dir(&d).unwrap();
        assert_eq!(
            open_file(&d, &mine()).unwrap_err().problem,
            Problem::NotFile
        );
        // A folder above it that others can write.
        let open = base.join("open");
        DirBuilder::new().mode(0o700).create(&open).unwrap();
        std::fs::write(open.join("c.toml"), b"").unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            open_file(&open.join("c.toml"), &mine()).unwrap_err(),
            ChainError {
                path: open.clone(),
                problem: Problem::Writable(0o777)
            }
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
