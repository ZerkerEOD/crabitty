//! The daemon side of the mirror tests: the core's own streamed pane
//! (`Pane::from_source_streamed`, the recording the daemon's panes use:
//! `Data` before `advance`, `Digest` every `DIGEST_EVERY` bytes, `Resized`
//! and `Digest` from `Pane::resize_recorded`, `Pane::append_digest`), its
//! snapshots (`Pane::snapshot`) and history pages through session-proto's
//! codec. Its images are decoded by the process's decoder pool, as the
//! daemon's are; [`Daemon::settle`] waits for them.
//!
//! [`ScriptedDaemon`] repeats the pane's recording rules by hand on a bare
//! engine, for the one test that needs what a real pane does not let a
//! test steer: an image left undecoded on purpose and an upload abort at a
//! chosen point (the pane's stall timer runs 60 s and is not settable
//! from outside the core). `the_scripted_daemon_records_as_the_core_does`
//! (in `mirror_bytes.rs`) keeps the two equal.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_core::READ_CHUNK;
use hermitty_core::stream::{DIGEST_EVERY, MAX_RING_BYTES, RingConfig};
use hermitty_core::{Pane, PaneInput, PaneSource, TerminalGuard, Waker};
use hermitty_session_client::blobs::{BlobCache, BlobFetcher};
use hermitty_session_client::mirror::{Mirror, MirrorSetup};
use hermitty_session_proto::records::{Record, RecordReader, append};
use hermitty_session_proto::snapshot::{
    self, BlobRef, Decoded, EncodeOptions, Encoded, decode, encode, encode_page,
};
use hermitty_session_proto::{BLOB_CHUNK_MAX, Limits};
use hermitty_vt_core::config::EngineRole;
use hermitty_vt_core::graphics::{DecodeJob, ImageState};
use hermitty_vt_core::snapshot::{SaveOptions, SavedHistoryPage, SavedState};
use hermitty_vt_core::{Config, EngineParams, Size, Terminal};

/// Every history row.
pub const FULL: SaveOptions = SaveOptions { history_rows: None };

/// What the helpers need of a daemon pane.
pub trait Side {
    /// Every record since the pane started.
    fn records(&self) -> &[u8];
    /// The state, its parameters and the stream position (one lock hold),
    /// after the pane's image decodes finished.
    fn settled(&mut self) -> (SavedState, EngineParams, u64);

    /// The position after the newest record.
    fn head(&self) -> u64 {
        self.records().len() as u64
    }
}

/// The program side of the daemon's pane: none (replies are dropped).
struct NoProgram;

impl PaneSource for NoProgram {
    fn write(&self, _: Vec<u8>) {}
    fn resize(&self, _: hermitty_pty::WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> EngineRole {
        EngineRole::Owner
    }
}

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

/// The daemon's pane: the core's streamed pane, and a copy of its record
/// ring from position 0 (the ring is large enough for any test).
pub struct Daemon {
    pane: Pane,
    input: PaneInput,
    /// Every record since the pane started.
    pub stream: Vec<u8>,
}

impl Daemon {
    /// A daemon pane of `cols × rows` with the default configuration.
    pub fn new(cols: u16, rows: u16) -> Self {
        Self::with_config(Config {
            size: Size::new(cols, rows),
            ..Config::default()
        })
    }

    /// A daemon pane with `config` (the role is the owner's).
    pub fn with_config(config: Config) -> Self {
        let t = Terminal::new(Config {
            role: EngineRole::Owner,
            ..config
        });
        let (pane, input) = Pane::from_source_streamed(
            t,
            Arc::new(NoProgram),
            Arc::new(NoWake),
            RingConfig {
                bytes: MAX_RING_BYTES,
            },
        );
        Self {
            pane,
            input,
            stream: Vec::new(),
        }
    }

    /// The pane's engine (locked).
    pub fn t(&self) -> TerminalGuard<'_> {
        self.pane.lock()
    }

    /// The pane.
    pub fn pane(&self) -> &Pane {
        &self.pane
    }

    fn sync(&mut self) {
        let tap = self.pane.stream().expect("a streamed pane");
        let more = tap
            .read_from(self.stream.len() as u64, usize::MAX)
            .expect("the ring holds every record of a test");
        self.stream.extend_from_slice(&more);
        assert_eq!(self.head(), tap.head());
    }

    /// The position after the newest record.
    pub fn head(&self) -> u64 {
        self.stream.len() as u64
    }

    /// Program output (through the pane's `PaneInput`).
    pub fn feed(&mut self, bytes: &[u8]) {
        self.input.feed(bytes);
        self.sync();
    }

    /// The defining client's size changed (`Pane::resize_recorded`).
    pub fn resize(&mut self, cols: u16, rows: u16, cell_w: u16, cell_h: u16) {
        self.pane.resize_recorded(hermitty_pty::WinSize {
            cols,
            rows,
            pixel_width: cell_w.checked_mul(cols).expect("pixels fit"),
            pixel_height: cell_h.checked_mul(rows).expect("pixels fit"),
        });
        self.sync();
    }

    /// A client asked for a digest (`Pane::append_digest`).
    pub fn digest(&mut self) {
        self.pane.append_digest();
        self.sync();
    }

    /// Waits until no image of the pane waits for the decoder pool.
    pub fn settle(&self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.t().images().any(|i| i.state == ImageState::Pending) {
            assert!(Instant::now() < deadline, "the decoder pool never finished");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The full state now (decodes finished).
    pub fn state(&self) -> SavedState {
        self.settle();
        self.t().save_state(&FULL)
    }

    /// A snapshot at the head (`Pane::snapshot`) with the newest
    /// `history_rows` history rows (`None`: all), decodes finished.
    pub fn encode(&self, history_rows: Option<usize>) -> Encoded {
        self.settle();
        let (state, params, seq) = self.pane.snapshot(&FULL);
        assert_eq!(seq, self.head(), "the snapshot's position is the head");
        encode(
            &state,
            &params,
            &EncodeOptions {
                history_rows,
                inline_images: false,
                seq,
                input_ack: 0,
            },
        )
        .expect("encode")
    }

    /// [`Daemon::encode`], decoded as a client would.
    pub fn snapshot(&self, history_rows: Option<usize>) -> (Decoded, Vec<(BlobRef, Vec<u8>)>) {
        let e = self.encode(history_rows);
        let d = decode(&e.bytes, &Limits::default()).expect("decode");
        (d, e.blobs)
    }

    /// A history page answer: `(epoch, first_row, container)`.
    pub fn page(&self, before_row: u64, max_rows: u32) -> (u64, u64, Vec<u8>) {
        let p: SavedHistoryPage = self.t().save_history_page(before_row, max_rows as usize);
        (
            p.geometry_epoch,
            p.first_row,
            encode_page(&p).expect("encode page"),
        )
    }
}

impl Side for Daemon {
    fn records(&self) -> &[u8] {
        &self.stream
    }

    fn settled(&mut self) -> (SavedState, EngineParams, u64) {
        self.settle();
        self.pane.snapshot(&FULL)
    }
}

/// A bare engine with the streamed pane's recording rules repeated by hand
/// (see the module documentation).
pub struct ScriptedDaemon {
    /// The engine.
    pub t: Terminal,
    /// Every record since the pane started.
    pub stream: Vec<u8>,
    since_digest: usize,
    /// Decode images right after the output that stored them.
    pub decode_eagerly: bool,
}

impl ScriptedDaemon {
    /// A daemon pane of `cols × rows` with the default configuration.
    pub fn new(cols: u16, rows: u16) -> Self {
        Self::with_config(Config {
            size: Size::new(cols, rows),
            ..Config::default()
        })
    }

    /// A daemon pane with `config` (the role is the owner's).
    pub fn with_config(config: Config) -> Self {
        Self {
            t: Terminal::new(Config {
                role: EngineRole::Owner,
                ..config
            }),
            stream: Vec::new(),
            since_digest: 0,
            decode_eagerly: true,
        }
    }

    /// The position after the newest record.
    pub fn head(&self) -> u64 {
        self.stream.len() as u64
    }

    /// Program output.
    pub fn feed(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(READ_CHUNK) {
            append(&mut self.stream, &Record::Data(chunk));
            self.since_digest += chunk.len();
            self.t.advance(chunk);
            let mut replies = Vec::new();
            self.t.take_replies(&mut replies);
            self.t.drain_events().for_each(drop);
            if self.since_digest >= DIGEST_EVERY {
                append(&mut self.stream, &Record::Digest(self.t.digest()));
                self.since_digest = 0;
            }
        }
        if self.decode_eagerly {
            decode_images(&mut self.t);
        }
    }

    /// The defining client's size changed (`Pane::resize_recorded`).
    pub fn resize(&mut self, cols: u16, rows: u16, cell_w: u16, cell_h: u16) {
        self.t.resize(Size::new(cols, rows));
        self.t.set_cell_pixels(cell_w, cell_h);
        let adopted = self.t.size();
        append(
            &mut self.stream,
            &Record::Resized {
                cols: adopted.cols,
                rows: adopted.rows,
                cell_w,
                cell_h,
            },
        );
        append(&mut self.stream, &Record::Digest(self.t.digest()));
        self.since_digest = 0;
    }

    /// A client asked for a digest (`Pane::append_digest`).
    pub fn digest(&mut self) {
        append(&mut self.stream, &Record::Digest(self.t.digest()));
        self.since_digest = 0;
    }

    /// The daemon's stall timer fired: aborts the upload in progress and
    /// records it. Returns whether one was in progress.
    pub fn abort_upload(&mut self) -> bool {
        let aborted = self.t.abort_image_upload();
        if aborted {
            append(&mut self.stream, &Record::ImageUploadAborted);
        }
        aborted
    }

    /// The full state now.
    pub fn state(&self) -> SavedState {
        self.t.save_state(&FULL)
    }

    /// A snapshot at the head with the newest `history_rows` history rows.
    pub fn encode(&self, history_rows: Option<usize>) -> Encoded {
        encode(
            &self.t.save_state(&FULL),
            &self.t.engine_params(),
            &EncodeOptions {
                history_rows,
                inline_images: false,
                seq: self.head(),
                input_ack: 0,
            },
        )
        .expect("encode")
    }

    /// [`ScriptedDaemon::encode`], decoded as a client would.
    pub fn snapshot(&self, history_rows: Option<usize>) -> (Decoded, Vec<(BlobRef, Vec<u8>)>) {
        let e = self.encode(history_rows);
        let d = decode(&e.bytes, &Limits::default()).expect("decode");
        (d, e.blobs)
    }
}

impl Side for ScriptedDaemon {
    fn records(&self) -> &[u8] {
        &self.stream
    }

    fn settled(&mut self) -> (SavedState, EngineParams, u64) {
        decode_images(&mut self.t);
        (
            self.t.save_state(&FULL),
            self.t.engine_params(),
            self.head(),
        )
    }
}

/// Decodes every image waiting for it with the process's decoder
/// (`hermitty_image::decode`, the code the core's decoder pool runs, so a
/// bare mirror's pixels equal those of a pane's), synchronously.
pub fn decode_images(t: &mut Terminal) -> usize {
    let mut jobs: Vec<DecodeJob> = Vec::new();
    t.take_image_decodes(&mut jobs);
    let n = jobs.len();
    let budget = hermitty_image::Decoder::global().budget().clone();
    for j in jobs {
        let result = hermitty_image::decode(&j, &budget)
            .map(|p| -> Arc<dyn hermitty_vt_core::graphics::ImagePixels> { p });
        t.finish_image_decode(j.key, result);
    }
    n
}

/// Standard base64.
pub fn base64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                s.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

/// RGBA pixels of `w × h`, distinct per `seed`.
pub fn rgba(w: u32, h: u32, seed: u8) -> Vec<u8> {
    (0..w * h * 4)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// A Kitty graphics transmission of raw RGBA with id `id` (action `a`:
/// `t` transmit, `T` transmit and place), chunked as programs do. `last`
/// false leaves the transmission unfinished.
pub fn transmit(id: u32, w: u32, h: u32, pixels: &[u8], action: char, last: bool) -> Vec<u8> {
    let b64 = base64(pixels);
    let chunks: Vec<&[u8]> = b64.as_bytes().chunks(4096).collect();
    let mut out = Vec::new();
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len() || !last);
        if i == 0 {
            out.extend_from_slice(
                format!("\x1b_Ga={action},f=32,s={w},v={h},i={id},q=2,m={more};").as_bytes(),
            );
        } else {
            out.extend_from_slice(format!("\x1b_Gm={more};").as_bytes());
        }
        out.extend_from_slice(c);
        out.extend_from_slice(b"\x1b\\");
    }
    out
}

/// Places image `id` at the cursor.
pub fn place(id: u32) -> Vec<u8> {
    format!("\x1b_Ga=p,i={id},q=2\x1b\\").into_bytes()
}

/// Splits `records` into `Output` bodies of at most `max` bytes at record
/// boundaries (one record when a single one is larger).
pub fn outputs(records: &[u8], max: usize) -> Vec<(usize, &[u8])> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut end = 0;
    for r in RecordReader::new(records) {
        let (at, rec) = r.expect("well-formed stream");
        let next = at + rec.encoded_len();
        if next - start > max && end > start {
            out.push((start, &records[start..end]));
            start = end;
        }
        end = next;
    }
    if end > start {
        out.push((start, &records[start..end]));
    }
    out
}

/// Applies every record the mirror has not applied yet, in `Output`s of at
/// most 1 MiB.
pub fn pump(d: &impl Side, m: &mut Mirror) {
    let from = usize::try_from(m.seq()).unwrap();
    for (at, body) in outputs(&d.records()[from..], Limits::default().output_bytes) {
        let seq = (from + at) as u64;
        m.apply_records(seq, body)
            .unwrap_or_else(|e| panic!("records at {seq}: {e}"));
    }
    assert_eq!(m.seq(), d.head());
}

/// Delivers blobs to a mirror the way a connection does: the mirror's
/// wants through a fetcher, the bytes in `BLOB_CHUNK_MAX` chunks, each
/// complete blob stored in `cache` and handed to the mirror. Returns the
/// images filled.
pub fn deliver_blobs(m: &mut Mirror, blobs: &[(BlobRef, Vec<u8>)], cache: &BlobCache) -> usize {
    let mut f = BlobFetcher::new(&Limits::default());
    let now = Instant::now();
    for b in m.wanted_blobs() {
        assert!(f.want(b, u64::MAX, now));
    }
    let mut filled = 0;
    for (r, bytes) in blobs {
        if !f.is_wanted(&r.sha256) {
            continue;
        }
        let mut done = None;
        for (i, c) in bytes.chunks(BLOB_CHUNK_MAX).enumerate() {
            let off = (i * BLOB_CHUNK_MAX) as u64;
            done = f.chunk(&r.sha256, off, r.len, c).expect("chunk accepted");
        }
        let v = done.expect("complete");
        cache.insert(&v);
        filled += m.provide_verified(&v);
    }
    filled
}

/// A mirror without a pane from a snapshot of `d`.
pub fn mirror(d: &Daemon, history_rows: Option<usize>) -> (Mirror, Vec<(BlobRef, Vec<u8>)>) {
    let (s, blobs) = d.snapshot(history_rows);
    let m = Mirror::open(s, MirrorSetup::new(Config::default())).expect("mirror");
    (m, blobs)
}

/// Lets both sides' waiting images decode, then compares the full states
/// (saved with all history: canonical, vt-core spec 8), printed form first
/// for a readable failure.
pub fn assert_same(d: &mut impl Side, m: &Mirror) {
    let (theirs, _, _) = d.settled();
    let mut t = m.terminal().lock().unwrap();
    decode_images(&mut t);
    let mine = t.save_state(&FULL);
    if mine != theirs {
        assert_eq!(format!("{mine:#?}"), format!("{theirs:#?}"));
        panic!("states differ");
    }
}

/// The decoded snapshot with its container re-encoded (for tests that
/// tamper with a decoded snapshot and send it again).
pub fn reencode(d: &Decoded) -> Vec<u8> {
    snapshot::encode(
        &d.state,
        &d.params,
        &EncodeOptions {
            history_rows: None,
            inline_images: false,
            seq: d.seq,
            input_ack: d.input_ack,
        },
    )
    .expect("encode")
    .bytes
}
