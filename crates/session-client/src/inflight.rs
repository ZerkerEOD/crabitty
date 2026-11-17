//! Blob reassembly on a connection (spec 6.7, 6.13: a blob at most the
//! per-image cap, at most 64 MiB outstanding per connection; "refuse, the
//! image stays a placeholder"). Chunks of a blob arrive in order on the
//! bulk lane; the finished bytes go to the [`crate::BlobCache`], which
//! checks the hash, and then to the mirrors.

use std::collections::{BTreeMap, BTreeSet};

/// Hashes remembered as refused (their later chunks are dropped quietly).
const REFUSED_MEMORY: usize = 1024;

#[derive(Debug)]
struct Partial {
    total: u64,
    data: Vec<u8>,
}

/// What a chunk did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Chunk {
    /// Stored; more to come.
    More,
    /// The blob is complete.
    Done(Vec<u8>),
    /// Refused (the blob is dropped).
    Refused,
    /// A chunk of a blob refused earlier.
    Ignored,
}

/// Blobs being received on one connection.
#[derive(Debug)]
pub(crate) struct Inflight {
    blobs: BTreeMap<[u8; 32], Partial>,
    refused: BTreeSet<[u8; 32]>,
    outstanding: u64,
    cap_outstanding: u64,
    cap_blob: u64,
}

impl Inflight {
    pub(crate) fn new(cap_outstanding: u64, cap_blob: u64) -> Self {
        Self {
            blobs: BTreeMap::new(),
            refused: BTreeSet::new(),
            outstanding: 0,
            cap_outstanding,
            cap_blob,
        }
    }

    /// Bytes of blobs started and not finished.
    #[cfg(test)]
    pub(crate) fn outstanding(&self) -> u64 {
        self.outstanding
    }

    fn refuse(&mut self, hash: [u8; 32]) -> Chunk {
        if let Some(p) = self.blobs.remove(&hash) {
            self.outstanding -= p.total;
        }
        if self.refused.len() >= REFUSED_MEMORY {
            self.refused.clear();
        }
        self.refused.insert(hash);
        Chunk::Refused
    }

    /// One `BlobChunk` (the decoder has checked `offset + len <= total`
    /// and `total` against the protocol's blob cap).
    pub(crate) fn chunk(&mut self, hash: [u8; 32], offset: u64, total: u64, bytes: &[u8]) -> Chunk {
        if !self.blobs.contains_key(&hash) {
            if offset == 0 && self.refused.remove(&hash) {
                // A new transfer of a blob refused before (requested again).
            } else if self.refused.contains(&hash) {
                return Chunk::Ignored;
            }
            if offset != 0
                || total > self.cap_blob
                || self.outstanding.saturating_add(total) > self.cap_outstanding
            {
                return self.refuse(hash);
            }
            self.outstanding += total;
            self.blobs.insert(
                hash,
                Partial {
                    total,
                    // Grown as chunks arrive: `total` is the peer's claim.
                    data: Vec::new(),
                },
            );
        }
        let Some(p) = self.blobs.get_mut(&hash) else {
            return Chunk::Refused;
        };
        if p.total != total || p.data.len() as u64 != offset {
            return self.refuse(hash);
        }
        p.data.extend_from_slice(bytes);
        if p.data.len() as u64 == p.total {
            let p = self.blobs.remove(&hash).map_or_else(Vec::new, |p| p.data);
            self.outstanding -= total;
            Chunk::Done(p)
        } else {
            Chunk::More
        }
    }

    /// Drops every partial blob (a new connection).
    pub(crate) fn clear(&mut self) {
        self.blobs.clear();
        self.outstanding = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_order_chunks_complete_a_blob() {
        let mut f = Inflight::new(100, 50);
        assert_eq!(f.chunk([1; 32], 0, 4, b"ab"), Chunk::More);
        assert_eq!(f.outstanding(), 4);
        assert_eq!(f.chunk([1; 32], 2, 4, b"cd"), Chunk::Done(b"abcd".to_vec()));
        assert_eq!(f.outstanding(), 0);
    }

    #[test]
    fn caps_and_disorder_refuse() {
        let mut f = Inflight::new(100, 50);
        assert_eq!(f.chunk([1; 32], 0, 51, b"a"), Chunk::Refused);
        assert_eq!(f.chunk([1; 32], 1, 51, b"a"), Chunk::Ignored);
        assert_eq!(f.chunk([2; 32], 0, 50, b"a"), Chunk::More);
        assert_eq!(f.chunk([3; 32], 0, 50, b"a"), Chunk::More);
        // 100 outstanding: a third blob is over the connection's cap.
        assert_eq!(f.chunk([4; 32], 0, 1, b"a"), Chunk::Refused);
        // Out of order: refused and its bytes released.
        assert_eq!(f.chunk([2; 32], 5, 50, b"a"), Chunk::Refused);
        assert_eq!(f.outstanding(), 50);
        assert_eq!(f.chunk([5; 32], 3, 4, b"a"), Chunk::Refused);
        // A new transfer of a refused blob starts over.
        assert_eq!(f.chunk([2; 32], 0, 1, b"z"), Chunk::Done(b"z".to_vec()));
    }
}
