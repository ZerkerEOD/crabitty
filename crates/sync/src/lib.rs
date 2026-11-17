//! The settings-sync client (`docs/specs/supporter-services.md` 11; ADR
//! 0113 8): blobs sealed on the device with `K_sync`, named by HMAC so the
//! server never learns a logical name, versions and epochs bound in the
//! AAD, rollback refused.
//!
//! # Ownership (spec 27)
//! WP-0 wrote [`SyncKey`], [`blob_id`] (the derivation of 11.1) and the
//! types; sealing, the client, the state file and the TOML editing are
//! stubs answering [`SyncError::NotBuilt`] until WP-SYNCC implements them.
//! The black-box server conformance suite lives in `conformance/`.

#![forbid(unsafe_code)]

use std::io;
use std::path::PathBuf;

use hermitty_crypto::zeroize::Zeroizing;
use hermitty_crypto::{context, hmac_sha256};

mod client;
mod seal;
mod state;
mod toml_set;

pub use client::{BlobInfo, SyncClient};
pub use seal::{open_blob, seal_blob};
pub use state::SyncState;
pub use toml_set::{merge_excluded, strip_excluded};

/// `K_sync` with its epoch and the namespace id (11.1). Wiped on drop;
/// `Debug` never shows the key.
pub struct SyncKey {
    k: Zeroizing<[u8; 32]>,
    /// The key epoch.
    pub epoch: u32,
    /// The namespace id.
    pub ns: [u8; 16],
}

impl SyncKey {
    /// A key from its parts.
    #[must_use]
    pub fn new(k: [u8; 32], epoch: u32, ns: [u8; 16]) -> Self {
        Self {
            k: Zeroizing::new(k),
            epoch,
            ns,
        }
    }

    /// The key bytes (for sealing and the join wrap).
    #[must_use]
    pub fn key(&self) -> &[u8; 32] {
        &self.k
    }
}

impl std::fmt::Debug for SyncKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncKey")
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

/// A blob's id: `HMAC-SHA256(K_sync, PROTOCOL_CONTEXT ‖ " sync name v1" ‖
/// 0x00 ‖ logical name)[0..16]` (11.1). Complete.
#[must_use]
pub fn blob_id(k: &SyncKey, logical: &str) -> [u8; 16] {
    let mut m = context::ctx(context::mac::SYNC_NAME);
    m.push(0);
    m.extend_from_slice(logical.as_bytes());
    let mut id = [0; 16];
    id.copy_from_slice(&hmac_sha256(k.key(), &m)[..16]);
    id
}

/// One synced file (11.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncedFile {
    /// Its logical name (`config`, `theme:<file>`, `plugin:<id>/<file>`).
    pub logical: String,
    /// Where it lives on this device.
    pub path: PathBuf,
}

/// What applying a remote version did (11.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Applied {
    /// The local file already had this content.
    Unchanged,
    /// Written.
    Written,
    /// Written, and the local version saved beside it as this conflict
    /// copy.
    Conflict(PathBuf),
}

/// The synced file set (11.5); WP-SYNCD implements it over the config,
/// themes and plugin files.
pub trait FileSet {
    /// The files to sync.
    fn files(&self) -> Vec<SyncedFile>;
    /// A file's current bytes.
    fn read(&self, f: &SyncedFile) -> io::Result<Vec<u8>>;
    /// Applies a remote version.
    fn apply(&self, f: &SyncedFile, bytes: &[u8]) -> Result<Applied, String>;
}

/// Why a sync operation failed.
#[derive(Debug)]
pub enum SyncError {
    /// A blob, answer or state file was malformed or failed to open.
    Invalid(&'static str),
    /// The server offered a lower version than one seen (11.1).
    Rollback {
        /// The highest version seen.
        seen: u64,
        /// The version offered.
        offered: u64,
    },
    /// A compare-and-swap lost: the server's current version.
    Conflict(u64),
    /// The exchange or the server failed.
    Service(String),
    /// Not built yet (the WP-0 skeleton; WP-SYNCC).
    NotBuilt,
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(w) => write!(f, "invalid {w}"),
            Self::Rollback { seen, offered } => write!(
                f,
                "the sync server offered version {offered} after version {seen} (refused)"
            ),
            Self::Conflict(v) => write!(f, "conflict with the server's version {v}"),
            Self::Service(m) => write!(f, "sync server: {m}"),
            Self::NotBuilt => f.write_str("sync is not built yet"),
        }
    }
}

impl std::error::Error for SyncError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_ids_depend_on_key_and_name_only() {
        let k = SyncKey::new([1; 32], 1, [2; 16]);
        let same = SyncKey::new([1; 32], 2, [3; 16]);
        assert_eq!(blob_id(&k, "config"), blob_id(&same, "config"));
        assert_ne!(blob_id(&k, "config"), blob_id(&k, "theme:dark.toml"));
        assert_ne!(
            blob_id(&k, "config"),
            blob_id(&SyncKey::new([9; 32], 1, [2; 16]), "config")
        );
        assert!(!format!("{k:?}").contains("[1"));
    }
}
