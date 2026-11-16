//! The snapshot section container (spec 6.5, ADR 0115 option 3) and
//! history pages (spec 6.6). WP-0 skeleton: the types and signatures are
//! fixed; WP-PROTO implements encoding and decoding (normative in
//! `WIRE.md`). Until then every function answers
//! [`ProtoError::Unsupported`].
//!
//! Container: magic `HMSS`, container version 1, then sections `{id: u8,
//! flags: u8 (bit 0 critical), len: varint, body}`; unknown non-critical
//! sections are skipped, an unknown critical one refuses the snapshot.

use hermitty_vt_core::EngineParams;
use hermitty_vt_core::snapshot::{SavedHistoryPage, SavedState};

use crate::{Limits, ProtoError};

/// The container's magic.
pub const MAGIC: [u8; 4] = *b"HMSS";
/// The container's version.
pub const CONTAINER_VERSION: u8 = 1;

/// Section ids (spec 6.5). 0x23 to 0x2F stay reserved (Sixel, iTerm2).
pub mod section {
    /// Header: saved-state version, conformance revision, size, active
    /// screen, geometry epoch, oldest row id, rows of history on the daemon.
    pub const HEADER: u8 = 0x01;
    /// Every non-grid field of `SavedState`.
    pub const EXECUTOR: u8 = 0x02;
    /// Hyperlinks.
    pub const HYPERLINKS: u8 = 0x03;
    /// Primary grid.
    pub const PRIMARY: u8 = 0x04;
    /// Alternate grid.
    pub const ALTERNATE: u8 = 0x05;
    /// Engine parameters (critical).
    pub const ENGINE_PARAMS: u8 = 0x06;
    /// Images: metadata and blob references.
    pub const IMAGES: u8 = 0x20;
    /// Placements.
    pub const PLACEMENTS: u8 = 0x21;
    /// Transmission in progress.
    pub const UPLOAD: u8 = 0x22;
    /// Stream binding (`seq`, `input_ack`).
    pub const STREAM: u8 = 0x30;
    /// Section flag bit 0: an unknown section with it refuses the snapshot.
    pub const FLAG_CRITICAL: u8 = 1;
}

/// A reference to image pixel data sent as a blob (spec 6.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlobRef {
    /// SHA-256 of the bytes.
    pub sha256: [u8; 32],
    /// Length in bytes.
    pub len: u64,
}

/// What to put in a snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncodeOptions {
    /// Newest history rows to include; `None`: all.
    pub history_rows: Option<usize>,
    /// Inline image pixels in the container instead of blob references
    /// (persistence; never on the wire).
    pub inline_images: bool,
    /// The stream position the state reflects.
    pub seq: u64,
    /// The last input sequence written to the PTY.
    pub input_ack: u32,
}

/// An encoded snapshot and the blobs it references.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Encoded {
    /// Container bytes.
    pub bytes: Vec<u8>,
    /// Blobs in reference order (index = `Deferred` tag on decode).
    pub blobs: Vec<(BlobRef, Vec<u8>)>,
}

/// A decoded snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    /// The state; images as `SavedImageData::Deferred` with `tag` = index
    /// into `blobs`.
    pub state: SavedState,
    /// The daemon engine's parameters (section 0x06).
    pub params: EngineParams,
    /// Blobs to fetch or wait for.
    pub blobs: Vec<BlobRef>,
    /// Stream position.
    pub seq: u64,
    /// Input acknowledged.
    pub input_ack: u32,
    /// History rows the daemon holds for this pane.
    pub history_on_daemon: u64,
}

/// Encodes a snapshot. WP-0 skeleton: refuses.
pub fn encode(s: &SavedState, p: &EngineParams, o: &EncodeOptions) -> Result<Encoded, ProtoError> {
    let _ = (s, p, o);
    Err(ProtoError::Unsupported("snapshot encoder (WP-PROTO)"))
}

/// Decodes and validates a snapshot under `l`. WP-0 skeleton: refuses.
pub fn decode(b: &[u8], l: &Limits) -> Result<Decoded, ProtoError> {
    let _ = (b, l);
    Err(ProtoError::Unsupported("snapshot decoder (WP-PROTO)"))
}

/// Encodes a history page. WP-0 skeleton: refuses.
pub fn encode_page(p: &SavedHistoryPage) -> Result<Vec<u8>, ProtoError> {
    let _ = p;
    Err(ProtoError::Unsupported("history page encoder (WP-PROTO)"))
}

/// Decodes a history page under `l`. WP-0 skeleton: refuses.
pub fn decode_page(b: &[u8], l: &Limits) -> Result<SavedHistoryPage, ProtoError> {
    let _ = (b, l);
    Err(ProtoError::Unsupported("history page decoder (WP-PROTO)"))
}

/// SHA-256 of a blob (complete).
#[must_use]
pub fn blob_ref(bytes: &[u8]) -> BlobRef {
    use sha2::Digest;
    BlobRef {
        sha256: sha2::Sha256::digest(bytes).into(),
        len: bytes.len() as u64,
    }
}
