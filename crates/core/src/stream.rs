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
//! WP-0 skeleton: the types and signatures are fixed; the ring keeps
//! nothing until WP-PANE implements it.

/// Default ring size per pane (spec 4.5).
pub const DEFAULT_RING_BYTES: usize = 4 << 20;

/// Largest ring size per pane (spec 4.5 hard maximum).
pub const MAX_RING_BYTES: usize = 64 << 20;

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

/// A pane's ring of records and its head position.
#[derive(Debug)]
pub struct StreamTap {
    config: RingConfig,
}

impl StreamTap {
    /// An empty ring.
    #[must_use]
    pub fn new(config: RingConfig) -> Self {
        Self {
            config: RingConfig {
                bytes: config.bytes.min(MAX_RING_BYTES),
            },
        }
    }

    /// The ring's configuration.
    #[must_use]
    pub fn config(&self) -> RingConfig {
        self.config
    }

    /// The position after the newest record.
    ///
    /// WP-0 skeleton: always 0 (WP-PANE).
    #[must_use]
    pub fn head(&self) -> u64 {
        0
    }

    /// Whole records from `seq` on, at most `max` bytes (at least one
    /// record when any is available, even if larger than `max`).
    ///
    /// WP-0 skeleton: nothing is held, so position 0 reads empty and every
    /// other position is overwritten (WP-PANE).
    pub fn read_from(&self, seq: u64, max: usize) -> Result<Vec<u8>, Overwritten> {
        let _ = max;
        if seq == 0 {
            Ok(Vec::new())
        } else {
            Err(Overwritten { oldest: 0 })
        }
    }
}
