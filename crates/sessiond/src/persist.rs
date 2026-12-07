//! Layout files, dormant sessions and resurrection (spec 5.10, 18.1,
//! 18.2, 18.5); opt-in scrollback persistence.
//!
//! Owner: WP-PERSIST (spec 26.3).
//!
//! Files, all under `<state>/sessiond/` (directories 0700, files 0600):
//! - `sessions/<id>.layout`: one session's layout document and the launch
//!   facts of its panes ([`SavedSession`]), written atomically (a new file
//!   in the same directory, `fsync`, rename, `fsync` of the directory) on
//!   change, debounced 1 s ([`DEBOUNCE`]).
//! - `scrollback/<session>-<pane>.snap`: with `sessiond.persist_scrollback`
//!   only, each pane's saved state as an attach-protocol snapshot container
//!   with inline images, zstd-compressed, plaintext (spec 5.10, 25.2 item
//!   5). The session id is part of the name, so a pane id reused by a later
//!   daemon never overwrites a dormant session's screen.
//!
//! Every file read back is untrusted (threat model B11): it is opened
//! without following a symbolic link, must be a regular file owned by the
//! daemon's user with no group or other permission bits, is size-capped
//! before reading, carries a magic, a format version and a SHA-256 of its
//! body, decodes exactly (postcard, no trailing bytes; split trees through
//! the depth-bounded `Node` decoder) and is then validated whole
//! (`LayoutDoc::validate`, `SessionLayout::from_doc` and the launch-fact
//! checks of [`SavedSession::validate`]). A file that fails is refused and
//! reported, never repaired.
//!
//! Writes never block the session actor: [`FilePersist`] queues them for
//! one writer thread (layouts and scrollback) and one access-log thread
//! ([`crate::access_log`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crabitty_config::remote::Resurrect;
use crabitty_core::session_layout::{IdentityIds, SessionLayout};
use crabitty_crypto::KeyStore;
use crabitty_session_proto::Limits;
use crabitty_session_proto::automation::PaneOnExit;
#[cfg(test)]
use crabitty_session_proto::compress_body;
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::SessionInfo;
use crabitty_session_proto::scrollback_file::{self, FileError};
#[cfg(test)]
use crabitty_session_proto::snapshot::{self, EncodeOptions};
use crabitty_session_proto::text::{
    ARG_MAX, ARGV_MAX, MESSAGE_MAX, NAME_MAX, PATH_MAX, TITLE_MAX, is_clean, sanitize,
};
use crabitty_vt_core::EngineParams;
use crabitty_vt_core::snapshot::SavedState;
use serde::{Deserialize, Serialize};

use crate::access_log::{self, AccessLog};
use crate::msg::{AccessRecord, LaunchFacts, Persist};

/// Version of the layout and scrollback file formats. A file of another
/// version is refused (and so stays until its dormant period ends). The
/// frame and the scrollback format live in `session_proto::scrollback_file`,
/// which the GUI's kept window text shares.
pub const FORMAT_VERSION: u32 = scrollback_file::FORMAT_VERSION;
/// First bytes of a layout file.
pub const LAYOUT_MAGIC: [u8; 8] = *b"SDLAYOUT";
/// First bytes of a scrollback file.
pub const SNAP_MAGIC: [u8; 8] = scrollback_file::SNAP_MAGIC;
/// Largest layout file read (a 1 MiB document plus launch facts of at most
/// 1024 panes of at most about 9 KiB each).
pub const LAYOUT_FILE_MAX: usize = 16 << 20;
/// Largest scrollback file read (compressed); the decompressed container is
/// capped by `Limits::snapshot_bytes` (32 MiB, spec 6.13).
pub const SNAP_FILE_MAX: usize = scrollback_file::SNAP_FILE_MAX;
/// Total bytes of one pane's saved `argv` (it is shown in the "was
/// running" banner only, never run again).
pub const ARGV_TOTAL_MAX: usize = MESSAGE_MAX;
/// Layout writes are debounced: a change is written at most this long after
/// it was made, and a session's file at most once per period (spec 5.10).
pub const DEBOUNCE: Duration = Duration::from_secs(1);
/// With `persist_scrollback`, how often the daemon saves each pane's state
/// (spec 5.10; the daemon's timer calls [`FilePersist::save_scrollback`]).
pub const SCROLLBACK_INTERVAL: Duration = Duration::from_secs(60);
/// A day in milliseconds.
pub const DAY_MS: u64 = 86_400_000;
/// Directory entries looked at per scan (a directory flooded with files is
/// not read without bound).
pub const SCAN_MAX: usize = 4096;
/// Scrollback saves waiting for the writer; more are dropped (the next
/// period saves again).
const SNAP_QUEUE: usize = 64;
/// Access-log records waiting for the writer; more are dropped and a `gap`
/// record counts them.
const ACCESS_QUEUE: usize = 1024;
/// The access-log thread's tick (daily checkpoints, rotation, retention).
const ACCESS_TICK: Duration = Duration::from_secs(600);

/// The `sessiond` directory under the state directory.
pub const SESSIOND_DIR: &str = "sessiond";
/// Layout files' directory under [`SESSIOND_DIR`].
pub const SESSIONS_DIR: &str = "sessions";
/// Scrollback files' directory under [`SESSIOND_DIR`].
pub const SCROLLBACK_DIR: &str = "scrollback";

/// Why persistence failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PersistError {
    /// A file or directory operation failed.
    Io {
        /// The path.
        path: PathBuf,
        /// The error, as text.
        message: String,
    },
    /// A path failed the safety checks (spec 18.1): a symbolic link, not a
    /// directory or regular file, another owner, or group or other
    /// permissions.
    Unsafe {
        /// The path.
        path: PathBuf,
        /// What was wrong.
        why: &'static str,
    },
    /// A file's contents were refused.
    Invalid(&'static str),
    /// A file is larger than its cap.
    TooLarge,
}

impl std::fmt::Display for PersistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, message } => write!(f, "{}: {message}", path.display()),
            Self::Unsafe { path, why } => write!(f, "refusing {}: {why}", path.display()),
            Self::Invalid(w) => write!(f, "invalid file: {w}"),
            Self::TooLarge => f.write_str("file too large"),
        }
    }
}

impl std::error::Error for PersistError {}

pub(crate) fn io_err(path: &Path, e: &io::Error) -> PersistError {
    PersistError::Io {
        path: path.to_owned(),
        message: e.to_string(),
    }
}

/// Milliseconds since the Unix epoch on the daemon's wall clock.
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

// ------------------------------------------------------------------ files

#[cfg(unix)]
fn my_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// Creates `dir` (and missing parents) with mode 0700 and checks it: a
/// directory, not a symbolic link, ours, no group or other write (spec
/// 18.1). Existing directories are checked, never repaired.
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), PersistError> {
    if std::fs::symlink_metadata(dir).is_err() {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            b.mode(0o700);
        }
        b.create(dir).map_err(|e| io_err(dir, &e))?;
    }
    check_dir(dir)
}

/// Checks an existing directory (see [`ensure_private_dir`]).
pub(crate) fn check_dir(dir: &Path) -> Result<(), PersistError> {
    let m = std::fs::symlink_metadata(dir).map_err(|e| io_err(dir, &e))?;
    let unsafe_ = |why| PersistError::Unsafe {
        path: dir.to_owned(),
        why,
    };
    if m.file_type().is_symlink() {
        return Err(unsafe_("a symbolic link"));
    }
    if !m.is_dir() {
        return Err(unsafe_("not a directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if m.uid() != my_uid() {
            return Err(unsafe_("owned by another user"));
        }
        if m.mode() & 0o022 != 0 {
            return Err(unsafe_("writable by group or others"));
        }
    }
    Ok(())
}

/// Checks an open file: regular, ours, no group or other permissions.
fn check_open_file(path: &Path, f: &File) -> Result<std::fs::Metadata, PersistError> {
    let m = f.metadata().map_err(|e| io_err(path, &e))?;
    let unsafe_ = |why| PersistError::Unsafe {
        path: path.to_owned(),
        why,
    };
    if !m.is_file() {
        return Err(unsafe_("not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if m.uid() != my_uid() {
            return Err(unsafe_("owned by another user"));
        }
        if m.mode() & 0o077 != 0 {
            return Err(unsafe_("readable or writable by group or others"));
        }
    }
    Ok(m)
}

/// Opens a file for reading without following a symbolic link (and without
/// blocking on a planted FIFO), then checks it.
pub(crate) fn open_private_read(path: &Path) -> Result<File, PersistError> {
    #[cfg(unix)]
    let f = {
        use rustix::fs::{Mode, OFlags};
        let fd = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| {
            let e = io::Error::from(e);
            if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
                PersistError::Unsafe {
                    path: path.to_owned(),
                    why: "a symbolic link",
                }
            } else {
                io_err(path, &e)
            }
        })?;
        File::from(fd)
    };
    #[cfg(not(unix))]
    let f = {
        let m = std::fs::symlink_metadata(path).map_err(|e| io_err(path, &e))?;
        if m.file_type().is_symlink() {
            return Err(PersistError::Unsafe {
                path: path.to_owned(),
                why: "a symbolic link",
            });
        }
        File::open(path).map_err(|e| io_err(path, &e))?
    };
    check_open_file(path, &f)?;
    Ok(f)
}

/// Reads a whole private file of at most `cap` bytes.
pub(crate) fn read_private(path: &Path, cap: usize) -> Result<Vec<u8>, PersistError> {
    let f = open_private_read(path)?;
    let len = f.metadata().map_err(|e| io_err(path, &e))?.len();
    if len > cap as u64 {
        return Err(PersistError::TooLarge);
    }
    let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    f.take(cap as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| io_err(path, &e))?;
    if out.len() > cap {
        return Err(PersistError::TooLarge);
    }
    Ok(out)
}

/// Opens (creating with mode 0600) a private file for appending, without
/// following a symbolic link, and checks it.
pub(crate) fn open_private_append(path: &Path) -> Result<File, PersistError> {
    #[cfg(unix)]
    let f = {
        use rustix::fs::{Mode, OFlags};
        let fd = rustix::fs::open(
            path,
            OFlags::WRONLY
                | OFlags::APPEND
                | OFlags::CREATE
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|e| io_err(path, &io::Error::from(e)))?;
        File::from(fd)
    };
    #[cfg(not(unix))]
    let f = {
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(PersistError::Unsafe {
                path: path.to_owned(),
                why: "a symbolic link",
            });
        }
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .map_err(|e| io_err(path, &e))?
    };
    check_open_file(path, &f)?;
    Ok(f)
}

fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    if getrandom::getrandom(&mut b).is_err() {
        // Uniqueness only (with `create_new`, a clash fails the write).
        return u64::from(std::process::id()) << 32 | u64::from(now_ms() as u32);
    }
    u64::from_le_bytes(b)
}

/// Writes `bytes` to `dir/name` atomically with mode 0600: a new file
/// (`create_new`, so never through a planted link) in the same directory,
/// written and synced, renamed over the target (a rename replaces a link
/// itself, never its target), then the directory synced.
pub(crate) fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), PersistError> {
    let tmp = dir.join(format!(".{name}.{:016x}.tmp", random_u64()));
    let target = dir.join(name);
    let r = (|| -> io::Result<()> {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &target)?;
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        return Err(io_err(&target, &e));
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> Result<(), PersistError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_err(path, &e)),
    }
}

// ------------------------------------------------------------------ format

/// Header: magic (8), version (u32 LE), body length (u32 LE), SHA-256 of
/// the body (32).
const HEADER_LEN: usize = scrollback_file::HEADER_LEN;

impl From<FileError> for PersistError {
    fn from(e: FileError) -> Self {
        match e {
            FileError::Invalid(w) => Self::Invalid(w),
            FileError::TooLarge => Self::TooLarge,
        }
    }
}

fn frame(magic: [u8; 8], body: &[u8]) -> Vec<u8> {
    scrollback_file::frame(magic, body)
}

fn unframe(magic: [u8; 8], b: &[u8]) -> Result<&[u8], PersistError> {
    scrollback_file::unframe(magic, b).map_err(PersistError::from)
}

/// The launch facts of one pane as saved (spec 5.10): sanitised on save,
/// checked on load.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedLaunch {
    /// Pane.
    pub pane: PaneId,
    /// Profile (a clean name of at most 64 bytes).
    pub profile: Option<String>,
    /// What ran (sanitised, at most [`ARGV_MAX`] elements and
    /// [`ARGV_TOTAL_MAX`] bytes): shown in the "was running" banner only,
    /// never run again.
    pub argv: Vec<String>,
    /// Directory (absolute, valid UTF-8, clean); `None` otherwise.
    pub cwd: Option<String>,
    /// Title (sanitised).
    pub title: String,
}

impl SavedLaunch {
    /// From the daemon's launch facts, sanitised so the saved file passes
    /// [`SavedSession::validate`].
    #[must_use]
    pub fn from_facts(f: &LaunchFacts) -> Self {
        let mut argv = Vec::new();
        let mut total = 0usize;
        for a in f.argv.iter().take(ARGV_MAX) {
            let a = sanitize(a, ARG_MAX.min(ARGV_TOTAL_MAX - total));
            total += a.len();
            argv.push(a);
            if total >= ARGV_TOTAL_MAX {
                break;
            }
        }
        Self {
            pane: f.pane,
            profile: f
                .profile
                .as_deref()
                .filter(|p| is_clean(p, NAME_MAX))
                .map(str::to_owned),
            argv,
            cwd: f
                .cwd
                .as_deref()
                .and_then(Path::to_str)
                .filter(|c| clean_cwd(c))
                .map(str::to_owned),
            title: sanitize(&f.title, TITLE_MAX),
        }
    }

    fn validate(&self) -> Result<(), PersistError> {
        if self
            .profile
            .as_deref()
            .is_some_and(|p| !is_clean(p, NAME_MAX))
        {
            return Err(PersistError::Invalid("launch profile"));
        }
        if self.argv.len() > ARGV_MAX
            || self.argv.iter().map(String::len).sum::<usize>() > ARGV_TOTAL_MAX
            || self.argv.iter().any(|a| !is_clean(a, ARG_MAX))
        {
            return Err(PersistError::Invalid("launch argv"));
        }
        if self.cwd.as_deref().is_some_and(|c| !clean_cwd(c)) {
            return Err(PersistError::Invalid("launch directory"));
        }
        if !is_clean(&self.title, TITLE_MAX) {
            return Err(PersistError::Invalid("launch title"));
        }
        Ok(())
    }
}

/// Whether a layout file takes `c` as a pane's folder: absolute, within
/// the length bound, and free of control characters.
pub(crate) fn clean_cwd(c: &str) -> bool {
    is_clean(c, PATH_MAX) && Path::new(c).is_absolute()
}

/// The contents of a layout file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSession {
    /// When it was written (daemon wall clock, ms).
    pub saved_ms: u64,
    /// When the session was created (ms), as far as this daemon knows.
    pub created_ms: u64,
    /// The layout document.
    pub doc: LayoutDoc,
    /// Launch facts, at most one per pane of the document.
    pub launch: Vec<SavedLaunch>,
    /// The session's last activity (ms) when it was written; `None`
    /// unknown (a file written before the daemon kept it).
    pub last_active_ms: Option<u64>,
    /// What the session's panes do when their program ends (`None`: the
    /// service-wide setting; also a file written before the field).
    pub on_exit: Option<PaneOnExit>,
}

/// A layout file written before [`SavedSession::on_exit`] existed: read
/// with the service-wide setting.
#[derive(Deserialize)]
struct SavedSessionNoExit {
    saved_ms: u64,
    created_ms: u64,
    doc: LayoutDoc,
    launch: Vec<SavedLaunch>,
    last_active_ms: Option<u64>,
}

/// A layout file written before [`SavedSession::last_active_ms`] existed:
/// read with that time unknown.
#[derive(Deserialize)]
struct SavedSessionBefore {
    saved_ms: u64,
    created_ms: u64,
    doc: LayoutDoc,
    launch: Vec<SavedLaunch>,
}

impl SavedSession {
    /// Builds what is saved for a document and its launch facts: facts of
    /// panes outside the document and repeated ones are left out, the rest
    /// sanitised.
    #[must_use]
    pub fn new(saved_ms: u64, created_ms: u64, doc: LayoutDoc, launch: &[LaunchFacts]) -> Self {
        let panes: BTreeSet<PaneId> = doc.panes.iter().map(|f| f.pane).collect();
        let mut seen = BTreeSet::new();
        let launch = launch
            .iter()
            .filter(|f| panes.contains(&f.pane) && seen.insert(f.pane))
            .map(SavedLaunch::from_facts)
            .collect();
        Self {
            saved_ms,
            created_ms,
            doc,
            launch,
            last_active_ms: None,
            on_exit: None,
        }
    }

    /// The same, with the session's last activity.
    #[must_use]
    pub fn with_last_active(mut self, ms: Option<u64>) -> Self {
        self.last_active_ms = ms;
        self
    }

    /// The same, with what the session's panes do at their end.
    #[must_use]
    pub fn with_on_exit(mut self, on_exit: Option<PaneOnExit>) -> Self {
        self.on_exit = on_exit;
        self
    }

    /// Checks everything a loaded file must satisfy: the document validates
    /// (`LayoutDoc::validate` with the protocol's limits) and rebuilds
    /// (`SessionLayout::from_doc`), and every launch fact names a distinct
    /// pane of the document and passes its caps. Returns the rebuilt
    /// layout.
    pub fn validate(&self) -> Result<SessionLayout, PersistError> {
        self.doc
            .validate(&Limits::default())
            .map_err(|_| PersistError::Invalid("layout document"))?;
        let layout = SessionLayout::from_doc(&self.doc, &mut IdentityIds)
            .map_err(|_| PersistError::Invalid("layout document"))?;
        let panes: BTreeSet<PaneId> = self.doc.panes.iter().map(|f| f.pane).collect();
        let mut seen = BTreeSet::new();
        for l in &self.launch {
            if !panes.contains(&l.pane) || !seen.insert(l.pane) {
                return Err(PersistError::Invalid("launch facts pane"));
            }
            l.validate()?;
        }
        Ok(layout)
    }

    /// The file bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        frame(
            LAYOUT_MAGIC,
            &postcard::to_allocvec(self).unwrap_or_default(),
        )
    }

    /// A body of a daemon before the per-session end of panes, or before
    /// the activity time: it ends where those fields would start.
    fn decode_older(body: &[u8]) -> Result<(Self, &[u8]), PersistError> {
        if let Ok((o, rest)) = postcard::take_from_bytes::<SavedSessionNoExit>(body) {
            let s = Self {
                saved_ms: o.saved_ms,
                created_ms: o.created_ms,
                doc: o.doc,
                launch: o.launch,
                last_active_ms: o.last_active_ms,
                on_exit: None,
            };
            return Ok((s, rest));
        }
        let (o, rest): (SavedSessionBefore, &[u8]) =
            postcard::take_from_bytes(body).map_err(|_| PersistError::Invalid("encoding"))?;
        let s = Self {
            saved_ms: o.saved_ms,
            created_ms: o.created_ms,
            doc: o.doc,
            launch: o.launch,
            last_active_ms: None,
            on_exit: None,
        };
        Ok((s, rest))
    }

    /// Decodes and validates file bytes. With `expect`, the document must
    /// belong to that session (the file's name).
    pub fn decode(b: &[u8], expect: Option<SessionId>) -> Result<Self, PersistError> {
        if b.len() > LAYOUT_FILE_MAX {
            return Err(PersistError::TooLarge);
        }
        let body = unframe(LAYOUT_MAGIC, b)?;
        let (s, rest): (Self, &[u8]) = match postcard::take_from_bytes(body) {
            Ok(r) => r,
            Err(_) => Self::decode_older(body)?,
        };
        if !rest.is_empty() {
            return Err(PersistError::Invalid("trailing bytes"));
        }
        if expect.is_some_and(|id| id != s.doc.session) {
            return Err(PersistError::Invalid(
                "session id differs from the file name",
            ));
        }
        s.validate()?;
        Ok(s)
    }
}

/// Fuzz body of `persisted_layout` (spec 23.4): the file decoder on the
/// input as a whole file, and on the input as the body of a well-framed
/// file (so mutations reach the postcard decoder and the validators past
/// the checksum). Never panics.
#[doc(hidden)]
pub fn fuzz_persisted_layout(data: &[u8]) {
    let _ = SavedSession::decode(data, None);
    if data.len() <= LAYOUT_FILE_MAX - HEADER_LEN {
        let _ = SavedSession::decode(&frame(LAYOUT_MAGIC, data), None);
    }
}

fn layout_name(id: SessionId) -> String {
    format!("{}.layout", id.0)
}

fn parse_layout_name(name: &str) -> Option<SessionId> {
    let digits = name.strip_suffix(".layout")?;
    if digits.is_empty() || digits.len() > 20 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if digits.len() > 1 && digits.starts_with('0') {
        return None;
    }
    digits.parse().ok().map(SessionId)
}

fn snap_name(s: SessionId, p: PaneId) -> String {
    format!("{}-{}.snap", s.0, p.0)
}

fn parse_snap_name(name: &str) -> Option<(SessionId, PaneId)> {
    let rest = name.strip_suffix(".snap")?;
    let (s, p) = rest.split_once('-')?;
    let num = |d: &str| {
        (!d.is_empty()
            && d.len() <= 20
            && d.bytes().all(|b| b.is_ascii_digit())
            && (d.len() == 1 || !d.starts_with('0')))
        .then(|| d.parse::<u64>().ok())
        .flatten()
    };
    Some((SessionId(num(s)?), PaneId(num(p)?)))
}

fn is_temp_name(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

/// Scrollback header after the common frame: session (u64 LE), pane (u64
/// LE), saved time (u64 LE).
#[cfg(test)]
const SNAP_META_LEN: usize = scrollback_file::SNAP_META_LEN;

/// Encodes a pane's saved state as a scrollback file (spec 5.10): the
/// attach-protocol snapshot container with inline images, zstd. History is
/// halved until the container fits `Limits::snapshot_bytes`.
pub fn encode_scrollback(
    session: SessionId,
    pane: PaneId,
    saved_ms: u64,
    state: &SavedState,
    params: &EngineParams,
) -> Result<Vec<u8>, PersistError> {
    scrollback_file::encode_scrollback(session, pane, saved_ms, state, params)
        .map_err(PersistError::from)
}

/// A scrollback file read back.
pub use scrollback_file::SavedScrollback;

/// Decodes and validates a scrollback file: frame, ids (equal to `expect`
/// when given), zstd bounded by `Limits::snapshot_bytes`, and the snapshot
/// decoder's own validation (spec 6.13).
pub fn decode_scrollback(
    b: &[u8],
    expect: Option<(SessionId, PaneId)>,
) -> Result<SavedScrollback, PersistError> {
    scrollback_file::decode_scrollback(b, expect).map_err(PersistError::from)
}

// ------------------------------------------------------------------ store

/// A session saved before a daemon restart (spec 5.10): listed in `ls` as
/// dormant until resurrected, killed or expired.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DormantSession {
    /// The saved file's contents (validated).
    pub saved: SavedSession,
    /// Panes with a saved scrollback file.
    pub scrollback: Vec<PaneId>,
}

impl DormantSession {
    /// Its id (the document's).
    #[must_use]
    pub fn id(&self) -> SessionId {
        self.saved.doc.session
    }

    /// Its `ls` entry (`dormant`, no clients).
    #[must_use]
    pub fn info(&self) -> SessionInfo {
        let d = &self.saved.doc;
        SessionInfo {
            id: d.session,
            name: d.name.clone(),
            tabs: u32::try_from(d.tabs.len()).unwrap_or(u32::MAX),
            panes: u32::try_from(d.panes.len()).unwrap_or(u32::MAX),
            cols: d.cols,
            rows: d.rows,
            policy: d.policy,
            clients: 0,
            created_ms: self.saved.created_ms,
            last_attached_ms: Some(self.saved.saved_ms),
            dormant: true,
            tmux: false,
            last_active_ms: self.saved.last_active_ms,
            running: false,
        }
    }

    /// Expired: saved more than `dormant_days` ago (spec 5.10, 18.5), or
    /// with a save time more than a day in the future (a clock that cannot
    /// be trusted keeps nothing forever).
    #[must_use]
    pub fn expired(&self, now_ms: u64, dormant_days: u32) -> bool {
        let saved = self.saved.saved_ms;
        saved > now_ms.saturating_add(DAY_MS)
            || now_ms.saturating_sub(saved) >= u64::from(dormant_days).saturating_mul(DAY_MS)
    }
}

/// What a start-up scan found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    /// Dormant sessions, most recently saved first.
    pub dormant: Vec<DormantSession>,
    /// Sessions removed (expired, or `resurrect = "never"`).
    pub removed: Vec<SessionId>,
    /// Files refused (left in place, named for the start-up log).
    pub refused: Vec<(PathBuf, String)>,
}

/// The layout and scrollback directories (synchronous; [`FilePersist`]
/// runs it on its writer thread).
#[derive(Clone, Debug)]
pub struct Store {
    sessions: PathBuf,
    scrollback: PathBuf,
}

impl Store {
    /// Opens `<state>/sessiond/{sessions,scrollback}`, creating them 0700
    /// and checking them and `<state>/sessiond` (spec 18.1).
    pub fn open(state_dir: &Path) -> Result<Self, PersistError> {
        let base = state_dir.join(SESSIOND_DIR);
        ensure_private_dir(&base)?;
        let sessions = base.join(SESSIONS_DIR);
        let scrollback = base.join(SCROLLBACK_DIR);
        ensure_private_dir(&sessions)?;
        ensure_private_dir(&scrollback)?;
        Ok(Self {
            sessions,
            scrollback,
        })
    }

    /// The layout file of a session.
    #[must_use]
    pub fn layout_path(&self, id: SessionId) -> PathBuf {
        self.sessions.join(layout_name(id))
    }

    /// The scrollback file of a pane.
    #[must_use]
    pub fn scrollback_path(&self, s: SessionId, p: PaneId) -> PathBuf {
        self.scrollback.join(snap_name(s, p))
    }

    /// Writes a session's layout file.
    pub fn write_layout(&self, s: &SavedSession) -> Result<(), PersistError> {
        s.validate()?;
        write_atomic(&self.sessions, &layout_name(s.doc.session), &s.encode())
    }

    /// Reads and validates a session's layout file.
    pub fn load_layout(&self, id: SessionId) -> Result<SavedSession, PersistError> {
        let b = read_private(&self.layout_path(id), LAYOUT_FILE_MAX)?;
        SavedSession::decode(&b, Some(id))
    }

    /// Writes a pane's scrollback file.
    pub fn write_scrollback(
        &self,
        s: SessionId,
        p: PaneId,
        saved_ms: u64,
        state: &SavedState,
        params: &EngineParams,
    ) -> Result<(), PersistError> {
        let b = encode_scrollback(s, p, saved_ms, state, params)?;
        write_atomic(&self.scrollback, &snap_name(s, p), &b)
    }

    /// Reads a pane's scrollback file; `Ok(None)` when there is none.
    pub fn load_scrollback(
        &self,
        s: SessionId,
        p: PaneId,
    ) -> Result<Option<SavedScrollback>, PersistError> {
        let path = self.scrollback_path(s, p);
        if std::fs::symlink_metadata(&path).is_err() {
            return Ok(None);
        }
        let b = read_private(&path, SNAP_FILE_MAX)?;
        decode_scrollback(&b, Some((s, p))).map(Some)
    }

    /// Removes a pane's scrollback file (resurrected, closed, or persistence
    /// turned off).
    pub fn remove_scrollback(&self, s: SessionId, p: PaneId) -> Result<(), PersistError> {
        remove_if_present(&self.scrollback_path(s, p))
    }

    /// Scrollback files present, by session.
    fn scrollback_files(&self) -> BTreeMap<SessionId, Vec<PaneId>> {
        let mut out: BTreeMap<SessionId, Vec<PaneId>> = BTreeMap::new();
        for name in dir_names(&self.scrollback) {
            if let Some((s, p)) = parse_snap_name(&name) {
                out.entry(s).or_default().push(p);
            }
        }
        out
    }

    /// Removes every scrollback file (persistence turned off).
    pub fn remove_all_scrollback(&self) -> Result<(), PersistError> {
        for name in dir_names(&self.scrollback) {
            if parse_snap_name(&name).is_some() || is_temp_name(&name) {
                remove_if_present(&self.scrollback.join(name))?;
            }
        }
        Ok(())
    }

    /// Removes a session's layout file and scrollback files (killed,
    /// ended, expired, or resurrected under a new id).
    pub fn remove_session(&self, id: SessionId) -> Result<(), PersistError> {
        remove_if_present(&self.layout_path(id))?;
        for name in dir_names(&self.scrollback) {
            if parse_snap_name(&name).is_some_and(|(s, _)| s == id) {
                remove_if_present(&self.scrollback.join(name))?;
            }
        }
        Ok(())
    }

    /// The start-up scan, before any session exists (spec 5.10): stale
    /// temporary files are removed; every layout file is read and
    /// validated; with `resurrect = "never"` or after `dormant_days` a
    /// session's files are removed; scrollback files of no listed session
    /// are removed; other files are refused (left alone and reported).
    #[must_use]
    pub fn scan(&self, now_ms: u64, policy: Resurrect, dormant_days: u32) -> Scan {
        let mut scan = Scan::default();
        for name in dir_names(&self.sessions) {
            let path = self.sessions.join(&name);
            if is_temp_name(&name) {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            let Some(id) = parse_layout_name(&name) else {
                scan.refused.push((path, "unexpected file".into()));
                continue;
            };
            if policy == Resurrect::Never {
                let _ = self.remove_session(id);
                scan.removed.push(id);
                continue;
            }
            match self.load_layout(id) {
                Ok(saved) => {
                    let d = DormantSession {
                        saved,
                        scrollback: Vec::new(),
                    };
                    if d.expired(now_ms, dormant_days) {
                        let _ = self.remove_session(id);
                        scan.removed.push(id);
                    } else {
                        scan.dormant.push(d);
                    }
                }
                Err(e) => scan.refused.push((path, e.to_string())),
            }
        }
        let mut snaps = self.scrollback_files();
        for d in &mut scan.dormant {
            if let Some(mut panes) = snaps.remove(&d.id()) {
                panes.retain(|p| d.saved.doc.panes.iter().any(|f| f.pane == *p));
                panes.sort();
                d.scrollback = panes;
            }
        }
        for name in dir_names(&self.scrollback) {
            let path = self.scrollback.join(&name);
            if is_temp_name(&name) {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            match parse_snap_name(&name) {
                Some((s, p)) => {
                    let kept = scan
                        .dormant
                        .iter()
                        .any(|d| d.id() == s && d.scrollback.contains(&p));
                    let refused = scan
                        .refused
                        .iter()
                        .any(|(r, _)| r.file_name() == Some(layout_name(s).as_ref()));
                    if !kept && !refused {
                        let _ = std::fs::remove_file(&path);
                    }
                }
                None => scan.refused.push((path, "unexpected file".into())),
            }
        }
        scan.dormant
            .sort_by_key(|d| std::cmp::Reverse(d.saved.saved_ms));
        scan.removed.sort();
        scan
    }

    /// Removes dormant sessions that expired since the scan; returns their
    /// ids. The running daemon does not call it: its actor forgets its own
    /// list once a day and at a reload, and their files go through the
    /// writer (`Persist::session_ended`).
    pub fn expire(
        &self,
        dormant: &mut Vec<DormantSession>,
        now_ms: u64,
        dormant_days: u32,
    ) -> Vec<SessionId> {
        let mut gone = Vec::new();
        dormant.retain(|d| {
            if d.expired(now_ms, dormant_days) {
                let _ = self.remove_session(d.id());
                gone.push(d.id());
                false
            } else {
                true
            }
        });
        gone
    }
}

/// The names in a directory (at most [`SCAN_MAX`]; names that are not
/// UTF-8 are skipped).
fn dir_names(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.take(SCAN_MAX)
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect()
}

// ------------------------------------------------------------------ resurrection

/// Whether attaching to a dormant session resurrects it (spec 5.10):
/// `"shells"` does; `"ask"` needs `resurrect -t NAME`; `"never"` has no
/// dormant sessions.
#[must_use]
pub fn attach_resurrects(policy: Resurrect) -> bool {
    policy == Resurrect::Shells
}

/// Whether `resurrect -t NAME` may revive a dormant session.
#[must_use]
pub fn explicit_resurrect_allowed(policy: Resurrect) -> bool {
    policy != Resurrect::Never
}

/// One pane of a resurrected session: always a fresh shell of its profile
/// in its directory (spec 5.10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResurrectPane {
    /// Pane (the saved id; the daemon may renumber).
    pub pane: PaneId,
    /// Profile whose shell to start.
    pub profile: Option<String>,
    /// Directory to start in (the daemon falls back when it is gone).
    pub cwd: Option<PathBuf>,
    /// "was running: <argv>" when the pane ran something other than a
    /// shell; shown as a banner, never run.
    pub banner: Option<String>,
    /// A scrollback file exists: restore it above the new shell's prompt
    /// with a separator line.
    pub scrollback: bool,
}

/// What resurrecting a dormant session does.
#[derive(Clone, Debug)]
pub struct Resurrection {
    /// Tabs, splits, zoom, focus and tray order as saved.
    pub layout: SessionLayout,
    /// One entry per pane, in the document's order.
    pub panes: Vec<ResurrectPane>,
}

/// The banner text for a pane that ran another program (spec 5.10).
#[must_use]
pub fn was_running_banner(argv: &[String]) -> String {
    sanitize(&format!("was running: {}", argv.join(" ")), MESSAGE_MAX)
}

/// Shells by basename, for [`default_is_shell`].
const SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "mksh",
    "tcsh",
    "csh",
    "nu",
    "elvish",
    "xonsh",
    "ion",
    "pwsh",
    "powershell",
    "cmd",
];

/// Whether a pane ran a shell: no saved `argv` (the profile's default), or
/// a first element whose basename (without `.exe` and a leading `-` of a
/// login shell) is a known shell. The daemon may pass its own test that
/// also knows the profile's configured shell.
#[must_use]
pub fn default_is_shell(l: &SavedLaunch) -> bool {
    argv_is_shell(&l.argv)
}

/// Whether an `argv` starts a shell: empty (the profile's default), or a
/// first element whose basename (without `.exe` and a leading `-` of a
/// login shell) is a known shell.
#[must_use]
pub fn argv_is_shell(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return true;
    };
    let base = first.rsplit(['/', '\\']).next().unwrap_or(first);
    let base = base.strip_prefix('-').unwrap_or(base);
    let base = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(base);
    SHELLS.iter().any(|s| s.eq_ignore_ascii_case(base))
}

/// Plans the resurrection of a dormant session (spec 5.10, `resurrect =
/// "shells"`): the saved layout rebuilt, and per pane a fresh shell of its
/// profile in its directory, with a banner when it ran another program.
/// Commands are never re-run.
pub fn plan_resurrection(
    d: &DormantSession,
    is_shell: &dyn Fn(&SavedLaunch) -> bool,
) -> Result<Resurrection, PersistError> {
    let layout = d.saved.validate()?;
    let panes = d
        .saved
        .doc
        .panes
        .iter()
        .map(|f| {
            let l = d.saved.launch.iter().find(|l| l.pane == f.pane);
            ResurrectPane {
                pane: f.pane,
                profile: l.map_or_else(|| f.profile.clone(), |l| l.profile.clone()),
                cwd: l.and_then(|l| l.cwd.as_deref()).map(PathBuf::from),
                banner: l
                    .filter(|l| !is_shell(l))
                    .map(|l| was_running_banner(&l.argv)),
                scrollback: d.scrollback.contains(&f.pane),
            }
        })
        .collect();
    Ok(Resurrection { layout, panes })
}

// ------------------------------------------------------------------ debouncing

/// Which keys are due to be written (spec 5.10's 1 s debounce): the first
/// change of a key schedules it `delay` later, and later changes before
/// then ride along, so a key is written at most once per `delay` and never
/// more than `delay` after a change. Pure, for tests with a fake clock.
#[derive(Clone, Debug)]
pub struct Debouncer<K: Ord + Copy> {
    delay: Duration,
    due: BTreeMap<K, Instant>,
}

impl<K: Ord + Copy> Debouncer<K> {
    /// With `delay`.
    #[must_use]
    pub fn new(delay: Duration) -> Self {
        Self {
            delay,
            due: BTreeMap::new(),
        }
    }

    /// `k` changed at `now`.
    pub fn note(&mut self, k: K, now: Instant) {
        self.due.entry(k).or_insert(now + self.delay);
    }

    /// Forgets `k` (its write is no longer wanted).
    pub fn cancel(&mut self, k: K) {
        self.due.remove(&k);
    }

    /// Keys due at `now`, removed from the schedule.
    pub fn take_due(&mut self, now: Instant) -> Vec<K> {
        let due: Vec<K> = self
            .due
            .iter()
            .filter(|(_, t)| **t <= now)
            .map(|(k, _)| *k)
            .collect();
        for k in &due {
            self.due.remove(k);
        }
        due
    }

    /// Every scheduled key, removed (a flush).
    pub fn take_all(&mut self) -> Vec<K> {
        std::mem::take(&mut self.due).into_keys().collect()
    }

    /// The earliest due time.
    #[must_use]
    pub fn next_due(&self) -> Option<Instant> {
        self.due.values().min().copied()
    }
}

// ------------------------------------------------------------------ the writer

/// How [`FilePersist`] starts.
#[derive(Clone)]
pub struct PersistOptions {
    /// The state directory (`AppDirs::state`); files go under
    /// `<state>/sessiond/`.
    pub state_dir: PathBuf,
    /// `sessiond.persist_scrollback`.
    pub persist_scrollback: bool,
    /// `sessiond.resurrect`.
    pub resurrect: Resurrect,
    /// `sessiond.dormant_days`.
    pub dormant_days: u32,
    /// Where the daemon identity is kept (spec 18.3, 18.4); `None`:
    /// checkpoints stay unsigned.
    pub key_store: Option<Arc<dyn KeyStore>>,
}

impl std::fmt::Debug for PersistOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistOptions")
            .field("state_dir", &self.state_dir)
            .field("persist_scrollback", &self.persist_scrollback)
            .field("resurrect", &self.resurrect)
            .field("dormant_days", &self.dormant_days)
            .field("key_store", &self.key_store.is_some())
            .finish()
    }
}

/// Work for the writer thread.
enum Job {
    Layout {
        s: SessionId,
        at_ms: u64,
        doc: Box<LayoutDoc>,
        launch: Vec<LaunchFacts>,
    },
    Forget(SessionId),
    ForgetPane(SessionId, PaneId),
    Created(SessionId, u64),
    Active(SessionId, Option<u64>),
    OnExit(SessionId, Option<PaneOnExit>),
    PurgeScrollback,
    Scrollback {
        s: SessionId,
        pane: PaneId,
        at_ms: u64,
        state: Box<(SavedState, EngineParams)>,
    },
    Flush(SyncSender<()>),
}

/// Errors kept for the daemon's log (oldest dropped past this).
const ERRORS_KEPT: usize = 32;

#[derive(Default)]
struct Errors(Mutex<Vec<String>>);

impl Errors {
    fn note(&self, e: &PersistError) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if g.len() >= ERRORS_KEPT {
            g.remove(0);
        }
        g.push(e.to_string());
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// The daemon's [`Persist`]: layout files debounced on a writer thread,
/// scrollback saves on the same thread, access-log records on their own
/// thread. Neither thread wakes while there is nothing to write (the
/// access log's ticks aside, every 10 minutes). Dropping it writes
/// what is pending and stops both threads (the clean-exit write of spec
/// 5.10).
pub struct FilePersist {
    store: Store,
    jobs: Mutex<Option<mpsc::Sender<Job>>>,
    snaps_queued: Arc<AtomicUsize>,
    persist_scrollback: AtomicBool,
    /// `sessiond.dormant_days` at the start (the scan's); the actor keeps
    /// each reload's.
    dormant_days: u32,
    access: Mutex<Option<SyncSender<AccessRecord>>>,
    dropped: Arc<AtomicU64>,
    errors: Arc<Errors>,
    writer: Mutex<Option<JoinHandle<()>>>,
    access_thread: Mutex<Option<JoinHandle<()>>>,
    access_dir: PathBuf,
}

impl std::fmt::Debug for FilePersist {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilePersist")
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl FilePersist {
    /// Opens the directories, scans the saved sessions (see
    /// [`Store::scan`]), removes scrollback files when persistence is off,
    /// and opens the access log; starts the two threads. Fails when a
    /// directory or the access log fails its checks (the daemon then
    /// refuses to start, naming the path, spec 18.1).
    pub fn open(o: PersistOptions) -> Result<(Self, Scan), PersistError> {
        let store = Store::open(&o.state_dir)?;
        let now = now_ms();
        let mut scan = store.scan(now, o.resurrect, o.dormant_days);
        if !o.persist_scrollback {
            store.remove_all_scrollback()?;
            for d in &mut scan.dormant {
                d.scrollback.clear();
            }
        }
        let access_dir = o.state_dir.join(SESSIOND_DIR);
        let log = AccessLog::open(&access_dir, o.key_store.clone(), now)?;

        let errors = Arc::new(Errors::default());
        let snaps_queued = Arc::new(AtomicUsize::new(0));
        let created: BTreeMap<SessionId, u64> = scan
            .dormant
            .iter()
            .map(|d| (d.id(), d.saved.created_ms))
            .collect();
        let (jobs, rx) = mpsc::channel::<Job>();
        let writer = {
            let store = store.clone();
            let errors = Arc::clone(&errors);
            let queued = Arc::clone(&snaps_queued);
            std::thread::Builder::new()
                .name("sessiond-persist".into())
                .spawn(move || {
                    Writer {
                        store,
                        pending: BTreeMap::new(),
                        deb: Debouncer::new(DEBOUNCE),
                        created,
                        active: BTreeMap::new(),
                        on_exit: BTreeMap::new(),
                        errors,
                        queued,
                    }
                    .run(&rx);
                })
                .map_err(|e| io_err(&o.state_dir, &e))?
        };
        let dropped = Arc::new(AtomicU64::new(0));
        let (access, access_rx) = mpsc::sync_channel::<AccessRecord>(ACCESS_QUEUE);
        let access_thread = {
            let dropped = Arc::clone(&dropped);
            let errors = Arc::clone(&errors);
            std::thread::Builder::new()
                .name("sessiond-access-log".into())
                .spawn(move || access_loop(log, &access_rx, &dropped, &errors))
                .map_err(|e| io_err(&access_dir, &e))?
        };
        Ok((
            Self {
                store,
                jobs: Mutex::new(Some(jobs)),
                snaps_queued,
                persist_scrollback: AtomicBool::new(o.persist_scrollback),
                dormant_days: o.dormant_days,
                access: Mutex::new(Some(access)),
                dropped,
                errors,
                writer: Mutex::new(Some(writer)),
                access_thread: Mutex::new(Some(access_thread)),
                access_dir,
            },
            scan,
        ))
    }

    fn send(&self, j: Job) {
        if let Some(tx) = lock(&self.jobs).as_ref() {
            let _ = tx.send(j);
        }
    }

    /// The store, for synchronous reads (dormant layouts, scrollback on
    /// resurrection).
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The directory holding the access log (`<state>/sessiond`), for
    /// [`verify_log`].
    #[must_use]
    pub fn access_log_dir(&self) -> &Path {
        &self.access_dir
    }

    /// A session ended or was killed, or a dormant one was resurrected
    /// under a new id: its pending write is dropped and its files removed.
    pub fn forget(&self, s: SessionId) {
        self.send(Job::Forget(s));
    }

    /// A pane closed: its scrollback file is removed.
    pub fn forget_pane(&self, s: SessionId, pane: PaneId) {
        self.send(Job::ForgetPane(s, pane));
    }

    /// Records a session's creation time (a resurrected session keeps its
    /// original one); otherwise the first layout change counts.
    pub fn set_created(&self, s: SessionId, created_ms: u64) {
        self.send(Job::Created(s, created_ms));
    }

    /// Records a session's last activity (ms; `None` unknown), written with
    /// its next layout write (remote-sessions spec 27.1).
    pub fn set_active(&self, s: SessionId, ms: Option<u64>) {
        self.send(Job::Active(s, ms));
    }

    /// Records what a session's panes do when their program ends (`None`:
    /// the service-wide setting), written with its next layout write.
    pub fn set_on_exit(&self, s: SessionId, on_exit: Option<PaneOnExit>) {
        self.send(Job::OnExit(s, on_exit));
    }

    /// `sessiond.persist_scrollback` changed (live): turning it off removes
    /// every scrollback file.
    pub fn set_persist_scrollback(&self, on: bool) {
        let was = self.persist_scrollback.swap(on, Ordering::SeqCst);
        if was && !on {
            self.send(Job::PurgeScrollback);
        }
    }

    /// `sessiond.dormant_days` as the files were opened with: the age at
    /// which the actor forgets a dormant session while it runs (the start
    /// scan forgot the older ones).
    #[must_use]
    pub fn dormant_days(&self) -> u32 {
        self.dormant_days
    }

    /// Whether pane state is saved (`sessiond.persist_scrollback`): the
    /// actor takes no snapshot for nothing.
    #[must_use]
    pub fn persists_scrollback(&self) -> bool {
        self.persist_scrollback.load(Ordering::SeqCst)
    }

    /// Queues a pane's saved state (every [`SCROLLBACK_INTERVAL`] and at
    /// clean exit, from the daemon's timer; encoding and compression happen
    /// on the writer thread). Ignored unless `persist_scrollback` is on;
    /// dropped when 64 saves are already waiting (the next period saves
    /// again).
    pub fn save_scrollback(
        &self,
        s: SessionId,
        pane: PaneId,
        state: SavedState,
        params: EngineParams,
    ) {
        if !self.persist_scrollback.load(Ordering::SeqCst) {
            return;
        }
        if self.snaps_queued.fetch_add(1, Ordering::SeqCst) >= SNAP_QUEUE {
            self.snaps_queued.fetch_sub(1, Ordering::SeqCst);
            self.errors
                .note(&PersistError::Invalid("scrollback queue full"));
            return;
        }
        self.send(Job::Scrollback {
            s,
            pane,
            at_ms: now_ms(),
            state: Box::new((state, params)),
        });
    }

    /// Writes every pending layout now and waits for it (clean exit,
    /// tests).
    pub fn flush(&self) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send(Job::Flush(tx));
        let _ = rx.recv();
    }

    /// Errors since the last call (for the daemon's log).
    #[must_use]
    pub fn take_errors(&self) -> Vec<String> {
        self.errors.take()
    }

    /// Stops both threads after writing everything pending; idempotent
    /// (also run on drop).
    pub fn shutdown(&self) {
        lock(&self.jobs).take();
        if let Some(h) = lock(&self.writer).take() {
            let _ = h.join();
        }
        lock(&self.access).take();
        if let Some(h) = lock(&self.access_thread).take() {
            let _ = h.join();
        }
    }
}

impl Drop for FilePersist {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Persist for FilePersist {
    fn session_ended(&self, s: SessionId) {
        self.forget(s);
    }

    fn pane_closed(&self, s: SessionId, pane: PaneId) {
        self.forget_pane(s, pane);
    }

    fn flush(&self) {
        FilePersist::flush(self);
    }

    fn layout_changed(&self, s: SessionId, doc: &LayoutDoc, launch: &[LaunchFacts]) {
        self.send(Job::Layout {
            s,
            at_ms: now_ms(),
            doc: Box::new(doc.clone()),
            launch: launch.to_vec(),
        });
    }

    fn access(&self, r: AccessRecord) {
        if let Some(tx) = lock(&self.access).as_ref()
            && let Err(TrySendError::Full(_)) = tx.try_send(r)
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Gives the record to the access queue if it has room, else back:
    /// never waits, so the actor is never held by a full log.
    fn access_try(&self, r: AccessRecord) -> crate::msg::Handed {
        let Some(tx) = lock(&self.access).as_ref().cloned() else {
            return crate::msg::Handed::Closed;
        };
        match tx.try_send(r) {
            Ok(()) => crate::msg::Handed::Taken,
            Err(TrySendError::Full(back)) => crate::msg::Handed::Full(back),
            Err(TrySendError::Disconnected(_)) => crate::msg::Handed::Closed,
        }
    }
}

/// The writer thread's state.
struct Writer {
    store: Store,
    /// Latest unwritten layout per session.
    pending: BTreeMap<SessionId, SavedSession>,
    deb: Debouncer<SessionId>,
    created: BTreeMap<SessionId, u64>,
    /// The last activity the actor reported per session.
    active: BTreeMap<SessionId, Option<u64>>,
    /// What each session's panes do at their end, as the actor said.
    on_exit: BTreeMap<SessionId, PaneOnExit>,
    errors: Arc<Errors>,
    queued: Arc<AtomicUsize>,
}

impl Writer {
    fn run(mut self, rx: &mpsc::Receiver<Job>) {
        loop {
            let job = match self.deb.next_due() {
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(t) => rx.recv_timeout(t.saturating_duration_since(Instant::now())),
            };
            match job {
                Ok(j) => self.handle(j),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    let all = self.deb.take_all();
                    self.write(&all);
                    return;
                }
            }
            // Also after a job, so a steady stream of jobs never starves
            // the due writes.
            let due = self.deb.take_due(Instant::now());
            self.write(&due);
        }
    }

    fn write(&mut self, keys: &[SessionId]) {
        for k in keys {
            if let Some(s) = self.pending.remove(k)
                && let Err(e) = self.store.write_layout(&s)
            {
                self.errors.note(&e);
            }
        }
    }

    fn handle(&mut self, j: Job) {
        let r = match j {
            Job::Layout {
                s,
                at_ms,
                mut doc,
                launch,
            } => {
                let created = *self.created.entry(s).or_insert(at_ms);
                let active = self.active.get(&s).copied().flatten();
                let on_exit = self.on_exit.get(&s).copied();
                doc.session = s;
                self.pending.insert(
                    s,
                    SavedSession::new(at_ms, created, *doc, &launch)
                        .with_last_active(active)
                        .with_on_exit(on_exit),
                );
                self.deb.note(s, Instant::now());
                Ok(())
            }
            Job::Forget(s) => {
                self.pending.remove(&s);
                self.deb.cancel(s);
                self.created.remove(&s);
                self.active.remove(&s);
                self.on_exit.remove(&s);
                self.store.remove_session(s)
            }
            Job::ForgetPane(s, p) => self.store.remove_scrollback(s, p),
            Job::Created(s, ms) => {
                self.created.insert(s, ms);
                Ok(())
            }
            Job::Active(s, ms) => {
                self.active.insert(s, ms);
                if let Some(p) = self.pending.get_mut(&s) {
                    p.last_active_ms = ms;
                }
                Ok(())
            }
            Job::OnExit(s, v) => {
                match v {
                    Some(v) => self.on_exit.insert(s, v),
                    None => self.on_exit.remove(&s),
                };
                if let Some(p) = self.pending.get_mut(&s) {
                    p.on_exit = v;
                }
                Ok(())
            }
            Job::PurgeScrollback => self.store.remove_all_scrollback(),
            Job::Scrollback {
                s,
                pane,
                at_ms,
                state,
            } => {
                self.queued.fetch_sub(1, Ordering::SeqCst);
                self.store
                    .write_scrollback(s, pane, at_ms, &state.0, &state.1)
            }
            Job::Flush(done) => {
                let all = self.deb.take_all();
                self.write(&all);
                let _ = done.send(());
                Ok(())
            }
        };
        if let Err(e) = r {
            self.errors.note(&e);
        }
    }
}

fn access_loop(
    mut log: AccessLog,
    rx: &mpsc::Receiver<AccessRecord>,
    dropped: &AtomicU64,
    errors: &Errors,
) {
    loop {
        let r = rx.recv_timeout(ACCESS_TICK);
        let lost = dropped.swap(0, Ordering::Relaxed);
        let now = now_ms();
        let res = match r {
            Ok(rec) => log.append(&rec, now),
            Err(RecvTimeoutError::Timeout) => log.tick(now),
            Err(RecvTimeoutError::Disconnected) => {
                if let Err(e) = log.close(now, lost) {
                    errors.note(&e);
                }
                return;
            }
        };
        if let Err(e) = res {
            errors.note(&e);
        }
        if lost > 0
            && let Err(e) = log.note_dropped(lost, now)
        {
            errors.note(&e);
        }
    }
}

/// Re-exported for the `--verify-log` entry point.
pub use access_log::{verify_log, verify_log_with_store};

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_crypto::MemoryKeyStore;
    use crabitty_session_proto::ids::{Instance, TabId};
    use crabitty_session_proto::intent::{Axis, SizePolicy};
    use crabitty_session_proto::layout::{
        Node, PaneFacts, Progress, TabDoc, TaskStateDoc, TrayDoc,
    };
    use crabitty_vt_core::snapshot::SaveOptions;
    use crabitty_vt_core::{Config, Size, Terminal};

    /// A private temporary state directory, removed on drop.
    pub(crate) struct TempState(pub(crate) PathBuf);

    impl TempState {
        pub(crate) fn new() -> Self {
            let p = std::env::temp_dir().join(format!("sessiond-test-{:016x}", random_u64()));
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut b = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                b.mode(0o700);
            }
            b.create(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempState {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn facts(p: u64, program: &str) -> PaneFacts {
        PaneFacts {
            pane: PaneId(p),
            instance: Instance(0),
            profile: Some("default".into()),
            program: program.into(),
            integrated: true,
            exited: None,
            command_since_ms: None,
            program_running: None,
            monitor_activity: false,
            monitor_silence_s: 0,
        }
    }

    /// Two tabs (a zoomed split and a single pane) and one parked pane.
    pub(crate) fn doc(session: u64, rev: u64) -> LayoutDoc {
        LayoutDoc {
            rev,
            daemon_now_ms: 1_000,
            session: SessionId(session),
            name: format!("work{session}"),
            cols: 120,
            rows: 40,
            policy: SizePolicy::Smallest,
            tabs: vec![
                TabDoc {
                    id: TabId(1),
                    name: Some("editor".into()),
                    root: Node::Split {
                        axis: Axis::Horizontal,
                        ratio_bits: 0.25f32.to_bits(),
                        first: Box::new(Node::Leaf(PaneId(1))),
                        second: Box::new(Node::Leaf(PaneId(2))),
                    },
                    focused: PaneId(2),
                    zoomed: Some(PaneId(2)),
                    history: vec![PaneId(1), PaneId(2)],
                    bell: false,
                    activity: true,
                    progress: Progress::None,
                },
                TabDoc {
                    id: TabId(2),
                    name: None,
                    root: Node::Leaf(PaneId(3)),
                    focused: PaneId(3),
                    zoomed: None,
                    history: vec![PaneId(3)],
                    bell: true,
                    activity: false,
                    progress: Progress::None,
                },
            ],
            active_tab: TabId(2),
            tray: vec![TrayDoc {
                pane: PaneId(4),
                from_tab: TabId(1),
                parked_ms: 500,
                started_ms: 400,
                state: TaskStateDoc::Running,
                bell: false,
                activity: false,
                unseen: false,
                title: "make".into(),
            }],
            panes: vec![
                facts(1, "bash"),
                facts(2, "vim"),
                facts(3, "zsh"),
                facts(4, "make"),
            ],
        }
    }

    /// A Unix-style test path made absolute for this platform: a drive
    /// on Windows, where `/home/u` is not absolute and is not persisted.
    fn abs(p: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!("C:{p}"))
        } else {
            PathBuf::from(p)
        }
    }

    fn launch(p: u64, argv: &[&str], cwd: &str) -> LaunchFacts {
        LaunchFacts {
            pane: PaneId(p),
            profile: Some("default".into()),
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            cwd: Some(abs(cwd)),
            title: format!("title {p}"),
        }
    }

    fn launches() -> Vec<LaunchFacts> {
        vec![
            launch(1, &["/bin/bash", "-l"], "/home/u"),
            launch(2, &["vim", "notes.txt"], "/home/u/src"),
            launch(3, &["-zsh"], "/tmp"),
            launch(4, &["make", "-j8"], "/home/u/build"),
        ]
    }

    pub(crate) fn saved(session: u64, saved_ms: u64) -> SavedSession {
        SavedSession::new(saved_ms, 10, doc(session, 3), &launches())
    }

    fn mode(p: &Path) -> u32 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            std::fs::symlink_metadata(p).unwrap().mode() & 0o777
        }
        // No mode bits on Windows: what a private file or directory
        // would have, so the tests check the rest of what they check.
        #[cfg(not(unix))]
        {
            if std::fs::symlink_metadata(p).unwrap().is_dir() {
                0o700
            } else {
                0o600
            }
        }
    }

    // ------------------------------------------------------------ format

    #[test]
    fn layout_file_round_trips() {
        let s = saved(7, 2_000);
        let b = s.encode();
        assert_eq!(&b[..8], &LAYOUT_MAGIC);
        assert_eq!(SavedSession::decode(&b, Some(SessionId(7))).unwrap(), s);
        assert_eq!(SavedSession::decode(&b, None).unwrap(), s);
    }

    #[test]
    fn the_end_of_panes_is_saved_and_an_older_file_reads_it_as_unset() {
        for v in [PaneOnExit::Hold, PaneOnExit::Close, PaneOnExit::HoldOnError] {
            let s = saved(7, 2_000)
                .with_last_active(Some(1_900))
                .with_on_exit(Some(v));
            let back = SavedSession::decode(&s.encode(), Some(SessionId(7))).unwrap();
            assert_eq!(back, s);
            assert_eq!(back.on_exit, Some(v));
        }
        // A file of a daemon before the field: the activity time is kept.
        let s = saved(7, 2_000).with_last_active(Some(1_900));
        let body = postcard::to_allocvec(&s).unwrap();
        let old = frame(LAYOUT_MAGIC, &body[..body.len() - 1]);
        let back = SavedSession::decode(&old, Some(SessionId(7))).unwrap();
        assert_eq!(back, s);
        assert_eq!((back.last_active_ms, back.on_exit), (Some(1_900), None));
    }

    #[test]
    fn the_last_activity_is_saved_and_an_older_file_reads_it_as_unknown() {
        let s = saved(7, 2_000).with_last_active(Some(1_900));
        let back = SavedSession::decode(&s.encode(), Some(SessionId(7))).unwrap();
        assert_eq!(back.last_active_ms, Some(1_900));
        assert_eq!(
            DormantSession {
                saved: back,
                scrollback: Vec::new()
            }
            .info()
            .last_active_ms,
            Some(1_900)
        );
        // A file of a daemon before the field ends where it would start
        // (it and the end of panes after it are `None`, one byte each, at
        // the end of the body).
        let body = postcard::to_allocvec(&saved(7, 2_000)).unwrap();
        let old = frame(LAYOUT_MAGIC, &body[..body.len() - 2]);
        let back = SavedSession::decode(&old, Some(SessionId(7))).unwrap();
        assert_eq!(back, saved(7, 2_000));
        assert_eq!(back.last_active_ms, None);
        let info = DormantSession {
            saved: back,
            scrollback: Vec::new(),
        }
        .info();
        assert_eq!((info.last_active_ms, info.running), (None, false));
    }

    #[test]
    fn layout_file_for_another_session_is_refused() {
        let b = saved(7, 2_000).encode();
        assert_eq!(
            SavedSession::decode(&b, Some(SessionId(8))),
            Err(PersistError::Invalid(
                "session id differs from the file name"
            ))
        );
    }

    #[test]
    fn truncated_layout_files_are_refused() {
        let b = saved(7, 2_000).encode();
        for n in 0..b.len() {
            assert!(SavedSession::decode(&b[..n], None).is_err(), "prefix {n}");
        }
        let mut longer = b.clone();
        longer.push(0);
        assert!(SavedSession::decode(&longer, None).is_err());
    }

    #[test]
    fn corrupted_layout_files_are_refused() {
        let b = saved(7, 2_000).encode();
        for i in (0..b.len()).step_by(3) {
            let mut c = b.clone();
            c[i] ^= 0x41;
            assert!(SavedSession::decode(&c, None).is_err(), "byte {i}");
        }
    }

    #[test]
    fn other_versions_and_magics_are_refused() {
        let s = saved(7, 2_000);
        let body = postcard::to_allocvec(&s).unwrap();
        let mut b = frame(LAYOUT_MAGIC, &body);
        b[8] = 2;
        assert_eq!(
            SavedSession::decode(&b, None),
            Err(PersistError::Invalid("format version"))
        );
        let b = frame(SNAP_MAGIC, &body);
        assert_eq!(
            SavedSession::decode(&b, None),
            Err(PersistError::Invalid("magic"))
        );
    }

    #[test]
    fn trailing_bytes_inside_the_body_are_refused() {
        let mut body = postcard::to_allocvec(&saved(7, 2_000)).unwrap();
        body.push(0);
        assert_eq!(
            SavedSession::decode(&frame(LAYOUT_MAGIC, &body), None),
            Err(PersistError::Invalid("trailing bytes"))
        );
    }

    #[test]
    fn invalid_documents_are_refused_after_decoding() {
        // Focus outside its tab: postcard accepts it, validation does not.
        let mut s = saved(7, 2_000);
        s.doc.tabs[0].focused = PaneId(3);
        let b = frame(LAYOUT_MAGIC, &postcard::to_allocvec(&s).unwrap());
        assert_eq!(
            SavedSession::decode(&b, None),
            Err(PersistError::Invalid("layout document"))
        );
        // No tabs at all.
        let mut s = saved(7, 2_000);
        s.doc.tabs.clear();
        let b = frame(LAYOUT_MAGIC, &postcard::to_allocvec(&s).unwrap());
        assert!(SavedSession::decode(&b, None).is_err());
    }

    #[test]
    fn hostile_launch_facts_are_refused() {
        type Mutation = Box<dyn Fn(&mut SavedSession)>;
        let cases: Vec<Mutation> = vec![
            Box::new(|s| s.launch[0].argv.push("rm -rf ~\u{1b}[2J".into())),
            Box::new(|s| s.launch[0].pane = PaneId(99)),
            Box::new(|s| {
                let l = s.launch[0].clone();
                s.launch.push(l);
            }),
            Box::new(|s| s.launch[0].cwd = Some("relative/dir".into())),
            Box::new(|s| s.launch[0].title = "a\u{202e}b".into()),
            Box::new(|s| s.launch[0].profile = Some("x".repeat(65))),
            Box::new(|s| s.launch[0].argv = vec!["a".into(); ARGV_MAX + 1]),
            Box::new(|s| s.launch[0].argv = vec!["a".repeat(4000), "b".repeat(200)]),
        ];
        for (i, f) in cases.iter().enumerate() {
            let mut s = saved(7, 2_000);
            f(&mut s);
            let b = frame(LAYOUT_MAGIC, &postcard::to_allocvec(&s).unwrap());
            assert!(SavedSession::decode(&b, None).is_err(), "case {i}");
        }
    }

    #[test]
    fn launch_facts_are_sanitised_on_save() {
        let mut l = launch(1, &["vim", "a\u{1b}]52;c;x\u{7}b"], "/home/u");
        l.title = "t\u{9b}31m".into();
        l.profile = Some("bad\nname".into());
        let mut many = launch(2, &[], "rel/ative");
        many.argv = vec!["y".repeat(3000); 10];
        let s = SavedSession::new(
            1,
            1,
            doc(7, 1),
            &[
                l,
                many,
                launch(99, &["ghost"], "/"),
                launch(1, &["dup"], "/"),
            ],
        );
        assert_eq!(s.launch.len(), 2, "unknown and repeated panes left out");
        assert_eq!(s.launch[0].argv[1], "a]52;c;xb");
        assert_eq!(s.launch[0].title, "t31m");
        assert_eq!(s.launch[0].profile, None);
        assert_eq!(s.launch[1].cwd, None);
        assert!(s.launch[1].argv.iter().map(String::len).sum::<usize>() <= ARGV_TOTAL_MAX);
        SavedSession::decode(&s.encode(), None).expect("a sanitised file loads");
    }

    /// Postcard bytes of a `SavedSession` up to its first tab's root, then
    /// `depth` nested splits.
    fn deep_tree_body(depth: usize) -> Vec<u8> {
        let mut b = vec![1, 1, 1, 1, 7, 1, b'a', 80, 24, 0, 1, 1, 0];
        let ratio = postcard::to_allocvec(&0.5f32.to_bits()).unwrap();
        for _ in 0..depth {
            b.push(1); // Split
            b.push(0); // Horizontal
            b.extend_from_slice(&ratio);
        }
        b
    }

    #[test]
    fn deep_split_trees_are_refused_without_overflowing_the_stack() {
        for depth in [300, 200_000] {
            let b = frame(LAYOUT_MAGIC, &deep_tree_body(depth));
            assert_eq!(
                SavedSession::decode(&b, None),
                Err(PersistError::Invalid("encoding")),
                "depth {depth}"
            );
        }
    }

    #[test]
    fn fuzz_body_survives_mutations() {
        let b = saved(7, 2_000).encode();
        let body = b[HEADER_LEN..].to_vec();
        fuzz_persisted_layout(&b);
        fuzz_persisted_layout(&body);
        fuzz_persisted_layout(&deep_tree_body(100_000));
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..2000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mut m = body.clone();
            let i = (x as usize) % m.len();
            m[i] = (x >> 32) as u8;
            if x & 1 == 0 {
                m.truncate((x as usize >> 8) % (m.len() + 1));
            }
            fuzz_persisted_layout(&m);
        }
    }

    /// Writes the fuzz seeds (run once with `PERSIST_WRITE_SEEDS=1`).
    /// Unix only: the committed seeds hold Unix working directories; a
    /// Windows build's fixture paths carry a drive (see [`abs`]).
    #[cfg(unix)]
    #[test]
    fn fuzz_seeds() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/persisted_layout");
        let valid = saved(7, 2_000).encode();
        let seeds: Vec<(&str, Vec<u8>)> = vec![
            ("valid-file", valid.clone()),
            ("valid-body", valid[HEADER_LEN..].to_vec()),
            ("truncated-file", valid[..valid.len() / 2].to_vec()),
            ("deep-tree-body", deep_tree_body(400)),
        ];
        if std::env::var_os("PERSIST_WRITE_SEEDS").is_some() {
            for (n, b) in &seeds {
                std::fs::write(dir.join(n), b).unwrap();
            }
        }
        for (n, b) in &seeds {
            let on_disk = std::fs::read(dir.join(n)).unwrap();
            assert_eq!(
                &on_disk, b,
                "seed {n} is stale; rerun with PERSIST_WRITE_SEEDS=1"
            );
        }
        SavedSession::decode(&std::fs::read(dir.join("valid-file")).unwrap(), None).unwrap();
    }

    // ------------------------------------------------------------ store

    #[test]
    fn layout_files_are_written_atomically_with_private_modes() {
        let t = TempState::new();
        let store = Store::open(&t.0).unwrap();
        assert_eq!(mode(&t.0.join("sessiond")), 0o700);
        assert_eq!(mode(&t.0.join("sessiond/sessions")), 0o700);
        assert_eq!(mode(&t.0.join("sessiond/scrollback")), 0o700);
        store.write_layout(&saved(7, 2_000)).unwrap();
        let mut s2 = saved(7, 3_000);
        s2.doc.rev = 9;
        store.write_layout(&s2).unwrap();
        let path = store.layout_path(SessionId(7));
        assert_eq!(mode(&path), 0o600);
        assert_eq!(store.load_layout(SessionId(7)).unwrap(), s2);
        let names = dir_names(&t.0.join("sessiond/sessions"));
        assert_eq!(names, vec!["7.layout".to_owned()], "no temporary file left");
    }

    #[test]
    fn invalid_documents_are_never_written() {
        let t = TempState::new();
        let store = Store::open(&t.0).unwrap();
        let mut s = saved(7, 2_000);
        s.doc.active_tab = TabId(42);
        assert!(store.write_layout(&s).is_err());
        assert!(dir_names(&t.0.join("sessiond/sessions")).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn planted_files_are_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let t = TempState::new();
        let store = Store::open(&t.0).unwrap();
        let dir = t.0.join("sessiond/sessions");
        let good = saved(1, now_ms()).encode();

        // A symbolic link to a valid file elsewhere.
        let outside = t.0.join("outside.layout");
        std::fs::write(&outside, saved(2, now_ms()).encode()).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("2.layout")).unwrap();
        assert!(matches!(
            store.load_layout(SessionId(2)),
            Err(PersistError::Unsafe {
                why: "a symbolic link",
                ..
            })
        ));

        // Group-readable.
        std::fs::write(dir.join("3.layout"), &good).unwrap();
        std::fs::set_permissions(dir.join("3.layout"), std::fs::Permissions::from_mode(0o640))
            .unwrap();
        assert!(matches!(
            store.load_layout(SessionId(3)),
            Err(PersistError::Unsafe { .. })
        ));

        // A directory, and a FIFO (opening it must not block).
        std::fs::create_dir(dir.join("4.layout")).unwrap();
        assert!(store.load_layout(SessionId(4)).is_err());
        // `mkfifo(1)`: rustix has `mknodat` on Linux only, and the test runs
        // on macOS too.
        assert!(
            std::process::Command::new("mkfifo")
                .args(["-m", "600"])
                .arg(dir.join("5.layout"))
                .status()
                .unwrap()
                .success()
        );
        assert!(matches!(
            store.load_layout(SessionId(5)),
            Err(PersistError::Unsafe {
                why: "not a regular file",
                ..
            })
        ));

        // Too large (sparse).
        let f = std::fs::File::create(dir.join("6.layout")).unwrap();
        f.set_len(LAYOUT_FILE_MAX as u64 + 1).unwrap();
        std::fs::set_permissions(dir.join("6.layout"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        assert_eq!(store.load_layout(SessionId(6)), Err(PersistError::TooLarge));

        // A valid file under another session's name.
        std::fs::write(dir.join("8.layout"), &good).unwrap();
        std::fs::set_permissions(dir.join("8.layout"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        assert!(store.load_layout(SessionId(8)).is_err());

        // A scan lists none of them, refuses each, removes nothing.
        let scan = store.scan(now_ms(), Resurrect::Shells, 7);
        assert!(scan.dormant.is_empty());
        assert_eq!(scan.refused.len(), 6, "{:?}", scan.refused);
        assert!(scan.removed.is_empty());
        assert!(outside.exists());
    }

    #[cfg(unix)]
    #[test]
    fn writes_replace_a_planted_link_never_its_target() {
        use std::os::unix::fs::PermissionsExt as _;
        let t = TempState::new();
        let store = Store::open(&t.0).unwrap();
        let victim = t.0.join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&victim, store.layout_path(SessionId(7))).unwrap();
        store.write_layout(&saved(7, 2_000)).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        let m = std::fs::symlink_metadata(store.layout_path(SessionId(7))).unwrap();
        assert!(m.is_file());
        store.load_layout(SessionId(7)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_directories_are_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let t = TempState::new();
        let base = t.0.join("sessiond");
        std::fs::create_dir(&base).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(
            Store::open(&t.0),
            Err(PersistError::Unsafe { .. })
        ));

        let t = TempState::new();
        let elsewhere = t.0.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(t.0.join("sessiond")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, t.0.join("sessiond/sessions")).unwrap();
        assert!(matches!(
            Store::open(&t.0),
            Err(PersistError::Unsafe {
                why: "a symbolic link",
                ..
            })
        ));
    }

    #[test]
    fn layout_and_snap_names() {
        assert_eq!(parse_layout_name("7.layout"), Some(SessionId(7)));
        assert_eq!(parse_layout_name("07.layout"), None);
        assert_eq!(parse_layout_name(".layout"), None);
        assert_eq!(parse_layout_name("7.layout.bak"), None);
        assert_eq!(parse_layout_name("99999999999999999999.layout"), None);
        assert_eq!(parse_snap_name("7-3.snap"), Some((SessionId(7), PaneId(3))));
        assert_eq!(parse_snap_name("7-03.snap"), None);
        assert_eq!(parse_snap_name("7.snap"), None);
        assert!(is_temp_name(".7.layout.0123.tmp"));
    }

    // ------------------------------------------------------------ dormant and resurrection

    #[test]
    fn scan_lists_dormant_sessions_and_expires_old_ones() {
        let t = TempState::new();
        let store = Store::open(&t.0).unwrap();
        let now = 100 * DAY_MS;
        store.write_layout(&saved(1, now - DAY_MS)).unwrap();
        store.write_layout(&saved(2, now - 2 * DAY_MS)).unwrap();
        store.write_layout(&saved(3, now - 8 * DAY_MS)).unwrap();
        store.write_layout(&saved(4, now + 3 * DAY_MS)).unwrap();
        std::fs::write(t.0.join("sessiond/sessions/.1.layout.00.tmp"), b"x").unwrap();
        let scan = store.scan(now, Resurrect::Shells, 7);
        let ids: Vec<u64> = scan.dormant.iter().map(|d| d.id().0).collect();
        assert_eq!(ids, vec![1, 2], "most recent first");
        assert_eq!(scan.removed, vec![SessionId(3), SessionId(4)]);
        assert!(scan.refused.is_empty());
        assert!(!store.layout_path(SessionId(3)).exists());
        assert_eq!(
            dir_names(&t.0.join("sessiond/sessions")).len(),
            2,
            "temp file removed"
        );

        let info = scan.dormant[0].info();
        assert!(info.dormant);
        assert_eq!(info.name, "work1");
        assert_eq!(
            (info.tabs, info.panes, info.cols, info.rows),
            (2, 4, 120, 40)
        );
        assert_eq!(info.created_ms, 10);
        assert_eq!(info.last_attached_ms, Some(now - DAY_MS));
        assert_eq!(info.clients, 0);

        let mut dormant = scan.dormant;
        let gone = store.expire(&mut dormant, now + 5 * DAY_MS + 1, 7);
        assert_eq!(gone, vec![SessionId(2)]);
        assert_eq!(dormant.len(), 1);
    }

    #[test]
    fn dormant_days_zero_keeps_nothing() {
        let t = TempState::new();
        let store = Store::open(&t.0).unwrap();
        store.write_layout(&saved(1, 5_000)).unwrap();
        let scan = store.scan(5_000, Resurrect::Shells, 0);
        assert!(scan.dormant.is_empty());
        assert_eq!(scan.removed, vec![SessionId(1)]);
    }

    #[test]
    fn resurrect_never_discards_saved_sessions() {
        let t = TempState::new();
        let store = Store::open(&t.0).unwrap();
        store.write_layout(&saved(1, 5_000)).unwrap();
        let scan = store.scan(5_000, Resurrect::Never, 7);
        assert!(scan.dormant.is_empty());
        assert_eq!(scan.removed, vec![SessionId(1)]);
        assert!(!store.layout_path(SessionId(1)).exists());
    }

    #[test]
    fn resurrect_policies() {
        assert!(attach_resurrects(Resurrect::Shells));
        assert!(!attach_resurrects(Resurrect::Ask));
        assert!(!attach_resurrects(Resurrect::Never));
        assert!(explicit_resurrect_allowed(Resurrect::Shells));
        assert!(explicit_resurrect_allowed(Resurrect::Ask));
        assert!(!explicit_resurrect_allowed(Resurrect::Never));
        let t = TempState::new();
        let store = Store::open(&t.0).unwrap();
        store.write_layout(&saved(1, 5_000)).unwrap();
        assert_eq!(store.scan(5_000, Resurrect::Ask, 7).dormant.len(), 1);
    }

    #[test]
    fn resurrection_restores_the_layout_and_respawns_shells_only() {
        let d = DormantSession {
            saved: saved(1, 5_000),
            scrollback: vec![PaneId(3)],
        };
        let r = plan_resurrection(&d, &default_is_shell).unwrap();
        // Tabs, splits, ratios, zoom, focus history, active tab and tray
        // order exactly as saved.
        let meta = |p: crabitty_core::layout::PaneId| {
            d.saved
                .doc
                .panes
                .iter()
                .find(|f| f.pane.0 == p.0)
                .cloned()
                .unwrap()
        };
        let back = r.layout.to_doc(&IdentityIds, &meta);
        assert_eq!(back.tabs, d.saved.doc.tabs);
        assert_eq!(back.active_tab, d.saved.doc.active_tab);
        assert_eq!(back.tray, d.saved.doc.tray);

        let p: Vec<_> = r
            .panes
            .iter()
            .map(|p| (p.pane.0, p.banner.clone()))
            .collect();
        assert_eq!(
            p,
            vec![
                (1, None),
                (2, Some("was running: vim notes.txt".into())),
                (3, None),
                (4, Some("was running: make -j8".into())),
            ]
        );
        assert_eq!(
            r.panes[1].cwd.as_deref(),
            Some(abs("/home/u/src").as_path())
        );
        assert_eq!(r.panes[1].profile.as_deref(), Some("default"));
        assert!(r.panes[2].scrollback);
        assert!(!r.panes[0].scrollback);
    }

    #[test]
    fn shell_detection() {
        let l = |argv: &[&str]| SavedLaunch {
            pane: PaneId(1),
            profile: None,
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            cwd: None,
            title: String::new(),
        };
        assert!(default_is_shell(&l(&[])));
        assert!(default_is_shell(&l(&["/usr/bin/fish"])));
        assert!(default_is_shell(&l(&["-bash"])));
        assert!(default_is_shell(&l(&["C:\\Windows\\System32\\cmd.exe"])));
        assert!(default_is_shell(&l(&["pwsh.exe", "-NoLogo"])));
        assert!(!default_is_shell(&l(&["htop"])));
        assert!(!default_is_shell(&l(&["/usr/bin/ssh", "host"])));
    }

    // ------------------------------------------------------------ debounce

    #[test]
    fn debouncer_writes_at_most_once_per_period() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut d = Debouncer::new(DEBOUNCE);
        d.note(1u64, ms(0));
        d.note(1, ms(300));
        d.note(2, ms(600));
        assert_eq!(d.next_due(), Some(ms(1000)));
        assert!(d.take_due(ms(999)).is_empty());
        assert_eq!(d.take_due(ms(1000)), vec![1]);
        assert_eq!(d.next_due(), Some(ms(1600)));
        d.note(1, ms(1100));
        assert_eq!(d.take_due(ms(1600)), vec![2]);
        assert_eq!(d.take_due(ms(2100)), vec![1]);
        d.note(3, ms(3000));
        d.cancel(3);
        assert_eq!(d.next_due(), None);
        d.note(4, ms(3000));
        assert_eq!(d.take_all(), vec![4]);
    }

    fn options(t: &TempState, scrollback: bool) -> PersistOptions {
        PersistOptions {
            state_dir: t.0.clone(),
            persist_scrollback: scrollback,
            resurrect: Resurrect::Shells,
            dormant_days: 7,
            key_store: Some(Arc::new(MemoryKeyStore::default())),
        }
    }

    #[test]
    fn file_persist_debounces_and_writes_the_latest_document() {
        let t = TempState::new();
        let (p, scan) = FilePersist::open(options(&t, false)).unwrap();
        assert!(scan.dormant.is_empty());
        let path = p.store().layout_path(SessionId(5));
        for rev in 1..=20 {
            p.layout_changed(SessionId(5), &doc(5, rev), &launches());
        }
        std::thread::sleep(Duration::from_millis(300));
        assert!(!path.exists(), "nothing written before the debounce period");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let s = p.store().load_layout(SessionId(5)).unwrap();
        assert_eq!(s.doc.rev, 20);
        assert_eq!(s.launch.len(), 4);
        assert_eq!(mode(&path), 0o600);
        assert!(p.take_errors().is_empty());
    }

    #[test]
    fn file_persist_flushes_on_shutdown_and_forgets_sessions() {
        let t = TempState::new();
        let (p, _) = FilePersist::open(options(&t, false)).unwrap();
        p.layout_changed(SessionId(5), &doc(5, 1), &launches());
        p.layout_changed(SessionId(6), &doc(6, 1), &launches());
        p.flush();
        assert!(p.store().layout_path(SessionId(6)).exists());
        p.forget(SessionId(6));
        p.layout_changed(SessionId(5), &doc(5, 2), &launches());
        drop(p);
        // A restart finds session 5, saved at shutdown, as dormant.
        let (p, scan) = FilePersist::open(options(&t, false)).unwrap();
        let ids: Vec<u64> = scan.dormant.iter().map(|d| d.id().0).collect();
        assert_eq!(ids, vec![5]);
        assert_eq!(scan.dormant[0].saved.doc.rev, 2);
        drop(p);
    }

    // ------------------------------------------------------------ scrollback

    fn terminal_state() -> (SavedState, EngineParams) {
        let mut t = Terminal::new(Config {
            size: Size::new(40, 5),
            ..Config::default()
        });
        for i in 0..50 {
            t.advance(format!("line {i}\r\n").as_bytes());
        }
        t.advance(b"\x1b[31mred\x1b[0m");
        (
            t.save_state(&SaveOptions { history_rows: None }),
            t.engine_params(),
        )
    }

    #[test]
    fn scrollback_round_trips() {
        let (state, params) = terminal_state();
        let b = encode_scrollback(SessionId(1), PaneId(2), 77, &state, &params).unwrap();
        let back = decode_scrollback(&b, Some((SessionId(1), PaneId(2)))).unwrap();
        assert_eq!(back.saved_ms, 77);
        let direct = snapshot::encode(
            &state,
            &params,
            &EncodeOptions {
                history_rows: None,
                inline_images: true,
                seq: 0,
                input_ack: 0,
            },
        )
        .unwrap();
        let expected = snapshot::decode(&direct.bytes, &Limits::default()).unwrap();
        assert_eq!(back.snapshot, expected);
        assert_eq!(
            back.snapshot.state.primary.history.len(),
            state.primary.history.len()
        );
        assert!(decode_scrollback(&b, Some((SessionId(1), PaneId(3)))).is_err());
        for n in [0, 10, HEADER_LEN, b.len() - 1] {
            assert!(decode_scrollback(&b[..n], None).is_err());
        }
    }

    /// Threat-model item 25: a scrollback file is read only when it is
    /// ours, private and a regular file: a planted symbolic link (even to
    /// a valid file), a file open to the group or others, a directory, a
    /// FIFO and a file over [`SNAP_FILE_MAX`] are refused, never parsed.
    /// Unix only, like `planted_files_are_refused`: it plants with Unix
    /// modes, a FIFO and a symbolic link (which Windows creates only with a
    /// privilege), and the mode and owner checks it proves are Unix ones.
    #[cfg(unix)]
    #[test]
    fn planted_linked_or_loose_scrollback_files_are_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let t = TempState::new();
        let store = Store::open(&t.0).unwrap();
        let (state, params) = terminal_state();
        // A valid file of pane (1, 1), the reference.
        store
            .write_scrollback(SessionId(1), PaneId(1), 5, &state, &params)
            .unwrap();
        assert!(
            store
                .load_scrollback(SessionId(1), PaneId(1))
                .unwrap()
                .is_some()
        );
        let good = std::fs::read(store.scrollback_path(SessionId(1), PaneId(1))).unwrap();

        // A symbolic link to a valid file (of the same pane) elsewhere.
        let outside = t.0.join("outside.snap");
        let linked = encode_scrollback(SessionId(1), PaneId(2), 5, &state, &params).unwrap();
        std::fs::write(&outside, &linked).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&outside, store.scrollback_path(SessionId(1), PaneId(2)))
            .unwrap();
        assert!(matches!(
            store.load_scrollback(SessionId(1), PaneId(2)),
            Err(PersistError::Unsafe {
                why: "a symbolic link",
                ..
            })
        ));

        // Readable or writable by the group or others.
        for (pane, mode) in [(3, 0o640), (4, 0o604), (5, 0o620), (6, 0o666)] {
            let path = store.scrollback_path(SessionId(1), PaneId(pane));
            let b = encode_scrollback(SessionId(1), PaneId(pane), 5, &state, &params).unwrap();
            std::fs::write(&path, &b).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(
                matches!(
                    store.load_scrollback(SessionId(1), PaneId(pane)),
                    Err(PersistError::Unsafe { .. })
                ),
                "mode {mode:o}"
            );
        }

        // A directory and a FIFO (opening it must not block).
        std::fs::create_dir(store.scrollback_path(SessionId(1), PaneId(7))).unwrap();
        assert!(store.load_scrollback(SessionId(1), PaneId(7)).is_err());
        // `mkfifo(1)`: rustix has `mknodat` on Linux only, and the test runs
        // on macOS too.
        assert!(
            std::process::Command::new("mkfifo")
                .args(["-m", "600"])
                .arg(store.scrollback_path(SessionId(1), PaneId(8)))
                .status()
                .unwrap()
                .success()
        );
        assert!(store.load_scrollback(SessionId(1), PaneId(8)).is_err());

        // Over the size cap on disk (sparse: no 32 MiB written).
        let big = store.scrollback_path(SessionId(1), PaneId(9));
        {
            let f = std::fs::File::create(&big).unwrap();
            f.set_permissions(std::fs::Permissions::from_mode(0o600))
                .unwrap();
            f.set_len(SNAP_FILE_MAX as u64 + 1).unwrap();
        }
        assert_eq!(
            store.load_scrollback(SessionId(1), PaneId(9)).err(),
            Some(PersistError::TooLarge)
        );

        // A valid file under another pane's name is refused by its header.
        std::fs::write(store.scrollback_path(SessionId(1), PaneId(10)), &good).unwrap();
        std::fs::set_permissions(
            store.scrollback_path(SessionId(1), PaneId(10)),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        assert!(store.load_scrollback(SessionId(1), PaneId(10)).is_err());
    }

    #[test]
    fn hostile_scrollback_is_refused() {
        // A well-framed body whose compressed part is not zstd.
        let mut body = vec![0u8; SNAP_META_LEN];
        body.extend_from_slice(b"not zstd at all");
        assert_eq!(
            decode_scrollback(&frame(SNAP_MAGIC, &body), None),
            Err(PersistError::Invalid("compression"))
        );
        // A zstd frame that decompresses past the snapshot cap.
        let mut body = vec![0u8; SNAP_META_LEN];
        body.extend_from_slice(&compress_body(&vec![0u8; (32 << 20) + 1]));
        assert_eq!(
            decode_scrollback(&frame(SNAP_MAGIC, &body), None),
            Err(PersistError::Invalid("compression"))
        );
        // Valid zstd of something that is not a snapshot container.
        let mut body = vec![0u8; SNAP_META_LEN];
        body.extend_from_slice(&compress_body(b"garbage"));
        assert_eq!(
            decode_scrollback(&frame(SNAP_MAGIC, &body), None),
            Err(PersistError::Invalid("snapshot"))
        );
    }

    #[test]
    fn scrollback_is_off_by_default_and_purged_when_turned_off() {
        let t = TempState::new();
        let (p, _) = FilePersist::open(options(&t, false)).unwrap();
        let (state, params) = terminal_state();
        p.save_scrollback(SessionId(1), PaneId(2), state.clone(), params.clone());
        p.flush();
        assert!(!p.store().scrollback_path(SessionId(1), PaneId(2)).exists());

        p.set_persist_scrollback(true);
        p.save_scrollback(SessionId(1), PaneId(2), state.clone(), params.clone());
        p.save_scrollback(SessionId(1), PaneId(3), state.clone(), params.clone());
        p.flush();
        let path = p.store().scrollback_path(SessionId(1), PaneId(2));
        assert!(path.exists());
        assert_eq!(mode(&path), 0o600);
        assert!(
            p.store()
                .load_scrollback(SessionId(1), PaneId(2))
                .unwrap()
                .is_some()
        );
        p.forget_pane(SessionId(1), PaneId(3));
        p.flush();
        assert!(!p.store().scrollback_path(SessionId(1), PaneId(3)).exists());

        p.set_persist_scrollback(false);
        p.flush();
        assert!(!path.exists());
        assert!(p.take_errors().is_empty());
    }

    #[test]
    fn scrollback_survives_a_restart_with_its_dormant_session_only() {
        let t = TempState::new();
        let (p, _) = FilePersist::open(options(&t, true)).unwrap();
        let (state, params) = terminal_state();
        p.layout_changed(SessionId(1), &doc(1, 1), &launches());
        p.save_scrollback(SessionId(1), PaneId(3), state.clone(), params.clone());
        // An orphan: no layout for session 9.
        p.save_scrollback(SessionId(9), PaneId(1), state, params);
        drop(p);
        let (p, scan) = FilePersist::open(options(&t, true)).unwrap();
        assert_eq!(scan.dormant.len(), 1);
        assert_eq!(scan.dormant[0].scrollback, vec![PaneId(3)]);
        assert!(!p.store().scrollback_path(SessionId(9), PaneId(1)).exists());
        let r = plan_resurrection(&scan.dormant[0], &default_is_shell).unwrap();
        assert!(
            r.panes
                .iter()
                .find(|x| x.pane == PaneId(3))
                .unwrap()
                .scrollback
        );
        let snap = p
            .store()
            .load_scrollback(SessionId(1), PaneId(3))
            .unwrap()
            .unwrap();
        assert_eq!(snap.pane, PaneId(3));
        // Killing the session removes its files.
        p.forget(SessionId(1));
        p.flush();
        assert!(!p.store().scrollback_path(SessionId(1), PaneId(3)).exists());
        assert!(!p.store().layout_path(SessionId(1)).exists());
        p.save_scrollback(
            SessionId(2),
            PaneId(1),
            terminal_state().0,
            terminal_state().1,
        );
        p.layout_changed(SessionId(2), &doc(2, 1), &launches());
        drop(p);
        // Persistence off at the next start: the files go, and the dormant
        // session lists none.
        let (p, scan) = FilePersist::open(options(&t, false)).unwrap();
        assert!(scan.dormant[0].scrollback.is_empty());
        assert!(!p.store().scrollback_path(SessionId(2), PaneId(1)).exists());
        drop(p);
    }

    #[test]
    fn access_records_reach_the_log() {
        use crate::msg::{AccessAction, AccessRecord};
        use crabitty_session_transport::PeerKind;
        let t = TempState::new();
        let (p, _) = FilePersist::open(options(&t, false)).unwrap();
        for i in 0..3 {
            p.access(AccessRecord {
                time_ms: 1_000 + i,
                action: AccessAction::Attach,
                session: Some(SessionId(1)),
                client_kind: None,
                role: None,
                transport: PeerKind::Local,
                pid: Some(42),
                uid: Some(1000),
                bridge_addr: None,
                detail: None,
                control: None,
            });
        }
        let dir = p.access_log_dir().to_owned();
        drop(p);
        let v = verify_log(&dir, None);
        assert!(v.ok, "{}", v.message);
        assert_eq!(v.records, 3);
    }
}
