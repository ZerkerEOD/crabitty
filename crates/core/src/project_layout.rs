//! A project's own layout file, offered when a window opens inside the
//! project or a shell in a window changes into it: where it is looked for,
//! the list of files the user said not to offer, what "Open" reads, and
//! every sentence the offer shows.
//!
//! The file is `<project>/.<DIR_NAME>/layout.toml`. A project folder is
//! someone else's input (a cloned repository), so looking has no effect:
//! [`find`] calls `lstat` on two names per folder and opens nothing, no
//! program runs, nothing is created in the project and nothing of the
//! file is read before the user chose to open it. Only the user's own
//! files below the home folder are offered, and never through a link.
//!
//! "Open" then reads the file once ([`prepare`]): the bytes that are
//! hashed are the bytes that are parsed and summarised, and the apply
//! path of the shell reads the file again and refuses other bytes.
//!
//! Nothing here opens a window or logs anything. The shell runs [`look`]
//! and [`prepare`] on threads of their own, bounded by [`LOOK_LIMIT`] and
//! [`OPEN_LIMIT`].
//!
//! On Windows the same rules hold with what Windows has, and the paths are
//! compared by Windows' rules (drive letters, either slash, no regard to
//! case; the module `paths`). A link is any reparse point (a symbolic
//! link, a junction): the `.<DIR_NAME>` folder and its file are never
//! offered through one, and the list of files not to offer is never read
//! through one. **What is not checked there:** the owner of the folder and
//! of the file, which this crate cannot read without `unsafe`. A project
//! that another account could write into (a folder below the home folder
//! that was shared with write access) may have its file offered; opening
//! it still asks first, with every program it would start, unless this
//! path with these bytes was trusted before.

use std::fs;
use std::io::{self, Read as _};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crabitty_config::layout::{self, LayoutKind, LayoutSource};
use crabitty_config::layout_trust::{self, TrustKey, TrustStore};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rustix::fs::{Mode, OFlags};

use crate::instance::layouts::{Folders, own_layout};

#[cfg_attr(not(windows), allow(dead_code))]
mod paths;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
#[cfg(all(test, windows))]
mod windows_tests;

/// The file's name inside the project's `.<DIR_NAME>` folder.
pub const FILE_NAME: &str = "layout.toml";
/// Folders one look searches, the start folder included.
pub const MAX_LEVELS: usize = 32;
/// A look that has not answered after this gives no offer.
pub const LOOK_LIMIT: Duration = Duration::from_secs(2);
/// "Open" gives up reading the file after this.
pub const OPEN_LIMIT: Duration = Duration::from_secs(10);
/// The list of files not to offer, in the state folder.
pub const DECLINED_FILE: &str = "project-layouts-declined";
/// Files the list holds; the oldest go first.
pub const MAX_DECLINED: usize = 256;
/// The largest list that is read.
const MAX_DECLINED_BYTES: u64 = 32 * 1024;
/// Characters of the file's path in the bar.
pub const MAX_SHOWN_CHARS: usize = 80;

// ------------------------------------------------------------------ texts

/// The bar's first button.
pub const OFFER_OPEN: &str = "Open";
/// The bar's second button: the bar goes, the next start may offer again.
pub const OFFER_LATER: &str = "Not now";
/// The bar's third button: the file is not offered again.
pub const OFFER_NEVER: &str = "Don't offer here";
/// The bar's second line.
pub const OFFER_BODY: &str = "It can open windows and start programs. Nothing from it has run, \
                              and a file you have not trusted shows every program first.";
/// The title and heading of the dialog before an untrusted file opens.
pub const TRUST_TITLE: &str = "Trust this layout file?";
/// The dialog's sentence above what the file would do.
pub const TRUST_BODY: &str = "Read what it will do. Trust it only if you know these programs.";
/// The dialog's button that trusts the file and opens it.
pub const TRUST_OPEN: &str = "Trust and Open";
/// The dialog's button that does nothing; it is the default.
pub const TRUST_CANCEL: &str = "Cancel";

/// The bar's first line, with the file's path as [`shown`] gives it.
#[must_use]
pub fn offer_title(shown: &str) -> String {
    format!("Open the layout file {shown}?")
}

/// The banner for a file that cannot be read or has an error.
#[must_use]
pub fn fault_text(path: &Path) -> String {
    let path = file_text(path);
    format!(
        "The layout file {path} has a fault, so nothing was opened. To see it, run: {} layout \
         apply --check {path}",
        crabitty_brand::BINARY_NAME
    )
}

/// The banner for a file that was not read within [`OPEN_LIMIT`].
#[must_use]
pub fn late_text(path: &Path) -> String {
    format!(
        "The layout file {} could not be read in time, so nothing was opened.",
        file_text(path)
    )
}

/// A file's path in a sentence, quoted when it is not plain text. On
/// Windows without the long-form prefix of a canonical path (`\\?\`), and
/// with its backslashes as they are ([`paths::windows_sentence`]).
fn file_text(path: &Path) -> String {
    #[cfg(windows)]
    {
        paths::windows_sentence(&paths::plain(&path.to_string_lossy(), true))
    }
    #[cfg(not(windows))]
    {
        layout::shown_path(path)
    }
}

/// The banner for a list of trusted files that cannot be used.
#[must_use]
pub fn trust_list_text(reason: &str) -> String {
    format!(
        "The list of trusted layout files could not be read, so nothing was opened: {}.",
        clean_line(reason)
    )
}

/// The banner for a trust that could not be recorded.
#[must_use]
pub fn not_trusted_text(reason: &str) -> String {
    format!(
        "The layout file could not be trusted, so nothing was opened: {}.",
        clean_line(reason)
    )
}

/// `text` without any control, format or direction character.
fn clean_line(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !layout::is_never_raw(*c))
        .collect()
}

/// The project folder's name for the file: `.` and the product's folder
/// name.
fn dot_folder() -> String {
    format!(".{}", crabitty_brand::DIR_NAME)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn own_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

// --------------------------------------------------------------- the look

/// A file that may be offered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// Its canonical path.
    pub path: PathBuf,
    /// Its path for the bar ([`shown`]).
    pub shown: String,
}

/// `path` for the bar: relative to `home` as `~/…` when inside it, with
/// every control, format and direction character removed, and at most
/// [`MAX_SHOWN_CHARS`] characters (the start cut, with `…`).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[must_use]
pub fn shown(path: &Path, home: &Path) -> String {
    let text = match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.to_string_lossy()),
        Err(_) => path.to_string_lossy().into_owned(),
    };
    fitted(&text)
}

/// `path` for the bar, on Windows: relative to `home` as `~\…` when
/// inside it (names compared without regard to case), else the path
/// without the long-form prefix of a canonical path (`\\?\`); cleaned and
/// shortened as on the other systems.
#[cfg(windows)]
#[must_use]
pub fn shown(path: &Path, home: &Path) -> String {
    fitted(&paths::shown(
        &path.to_string_lossy(),
        &home.to_string_lossy(),
        true,
    ))
}

/// `text` with every control, format and direction character removed,
/// at most [`MAX_SHOWN_CHARS`] characters (the start cut, with `…`).
fn fitted(text: &str) -> String {
    let clean = clean_line(text);
    let count = clean.chars().count();
    if count <= MAX_SHOWN_CHARS {
        return clean;
    }
    let skip = count - (MAX_SHOWN_CHARS - 1);
    format!("…{}", clean.chars().skip(skip).collect::<String>())
}

/// The nearest project layout file for a window whose first pane runs in
/// `start`: searched from `start` up, one folder at a time, while the
/// folder is inside `home` (never `home` itself, never above it), at most
/// [`MAX_LEVELS`] folders. `None` when there is none, when `start` is not
/// inside `home`, and when the nearest `.<DIR_NAME>` or its file is a
/// link, not a folder or a regular file, or of another account.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[must_use]
pub fn find(start: &Path, home: &Path) -> Option<PathBuf> {
    find_as(start, home, own_uid())
}

/// [`find`] on Windows: the same search with Windows' rules for paths
/// (`paths::inside`). `None` also when the nearest `.<DIR_NAME>` or its
/// file is a reparse point; the owner is not compared (see the module's
/// text).
#[cfg(windows)]
#[must_use]
pub fn find(start: &Path, home: &Path) -> Option<PathBuf> {
    use crate::window_registry::store::is_reparse;
    let home = fs::canonicalize(home).ok()?;
    let home_text = home.to_str()?;
    // A home folder that is a drive's root would make every folder a
    // project.
    if paths::split(home_text, true)?.is_root() {
        return None;
    }
    let start = fs::canonicalize(start).ok()?;
    let dot = dot_folder();
    let mut dir = start.as_path();
    for _ in 0..MAX_LEVELS {
        if !paths::inside(dir.to_str()?, home_text, true) {
            return None;
        }
        let folder = dir.join(&dot);
        match fs::symlink_metadata(&folder) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
            Ok(meta) => {
                if !meta.is_dir() || is_reparse(&meta) {
                    return None;
                }
                let file = folder.join(FILE_NAME);
                match fs::symlink_metadata(&file) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                    Ok(meta) => {
                        return (meta.is_file() && !is_reparse(&meta)).then_some(file);
                    }
                }
            }
        }
        dir = dir.parent()?;
    }
    None
}

/// [`find`] for the files of the account `uid` (a test passes another).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn find_as(start: &Path, home: &Path, uid: u32) -> Option<PathBuf> {
    let home = fs::canonicalize(home).ok()?;
    // A home folder that is the root would make every folder a project.
    home.parent()?;
    let start = fs::canonicalize(start).ok()?;
    if start == home || !start.starts_with(&home) {
        return None;
    }
    let dot = dot_folder();
    let mut dir = start.as_path();
    for _ in 0..MAX_LEVELS {
        if dir == home || !dir.starts_with(&home) {
            return None;
        }
        let folder = dir.join(&dot);
        match fs::symlink_metadata(&folder) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
            Ok(meta) => {
                if !meta.file_type().is_dir() || meta.uid() != uid {
                    return None;
                }
                let file = folder.join(FILE_NAME);
                match fs::symlink_metadata(&file) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                    Ok(meta) => {
                        return (meta.file_type().is_file() && meta.uid() == uid).then_some(file);
                    }
                }
            }
        }
        dir = dir.parent()?;
    }
    None
}

/// The look of one window: [`find`], unless the file is on the list of
/// files not to offer in `state`.
#[must_use]
pub fn look(start: &Path, home: &Path, state: &Path) -> Option<Found> {
    let path = find(start, home)?;
    if Declined::new(state).contains(&path) {
        return None;
    }
    let home = fs::canonicalize(home).ok()?;
    Some(Found {
        shown: shown(&path, &home),
        path,
    })
}

// --------------------------------------------------- the "don't offer" list

/// The files the user said not to offer, by the SHA-256 of their
/// canonical path: one line of 64 hexadecimal digits each, oldest first.
#[derive(Clone, Debug)]
pub struct Declined {
    path: PathBuf,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    uid: u32,
}

impl Declined {
    /// The list in the state folder `state`. Nothing is read or made yet.
    #[must_use]
    pub fn new(state: &Path) -> Self {
        Self {
            path: state.join(DECLINED_FILE),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            uid: own_uid(),
        }
    }

    /// The list's file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the file at `canonical` is on the list.
    #[must_use]
    pub fn contains(&self, canonical: &Path) -> bool {
        let key = path_key(canonical);
        self.read().contains(&key)
    }

    /// Puts the file at `canonical` on the list, as its newest entry.
    ///
    /// # Errors
    ///
    /// When the state folder or the list cannot be written.
    pub fn remember(&self, canonical: &Path) -> io::Result<()> {
        let key = path_key(canonical);
        let mut keys = self.read();
        keys.retain(|k| *k != key);
        keys.push(key);
        let extra = keys.len().saturating_sub(MAX_DECLINED);
        keys.drain(..extra);
        let mut text = String::with_capacity(keys.len() * 65);
        for k in &keys {
            text.push_str(&layout_trust::hex(k));
            text.push('\n');
        }
        let dir = self.path.parent().unwrap_or(Path::new("."));
        if fs::symlink_metadata(dir).is_err() {
            make_state_folder(dir)?;
        }
        let tmp = crate::window_registry::store::write_tmp(dir, DECLINED_FILE, text.as_bytes())?;
        let done = fs::rename(&tmp, &self.path)
            .and_then(|()| crate::window_registry::store::sync_dir(dir));
        if done.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        done
    }

    /// Every entry, oldest first. A list that is missing, is not a
    /// private regular file of this account, is too large or holds
    /// anything but its lines reads as empty.
    fn read(&self) -> Vec<[u8; 32]> {
        self.read_checked().unwrap_or_default()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn read_checked(&self) -> Option<Vec<[u8; 32]>> {
        let fd = rustix::fs::open(
            &self.path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        let file = fs::File::from(fd);
        let meta = file.metadata().ok()?;
        if !meta.is_file()
            || meta.uid() != self.uid
            || meta.mode() & 0o077 != 0
            || meta.len() > MAX_DECLINED_BYTES
        {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_DECLINED_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        decode_declined(&bytes)
    }

    /// [`read_checked`](Self::read_checked) on Windows: never through a
    /// reparse point, a regular file within the bound; the owner is not
    /// compared (see the module's text).
    #[cfg(windows)]
    fn read_checked(&self) -> Option<Vec<[u8; 32]>> {
        let (file, meta) = crate::window_registry::store::open_read(&self.path).ok()?;
        if meta.len() > MAX_DECLINED_BYTES {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_DECLINED_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        decode_declined(&bytes)
    }
}

/// Makes the state folder `dir` for the list (mode 0700).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn make_state_folder(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Makes the state folder `dir` for the list, under the profile, whose
/// access list it takes.
#[cfg(windows)]
fn make_state_folder(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

/// The lines of a list, or `None` when any line is not 64 hexadecimal
/// digits or there are too many.
fn decode_declined(bytes: &[u8]) -> Option<Vec<[u8; 32]>> {
    if u64::try_from(bytes.len()).ok()? > MAX_DECLINED_BYTES {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let body = text.strip_suffix('\n').unwrap_or(text);
    if body.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for line in body.split('\n') {
        if out.len() >= MAX_DECLINED || line.len() != 64 {
            return None;
        }
        let mut key = [0u8; 32];
        for (i, pair) in line.as_bytes().chunks(2).enumerate() {
            let digit = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                _ => None,
            };
            key[i] = (digit(pair[0])? << 4) | digit(pair[1])?;
        }
        out.push(key);
    }
    Some(out)
}

fn path_key(canonical: &Path) -> [u8; 32] {
    layout_trust::sha256(canonical.as_os_str().as_encoded_bytes())
}

// ------------------------------------------------------------- "Open"

/// What "Open" found when it read the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Prepared {
    /// The file cannot be read, or it has an error: nothing is opened.
    Fault {
        /// The file.
        path: PathBuf,
    },
    /// The file is trusted with these bytes at this path (or is one of
    /// the user's own layouts): it opens without a question.
    Trusted {
        /// Its canonical path.
        path: PathBuf,
        /// SHA-256 of the bytes that were read.
        hash: [u8; 32],
    },
    /// The file is not trusted with these bytes: the dialog asks first.
    Ask {
        /// Its canonical path.
        path: PathBuf,
        /// What trust is recorded for: the bytes that were read.
        key: TrustKey,
        /// What the file would do, as the command line's trust question
        /// shows it, with no control character but its line breaks.
        summary: String,
    },
    /// The list of trusted files cannot be used.
    TrustList {
        /// Why, for the banner.
        reason: String,
    },
}

/// Reads the file at `path` once for "Open": its canonical path, its bytes
/// (the layout reader's bounds), their hash, the same bytes parsed as a
/// project file, and whether this path with these bytes is trusted.
/// `find_on_path` looks up a program name for the summary.
#[must_use]
pub fn prepare(
    path: &Path,
    folders: &Folders,
    find_on_path: &dyn Fn(&str) -> Option<PathBuf>,
) -> Prepared {
    let fault = || Prepared::Fault {
        path: path.to_path_buf(),
    };
    let Ok(canonical) = fs::canonicalize(path) else {
        return fault();
    };
    let Ok(bytes) = layout::read_layout_file(&canonical) else {
        return fault();
    };
    let hash = layout_trust::sha256(&bytes);
    let own = own_layout(path, &canonical, &folders.config).is_some();
    let (kind, folder) = if own {
        (LayoutKind::User, layout::user_layouts_dir(&folders.config))
    } else {
        // As `admit` and the command line read a project file: a relative
        // folder is the file's own folder's.
        let folder = canonical
            .parent()
            .map_or_else(|| canonical.clone(), Path::to_path_buf);
        (LayoutKind::Project, folder)
    };
    let source = LayoutSource {
        kind,
        file: &canonical,
        folder: &folder,
        home: &folders.home,
    };
    let Ok(parsed) = layout::parse_layout(&bytes, &source) else {
        return fault();
    };
    if own {
        return Prepared::Trusted {
            path: canonical,
            hash,
        };
    }
    let key = TrustKey::new(&canonical, &bytes);
    match TrustStore::new(&folders.state).is_trusted(&key) {
        Ok(true) => Prepared::Trusted {
            path: canonical,
            hash,
        },
        Ok(false) => {
            let summary = layout::trust_summary(&canonical, &hash, &parsed.layout, find_on_path);
            Prepared::Ask {
                path: canonical,
                key,
                summary: summary_text(&summary),
            }
        }
        Err(e) => Prepared::TrustList {
            reason: e.to_string(),
        },
    }
}

/// The summary for the dialog: the config crate escapes every character
/// that is never shown raw; any control character that is still there
/// (none is expected) is taken out, except the line breaks.
fn summary_text(summary: &str) -> String {
    summary
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

/// Records trust for `key` in the state folder `state`, at the time now.
///
/// # Errors
///
/// The trust store's sentence.
pub fn trust(state: &Path, key: &TrustKey) -> Result<(), String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    TrustStore::new(state)
        .trust(key, now)
        .map_err(|e| e.to_string())
}

/// Where the program `name` is on `PATH`, for the summary: as the command
/// line looks it up (absolute folders of `PATH` only, a regular file with
/// an execute bit).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[must_use]
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    /// Folders of `PATH` looked at, as the command line's.
    const MAX_SEARCH_DIRS: usize = 256;
    if name.is_empty() || name.contains('\0') || name.contains('/') {
        return None;
    }
    let search = std::env::var_os("PATH")?;
    std::env::split_paths(&search)
        .take(MAX_SEARCH_DIRS)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|found| {
            fs::metadata(found)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

/// [`find_on_path`] on Windows, as the command line looks a program up
/// there: absolute folders of `PATH` only, a regular file of the name or of
/// the name with `.exe`.
#[cfg(windows)]
#[must_use]
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    /// Folders of `PATH` looked at, as the command line's.
    const MAX_SEARCH_DIRS: usize = 256;
    if !paths::program_name_ok(name, true) {
        return None;
    }
    let search = std::env::var_os("PATH")?;
    std::env::split_paths(&search)
        .take(MAX_SEARCH_DIRS)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| {
            [dir.join(name), dir.join(format!("{name}.exe"))]
                .into_iter()
                .find(|found| fs::metadata(found).is_ok_and(|meta| meta.is_file()))
        })
}
