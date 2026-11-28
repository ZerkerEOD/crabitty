//! A pane's mirror (spec 6.5 to 6.9; WP-MIRROR): a vt-core engine in
//! `EngineRole::Mirror`, restored from a snapshot with a `Config` built
//! from the daemon's engine parameters, fed with records, acknowledging
//! within its credits, resyncing on a digest mismatch.
//!
//! The mirror is a state machine without IO: the connection hands it what
//! arrived for its pane (snapshots, `Output` records, history pages, blob
//! bytes) and sends what it asks for (acks, [`MirrorRequest`]s, history
//! requests, blob requests).
//!
//! **Byte mode** (the daemon's conformance revision is this build's and
//! every engine parameter is adopted unchanged): the snapshot is restored
//! exactly and every record applied in order (`Data` through `advance`,
//! `Resized` as `resize` plus `set_cell_pixels`, `ImageUploadAborted` as
//! `abort_image_upload`), so the engine equals the daemon's. `Digest`
//! records prove it; a mismatch stops the mirror until a fresh snapshot
//! ([`MirrorRequest::Resync`]). A mirror never runs an upload-stall timer of
//! its own: the daemon's abort arrives as a record.
//!
//! **Screen mode** (the daemon sent a screen-mode snapshot, or the
//! parameters or the revision cannot be adopted): every snapshot is
//! restored with `RestoreMode::Display` and replaces the screen; records
//! are ignored; [`MirrorRequest::ScreenMode`] asks the connection to
//! subscribe the pane with `Subscribe{mode: Screens}`.
//!
//! The daemon is untrusted (spec 6.13, threat model F1): records, snapshots,
//! pages and blobs are checked against their caps before anything changes,
//! and the engine validates every restored value.
//!
//! **The GUI's pane.** [`Mirror::open_with_pane`] builds the core's
//! [`Pane`] over the restored engine (the connection supplies the remote
//! `PaneSource`, `owns_geometry() == false`); the mirror then feeds `Data`
//! records through the pane's [`PaneInput`], so engine events, wakes, image
//! decoding (the client's own decoder pool, ADR 0129) and plugin taps work
//! as for a local pane. A mirror opened with [`Mirror::new`] or
//! [`Mirror::open`] has no pane: it drives the engine directly and keeps
//! its events for [`Mirror::take_events`] (the in-terminal client, tests);
//! its embedder decodes images (`Terminal::take_image_decodes`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crabitty_core::{Pane, PaneInput};
use crabitty_session_proto::ids::Instance;
use crabitty_session_proto::msg::SnapshotMode;
use crabitty_session_proto::overview::PEEK_CONTAINER_MAX;
use crabitty_session_proto::records::{Record, RecordReader};
use crabitty_session_proto::snapshot::{self, BlobRef, Decoded};
use crabitty_session_proto::{Limits, ProtoError};
use crabitty_vt_core::config::{EngineRole, MAX_COLS, MAX_ROWS};
use crabitty_vt_core::snapshot::{
    DeferredPayload, RestoreError, RestoreMode, SavedHistoryPage, SavedImageData,
};
use crabitty_vt_core::{CONFORMANCE_REV, Config, Event, Size, Terminal};

use crate::blobs::{BlobCache, VerifiedBlob};
use crate::history::{HistoryPager, PAGE_ROWS, PageCheck};

/// Record bytes applied after which an ack is due at once (spec 6.9).
pub const ACK_BYTES: u64 = 64 << 10;

/// An ack is sent at most this long after applying anything (spec 6.9).
pub const ACK_DELAY: Duration = Duration::from_millis(50);

/// Engine events a mirror without a pane keeps for
/// [`Mirror::take_events`]; older ones are dropped beyond it (our choice).
pub const EVENT_QUEUE: usize = 1024;

/// Why a mirror refused an update (each is a reason to resync or close).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirrorError {
    /// A record or snapshot over its cap or malformed.
    Protocol(crabitty_session_proto::ProtoError),
    /// The engine refused the restored state.
    Restore(crabitty_vt_core::snapshot::RestoreError),
    /// Records for another instance or not at the expected `seq`.
    OutOfOrder,
    /// The daemon's digest differs from the mirror's: resync.
    Diverged,
    /// Not implemented by this build (WP-0 skeleton; no longer returned).
    Unsupported,
}

impl std::fmt::Display for MirrorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(e) => e.fmt(f),
            Self::Restore(e) => write!(f, "the pane's state was refused: {e:?}"),
            Self::OutOfOrder => f.write_str("records out of order"),
            Self::Diverged => {
                f.write_str("the pane's copy here no longer matches the background session service")
            }
            Self::Unsupported => f.write_str("not implemented"),
        }
    }
}

impl std::error::Error for MirrorError {}

/// What a mirror asks its connection to send or do
/// ([`Mirror::take_requests`]); acks, history and blob requests have their
/// own calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MirrorRequest {
    /// Send `ResyncRequest{pane}` (a digest mismatch, a refused snapshot,
    /// or history that a reflow left out of line with the daemon's).
    Resync,
    /// Subscribe the pane again with `Subscribe{mode: Screens}`: this
    /// build cannot replay the daemon's engine byte for byte.
    ScreenMode,
    /// A second snapshot in a row was refused: close the connection
    /// (spec 6.13).
    Close,
}

/// Why a mirror is in screen mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScreenReason {
    /// The daemon sent a screen-mode snapshot.
    Daemon,
    /// This build's hard maxima would change an engine parameter.
    Params,
    /// The daemon's engine has another conformance revision (or a saved
    /// state version this build cannot restore exactly).
    Revision,
}

/// The verdict on a refused snapshot (spec 6.13: refuse, resync once, then
/// close).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GateVerdict {
    /// Ask for a fresh snapshot.
    Resync,
    /// Close the connection.
    Close,
}

/// Counts refused snapshots in a row for one pane (spec 6.13). A mirror
/// holds one; a connection uses one per pane until the pane's first
/// snapshot was accepted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnapshotGate {
    refused: u32,
}

impl SnapshotGate {
    /// A snapshot was refused.
    pub fn refused(&mut self) -> GateVerdict {
        self.refused += 1;
        if self.refused >= 2 {
            GateVerdict::Close
        } else {
            GateVerdict::Resync
        }
    }

    /// A snapshot was accepted.
    pub fn accepted(&mut self) {
        self.refused = 0;
    }

    /// Decodes a snapshot container under `limits`; a refusal is counted.
    ///
    /// # Errors
    /// The decoder's error and what to do about it.
    pub fn decode(
        &mut self,
        container: &[u8],
        limits: &Limits,
    ) -> Result<Decoded, (MirrorError, GateVerdict)> {
        snapshot::decode(container, limits).map_err(|e| (MirrorError::Protocol(e), self.refused()))
    }
}

/// How a mirror is opened.
#[derive(Clone, Debug)]
pub struct MirrorSetup {
    /// This client's own configuration: the policies that stay the
    /// client's (replies, clipboard, colours, identity). The role is set to
    /// `Mirror`; the state-affecting parameters come from the snapshot.
    pub local: Config,
    /// The pane's instance (from the `Snapshot` message).
    pub instance: Instance,
    /// The snapshot's mode.
    pub mode: SnapshotMode,
    /// The caps applied to what the daemon sends (spec 6.13).
    pub limits: Limits,
}

impl MirrorSetup {
    /// Byte mode, instance 0, the default caps.
    #[must_use]
    pub fn new(local: Config) -> Self {
        Self {
            local,
            instance: Instance(0),
            mode: SnapshotMode::Bytes,
            limits: Limits::default(),
        }
    }
}

/// Counters (for logs and tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MirrorStats {
    /// Snapshots restored.
    pub snapshots: u64,
    /// Snapshots refused.
    pub refused_snapshots: u64,
    /// `Digest` records that matched.
    pub digests: u64,
    /// Digest mismatches.
    pub diverged: u64,
    /// `Output` messages ignored (screen mode, or waiting for a snapshot).
    pub ignored_outputs: u64,
    /// History pages refused.
    pub refused_pages: u64,
    /// Engine events dropped beyond [`EVENT_QUEUE`] (no pane).
    pub dropped_events: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlobSlot {
    Waiting,
    Filled,
    /// Over its cap: the image stays a placeholder.
    Refused,
}

enum Feed {
    Bare(VecDeque<Event>),
    Pane(Box<PaneInput>),
}

/// One mirrored pane.
pub struct Mirror {
    terminal: Arc<Mutex<Terminal>>,
    feed: Feed,
    local: Config,
    limits: Limits,
    instance: Instance,
    mode: SnapshotMode,
    screen: Option<ScreenReason>,
    seq: u64,
    acked: u64,
    unacked_since: Option<Instant>,
    /// The screen shown last (screen mode) is not acknowledged yet: the
    /// daemon sends the next screen only after its ack (spec 6.5, 6.9),
    /// the first screen of an instance included.
    ack_screen: bool,
    /// A snapshot was asked for (divergence, refusal): records are ignored.
    awaiting: bool,
    blobs: Vec<BlobRef>,
    slots: Vec<BlobSlot>,
    pager: HistoryPager,
    /// The scrollback's row ids are the daemon's (false after a resize
    /// while the daemon held rows the mirror did not).
    aligned: bool,
    resync_asked: bool,
    requests: Vec<MirrorRequest>,
    gate: SnapshotGate,
    stats: MirrorStats,
}

impl std::fmt::Debug for Mirror {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mirror")
            .field("instance", &self.instance)
            .field("seq", &self.seq)
            .field("screen", &self.screen)
            .field("awaiting", &self.awaiting)
            .field("pane", &matches!(self.feed, Feed::Pane(_)))
            .finish_non_exhaustive()
    }
}

struct Restored {
    terminal: Terminal,
    screen: Option<ScreenReason>,
}

/// Restores `d` as spec 6.5 says: exactly when the revision and every
/// parameter can be adopted and the daemon sent bytes, else for display.
fn restore(d: &Decoded, local: &Config, mode: SnapshotMode) -> Result<Restored, MirrorError> {
    let base = Config {
        role: EngineRole::Mirror,
        ..local.clone()
    };
    let (config, adopted) = base.with_engine_params(&d.params);
    let mut screen = if mode == SnapshotMode::Screens {
        Some(ScreenReason::Daemon)
    } else if !adopted {
        Some(ScreenReason::Params)
    } else if d.state.conformance_rev != CONFORMANCE_REV {
        Some(ScreenReason::Revision)
    } else {
        None
    };
    if screen.is_none() {
        match Terminal::restore_state_mode(&d.state, config.clone(), RestoreMode::Exact) {
            Ok(terminal) => {
                return Ok(Restored {
                    terminal,
                    screen: None,
                });
            }
            Err(RestoreError::ConformanceRev(_) | RestoreError::Version(_)) => {
                screen = Some(ScreenReason::Revision);
            }
            Err(e) => return Err(MirrorError::Restore(e)),
        }
    }
    let terminal = Terminal::restore_state_mode(&d.state, config, RestoreMode::Display)
        .map_err(MirrorError::Restore)?;
    Ok(Restored { terminal, screen })
}

/// A terminal for display only, from the container of a peek
/// (`PanePeeked.container`: the visible screens of a pane in screen mode,
/// no history rows): the overview's preview.
///
/// `local` is the configuration a mirror uses (this client's own); the
/// engine is restored in the mirror's role, which sends no reply, for
/// display ([`RestoreMode::Display`]), with clipboard reads and writes
/// refused whatever `local` says. Nothing is fed to it afterwards, so no
/// program reaches it. The container is decoded under `limits` with its
/// size held to [`PEEK_CONTAINER_MAX`], which also bounds the cells it may
/// expand to (half the container's cap). Images it names stay
/// placeholders: a peek sends no blob.
///
/// # Errors
/// [`MirrorError::Protocol`] for a container over its cap or malformed,
/// [`MirrorError::Restore`] when the engine refuses the state.
pub fn preview_terminal(
    container: &[u8],
    local: &Config,
    limits: &Limits,
) -> Result<Terminal, MirrorError> {
    let capped = Limits {
        snapshot_bytes: limits.snapshot_bytes.min(PEEK_CONTAINER_MAX),
        ..limits.clone()
    };
    let d = snapshot::decode(container, &capped).map_err(MirrorError::Protocol)?;
    let local = Config {
        clipboard: crabitty_vt_core::config::ClipboardPolicy {
            write: crabitty_vt_core::config::ClipboardAccess::Deny,
            read: crabitty_vt_core::config::ClipboardAccess::Deny,
        },
        ..local.clone()
    };
    restore(&d, &local, SnapshotMode::Screens).map(|r| r.terminal)
}

/// Puts the rows of `old`'s scrollback older than `new`'s oldest row (and
/// not older than the daemon's oldest, `daemon_oldest`) in front of `new`'s:
/// history paged into a mirror survives the next snapshot of the same
/// instance and geometry epoch, as long as `old` holds the row right before
/// `new`'s oldest (no rows scrolled into the daemon's history between the
/// two that neither holds; such a gap drops the paged rows, which the pager
/// then fetches again). Returns the rows added.
fn carry_history(old: &Terminal, new: &mut Terminal, daemon_oldest: u64) -> usize {
    if old.primary_grid().geometry_epoch() != new.primary_grid().geometry_epoch() {
        return 0;
    }
    let mut added = 0;
    loop {
        let before = new.primary_grid().oldest_row_id().0;
        let room = before.saturating_sub(daemon_oldest);
        if room == 0 {
            break;
        }
        let n = usize::try_from(room.min(u64::from(PAGE_ROWS))).unwrap_or(0);
        let page = old.save_history_page(before, n);
        if page.rows.is_empty() {
            break;
        }
        match new.prepend_history(&page) {
            Ok(k) if k == page.rows.len() => added += k,
            Ok(k) => {
                added += k;
                break;
            }
            Err(_) => break,
        }
    }
    added
}

/// Every record of `records` is well formed and within its cap.
fn validate(records: &[u8]) -> Result<(), MirrorError> {
    for r in RecordReader::new(records) {
        let (_, r) = r.map_err(MirrorError::Protocol)?;
        if let Record::Resized { cols, rows, .. } = r
            && (!(1..=MAX_COLS).contains(&cols) || !(1..=MAX_ROWS).contains(&rows))
        {
            return Err(MirrorError::Protocol(ProtoError::Record("resized size")));
        }
    }
    Ok(())
}

fn lock(t: &Mutex<Terminal>) -> MutexGuard<'_, Terminal> {
    t.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Mirror {
    /// A mirror restored from a decoded byte-mode snapshot; `local` is this
    /// client's own configuration (policies that stay the client's own).
    /// No pane: see [`Mirror::open_with_pane`].
    ///
    /// # Errors
    /// [`MirrorError::Restore`] when the engine refuses the state.
    pub fn new(snapshot: Decoded, local: Config) -> Result<Self, MirrorError> {
        Self::open(snapshot, MirrorSetup::new(local))
    }

    /// A mirror without a pane (see the module documentation).
    ///
    /// # Errors
    /// [`MirrorError::Restore`] when the engine refuses the state.
    pub fn open(snapshot: Decoded, setup: MirrorSetup) -> Result<Self, MirrorError> {
        let r = restore(&snapshot, &setup.local, setup.mode)?;
        let screen = r.screen;
        let terminal = Arc::new(Mutex::new(r.terminal));
        Ok(Self::assemble(
            &snapshot,
            setup,
            screen,
            terminal,
            Feed::Bare(VecDeque::new()),
        ))
    }

    /// A mirror with the GUI's pane: `make` builds the pane over the
    /// restored engine, normally
    /// `|t| Pane::from_source(t, remote_source, waker)` with a source whose
    /// `engine_role()` is `Mirror` and `owns_geometry()` is `false`.
    ///
    /// # Errors
    /// [`MirrorError::Restore`] when the engine refuses the state (`make`
    /// is not called).
    pub fn open_with_pane(
        snapshot: Decoded,
        setup: MirrorSetup,
        make: impl FnOnce(Terminal) -> (Pane, PaneInput),
    ) -> Result<(Self, Pane), MirrorError> {
        let r = restore(&snapshot, &setup.local, setup.mode)?;
        let screen = r.screen;
        let (pane, input) = make(r.terminal);
        let terminal = pane.terminal().clone();
        let m = Self::assemble(
            &snapshot,
            setup,
            screen,
            terminal,
            Feed::Pane(Box::new(input)),
        );
        Ok((m, pane))
    }

    /// Decodes a pane's first snapshot container and opens a mirror without
    /// a pane, counting a refusal in `gate` (spec 6.13).
    ///
    /// # Errors
    /// Why it was refused and what to do about it.
    pub fn open_container(
        container: &[u8],
        setup: MirrorSetup,
        gate: &mut SnapshotGate,
    ) -> Result<Self, (MirrorError, GateVerdict)> {
        let d = gate.decode(container, &setup.limits)?;
        match Self::open(d, setup) {
            Ok(mut m) => {
                gate.accepted();
                m.gate = *gate;
                Ok(m)
            }
            Err(e) => Err((e, gate.refused())),
        }
    }

    fn assemble(
        snapshot: &Decoded,
        setup: MirrorSetup,
        screen: Option<ScreenReason>,
        terminal: Arc<Mutex<Terminal>>,
        feed: Feed,
    ) -> Self {
        let mut m = Self {
            terminal,
            feed,
            local: setup.local,
            limits: setup.limits,
            instance: setup.instance,
            mode: setup.mode,
            screen: None,
            seq: snapshot.seq,
            acked: snapshot.seq,
            unacked_since: None,
            ack_screen: false,
            awaiting: false,
            blobs: Vec::new(),
            slots: Vec::new(),
            pager: HistoryPager::default(),
            aligned: true,
            resync_asked: false,
            requests: Vec::new(),
            gate: SnapshotGate::default(),
            stats: MirrorStats::default(),
        };
        m.adopt(snapshot, screen);
        if screen.is_some() {
            m.ack_screen = true;
            m.unacked_since = Some(Instant::now());
        }
        m
    }

    /// Bookkeeping after a snapshot was restored into the engine.
    fn adopt(&mut self, snapshot: &Decoded, screen: Option<ScreenReason>) {
        self.stats.snapshots += 1;
        self.gate.accepted();
        self.screen = screen;
        if screen.is_some_and(|r| r != ScreenReason::Daemon) {
            self.ask(MirrorRequest::ScreenMode);
        }
        self.seq = snapshot.seq;
        self.awaiting = false;
        self.aligned = true;
        self.resync_asked = false;
        let (epoch, oldest, limits) = {
            let t = self.lock();
            let g = t.primary_grid();
            (
                g.geometry_epoch(),
                g.oldest_row_id().0,
                t.config().limits.images,
            )
        };
        let older = oldest.saturating_sub(snapshot.state.primary.oldest_row_id);
        self.pager = HistoryPager::new(epoch, oldest, older);

        // Blobs: each image's cap is the engine's per-image cap for what
        // the blob holds (decoded pixels or the transmitted payload) and
        // the connection's per-blob cap.
        self.blobs.clone_from(&snapshot.blobs);
        self.slots = vec![BlobSlot::Refused; self.blobs.len()];
        let mut referenced = vec![false; self.blobs.len()];
        let mut over = vec![false; self.blobs.len()];
        for img in &snapshot.state.images.images {
            if let SavedImageData::Deferred { tag, payload, len } = img.data {
                let Some(i) = usize::try_from(tag).ok().filter(|&i| i < self.blobs.len()) else {
                    continue;
                };
                let cap = match payload {
                    DeferredPayload::Rgba => limits.max_pixels.saturating_mul(4),
                    DeferredPayload::Encoded { .. } => limits.max_payload_bytes as u64,
                }
                .min(self.limits.blob_bytes);
                referenced[i] = true;
                over[i] |= len > cap || self.blobs[i].len > cap;
            }
        }
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if referenced[i] && !over[i] && self.blobs[i].len > 0 {
                *slot = BlobSlot::Waiting;
            }
        }
        self.changed();
    }

    fn lock(&self) -> MutexGuard<'_, Terminal> {
        lock(&self.terminal)
    }

    fn ask(&mut self, r: MirrorRequest) {
        if !self.requests.contains(&r) {
            self.requests.push(r);
        }
    }

    /// The engine changed outside `Data` records (a resize, a snapshot, a
    /// history page, image data): with a pane, the pane is marked dirty,
    /// its UI thread woken and newly runnable image decodes handed to the
    /// decoder (`PaneInput::engine_changed`); without one, the engine's
    /// events are queued.
    fn changed(&mut self) {
        match &mut self.feed {
            Feed::Pane(i) => i.engine_changed(),
            Feed::Bare(_) => self.drain_events(),
        }
    }

    fn drain_events(&mut self) {
        let Feed::Bare(q) = &mut self.feed else {
            return;
        };
        let mut t = lock(&self.terminal);
        let mut sink = Vec::new();
        t.take_replies(&mut sink);
        for e in t.drain_events() {
            if q.len() >= EVENT_QUEUE {
                q.pop_front();
                self.stats.dropped_events += 1;
            }
            q.push_back(e);
        }
    }

    // ---------------------------------------------------------- accessors

    /// The engine. The GUI's pane shares it; lock it briefly.
    #[must_use]
    pub fn terminal(&self) -> &Arc<Mutex<Terminal>> {
        &self.terminal
    }

    /// The stream position applied.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// The pane's instance.
    #[must_use]
    pub fn instance(&self) -> Instance {
        self.instance
    }

    /// Whether the mirror shows repeated snapshots instead of replaying
    /// records.
    #[must_use]
    pub fn is_screen_mode(&self) -> bool {
        self.screen.is_some()
    }

    /// Why the mirror is in screen mode.
    #[must_use]
    pub fn screen_reason(&self) -> Option<ScreenReason> {
        self.screen
    }

    /// Whether the mirror waits for a fresh snapshot and ignores records.
    #[must_use]
    pub fn awaiting_snapshot(&self) -> bool {
        self.awaiting
    }

    /// The engine's digest, for `Attach{resume}` (spec 6.10).
    #[must_use]
    pub fn digest(&self) -> u64 {
        self.lock().digest()
    }

    /// The connection the mirror was fed by was lost: its history request
    /// in flight will not be answered.
    pub fn connection_lost(&mut self) {
        self.pager.cancel();
    }

    /// Whether the mirror holds every scrollback row the daemon holds.
    #[must_use]
    pub fn history_complete(&self) -> bool {
        self.pager.complete()
    }

    /// Counters.
    #[must_use]
    pub fn stats(&self) -> MirrorStats {
        self.stats
    }

    /// The configuration this client asked for (before the daemon's
    /// parameters).
    #[must_use]
    pub fn local_config(&self) -> &Config {
        &self.local
    }

    /// What the mirror asks its connection to do, oldest first.
    pub fn take_requests(&mut self) -> Vec<MirrorRequest> {
        std::mem::take(&mut self.requests)
    }

    /// Engine events of a mirror without a pane, in order (a mirror with a
    /// pane delivers them to the pane).
    pub fn take_events(&mut self) -> Vec<Event> {
        match &mut self.feed {
            Feed::Bare(q) => q.drain(..).collect(),
            Feed::Pane(_) => Vec::new(),
        }
    }

    // ---------------------------------------------------------- records

    /// `Output{instance, seq, records}` arrived for this pane.
    ///
    /// # Errors
    /// [`MirrorError::OutOfOrder`] for another instance; otherwise as
    /// [`Mirror::apply_records`].
    pub fn apply_output(
        &mut self,
        instance: Instance,
        seq: u64,
        records: &[u8],
    ) -> Result<usize, MirrorError> {
        if instance != self.instance {
            return Err(MirrorError::OutOfOrder);
        }
        self.apply_records(seq, records)
    }

    /// Applies records starting at `seq`. Returns the bytes applied (0 when
    /// they are ignored: screen mode, or waiting for a snapshot).
    ///
    /// The whole buffer is checked first (spec 6.13: at most
    /// `Limits::output_bytes`, known tags, `Data` of 1 to 65 536 bytes,
    /// `Resized` within vt-core's size limits), so a malformed one changes
    /// nothing.
    ///
    /// # Errors
    /// [`MirrorError::Protocol`] (close the connection),
    /// [`MirrorError::OutOfOrder`] (not at the applied position), or
    /// [`MirrorError::Diverged`] (a digest mismatch: the records up to it
    /// were applied, the rest are dropped and a resync is asked for).
    pub fn apply_records(&mut self, seq: u64, records: &[u8]) -> Result<usize, MirrorError> {
        if records.len() > self.limits.output_bytes {
            return Err(MirrorError::Protocol(ProtoError::TooLarge {
                what: "output records",
                limit: self.limits.output_bytes as u64,
            }));
        }
        if self.screen.is_some() || self.awaiting {
            self.stats.ignored_outputs += 1;
            return Ok(0);
        }
        if seq != self.seq {
            return Err(MirrorError::OutOfOrder);
        }
        validate(records)?;
        let mut result = Ok(records.len());
        for r in RecordReader::new(records) {
            // Validated above: no error is left to meet.
            let Ok((at, r)) = r else {
                break;
            };
            match r {
                Record::Data(bytes) => self.feed_data(bytes),
                Record::Resized {
                    cols,
                    rows,
                    cell_w,
                    cell_h,
                } => {
                    let mut t = self.lock();
                    t.resize(Size::new(cols, rows));
                    t.set_cell_pixels(cell_w, cell_h);
                    drop(t);
                    // Every resize reflows the primary screen and numbers
                    // its rows afresh from the oldest one held (vt-core). On
                    // the daemon that includes rows this mirror does not
                    // hold, so the mirror's row ids (and, after a column
                    // change, its oldest rows) are no longer the daemon's.
                    if !self.pager.complete() {
                        self.aligned = false;
                    }
                }
                Record::Digest(d) => {
                    if self.lock().digest() == d {
                        self.stats.digests += 1;
                    } else {
                        self.stats.diverged += 1;
                        self.seq = seq + (at + r.encoded_len()) as u64;
                        self.awaiting = true;
                        self.ask(MirrorRequest::Resync);
                        result = Err(MirrorError::Diverged);
                        break;
                    }
                }
                Record::ImageUploadAborted => {
                    self.lock().abort_image_upload();
                }
            }
        }
        if result.is_ok() {
            self.seq = seq + records.len() as u64;
        }
        if self.seq != self.acked && self.unacked_since.is_none() {
            self.unacked_since = Some(Instant::now());
        }
        let (epoch, oldest) = {
            let t = self.lock();
            let g = t.primary_grid();
            (g.geometry_epoch(), g.oldest_row_id().0)
        };
        self.pager.held(epoch, oldest);
        self.changed();
        result
    }

    fn feed_data(&mut self, bytes: &[u8]) {
        match &mut self.feed {
            Feed::Pane(input) => input.feed(bytes),
            Feed::Bare(_) => {
                self.lock().advance(bytes);
                self.drain_events();
            }
        }
    }

    // ---------------------------------------------------------- acks

    /// The position to acknowledge now (`Ack{pane, instance, seq}`), if
    /// one is due: 64 KiB applied since the last ack, or 50 ms since
    /// anything was applied (spec 6.9). The mirror counts it as sent.
    pub fn ack_due(&mut self, now: Instant) -> Option<u64> {
        let since = self.unacked_since?;
        if self.seq == self.acked && !self.ack_screen {
            self.unacked_since = None;
            return None;
        }
        let bytes = self.seq.saturating_sub(self.acked);
        if self.ack_screen
            || bytes >= ACK_BYTES
            || now.saturating_duration_since(since) >= ACK_DELAY
        {
            self.acked = self.seq;
            self.unacked_since = None;
            self.ack_screen = false;
            return Some(self.seq);
        }
        None
    }

    /// When the next ack falls due at the latest (for the connection's
    /// timer).
    #[must_use]
    pub fn ack_deadline(&self) -> Option<Instant> {
        self.unacked_since.map(|t| t + ACK_DELAY)
    }

    // ---------------------------------------------------------- snapshots

    /// Replaces the state with a fresh snapshot (skip, resync, screen
    /// mode), in the mode and instance of the last snapshot.
    ///
    /// # Errors
    /// [`MirrorError::Restore`] when the engine refuses it (counted: see
    /// [`Mirror::apply_snapshot_mode`]).
    pub fn apply_snapshot(&mut self, snapshot: Decoded) -> Result<(), MirrorError> {
        self.apply_snapshot_mode(snapshot, self.instance, self.mode)
    }

    /// Replaces the state with a snapshot of `instance` in `mode`. History
    /// paged in earlier is kept when the instance and geometry epoch are
    /// the same and the rows are still the daemon's. A refused snapshot
    /// leaves the mirror as it was and asks for a resync, or, the second
    /// time in a row, for the connection to close (spec 6.13).
    ///
    /// # Errors
    /// [`MirrorError::Restore`].
    pub fn apply_snapshot_mode(
        &mut self,
        snapshot: Decoded,
        instance: Instance,
        mode: SnapshotMode,
    ) -> Result<(), MirrorError> {
        let r = match restore(&snapshot, &self.local, mode) {
            Ok(r) => r,
            Err(e) => {
                self.refuse_snapshot();
                return Err(e);
            }
        };
        let mut new = r.terminal;
        {
            let mut t = self.lock();
            if instance == self.instance && self.aligned {
                carry_history(&t, &mut new, snapshot.state.primary.oldest_row_id);
            }
            *t = new;
        }
        self.instance = instance;
        self.mode = mode;
        self.adopt(&snapshot, r.screen);
        if r.screen.is_some() {
            // Screen mode: tell the daemon which screen is shown, the
            // first of an instance too (it sends the next only after).
            self.ack_screen = true;
            self.unacked_since = Some(Instant::now());
        } else {
            // Credits restart at the snapshot's position (spec 6.9).
            self.acked = self.seq;
            self.unacked_since = None;
            self.ack_screen = false;
        }
        Ok(())
    }

    /// Decodes and applies a `Snapshot{instance, mode, container}` under
    /// the mirror's caps.
    ///
    /// # Errors
    /// As [`Mirror::apply_snapshot_mode`], and [`MirrorError::Protocol`]
    /// for a container that does not decode (counted the same way).
    pub fn receive_snapshot(
        &mut self,
        instance: Instance,
        mode: SnapshotMode,
        container: &[u8],
    ) -> Result<(), MirrorError> {
        match snapshot::decode(container, &self.limits) {
            Ok(d) => self.apply_snapshot_mode(d, instance, mode),
            Err(e) => {
                self.refuse_snapshot();
                Err(MirrorError::Protocol(e))
            }
        }
    }

    fn refuse_snapshot(&mut self) {
        self.stats.refused_snapshots += 1;
        match self.gate.refused() {
            GateVerdict::Resync => {
                self.awaiting = true;
                self.ask(MirrorRequest::Resync);
            }
            GateVerdict::Close => self.ask(MirrorRequest::Close),
        }
    }

    // ---------------------------------------------------------- history

    /// The next `HistoryRequest{epoch, before_row, max_rows}` when the view's
    /// top row (a row id of the primary screen) is `view_top_row`, if one is
    /// due (see [`HistoryPager::want`]). When a reflow left the scrollback
    /// out of line with the daemon's, asks for a resync instead (once): the
    /// fresh snapshot brings the daemon's rows and ids.
    pub fn want_history(&mut self, view_top_row: u64) -> Option<(u64, u64, u32)> {
        if !self.aligned {
            let oldest = self.lock().primary_grid().oldest_row_id().0;
            if view_top_row < oldest.saturating_add(crate::history::PREFETCH_ROWS)
                && !self.resync_asked
            {
                self.resync_asked = true;
                self.ask(MirrorRequest::Resync);
            }
            return None;
        }
        let (epoch, oldest) = {
            let t = self.lock();
            let g = t.primary_grid();
            (g.geometry_epoch(), g.oldest_row_id().0)
        };
        self.pager.held(epoch, oldest);
        self.pager.want(view_top_row)
    }

    /// Prepends a history page (already checked against the request; see
    /// [`Mirror::receive_page`]). Returns the rows added.
    ///
    /// # Errors
    /// [`MirrorError::Restore`] when the engine refuses it (another epoch,
    /// not adjacent, malformed rows); nothing changes.
    pub fn page(&mut self, page: &SavedHistoryPage) -> Result<usize, MirrorError> {
        let added = self
            .lock()
            .prepend_history(page)
            .map_err(MirrorError::Restore)?;
        self.pager
            .prepended(page.rows.len(), added, page.older_remaining);
        let (epoch, oldest) = {
            let t = self.lock();
            let g = t.primary_grid();
            (g.geometry_epoch(), g.oldest_row_id().0)
        };
        self.pager.held(epoch, oldest);
        self.changed();
        Ok(added)
    }

    /// `HistoryPage{epoch, first_row, stale, container}` arrived. A stale
    /// answer is dropped (the mirror asks again in the new epoch); a page
    /// over its caps (spec 6.13: 2000 rows, 8 MiB), with a header that
    /// contradicts its container, or not answering the request in flight is
    /// refused. Returns the rows added.
    ///
    /// # Errors
    /// [`MirrorError::Protocol`] or [`MirrorError::Restore`]: the page is
    /// refused (nothing changes; the mirror may ask again).
    pub fn receive_page(
        &mut self,
        epoch: u64,
        first_row: u64,
        stale: bool,
        container: &[u8],
    ) -> Result<usize, MirrorError> {
        let r = self.receive_page_inner(epoch, first_row, stale, container);
        if r.is_err() {
            self.stats.refused_pages += 1;
            self.pager.cancel();
        }
        r
    }

    fn receive_page_inner(
        &mut self,
        epoch: u64,
        first_row: u64,
        stale: bool,
        container: &[u8],
    ) -> Result<usize, MirrorError> {
        let unsolicited = MirrorError::Protocol(ProtoError::Malformed("unsolicited history page"));
        if stale {
            return match self.pager.answer(epoch, first_row, 0, true) {
                PageCheck::Stale => Ok(0),
                _ => Err(unsolicited),
            };
        }
        let page = snapshot::decode_page(container, &self.limits).map_err(MirrorError::Protocol)?;
        if page.geometry_epoch != epoch || page.first_row != first_row {
            return Err(MirrorError::Protocol(ProtoError::Malformed(
                "history page header",
            )));
        }
        match self.pager.answer(epoch, first_row, page.rows.len(), false) {
            PageCheck::Accept => self.page(&page),
            _ => Err(unsolicited),
        }
    }

    // ---------------------------------------------------------- blobs

    /// The blobs this mirror's images wait for, each once, within their
    /// caps (images whose blob is over its cap stay placeholders and are
    /// not listed).
    #[must_use]
    pub fn wanted_blobs(&self) -> Vec<BlobRef> {
        let mut out: Vec<BlobRef> = Vec::new();
        for (b, s) in self.blobs.iter().zip(&self.slots) {
            if *s == BlobSlot::Waiting && !out.iter().any(|o| o.sha256 == b.sha256) {
                out.push(*b);
            }
        }
        out
    }

    /// Supplies a blob's bytes to deferred images, after checking their
    /// SHA-256. Returns the images filled (0 for bytes that do not match).
    pub fn provide_blob(&mut self, sha256: &[u8; 32], bytes: Vec<u8>) -> usize {
        match VerifiedBlob::check(sha256, Arc::from(bytes)) {
            Some(v) => self.provide_verified(&v),
            None => 0,
        }
    }

    /// Supplies verified blob bytes to the deferred images that wait for
    /// them (`Terminal::provide_image_pixels`; RGBA of the wrong length or
    /// a payload the engine would not have stored marks the image failed).
    /// Returns the images filled.
    pub fn provide_verified(&mut self, blob: &VerifiedBlob) -> usize {
        let mut filled = 0;
        for i in 0..self.blobs.len() {
            if self.slots[i] != BlobSlot::Waiting
                || self.blobs[i].sha256 != *blob.sha256()
                || self.blobs[i].len != blob.len()
            {
                continue;
            }
            self.slots[i] = BlobSlot::Filled;
            filled += self
                .lock()
                .provide_image_pixels(i as u64, blob.bytes().to_vec());
        }
        if filled > 0 {
            self.changed();
        }
        filled
    }

    /// Fills deferred images from the cache. Returns the images filled.
    pub fn fill_from_cache(&mut self, cache: &BlobCache) -> usize {
        self.wanted_blobs()
            .iter()
            .filter_map(|b| cache.get_verified(&b.sha256))
            .map(|v| self.provide_verified(&v))
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_session_proto::records::append;
    use crabitty_session_proto::snapshot::{EncodeOptions, encode};
    use crabitty_vt_core::snapshot::SaveOptions;

    const FULL: SaveOptions = SaveOptions { history_rows: None };

    fn daemon() -> Terminal {
        Terminal::new(Config {
            size: Size::new(20, 5),
            ..Config::default()
        })
    }

    fn snap(t: &Terminal, seq: u64) -> Decoded {
        let e = encode(
            &t.save_state(&FULL),
            &t.engine_params(),
            &EncodeOptions {
                seq,
                ..EncodeOptions::default()
            },
        )
        .unwrap();
        snapshot::decode(&e.bytes, &Limits::default()).unwrap()
    }

    #[test]
    fn mirrors_move_between_threads() {
        fn send<T: Send>() {}
        send::<Mirror>();
        send::<crate::blobs::BlobFetcher>();
        fn shared<T: Send + Sync>() {}
        shared::<crate::blobs::BlobCache>();
    }

    #[test]
    fn records_replay_and_acks_fall_due() {
        let mut d = daemon();
        d.advance(b"hello\r\n");
        let mut m = Mirror::new(snap(&d, 100), Config::default()).unwrap();
        assert!(!m.is_screen_mode());
        assert_eq!(m.lock().config().role, EngineRole::Mirror);
        let mut recs = Vec::new();
        append(&mut recs, &Record::Data(b"world"));
        d.advance(b"world");
        append(&mut recs, &Record::Digest(d.digest()));
        assert_eq!(m.apply_records(99, &recs), Err(MirrorError::OutOfOrder));
        assert_eq!(
            m.apply_output(Instance(1), 100, &recs),
            Err(MirrorError::OutOfOrder)
        );
        assert_eq!(m.apply_records(100, &recs), Ok(recs.len()));
        assert_eq!(m.seq(), 100 + recs.len() as u64);
        assert_eq!(m.stats().digests, 1);
        let now = Instant::now();
        let deadline = m.ack_deadline().unwrap();
        assert!(deadline <= now + ACK_DELAY);
        assert_eq!(m.ack_due(deadline), Some(m.seq()));
        assert_eq!(m.ack_due(deadline + ACK_DELAY), None);
        assert!(m.take_requests().is_empty());
        assert_eq!(
            m.lock().save_state(&FULL),
            d.save_state(&FULL),
            "equal after replay"
        );
    }

    /// Screen mode (spec 6.5, 6.9): the daemon sends the next screen only
    /// after the client acknowledged the one it shows, the first screen of
    /// an instance included. A mirror that took the first screen as acked
    /// froze after one snapshot.
    #[test]
    fn every_screen_is_acknowledged_at_once_the_first_included() {
        let mut d = daemon();
        d.advance(b"one\r\n");
        let screen_of = |d: &Terminal, seq: u64| {
            let mut s = snap(d, seq);
            s.state.conformance_rev = crabitty_vt_core::CONFORMANCE_REV + 1;
            s
        };
        let mut m = Mirror::new(screen_of(&d, 7), Config::default()).unwrap();
        assert!(m.is_screen_mode());
        let now = Instant::now();
        assert!(m.ack_deadline().is_some(), "the first screen is acked");
        assert_eq!(m.ack_due(now), Some(7), "at once, not after 50 ms");
        assert_eq!(m.ack_due(now + ACK_DELAY), None, "once");
        // A screen-mode snapshot at the same position is acked again.
        d.advance(b"two\r\n");
        m.apply_snapshot_mode(screen_of(&d, 7), Instance(0), SnapshotMode::Screens)
            .unwrap();
        assert_eq!(m.ack_due(now), Some(7));
        // The first screen of a new instance as well.
        m.apply_snapshot_mode(screen_of(&d, 3), Instance(1), SnapshotMode::Screens)
            .unwrap();
        assert_eq!(m.ack_due(now), Some(3));
        assert_eq!(m.ack_due(now), None);
        // Back in byte mode a new instance restarts credits: no ack.
        m.apply_snapshot_mode(snap(&d, 9), Instance(2), SnapshotMode::Bytes)
            .unwrap();
        assert!(!m.is_screen_mode());
        assert_eq!(m.ack_due(now + ACK_DELAY), None);
    }

    #[test]
    fn a_digest_mismatch_stops_the_mirror_until_a_snapshot() {
        let mut d = daemon();
        let mut m = Mirror::new(snap(&d, 0), Config::default()).unwrap();
        let mut recs = Vec::new();
        append(&mut recs, &Record::Data(b"x"));
        append(&mut recs, &Record::Digest(1));
        append(&mut recs, &Record::Data(b"never"));
        assert_eq!(m.apply_records(0, &recs), Err(MirrorError::Diverged));
        assert_eq!(m.seq(), 15);
        assert!(m.awaiting_snapshot());
        assert_eq!(m.take_requests(), [MirrorRequest::Resync]);
        assert_eq!(m.apply_records(15, &recs), Ok(0), "ignored meanwhile");
        d.advance(b"x");
        m.apply_snapshot(snap(&d, 40)).unwrap();
        assert!(!m.awaiting_snapshot());
        assert_eq!(m.seq(), 40);
        assert_eq!(m.lock().save_state(&FULL), d.save_state(&FULL));
    }
}
