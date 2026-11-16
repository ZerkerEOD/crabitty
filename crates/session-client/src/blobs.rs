//! The image blob cache (spec 6.7; WP-MIRROR): content-addressed by
//! SHA-256, 256 MiB, least recently used first out, shared by the
//! connections of a process and kept across reconnects, so a reattach
//! transfers no image twice.
//!
//! WP-0 skeleton: holds nothing.

use std::sync::Arc;

/// Default capacity (spec 6.7).
pub const DEFAULT_CAPACITY: u64 = 256 << 20;

/// The cache.
#[derive(Debug, Default)]
pub struct BlobCache {
    _skeleton: (),
}

impl BlobCache {
    /// A cache of `capacity` bytes.
    #[must_use]
    pub fn new(capacity: u64) -> Self {
        let _ = capacity;
        Self::default()
    }

    /// The blob with this hash, if cached.
    ///
    /// WP-0 skeleton: never.
    #[must_use]
    pub fn get(&self, sha256: &[u8; 32]) -> Option<Arc<[u8]>> {
        let _ = sha256;
        None
    }

    /// Stores a blob after checking its hash; returns `false` when the
    /// bytes do not match.
    ///
    /// WP-0 skeleton: stores nothing; reports whether the hash matches.
    pub fn put(&self, sha256: &[u8; 32], bytes: Arc<[u8]>) -> bool {
        use sha2::Digest;
        let got: [u8; 32] = sha2::Sha256::digest(&bytes).into();
        got == *sha256
    }
}
