//! On-disk layout and the installer interface (spec 7.6).
//!
//! ```text
//! <data>/plugins/<id>/<version>/        unpacked package (files read-only after install)
//! <data>/plugins/<id>/data/             the plugin's own storage (storage interface)
//! <data>/plugins/.staging/<unique>/     extraction in progress (removed on recovery)
//! <state>/plugins/installed.toml        InstallRecord per plugin
//! <state>/plugins/grants.toml           Grants
//! <state>/plugins/capability-log.jsonl  capability uses (rotated to .1)
//! <state>/plugins/publishers.toml(.minisig)  last verified publisher list
//! <state>/plugins/dev.toml              development directories (`+plugin dev`)
//! <state>/plugins/pending.toml          the operation in progress (recovery journal)
//! <state>/plugins/.lock                 held while an install, update or removal runs
//! <cache>/plugins/index.bin             the manifest index (plugin-api::index)
//! <cache>/plugins/generation            bumped on every change the host must notice
//! <cache>/plugins/aot/<key>.cwasm       compiled components (host crate)
//! <cache>/plugins/archives/<sha256>.<ext>(.minisig)  installed archives (offline `sync`)
//! <config>/plugins.lock                 LockFile
//! <prefix>/lib/<dir>/plugins/<id>/      bundled plugins (read-only)
//! ```
//!
//! No plugin capability can name a path under `<data>`, `<state>`,
//! `<cache>` or `<config>` of the application (host deny-list), so a
//! plugin can never alter another plugin, the index, the AOT cache or its
//! own grants.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hermitty_plugin_api::{Capability, PluginId, TrustLevel};

/// Archive limits (hostile input).
pub mod limits {
    /// Largest archive.
    pub const MAX_ARCHIVE: u64 = 64 << 20;
    /// Largest total unpacked size.
    pub const MAX_UNPACKED: u64 = 256 << 20;
    /// Most files.
    pub const MAX_FILES: usize = 4096;
}

/// The directories the store uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Per-user data directory of the application.
    pub data: PathBuf,
    /// Per-user state directory.
    pub state: PathBuf,
    /// Per-user cache directory.
    pub cache: PathBuf,
    /// Per-user config directory.
    pub config: PathBuf,
    /// Bundled plugins, read-only, in the install prefix.
    pub bundled: Option<PathBuf>,
}

impl Layout {
    /// The platform's directories from the environment (`env` is
    /// `std::env::var_os` outside tests). Linux and other Unix:
    /// `$XDG_DATA_HOME/<dir>` (else `~/.local/share/<dir>`),
    /// `$XDG_STATE_HOME/<dir>` (`~/.local/state`), `$XDG_CACHE_HOME/<dir>`
    /// (`~/.cache`), and `config_dir` (the directory of the user's config
    /// file). Windows: `%LOCALAPPDATA%\<dir>\{data,state,cache}`. Relative
    /// values are ignored, as the XDG specification requires. `None` when
    /// no base directory can be found.
    pub fn from_env(
        env: &dyn Fn(&str) -> Option<OsString>,
        windows: bool,
        config_dir: PathBuf,
        bundled: Option<PathBuf>,
    ) -> Option<Self> {
        let dir = hermitty_brand::DIR_NAME;
        let abs = |name: &str| {
            env(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .filter(|p| is_absolute(p, windows))
        };
        if windows {
            let base = abs("LOCALAPPDATA")?.join(dir);
            return Some(Self {
                data: base.join("data"),
                state: base.join("state"),
                cache: base.join("cache"),
                config: config_dir,
                bundled,
            });
        }
        let home = abs("HOME");
        let pick = |var: &str, fallback: &[&str]| {
            abs(var)
                .or_else(|| {
                    home.as_ref()
                        .map(|h| fallback.iter().fold(h.clone(), |p, s| p.join(s)))
                })
                .map(|p| p.join(dir))
        };
        Some(Self {
            data: pick("XDG_DATA_HOME", &[".local", "share"])?,
            state: pick("XDG_STATE_HOME", &[".local", "state"])?,
            cache: pick("XDG_CACHE_HOME", &[".cache"])?,
            config: config_dir,
            bundled,
        })
    }

    /// `<data>/plugins`.
    pub fn plugins_dir(&self) -> PathBuf {
        self.data.join("plugins")
    }

    /// `<data>/plugins/<id>`.
    pub fn plugin_dir(&self, id: &PluginId) -> PathBuf {
        self.plugins_dir().join(id.as_str())
    }

    /// Directory of an installed version.
    pub fn version_dir(&self, id: &PluginId, version: &semver::Version) -> PathBuf {
        self.plugin_dir(id).join(version.to_string())
    }

    /// The plugin's own storage.
    pub fn data_dir(&self, id: &PluginId) -> PathBuf {
        self.plugin_dir(id).join("data")
    }

    /// Where archives are extracted before the atomic rename.
    pub fn staging_dir(&self) -> PathBuf {
        self.plugins_dir().join(".staging")
    }

    /// `<state>/plugins`.
    pub fn state_dir(&self) -> PathBuf {
        self.state.join("plugins")
    }

    /// Install records.
    pub fn installed_file(&self) -> PathBuf {
        self.state_dir().join("installed.toml")
    }

    /// Grants.
    pub fn grants_file(&self) -> PathBuf {
        self.state_dir().join("grants.toml")
    }

    /// The capability-use log.
    pub fn capability_log(&self) -> PathBuf {
        self.state_dir().join("capability-log.jsonl")
    }

    /// The last verified publisher list (its signature beside it, with
    /// `.minisig` appended).
    pub fn publishers_file(&self) -> PathBuf {
        self.state_dir().join("publishers.toml")
    }

    /// Development directories.
    pub fn dev_file(&self) -> PathBuf {
        self.state_dir().join("dev.toml")
    }

    /// The recovery journal.
    pub fn pending_file(&self) -> PathBuf {
        self.state_dir().join("pending.toml")
    }

    /// The installer's lock.
    pub fn lock_path(&self) -> PathBuf {
        self.state_dir().join(".lock")
    }

    /// The manifest index file.
    pub fn index_file(&self) -> PathBuf {
        self.cache.join("plugins").join("index.bin")
    }

    /// The generation file the host watches: rewritten after every install,
    /// update, removal, grant change and dev registration.
    pub fn generation_file(&self) -> PathBuf {
        self.cache.join("plugins").join("generation")
    }

    /// The AOT cache directory.
    pub fn aot_dir(&self) -> PathBuf {
        self.cache.join("plugins").join("aot")
    }

    /// The AOT cache files of a component (every fingerprint):
    /// `<aot>/<component-sha256>-*` (the host's `AotKey::stem`).
    pub fn aot_entries(&self, component_sha256_hex: &str) -> Vec<PathBuf> {
        let prefix = format!("{component_sha256_hex}-");
        let Ok(rd) = std::fs::read_dir(self.aot_dir()) else {
            return Vec::new();
        };
        rd.filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .map(|e| e.path())
            .collect()
    }

    /// Cached copies of installed archives.
    pub fn archive_cache_dir(&self) -> PathBuf {
        self.cache.join("plugins").join("archives")
    }

    /// The cached archive with this SHA-256 (hex).
    pub fn cached_archive(&self, sha256_hex: &str) -> PathBuf {
        self.archive_cache_dir().join(format!(
            "{sha256_hex}.{}",
            hermitty_brand::PLUGIN_PACKAGE_EXTENSION
        ))
    }

    /// The lock file.
    pub fn lock_file(&self) -> PathBuf {
        self.config.join("plugins.lock")
    }

    /// The bundled plugin directory of `id`, if it exists.
    pub fn bundled_dir(&self, id: &PluginId) -> Option<PathBuf> {
        let d = self.bundled.as_ref()?.join(id.as_str());
        d.join(crate::archive::MANIFEST_NAME).is_file().then_some(d)
    }

    /// Whether `path` lies inside a directory no capability may reach.
    pub fn is_protected(&self, path: &Path) -> bool {
        [&self.data, &self.state, &self.cache, &self.config]
            .into_iter()
            .chain(self.bundled.as_ref())
            .any(|d| path.starts_with(d))
    }
}

/// `Path::is_absolute` for the platform under test, not the host.
fn is_absolute(p: &Path, windows: bool) -> bool {
    let s = p.to_string_lossy();
    if !windows {
        return s.starts_with('/');
    }
    let b = s.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || s.starts_with("\\\\")
}

/// Why an install step failed.
#[derive(Debug)]
pub enum InstallError {
    /// I/O.
    Io(std::io::Error),
    /// The archive is malformed or over a limit.
    Archive(String),
    /// The manifest inside is invalid.
    Manifest(hermitty_plugin_api::ManifestError),
    /// The signature does not verify, or names another plugin.
    Signature(crate::signature::VerifyError),
    /// Untrusted plugins are blocked (`plugins.allow_untrusted = false`).
    UntrustedBlocked,
    /// The update rules need the user (downgrade, key change).
    NeedsConfirmation(crate::rollback::UpdateCheck),
    /// A grant the trust table or the manifest does not allow.
    Grant(crate::grants::GrantError),
    /// Refused for another reason (message for the user).
    Refused(String),
    /// Not installed.
    NotInstalled(String),
    /// Not implemented in the Phase 4 skeleton.
    NotImplemented,
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Archive(m) => write!(f, "package: {m}"),
            Self::Manifest(e) => write!(f, "{e}"),
            Self::Signature(e) => write!(f, "{e}"),
            Self::UntrustedBlocked => {
                f.write_str("untrusted plugins are blocked by plugins.allow_untrusted")
            }
            Self::NeedsConfirmation(c) => write!(f, "needs confirmation: {}", c.describe()),
            Self::Grant(e) => write!(f, "{e}"),
            Self::Refused(m) => f.write_str(m),
            Self::NotInstalled(id) => write!(f, "{id} is not installed"),
            Self::NotImplemented => f.write_str("not implemented yet"),
        }
    }
}

impl std::error::Error for InstallError {}

impl From<std::io::Error> for InstallError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<crate::archive::ArchiveError> for InstallError {
    fn from(e: crate::archive::ArchiveError) -> Self {
        match e {
            crate::archive::ArchiveError::Io(e) => Self::Io(e),
            e => Self::Archive(e.to_string()),
        }
    }
}

/// The bytes of an archive, shared and not printed by `Debug`.
#[derive(Clone)]
pub struct ArchiveBytes(pub Arc<[u8]>);

impl std::fmt::Debug for ArchiveBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ArchiveBytes({} bytes)", self.0.len())
    }
}

/// What the user explicitly confirmed for a staged package.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Confirmations {
    /// "Install older version" (spec 7.5).
    pub downgrade: bool,
    /// A changed signing key or a lower trust level than installed.
    pub key_change: bool,
}

/// A package read into memory and checked, ready for the consent dialog.
#[derive(Clone, Debug)]
pub struct Staged {
    /// The manifest inside.
    pub manifest: hermitty_plugin_api::Manifest,
    /// Verified signature, if any.
    pub verified: Option<crate::signature::Verified>,
    /// SHA-256 of the archive.
    pub archive_sha256: [u8; 32],
    /// The trust level it installs at.
    pub trust: TrustLevel,
    /// The archive.
    pub archive: ArchiveBytes,
    /// Its signature file, kept beside the cached archive.
    pub signature: Option<String>,
    /// The archive's file list.
    pub scan: crate::archive::Scan,
    /// `None` for a new plugin; otherwise the update rule's verdict.
    pub update: Option<crate::rollback::UpdateCheck>,
    /// Capabilities the installed version did not declare (all of them for
    /// a new plugin): the consent dialog asks for exactly these.
    pub new_capabilities: Vec<Capability>,
    /// Set by the caller after asking the user.
    pub confirmed: Confirmations,
    /// Where it came from (recorded in the lock file).
    pub source: crate::lockfile::Source,
}

impl Staged {
    /// The confirmation still missing before [`Installer::commit`] may
    /// proceed, if any.
    pub fn missing_confirmation(&self) -> Option<crate::rollback::UpdateCheck> {
        use crate::rollback::UpdateCheck as U;
        match &self.update {
            Some(U::Downgrade) if !self.confirmed.downgrade => Some(U::Downgrade),
            Some(c @ (U::KeyChanged | U::TrustDropped)) if !self.confirmed.key_change => {
                Some(c.clone())
            }
            _ => None,
        }
    }
}

/// Installs, updates and removes plugins. Implemented by
/// [`crate::installer::FsInstaller`]; used by the tool and the GUI's plugin
/// page.
pub trait Installer {
    /// Reads and checks an archive (size limits, paths, manifest,
    /// signature) without writing anything.
    fn stage(&self, archive: &[u8], signature: Option<&str>) -> Result<Staged, InstallError>;
    /// Writes a staged package after the user consented to `granted`.
    fn commit(
        &mut self,
        staged: Staged,
        granted: &[hermitty_plugin_api::Capability],
    ) -> Result<(), InstallError>;
    /// Removes a plugin, its grants and (if `purge`) its data.
    fn remove(&mut self, id: &PluginId, purge: bool) -> Result<(), InstallError>;
}

/// The skeleton's installer: refuses everything.
#[derive(Debug, Default)]
pub struct NullInstaller;

impl Installer for NullInstaller {
    fn stage(&self, _archive: &[u8], _signature: Option<&str>) -> Result<Staged, InstallError> {
        Err(InstallError::NotImplemented)
    }
    fn commit(
        &mut self,
        _staged: Staged,
        _granted: &[hermitty_plugin_api::Capability],
    ) -> Result<(), InstallError> {
        Err(InstallError::NotImplemented)
    }
    fn remove(&mut self, _id: &PluginId, _purge: bool) -> Result<(), InstallError> {
        Err(InstallError::NotImplemented)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_dirs() {
        let l = Layout {
            data: "/d".into(),
            state: "/s".into(),
            cache: "/c".into(),
            config: "/cfg".into(),
            bundled: Some("/usr/lib/x/plugins".into()),
        };
        assert!(l.is_protected(Path::new("/c/plugins/aot/x.cwasm")));
        assert!(l.is_protected(Path::new("/cfg/config.toml")));
        assert!(!l.is_protected(Path::new("/home/u/.ssh/config")));
        let id = PluginId::parse("dev.example.x").unwrap();
        assert_eq!(l.data_dir(&id), Path::new("/d/plugins/dev.example.x/data"));
    }

    #[test]
    fn layout_from_env() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let dir = hermitty_brand::DIR_NAME;
        let l = Layout::from_env(&env(&[("HOME", "/h")]), false, "/cfg".into(), None).unwrap();
        assert_eq!(l.data, Path::new("/h/.local/share").join(dir));
        assert_eq!(l.state, Path::new("/h/.local/state").join(dir));
        assert_eq!(l.cache, Path::new("/h/.cache").join(dir));
        let l = Layout::from_env(
            &env(&[
                ("HOME", "/h"),
                ("XDG_DATA_HOME", "/x"),
                ("XDG_CACHE_HOME", "rel"),
            ]),
            false,
            "/cfg".into(),
            None,
        )
        .unwrap();
        assert_eq!(l.data, Path::new("/x").join(dir));
        assert_eq!(l.cache, Path::new("/h/.cache").join(dir));
        assert!(Layout::from_env(&env(&[]), false, "/cfg".into(), None).is_none());
        let w = Layout::from_env(
            &env(&[("LOCALAPPDATA", r"C:\Users\u\AppData\Local")]),
            true,
            "c".into(),
            None,
        )
        .unwrap();
        assert!(
            w.data
                .to_string_lossy()
                .starts_with(r"C:\Users\u\AppData\Local")
        );
    }
}
