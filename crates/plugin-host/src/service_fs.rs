//! Brokered file access for service plugins (spec 7.6, 8.3; WIT `fs`).
//!
//! A path from a plugin is hostile. The broker:
//!
//! 1. expands `~` to the home directory and requires an absolute path
//!    without NUL; `.` and `..` are resolved lexically;
//! 2. requires the lexical path to match a granted glob (so nothing outside
//!    the grants is even looked at: no probing for existence);
//! 3. canonicalises it (resolving every symbolic link; a file to create is
//!    resolved through its parent) and requires the canonical path to match
//!    a granted glob too and to lie outside the protected directories
//!    (the application's own data, state, cache and config: spec 7.6);
//! 4. opens the canonical path one component at a time relative to the
//!    directory opened before, never following a symbolic link
//!    (`O_NOFOLLOW` on every component, Unix). A link swapped in after the
//!    check makes the open fail instead of leading elsewhere, so the object
//!    opened is the one at the checked path (the TOCTOU defence). On
//!    Windows the file is opened without following a final reparse point and
//!    its final path, read back from the handle, must equal the checked
//!    path;
//! 5. accepts regular files only (no FIFOs, devices or sockets).
//!
//! Globs: `~` at the start, `*` matches within one path component (any
//! number of characters, including none), everything else is literal; no
//! `**` (spec 8.3). A symbolic link inside a granted directory pointing
//! outside is refused (its target is not granted); grant the target too.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};

use crabitty_plugin_rpc::api::{OpenMode, WitError};
use crabitty_plugin_rpc::procs::DirEntry;

/// Largest `fs.replace`.
pub const MAX_REPLACE: usize = 16 << 20;
/// Longest path a plugin may pass.
pub const MAX_PATH: usize = 4096;

/// What the broker knows about the file system of this user.
#[derive(Clone, Debug)]
pub struct FsPolicy {
    /// The home directory (`~`), canonical.
    pub home: PathBuf,
    /// Directories no capability reaches, canonical where they exist.
    pub protected: Vec<PathBuf>,
}

impl FsPolicy {
    /// From a home directory and the protected directories; both are
    /// canonicalised where they exist.
    pub fn new(home: &Path, protected: &[PathBuf]) -> Self {
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let mut prot = Vec::new();
        for p in protected {
            prot.push(p.clone());
            let c = canon(p);
            if c != *p {
                prot.push(c);
            }
        }
        Self {
            home: canon(home),
            protected: prot,
        }
    }

    /// Whether `path` lies in a protected directory.
    pub fn is_protected(&self, path: &Path) -> bool {
        self.protected.iter().any(|d| starts_with(path, d))
    }

    /// Checks `raw` against `globs` as described in the module docs and
    /// returns the canonical path. `create`: the file may not exist yet.
    /// `capability` names the capability in a denial.
    pub fn resolve(
        &self,
        raw: &str,
        globs: &[String],
        create: bool,
        capability: &str,
    ) -> Result<PathBuf, WitError> {
        self.resolve_making(raw, globs, create, false, capability)
    }

    /// [`Self::resolve`]; with `make_parent`, a missing parent directory is
    /// created (mode 0700) when it is exactly the directory of one of the
    /// `globs` (no wildcard in it), outside the protected directories, and
    /// its own parent exists. One level only.
    pub fn resolve_making(
        &self,
        raw: &str,
        globs: &[String],
        create: bool,
        make_parent: bool,
        capability: &str,
    ) -> Result<PathBuf, WitError> {
        let lexical = expand(raw, &self.home)?;
        let denied = || WitError::Denied(capability.to_owned());
        if !globs.iter().any(|g| glob_matches(g, &lexical, &self.home)) {
            return Err(denied());
        }
        if self.is_protected(&lexical) {
            return Err(denied());
        }
        let canonical = match std::fs::canonicalize(&lexical) {
            Ok(c) => c,
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                let name = lexical
                    .file_name()
                    .ok_or_else(|| WitError::Invalid("no file name".into()))?;
                let parent = lexical
                    .parent()
                    .ok_or_else(|| WitError::Invalid("no parent directory".into()))?;
                match std::fs::canonicalize(parent) {
                    Ok(p) => p.join(name),
                    Err(e)
                        if make_parent
                            && e.kind() == io::ErrorKind::NotFound
                            && self.may_make(parent, globs) =>
                    {
                        let grand = parent
                            .parent()
                            .ok_or_else(|| WitError::Invalid("no parent directory".into()))?;
                        let dir_name = parent
                            .file_name()
                            .ok_or_else(|| WitError::Invalid("no parent directory".into()))?;
                        let made = std::fs::canonicalize(grand)
                            .map_err(|e| io_error(&e))?
                            .join(dir_name);
                        if self.is_protected(&made) {
                            return Err(denied());
                        }
                        make_dir(&made).map_err(|e| io_error(&e))?;
                        std::fs::canonicalize(&made)
                            .map_err(|e| io_error(&e))?
                            .join(name)
                    }
                    Err(e) => return Err(io_error(&e)),
                }
            }
            Err(e) => return Err(io_error(&e)),
        };
        if self.is_protected(&canonical)
            || !globs
                .iter()
                .any(|g| glob_matches(g, &canonical, &self.home))
        {
            return Err(denied());
        }
        Ok(canonical)
    }

    /// Whether `dir` (lexical, absolute) is exactly the directory of one of
    /// `globs`, with no wildcard in it, and not protected.
    fn may_make(&self, dir: &Path, globs: &[String]) -> bool {
        !self.is_protected(dir)
            && globs.iter().any(|g| {
                expand(g, &self.home).ok().is_some_and(|g| {
                    g.parent().is_some_and(|gp| {
                        !gp.to_string_lossy().contains('*') && normalise(gp) == normalise(dir)
                    })
                })
            })
    }

    /// The canonical directory of `raw` and the name patterns an `fs.read`
    /// glob gives it (lexically and after canonicalisation), for
    /// [`Self::list`] and [`Self::list_timed`].
    fn listing(
        &self,
        raw: &str,
        globs: &[String],
        capability: &str,
    ) -> Result<(PathBuf, Vec<String>), WitError> {
        let denied = || WitError::Denied(capability.to_owned());
        let lexical = expand(raw, &self.home)?;
        // (directory glob, name pattern) of every glob.
        let split: Vec<(String, String)> = globs
            .iter()
            .filter_map(|g| {
                let i = g.rfind(['/', '\\'])?;
                Some((g[..i].to_owned(), g[i + 1..].to_owned()))
            })
            .filter(|(d, n)| !d.is_empty() && !n.is_empty())
            .collect();
        let patterns_for = |dir: &Path| -> Vec<String> {
            split
                .iter()
                .filter(|(d, _)| glob_matches(d, dir, &self.home))
                .map(|(_, n)| n.clone())
                .collect()
        };
        if self.is_protected(&lexical) || patterns_for(&lexical).is_empty() {
            return Err(denied());
        }
        let canonical = std::fs::canonicalize(&lexical).map_err(|e| io_error(&e))?;
        let patterns = patterns_for(&canonical);
        if self.is_protected(&canonical) || patterns.is_empty() {
            return Err(denied());
        }
        Ok((canonical, patterns))
    }

    /// The names in directory `raw` that match the last component of a
    /// glob in `globs` whose directory is `raw` (lexically and after
    /// canonicalisation), sorted, then cut to the first [`MAX_LIST`]. Of a
    /// directory with more than [`MAX_SCAN`] entries, the first
    /// [`MAX_SCAN`] the system gives are looked at.
    pub fn list(
        &self,
        raw: &str,
        globs: &[String],
        capability: &str,
    ) -> Result<Vec<String>, WitError> {
        let (canonical, patterns) = self.listing(raw, globs, capability)?;
        let mut out = Vec::new();
        for e in std::fs::read_dir(&canonical)
            .map_err(|e| io_error(&e))?
            .take(MAX_SCAN)
        {
            let e = e.map_err(|e| io_error(&e))?;
            let Some(name) = e.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if patterns.iter().any(|p| wildcard(p, &name)) {
                out.push(name);
                // Sorted and cut as it goes, so memory stays bounded.
                if out.len() >= 2 * MAX_LIST {
                    out.sort();
                    out.truncate(MAX_LIST);
                }
            }
        }
        out.sort();
        out.truncate(MAX_LIST);
        Ok(out)
    }

    /// [`Self::list`] with each entry's kind, size and modification time,
    /// sorted newest first (by name among equal times) before the cut to
    /// [`MAX_LIST`], so the answer is the newest entries. Entries are
    /// looked at without following a symbolic link (a link is listed as
    /// itself, never as a folder); one that goes between the listing and
    /// the look is left out.
    pub fn list_timed(
        &self,
        raw: &str,
        globs: &[String],
        capability: &str,
    ) -> Result<Vec<DirEntry>, WitError> {
        let (canonical, patterns) = self.listing(raw, globs, capability)?;
        let mut out: Vec<DirEntry> = Vec::new();
        for e in std::fs::read_dir(&canonical)
            .map_err(|e| io_error(&e))?
            .take(MAX_SCAN)
        {
            let e = e.map_err(|e| io_error(&e))?;
            let Some(name) = e.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !patterns.iter().any(|p| wildcard(p, &name)) {
                continue;
            }
            let Ok(m) = e.metadata() else {
                continue;
            };
            out.push(DirEntry {
                name,
                is_folder: m.is_dir(),
                size: m.len(),
                modified_ms: m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            });
            if out.len() >= 2 * MAX_LIST {
                newest_first(&mut out);
                out.truncate(MAX_LIST);
            }
        }
        newest_first(&mut out);
        out.truncate(MAX_LIST);
        Ok(out)
    }
}

/// Newest first; by name among equal times.
fn newest_first(v: &mut [DirEntry]) {
    v.sort_by(|a, b| {
        b.modified_ms
            .cmp(&a.modified_ms)
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// Most entries of one directory [`FsPolicy::list`] and
/// [`FsPolicy::list_timed`] look at.
pub const MAX_SCAN: usize = 262_144;

/// Most names [`FsPolicy::list`] returns.
pub const MAX_LIST: usize = 4096;

#[cfg(unix)]
fn make_dir(p: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new().mode(0o700).create(p)
}

#[cfg(not(unix))]
fn make_dir(p: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new().create(p)
}

/// SHA-256 of a checked canonical path's contents, `None` when it does not
/// exist; at most [`MAX_REPLACE`] bytes are read (a larger file never
/// matches).
pub fn sha256_hex(canonical: &Path) -> io::Result<Option<String>> {
    use std::io::Read as _;
    let mut f = match open(canonical, OpenMode::Read) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut buf = Vec::new();
    (&mut f)
        .take(MAX_REPLACE as u64 + 1)
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_REPLACE {
        return Ok(Some(String::new()));
    }
    let d = <sha2::Sha256 as sha2::Digest>::digest(&buf);
    Ok(Some(d.iter().map(|b| format!("{b:02x}")).collect()))
}

/// The WIT error for an I/O failure (no paths in the message: the plugin
/// knows what it asked for).
pub fn io_error(e: &io::Error) -> WitError {
    match e.kind() {
        io::ErrorKind::NotFound => WitError::Other("no such file or directory".into()),
        io::ErrorKind::PermissionDenied => WitError::Other("permission denied".into()),
        io::ErrorKind::AlreadyExists => WitError::Other("already exists".into()),
        _ => WitError::Other(format!("{:?}", e.kind())),
    }
}

/// `~` expansion, absolute-path and NUL checks, lexical `.`/`..`.
pub fn expand(raw: &str, home: &Path) -> Result<PathBuf, WitError> {
    if raw.is_empty() || raw.len() > MAX_PATH {
        return Err(WitError::Invalid("path must be 1 to 4096 bytes".into()));
    }
    if raw.contains('\0') {
        return Err(WitError::Invalid("NUL in path".into()));
    }
    let p = if raw == "~" {
        home.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        home.join(rest)
    } else {
        PathBuf::from(raw)
    };
    if !p.is_absolute() {
        return Err(WitError::Invalid(
            "path must be absolute or start with ~/".into(),
        ));
    }
    Ok(normalise(&p))
}

/// Resolves `.` and `..` lexically (never above the root).
pub fn normalise(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                // `pop` refuses to remove the root or a prefix.
                if out.file_name().is_some() {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn eq_component(a: &OsStr, b: &OsStr) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

fn starts_with(path: &Path, dir: &Path) -> bool {
    let mut p = path.components();
    for d in dir.components() {
        match p.next() {
            Some(c) if eq_component(c.as_os_str(), d.as_os_str()) => {}
            _ => return false,
        }
    }
    true
}

/// `*`-only wildcard match within one component.
pub fn wildcard(pattern: &str, s: &str) -> bool {
    let (p, s): (Vec<char>, Vec<char>) = if cfg!(windows) {
        (
            pattern.to_lowercase().chars().collect(),
            s.to_lowercase().chars().collect(),
        )
    } else {
        (pattern.chars().collect(), s.chars().collect())
    };
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi, si));
            pi += 1;
        } else if pi < p.len() && p[pi] == s[si] {
            pi += 1;
            si += 1;
        } else if let Some((sp, ss)) = star {
            pi = sp + 1;
            si = ss + 1;
            star = Some((sp, ss + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Whether `path` (absolute, normalised) matches `glob`.
pub fn glob_matches(glob: &str, path: &Path, home: &Path) -> bool {
    if glob.contains("**") || glob.contains('\0') {
        return false;
    }
    let Ok(g) = expand(glob, home) else {
        return false;
    };
    let gc: Vec<Component<'_>> = g.components().collect();
    let pc: Vec<Component<'_>> = path.components().collect();
    if gc.len() != pc.len() {
        return false;
    }
    gc.iter().zip(&pc).all(|(g, p)| match (g, p) {
        (Component::Normal(g), Component::Normal(p)) => match (g.to_str(), p.to_str()) {
            (Some(g), Some(p)) if g.contains('*') => wildcard(g, p),
            _ => eq_component(g, p),
        },
        (a, b) => eq_component(a.as_os_str(), b.as_os_str()),
    })
}

/// Opens a checked canonical path (see the module docs).
pub fn open(canonical: &Path, mode: OpenMode) -> io::Result<File> {
    sys::open(canonical, mode)
}

/// Size, modification time (ms since the epoch) and is-directory of a
/// checked canonical path, without following a final link.
pub fn stat(canonical: &Path) -> io::Result<(u64, u64, bool)> {
    sys::stat(canonical)
}

/// Atomically replaces a checked canonical path: a temporary file in the
/// same directory, written, flushed to disk, renamed over the target. An
/// existing target must be a regular file; its permissions are kept.
pub fn replace(canonical: &Path, contents: &[u8]) -> io::Result<()> {
    if contents.len() > MAX_REPLACE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "contents over 16 MiB",
        ));
    }
    sys::replace(canonical, contents)
}

fn temp_name(name: &OsStr) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        ".{}.{}-{}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

fn not_regular() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "not a regular file")
}

#[cfg(unix)]
mod sys {
    use std::fs::File;
    use std::io::{self, Write};
    use std::os::fd::OwnedFd;
    use std::path::Path;

    use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags};
    use rustix::io::Errno;

    use super::{OpenMode, not_regular, temp_name};

    /// Systems with neither `O_PATH` nor `O_SEARCH`: the walk below would
    /// need read access to every directory on the way, so the broker
    /// refuses there.
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    fn parent(canonical: &Path) -> io::Result<(OwnedFd, &std::ffi::OsStr)> {
        let _ = canonical;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "brokered file access is not available on this platform",
        ))
    }

    /// How each directory on the way is opened: Linux's `O_PATH` (no access
    /// to the directory is needed or given); macOS's `O_SEARCH` (macOS 13
    /// and newer: `O_EXEC | O_DIRECTORY`, values from `<sys/fcntl.h>` as
    /// the `libc` crate 0.2.191 declares them, `src/unix/bsd/apple/mod.rs`
    /// lines 2298 and 2303 to 2304), which needs and gives search
    /// permission only, never read, so a folder on the way that the
    /// account may pass through but not list is no obstacle.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn walk_flags() -> OFlags {
        OFlags::PATH | OFlags::DIRECTORY
    }

    #[cfg(target_os = "macos")]
    fn walk_flags() -> OFlags {
        const O_EXEC: u32 = 0x4000_0000;
        OFlags::from_bits_retain(O_EXEC) | OFlags::DIRECTORY
    }

    /// The parent directory of `canonical`, reached without following any
    /// link, and the final name.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    fn parent(canonical: &Path) -> io::Result<(OwnedFd, &std::ffi::OsStr)> {
        use std::path::Component;
        let name = canonical
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
        let dir_path = canonical
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent"))?;
        let mut dir = rustix::fs::open("/", walk_flags() | OFlags::CLOEXEC, Mode::empty())?;
        for c in dir_path.components() {
            match c {
                Component::RootDir => {}
                Component::Normal(n) => {
                    dir = rustix::fs::openat(
                        &dir,
                        n,
                        walk_flags() | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .map_err(link_error)?;
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "path is not canonical",
                    ));
                }
            }
        }
        Ok((dir, name))
    }

    /// A component that turned into a link (or a non-directory) since the
    /// check reads as a refusal.
    fn link_error(e: Errno) -> io::Error {
        match e {
            Errno::LOOP | Errno::NOTDIR => io::Error::new(
                io::ErrorKind::PermissionDenied,
                "a path component is a symbolic link",
            ),
            other => other.into(),
        }
    }

    pub(super) fn open(canonical: &Path, mode: OpenMode) -> io::Result<File> {
        let (dir, name) = parent(canonical)?;
        let base = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK;
        let flags = match mode {
            OpenMode::Read => OFlags::RDONLY,
            OpenMode::Write => OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC,
            OpenMode::Append => OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND,
        };
        let fd = rustix::fs::openat(&dir, name, base | flags, Mode::from_raw_mode(0o600))
            .map_err(link_error)?;
        let st = rustix::fs::fstat(&fd)?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(not_regular());
        }
        // Back to blocking for the plugin (non-blocking only kept a FIFO
        // from hanging the open).
        let fl = rustix::fs::fcntl_getfl(&fd)?;
        rustix::fs::fcntl_setfl(&fd, fl - OFlags::NONBLOCK)?;
        Ok(File::from(fd))
    }

    pub(super) fn stat(canonical: &Path) -> io::Result<(u64, u64, bool)> {
        let (dir, name) = parent(canonical)?;
        let st = rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(link_error)?;
        let ty = FileType::from_raw_mode(st.st_mode);
        let mtime = (st.st_mtime as i128 * 1000 + i128::from(st.st_mtime_nsec as i64) / 1_000_000)
            .clamp(0, i128::from(u64::MAX)) as u64;
        Ok((st.st_size as u64, mtime, ty == FileType::Directory))
    }

    pub(super) fn replace(canonical: &Path, contents: &[u8]) -> io::Result<()> {
        let (dir, name) = parent(canonical)?;
        let mode = match rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => {
                Mode::from_raw_mode(st.st_mode & 0o777)
            }
            Ok(_) => return Err(not_regular()),
            Err(Errno::NOENT) => Mode::from_raw_mode(0o600),
            Err(e) => return Err(e.into()),
        };
        let tmp = temp_name(name);
        let fd = rustix::fs::openat(
            &dir,
            tmp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            mode,
        )?;
        let result = (|| -> io::Result<()> {
            let mut f = File::from(fd);
            f.write_all(contents)?;
            f.sync_all()?;
            rustix::fs::renameat(&dir, tmp.as_str(), &dir, name)?;
            // Make the rename durable.
            let d = rustix::fs::openat(
                &dir,
                ".",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            rustix::fs::fsync(&d)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = rustix::fs::unlinkat(&dir, tmp.as_str(), AtFlags::empty());
        }
        let _ = CWD;
        result
    }
}

#[cfg(windows)]
mod sys {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::Path;

    use super::{OpenMode, not_regular, temp_name};

    /// `FILE_FLAG_OPEN_REPARSE_POINT`: open a link itself, not its target.
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    fn checked(f: File, canonical: &Path) -> io::Result<File> {
        let fin = crate::service_windows::final_path(&f)?;
        if !super::starts_with(&fin, canonical) || !super::starts_with(canonical, &fin) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the file moved after the check",
            ));
        }
        if !f.metadata()?.is_file() {
            return Err(not_regular());
        }
        Ok(f)
    }

    pub(super) fn open(canonical: &Path, mode: OpenMode) -> io::Result<File> {
        let mut o = OpenOptions::new();
        match mode {
            OpenMode::Read => o.read(true),
            OpenMode::Write => o.write(true).create(true).truncate(true),
            OpenMode::Append => o.append(true).create(true),
        };
        o.custom_flags(OPEN_REPARSE_POINT);
        checked(o.open(canonical)?, canonical)
    }

    pub(super) fn stat(canonical: &Path) -> io::Result<(u64, u64, bool)> {
        let m = std::fs::symlink_metadata(canonical)?;
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64);
        Ok((m.len(), mtime, m.is_dir()))
    }

    pub(super) fn replace(canonical: &Path, contents: &[u8]) -> io::Result<()> {
        let name = canonical
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
        let dir = canonical
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent"))?;
        if std::fs::symlink_metadata(canonical).is_ok_and(|m| !m.is_file()) {
            return Err(not_regular());
        }
        let tmp = dir.join(temp_name(name));
        let mut o = OpenOptions::new();
        o.write(true)
            .create_new(true)
            .custom_flags(OPEN_REPARSE_POINT);
        let result = (|| -> io::Result<()> {
            let mut f = checked(o.open(&tmp)?, &tmp)?;
            f.write_all(contents)?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, canonical)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards() {
        assert!(wildcard("*", ""));
        assert!(wildcard("id_*.pub", "id_ed25519.pub"));
        assert!(!wildcard("id_*.pub", "id_ed25519"));
        assert!(wildcard("*.conf", ".conf"));
        assert!(wildcard("a*b*c", "aXbYbZc"));
        assert!(!wildcard("a*b*c", "aXbYbZ"));
        assert!(wildcard("config", "config"));
        assert!(!wildcard("config", "config2"));
    }

    #[cfg(unix)]
    #[test]
    fn globs() {
        let home = Path::new("/home/u");
        let m = |g: &str, p: &str| glob_matches(g, Path::new(p), home);
        assert!(m("~/.ssh/config", "/home/u/.ssh/config"));
        assert!(m("~/.ssh/*", "/home/u/.ssh/known_hosts"));
        assert!(!m("~/.ssh/*", "/home/u/.ssh/config.d/x"));
        assert!(!m("~/.ssh/*", "/home/u/.ssh"));
        assert!(m(
            "~/.ssh/config.d/*.conf",
            "/home/u/.ssh/config.d/crab.conf"
        ));
        assert!(!m("~/.ssh/**", "/home/u/.ssh/x"));
        assert!(!m("relative/*", "/relative/x"));
        assert!(m("/etc/ssh/ssh_config", "/etc/ssh/ssh_config"));
        assert!(m("~/.ssh/../.ssh/config", "/home/u/.ssh/config"));
    }

    /// Threat model check 10: the daemon keeps the file backend of its
    /// secrets (channel secrets included) under `<state>/secrets/`; the
    /// state directory is protected, so no `fs` grant reaches those files,
    /// directly or through a link from a granted directory.
    #[cfg(unix)]
    #[test]
    fn the_daemons_secret_files_are_protected() {
        let root = std::env::temp_dir().join(format!("fs-protected-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let state = home.join(".local/state").join(crabitty_brand::DIR_NAME);
        let secrets = state.join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        std::fs::create_dir_all(home.join("granted")).unwrap();
        let file = secrets.join("notify-channels.slack");
        std::fs::write(&file, b"xoxb").unwrap();
        std::os::unix::fs::symlink(&file, home.join("granted/link")).unwrap();
        let policy = FsPolicy::new(&home, std::slice::from_ref(&state));
        let globs: Vec<String> = [
            "~/.local/state/*/secrets/*",
            "~/.local/state/*/*",
            "~/granted/*",
        ]
        .iter()
        .map(|g| (*g).to_owned())
        .collect();
        for raw in [
            format!(
                "~/.local/state/{}/secrets/notify-channels.slack",
                crabitty_brand::DIR_NAME
            ),
            format!("~/.local/state/{}/secrets", crabitty_brand::DIR_NAME),
            "~/granted/link".to_owned(),
        ] {
            assert!(
                matches!(
                    policy.resolve(&raw, &globs, false, "fs.read"),
                    Err(WitError::Denied(_))
                ),
                "{raw}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The walk to a brokered file needs only search permission on the
    /// folders on the way (Linux `O_PATH`, macOS `O_SEARCH`), and a link on
    /// the way is refused, also one that appears after the check.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_walk_needs_no_read_access_and_follows_no_link() {
        use std::io::Read as _;
        use std::os::unix::fs::PermissionsExt as _;
        let root = std::env::temp_dir().join(format!("fs-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let pass = root.join("pass");
        std::fs::create_dir_all(pass.join("inner")).unwrap();
        std::fs::write(pass.join("inner/file"), b"reached").unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let pass = root.join("pass");
        let file = pass.join("inner/file");
        // Search only: the account may pass through but not list it.
        std::fs::set_permissions(&pass, std::fs::Permissions::from_mode(0o100)).unwrap();
        let opened = open(&file, OpenMode::Read).map(|mut f| {
            let mut s = String::new();
            f.read_to_string(&mut s).map(|_| s)
        });
        let listed = std::fs::read_dir(&pass).is_ok();
        std::fs::set_permissions(&pass, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(opened.unwrap().unwrap(), "reached");
        // Root reads any folder; for everyone else the folder is unlistable.
        if !listed {
            eprintln!("the folder on the way could not be listed, and the walk passed it");
        }
        // A link swapped in on the way after the check.
        std::fs::rename(pass.join("inner"), pass.join("moved")).unwrap();
        std::os::unix::fs::symlink(pass.join("moved"), pass.join("inner")).unwrap();
        match open(&file, OpenMode::Read) {
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}"),
            Ok(_) => panic!("followed a link on the way"),
        }
        assert!(stat(&file).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn expansion() {
        let home = Path::new("/home/u");
        assert_eq!(expand("~", home).unwrap(), home);
        assert_eq!(
            expand("~/a/./b/../c", home).unwrap(),
            Path::new("/home/u/a/c")
        );
        assert_eq!(expand("/../../etc", home).unwrap(), Path::new("/etc"));
        assert!(expand("rel", home).is_err());
        assert!(expand("", home).is_err());
        assert!(expand("/a\0b", home).is_err());
        assert!(expand(&"/a".repeat(3000), home).is_err());
        assert!(expand("~user/x", home).is_err());
    }
}
