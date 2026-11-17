//! Blob sealing (spec 11.1): `0x01 ‖ nonce ‖ ChaCha20-Poly1305(blob key,
//! nonce, zstd(plaintext), aad = PROTOCOL_CONTEXT ‖ " sync v1" ‖ 0x00 ‖ ns
//! ‖ blob id ‖ version (u64 BE) ‖ epoch (u32 BE))`, the blob key
//! `HKDF-SHA256(K_sync, info = PROTOCOL_CONTEXT ‖ " sync blob v1" ‖ 0x00 ‖
//! blob id)`; decompression bounded by 1 MiB and 1:256. Stub (WP-SYNCC).

use crate::{SyncError, SyncKey};

/// Seals one blob version. Stub.
pub fn seal_blob(
    k: &SyncKey,
    id: &[u8; 16],
    version: u64,
    plaintext: &[u8],
) -> Result<Vec<u8>, SyncError> {
    let _ = (k, id, version, plaintext);
    Err(SyncError::NotBuilt)
}

/// Opens one blob version. Stub.
pub fn open_blob(
    k: &SyncKey,
    id: &[u8; 16],
    version: u64,
    sealed: &[u8],
) -> Result<Vec<u8>, SyncError> {
    let _ = (k, id, version, sealed);
    Err(SyncError::NotBuilt)
}
