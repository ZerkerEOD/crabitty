//! The synced file set (supporter-services spec 11.5, corrected at J2):
//! the user config file's synced form (`config`), the files of the user's
//! themes directory (`theme:<file>`), and the files plugins declare
//! (`plugin:<id>/<path>`, built but with no bundled user and no source of
//! the declared lists wired in yet).
//!
//! - Reading: a file that is not a regular file (a symbolic link, a
//!   directory, a FIFO) is never read or written, as the lossless config
//!   editor refuses one (`hermitty_config::edit`); a file over its kind's
//!   cap (`Logical::max_bytes`) is skipped and reported.
//! - The config's synced form is `try_strip_excluded(file)`: host-only
//!   tables and the per-host session keys never leave the device. Applying
//!   merges the remote form with the local host-only lines
//!   (`try_merge_excluded`) and checks the result with the real loader
//!   before it replaces the file, so a remote file that this build cannot
//!   load is refused, never written.
//! - Writing is atomic in the target's directory (a new file, synced,
//!   renamed over the target) and keeps an existing file's permissions;
//!   a conflict copy `<name>.conflict-<UTC time>` is written beside it
//!   first, so the local version is never lost (11.5).
//! - Theme files are `<name>.toml` with a name `Logical::theme` accepts,
//!   at most 64 (`MAX_THEME_FILES`); a conflict copy (`….conflict-…`) is
//!   never one of them.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use hermitty_config::Sources;
use hermitty_sync::{
    Applied, FileSet, Logical, MAX_THEME_FILES, SyncedFile, conflict_copy_name, try_merge_excluded,
    try_strip_excluded,
};

/// The files one plugin declares for sync (its manifest's `sync` list,
/// spec 11.5): paths inside its data directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSync {
    /// The plugin id.
    pub id: String,
    /// Its data directory on this device.
    pub data_dir: PathBuf,
    /// The declared relative paths (`manifest::sync_path`).
    pub paths: Vec<String>,
}

/// The file set of a desktop's user configuration.
#[derive(Clone, Debug, Default)]
pub struct ConfigFiles {
    user: Option<PathBuf>,
    themes: Option<PathBuf>,
    plugins: Vec<PluginSync>,
}

/// Most theme directory entries looked at.
const MAX_DIR_ENTRIES: usize = 1024;

impl ConfigFiles {
    /// The user file and theme directory of `sources`.
    #[must_use]
    pub fn new(sources: &Sources) -> Self {
        Self {
            user: sources.user.clone(),
            themes: sources.theme_dir(),
            plugins: Vec::new(),
        }
    }

    /// The same set with these plugin files.
    #[must_use]
    pub fn with_plugins(mut self, plugins: Vec<PluginSync>) -> Self {
        self.plugins = plugins;
        self
    }

    /// Where a logical name lives on this device (`None`: not here, such
    /// as a plugin that is not installed).
    #[must_use]
    pub fn path_for(&self, l: &Logical) -> Option<PathBuf> {
        match l {
            Logical::Config => self.user.clone(),
            Logical::Theme(name) => self.themes.as_ref().map(|d| d.join(name)),
            Logical::Plugin { id, path } => self
                .plugins
                .iter()
                .find(|p| &p.id == id && p.paths.iter().any(|q| q == path))
                .map(|p| p.data_dir.join(path)),
        }
    }

    /// The synced form of a file's bytes: the config without its
    /// host-only lines, anything else as it is.
    pub fn synced_form(l: &Logical, bytes: &[u8]) -> Result<Vec<u8>, String> {
        match l {
            Logical::Config => {
                let text = std::str::from_utf8(bytes)
                    .map_err(|_| "the config file is not UTF-8 text".to_owned())?;
                try_strip_excluded(text)
                    .map(String::into_bytes)
                    .map_err(|e| format!("the config file cannot be synced: {e}"))
            }
            _ => Ok(bytes.to_vec()),
        }
    }

    /// The synced form of the local file of `l`; `None` when it does not
    /// exist.
    pub fn read_synced(&self, l: &Logical) -> Result<Option<Vec<u8>>, String> {
        let Some(path) = self.path_for(l) else {
            return Ok(None);
        };
        match read_regular(&path, l.max_bytes())? {
            None => Ok(None),
            Some(b) => Self::synced_form(l, &b).map(Some),
        }
    }

    /// Writes the remote synced form `synced` of `l`; with
    /// `keep_local_copy`, the local file is first saved beside it as a
    /// conflict copy (11.5). `now_ms` names the copy.
    pub fn write(
        &self,
        l: &Logical,
        synced: &[u8],
        keep_local_copy: bool,
        now_ms: u64,
    ) -> Result<Applied, String> {
        l.check_len(synced.len() as u64)
            .map_err(|e| format!("{l}: {e}"))?;
        let Some(path) = self.path_for(l) else {
            return Err(format!("{l}: has no place on this device"));
        };
        let local = read_regular(&path, l.max_bytes())?;
        let bytes = match l {
            Logical::Config => {
                let remote = std::str::from_utf8(synced)
                    .map_err(|_| "the remote config is not UTF-8 text".to_owned())?;
                let local_text = match &local {
                    Some(b) => std::str::from_utf8(b)
                        .map_err(|_| "the config file is not UTF-8 text".to_owned())?,
                    None => "",
                };
                let merged = try_merge_excluded(remote, local_text)
                    .map_err(|e| format!("the remote config cannot be merged: {e}"))?;
                if let Err(r) =
                    hermitty_config::parse_str(&merged, hermitty_config::Layer::User)
                {
                    let first = r
                        .diagnostics
                        .first()
                        .map_or_else(String::new, |d| format!(": {}", d.message));
                    return Err(format!(
                        "the remote config does not load here, so it was not applied{first}"
                    ));
                }
                merged.into_bytes()
            }
            _ => synced.to_vec(),
        };
        if local.as_deref() == Some(&bytes[..]) {
            return Ok(Applied::Unchanged);
        }
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        let name = path
            .file_name()
            .ok_or_else(|| format!("{l}: no file name"))?
            .to_string_lossy()
            .into_owned();
        create_dir(&dir)?;
        let mut copy = None;
        if keep_local_copy && let Some(old) = &local {
            let copy_name = conflict_copy_name(&name, now_ms);
            write_atomic(&dir, &copy_name, old, None)?;
            copy = Some(dir.join(copy_name));
        }
        let mode = std::fs::symlink_metadata(&path).ok().map(|m| m.permissions());
        write_atomic(&dir, &name, &bytes, mode)?;
        Ok(match copy {
            Some(c) => Applied::Conflict(c),
            None => Applied::Written,
        })
    }

    fn theme_files(&self) -> Vec<SyncedFile> {
        let Some(dir) = &self.themes else {
            return Vec::new();
        };
        let Ok(rd) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = rd
            .take(MAX_DIR_ENTRIES)
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".toml") && Logical::theme(n).is_ok())
            .collect();
        names.sort();
        names.truncate(MAX_THEME_FILES);
        names
            .into_iter()
            .map(|n| SyncedFile {
                logical: format!("theme:{n}"),
                path: dir.join(n),
            })
            .collect()
    }
}

/// Whether `logical` names a theme file this device would sync (a
/// `<name>.toml`, not a conflict copy).
#[must_use]
pub fn is_theme_file(l: &Logical) -> bool {
    matches!(l, Logical::Theme(n) if n.ends_with(".toml"))
}

impl FileSet for ConfigFiles {
    fn files(&self) -> Vec<SyncedFile> {
        let mut out = Vec::new();
        if let Some(u) = &self.user {
            out.push(SyncedFile {
                logical: "config".into(),
                path: u.clone(),
            });
        }
        out.extend(self.theme_files());
        for p in &self.plugins {
            for path in &p.paths {
                if let Ok(l) = Logical::plugin(&p.id, path) {
                    out.push(SyncedFile {
                        logical: l.to_string(),
                        path: p.data_dir.join(path),
                    });
                }
            }
        }
        out
    }

    fn read(&self, f: &SyncedFile) -> std::io::Result<Vec<u8>> {
        let l = hermitty_sync::check_synced_file(f)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;
        match read_regular(&f.path, l.max_bytes()) {
            Ok(Some(b)) => Ok(b),
            Ok(None) => Err(std::io::ErrorKind::NotFound.into()),
            Err(m) => Err(std::io::Error::other(m)),
        }
    }

    /// The trait's form keeps a conflict copy whenever the local file
    /// differs (it has no record to tell an unchanged file from a changed
    /// one); the agent itself decides with `resolve_fetched`.
    fn apply(&self, f: &SyncedFile, bytes: &[u8]) -> Result<Applied, String> {
        let l = hermitty_sync::check_synced_file(f).map_err(|e| e.to_string())?;
        let differs = self
            .read_synced(&l)?
            .is_some_and(|local| local != bytes);
        self.write(&l, bytes, differs, crate::actor::now_ms())
    }
}

/// Reads a regular file of at most `cap` bytes; `None` when absent. A
/// symbolic link or another kind of file is refused.
pub(crate) fn read_regular(path: &Path, cap: u64) -> Result<Option<Vec<u8>>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => {
            if m.len() > cap {
                return Err(format!(
                    "{}: larger than {cap} bytes, not synced",
                    path.display()
                ));
            }
        }
        Ok(_) => {
            return Err(format!(
                "{}: not a regular file (a link or a directory), not synced",
                path.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    let f = open_nofollow(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = Vec::new();
    f.take(cap + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if out.len() as u64 > cap {
        return Err(format!(
            "{}: larger than {cap} bytes, not synced",
            path.display()
        ));
    }
    Ok(Some(out))
}

fn open_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        o.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let f = o.open(path)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(f)
}

fn create_dir(dir: &Path) -> Result<(), String> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        b.mode(0o700);
    }
    b.create(dir).map_err(|e| format!("{}: {e}", dir.display()))
}

/// Writes `dir/name` atomically: a new file (`create_new`, never through a
/// planted link) with `mode` (default 0600), synced, renamed over the
/// target (a rename replaces a link itself, never its target).
fn write_atomic(
    dir: &Path,
    name: &str,
    bytes: &[u8],
    mode: Option<std::fs::Permissions>,
) -> Result<(), String> {
    let mut rnd = [0u8; 8];
    let _ = getrandom::getrandom(&mut rnd);
    let tmp = dir.join(format!(".{name}.{:016x}.tmp", u64::from_le_bytes(rnd)));
    let target = dir.join(name);
    let r = (|| -> std::io::Result<()> {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        if let Some(p) = mode {
            f.set_permissions(p)?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &target)?;
        #[cfg(unix)]
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {e}", target.display()));
    }
    Ok(())
}
