//! Frame codec (spec 6.2, 6.9, 6.13; normative in `WIRE.md`).
//!
//! - [`Decoder`] reassembles frames into messages per lane, decompresses
//!   with an output cap, decodes the postcard body exactly and checks every
//!   cap of 6.13 that a single message can break.
//! - [`Encoder`] turns messages into frames: compression when negotiated,
//!   fragments bounded per lane, and a strict-priority scheduler
//!   ([`Encoder::queue`] and [`Encoder::next_frame`]) that keeps each
//!   message's fragments contiguous within its lane while lanes interleave.
//! - [`Credits`] is the record-stream flow control of 6.9 as pure
//!   arithmetic.
//!
//! Connection-level rules stay with the connection owners (`sessiond`'s
//! STREAM and `session-client`): the hello timeout and "hello first", the
//! request rates, blob bookkeeping and coalescing.

mod check;
mod kinds;
mod scan;

mod zstd;

use std::collections::{BTreeMap, VecDeque};

use crate::ids::{Instance, PaneId};
use crate::msg::{Message, StreamMsg};
use crate::{
    COMPRESS_MIN_BYTES, FLAG_MORE, FLAG_ZSTD, FRAME_HEADER_LEN, FrameHeader, Lane, Limits,
    ProtoError, features,
};

pub use check::message as check_message;
pub use kinds::{BLOB_CHUNK_MAX, kind_of, kind_table};
pub use zstd::{compress_body, decompress_bounded};

use kinds::Cap;

#[allow(unused_imports)] // used by the fuzz bodies
pub(crate) use scan::layout_doc as scan_layout_doc;

// ------------------------------------------------------------------ decoder

/// A message being reassembled on one lane.
#[derive(Debug, Default)]
struct Partial {
    active: bool,
    kind: u8,
    cap: Option<Cap>,
    zstd: bool,
    /// Over a refusable cap: the rest of the message is dropped.
    discarding: bool,
    /// Length of the variant index at the start of `body`.
    prefix: usize,
    /// `postcard variant index (varint) ‖ body bytes so far`.
    body: Vec<u8>,
}

#[derive(Debug)]
enum Item {
    Whole {
        lane: Lane,
        kind: u8,
        cap: Cap,
        zstd: bool,
        prefix: usize,
        body: Vec<u8>,
    },
    Refused(ProtoError),
}

/// Reassembles frames into messages, enforcing every cap of spec 6.13 for
/// the receiving side.
///
/// Errors come in two kinds. A **framing** error (a bad header, a frame
/// over `max_frame`, an unknown kind, a fragment of another kind, a
/// control or stream message over its cap, a compressed frame without the
/// negotiated `ZSTD` feature) makes the byte stream unusable: [`push`]
/// returns it and every later call returns it again ([`Decoder::failed`]).
/// A **message** error (a body that does not decode exactly, a field over
/// its cap, an unnegotiated feature, a bad compressed body, a snapshot or
/// history page over its cap, a too-deep layout tree) is returned once by
/// [`Decoder::next`] in the message's place; the stream stays in sync and
/// the caller applies the action of 6.13 (close for most; refuse the
/// snapshot or page; refuse the layout document).
///
/// [`push`]: Decoder::push
#[derive(Debug)]
pub struct Decoder {
    limits: Limits,
    features: u64,
    buf: Vec<u8>,
    lanes: [Partial; 5],
    ready: VecDeque<Item>,
    failed: Option<ProtoError>,
}

impl Decoder {
    /// A decoder with these caps (`limits.max_frame` is updated after the
    /// hello exchange with [`Decoder::set_max_frame`]). No feature is
    /// negotiated yet: until [`Decoder::set_features`], a message that needs
    /// one, and any compressed frame, is an error.
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            features: 0,
            buf: Vec::new(),
            lanes: Default::default(),
            ready: VecDeque::new(),
            failed: None,
        }
    }

    /// The negotiated `max_frame` (spec 6.3).
    pub fn set_max_frame(&mut self, max_frame: u32) {
        self.limits.max_frame = max_frame;
    }

    /// The negotiated feature bits (spec 6.3; the `ServerHello`'s).
    pub fn set_features(&mut self, features: u64) {
        self.features = features;
    }

    /// The caps in force.
    #[must_use]
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// The framing error that stopped this decoder, if any.
    #[must_use]
    pub fn failed(&self) -> Option<&ProtoError> {
        self.failed.as_ref()
    }

    /// Feeds received bytes. Complete frames are processed at once, so the
    /// decoder holds at most one partial frame, one partial message per
    /// lane and the messages [`Decoder::next`] has not taken yet.
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), ProtoError> {
        if let Some(e) = &self.failed {
            return Err(e.clone());
        }
        self.buf.extend_from_slice(bytes);
        let mut pos = 0;
        let r = loop {
            let rest = &self.buf[pos..];
            let Some(head) = rest.first_chunk::<FRAME_HEADER_LEN>() else {
                break Ok(());
            };
            let Some(h) = FrameHeader::parse(head) else {
                break Err(ProtoError::Malformed("frame header"));
            };
            if h.len > self.limits.max_frame {
                break Err(ProtoError::TooLarge {
                    what: "frame",
                    limit: u64::from(self.limits.max_frame),
                });
            }
            let end = FRAME_HEADER_LEN + h.len as usize;
            if rest.len() < end {
                break Ok(());
            }
            let (start, stop) = (pos + FRAME_HEADER_LEN, pos + end);
            pos += end;
            // Split borrows: the body lives in `buf`, the state elsewhere.
            let body = &self.buf[start..stop];
            if let Err(e) = Self::frame(
                &self.limits,
                self.features,
                &mut self.lanes,
                &mut self.ready,
                h,
                body,
            ) {
                break Err(e);
            }
        };
        self.buf.drain(..pos);
        if let Err(e) = &r {
            self.failed = Some(e.clone());
            self.buf = Vec::new();
        }
        r
    }

    fn frame(
        limits: &Limits,
        features: u64,
        lanes: &mut [Partial; 5],
        ready: &mut VecDeque<Item>,
        h: FrameHeader,
        body: &[u8],
    ) -> Result<(), ProtoError> {
        let p = &mut lanes[h.lane as usize];
        if p.active {
            if h.kind != p.kind {
                return Err(ProtoError::Malformed("fragment of another kind"));
            }
            if h.flags & FLAG_ZSTD != 0 {
                return Err(ProtoError::Malformed("ZSTD flag on a continuation"));
            }
        } else {
            let (idx, cap) =
                kinds::lookup(h.lane, h.kind).ok_or(ProtoError::Malformed("unknown kind"))?;
            let zstd = h.flags & FLAG_ZSTD != 0;
            if zstd && features & features::ZSTD == 0 {
                return Err(ProtoError::Feature(features::ZSTD));
            }
            let mut start = Vec::new();
            let prefix = kinds::push_index(idx, &mut start);
            *p = Partial {
                active: true,
                kind: h.kind,
                cap: Some(cap),
                zstd,
                discarding: false,
                prefix,
                body: start,
            };
        }
        let cap = p.cap.unwrap_or(Cap::Control);
        if !p.discarding {
            let limit = cap.bytes(limits);
            if p.body.len() - p.prefix + body.len() > limit {
                let e = ProtoError::TooLarge {
                    what: "message",
                    limit: limit as u64,
                };
                if !cap.refusable() {
                    return Err(e);
                }
                p.discarding = true;
                p.body = Vec::new();
                ready.push_back(Item::Refused(e));
            } else {
                p.body.extend_from_slice(body);
            }
        }
        if h.flags & FLAG_MORE == 0 {
            let done = std::mem::take(p);
            if !done.discarding {
                ready.push_back(Item::Whole {
                    lane: h.lane,
                    kind: done.kind,
                    cap,
                    zstd: done.zstd,
                    prefix: done.prefix,
                    body: done.body,
                });
            }
        }
        Ok(())
    }

    /// The next complete message, if one is buffered (see the type's
    /// documentation for the errors).
    #[allow(clippy::should_implement_trait)] // fallible, unlike `Iterator::next`
    pub fn next(&mut self) -> Result<Option<Message>, ProtoError> {
        let Some(item) = self.ready.pop_front() else {
            return match &self.failed {
                Some(e) => Err(e.clone()),
                None => Ok(None),
            };
        };
        match item {
            Item::Refused(e) => Err(e),
            Item::Whole {
                lane,
                kind,
                cap,
                zstd,
                prefix,
                body,
            } => self.message(lane, kind, cap, zstd, prefix, body).map(Some),
        }
    }

    fn message(
        &self,
        lane: Lane,
        kind: u8,
        cap: Cap,
        zstd: bool,
        prefix: usize,
        body: Vec<u8>,
    ) -> Result<Message, ProtoError> {
        let l = &self.limits;
        let body = if zstd {
            let mut out = Vec::with_capacity(prefix + body.len().min(cap.bytes(l)));
            out.extend_from_slice(&body[..prefix]);
            zstd::decompress_bounded(&body[prefix..], cap.bytes(l), l.zstd_max_ratio, &mut out)?;
            out
        } else {
            body
        };
        if lane == Lane::Control {
            match kinds::CONTROL.iter().find(|e| e.0 == kind).map(|e| e.1) {
                // `NewSessionLayout` and `NewSessionLayout2` hold their
                // document first, as `LayoutUpdate` does.
                Some("LayoutUpdate" | "NewSessionLayout" | "NewSessionLayout2") => {
                    scan::layout_doc(&body[prefix..], l.layout_depth)?;
                }
                Some("Attached") => scan::attached(&body[prefix..], l.layout_depth)?,
                Some("ControlOpened") => {
                    scan::control_opened(&body[prefix..], l.layout_depth)?;
                }
                _ => {}
            }
        }
        let m = kinds::decode_body(lane, &body)?;
        if !m.feature_negotiated(self.features) {
            return Err(ProtoError::Feature(m.required_feature()));
        }
        check::message(&m, l)?;
        Ok(m)
    }
}

// ------------------------------------------------------------------ encoder

/// One message's wire body waiting to be framed.
#[derive(Debug)]
struct Outgoing {
    kind: u8,
    zstd: bool,
    body: Vec<u8>,
    /// Bytes of `body` already framed.
    sent: usize,
}

/// Splits messages into frames: fragments bounded per lane
/// ([`crate::Lane::max_fragment`]), compression of bodies over
/// [`crate::COMPRESS_MIN_BYTES`] when negotiated.
///
/// [`Encoder::encode`] frames one message at once. [`Encoder::queue`] and
/// [`Encoder::next_frame`] are the scheduler of spec 6.2: each call to
/// `next_frame` emits one frame from the highest-priority lane with data
/// (control, input, stream, plugin, bulk); the stream lane takes its next
/// message round-robin across panes. A message's fragments stay contiguous
/// within its lane, so a keystroke waits behind at most one fragment.
/// Do not mix `encode` with a lane the queue is in the middle of.
#[derive(Debug)]
pub struct Encoder {
    max_frame: u32,
    zstd: bool,
    limits: Limits,
    scratch: Vec<u8>,
    /// Queues of every lane except the stream lane, by wire value.
    lanes: [VecDeque<Outgoing>; 5],
    /// The stream lane: per-pane queues, the message in progress and the
    /// round-robin position.
    stream: BTreeMap<PaneId, VecDeque<Outgoing>>,
    stream_current: Option<Outgoing>,
    stream_last: Option<PaneId>,
    pending: [usize; 5],
}

/// Lanes in send order (spec 6.2).
const PRIORITY: [Lane; 5] = [
    Lane::Control,
    Lane::Input,
    Lane::Stream,
    Lane::Plugin,
    Lane::Bulk,
];

impl Encoder {
    /// An encoder for the negotiated `max_frame` and compression. Messages
    /// are checked against the default [`Limits`] before they are sent
    /// ([`Encoder::set_limits`] changes them), so a sender never emits what
    /// a peer with default caps refuses.
    #[must_use]
    pub fn new(max_frame: u32, zstd: bool) -> Self {
        Self {
            max_frame: max_frame.clamp(1, crate::MAX_MAX_FRAME),
            zstd,
            limits: Limits::default(),
            scratch: Vec::new(),
            lanes: Default::default(),
            stream: BTreeMap::new(),
            stream_current: None,
            stream_last: None,
            pending: [0; 5],
        }
    }

    /// The caps checked before sending.
    pub fn set_limits(&mut self, limits: Limits) {
        self.limits = limits;
    }

    /// Serialises, checks and (when negotiated and worth it) compresses
    /// `m`; returns its lane and the wire body.
    fn prepare(&mut self, m: &Message) -> Result<(Lane, Outgoing), ProtoError> {
        check::message(m, &self.limits)?;
        let kinds::Encoded {
            lane,
            kind,
            cap,
            prefix,
        } = kinds::encode_body(m, &mut self.scratch)?;
        let raw = &self.scratch[prefix..];
        let limit = cap.bytes(&self.limits);
        if raw.len() > limit {
            return Err(ProtoError::TooLarge {
                what: "message",
                limit: limit as u64,
            });
        }
        let mut out = Outgoing {
            kind,
            zstd: false,
            body: Vec::new(),
            sent: 0,
        };
        if self.zstd && raw.len() > COMPRESS_MIN_BYTES {
            let c = zstd::compress_body(raw);
            let ratio = self.limits.zstd_max_ratio as usize;
            // Only when it helps, and never past the ratio a peer refuses.
            if c.len() < raw.len() && raw.len() <= c.len().saturating_mul(ratio) {
                out.zstd = true;
                out.body = c;
            }
        }
        if !out.zstd {
            out.body = raw.to_vec();
        }
        Ok((lane, out))
    }

    fn emit(&self, lane: Lane, o: &mut Outgoing, out: &mut Vec<u8>) -> bool {
        let frag = lane.max_fragment(self.max_frame) as usize;
        let first = o.sent == 0;
        let n = (o.body.len() - o.sent).min(frag);
        let last = o.sent + n == o.body.len();
        let mut flags = 0;
        if !last {
            flags |= FLAG_MORE;
        }
        if first && o.zstd {
            flags |= FLAG_ZSTD;
        }
        let h = FrameHeader {
            len: n as u32,
            lane,
            kind: o.kind,
            flags,
        };
        out.extend_from_slice(&h.to_bytes());
        out.extend_from_slice(&o.body[o.sent..o.sent + n]);
        o.sent += n;
        last
    }

    /// Appends every frame of `m` to `out`.
    pub fn encode(&mut self, m: &Message, out: &mut Vec<u8>) -> Result<(), ProtoError> {
        let (lane, mut o) = self.prepare(m)?;
        while !self.emit(lane, &mut o, out) {}
        Ok(())
    }

    /// Queues `m` for [`Encoder::next_frame`].
    pub fn queue(&mut self, m: &Message) -> Result<(), ProtoError> {
        let (lane, o) = self.prepare(m)?;
        self.pending[lane as usize] += o.body.len();
        if lane == Lane::Stream {
            let pane = match m {
                Message::Stream(
                    StreamMsg::Snapshot { pane, .. }
                    | StreamMsg::Output { pane, .. }
                    | StreamMsg::PaneGone { pane, .. },
                ) => *pane,
                _ => PaneId(0),
            };
            self.stream.entry(pane).or_default().push_back(o);
        } else {
            self.lanes[lane as usize].push_back(o);
        }
        Ok(())
    }

    /// Wire bytes queued and not yet framed on `lane` (for the windows of
    /// spec 6.9 that are measured at the sender: bulk 4 MiB, plugin
    /// 256 KiB per channel).
    #[must_use]
    pub fn pending(&self, lane: Lane) -> usize {
        self.pending[lane as usize]
    }

    /// Nothing is queued.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.pending.iter().all(|p| *p == 0)
            && self.lanes.iter().all(VecDeque::is_empty)
            && self.stream_current.is_none()
            && self.stream.is_empty()
    }

    /// Appends the next frame by strict lane priority to `out` and returns
    /// its lane; `None` when nothing is queued.
    pub fn next_frame(&mut self, out: &mut Vec<u8>) -> Option<Lane> {
        for lane in PRIORITY {
            if lane == Lane::Stream {
                if self.stream_current.is_none() {
                    self.stream_current = self.next_stream();
                }
                if let Some(mut o) = self.stream_current.take() {
                    let before = o.sent;
                    let done = self.emit(lane, &mut o, out);
                    self.pending[lane as usize] -= o.sent - before;
                    if !done {
                        self.stream_current = Some(o);
                    }
                    return Some(lane);
                }
                continue;
            }
            let i = lane as usize;
            if let Some(mut o) = self.lanes[i].pop_front() {
                let before = o.sent;
                let done = self.emit(lane, &mut o, out);
                self.pending[i] -= o.sent - before;
                if !done {
                    self.lanes[i].push_front(o);
                }
                return Some(lane);
            }
        }
        None
    }

    /// The next stream message: the first pane after the last one served
    /// that has a message queued.
    fn next_stream(&mut self) -> Option<Outgoing> {
        let pane = match self.stream_last {
            Some(last) => self
                .stream
                .range((std::ops::Bound::Excluded(last), std::ops::Bound::Unbounded))
                .next()
                .or_else(|| self.stream.iter().next())
                .map(|(p, _)| *p),
            None => self.stream.keys().next().copied(),
        }?;
        let q = self.stream.get_mut(&pane)?;
        let o = q.pop_front();
        if q.is_empty() {
            self.stream.remove(&pane);
        }
        self.stream_last = Some(pane);
        o
    }
}

// ------------------------------------------------------------------ credits

/// Record-stream credits of spec 6.9 for one connection, as pure
/// arithmetic: per subscribed pane at most `pane_window` record bytes sent
/// and not acknowledged, and at most `conn_window` over all panes.
#[derive(Clone, Debug)]
pub struct Credits {
    pane_window: u64,
    conn_window: u64,
    panes: BTreeMap<PaneId, PaneCredit>,
    outstanding: u64,
}

#[derive(Clone, Copy, Debug)]
struct PaneCredit {
    instance: Instance,
    sent: u64,
    acked: u64,
}

impl Credits {
    /// Windows from `l` (`pane_window`, `conn_window`).
    #[must_use]
    pub fn new(l: &Limits) -> Self {
        Self {
            pane_window: l.pane_window as u64,
            conn_window: l.conn_window as u64,
            panes: BTreeMap::new(),
            outstanding: 0,
        }
    }

    /// Starts (or restarts, after a snapshot) a pane's stream at `seq`:
    /// nothing outstanding.
    pub fn start(&mut self, pane: PaneId, instance: Instance, seq: u64) {
        self.stop(pane);
        self.panes.insert(
            pane,
            PaneCredit {
                instance,
                sent: seq,
                acked: seq,
            },
        );
    }

    /// Forgets a pane (unsubscribed, gone, skipped).
    pub fn stop(&mut self, pane: PaneId) {
        if let Some(p) = self.panes.remove(&pane) {
            self.outstanding -= p.sent - p.acked;
        }
    }

    /// Record bytes that may be sent for `pane` now (0 for an unknown
    /// pane).
    #[must_use]
    pub fn room(&self, pane: PaneId) -> u64 {
        self.panes.get(&pane).map_or(0, |p| {
            let own = self.pane_window.saturating_sub(p.sent - p.acked);
            own.min(self.conn_window.saturating_sub(self.outstanding))
        })
    }

    /// Records up to stream position `end` were sent.
    pub fn sent(&mut self, pane: PaneId, end: u64) {
        if let Some(p) = self.panes.get_mut(&pane)
            && end > p.sent
        {
            self.outstanding += end - p.sent;
            p.sent = end;
        }
    }

    /// An `Ack{pane, instance, seq}` arrived. An ack of another instance
    /// or an older position is ignored (`Ok(false)`); an ack beyond what was
    /// sent is a protocol error.
    pub fn ack(&mut self, pane: PaneId, instance: Instance, seq: u64) -> Result<bool, ProtoError> {
        let Some(p) = self.panes.get_mut(&pane) else {
            return Ok(false);
        };
        if p.instance != instance || seq <= p.acked {
            return Ok(false);
        }
        if seq > p.sent {
            return Err(ProtoError::Malformed("ack beyond the records sent"));
        }
        self.outstanding -= seq - p.acked;
        p.acked = seq;
        Ok(true)
    }

    /// Record bytes sent and not acknowledged over all panes.
    #[must_use]
    pub fn outstanding(&self) -> u64 {
        self.outstanding
    }
}

#[cfg(test)]
mod tests;
