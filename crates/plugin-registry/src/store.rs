//! What the client keeps on disk.
//!
//! ```text
//! <state>/plugins/registry.toml            per registry URL: pinned key, highest
//!                                          index serial and publisher-list serial seen
//! <state>/plugins/publishers.toml(.minisig) the last verified publisher list
//! <cache>/plugins/registry/<url hash>/     last good index.json(.minisig), validators.toml
//! <cache>/plugins/registry/archives/       downloaded archives by SHA-256 (+ .minisig)
//! ```
//!
//! The serials live in the state directory, not the cache, so clearing the
//! cache never re-opens a rollback. Everything read back from the cache is
//! verified again (signature, serial, hash) before use.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::RegistryError;

/// Largest state file read.
const MAX_STATE_BYTES: u64 = 1 << 20;

/// What is remembered about one registry URL.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryRecord {
    /// The registry base URL as configured.
    pub url: String,
    /// The pinned registry key (minisign base64).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Highest index serial accepted.
    #[serde(default)]
    pub serial: u64,
    /// Highest publisher-list serial accepted.
    #[serde(default)]
    pub publishers_serial: u64,
    /// `generated` of the last accepted index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated: Option<u64>,
    /// When the index was last fetched or confirmed current (Unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<u64>,
}

/// The state file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryState {
    /// One record per registry URL ever used.
    #[serde(default)]
    pub registry: Vec<RegistryRecord>,
}

/// The client's directories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Store {
    /// `<state>/plugins`.
    pub state_dir: PathBuf,
    /// `<cache>/plugins/registry`.
    pub cache_dir: PathBuf,
}

fn io_err(path: &Path, e: std::io::Error) -> RegistryError {
    RegistryError::Cache(format!("{}: {e}", path.display()))
}

/// Writes a file atomically (temporary file in the same directory, then
/// rename).
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RegistryError> {
    let dir = path
        .parent()
        .ok_or_else(|| RegistryError::Cache(format!("{}: no parent", path.display())))?;
    std::fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(".{name}.tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| io_err(&tmp, e))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        io_err(path, e)
    })
}

/// Reads a file of at most `limit` bytes; `Ok(None)` when it is missing.
pub(crate) fn read_capped(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, RegistryError> {
    use std::io::Read;
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(path, e)),
    };
    let mut out = Vec::new();
    f.take(limit + 1)
        .read_to_end(&mut out)
        .map_err(|e| io_err(path, e))?;
    if out.len() as u64 > limit {
        return Err(RegistryError::Cache(format!(
            "{}: larger than {limit} bytes",
            path.display()
        )));
    }
    Ok(Some(out))
}

impl Store {
    /// The directories of a [`Layout`](crabitty_plugin_package::store::Layout).
    pub fn for_layout(layout: &crabitty_plugin_package::store::Layout) -> Self {
        Self {
            state_dir: layout.state.join("plugins"),
            cache_dir: layout.cache.join("plugins").join("registry"),
        }
    }

    /// The state file.
    pub fn state_file(&self) -> PathBuf {
        self.state_dir.join("registry.toml")
    }

    /// The last verified publisher list (and `.minisig` beside it).
    pub fn publishers_file(&self) -> PathBuf {
        self.state_dir.join("publishers.toml")
    }

    /// The index cache directory of one registry URL.
    pub fn index_dir(&self, url: &str) -> PathBuf {
        let h = Sha256::digest(url.as_bytes());
        self.cache_dir.join(crabitty_plugin_package::hex(&h[..12]))
    }

    /// Where a downloaded archive is cached.
    pub fn archive_file(&self, sha256_hex: &str) -> PathBuf {
        self.cache_dir.join("archives").join(sha256_hex)
    }

    /// Reads the state file (missing: empty).
    pub fn load_state(&self) -> Result<RegistryState, RegistryError> {
        let path = self.state_file();
        let Some(bytes) = read_capped(&path, MAX_STATE_BYTES)? else {
            return Ok(RegistryState::default());
        };
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| RegistryError::Cache(format!("{}: not UTF-8", path.display())))?;
        toml::from_str(text).map_err(|e| RegistryError::Cache(format!("{}: {e}", path.display())))
    }

    /// Replaces one URL's record in the state file.
    pub fn save_record(&self, record: &RegistryRecord) -> Result<(), RegistryError> {
        let mut state = self.load_state()?;
        match state.registry.iter_mut().find(|r| r.url == record.url) {
            Some(r) => *r = record.clone(),
            None => state.registry.push(record.clone()),
        }
        let text = toml::to_string(&state).map_err(|e| RegistryError::Cache(e.to_string()))?;
        write_atomic(&self.state_file(), text.as_bytes())
    }

    /// The record of one URL (a fresh one if never used).
    pub fn record(&self, url: &str) -> Result<RegistryRecord, RegistryError> {
        Ok(self
            .load_state()?
            .registry
            .into_iter()
            .find(|r| r.url == url)
            .unwrap_or_else(|| RegistryRecord {
                url: url.to_owned(),
                ..RegistryRecord::default()
            }))
    }
}
