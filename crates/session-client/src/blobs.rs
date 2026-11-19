//! Image blobs (spec 6.7; WP-MIRROR): the per-process cache and the
//! per-connection fetcher.
//!
//! Snapshots never inline pixels: they list each image's pixel data as a
//! blob reference `{sha256, len}`, and the bytes arrive as `BlobChunk`s on
//! the bulk lane, pushed by the daemon for images with visible placements
//! and on request for the others.
//!
//! - [`BlobCache`]: content-addressed by SHA-256, 256 MiB by default, least
//!   recently used out first, shared by the connections of a process and
//!   kept across reconnects, so a reattach transfers no image twice.
//! - [`BlobFetcher`]: one per connection. It reassembles chunks, checks
//!   every one against what was asked for (the daemon is untrusted: spec
//!   6.13 "Blob: ≤ engine per-image cap; ≤ 64 MiB outstanding; refuse,
//!   image stays a placeholder"), verifies the hash of a complete blob and
//!   decides which blobs to request, within the outstanding budget and the
//!   request rate.
//! - [`VerifiedBlob`]: bytes whose SHA-256 was computed here; only such
//!   bytes reach a mirror's engine.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crabitty_session_proto::snapshot::BlobRef;
use crabitty_session_proto::{BLOB_CHUNK_MAX, Limits};

/// Default capacity (spec 6.7).
pub const DEFAULT_CAPACITY: u64 = 256 << 20;

/// How long a fetcher waits for a blob the daemon may push on its own
/// (images with visible placements, spec 6.7) before it requests it (our
/// choice: pushes start right after the snapshot, so a second covers a
/// slow link without delaying requested blobs much).
pub const PUSH_GRACE: Duration = Duration::from_secs(1);

/// SHA-256 of `bytes`.
#[must_use]
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).into()
}

/// Bytes whose SHA-256 this process computed. The only way to give a
/// mirror image data ([`crate::Mirror::provide_verified`]).
#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedBlob {
    sha256: [u8; 32],
    bytes: Arc<[u8]>,
}

impl std::fmt::Debug for VerifiedBlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedBlob")
            .field("sha256", &hex(&self.sha256))
            .field("len", &self.bytes.len())
            .finish()
    }
}

impl VerifiedBlob {
    /// Hashes `bytes`.
    #[must_use]
    pub fn new(bytes: Arc<[u8]>) -> Self {
        Self {
            sha256: sha256(&bytes),
            bytes,
        }
    }

    /// `bytes` if their SHA-256 is `expected`.
    #[must_use]
    pub fn check(expected: &[u8; 32], bytes: Arc<[u8]>) -> Option<Self> {
        let v = Self::new(bytes);
        (v.sha256 == *expected).then_some(v)
    }

    /// The hash.
    #[must_use]
    pub fn sha256(&self) -> &[u8; 32] {
        &self.sha256
    }

    /// The bytes.
    #[must_use]
    pub fn bytes(&self) -> &Arc<[u8]> {
        &self.bytes
    }

    /// Length in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    /// Whether the blob is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Its reference.
    #[must_use]
    pub fn blob_ref(&self) -> BlobRef {
        BlobRef {
            sha256: self.sha256,
            len: self.len(),
        }
    }
}

fn hex(b: &[u8]) -> String {
    use std::fmt::Write;
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

// ------------------------------------------------------------------ cache

#[derive(Debug, Default)]
struct CacheInner {
    map: HashMap<[u8; 32], (Arc<[u8]>, u64)>,
    /// Use tick → hash, oldest first.
    order: BTreeMap<u64, [u8; 32]>,
    bytes: u64,
    tick: u64,
}

impl CacheInner {
    fn touch(&mut self, sha: &[u8; 32]) -> Option<Arc<[u8]>> {
        self.tick += 1;
        let tick = self.tick;
        let (bytes, t) = self.map.get_mut(sha)?;
        self.order.remove(t);
        *t = tick;
        self.order.insert(tick, *sha);
        Some(bytes.clone())
    }
}

/// The cache: least recently used first out, bounded by bytes.
#[derive(Debug)]
pub struct BlobCache {
    capacity: u64,
    inner: Mutex<CacheInner>,
}

impl Default for BlobCache {
    fn default() -> Self {
        Self::new(DEFAULT_CAPACITY)
    }
}

impl BlobCache {
    /// A cache of `capacity` bytes.
    #[must_use]
    pub fn new(capacity: u64) -> Self {
        Self {
            capacity,
            inner: Mutex::new(CacheInner::default()),
        }
    }

    /// The process's cache ([`DEFAULT_CAPACITY`]), shared by its
    /// connections and kept across reconnects.
    #[must_use]
    pub fn shared() -> Arc<Self> {
        static SHARED: OnceLock<Arc<BlobCache>> = OnceLock::new();
        SHARED.get_or_init(|| Arc::new(Self::default())).clone()
    }

    fn lock(&self) -> MutexGuard<'_, CacheInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Capacity in bytes.
    #[must_use]
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Bytes held.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.lock().bytes
    }

    /// Blobs held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().map.len()
    }

    /// Whether the cache holds nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().map.is_empty()
    }

    /// The blob with this hash, if cached (it becomes the most recently
    /// used).
    #[must_use]
    pub fn get(&self, sha256: &[u8; 32]) -> Option<Arc<[u8]>> {
        self.lock().touch(sha256)
    }

    /// The blob with this hash as a [`VerifiedBlob`] (it was verified when
    /// it was stored).
    #[must_use]
    pub fn get_verified(&self, sha256: &[u8; 32]) -> Option<VerifiedBlob> {
        self.get(sha256).map(|bytes| VerifiedBlob {
            sha256: *sha256,
            bytes,
        })
    }

    /// Stores a blob after checking its hash; returns `false` when the
    /// bytes do not match. A blob larger than the whole capacity is not
    /// kept (but matches).
    pub fn put(&self, sha256: &[u8; 32], bytes: Arc<[u8]>) -> bool {
        match VerifiedBlob::check(sha256, bytes) {
            Some(v) => {
                self.insert(&v);
                true
            }
            None => false,
        }
    }

    /// Stores a verified blob, evicting the least recently used ones to
    /// make room. A blob larger than the capacity is not kept.
    pub fn insert(&self, blob: &VerifiedBlob) {
        let len = blob.len();
        if len > self.capacity {
            return;
        }
        let mut c = self.lock();
        if c.touch(&blob.sha256).is_some() {
            return;
        }
        while c.bytes + len > self.capacity {
            let Some((_, oldest)) = c.order.pop_first() else {
                break;
            };
            if let Some((b, _)) = c.map.remove(&oldest) {
                c.bytes -= b.len() as u64;
            }
        }
        c.tick += 1;
        let tick = c.tick;
        c.order.insert(tick, blob.sha256);
        c.map.insert(blob.sha256, (blob.bytes.clone(), tick));
        c.bytes += len;
    }
}

// ------------------------------------------------------------------ fetcher

/// Why a fetcher refused a chunk (the image stays a placeholder; spec
/// 6.13). Each is counted; none closes the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlobRefusal {
    /// No mirror of this connection wants this hash.
    Unsolicited,
    /// `total` is not the length the snapshot announced, or a chunk runs
    /// past it.
    Length,
    /// Empty, larger than `BLOB_CHUNK_MAX`, or not at the next offset.
    Chunk,
    /// The blob is over the per-blob cap.
    OverCap,
    /// Starting it would exceed the outstanding budget (it is requested
    /// again once the budget allows).
    Outstanding,
    /// The complete bytes do not hash to the announced SHA-256.
    Hash,
}

#[derive(Debug)]
struct Want {
    len: u64,
    since: Instant,
    /// Counted in `outstanding` (requested, or a push being assembled).
    counted: bool,
    requested: bool,
    /// Bytes received so far.
    buf: Option<Vec<u8>>,
}

/// One connection's blob transfers.
#[derive(Debug)]
pub struct BlobFetcher {
    blob_cap: u64,
    outstanding_cap: u64,
    per_s: u32,
    wants: HashMap<[u8; 32], Want>,
    outstanding: u64,
    recent: VecDeque<Instant>,
    refused: u64,
}

impl BlobFetcher {
    /// A fetcher under `limits` (`blob_bytes`, `blob_outstanding`,
    /// `blob_per_s`).
    #[must_use]
    pub fn new(limits: &Limits) -> Self {
        Self {
            blob_cap: limits.blob_bytes,
            outstanding_cap: limits.blob_outstanding,
            per_s: limits.blob_per_s.max(1),
            wants: HashMap::new(),
            outstanding: 0,
            recent: VecDeque::new(),
            refused: 0,
        }
    }

    /// Registers a blob a mirror waits for (from
    /// [`crate::Mirror::wanted_blobs`]); chunks of it are accepted from now
    /// on, pushed or requested. `cap` is the mirror engine's per-image cap
    /// for it. Returns `false` (and wants nothing) when the blob is over
    /// either cap or empty.
    pub fn want(&mut self, r: BlobRef, cap: u64, now: Instant) -> bool {
        if r.len == 0 || r.len > self.blob_cap.min(cap) || r.len > self.outstanding_cap {
            return false;
        }
        self.wants.entry(r.sha256).or_insert(Want {
            len: r.len,
            since: now,
            counted: false,
            requested: false,
            buf: None,
        });
        true
    }

    /// Forgets a blob nobody waits for any more.
    pub fn forget(&mut self, sha256: &[u8; 32]) {
        if let Some(w) = self.wants.remove(sha256)
            && w.counted
        {
            self.outstanding -= w.len;
        }
    }

    /// Forgets every wanted blob for which `keep` is false (blobs no
    /// mirror waits for any more: a snapshot replaced them, a pane went).
    /// Keeps a hostile daemon from growing the wants with snapshot after
    /// snapshot of new blob references.
    pub fn retain(&mut self, keep: impl Fn(&[u8; 32]) -> bool) {
        let gone: Vec<[u8; 32]> = self.wants.keys().filter(|h| !keep(h)).copied().collect();
        for h in gone {
            self.forget(&h);
        }
    }

    /// Hashes wanted now.
    #[must_use]
    pub fn wanted(&self) -> usize {
        self.wants.len()
    }

    /// Whether a blob is wanted.
    #[must_use]
    pub fn is_wanted(&self, sha256: &[u8; 32]) -> bool {
        self.wants.contains_key(sha256)
    }

    /// Blob bytes requested or being received and not yet complete.
    #[must_use]
    pub fn outstanding(&self) -> u64 {
        self.outstanding
    }

    /// Chunks refused so far.
    #[must_use]
    pub fn refused(&self) -> u64 {
        self.refused
    }

    /// The hashes to send `BlobRequest` for now: wanted blobs not pushed
    /// within [`PUSH_GRACE`], not already requested or arriving, while the
    /// outstanding bytes stay within the budget and the requests within
    /// `blob_per_s` per second.
    pub fn requests(&mut self, now: Instant) -> Vec<[u8; 32]> {
        while self
            .recent
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= Duration::from_secs(1))
        {
            self.recent.pop_front();
        }
        let mut due: Vec<(Instant, [u8; 32])> = self
            .wants
            .iter()
            .filter(|(_, w)| {
                !w.requested && !w.counted && now.saturating_duration_since(w.since) >= PUSH_GRACE
            })
            .map(|(h, w)| (w.since, *h))
            .collect();
        due.sort();
        let mut out = Vec::new();
        for (_, h) in due {
            if self.recent.len() >= self.per_s as usize {
                break;
            }
            let Some(w) = self.wants.get_mut(&h) else {
                continue;
            };
            if self.outstanding + w.len > self.outstanding_cap {
                continue;
            }
            self.outstanding += w.len;
            w.counted = true;
            w.requested = true;
            self.recent.push_back(now);
            out.push(h);
        }
        out
    }

    /// A `BlobChunk` arrived. `Ok(Some(blob))` when it completed a blob
    /// whose hash matched; `Ok(None)` when more chunks are needed.
    ///
    /// # Errors
    /// [`BlobRefusal`]; the chunk is dropped. A blob whose length, chunks
    /// or hash are wrong is forgotten (its image stays a placeholder); one
    /// refused for the outstanding budget stays wanted.
    pub fn chunk(
        &mut self,
        hash: &[u8; 32],
        offset: u64,
        total: u64,
        bytes: &[u8],
    ) -> Result<Option<VerifiedBlob>, BlobRefusal> {
        let r = self.chunk_inner(hash, offset, total, bytes);
        if r.is_err() {
            self.refused += 1;
        }
        r
    }

    fn chunk_inner(
        &mut self,
        hash: &[u8; 32],
        offset: u64,
        total: u64,
        bytes: &[u8],
    ) -> Result<Option<VerifiedBlob>, BlobRefusal> {
        let Some(w) = self.wants.get(hash) else {
            return Err(BlobRefusal::Unsolicited);
        };
        let failure = if total > self.blob_cap {
            Some(BlobRefusal::OverCap)
        } else if total != w.len
            || offset
                .checked_add(bytes.len() as u64)
                .is_none_or(|end| end > total)
        {
            Some(BlobRefusal::Length)
        } else if bytes.is_empty()
            || bytes.len() > BLOB_CHUNK_MAX
            || offset != w.buf.as_ref().map_or(0, |b| b.len() as u64)
        {
            Some(BlobRefusal::Chunk)
        } else {
            None
        };
        if let Some(f) = failure {
            // A transfer under way that goes wrong is abandoned; a stray
            // chunk of a blob not being received changes nothing.
            if w.buf.is_some() || f != BlobRefusal::Chunk {
                self.forget(hash);
            }
            return Err(f);
        }
        let len = w.len;
        if !w.counted {
            // A push: it starts using the budget now.
            if self.outstanding + len > self.outstanding_cap {
                return Err(BlobRefusal::Outstanding);
            }
            self.outstanding += len;
        }
        let w = self.wants.get_mut(hash).expect("checked above");
        w.counted = true;
        // `len` ≤ the blob cap, which the caller sized to memory it accepts.
        let buf = w
            .buf
            .get_or_insert_with(|| Vec::with_capacity(usize::try_from(len).unwrap_or(0)));
        buf.extend_from_slice(bytes);
        if (buf.len() as u64) < len {
            return Ok(None);
        }
        let done: Arc<[u8]> = w.buf.take().map(Arc::from).unwrap_or_default();
        self.forget(hash);
        VerifiedBlob::check(hash, done)
            .map(Some)
            .ok_or(BlobRefusal::Hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(bytes: &[u8]) -> BlobRef {
        BlobRef {
            sha256: sha256(bytes),
            len: bytes.len() as u64,
        }
    }

    #[test]
    fn verified_blobs_check_their_hash() {
        let b: Arc<[u8]> = Arc::from(&b"pixels"[..]);
        let v = VerifiedBlob::new(b.clone());
        assert_eq!(v.blob_ref(), r(b"pixels"));
        assert!(VerifiedBlob::check(v.sha256(), b.clone()).is_some());
        assert!(VerifiedBlob::check(&[0; 32], b).is_none());
        assert!(format!("{v:?}").contains("len: 6"));
    }

    #[test]
    fn requests_wait_for_pushes_and_respect_the_budget_and_rate() {
        let limits = Limits {
            blob_outstanding: 100,
            blob_per_s: 2,
            ..Limits::default()
        };
        let mut f = BlobFetcher::new(&limits);
        let t0 = Instant::now();
        let blobs: Vec<Vec<u8>> = (0..4u8).map(|i| vec![i; 40]).collect();
        for b in &blobs {
            assert!(f.want(r(b), u64::MAX, t0));
        }
        assert!(!f.want(r(&[1; 101]), u64::MAX, t0), "over the budget");
        assert!(!f.want(r(&[1; 10]), 9, t0), "over the image cap");
        assert!(f.requests(t0).is_empty(), "pushes come first");
        let later = t0 + PUSH_GRACE;
        let first = f.requests(later);
        assert_eq!(first.len(), 2, "100 bytes hold two of 40");
        assert_eq!(f.outstanding(), 80);
        assert!(f.requests(later).is_empty());
        // One completes: room for one more, within the rate of the next second.
        let done = first[0];
        let b = blobs.iter().find(|b| sha256(b) == done).unwrap();
        assert!(f.chunk(&done, 0, 40, b).unwrap().is_some());
        assert_eq!(f.outstanding(), 40);
        assert!(f.requests(later).is_empty(), "two requests this second");
        assert_eq!(f.requests(later + Duration::from_secs(1)).len(), 1);
    }

    #[test]
    fn chunks_are_checked() {
        let limits = Limits {
            blob_outstanding: 1 << 20,
            ..Limits::default()
        };
        let mut f = BlobFetcher::new(&limits);
        let now = Instant::now();
        let data: Vec<u8> = (0..=255u8).cycle().take(BLOB_CHUNK_MAX + 10).collect();
        let h = sha256(&data);
        assert_eq!(
            f.chunk(&h, 0, data.len() as u64, &data[..10]),
            Err(BlobRefusal::Unsolicited)
        );
        assert!(f.want(r(&data), u64::MAX, now));
        let total = data.len() as u64;
        // Wrong total, a chunk past the end, out of order, oversize, empty.
        assert_eq!(
            f.chunk(&h, 0, total + 1, &data[..1]),
            Err(BlobRefusal::Length)
        );
        assert!(!f.is_wanted(&h), "a lying total abandons the blob");
        assert!(f.want(r(&data), u64::MAX, now));
        assert_eq!(f.chunk(&h, 5, total, &data[..1]), Err(BlobRefusal::Chunk));
        assert!(
            f.is_wanted(&h),
            "a stray chunk before the transfer is dropped"
        );
        assert_eq!(
            f.chunk(&h, 0, total, &data[..BLOB_CHUNK_MAX + 1]),
            Err(BlobRefusal::Chunk)
        );
        assert_eq!(f.chunk(&h, 0, total, &[]), Err(BlobRefusal::Chunk));
        assert_eq!(f.chunk(&h, 0, total, &data[..BLOB_CHUNK_MAX]), Ok(None));
        assert_eq!(f.outstanding(), total, "a push counts once it starts");
        assert_eq!(
            f.chunk(&h, total - 1, total, &data[data.len() - 1..]),
            Err(BlobRefusal::Chunk)
        );
        assert!(!f.is_wanted(&h), "a gap abandons the transfer");
        assert_eq!(f.outstanding(), 0);
        // In order: complete and verified.
        assert!(f.want(r(&data), u64::MAX, now));
        assert_eq!(f.chunk(&h, 0, total, &data[..BLOB_CHUNK_MAX]), Ok(None));
        let v = f
            .chunk(&h, BLOB_CHUNK_MAX as u64, total, &data[BLOB_CHUNK_MAX..])
            .unwrap()
            .unwrap();
        assert_eq!(&v.bytes()[..], &data[..]);
        assert_eq!(f.outstanding(), 0);
        // Wrong bytes for the hash.
        let mut bad = data.clone();
        bad[3] ^= 1;
        assert!(f.want(r(&data), u64::MAX, now));
        assert_eq!(f.chunk(&h, 0, total, &bad[..BLOB_CHUNK_MAX]), Ok(None));
        assert_eq!(
            f.chunk(&h, BLOB_CHUNK_MAX as u64, total, &bad[BLOB_CHUNK_MAX..]),
            Err(BlobRefusal::Hash)
        );
        assert!(!f.is_wanted(&h));
        assert_eq!(f.refused(), 7);
    }

    #[test]
    fn a_push_over_the_budget_waits_to_be_requested() {
        let limits = Limits {
            blob_outstanding: 50,
            ..Limits::default()
        };
        let mut f = BlobFetcher::new(&limits);
        let now = Instant::now();
        let (a, b) = (vec![1u8; 40], vec![2u8; 40]);
        assert!(f.want(r(&a), u64::MAX, now));
        assert!(f.want(r(&b), u64::MAX, now));
        assert_eq!(f.chunk(&sha256(&a), 0, 40, &a[..20]), Ok(None));
        assert_eq!(
            f.chunk(&sha256(&b), 0, 40, &b[..20]),
            Err(BlobRefusal::Outstanding)
        );
        assert!(f.is_wanted(&sha256(&b)));
        assert!(f.chunk(&sha256(&a), 20, 40, &a[20..]).unwrap().is_some());
        assert_eq!(f.requests(now + PUSH_GRACE), vec![sha256(&b)]);
        assert!(f.chunk(&sha256(&b), 0, 40, &b).unwrap().is_some());
    }

    #[test]
    fn the_cache_is_lru_by_bytes_and_checks_hashes() {
        let c = BlobCache::new(100);
        let blob = |i: u8, n: usize| -> Arc<[u8]> { Arc::from(vec![i; n]) };
        let (a, b, d) = (blob(1, 40), blob(2, 40), blob(3, 40));
        assert!(c.put(&sha256(&a), a.clone()));
        assert!(c.put(&sha256(&b), b.clone()));
        assert!(!c.put(&sha256(&a), d.clone()), "hash mismatch refused");
        assert_eq!((c.len(), c.bytes()), (2, 80));
        // Touch a: b is now the least recently used.
        assert_eq!(c.get(&sha256(&a)).as_deref(), Some(&a[..]));
        assert!(c.put(&sha256(&d), d.clone()));
        assert!(c.get(&sha256(&b)).is_none());
        assert!(c.get(&sha256(&a)).is_some());
        assert!(c.get_verified(&sha256(&d)).is_some());
        assert_eq!(c.bytes(), 80);
        // Larger than the whole cache: matches, but is not kept.
        let big = blob(4, 101);
        assert!(c.put(&sha256(&big), big.clone()));
        assert!(c.get(&sha256(&big)).is_none());
        assert_eq!(c.bytes(), 80);
        // Storing twice keeps one copy.
        assert!(c.put(&sha256(&a), a));
        assert_eq!((c.len(), c.bytes()), (2, 80));
        assert_eq!(BlobCache::default().capacity(), DEFAULT_CAPACITY);
        assert!(Arc::ptr_eq(&BlobCache::shared(), &BlobCache::shared()));
    }
}
