//! A pane's mirror (spec 6.5 to 6.9; WP-MIRROR): a vt-core engine in
//! `EngineRole::Mirror`, restored from a snapshot with a `Config` built
//! from the daemon's engine parameters, fed with records, acknowledging
//! within its credits, resyncing on a digest mismatch. It owns the pane's
//! remote `PaneSource` (`owns_geometry() == false`).
//!
//! WP-0 skeleton: the signatures are fixed; every operation answers
//! [`MirrorError::Unsupported`].

use hermitty_session_proto::snapshot::Decoded;
use hermitty_vt_core::Config;

/// Why a mirror refused an update (each is a reason to resync or close).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirrorError {
    /// A record or snapshot over its cap or malformed.
    Protocol(hermitty_session_proto::ProtoError),
    /// The engine refused the restored state.
    Restore(hermitty_vt_core::snapshot::RestoreError),
    /// Records for another instance or not at the expected `seq`.
    OutOfOrder,
    /// The daemon's digest differs from the mirror's: resync.
    Diverged,
    /// Not implemented by this build (WP-0 skeleton).
    Unsupported,
}

/// One mirrored pane.
#[derive(Debug)]
pub struct Mirror {
    _skeleton: (),
}

impl Mirror {
    /// A mirror restored from a decoded snapshot; `local` is this client's
    /// own configuration (policies that stay the client's own).
    ///
    /// WP-0 skeleton: refused (WP-MIRROR).
    pub fn new(snapshot: Decoded, local: Config) -> Result<Self, MirrorError> {
        let _ = (snapshot, local);
        Err(MirrorError::Unsupported)
    }

    /// Applies records starting at `seq`. Returns the bytes applied.
    ///
    /// WP-0 skeleton: refused.
    pub fn apply_records(&mut self, seq: u64, records: &[u8]) -> Result<usize, MirrorError> {
        let _ = (seq, records);
        Err(MirrorError::Unsupported)
    }

    /// Replaces the state with a fresh snapshot (skip, resync, screen mode).
    ///
    /// WP-0 skeleton: refused.
    pub fn apply_snapshot(&mut self, snapshot: Decoded) -> Result<(), MirrorError> {
        let _ = snapshot;
        Err(MirrorError::Unsupported)
    }

    /// Prepends a history page.
    ///
    /// WP-0 skeleton: refused.
    pub fn page(
        &mut self,
        page: &hermitty_vt_core::snapshot::SavedHistoryPage,
    ) -> Result<usize, MirrorError> {
        let _ = page;
        Err(MirrorError::Unsupported)
    }

    /// Supplies a blob's bytes to deferred images.
    ///
    /// WP-0 skeleton: fills nothing.
    pub fn provide_blob(&mut self, sha256: &[u8; 32], bytes: Vec<u8>) -> usize {
        let _ = (sha256, bytes);
        0
    }
}
