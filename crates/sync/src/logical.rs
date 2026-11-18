//! The logical names of spec 11.5 and the caps of each kind:
//!
//! | Name | Content | Cap |
//! |---|---|---|
//! | `config` | the user config file's synced form ([`crate::strip_excluded`]) | 1 MiB (the blob plaintext cap) |
//! | `theme:<file name>` | a file of the user's themes directory | 64 files, 256 KiB each |
//! | `plugin:<id>/<path>` | a file a plugin declares (`sync = [..]`) | 8 per plugin (the manifest's check), 1 MiB each |
//!
//! A plugin path is re-checked with the manifest's own
//! `manifest::sync_path` wherever a name is parsed (a name read from
//! `sync.json` or built from an index entry is not trusted to have passed
//! the manifest parser). A theme file name is one component under the same
//! rules. `local.toml` (the `Local` layer) is never synced.

use std::path::Path;

use hermitty_plugin_api::PluginId;
use hermitty_plugin_api::manifest::{MAX_SYNC_FILE_BYTES, sync_path};

use crate::{SyncError, SyncedFile};

/// Most theme files synced (11.5).
pub const MAX_THEME_FILES: usize = 64;
/// Largest theme file synced (11.5: 256 KiB).
pub const MAX_THEME_FILE_BYTES: u64 = 256 << 10;
/// The file of the `Local` layer, never synced (11.5).
const LOCAL_FILE: &str = "local.toml";

/// A parsed logical name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Logical {
    /// `config`.
    Config,
    /// `theme:<file name>`.
    Theme(String),
    /// `plugin:<id>/<path>`.
    Plugin {
        /// The plugin id.
        id: String,
        /// The path inside its data directory (`manifest::sync_path`).
        path: String,
    },
}

impl Logical {
    /// Parses and checks a logical name.
    pub fn parse(s: &str) -> Result<Self, SyncError> {
        if s == "config" {
            return Ok(Self::Config);
        }
        if let Some(name) = s.strip_prefix("theme:") {
            return Self::theme(name);
        }
        if let Some(rest) = s.strip_prefix("plugin:")
            && let Some((id, path)) = rest.split_once('/')
        {
            return Self::plugin(id, path);
        }
        Err(SyncError::Invalid("logical name"))
    }

    /// `theme:<name>`: one component (letters, digits, `.`, `_`, `-`; not
    /// hidden, no device name), not `local.toml`.
    pub fn theme(name: &str) -> Result<Self, SyncError> {
        if name.contains('/') || sync_path(name).is_err() || name == LOCAL_FILE {
            return Err(SyncError::Invalid("theme file name"));
        }
        Ok(Self::Theme(name.to_owned()))
    }

    /// `plugin:<id>/<path>`: a valid plugin id and a path the manifest's
    /// `sync_path` accepts.
    pub fn plugin(id: &str, path: &str) -> Result<Self, SyncError> {
        PluginId::parse(id).map_err(|_| SyncError::Invalid("plugin id"))?;
        sync_path(path).map_err(|_| SyncError::Invalid("plugin sync path"))?;
        Ok(Self::Plugin {
            id: id.to_owned(),
            path: path.to_owned(),
        })
    }

    /// The largest file of this kind, in bytes.
    #[must_use]
    pub fn max_bytes(&self) -> u64 {
        match self {
            Self::Config => crate::MAX_PLAINTEXT as u64,
            Self::Theme(_) => MAX_THEME_FILE_BYTES,
            Self::Plugin { .. } => MAX_SYNC_FILE_BYTES,
        }
    }

    /// Refuses a file of `len` bytes over this kind's cap.
    pub fn check_len(&self, len: u64) -> Result<(), SyncError> {
        if len > self.max_bytes() {
            return Err(SyncError::Invalid("synced file (over its size cap)"));
        }
        Ok(())
    }
}

impl std::fmt::Display for Logical {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config => f.write_str("config"),
            Self::Theme(n) => write!(f, "theme:{n}"),
            Self::Plugin { id, path } => write!(f, "plugin:{id}/{path}"),
        }
    }
}

/// Checks one entry of a [`crate::FileSet`]: its logical name parses, and
/// its path is not `local.toml` (the `Local` layer is never synced).
pub fn check_synced_file(f: &SyncedFile) -> Result<Logical, SyncError> {
    let l = Logical::parse(&f.logical)?;
    if f.path.file_name() == Some(Path::new(LOCAL_FILE).as_os_str()) {
        return Err(SyncError::Invalid("synced file (the device-only layer)"));
    }
    Ok(l)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn names_parse_and_print() {
        for s in [
            "config",
            "theme:dark.toml",
            "theme:solarized-light.toml",
            "plugin:io.example.ssh/hosts.toml",
            "plugin:io.example.ssh/inventory/prod.toml",
        ] {
            assert_eq!(Logical::parse(s).unwrap().to_string(), s);
        }
        for s in [
            "",
            "Config",
            "theme:",
            "theme:../x",
            "theme:a/b",
            "theme:.hidden",
            "theme:local.toml",
            "theme:con.toml",
            "plugin:io.example.ssh",
            "plugin:io.example.ssh/../x",
            "plugin:io.example.ssh//x",
            "plugin:io.example.ssh/a\\b",
            "plugin:bad/x",
            "plugin:io.example.ssh/a/b/c/d/e",
            "theme:a b",
        ] {
            assert!(Logical::parse(s).is_err(), "{s}");
        }
    }

    #[test]
    fn caps() {
        let t = Logical::parse("theme:a.toml").unwrap();
        assert!(t.check_len(MAX_THEME_FILE_BYTES).is_ok());
        assert!(t.check_len(MAX_THEME_FILE_BYTES + 1).is_err());
        let p = Logical::parse("plugin:io.example.ssh/hosts.toml").unwrap();
        assert!(p.check_len(MAX_SYNC_FILE_BYTES).is_ok());
        assert!(p.check_len(MAX_SYNC_FILE_BYTES + 1).is_err());
        assert!(Logical::Config.check_len(1 << 20).is_ok());
        assert!(Logical::Config.check_len((1 << 20) + 1).is_err());
    }

    #[test]
    fn the_local_layer_is_never_a_synced_file() {
        let f = SyncedFile {
            logical: "config".into(),
            path: PathBuf::from("/c/local.toml"),
        };
        assert!(check_synced_file(&f).is_err());
        let f = SyncedFile {
            logical: "config".into(),
            path: PathBuf::from("/c/config.toml"),
        };
        assert_eq!(check_synced_file(&f).unwrap(), Logical::Config);
    }
}
