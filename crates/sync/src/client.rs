//! The sync server client (spec 11.4): signed requests in the Phase 5
//! relay's format with the device key, the sync grant header, CAS by
//! version, the mailbox. Stub (WP-SYNCC).

use std::sync::Arc;

use hermitty_crypto::KeySigner;
use hermitty_grant::{Grant, ServiceUrl};
use hermitty_relay_client::{Exchange, Sequencer};

use crate::SyncError;

/// One blob as `GET /v1/ns/{ns}/blobs` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobInfo {
    /// Blob id.
    pub id: [u8; 16],
    /// Version.
    pub version: u64,
    /// Ciphertext size.
    pub size: u64,
    /// SHA-256 of the ciphertext.
    pub sha256: [u8; 32],
}

/// A client of one sync service for one device.
pub struct SyncClient {
    _exchange: Arc<dyn Exchange>,
    _url: ServiceUrl,
    _device: Arc<dyn KeySigner>,
    _grant: Option<Grant>,
    _seq: Arc<Sequencer>,
}

impl SyncClient {
    /// A client.
    #[must_use]
    pub fn new(
        exchange: Arc<dyn Exchange>,
        url: ServiceUrl,
        device: Arc<dyn KeySigner>,
        grant: Option<Grant>,
        seq: Arc<Sequencer>,
    ) -> Self {
        Self {
            _exchange: exchange,
            _url: url,
            _device: device,
            _grant: grant,
            _seq: seq,
        }
    }

    /// `GET /v1/ns/{ns}/blobs`. Stub.
    pub fn list(&self, ns: &[u8; 16]) -> Result<Vec<BlobInfo>, SyncError> {
        let _ = ns;
        Err(SyncError::NotBuilt)
    }

    /// `GET /v1/ns/{ns}/blobs/{id}`: the sealed blob and its version. Stub.
    pub fn get(&self, ns: &[u8; 16], id: &[u8; 16]) -> Result<(Vec<u8>, u64), SyncError> {
        let _ = (ns, id);
        Err(SyncError::NotBuilt)
    }

    /// `PUT` with `If-Version: cas` (0 creates). Stub.
    pub fn put(
        &self,
        ns: &[u8; 16],
        id: &[u8; 16],
        cas: u64,
        sealed: &[u8],
    ) -> Result<(), SyncError> {
        let _ = (ns, id, cas, sealed);
        Err(SyncError::NotBuilt)
    }

    /// `DELETE` with `If-Version`. Stub.
    pub fn delete(&self, ns: &[u8; 16], id: &[u8; 16], cas: u64) -> Result<(), SyncError> {
        let _ = (ns, id, cas);
        Err(SyncError::NotBuilt)
    }

    /// `PUT /v1/ns/0…0/mailbox/{id}` (at most 512 bytes, 11.3). Stub.
    pub fn mailbox_put(&self, id: &[u8; 16], wrap: &[u8]) -> Result<(), SyncError> {
        let _ = (id, wrap);
        Err(SyncError::NotBuilt)
    }

    /// `GET` (which deletes) of a mailbox entry. Stub.
    pub fn mailbox_take(&self, id: &[u8; 16]) -> Result<Option<Vec<u8>>, SyncError> {
        let _ = id;
        Err(SyncError::NotBuilt)
    }

    /// `DELETE` of a mailbox entry. Stub.
    pub fn mailbox_delete(&self, id: &[u8; 16]) -> Result<(), SyncError> {
        let _ = id;
        Err(SyncError::NotBuilt)
    }
}
