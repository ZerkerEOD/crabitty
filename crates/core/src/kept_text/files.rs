//! The files of the kept text (Linux, macOS and Windows): the private folder, the names, the
//! atomic write, the checked read and the removals.
//!
//! The checks are the window registry's: the folder must be a real folder
//! of this user with no bit for anyone else; a file is opened without
//! following a link and without blocking, must be a regular file of this
//! user with no bit for anyone else, and is read up to a cap; a write goes
//! to a fresh temporary file (never through a link) that is renamed over
//! the name. No function here logs anything, and no error it returns holds
//! a byte of a file.
//!
//! On Windows the checks are the registry's Windows ones
//! (`window_registry::store`'s `sys_windows` says what they hold and what
//! not): neither the folder nor a file may be a reparse point, a file is
//! opened without following one, and the owner and the access list are
//! the profile's, not compared.

use std::collections::BTreeSet;
use std::fs;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::fs::File;
use std::io::{self, Read as _};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crabitty_vt_core::EngineParams;
use crabitty_vt_core::snapshot::SavedState;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rustix::fs::{Mode, OFlags};

use super::prefetch::{Fetched, Ident};
use super::{FOLDER, InstanceId, MAX_FILES, MAX_TOTAL_BYTES, YOUNG};
use crate::window_registry::{self, WindowKind};

/// The largest file read or written (the daemon's cap).
pub(super) const FILE_MAX: usize = 32 << 20;
/// Entries of the text folder one pass looks at.
pub(super) const SCAN_MAX: usize = 4096;
/// A temporary file older than this was left by a write that died.
const TMP_MAX_AGE: Duration = Duration::from_secs(60 * 60);
const EXT: &str = ".snap";

fn refused(why: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn own_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// The name of a pane's file.
pub(super) fn name(instance: InstanceId, pane: u64) -> String {
    format!("{}-{pane}{EXT}", instance.to_hex())
}

/// The process id and the pane of a name made by [`name`]; `None` for any
/// other name.
pub(super) fn parse_name(name: &str) -> Option<(InstanceId, u64)> {
    let stem = name.strip_suffix(EXT)?;
    let (hex, pane) = stem.split_once('-')?;
    let instance = InstanceId::from_hex(hex)?;
    let ok = !pane.is_empty()
        && pane.len() <= 20
        && pane.bytes().all(|b| b.is_ascii_digit())
        && (pane.len() == 1 || !pane.starts_with('0'));
    let pane = if ok { pane.parse().ok()? } else { return None };
    (self::name(instance, pane) == name).then_some((instance, pane))
}

fn is_temp(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

/// The session field of a file's body: the first eight bytes of the
/// process id.
#[cfg(any(feature = "kept-text", all(test, target_os = "linux")))]
pub(super) fn session_of(instance: InstanceId) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&instance.0[..8]);
    u64::from_le_bytes(b)
}

/// Checks the folder's own metadata.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn check_dir(dir: &Path, uid: u32) -> io::Result<()> {
    let m = fs::symlink_metadata(dir)?;
    if m.file_type().is_symlink() || !m.is_dir() {
        return Err(refused("the folder is not a folder"));
    }
    if m.uid() != uid {
        return Err(refused("the folder belongs to another user"));
    }
    if m.mode() & 0o077 != 0 {
        return Err(refused("the folder is open to other users"));
    }
    Ok(())
}

/// The text folder under `state_dir`, checked; made (mode 0700) when
/// `create`. `Ok(None)`: it does not exist and was not to be made.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn folder(state_dir: &Path, create: bool) -> io::Result<Option<PathBuf>> {
    let dir = state_dir.join(FOLDER);
    match fs::symlink_metadata(&dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        Err(e) => return Err(e),
    }
    check_dir(&dir, own_uid())?;
    Ok(Some(dir))
}

/// [`folder`] on Windows: made when `create` (it takes the profile's
/// access list); neither it nor the state folder may be a reparse point.
#[cfg(windows)]
pub(super) fn folder(state_dir: &Path, create: bool) -> io::Result<Option<PathBuf>> {
    use window_registry::store::is_reparse;
    let dir = state_dir.join(FOLDER);
    match fs::symlink_metadata(&dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            fs::create_dir_all(&dir)?;
        }
        Err(e) => return Err(e),
    }
    for d in [dir.as_path(), state_dir] {
        let m = fs::symlink_metadata(d)?;
        if is_reparse(&m) || !m.is_dir() {
            return Err(refused("the folder is not a folder"));
        }
    }
    Ok(Some(dir))
}

/// Opens `path` for reading without following a link and without
/// blocking, checks it and reads at most `cap` bytes.
pub(super) fn read_private(path: &Path, cap: usize) -> io::Result<Vec<u8>> {
    read_checked(path, cap).map(|(bytes, _)| bytes)
}

/// [`read_private`], with the metadata of the file that was opened.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_checked(path: &Path, cap: usize) -> io::Result<(Vec<u8>, fs::Metadata)> {
    let fd = match rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::LOOP) => return Err(refused("a link")),
        Err(e) => return Err(e.into()),
    };
    let file = File::from(fd);
    let m = file.metadata()?;
    if !m.is_file() {
        return Err(refused("not a regular file"));
    }
    if m.uid() != own_uid() {
        return Err(refused("another user's file"));
    }
    if m.mode() & 0o077 != 0 {
        return Err(refused("open to other users"));
    }
    if m.len() > cap as u64 {
        return Err(refused("too large"));
    }
    let mut out = Vec::new();
    file.take(cap as u64 + 1).read_to_end(&mut out)?;
    if out.len() > cap {
        return Err(refused("too large"));
    }
    Ok((out, m))
}

/// [`read_checked`] on Windows: never through a reparse point, a regular
/// file of at most `cap` bytes; the owner is not compared.
#[cfg(windows)]
fn read_checked(path: &Path, cap: usize) -> io::Result<(Vec<u8>, fs::Metadata)> {
    let (file, m) = window_registry::store::open_read(path)?;
    if m.len() > cap as u64 {
        return Err(refused("too large"));
    }
    let mut out = Vec::new();
    file.take(cap as u64 + 1).read_to_end(&mut out)?;
    if out.len() > cap {
        return Err(refused("too large"));
    }
    Ok((out, m))
}

/// The identity of a file from its metadata.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ident(m: &fs::Metadata) -> Ident {
    Ident {
        dev: m.dev(),
        ino: m.ino(),
        len: m.len(),
        mtime: m.mtime(),
        mtime_nsec: m.mtime_nsec(),
    }
}

/// The identity of a file from its metadata, on Windows: the standard
/// library gives no file index there, so its time of making, its length
/// and its time of the last write (both times in 100 ns steps) stand for
/// it. A file written again under the name was written later, so its time
/// of the last write differs, even where the file system gives it the old
/// file's time of making ("file system tunneling").
#[cfg(windows)]
fn ident(m: &fs::Metadata) -> Ident {
    use std::os::windows::fs::MetadataExt as _;
    Ident {
        dev: 0,
        ino: m.creation_time(),
        len: m.len(),
        mtime: i64::try_from(m.last_write_time()).unwrap_or(i64::MAX),
        mtime_nsec: 0,
    }
}

/// Writes `bytes` as `name` in `dir`: a fresh temporary file (mode 0600,
/// never through a link), synced, renamed over the name, the folder
/// synced. A rename replaces a link at the name, never its target.
fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let tmp = window_registry::store::write_tmp(dir, name, bytes)?;
    let done =
        fs::rename(&tmp, dir.join(name)).and_then(|()| window_registry::store::sync_dir(dir));
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The folder's entries (at most [`SCAN_MAX`]), with their metadata (a
/// link's own). `complete`: the folder held no more.
fn entries(dir: &Path) -> io::Result<(Vec<(String, fs::Metadata)>, bool)> {
    let mut out = Vec::new();
    for (n, e) in fs::read_dir(dir)?.enumerate() {
        if n == SCAN_MAX {
            return Ok((out, false));
        }
        let Ok(e) = e else { continue };
        let Ok(name) = e.file_name().into_string() else {
            continue;
        };
        let Ok(m) = fs::symlink_metadata(e.path()) else {
            continue;
        };
        out.push((name, m));
    }
    Ok((out, true))
}

// ------------------------------------------------------------- the codec

#[cfg(any(feature = "kept-text", all(test, target_os = "linux")))]
fn encode(
    instance: InstanceId,
    pane: u64,
    saved_ms: u64,
    state: &SavedState,
    params: &EngineParams,
) -> Option<Vec<u8>> {
    use crabitty_session_proto::ids::{PaneId, SessionId};
    crabitty_session_proto::scrollback_file::encode_scrollback(
        SessionId(session_of(instance)),
        PaneId(pane),
        saved_ms,
        state,
        params,
    )
    .ok()
}

#[cfg(not(any(feature = "kept-text", all(test, target_os = "linux"))))]
fn encode(_: InstanceId, _: u64, _: u64, _: &SavedState, _: &EngineParams) -> Option<Vec<u8>> {
    None
}

/// The state and the save time of a file's bytes, after every check of
/// the format (frame, check sum, ids equal to the name's, bounded
/// decompression, the snapshot decoder's validation, no blob).
#[cfg(any(feature = "kept-text", all(test, target_os = "linux")))]
pub(super) fn decode(bytes: &[u8], instance: InstanceId, pane: u64) -> Option<(SavedState, u64)> {
    use crabitty_session_proto::ids::{PaneId, SessionId};
    let saved = crabitty_session_proto::scrollback_file::decode_scrollback(
        bytes,
        Some((SessionId(session_of(instance)), PaneId(pane))),
    )
    .ok()?;
    Some((saved.snapshot.state, saved.saved_ms))
}

#[cfg(not(any(feature = "kept-text", all(test, target_os = "linux"))))]
pub(super) fn decode(_: &[u8], _: InstanceId, _: u64) -> Option<(SavedState, u64)> {
    None
}

// ----------------------------------------------------------- operations

/// Saves one pane's state as its file, then keeps the folder within its
/// bounds (the new file is never the one removed).
pub(super) fn save(
    state_dir: &Path,
    instance: InstanceId,
    pane: u64,
    saved_ms: u64,
    state: &SavedState,
    params: &EngineParams,
) -> io::Result<()> {
    let bytes =
        encode(instance, pane, saved_ms, state, params).ok_or_else(|| refused("not encodable"))?;
    if bytes.len() > FILE_MAX {
        return Err(refused("too large"));
    }
    let Some(dir) = folder(state_dir, true)? else {
        return Err(refused("the folder"));
    };
    let name = name(instance, pane);
    write_atomic(&dir, &name, &bytes)?;
    bound(&dir, &name)
}

/// Removes the oldest files (by modification time) until the folder holds
/// at most [`MAX_TOTAL_BYTES`] and [`MAX_FILES`]; `keep` is never removed.
pub(super) fn bound(dir: &Path, keep: &str) -> io::Result<()> {
    let (list, _) = entries(dir)?;
    let mut files: Vec<(SystemTime, u64, String)> = list
        .into_iter()
        .filter(|(n, m)| m.is_file() && parse_name(n).is_some())
        .map(|(n, m)| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len(), n))
        .collect();
    files.sort();
    let mut total: u64 = files.iter().map(|(_, len, _)| *len).sum();
    let mut count = files.len();
    for (_, len, n) in files {
        if total <= MAX_TOTAL_BYTES && count <= MAX_FILES {
            break;
        }
        if n == keep {
            continue;
        }
        remove_if_present(&dir.join(&n))?;
        total = total.saturating_sub(len);
        count -= 1;
    }
    Ok(())
}

/// Reads, decodes and removes one pane's file; the output above the new
/// prompt, or nothing.
pub(super) fn take(state_dir: &Path, instance: InstanceId, pane: u64, now_ms: u64) -> Vec<u8> {
    let Ok(Some(dir)) = folder(state_dir, false) else {
        return Vec::new();
    };
    let path = dir.join(name(instance, pane));
    if fs::symlink_metadata(&path).is_err() {
        return Vec::new();
    }
    let out = read_private(&path, FILE_MAX)
        .ok()
        .map(|b| rows(&b, instance, pane, now_ms))
        .unwrap_or_default();
    let _ = remove_if_present(&path);
    out
}

/// The rows a file's bytes show above the new prompt: nothing when they
/// do not decode.
fn rows(bytes: &[u8], instance: InstanceId, pane: u64, now_ms: u64) -> Vec<u8> {
    decode(bytes, instance, pane)
        .map(|(state, saved_ms)| {
            crate::restore::restored_prefix(Some((&state, saved_ms)), None, now_ms)
        })
        .unwrap_or_default()
}

/// Whether one pane's file is there (its name, without following a link).
pub(super) fn exists(state_dir: &Path, instance: InstanceId, pane: u64) -> bool {
    fs::symlink_metadata(state_dir.join(FOLDER).join(name(instance, pane))).is_ok()
}

/// The read, the decode and the rows of [`take`], without removing the
/// file: the work of a read-ahead's worker.
pub(super) fn fetch(state_dir: &Path, instance: InstanceId, pane: u64, now_ms: u64) -> Fetched {
    let Ok(Some(dir)) = folder(state_dir, false) else {
        return Fetched::Nothing;
    };
    match read_checked(&dir.join(name(instance, pane)), FILE_MAX) {
        Ok((bytes, m)) => Fetched::Read {
            ident: ident(&m),
            text: rows(&bytes, instance, pane, now_ms),
        },
        Err(_) => Fetched::Nothing,
    }
}

/// [`take`] for a pane a worker read: its rows while the same file is at
/// the name (the file is removed), nothing when no file is there any
/// more, and the file at the name read here when it is another one. A
/// worker that found nothing gives nothing, and the file goes if it is
/// there.
pub(super) fn take_fetched(
    state_dir: &Path,
    instance: InstanceId,
    pane: u64,
    now_ms: u64,
    fetched: Fetched,
) -> Vec<u8> {
    let Ok(Some(dir)) = folder(state_dir, false) else {
        return Vec::new();
    };
    let path = dir.join(name(instance, pane));
    match fetched {
        Fetched::Nothing => {
            let _ = remove_if_present(&path);
            Vec::new()
        }
        Fetched::Read { ident: read, text } => match fs::symlink_metadata(&path) {
            // A job removed it after the worker read it.
            Err(_) => Vec::new(),
            Ok(m) if ident(&m) == read => {
                let _ = remove_if_present(&path);
                text
            }
            Ok(_) => take(state_dir, instance, pane, now_ms),
        },
    }
}

/// Removes one pane's file.
pub(super) fn remove_one(state_dir: &Path, instance: InstanceId, pane: u64) -> io::Result<()> {
    match folder(state_dir, false)? {
        Some(dir) => remove_if_present(&dir.join(name(instance, pane))),
        None => Ok(()),
    }
}

/// Removes every file of the folder this store could have made (and
/// temporary files).
pub(super) fn remove_all(state_dir: &Path) -> io::Result<()> {
    remove_where(state_dir, |n| parse_name(n).is_some() || is_temp(n))
}

/// Removes every file of one process id.
pub(super) fn remove_instance(state_dir: &Path, instance: InstanceId) -> io::Result<()> {
    remove_where(state_dir, |n| {
        parse_name(n).is_some_and(|(i, _)| i == instance)
    })
}

fn remove_where(state_dir: &Path, which: impl Fn(&str) -> bool) -> io::Result<()> {
    let Some(dir) = folder(state_dir, false)? else {
        return Ok(());
    };
    // The names first: removing changes the folder.
    let (list, _) = entries(&dir)?;
    for (n, _) in list {
        if which(&n) {
            remove_if_present(&dir.join(&n))?;
        }
    }
    Ok(())
}

/// Removes every file no record names (section 22.6 of the spec): a file
/// stays when its process id is `mine`, when the record of its process id
/// names its pane in a plain window, or when that record exists and the
/// file is younger than [`YOUNG`]. Temporary files older than an hour go.
/// When the registry's folder holds more entries than one look reads,
/// nothing is removed.
pub(super) fn sweep(state_dir: &Path, mine: Option<InstanceId>) -> io::Result<()> {
    let Some(dir) = folder(state_dir, false)? else {
        return Ok(());
    };
    let Some((present, named)) = records(state_dir) else {
        return Ok(());
    };
    let now = SystemTime::now();
    let age = |m: &fs::Metadata| {
        m.modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .unwrap_or(Duration::ZERO)
    };
    let (list, _) = entries(&dir)?;
    for (n, m) in list {
        if is_temp(&n) {
            if m.is_file() && age(&m) > TMP_MAX_AGE {
                remove_if_present(&dir.join(&n))?;
            }
            continue;
        }
        let Some((instance, pane)) = parse_name(&n) else {
            continue;
        };
        let keep = Some(instance) == mine
            || named.contains(&(instance, pane))
            || (present.contains(&instance) && age(&m) < YOUNG);
        if !keep {
            remove_if_present(&dir.join(&n))?;
        }
    }
    Ok(())
}

/// The ids whose record file exists, and the panes of plain windows the
/// records that read and decode name. `None` when the registry's folder
/// has more entries than one look reads.
type Named = (BTreeSet<InstanceId>, BTreeSet<(InstanceId, u64)>);

fn records(state_dir: &Path) -> Option<Named> {
    use window_registry::store::{FOLDER as REGISTRY, SCAN_MAX as REGISTRY_MAX};
    let reg_dir = state_dir.join(REGISTRY);
    let mut present = BTreeSet::new();
    let mut named = BTreeSet::new();
    let Ok(read) = fs::read_dir(&reg_dir) else {
        // No registry folder: no record names anything.
        return Some((present, named));
    };
    for (n, e) in read.enumerate() {
        if n == REGISTRY_MAX {
            return None;
        }
        let Ok(e) = e else { continue };
        let Ok(file) = e.file_name().into_string() else {
            continue;
        };
        let Some(id) = file.strip_suffix(".reg").and_then(InstanceId::from_hex) else {
            continue;
        };
        present.insert(id);
        let Ok(bytes) = read_private(&e.path(), window_registry::MAX_FILE_BYTES) else {
            continue;
        };
        let Ok(doc) = window_registry::decode(&bytes) else {
            continue;
        };
        if doc.instance != id {
            continue;
        }
        for w in &doc.windows {
            if let WindowKind::Plain { panes, .. } | WindowKind::DefaultSession { panes, .. } =
                &w.kind
            {
                named.extend(panes.iter().map(|p| (id, p.pane)));
            }
        }
    }
    Some((present, named))
}
