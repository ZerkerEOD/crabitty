//! The settings-sync client (`docs/specs/supporter-services.md` 11; ADR
//! 0113 8): blobs sealed on the device with `K_sync`, named by HMAC so the
//! server never learns a logical name, versions and epochs bound in the
//! AAD, rollback refused.
//!
//! - [`seal_blob`] / [`open_blob`]: the blob format of 11.1.
//! - [`SyncClient`]: the sync server's API (11.4 as amended at J1; the
//!   services' `internal/sync/WIRE.md` is normative for the bytes) over the
//!   relay client's [`Exchange`](hermitty_relay_client::Exchange) seam: no
//!   TLS or socket here.
//! - [`SyncState`]: `sync.json` (11.2) with the file discipline of 4.2.
//! - [`plan`], [`resolve_fetched`], [`conflict_copy_name`]: the conflict
//!   rules of 11.5 as pure functions.
//! - [`strip_excluded`] / [`merge_excluded`]: the synced form of the user
//!   config (host-only tables never leave the device).
//! - [`Logical`]: the names of 11.5 and the size caps of each kind.
//! - [`testing`]: an in-process sync server written from the `WIRE.md`, for
//!   this crate's tests and the daemon's.
//!
//! The join wrap and the recovery code (11.3) are the pairing crate's
//! (`join_wrap`, `join_unwrap`, `recovery_code_*`); this crate carries the
//! wrap through the mailbox and turns the unwrapped parts into a
//! [`SyncKey`]. The pairing crate is not a dependency here because it
//! reaches a TLS stack (spec 3.5); the daemon's sync agent composes the two.
//!
//! Keys, namespace ids, grants and credentials never appear in `Debug`
//! output or in an error.

#![forbid(unsafe_code)]

use std::io;
use std::path::PathBuf;

use hermitty_crypto::zeroize::Zeroizing;
use hermitty_crypto::{context, hmac_sha256};

mod client;
mod conflict;
#[doc(hidden)]
pub mod fuzz;
mod logical;
mod seal;
mod state;
pub mod testing;
mod toml_set;

pub use client::{
    BlobInfo, MAX_BLOB, MAX_LIST_ANSWER, MAX_MAILBOX, MIN_BLOB, RESERVED_NS, SyncClient,
    header_name, parse_list,
};
pub use conflict::{Plan, Resolution, conflict_copy_name, plan, resolve_fetched};
pub use logical::{Logical, MAX_THEME_FILE_BYTES, MAX_THEME_FILES, check_synced_file};
pub use seal::{MAX_PLAINTEXT, MAX_RATIO, open_blob, seal_blob, seal_blob_with_nonce};
pub use state::{BlobRecord, MAX_RECORDS, STATE_FILE_MAX, SyncState};
pub use toml_set::{merge_excluded, strip_excluded, try_merge_excluded, try_strip_excluded};

/// `K_sync` with its epoch and the namespace id (11.1). Wiped on drop;
/// `Debug` never shows the key or the namespace id.
pub struct SyncKey {
    k: Zeroizing<[u8; 32]>,
    /// The key epoch.
    pub epoch: u32,
    /// The namespace id.
    pub ns: [u8; 16],
}

impl SyncKey {
    /// A key from its parts (as `join_unwrap` and `recovery_code_decode`
    /// return them, 11.3).
    #[must_use]
    pub fn new(k: [u8; 32], epoch: u32, ns: [u8; 16]) -> Self {
        Self {
            k: Zeroizing::new(k),
            epoch,
            ns,
        }
    }

    /// A new random key and namespace (the first device that enables sync,
    /// 11.1) at `epoch`.
    pub fn generate(epoch: u32) -> Result<Self, SyncError> {
        let k = Zeroizing::new(
            hermitty_crypto::random::<32>().map_err(|_| SyncError::Invalid("random source"))?,
        );
        let mut ns: [u8; 16] =
            hermitty_crypto::random().map_err(|_| SyncError::Invalid("random source"))?;
        // The reserved namespace 0…0 is the mailbox's (11.4).
        if ns == RESERVED_NS {
            ns[15] = 1;
        }
        Ok(Self::new(*k, epoch, ns))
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

/// The sync server's error codes (11.4; `WIRE.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ServerCode {
    /// `bad_request` (400).
    BadRequest,
    /// `unauthorized` (401): a missing or bad signature, public key or
    /// grant.
    Unauthorized,
    /// `stale` (401): the request time is outside ±300 s of the server's.
    Stale,
    /// `replay` (409): the seq was not above the last accepted one.
    Replay,
    /// `forbidden` (403): the namespace is bound to another account.
    Forbidden,
    /// `not_found` (404).
    NotFound,
    /// `conflict` (409) on a mailbox id (a blob conflict is
    /// [`SyncError::Conflict`]).
    Conflict,
    /// `too_large` (413).
    TooLarge,
    /// `limited` (429): a cap or a rate, never named.
    Limited,
    /// `internal` (500).
    Internal,
    /// No parsable code, or one this client does not know (never echoed).
    Unknown,
}

impl ServerCode {
    /// The wire spelling (`unknown` for [`ServerCode::Unknown`]).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "bad_request",
            Self::Unauthorized => "unauthorized",
            Self::Stale => "stale",
            Self::Replay => "replay",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::TooLarge => "too_large",
            Self::Limited => "limited",
            Self::Internal => "internal",
            Self::Unknown => "unknown",
        }
    }

    /// The code of a wire spelling.
    #[must_use]
    pub fn from_wire(s: &str) -> Self {
        [
            Self::BadRequest,
            Self::Unauthorized,
            Self::Stale,
            Self::Replay,
            Self::Forbidden,
            Self::NotFound,
            Self::Conflict,
            Self::TooLarge,
            Self::Limited,
            Self::Internal,
        ]
        .into_iter()
        .find(|c| c.as_str() == s)
        .unwrap_or(Self::Unknown)
    }

    /// The HTTP status the server answers this code with.
    #[must_use]
    pub fn status(self) -> u16 {
        match self {
            Self::BadRequest => 400,
            Self::Unauthorized | Self::Stale => 401,
            Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::Replay | Self::Conflict => 409,
            Self::TooLarge => 413,
            Self::Limited => 429,
            Self::Internal | Self::Unknown => 500,
        }
    }
}

impl std::fmt::Display for ServerCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a sync operation failed. Every text is this crate's own: nothing a
/// server sent, and no key, namespace id, grant or credential.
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
    /// The exchange or the sequencer failed (no answer).
    Service(String),
    /// The server answered an error status.
    Server {
        /// HTTP status.
        status: u16,
        /// Error code.
        code: ServerCode,
    },
    /// A state file was refused (planted, linked, another owner, too
    /// open); it is never repaired.
    Refused(String),
    /// Reading or writing a state file failed.
    Io(io::Error),
    /// Not built yet (the WP-0 skeleton). No longer returned.
    NotBuilt,
}

impl SyncError {
    /// The server's error code, if it answered one ([`ServerCode::Conflict`]
    /// for a blob conflict too).
    #[must_use]
    pub fn code(&self) -> Option<ServerCode> {
        match self {
            Self::Server { code, .. } => Some(*code),
            Self::Conflict(_) => Some(ServerCode::Conflict),
            _ => None,
        }
    }

    /// Whether the server said the blob or mailbox entry is absent.
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        self.code() == Some(ServerCode::NotFound)
    }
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
            Self::Server {
                code: ServerCode::Stale,
                ..
            } => f.write_str(
                "the sync server refused the request time: this clock and the server's differ by more than 300 s",
            ),
            Self::Server { status, code } => write!(f, "the sync server refused ({status}): {code}"),
            Self::Refused(m) => write!(f, "sync state refused: {m}"),
            Self::Io(e) => write!(f, "sync state: {e}"),
            Self::NotBuilt => f.write_str("sync is not built yet"),
        }
    }
}

impl std::error::Error for SyncError {}

impl From<io::Error> for SyncError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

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

    #[test]
    fn keys_and_namespaces_stay_out_of_debug() {
        let k = SyncKey::new([0xab; 32], 7, [0xcd; 16]);
        let d = format!("{k:?}");
        assert!(!d.contains("171") && !d.contains("205") && !d.contains("ab"));
        let g = SyncKey::generate(1).unwrap();
        assert_ne!(g.ns, RESERVED_NS);
        assert_ne!(g.key(), &[0; 32]);
    }

    #[test]
    fn server_codes_round_trip() {
        for c in [
            ServerCode::BadRequest,
            ServerCode::Unauthorized,
            ServerCode::Stale,
            ServerCode::Replay,
            ServerCode::Forbidden,
            ServerCode::NotFound,
            ServerCode::Conflict,
            ServerCode::TooLarge,
            ServerCode::Limited,
            ServerCode::Internal,
        ] {
            assert_eq!(ServerCode::from_wire(c.as_str()), c);
        }
        assert_eq!(ServerCode::from_wire("nope"), ServerCode::Unknown);
    }
}
