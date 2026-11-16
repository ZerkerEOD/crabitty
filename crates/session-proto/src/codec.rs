//! Frame codec: fragmentation, lanes, zstd and per-kind caps (spec 6.2,
//! 6.13). WP-0 skeleton: the signatures are fixed; WP-PROTO implements the
//! bodies, assigns the kind numbers in `WIRE.md` and adds the fixtures.
//! Until then both ends answer [`ProtoError::Unsupported`].

use crate::{Limits, Message, ProtoError};

/// Reassembles frames into messages, enforcing every cap of spec 6.13 for
/// the receiving side.
#[derive(Debug)]
pub struct Decoder {
    limits: Limits,
    buf: Vec<u8>,
}

impl Decoder {
    /// A decoder with these caps (`limits.max_frame` is updated after the
    /// hello exchange with [`Decoder::set_max_frame`]).
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            buf: Vec::new(),
        }
    }

    /// The negotiated `max_frame` (spec 6.3).
    pub fn set_max_frame(&mut self, max_frame: u32) {
        self.limits.max_frame = max_frame;
    }

    /// Feeds received bytes.
    ///
    /// WP-0 skeleton: refuses every byte (WP-PROTO implements it).
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), ProtoError> {
        let _ = (&self.limits, &mut self.buf, bytes);
        Err(ProtoError::Unsupported("frame decoder (WP-PROTO)"))
    }

    /// The next complete message, if one is buffered.
    ///
    /// WP-0 skeleton: never yields one.
    #[allow(clippy::should_implement_trait)] // fallible, unlike `Iterator::next`
    pub fn next(&mut self) -> Result<Option<Message>, ProtoError> {
        Ok(None)
    }
}

/// Splits messages into frames: fragments bounded per lane
/// ([`crate::Lane::max_fragment`]), compression of bodies over
/// [`crate::COMPRESS_MIN_BYTES`] when negotiated.
#[derive(Debug)]
pub struct Encoder {
    max_frame: u32,
    zstd: bool,
}

impl Encoder {
    /// An encoder for the negotiated `max_frame` and compression.
    #[must_use]
    pub fn new(max_frame: u32, zstd: bool) -> Self {
        Self { max_frame, zstd }
    }

    /// Appends the frames of `m` to `out`.
    ///
    /// WP-0 skeleton: refuses (WP-PROTO implements it).
    pub fn encode(&mut self, m: &Message, out: &mut Vec<u8>) -> Result<(), ProtoError> {
        let _ = (self.max_frame, self.zstd, m, out);
        Err(ProtoError::Unsupported("frame encoder (WP-PROTO)"))
    }
}
