//! Snapshots, records, blob pushes and history pages for subscribed panes
//! (spec 6.5 to 6.7, 6.9, 6.10).
//!
//! Owner: WP-STREAM (spec 26.3). [`Streams`] is one connection's stream
//! state, driven by its scheduler thread ([`crate::conn`]): per subscribed
//! pane it sends a snapshot at an exact sequence number, then the pane's
//! records from that position within the credits of 6.9, skips a client
//! that falls behind to a fresh snapshot, answers acks, resyncs, history
//! requests and blob requests, and pushes the blobs a snapshot refers to
//! on the bulk lane within the outstanding-blob cap.
//!
//! The daemon's panes are reached through [`StreamPane`] (the actor hands
//! one per subscription; [`CorePane`] implements it for a
//! `crabitty_core::Pane` spawned streamed), and client input through
//! [`InputSink`].

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crabitty_core::stream::{Overwritten, StreamTap};
use crabitty_session_proto::ids::{Instance, PaneId};
use crabitty_session_proto::msg::{
    BulkMsg, ControlMsg, ErrorAbout, ErrorCode, GoneReason, ResumePane, SnapshotMode, StreamMsg,
    SubscribeMode,
};
use crabitty_session_proto::records::TAG_DIGEST;
use crabitty_session_proto::snapshot::{self, BlobRef, EncodeOptions};
use crabitty_session_proto::{BLOB_CHUNK_MAX, Credits, Encoder, Lane, Limits, Message, ProtoError};
use crabitty_vt_core::snapshot::{SaveOptions, SavedHistoryPage, SavedState};
use crabitty_vt_core::{EngineParams, Terminal};

use crate::credits::{
    DigestCheck, ResumeFacts, ResumeVerdict, StreamPos, StreamStep, resume_verdict, screen_due,
    stream_step,
};

// ------------------------------------------------------------------ pane access

/// An engine state with the stream position it reflects, taken under one
/// lock hold (spec 6.5).
#[derive(Clone, Debug)]
pub struct PaneSnapshot {
    /// The state, saved in the negotiated layout version.
    pub state: SavedState,
    /// The engine's state-affecting parameters (section 0x06).
    pub params: EngineParams,
    /// The stream position the state reflects.
    pub seq: u64,
}

/// One daemon pane as a connection's scheduler sees it. The actor hands
/// one to [`crate::conn::ConnHandle::subscribe`]; implementations must be
/// cheap to call from the scheduler thread and never block on a client.
pub trait StreamPane: Send + Sync {
    /// The pane's instance (a respawn makes a new one, spec 6.5).
    fn instance(&self) -> Instance;
    /// The ring's head (the position after the newest record).
    fn head(&self) -> u64;
    /// The oldest position the ring still holds.
    fn oldest(&self) -> u64;
    /// Whole records from `seq`, at most `max` bytes (at least one record
    /// when any is available): `crabitty_core::stream::StreamTap::read_from`.
    fn read_from(&self, seq: u64, max: usize) -> Result<Vec<u8>, Overwritten>;
    /// The state with at most `history_rows` newest history rows, saved in
    /// layout `version` (6, 5 or 4; `None` for another), with the exact
    /// position it reflects.
    fn snapshot(&self, history_rows: Option<usize>, version: u32) -> Option<PaneSnapshot>;
    /// A history page (`Terminal::save_history_page`).
    fn history_page(&self, before_row: u64, max_rows: usize) -> SavedHistoryPage;
    /// The engine's digest at stream position `seq` when the daemon knows
    /// it (spec 6.10, ADR 0115 condition 5). The default reads it from a
    /// `Digest` record that ends exactly at `seq`.
    fn digest_at(&self, seq: u64) -> Option<u64> {
        let start = seq.checked_sub(9)?;
        let b = self.read_from(start, 9).ok()?;
        if b.len() != 9 || b[0] != TAG_DIGEST {
            return None;
        }
        let mut d = [0; 8];
        d.copy_from_slice(&b[1..9]);
        Some(u64::from_le_bytes(d))
    }
}

/// Where a client's input for one pane goes: the pane's writer thread
/// (spec 3.3, 6.8). Never blocks.
pub trait InputSink: Send + Sync {
    /// Queues bytes for the pane's program.
    fn write(&self, bytes: Vec<u8>);
    /// Bytes queued and not yet written to the PTY (the reader waits while
    /// this is high, so input runs only as fast as the writer drains).
    fn queued(&self) -> usize {
        0
    }
}

impl<F: Fn(Vec<u8>) + Send + Sync> InputSink for F {
    fn write(&self, bytes: Vec<u8>) {
        self(bytes);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// [`StreamPane`] for a `crabitty_core::Pane` spawned streamed
/// (`Pane::spawn_streamed`): its engine and its record ring. Snapshots
/// and digests lock the engine first and read the ring's head inside the
/// same hold (the pane's lock order: terminal, then ring).
#[derive(Clone)]
pub struct CorePane {
    terminal: Arc<Mutex<Terminal>>,
    tap: Arc<StreamTap>,
    instance: Instance,
}

impl std::fmt::Debug for CorePane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CorePane")
            .field("instance", &self.instance)
            .finish_non_exhaustive()
    }
}

impl CorePane {
    /// A pane from its engine and ring.
    #[must_use]
    pub fn new(terminal: Arc<Mutex<Terminal>>, tap: Arc<StreamTap>, instance: Instance) -> Self {
        Self {
            terminal,
            tap,
            instance,
        }
    }

    /// The streamed `pane` (`None` when it was not spawned streamed).
    #[must_use]
    pub fn of(pane: &crabitty_core::Pane, instance: Instance) -> Option<Self> {
        Some(Self::new(
            pane.terminal().clone(),
            pane.stream()?.clone(),
            instance,
        ))
    }
}

impl StreamPane for CorePane {
    fn instance(&self) -> Instance {
        self.instance
    }

    fn head(&self) -> u64 {
        self.tap.head()
    }

    fn oldest(&self) -> u64 {
        self.tap.oldest()
    }

    fn read_from(&self, seq: u64, max: usize) -> Result<Vec<u8>, Overwritten> {
        self.tap.read_from(seq, max)
    }

    fn snapshot(&self, history_rows: Option<usize>, version: u32) -> Option<PaneSnapshot> {
        let t = lock(&self.terminal);
        let state = t.save_state_version(&SaveOptions { history_rows }, version)?;
        Some(PaneSnapshot {
            state,
            params: t.engine_params(),
            seq: self.tap.head(),
        })
    }

    fn history_page(&self, before_row: u64, max_rows: usize) -> SavedHistoryPage {
        lock(&self.terminal).save_history_page(before_row, max_rows)
    }

    fn digest_at(&self, seq: u64) -> Option<u64> {
        {
            let t = lock(&self.terminal);
            if self.tap.head() == seq {
                return Some(t.digest());
            }
        }
        let start = seq.checked_sub(9)?;
        let b = self.read_from(start, 9).ok()?;
        if b.len() != 9 || b[0] != TAG_DIGEST {
            return None;
        }
        let mut d = [0; 8];
        d.copy_from_slice(&b[1..9]);
        Some(u64::from_le_bytes(d))
    }
}

// ------------------------------------------------------------------ answers

/// Blobs a snapshot refers to, in reference order.
pub type Blobs = Vec<(BlobRef, Vec<u8>)>;

/// A `Snapshot` of `src` within the snapshot cap of 6.13: history rows are
/// halved until the container fits (the visible screens alone must fit).
/// Returns the message, the blobs it refers to and the position.
pub fn snapshot_message(
    pane: PaneId,
    src: &dyn StreamPane,
    mode: SnapshotMode,
    history_rows: usize,
    version: u32,
    input_ack: u32,
    limits: &Limits,
) -> Result<(StreamMsg, Blobs, u64), ProtoError> {
    let mut rows = match mode {
        SnapshotMode::Bytes => history_rows,
        SnapshotMode::Screens => 0,
    };
    loop {
        let snap = src
            .snapshot(Some(rows), version)
            .ok_or(ProtoError::Unsupported("saved-state version"))?;
        let enc = snapshot::encode(
            &snap.state,
            &snap.params,
            &EncodeOptions {
                history_rows: Some(rows),
                inline_images: false,
                seq: snap.seq,
                input_ack,
            },
        )?;
        if enc.bytes.len() <= limits.snapshot_bytes {
            let msg = StreamMsg::Snapshot {
                pane,
                instance: src.instance(),
                seq: snap.seq,
                mode,
                input_ack,
                container: enc.bytes,
            };
            return Ok((msg, enc.blobs, snap.seq));
        }
        if rows == 0 {
            return Err(ProtoError::TooLarge {
                what: "snapshot",
                limit: limits.snapshot_bytes as u64,
            });
        }
        rows /= 2;
    }
}

/// The answer to `HistoryRequest{pane, epoch, before_row, max_rows}`
/// (spec 6.6): rows older than `before_row` in the current geometry
/// epoch, at most `limits.history_rows` and within `limits.history_bytes`
/// (rows halved until the page fits). A request for another epoch is
/// answered `stale` with no rows.
pub fn history_message(
    pane: PaneId,
    src: &dyn StreamPane,
    epoch: u64,
    before_row: u64,
    max_rows: u32,
    limits: &Limits,
) -> Result<BulkMsg, ProtoError> {
    let mut rows = (max_rows as usize).min(limits.history_rows);
    loop {
        let mut page = src.history_page(before_row, rows);
        let stale = page.geometry_epoch != epoch;
        if stale {
            page.rows.clear();
            page.styles.truncate(1);
            page.hyperlinks.clear();
        }
        let container = snapshot::encode_page(&page)?;
        if container.len() <= limits.history_bytes || stale {
            return Ok(BulkMsg::HistoryPage {
                pane,
                epoch: page.geometry_epoch,
                first_row: page.first_row,
                stale,
                container,
            });
        }
        if rows == 0 {
            return Err(ProtoError::TooLarge {
                what: "history page",
                limit: limits.history_bytes as u64,
            });
        }
        rows /= 2;
    }
}

// ------------------------------------------------------------------ blobs

/// Blobs a connection may still be asked for: those of the snapshots it
/// was sent, per pane, within a byte cap (our choice: the cap of
/// outstanding blobs, 64 MiB; a blob beyond it is not kept and a request
/// for it is answered `NotFound`, so the image stays a placeholder).
#[derive(Debug, Default)]
pub struct BlobStore {
    blobs: HashMap<[u8; 32], (Arc<Vec<u8>>, u32)>,
    by_pane: BTreeMap<PaneId, Vec<[u8; 32]>>,
    bytes: u64,
    cap: u64,
}

impl BlobStore {
    /// A store of at most `cap` bytes.
    #[must_use]
    pub fn new(cap: u64) -> Self {
        Self {
            cap,
            ..Self::default()
        }
    }

    /// Replaces `pane`'s blobs with those of its newest snapshot; returns
    /// them as kept (shared with the store).
    pub fn set_pane(
        &mut self,
        pane: PaneId,
        blobs: Vec<(BlobRef, Vec<u8>)>,
    ) -> Vec<([u8; 32], Arc<Vec<u8>>)> {
        self.forget_pane(pane);
        let mut kept = Vec::new();
        let mut hashes = Vec::new();
        for (r, data) in blobs {
            if let Some((d, n)) = self.blobs.get_mut(&r.sha256) {
                *n += 1;
                hashes.push(r.sha256);
                kept.push((r.sha256, d.clone()));
                continue;
            }
            let len = data.len() as u64;
            if self.bytes + len > self.cap {
                continue;
            }
            let d = Arc::new(data);
            self.bytes += len;
            self.blobs.insert(r.sha256, (d.clone(), 1));
            hashes.push(r.sha256);
            kept.push((r.sha256, d));
        }
        self.by_pane.insert(pane, hashes);
        kept
    }

    /// Forgets `pane`'s blobs (unsubscribed or gone).
    pub fn forget_pane(&mut self, pane: PaneId) {
        for h in self.by_pane.remove(&pane).unwrap_or_default() {
            if let Some((d, n)) = self.blobs.get_mut(&h) {
                *n -= 1;
                if *n == 0 {
                    self.bytes -= d.len() as u64;
                    self.blobs.remove(&h);
                }
            }
        }
    }

    /// A kept blob.
    #[must_use]
    pub fn get(&self, hash: &[u8; 32]) -> Option<Arc<Vec<u8>>> {
        self.blobs.get(hash).map(|(d, _)| d.clone())
    }

    /// Bytes kept.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// Blob pushes waiting for the bulk lane, chunked at
/// [`BLOB_CHUNK_MAX`]. Outstanding bytes (queued and not yet handed to the
/// encoder) stay within the per-connection cap of 6.7 and 6.13.
#[derive(Debug, Default)]
pub struct BlobPusher {
    queue: VecDeque<([u8; 32], Arc<Vec<u8>>, usize)>,
    outstanding: u64,
    cap: u64,
}

impl BlobPusher {
    /// A pusher with at most `cap` bytes outstanding.
    #[must_use]
    pub fn new(cap: u64) -> Self {
        Self {
            cap,
            ..Self::default()
        }
    }

    /// Queues a blob; `false` (nothing queued) when it would pass the cap.
    /// A blob already queued is not queued twice.
    pub fn push(&mut self, hash: [u8; 32], data: Arc<Vec<u8>>) -> bool {
        if self.queue.iter().any(|(h, _, _)| *h == hash) {
            return true;
        }
        let len = data.len() as u64;
        if self.outstanding + len > self.cap {
            return false;
        }
        self.outstanding += len;
        self.queue.push_back((hash, data, 0));
        true
    }

    /// Bytes queued and not yet chunked.
    #[must_use]
    pub fn outstanding(&self) -> u64 {
        self.outstanding
    }

    /// The next chunk, if any.
    pub fn next_chunk(&mut self) -> Option<BulkMsg> {
        let (hash, data, offset) = self.queue.front_mut()?;
        let end = (*offset + BLOB_CHUNK_MAX).min(data.len());
        let msg = BulkMsg::BlobChunk {
            hash: *hash,
            offset: *offset as u64,
            total: data.len() as u64,
            bytes: data[*offset..end].to_vec(),
        };
        self.outstanding -= (end - *offset) as u64;
        *offset = end;
        if end == data.len() {
            self.queue.pop_front();
        }
        Some(msg)
    }
}

// ------------------------------------------------------------------ per connection

/// A subscription handed to a connection by the actor.
#[derive(Clone)]
pub struct Subscription {
    /// The pane.
    pub pane: PaneId,
    /// Its engine and ring.
    pub source: Arc<dyn StreamPane>,
    /// The client's request (`Screens` asks for screen mode).
    pub mode: SubscribeMode,
    /// The client's resume state for this pane (spec 6.10), if any.
    pub resume: Option<ResumePane>,
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription")
            .field("pane", &self.pane)
            .field("mode", &self.mode)
            .field("resume", &self.resume)
            .finish_non_exhaustive()
    }
}

/// What the hello settled that streaming depends on.
#[derive(Clone, Debug)]
pub struct StreamConfig {
    /// Caps.
    pub limits: Limits,
    /// The saved-state layout version the client reads (spec 4.4).
    pub saved_state_version: u32,
    /// The client's conformance revision equals the daemon's; otherwise
    /// every pane streams in screen mode (spec 4.4, 6.5).
    pub same_conformance: bool,
    /// `IMAGES` was negotiated: snapshots' blobs are pushed and requested.
    pub images: bool,
    /// History rows in a byte-mode snapshot
    /// (`session.snapshot_history_rows`, default 1000).
    pub history_rows: usize,
}

#[derive(Debug)]
struct PaneStream {
    src: Arc<dyn StreamPane>,
    instance: Instance,
    screens: bool,
    next: u64,
    acked: u64,
    need_snapshot: bool,
    estimate: u64,
    screen_last: Option<(u64, Instant)>,
    screen_awaiting: Option<u64>,
}

impl std::fmt::Debug for dyn StreamPane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StreamPane")
    }
}

/// Counters of one connection's streams.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamStats {
    /// Snapshots sent.
    pub snapshots: u64,
    /// Skips to a snapshot (spec 6.9).
    pub skips: u64,
    /// Resumes that replayed records.
    pub replays: u64,
    /// Record bytes sent.
    pub record_bytes: u64,
    /// Blob chunks sent.
    pub blob_chunks: u64,
    /// History pages sent.
    pub pages: u64,
}

/// A queued history request.
#[derive(Clone, Copy, Debug)]
struct HistoryReq {
    pane: PaneId,
    epoch: u64,
    before_row: u64,
    max_rows: u32,
}

/// History requests queued while the bulk lane is full, at most (our
/// choice; one more is answered `Limited`).
pub const HISTORY_QUEUE: usize = 16;

/// One connection's streams (spec 6.5 to 6.10).
#[derive(Debug)]
pub struct Streams {
    cfg: StreamConfig,
    panes: BTreeMap<PaneId, PaneStream>,
    credits: Credits,
    store: BlobStore,
    pusher: BlobPusher,
    history: VecDeque<HistoryReq>,
    stats: StreamStats,
}

/// A request refused by a connection's streams; the client is sent
/// `Error{code, message, about}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The error code.
    pub code: ErrorCode,
    /// What it is about.
    pub about: ErrorAbout,
    /// The message.
    pub message: &'static str,
}

impl Refusal {
    /// The `Error` message for the client.
    #[must_use]
    pub fn to_control(&self) -> ControlMsg {
        ControlMsg::Error {
            code: self.code,
            message: self.message.to_owned(),
            about: self.about,
        }
    }
}

fn error(code: ErrorCode, about: ErrorAbout, message: &'static str) -> Refusal {
    Refusal {
        code,
        about,
        message,
    }
}

impl Streams {
    /// No subscriptions yet.
    #[must_use]
    pub fn new(cfg: StreamConfig) -> Self {
        let credits = Credits::new(&cfg.limits);
        let cap = cfg.limits.blob_outstanding;
        Self {
            cfg,
            panes: BTreeMap::new(),
            credits,
            store: BlobStore::new(cap),
            pusher: BlobPusher::new(cap),
            history: VecDeque::new(),
            stats: StreamStats::default(),
        }
    }

    /// Counters.
    #[must_use]
    pub fn stats(&self) -> StreamStats {
        self.stats
    }

    /// Whether any pane is subscribed.
    #[must_use]
    pub fn active(&self) -> bool {
        !self.panes.is_empty()
    }

    /// When [`Streams::produce`] has something to do without a wake: a
    /// screen-mode pane whose next screen waits only for the rate limit
    /// (spec 6.5). Records wait for a wake from the pane, acks and
    /// requests arrive as commands, so nothing else is timed.
    #[must_use]
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        self.panes
            .values()
            .filter(|p| p.screens)
            .filter_map(|p| {
                if p.need_snapshot {
                    return Some(now);
                }
                crate::credits::screen_due_at(
                    p.src.head(),
                    p.screen_last,
                    p.screen_awaiting.is_some(),
                )
            })
            .min()
    }

    /// Whether [`Streams::produce`] can make progress right now without a
    /// wake, a command or a deadline: a byte-mode pane with records (or a
    /// snapshot, or a skip) it may send within its credits, a history page
    /// or a blob chunk queued. One pass sends at most
    /// [`crate::credits::OUTPUT_BATCH_BYTES`] of a pane, so a pane further
    /// behind than that is still owed once the pass's frames are written;
    /// the scheduler then goes on instead of waiting for the next wake
    /// (which may never come once the program went quiet). A pane that
    /// waits for credits is no work: the client's ack wakes the scheduler.
    #[must_use]
    pub fn has_work(&self) -> bool {
        if !self.history.is_empty() || self.pusher.outstanding() > 0 {
            return true;
        }
        let conn_room =
            (self.cfg.limits.conn_window as u64).saturating_sub(self.credits.outstanding());
        self.panes.iter().any(|(pane, p)| {
            if p.screens {
                // Timed by `next_deadline`.
                return false;
            }
            if p.src.instance() != p.instance {
                return true;
            }
            let pos = StreamPos {
                next: p.next,
                head: p.src.head(),
                oldest: p.src.oldest(),
                room: self.credits.room(*pane),
                conn_room,
                estimate: p.estimate,
                need_snapshot: p.need_snapshot,
            };
            !matches!(stream_step(&pos), StreamStep::Idle | StreamStep::Wait)
        })
    }

    /// Whether `pane` is subscribed.
    #[must_use]
    pub fn subscribed(&self, pane: PaneId) -> bool {
        self.panes.contains_key(&pane)
    }

    /// Record bytes sent and not acknowledged over all panes.
    #[must_use]
    pub fn outstanding(&self) -> u64 {
        self.credits.outstanding()
    }

    /// Subscribes (or resubscribes) a pane. A byte-mode pane with a resume
    /// state replays from the client's position when the five conditions
    /// of ADR 0115 hold (spec 6.10); otherwise a snapshot is due.
    pub fn subscribe(&mut self, s: Subscription) {
        self.unsubscribe(s.pane);
        let instance = s.src_instance();
        let screens = s.mode == SubscribeMode::Screens || !self.cfg.same_conformance;
        let mut p = PaneStream {
            src: s.source.clone(),
            instance,
            screens,
            next: 0,
            acked: 0,
            need_snapshot: true,
            estimate: 0,
            screen_last: None,
            screen_awaiting: None,
        };
        if let (Some(r), false) = (s.resume, screens) {
            let digest = if r.digest == 0 {
                DigestCheck::NotSupplied
            } else {
                match s.source.digest_at(r.applied_seq) {
                    Some(d) if d == r.digest => DigestCheck::Match,
                    Some(_) => DigestCheck::Mismatch,
                    None => DigestCheck::Unknown,
                }
            };
            let facts = ResumeFacts {
                instance,
                oldest: s.source.oldest(),
                head: s.source.head(),
                same_conformance: self.cfg.same_conformance,
                estimate: 0,
                digest,
            };
            if let ResumeVerdict::Replay { from } = resume_verdict(&r, &facts) {
                self.credits.start(s.pane, instance, from);
                p.next = from;
                p.acked = from;
                p.need_snapshot = false;
                self.stats.replays += 1;
            }
        }
        self.panes.insert(s.pane, p);
    }

    /// Stops streaming `pane`; `true` when it was subscribed.
    pub fn unsubscribe(&mut self, pane: PaneId) -> bool {
        self.credits.stop(pane);
        self.store.forget_pane(pane);
        self.history.retain(|h| h.pane != pane);
        self.panes.remove(&pane).is_some()
    }

    /// An `Ack` from the client. An ack beyond what was sent is a
    /// protocol error (the connection closes).
    pub fn ack(&mut self, pane: PaneId, instance: Instance, seq: u64) -> Result<(), ProtoError> {
        let Some(p) = self.panes.get_mut(&pane) else {
            return Ok(());
        };
        if p.screens {
            if p.instance == instance && p.screen_awaiting.is_some_and(|s| seq >= s) {
                p.screen_awaiting = None;
            }
            return Ok(());
        }
        if self.credits.ack(pane, instance, seq)? {
            p.acked = seq;
        }
        Ok(())
    }

    /// A `ResyncRequest` (already within its rate): a fresh snapshot is
    /// due.
    pub fn resync(&mut self, pane: PaneId) -> Result<(), Refusal> {
        let Some(p) = self.panes.get_mut(&pane) else {
            return Err(error(
                ErrorCode::NotFound,
                ErrorAbout::Pane(pane),
                "pane not subscribed",
            ));
        };
        self.credits.stop(pane);
        p.need_snapshot = true;
        p.screen_awaiting = None;
        Ok(())
    }

    /// A `HistoryRequest` (already within its rate), answered when the
    /// bulk lane has room.
    pub fn request_history(
        &mut self,
        pane: PaneId,
        epoch: u64,
        before_row: u64,
        max_rows: u32,
    ) -> Result<(), Refusal> {
        if !self.panes.contains_key(&pane) {
            return Err(error(
                ErrorCode::NotFound,
                ErrorAbout::Pane(pane),
                "pane not subscribed",
            ));
        }
        if self.history.len() >= HISTORY_QUEUE {
            return Err(error(
                ErrorCode::Limited,
                ErrorAbout::Pane(pane),
                "too many history requests queued",
            ));
        }
        self.history.push_back(HistoryReq {
            pane,
            epoch,
            before_row,
            max_rows,
        });
        Ok(())
    }

    /// A `BlobRequest` (already within its rate): the blob is queued if
    /// it is known and fits in the outstanding cap.
    pub fn request_blob(&mut self, hash: [u8; 32]) -> Result<(), Refusal> {
        let Some(data) = self.store.get(&hash) else {
            return Err(error(
                ErrorCode::NotFound,
                ErrorAbout::Request,
                "unknown blob",
            ));
        };
        if data.len() as u64 > self.cfg.limits.blob_bytes || !self.pusher.push(hash, data) {
            return Err(error(
                ErrorCode::Limit,
                ErrorAbout::Request,
                "outstanding blob bytes over the limit",
            ));
        }
        Ok(())
    }

    /// Queues what is due into `enc`: stream messages round-robin across
    /// panes while the stream lane is short, then history pages and blob
    /// chunks while the bulk lane is under its window (spec 6.9).
    /// `input_ack` gives the last input sequence written for a pane.
    /// Returns a message per pane whose stream failed (its subscription is
    /// ended with `PaneGone{Failed}` already queued) for logging.
    pub fn produce(
        &mut self,
        enc: &mut Encoder,
        input_ack: &dyn Fn(PaneId) -> u32,
        now: Instant,
    ) -> Vec<String> {
        let mut failures = Vec::new();
        let max_frame = self.cfg.limits.max_frame as usize;
        if enc.pending(Lane::Stream) < max_frame {
            let panes: Vec<PaneId> = self.panes.keys().copied().collect();
            for pane in panes {
                if let Err(e) = self.produce_pane(pane, enc, input_ack(pane), now) {
                    self.unsubscribe(pane);
                    let _ = enc.queue(&Message::Stream(StreamMsg::PaneGone {
                        pane,
                        reason: GoneReason::Failed,
                    }));
                    failures.push(format!("pane {pane}: {e}"));
                }
            }
        }
        let window = self.cfg.limits.bulk_window;
        while enc.pending(Lane::Bulk) < window {
            let msg = if let Some(h) = self.history.pop_front() {
                let Some(p) = self.panes.get(&h.pane) else {
                    continue;
                };
                match history_message(
                    h.pane,
                    p.src.as_ref(),
                    h.epoch,
                    h.before_row,
                    h.max_rows,
                    &self.cfg.limits,
                ) {
                    Ok(m) => {
                        self.stats.pages += 1;
                        Message::Bulk(m)
                    }
                    Err(e) => {
                        failures.push(format!("history page of pane {}: {e}", h.pane));
                        Message::Control(
                            error(
                                ErrorCode::Failed,
                                ErrorAbout::Pane(h.pane),
                                "history page failed",
                            )
                            .to_control(),
                        )
                    }
                }
            } else if let Some(c) = self.pusher.next_chunk() {
                self.stats.blob_chunks += 1;
                Message::Bulk(c)
            } else {
                break;
            };
            if let Err(e) = enc.queue(&msg) {
                failures.push(format!("bulk message: {e}"));
            }
        }
        failures
    }

    fn produce_pane(
        &mut self,
        pane: PaneId,
        enc: &mut Encoder,
        input_ack: u32,
        now: Instant,
    ) -> Result<(), ProtoError> {
        let conn_room =
            (self.cfg.limits.conn_window as u64).saturating_sub(self.credits.outstanding());
        let Some(p) = self.panes.get_mut(&pane) else {
            return Ok(());
        };
        if p.src.instance() != p.instance {
            p.instance = p.src.instance();
            p.need_snapshot = true;
            self.credits.stop(pane);
        }
        if p.screens {
            let head = p.src.head();
            if !p.need_snapshot
                && !screen_due(head, p.screen_last, p.screen_awaiting.is_some(), now)
            {
                return Ok(());
            }
            let (msg, blobs, seq) = snapshot_message(
                pane,
                p.src.as_ref(),
                SnapshotMode::Screens,
                0,
                self.cfg.saved_state_version,
                input_ack,
                &self.cfg.limits,
            )?;
            p.need_snapshot = false;
            p.screen_last = Some((seq, now));
            p.screen_awaiting = Some(seq);
            enc.queue(&Message::Stream(msg))?;
            self.stats.snapshots += 1;
            self.push_blobs(pane, blobs);
            return Ok(());
        }
        let pos = StreamPos {
            next: p.next,
            head: p.src.head(),
            oldest: p.src.oldest(),
            room: self.credits.room(pane),
            conn_room,
            estimate: p.estimate,
            need_snapshot: p.need_snapshot,
        };
        match stream_step(&pos) {
            StreamStep::Idle | StreamStep::Wait => {}
            StreamStep::Skip => self.skip(pane),
            StreamStep::Records { max } => {
                let max = usize::try_from(max).unwrap_or(usize::MAX);
                match p.src.read_from(p.next, max) {
                    Ok(records) if records.is_empty() => {}
                    Ok(records) => {
                        let seq = p.next;
                        let end = seq + records.len() as u64;
                        enc.queue(&Message::Stream(StreamMsg::Output {
                            pane,
                            instance: p.instance,
                            seq,
                            input_ack,
                            records,
                        }))?;
                        self.stats.record_bytes += end - seq;
                        p.next = end;
                        self.credits.sent(pane, end);
                    }
                    Err(Overwritten { .. }) => self.skip(pane),
                }
            }
            StreamStep::Snapshot => {
                let (msg, blobs, seq) = snapshot_message(
                    pane,
                    p.src.as_ref(),
                    SnapshotMode::Bytes,
                    self.cfg.history_rows,
                    self.cfg.saved_state_version,
                    input_ack,
                    &self.cfg.limits,
                )?;
                if let StreamMsg::Snapshot { container, .. } = &msg {
                    p.estimate = container.len() as u64;
                }
                p.need_snapshot = false;
                p.next = seq;
                p.acked = seq;
                let instance = p.instance;
                enc.queue(&Message::Stream(msg))?;
                self.credits.start(pane, instance, seq);
                self.stats.snapshots += 1;
                self.push_blobs(pane, blobs);
            }
        }
        Ok(())
    }

    fn skip(&mut self, pane: PaneId) {
        self.credits.stop(pane);
        if let Some(p) = self.panes.get_mut(&pane) {
            p.need_snapshot = true;
        }
        self.stats.skips += 1;
    }

    /// Keeps a snapshot's blobs for requests and pushes them right after
    /// it (spec 6.7) within the outstanding cap; those that do not fit
    /// wait for a `BlobRequest`. Our choice: every blob of the snapshot is
    /// pushed, not only those with visible placements (the snapshot
    /// container does not say which are visible).
    fn push_blobs(&mut self, pane: PaneId, blobs: Vec<(BlobRef, Vec<u8>)>) {
        if !self.cfg.images {
            return;
        }
        for (hash, data) in self.store.set_pane(pane, blobs) {
            if data.len() as u64 <= self.cfg.limits.blob_bytes {
                let _ = self.pusher.push(hash, data);
            }
        }
    }
}

impl Subscription {
    fn src_instance(&self) -> Instance {
        self.source.instance()
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crabitty_session_proto::records::{Record, RecordReader};
    use crabitty_session_proto::{Decoder, features};
    use crabitty_vt_core::snapshot::SAVED_STATE_VERSION;

    /// A pane for tests: an engine and a record ring under one lock, fed
    /// and resized by the test as `core::Pane`'s streamed paths do (the
    /// core's own ring is tested by WP-PANE; `StreamTap::append` is
    /// private to the core, and `core::Pane`'s sources need the PTY
    /// crate's `WinSize`, which this crate does not depend on).
    pub(crate) struct TestPane {
        inner: Mutex<Inner>,
        cap: usize,
        instance: Mutex<Instance>,
    }

    type Inner = (Terminal, VecDeque<(u64, Vec<u8>)>, u64);

    impl TestPane {
        pub(crate) fn new(ring: usize) -> Arc<Self> {
            Arc::new(Self {
                inner: Mutex::new((Terminal::new(Default::default()), VecDeque::new(), 0)),
                cap: ring.max(65_541),
                instance: Mutex::new(Instance(1)),
            })
        }

        fn append(&self, g: &mut Inner, r: &Record<'_>) {
            let mut b = Vec::new();
            crabitty_session_proto::records::append(&mut b, r);
            let at = g.2;
            g.2 += b.len() as u64;
            g.1.push_back((at, b));
            while g.1.iter().map(|(_, b)| b.len()).sum::<usize>() > self.cap {
                g.1.pop_front();
            }
        }

        pub(crate) fn feed(&self, bytes: &[u8]) {
            let mut g = lock(&self.inner);
            for chunk in bytes.chunks(65_536) {
                g.0.advance(chunk);
                self.append(&mut g, &Record::Data(chunk));
            }
        }

        pub(crate) fn resize(&self, cols: u16, rows: u16, cell_w: u16, cell_h: u16) {
            let mut g = lock(&self.inner);
            g.0.resize(crabitty_vt_core::Size::new(cols, rows));
            g.0.set_cell_pixels(cell_w, cell_h);
            self.append(
                &mut g,
                &Record::Resized {
                    cols,
                    rows,
                    cell_w,
                    cell_h,
                },
            );
            let d = g.0.digest();
            self.append(&mut g, &Record::Digest(d));
        }

        pub(crate) fn append_digest(&self) {
            let mut g = lock(&self.inner);
            let d = g.0.digest();
            self.append(&mut g, &Record::Digest(d));
        }

        pub(crate) fn respawn(&self, i: Instance) {
            *lock(&self.instance) = i;
        }

        pub(crate) fn state(&self) -> SavedState {
            full_state(&lock(&self.inner).0)
        }
    }

    impl StreamPane for TestPane {
        fn instance(&self) -> Instance {
            *lock(&self.instance)
        }
        fn head(&self) -> u64 {
            lock(&self.inner).2
        }
        fn oldest(&self) -> u64 {
            let g = lock(&self.inner);
            g.1.front().map_or(g.2, |(at, _)| *at)
        }
        fn read_from(&self, seq: u64, max: usize) -> Result<Vec<u8>, Overwritten> {
            let g = lock(&self.inner);
            let oldest = g.1.front().map_or(g.2, |(at, _)| *at);
            if seq == g.2 {
                return Ok(Vec::new());
            }
            let Some(i) = g.1.iter().position(|(at, _)| *at == seq) else {
                return Err(Overwritten { oldest });
            };
            let mut out = Vec::new();
            for (_, b) in g.1.iter().skip(i) {
                if !out.is_empty() && out.len() + b.len() > max {
                    break;
                }
                out.extend_from_slice(b);
            }
            Ok(out)
        }
        fn snapshot(&self, history_rows: Option<usize>, version: u32) -> Option<PaneSnapshot> {
            let g = lock(&self.inner);
            Some(PaneSnapshot {
                state: g
                    .0
                    .save_state_version(&SaveOptions { history_rows }, version)?,
                params: g.0.engine_params(),
                seq: g.2,
            })
        }
        fn history_page(&self, before_row: u64, max_rows: usize) -> SavedHistoryPage {
            lock(&self.inner).0.save_history_page(before_row, max_rows)
        }
        fn digest_at(&self, seq: u64) -> Option<u64> {
            {
                let g = lock(&self.inner);
                if g.2 == seq {
                    return Some(g.0.digest());
                }
            }
            let start = seq.checked_sub(9)?;
            let b = self.read_from(start, 9).ok()?;
            (b.len() == 9 && b[0] == TAG_DIGEST).then(|| {
                let mut d = [0; 8];
                d.copy_from_slice(&b[1..9]);
                u64::from_le_bytes(d)
            })
        }
    }

    pub(crate) fn pane(ring: usize) -> Arc<TestPane> {
        TestPane::new(ring)
    }

    #[test]
    fn core_pane_snapshots_at_the_ring_head() {
        let t = Arc::new(Mutex::new(Terminal::new(Default::default())));
        lock(&t).advance(b"core pane");
        let tap = Arc::new(StreamTap::new(crabitty_core::stream::RingConfig::default()));
        let core = CorePane::new(t.clone(), tap, Instance(4));
        let snap = core.snapshot(Some(10), SAVED_STATE_VERSION).unwrap();
        assert_eq!(snap.seq, 0);
        assert_eq!(core.instance(), Instance(4));
        assert_eq!(core.digest_at(0), Some(lock(&t).digest()));
        assert_eq!(core.digest_at(5), None);
        assert!(core.snapshot(None, 3).is_none());
        let page = core.history_page(u64::MAX, 10);
        assert!(page.rows.is_empty());
    }

    fn cfg() -> StreamConfig {
        StreamConfig {
            limits: Limits::default(),
            saved_state_version: SAVED_STATE_VERSION,
            same_conformance: true,
            images: true,
            history_rows: 1000,
        }
    }

    /// Decodes every frame `enc` has queued.
    pub(crate) fn drain(enc: &mut Encoder) -> Vec<Message> {
        let mut d = Decoder::new(Limits::default());
        d.set_features(features::OFFERED);
        let mut out = Vec::new();
        let mut buf = Vec::new();
        while enc.next_frame(&mut buf).is_some() {}
        d.push(&buf).unwrap();
        while let Some(m) = d.next().unwrap() {
            out.push(m);
        }
        out
    }

    fn full_state(t: &Terminal) -> SavedState {
        t.save_state(&SaveOptions { history_rows: None })
    }

    /// Restores a byte-mode snapshot and applies records, as a mirror does.
    pub(crate) fn mirror(container: &[u8]) -> Terminal {
        let d = snapshot::decode(container, &Limits::default()).unwrap();
        Terminal::restore_state(&d.state, Default::default()).unwrap()
    }

    pub(crate) fn apply(t: &mut Terminal, records: &[u8]) {
        for r in RecordReader::new(records) {
            match r.unwrap().1 {
                Record::Data(b) => t.advance(b),
                Record::Resized {
                    cols,
                    rows,
                    cell_w,
                    cell_h,
                } => {
                    t.resize(crabitty_vt_core::Size::new(cols, rows));
                    t.set_cell_pixels(cell_w, cell_h);
                }
                Record::Digest(_) => {}
                Record::ImageUploadAborted => {
                    t.abort_image_upload();
                }
            }
        }
    }

    #[test]
    fn snapshot_then_records_give_the_daemon_state_exactly() {
        let core = pane(1 << 20);
        core.feed(b"first line\r\n\x1b[31mred\x1b[0m\r\n");
        let mut s = Streams::new(cfg());
        let mut enc = Encoder::new(256 << 10, true);
        s.subscribe(Subscription {
            pane: PaneId(1),
            source: core.clone(),
            mode: SubscribeMode::Auto,
            resume: None,
        });
        assert!(s.produce(&mut enc, &|_| 7, Instant::now()).is_empty());
        core.feed(b"more output\r\n\x1b[2J\x1b[Hcleared");
        core.resize(100, 30, 9, 18);
        core.feed(b" after resize");
        assert!(s.produce(&mut enc, &|_| 7, Instant::now()).is_empty());
        let msgs = drain(&mut enc);
        let Message::Stream(StreamMsg::Snapshot {
            seq,
            container,
            input_ack,
            mode: SnapshotMode::Bytes,
            ..
        }) = &msgs[0]
        else {
            panic!("{msgs:?}")
        };
        assert_eq!(*input_ack, 7);
        let mut m = mirror(container);
        let mut at = *seq;
        for msg in &msgs[1..] {
            let Message::Stream(StreamMsg::Output { seq, records, .. }) = msg else {
                panic!("{msg:?}")
            };
            assert_eq!(*seq, at, "records are contiguous");
            apply(&mut m, records);
            at += records.len() as u64;
        }
        assert_eq!(at, core.head());
        assert_eq!(full_state(&m), core.state());
    }

    #[test]
    fn credits_hold_records_until_acked_and_a_laggard_is_skipped() {
        let core = pane(8 << 20);
        let mut s = Streams::new(cfg());
        let mut enc = Encoder::new(1 << 20, false);
        let p = PaneId(1);
        s.subscribe(Subscription {
            pane: p,
            source: core.clone(),
            mode: SubscribeMode::Auto,
            resume: None,
        });
        s.produce(&mut enc, &|_| 0, Instant::now());
        let snap = drain(&mut enc);
        assert!(matches!(
            snap[0],
            Message::Stream(StreamMsg::Snapshot { .. })
        ));
        // 1.2 MiB of output in bursts the scheduler keeps up with (it polls
        // every few milliseconds): only the 1 MiB pane window goes out, and
        // the backlog stays under the skip threshold.
        let line = [b'x'; 1024];
        for _ in 0..20 {
            for _ in 0..60 {
                core.feed(&line);
            }
            s.produce(&mut enc, &|_| 0, Instant::now());
            drain(&mut enc);
        }
        let out = s.outstanding();
        assert!(
            out <= 1 << 20 && out > (1 << 20) - crate::credits::RECORD_MAX_BYTES,
            "{out}"
        );
        assert_eq!(s.stats().skips, 0);
        // An ack frees credit; more records follow.
        let sent_before = s.stats().record_bytes;
        s.ack(p, Instance(1), sent_before / 2).unwrap();
        s.produce(&mut enc, &|_| 0, Instant::now());
        assert!(s.stats().record_bytes > sent_before);
        // An ack beyond what was sent closes the connection.
        assert!(s.ack(p, Instance(1), u64::MAX).is_err());
        // The client never acks again; output runs far ahead: skipped to a
        // snapshot at the head.
        for _ in 0..4096 {
            core.feed(&line);
        }
        for _ in 0..4 {
            s.produce(&mut enc, &|_| 0, Instant::now());
        }
        assert_eq!(s.stats().skips, 1);
        assert_eq!(s.stats().snapshots, 2);
        let msgs = drain(&mut enc);
        let last_snap = msgs
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::Stream(StreamMsg::Snapshot { seq, .. }) => Some(*seq),
                _ => None,
            })
            .unwrap();
        assert_eq!(last_snap, core.head());
        assert_eq!(s.outstanding(), 0);
    }

    /// A pane further behind than one pass's batch is still work once the
    /// pass's frames are out (the scheduler goes on without a wake); a
    /// pane caught up, or waiting for credits, is not (no spin).
    #[test]
    fn work_left_after_one_batch_is_reported_until_sent_or_out_of_credits() {
        let core = pane(8 << 20);
        let mut s = Streams::new(cfg());
        let mut enc = Encoder::new(1 << 20, false);
        let p = PaneId(1);
        s.subscribe(Subscription {
            pane: p,
            source: core.clone(),
            mode: SubscribeMode::Auto,
            resume: None,
        });
        assert!(s.has_work(), "the first snapshot is owed");
        s.produce(&mut enc, &|_| 0, Instant::now());
        drain(&mut enc);
        assert!(!s.has_work(), "caught up");
        // 600 KiB in one go: more than one batch, less than the window.
        let line = [b'y'; 1024];
        for _ in 0..600 {
            core.feed(&line);
        }
        assert!(s.has_work());
        s.produce(&mut enc, &|_| 0, Instant::now());
        drain(&mut enc);
        assert!(s.has_work(), "one batch sent, more is owed");
        let mut passes = 1;
        while s.has_work() {
            s.produce(&mut enc, &|_| 0, Instant::now());
            drain(&mut enc);
            passes += 1;
            assert!(passes < 10, "no progress");
        }
        assert_eq!(s.stats().record_bytes, core.head() - s.panes[&p].acked);
        // Up to the 1 MiB window, then past it: what is left waits for an
        // ack (no work, no spin, no skip).
        let skips = s.stats().skips;
        let window = Limits::default().pane_window as u64;
        while core.head() - s.panes[&p].acked < window + 50 * 1024 {
            core.feed(&line[..512]);
            while s.has_work() {
                s.produce(&mut enc, &|_| 0, Instant::now());
                drain(&mut enc);
                passes += 1;
                assert!(passes < 10_000, "no progress");
            }
        }
        assert!(!s.has_work());
        assert!(s.panes[&p].next < core.head(), "credits hold the rest");
        assert_eq!(s.stats().skips, skips);
    }

    #[test]
    fn a_respawned_pane_gets_a_snapshot_of_its_new_instance() {
        let core = pane(1 << 20);
        let mut s = Streams::new(cfg());
        let mut enc = Encoder::new(1 << 20, false);
        s.subscribe(Subscription {
            pane: PaneId(1),
            source: core.clone(),
            mode: SubscribeMode::Auto,
            resume: None,
        });
        s.produce(&mut enc, &|_| 0, Instant::now());
        drain(&mut enc);
        core.respawn(Instance(2));
        core.feed(b"new shell");
        s.produce(&mut enc, &|_| 0, Instant::now());
        let msgs = drain(&mut enc);
        assert!(
            matches!(
                msgs[0],
                Message::Stream(StreamMsg::Snapshot {
                    instance: Instance(2),
                    ..
                })
            ),
            "{msgs:?}"
        );
        // Acks of the old instance are ignored.
        s.ack(PaneId(1), Instance(1), 1).unwrap();
    }

    #[test]
    fn overwritten_positions_skip_to_a_snapshot() {
        let core = pane(0);
        let mut s = Streams::new(cfg());
        let mut enc = Encoder::new(1 << 20, false);
        s.subscribe(Subscription {
            pane: PaneId(1),
            source: core.clone(),
            mode: SubscribeMode::Auto,
            resume: None,
        });
        s.produce(&mut enc, &|_| 0, Instant::now());
        // The minimum ring holds one maximal record: three overwrite the
        // first before it is read.
        for _ in 0..3 {
            core.feed(&[b'y'; 60_000]);
        }
        s.produce(&mut enc, &|_| 0, Instant::now());
        assert_eq!(s.stats().skips, 1);
    }

    #[test]
    fn resume_replays_only_when_the_conditions_hold() {
        let core = pane(1 << 20);
        core.feed(b"hello");
        core.append_digest();
        let at = core.head();
        let digest = core.digest_at(at).unwrap();
        core.feed(b" world");
        let rp = |seq, digest| ResumePane {
            pane: PaneId(1),
            instance: Instance(1),
            applied_seq: seq,
            digest,
        };
        for (r, replay) in [
            (rp(at, digest), true),
            (rp(at, 0), true),
            (rp(at, digest ^ 1), false),
            (rp(at + 1, 0), false),
            (
                ResumePane {
                    instance: Instance(2),
                    ..rp(at, 0)
                },
                false,
            ),
        ] {
            let mut s = Streams::new(cfg());
            let mut enc = Encoder::new(1 << 20, false);
            s.subscribe(Subscription {
                pane: PaneId(1),
                source: core.clone(),
                mode: SubscribeMode::Auto,
                resume: Some(r),
            });
            s.produce(&mut enc, &|_| 0, Instant::now());
            s.produce(&mut enc, &|_| 0, Instant::now());
            let msgs = drain(&mut enc);
            let first = &msgs[0];
            if replay {
                assert!(
                    matches!(first, Message::Stream(StreamMsg::Output { seq, .. }) if *seq == at),
                    "{r:?}: {first:?}"
                );
            } else if r.applied_seq == at + 1 {
                // Inside a record: the ring refuses it, a snapshot follows.
                assert_eq!(s.stats().skips, 1, "{r:?}");
                assert!(
                    matches!(first, Message::Stream(StreamMsg::Snapshot { .. })),
                    "{r:?}: {first:?}"
                );
            } else {
                assert!(
                    matches!(first, Message::Stream(StreamMsg::Snapshot { .. })),
                    "{r:?}: {first:?}"
                );
            }
        }
        // A conformance difference streams screens instead.
        let mut s = Streams::new(StreamConfig {
            same_conformance: false,
            ..cfg()
        });
        let mut enc = Encoder::new(1 << 20, false);
        s.subscribe(Subscription {
            pane: PaneId(1),
            source: core,
            mode: SubscribeMode::Auto,
            resume: Some(rp(at, digest)),
        });
        s.produce(&mut enc, &|_| 0, Instant::now());
        assert!(matches!(
            drain(&mut enc)[0],
            Message::Stream(StreamMsg::Snapshot {
                mode: SnapshotMode::Screens,
                ..
            })
        ));
    }

    #[test]
    fn screen_mode_sends_paced_acknowledged_snapshots() {
        let core = pane(1 << 20);
        let mut s = Streams::new(cfg());
        let mut enc = Encoder::new(1 << 20, false);
        let p = PaneId(1);
        s.subscribe(Subscription {
            pane: p,
            source: core.clone(),
            mode: SubscribeMode::Screens,
            resume: None,
        });
        let t = Instant::now();
        s.produce(&mut enc, &|_| 0, t);
        let first = drain(&mut enc);
        let Message::Stream(StreamMsg::Snapshot { seq, .. }) = first[0] else {
            panic!()
        };
        core.feed(b"x");
        // Not acknowledged yet: nothing.
        s.produce(&mut enc, &|_| 0, t + std::time::Duration::from_millis(100));
        assert!(drain(&mut enc).is_empty());
        s.ack(p, Instance(1), seq).unwrap();
        s.produce(&mut enc, &|_| 0, t + std::time::Duration::from_millis(100));
        let next = drain(&mut enc);
        assert!(matches!(
            next[0],
            Message::Stream(StreamMsg::Snapshot {
                mode: SnapshotMode::Screens,
                ..
            })
        ));
        assert_eq!(s.stats().snapshots, 2);
    }

    #[test]
    fn history_pages_answer_within_caps_and_mark_stale_epochs() {
        let core = pane(1 << 20);
        for i in 0..300 {
            core.feed(format!("line {i}\r\n").as_bytes());
        }
        let l = Limits::default();
        let epoch = core.history_page(u64::MAX, 0).geometry_epoch;
        let page = history_message(PaneId(1), core.as_ref(), epoch, u64::MAX, 5000, &l).unwrap();
        let BulkMsg::HistoryPage {
            stale, container, ..
        } = &page
        else {
            panic!()
        };
        assert!(!stale);
        let p = snapshot::decode_page(container, &l).unwrap();
        assert!(!p.rows.is_empty() && p.rows.len() <= l.history_rows);
        assert_eq!(p.geometry_epoch, epoch);
        let stale_page =
            history_message(PaneId(1), core.as_ref(), epoch + 1, u64::MAX, 10, &l).unwrap();
        let BulkMsg::HistoryPage {
            stale, container, ..
        } = &stale_page
        else {
            panic!()
        };
        assert!(*stale);
        assert!(
            snapshot::decode_page(container, &l)
                .unwrap()
                .rows
                .is_empty()
        );
        // A byte cap smaller than the page halves the rows until it fits.
        let small = Limits {
            history_bytes: 600,
            ..Limits::default()
        };
        let BulkMsg::HistoryPage { container, .. } =
            history_message(PaneId(1), core.as_ref(), epoch, u64::MAX, 2000, &small).unwrap()
        else {
            panic!()
        };
        assert!(container.len() <= 600);
    }

    #[test]
    fn history_requests_need_a_subscription_and_a_short_queue() {
        let core = pane(1 << 20);
        let mut s = Streams::new(cfg());
        assert!(s.request_history(PaneId(1), 0, 0, 10).is_err());
        s.subscribe(Subscription {
            pane: PaneId(1),
            source: core,
            mode: SubscribeMode::Auto,
            resume: None,
        });
        for _ in 0..HISTORY_QUEUE {
            s.request_history(PaneId(1), 0, 0, 10).unwrap();
        }
        assert!(matches!(
            s.request_history(PaneId(1), 0, 0, 10),
            Err(Refusal {
                code: ErrorCode::Limited,
                ..
            })
        ));
    }

    #[test]
    fn snapshots_over_the_cap_shrink_history() {
        let core = pane(1 << 20);
        for i in 0..2000 {
            core.feed(format!("history line number {i:05} with some text\r\n").as_bytes());
        }
        let full = Limits::default();
        let (StreamMsg::Snapshot { container: big, .. }, _, _) = snapshot_message(
            PaneId(1),
            core.as_ref(),
            SnapshotMode::Bytes,
            1000,
            SAVED_STATE_VERSION,
            0,
            &full,
        )
        .unwrap() else {
            panic!()
        };
        let cap = big.len() / 3;
        let small = Limits {
            snapshot_bytes: cap,
            ..Limits::default()
        };
        let (StreamMsg::Snapshot { container, .. }, _, _) = snapshot_message(
            PaneId(1),
            core.as_ref(),
            SnapshotMode::Bytes,
            1000,
            SAVED_STATE_VERSION,
            0,
            &small,
        )
        .unwrap() else {
            panic!()
        };
        assert!(container.len() <= cap);
        let tiny = Limits {
            snapshot_bytes: 10,
            ..Limits::default()
        };
        assert!(
            snapshot_message(
                PaneId(1),
                core.as_ref(),
                SnapshotMode::Bytes,
                1000,
                SAVED_STATE_VERSION,
                0,
                &tiny,
            )
            .is_err()
        );
        // A failing pane is ended with PaneGone{Failed}, the others go on.
        let mut s = Streams::new(StreamConfig {
            limits: tiny,
            ..cfg()
        });
        let mut enc = Encoder::new(1 << 20, false);
        s.subscribe(Subscription {
            pane: PaneId(1),
            source: core,
            mode: SubscribeMode::Auto,
            resume: None,
        });
        assert_eq!(s.produce(&mut enc, &|_| 0, Instant::now()).len(), 1);
        assert!(!s.subscribed(PaneId(1)));
        assert!(matches!(
            drain(&mut enc)[0],
            Message::Stream(StreamMsg::PaneGone {
                reason: GoneReason::Failed,
                ..
            })
        ));
    }

    #[test]
    fn older_saved_state_versions_are_sent_to_older_clients() {
        let core = pane(1 << 20);
        core.feed(b"x");
        for v in [6, 5, 4] {
            let (StreamMsg::Snapshot { container, .. }, _, _) = snapshot_message(
                PaneId(1),
                core.as_ref(),
                SnapshotMode::Bytes,
                10,
                v,
                0,
                &Limits::default(),
            )
            .unwrap() else {
                panic!()
            };
            let d = snapshot::decode(&container, &Limits::default()).unwrap();
            assert_eq!(d.state.version, v);
        }
        assert!(
            snapshot_message(
                PaneId(1),
                core.as_ref(),
                SnapshotMode::Bytes,
                10,
                3,
                0,
                &Limits::default()
            )
            .is_err()
        );
    }

    fn blob(n: usize, b: u8) -> (BlobRef, Vec<u8>) {
        (
            BlobRef {
                sha256: [b; 32],
                len: n as u64,
            },
            vec![b; n],
        )
    }

    #[test]
    fn blob_store_and_pusher_respect_the_outstanding_cap() {
        let mut st = BlobStore::new(100);
        let kept = st.set_pane(PaneId(1), vec![blob(60, 1), blob(60, 2), blob(30, 3)]);
        assert_eq!(kept.len(), 2, "the second does not fit");
        assert_eq!(st.bytes(), 90);
        assert!(st.get(&[2; 32]).is_none());
        // Shared between panes, freed with the last.
        st.set_pane(PaneId(2), vec![blob(60, 1)]);
        st.forget_pane(PaneId(1));
        assert!(st.get(&[1; 32]).is_some());
        assert!(st.get(&[3; 32]).is_none());
        st.forget_pane(PaneId(2));
        assert_eq!(st.bytes(), 0);

        let mut p = BlobPusher::new(200_000);
        assert!(p.push([1; 32], Arc::new(vec![1; 150_000])));
        assert!(p.push([1; 32], Arc::new(vec![1; 150_000])), "deduplicated");
        assert!(!p.push([2; 32], Arc::new(vec![2; 60_000])), "over the cap");
        let mut total = 0;
        let mut chunks = 0;
        while let Some(BulkMsg::BlobChunk {
            offset,
            total: t,
            bytes,
            ..
        }) = p.next_chunk()
        {
            assert_eq!(offset, total);
            assert_eq!(t, 150_000);
            assert!(bytes.len() <= BLOB_CHUNK_MAX);
            total += bytes.len() as u64;
            chunks += 1;
        }
        assert_eq!((total, chunks), (150_000, 3));
        assert_eq!(p.outstanding(), 0);
        assert!(p.push([2; 32], Arc::new(vec![2; 60_000])));
    }

    #[test]
    fn blob_requests_for_unknown_or_too_many_blobs_are_refused() {
        let mut s = Streams::new(StreamConfig {
            limits: Limits {
                blob_outstanding: 100,
                ..Limits::default()
            },
            ..cfg()
        });
        assert!(matches!(
            s.request_blob([9; 32]),
            Err(Refusal {
                code: ErrorCode::NotFound,
                ..
            })
        ));
        s.store.set_pane(PaneId(1), vec![blob(80, 1)]);
        s.request_blob([1; 32]).unwrap();
        // The store forgets pane 1; its blob is still being pushed.
        s.store.forget_pane(PaneId(1));
        s.store.set_pane(PaneId(2), vec![blob(30, 2)]);
        assert!(matches!(
            s.request_blob([2; 32]),
            Err(Refusal {
                code: ErrorCode::Limit,
                ..
            })
        ));
    }
}
