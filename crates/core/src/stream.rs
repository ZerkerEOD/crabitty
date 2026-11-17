//! A pane's output ring of records (`docs/specs/remote-sessions.md` 6.5,
//! 6.9; WP-PANE).
//!
//! The daemon appends every engine change of a streamed pane as a record
//! (`hermitty_session_proto::records`) to the pane's ring inside the same
//! terminal-lock hold in which it changes the engine, so a snapshot taken
//! under the lock names the exact `seq` it reflects. Connection schedulers
//! read from the ring within their credits; a client whose position was
//! overwritten skips to a fresh snapshot.
//!
//! Positions (`seq`) are byte offsets in the pane's record stream, counting
//! each record's tag and length bytes (spec 6.5), from 0 at the pane's
//! start. The ring holds whole records only: when a new record does not
//! fit, the oldest records are dropped first (never part of one), so every
//! position a reader is given is a record boundary. Appending never waits
//! for a reader (spec 6.9: the program never waits for a client).
//!
//! Lock order: the pane's terminal lock, then the ring's own lock. Readers
//! take only the ring's lock, and only briefly (one copy of at most the
//! bytes they asked for).

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};

use hermitty_session_proto::records::{self, DATA_MAX, Record};

/// Default ring size per pane (spec 4.5).
pub const DEFAULT_RING_BYTES: usize = 4 << 20;

/// Largest ring size per pane (spec 4.5 hard maximum).
pub const MAX_RING_BYTES: usize = 64 << 20;

/// Smallest ring size: one `Data` record of the largest size, so the
/// newest record always fits (our choice; a smaller configuration is
/// raised to this).
pub const MIN_RING_BYTES: usize = DATA_MAX + 5;

/// The streamed pane appends a `Digest` record after this many bytes of
/// `Data` since the last `Digest` (spec 6.6: undetected divergence stays
/// bounded).
pub const DIGEST_EVERY: usize = 1 << 20;

/// How large a pane's ring is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingConfig {
    /// Bytes kept (the newest records), at most [`MAX_RING_BYTES`].
    pub bytes: usize,
}

impl Default for RingConfig {
    fn default() -> Self {
        Self {
            bytes: DEFAULT_RING_BYTES,
        }
    }
}

/// The bytes a reader asked for are no longer in the ring (spec 6.9 skip).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overwritten {
    /// The oldest position still held.
    pub oldest: u64,
}

impl std::fmt::Display for Overwritten {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "records before {} were overwritten", self.oldest)
    }
}

impl std::error::Error for Overwritten {}

/// The ring's contents.
#[derive(Debug, Default)]
struct Ring {
    /// The encoded records held, oldest first; `bytes[0]` is at `oldest`.
    bytes: VecDeque<u8>,
    /// The position of each record held, ascending.
    starts: VecDeque<u64>,
    /// Position of the oldest byte held.
    oldest: u64,
    /// Position after the newest record.
    head: u64,
    /// `Data` bytes appended since the last `Digest`.
    since_digest: usize,
    /// Encoding scratch for the small records.
    scratch: Vec<u8>,
}

/// A pane's ring of records and its head position.
#[derive(Debug)]
pub struct StreamTap {
    config: RingConfig,
    ring: Mutex<Ring>,
}

impl StreamTap {
    /// An empty ring at position 0. The size is clamped to
    /// [`MIN_RING_BYTES`]..=[`MAX_RING_BYTES`].
    #[must_use]
    pub fn new(config: RingConfig) -> Self {
        Self {
            config: RingConfig {
                bytes: config.bytes.clamp(MIN_RING_BYTES, MAX_RING_BYTES),
            },
            ring: Mutex::new(Ring::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Ring> {
        self.ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The ring's configuration (as clamped).
    #[must_use]
    pub fn config(&self) -> RingConfig {
        self.config
    }

    /// The position after the newest record.
    #[must_use]
    pub fn head(&self) -> u64 {
        self.lock().head
    }

    /// The oldest position still held (equal to [`head`](Self::head) when
    /// the ring is empty).
    #[must_use]
    pub fn oldest(&self) -> u64 {
        self.lock().oldest
    }

    /// Whole records from `seq` on, at most `max` bytes (at least one
    /// record when any is available, even if larger than `max`). `seq`
    /// equal to the head reads empty. A position older than the oldest
    /// held, newer than the head, or not at a record boundary is
    /// [`Overwritten`]: the reader resynchronises from a fresh snapshot.
    pub fn read_from(&self, seq: u64, max: usize) -> Result<Vec<u8>, Overwritten> {
        let r = self.lock();
        let err = Overwritten { oldest: r.oldest };
        if seq == r.head {
            return Ok(Vec::new());
        }
        if seq < r.oldest || seq > r.head {
            return Err(err);
        }
        let Ok(i) = r.starts.binary_search(&seq) else {
            return Err(err);
        };
        // The first record always; then more while they fit in `max`.
        let mut end = r.starts.get(i + 1).copied().unwrap_or(r.head);
        for &next_end in r.starts.iter().skip(i + 2).chain(std::iter::once(&r.head)) {
            if next_end - seq > max as u64 {
                break;
            }
            end = next_end;
        }
        let from = usize::try_from(seq - r.oldest).unwrap_or(usize::MAX);
        let to = usize::try_from(end - r.oldest).unwrap_or(usize::MAX);
        Ok(copy_range(&r.bytes, from, to))
    }

    /// Appends one record (callers hold the pane's terminal lock, so the
    /// record sits at the exact position of the engine change it
    /// describes). A `Data` record longer than [`DATA_MAX`] is appended as
    /// several; an empty one appends nothing.
    pub(crate) fn append(&self, record: &Record<'_>) {
        let mut r = self.lock();
        match *record {
            Record::Data(bytes) => {
                for chunk in bytes.chunks(DATA_MAX) {
                    let len = 5 + chunk.len();
                    r.make_room(len, self.config.bytes);
                    let at = r.head;
                    r.starts.push_back(at);
                    r.bytes.push_back(records::TAG_DATA);
                    // `chunk.len()` ≤ DATA_MAX, so the cast is exact.
                    r.bytes.extend((chunk.len() as u32).to_le_bytes());
                    r.bytes.extend(chunk);
                    r.head += len as u64;
                    r.since_digest = r.since_digest.saturating_add(chunk.len());
                }
            }
            _ => {
                let mut scratch = std::mem::take(&mut r.scratch);
                scratch.clear();
                records::append(&mut scratch, record);
                r.make_room(scratch.len(), self.config.bytes);
                let at = r.head;
                r.starts.push_back(at);
                r.bytes.extend(&scratch);
                r.head += scratch.len() as u64;
                if matches!(record, Record::Digest(_)) {
                    r.since_digest = 0;
                }
                r.scratch = scratch;
            }
        }
    }

    /// Whether [`DIGEST_EVERY`] bytes of `Data` were appended since the
    /// last `Digest`.
    pub(crate) fn digest_due(&self) -> bool {
        self.lock().since_digest >= DIGEST_EVERY
    }
}

impl Ring {
    /// Drops the oldest whole records until `len` more bytes fit in `cap`
    /// (before appending, so the buffer never grows past `cap`).
    fn make_room(&mut self, len: usize, cap: usize) {
        while self.bytes.len() + len > cap {
            let Some(_) = self.starts.pop_front() else {
                break;
            };
            let next = self.starts.front().copied().unwrap_or(self.head);
            let n = usize::try_from(next - self.oldest).unwrap_or(usize::MAX);
            self.bytes.drain(..n.min(self.bytes.len()));
            self.oldest = next;
        }
    }
}

/// `d[from..to]` as one vector.
fn copy_range(d: &VecDeque<u8>, from: usize, to: usize) -> Vec<u8> {
    let (a, b) = d.as_slices();
    let mut out = Vec::with_capacity(to - from);
    if from < a.len() {
        out.extend_from_slice(&a[from..to.min(a.len())]);
    }
    if to > a.len() {
        out.extend_from_slice(&b[from.saturating_sub(a.len())..to - a.len()]);
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The records of a buffer (the codec's reader is not linked into the
    /// core): `(offset, tag, payload)`.
    pub(crate) fn split(buf: &[u8]) -> Vec<(usize, u8, Vec<u8>)> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < buf.len() {
            let tag = buf[i];
            let len = match tag {
                records::TAG_DATA => {
                    let l = u32::from_le_bytes(buf[i + 1..i + 5].try_into().unwrap()) as usize;
                    out.push((i, tag, buf[i + 5..i + 5 + l].to_vec()));
                    i += 5 + l;
                    continue;
                }
                records::TAG_RESIZED | records::TAG_DIGEST => 8,
                records::TAG_IMAGE_UPLOAD_ABORTED => 0,
                t => panic!("unknown tag {t}"),
            };
            out.push((i, tag, buf[i + 1..i + 1 + len].to_vec()));
            i += 1 + len;
        }
        out
    }

    #[test]
    fn positions_count_tag_and_length_bytes() {
        let tap = StreamTap::new(RingConfig::default());
        assert_eq!((tap.head(), tap.oldest()), (0, 0));
        assert_eq!(tap.read_from(0, 100), Ok(Vec::new()));
        tap.append(&Record::Data(b"abc"));
        assert_eq!(tap.head(), 8);
        tap.append(&Record::Digest(7));
        assert_eq!(tap.head(), 17);
        tap.append(&Record::ImageUploadAborted);
        tap.append(&Record::Resized {
            cols: 80,
            rows: 24,
            cell_w: 9,
            cell_h: 18,
        });
        assert_eq!(tap.head(), 27);
        tap.append(&Record::Data(&[]));
        assert_eq!(tap.head(), 27);

        // The same bytes `records::append` produces.
        let mut want = Vec::new();
        records::append(&mut want, &Record::Data(b"abc"));
        records::append(&mut want, &Record::Digest(7));
        records::append(&mut want, &Record::ImageUploadAborted);
        records::append(
            &mut want,
            &Record::Resized {
                cols: 80,
                rows: 24,
                cell_w: 9,
                cell_h: 18,
            },
        );
        assert_eq!(tap.read_from(0, usize::MAX).unwrap(), want);
        assert_eq!(tap.read_from(8, usize::MAX).unwrap(), want[8..]);
        assert_eq!(tap.read_from(27, 1), Ok(Vec::new()));
    }

    #[test]
    fn reads_return_whole_records_within_max() {
        let tap = StreamTap::new(RingConfig::default());
        for _ in 0..4 {
            tap.append(&Record::Data(b"0123456789")); // 15 bytes each
        }
        // At least one record, even when larger than `max`.
        assert_eq!(tap.read_from(0, 1).unwrap().len(), 15);
        assert_eq!(tap.read_from(0, 29).unwrap().len(), 15);
        assert_eq!(tap.read_from(0, 30).unwrap().len(), 30);
        assert_eq!(tap.read_from(15, 1000).unwrap().len(), 45);
        // Not a boundary, beyond the head: resynchronise.
        assert_eq!(tap.read_from(3, 10), Err(Overwritten { oldest: 0 }));
        assert_eq!(tap.read_from(61, 10), Err(Overwritten { oldest: 0 }));
    }

    #[test]
    fn long_data_is_split_into_records() {
        let tap = StreamTap::new(RingConfig::default());
        tap.append(&Record::Data(&vec![1u8; DATA_MAX + 3]));
        let recs = split(&tap.read_from(0, usize::MAX).unwrap());
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].2.len(), DATA_MAX);
        assert_eq!(recs[1], (DATA_MAX + 5, records::TAG_DATA, vec![1u8; 3]));
        assert_eq!(tap.read_from(0, 10).unwrap().len(), DATA_MAX + 5);
    }

    #[test]
    fn a_full_ring_drops_whole_records_and_never_waits() {
        let tap = StreamTap::new(RingConfig { bytes: 1 });
        assert_eq!(tap.config().bytes, MIN_RING_BYTES);
        assert_eq!(
            StreamTap::new(RingConfig { bytes: usize::MAX })
                .config()
                .bytes,
            MAX_RING_BYTES
        );
        let mut seqs = Vec::new();
        for i in 0..20_000u32 {
            seqs.push(tap.head());
            tap.append(&Record::Data(&i.to_le_bytes()[..1 + (i % 4) as usize]));
            if i % 7 == 0 {
                seqs.push(tap.head());
                tap.append(&Record::Digest(u64::from(i)));
            }
        }
        let (oldest, head) = (tap.oldest(), tap.head());
        assert!(oldest > 0);
        assert!(head - oldest <= MIN_RING_BYTES as u64);
        // The oldest held position is a record boundary and reads whole
        // records to the head.
        assert!(seqs.contains(&oldest));
        let all = tap.read_from(oldest, usize::MAX).unwrap();
        assert_eq!(all.len() as u64, head - oldest);
        let recs = split(&all);
        assert_eq!(recs[0].0, 0);
        assert_eq!(recs.last().unwrap().1, records::TAG_DIGEST, "i = 19999");
        // Anything older is overwritten and says where to resume.
        assert_eq!(tap.read_from(0, 10), Err(Overwritten { oldest }));
        assert_eq!(
            tap.read_from(seqs[seqs.len() / 2], 10),
            Err(Overwritten { oldest })
        );
        // A large record evicts as much as it needs.
        tap.append(&Record::Data(&vec![9u8; DATA_MAX]));
        assert_eq!(tap.oldest(), tap.head() - (DATA_MAX as u64 + 5));
    }

    #[test]
    fn digest_is_due_every_mebibyte_of_data() {
        let tap = StreamTap::new(RingConfig::default());
        let chunk = vec![b'x'; DATA_MAX];
        for _ in 0..DIGEST_EVERY / DATA_MAX - 1 {
            tap.append(&Record::Data(&chunk));
        }
        assert!(!tap.digest_due());
        tap.append(&Record::Resized {
            cols: 1,
            rows: 1,
            cell_w: 0,
            cell_h: 0,
        });
        tap.append(&Record::Data(&chunk));
        assert!(tap.digest_due());
        tap.append(&Record::Digest(1));
        assert!(!tap.digest_due());
    }

    #[test]
    fn copy_range_spans_both_halves() {
        let mut d: VecDeque<u8> = VecDeque::with_capacity(8);
        d.extend([0, 0, 0, 0, 0, 0]);
        d.drain(..5);
        d.extend([1, 2, 3, 4, 5]);
        let (a, b) = d.as_slices();
        assert!(
            !a.is_empty() && !b.is_empty(),
            "the test needs a wrapped deque"
        );
        assert_eq!(copy_range(&d, 0, 6), [0, 1, 2, 3, 4, 5]);
        assert_eq!(copy_range(&d, 2, 4), [2, 3]);
        assert_eq!(copy_range(&d, 0, 1), [0]);
        assert_eq!(copy_range(&d, 5, 6), [5]);
    }
}
