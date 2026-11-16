//! On-disk layout and the installer interface (spec 7.6).
//!
//! ```text
//! <data>/plugins/<id>/<version>/        unpacked package (read-only after install)
//! <data>/plugins/<id>/data/             the plugin's own storage (storage interface)
//! <state>/plugins/installed.toml        InstallRecord per plugin
//! <state>/plugins/grants.toml           Grants
//! <state>/plugins/publishers.toml(.minisig)  last verified publisher list
//! <cache>/plugins/index.bin             the manifest index (plugin-api::index)
//! <cache>/plugins/aot/<key>.cwasm       compiled components (host crate)
//! <config>/plugins.lock                 LockFile
//! <prefix>/lib/<dir>/plugins/<id>/      bundled plugins (read-only)
//! ```
//!
//! No plugin capability can name a path under `<data>`, `<state>`,
//! `<cache>` or `<config>` of the application (host deny-list), so a
//! plugin can never alter another plugin, the index, the AOT cache or its
//! own grants.

use std::path::{Path, PathBuf};

use hermitty_plugin_api::PluginId;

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
    /// Directory of an installed version.
    pub fn version_dir(&self, id: &PluginId, version: &semver::Version) -> PathBuf {
        self.data
            .join("plugins")
            .join(id.as_str())
            .join(version.to_string())
    }

    /// The plugin's own storage.
    pub fn data_dir(&self, id: &PluginId) -> PathBuf {
        self.data.join("plugins").join(id.as_str()).join("data")
    }

    /// The manifest index file.
    pub fn index_file(&self) -> PathBuf {
        self.cache.join("plugins").join("index.bin")
    }

    /// The AOT cache directory.
    pub fn aot_dir(&self) -> PathBuf {
        self.cache.join("plugins").join("aot")
    }

    /// The lock file.
    pub fn lock_file(&self) -> PathBuf {
        self.config.join("plugins.lock")
    }

    /// Whether `path` lies inside a directory no capability may reach.
    pub fn is_protected(&self, path: &Path) -> bool {
        [&self.data, &self.state, &self.cache, &self.config]
            .into_iter()
            .chain(self.bundled.as_ref())
            .any(|d| path.starts_with(d))
    }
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
            Self::NeedsConfirmation(c) => write!(f, "needs confirmation: {c:?}"),
            Self::NotImplemented => f.write_str("not implemented yet"),
        }
    }
}

impl std::error::Error for InstallError {}

/// A package read into memory and checked, ready for the consent dialog.
#[derive(Clone, Debug)]
pub struct Staged {
    /// The manifest inside.
    pub manifest: hermitty_plugin_api::Manifest,
    /// Verified signature, if any.
    pub verified: Option<crate::signature::Verified>,
    /// SHA-256 of the archive.
    pub archive_sha256: [u8; 32],
}

/// Installs, updates and removes plugins. Implemented by the package work
/// package (work package WP-PKG); used by the tool and the GUI's plugin page.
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
}
