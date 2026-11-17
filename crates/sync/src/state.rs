//! `<state>/device/sync.json` (spec 11.2): `ns`, the epoch and per blob the
//! logical name, id, highest version seen and the hashes of what was last
//! applied and uploaded; the file discipline of 4.2. Stub (WP-SYNCC).

use std::path::Path;

use crate::SyncError;

/// The device's sync state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncState {
    _private: (),
}

impl SyncState {
    /// Loads `sync.json`. Stub.
    pub fn load(path: &Path) -> Result<Self, SyncError> {
        let _ = path;
        Err(SyncError::NotBuilt)
    }

    /// Writes `sync.json` atomically, 0600. Stub.
    pub fn save(&self, path: &Path) -> Result<(), SyncError> {
        let _ = path;
        Err(SyncError::NotBuilt)
    }
}
