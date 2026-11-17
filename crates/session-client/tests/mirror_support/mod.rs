//! The daemon side of the mirror tests: a real vt-core engine whose every
//! change is appended to a record stream exactly as the core's streamed
//! pane does it (`crates/core/src/pane.rs`, `PaneInput::feed`,
//! `Pane::resize_recorded`, `Pane::append_digest`; `crates/core/src/stream.rs`),
//! and snapshots and history pages through session-proto's codec.
//!
//! TEMPORARY SHIM (WP-MIRROR): the brief asks for the core's streamed pane
//! itself (`Pane::from_source_streamed`). Building one needs a `PaneSource`,
//! and implementing that trait needs the type `hermitty_pty::WinSize`,
//! which this crate cannot name (the pty crate is no dependency here, and the core
//! does not re-export it). Until the integration owner adds either, this
//! harness repeats the pane's recording rules: `Data` appended before
//! `advance` in chunks of `READ_CHUNK`, a `Digest` after `DIGEST_EVERY`
//! bytes of `Data`, `Resized` (the size the engine adopted, with the cell
//! pixels) then `Digest` on a resize, `ImageUploadAborted` when the daemon's
//! stall timer fires. Image decoding is synchronous here and under the
//! test's control, so decode timing can be made to differ between the two
//! sides on purpose.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::Instant;

use hermitty_core::READ_CHUNK;
use hermitty_core::stream::DIGEST_EVERY;
use hermitty_session_client::blobs::{BlobCache, BlobFetcher};
use hermitty_session_client::mirror::{Mirror, MirrorSetup};
use hermitty_session_proto::records::{Record, RecordReader, append};
use hermitty_session_proto::snapshot::{
    self, BlobRef, Decoded, EncodeOptions, Encoded, decode, encode, encode_page,
};
use hermitty_session_proto::{BLOB_CHUNK_MAX, Limits};
use hermitty_vt_core::config::EngineRole;
use hermitty_vt_core::graphics::{DecodeError, DecodeJob, ImageFormat, ImagePixels, OwnedPixels};
use hermitty_vt_core::snapshot::{SaveOptions, SavedHistoryPage, SavedState};
use hermitty_vt_core::{Config, Size, Terminal};

/// Every history row.
pub const FULL: SaveOptions = SaveOptions { history_rows: None };

/// The daemon's engine and its record stream from position 0.
pub struct Daemon {
    /// The engine.
    pub t: Terminal,
    /// Every record since the pane started.
    pub stream: Vec<u8>,
    since_digest: usize,
    /// Decode images right after the output that stored them.
    pub decode_eagerly: bool,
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

    /// A snapshot at the head with the newest `history_rows` history rows
    /// (`None`: all).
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

    /// [`Daemon::encode`], decoded as a client would.
    pub fn snapshot(&self, history_rows: Option<usize>) -> (Decoded, Vec<(BlobRef, Vec<u8>)>) {
        let e = self.encode(history_rows);
        let d = decode(&e.bytes, &Limits::default()).expect("decode");
        (d, e.blobs)
    }

    /// A history page answer: `(epoch, first_row, container)`.
    pub fn page(&self, before_row: u64, max_rows: u32) -> (u64, u64, Vec<u8>) {
        let p: SavedHistoryPage = self.t.save_history_page(before_row, max_rows as usize);
        (
            p.geometry_epoch,
            p.first_row,
            encode_page(&p).expect("encode page"),
        )
    }
}

/// The test decoder: raw RGBA and RGB without compression; anything else
/// fails. Decodes every image waiting for it.
pub fn decode_images(t: &mut Terminal) -> usize {
    let mut jobs: Vec<DecodeJob> = Vec::new();
    t.take_image_decodes(&mut jobs);
    let n = jobs.len();
    for j in jobs {
        let px = u64::from(j.width) * u64::from(j.height);
        let result = match (j.format, j.zlib) {
            (ImageFormat::Rgba, false) if j.data.len() as u64 == px * 4 => Ok(j.data.to_vec()),
            (ImageFormat::Rgb, false) if j.data.len() as u64 == px * 3 => Ok(j
                .data
                .chunks(3)
                .flat_map(|c| [c[0], c[1], c[2], 255])
                .collect()),
            _ => Err(DecodeError::Corrupt),
        }
        .map(|data| -> Arc<dyn ImagePixels> {
            Arc::new(OwnedPixels {
                width: j.width,
                height: j.height,
                data,
            })
        });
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
pub fn pump(d: &Daemon, m: &mut Mirror) {
    let from = usize::try_from(m.seq()).unwrap();
    for (at, body) in outputs(&d.stream[from..], Limits::default().output_bytes) {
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

/// Decodes both sides' waiting images, then compares the full states
/// (saved with all history: canonical, vt-core spec 8), printed form first
/// for a readable failure.
pub fn assert_same(d: &mut Daemon, m: &Mirror) {
    decode_images(&mut d.t);
    let mut t = m.terminal().lock().unwrap();
    decode_images(&mut t);
    let mine = t.save_state(&FULL);
    let theirs = d.state();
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
