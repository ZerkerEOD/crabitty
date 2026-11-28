//! Output frames (FORMAT.md section 9): the events of one command's (or one
//! slice's) stored output, compressed, sealed when a key is held, and the
//! bounded reader.
//!
//! Everything read back from disk is untrusted: the reader bounds the frame
//! length, the decompressed size (absolute and by ratio), the decoder's
//! window, the number of events and each event's size, and checks the
//! salted hash the record carries.

use std::io::Read;

use ruzstd::decoding::StreamingDecoder;
use ruzstd::encoding::{CompressionLevel, compress};
use sha2::{Digest, Sha256};

use crate::okey::OutputKey;

/// The file header's first bytes.
pub const MAGIC: &[u8; 8] = b"auditout";
/// The file format version in the header.
pub const FILE_VERSION: u8 = 1;
/// Bytes of a file header.
pub const FILE_HEADER: usize = 32;
/// Bytes of a frame id.
pub const ID_LEN: usize = 16;
/// Bytes before a frame's payload: length, id, flags.
pub const FRAME_HEAD: usize = 4 + ID_LEN + 1;
/// Flag bit: the payload is sealed.
pub const ENCRYPTED: u8 = 1;
/// Largest decompressed frame (events).
pub const MAX_PLAIN: usize = 48 << 20;
/// Largest frame on disk (after its length field).
pub const MAX_FRAME: usize = MAX_PLAIN + 64;
/// Decompressed bytes per compressed byte at most (above what zstd itself
/// encodes, so a valid frame is never refused; [`MAX_PLAIN`] is what bounds
/// memory), plus [`RATIO_FLOOR`].
pub const MAX_RATIO: usize = 32_768;
/// Decompressed bytes always allowed whatever the ratio.
pub const RATIO_FLOOR: usize = 1 << 20;
/// Largest decoder window.
const MAX_WINDOW: u64 = 8 << 20;
/// Smallest decoder window (ruzstd's fastest level declares 128 KiB).
const MIN_WINDOW: u64 = 128 << 10;
/// Events in one frame at most.
pub const MAX_EVENTS: usize = 1 << 20;
/// Bytes of one `data` event at most (longer output is split).
pub const MAX_DATA: usize = 64 * 1024;
/// Bytes of one event's value at most.
pub const MAX_VALUE: usize = MAX_DATA + 16;

const TAG_DATA: u8 = 1;
const TAG_CUT: u8 = 2;
const TAG_FULLSCREEN: u8 = 3;
const TAG_RESIZE: u8 = 4;
const TAG_LOST: u8 = 5;
const TAG_END: u8 = 6;

/// One stored event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutEvent {
    /// Output bytes (redacted), `ms` after the start.
    Data {
        /// Milliseconds since the command started.
        ms: u32,
        /// At most [`MAX_DATA`] bytes.
        bytes: Vec<u8>,
    },
    /// Bytes not kept here; `sgr` is the colour state to apply after.
    Cut {
        /// Bytes not kept.
        skipped: u64,
        /// At most 256 bytes.
        sgr: Vec<u8>,
    },
    /// A full-screen program ran (kept as a marker).
    Fullscreen {
        /// How long, ms.
        ms: u64,
        /// How many bytes it wrote.
        bytes: u64,
    },
    /// The pane's size changed.
    Resize {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// Output the host could not keep.
    Lost {
        /// Bytes.
        bytes: u64,
    },
    /// The end, with the exit status when known.
    End {
        /// Exit status.
        exit: Option<i32>,
    },
}

/// Appends one event's encoding.
pub fn encode_event(e: &OutEvent, out: &mut Vec<u8>) {
    let mut v = Vec::new();
    let tag = match e {
        OutEvent::Data { ms, bytes } => {
            v.extend_from_slice(&ms.to_le_bytes());
            v.extend_from_slice(bytes);
            TAG_DATA
        }
        OutEvent::Cut { skipped, sgr } => {
            v.extend_from_slice(&skipped.to_le_bytes());
            v.extend_from_slice(sgr);
            TAG_CUT
        }
        OutEvent::Fullscreen { ms, bytes } => {
            v.extend_from_slice(&ms.to_le_bytes());
            v.extend_from_slice(&bytes.to_le_bytes());
            TAG_FULLSCREEN
        }
        OutEvent::Resize { cols, rows } => {
            v.extend_from_slice(&cols.to_le_bytes());
            v.extend_from_slice(&rows.to_le_bytes());
            TAG_RESIZE
        }
        OutEvent::Lost { bytes } => {
            v.extend_from_slice(&bytes.to_le_bytes());
            TAG_LOST
        }
        OutEvent::End { exit } => {
            match exit {
                Some(x) => {
                    v.push(1);
                    v.extend_from_slice(&x.to_le_bytes());
                }
                None => {
                    v.push(0);
                    v.extend_from_slice(&0i32.to_le_bytes());
                }
            }
            TAG_END
        }
    };
    out.push(tag);
    out.extend_from_slice(&(v.len() as u32).to_le_bytes());
    out.extend_from_slice(&v);
}

/// Appends `bytes` as `data` events of at most [`MAX_DATA`] bytes.
pub fn encode_data(ms: u32, bytes: &[u8], out: &mut Vec<u8>) {
    for c in bytes.chunks(MAX_DATA) {
        encode_event(
            &OutEvent::Data {
                ms,
                bytes: c.to_vec(),
            },
            out,
        );
    }
}

/// Why stored output cannot be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// Its file is gone; `at` is when an `output-retention` record says
    /// it was removed, when known.
    Removed {
        /// ms.
        at: Option<u64>,
    },
    /// It is sealed and its key is not in the keyring.
    NoKey,
    /// The bytes are not a valid frame, or not the one the record names
    /// (what is wrong, for the technical part of a report).
    Damaged(String),
    /// Reading failed.
    Io(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Removed { at: Some(t) } => write!(
                f,
                "The output was removed on {} after the time or space set for keeping it.",
                crate::clock::format_utc(*t)
            ),
            Self::Removed { at: None } => write!(f, "The output is no longer stored."),
            Self::NoKey => write!(
                f,
                "The output is stored, but cannot be read: its key is not in the keyring."
            ),
            Self::Damaged(w) => write!(f, "The stored output is damaged ({w})."),
            Self::Io(w) => write!(f, "The stored output could not be read ({w})."),
        }
    }
}

impl std::error::Error for ReadError {}

fn damaged(w: impl Into<String>) -> ReadError {
    ReadError::Damaged(w.into())
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    let s = b.get(at..at + 8)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Some(u64::from_le_bytes(a))
}

/// Decodes one event at the start of `b`: the event and its length, or
/// `None` when `b` holds only part of one.
fn decode_one(b: &[u8]) -> Result<Option<(OutEvent, usize)>, ReadError> {
    if b.len() < 5 {
        return Ok(None);
    }
    let tag = b[0];
    let len = u32_at(b, 1).unwrap_or(0) as usize;
    if len > MAX_VALUE {
        return Err(damaged("an event is too large"));
    }
    if b.len() < 5 + len {
        return Ok(None);
    }
    let v = &b[5..5 + len];
    let bad = || damaged("an event has the wrong size");
    let e = match tag {
        TAG_DATA => {
            if len < 4 || len - 4 > MAX_DATA {
                return Err(bad());
            }
            OutEvent::Data {
                ms: u32_at(v, 0).ok_or_else(bad)?,
                bytes: v[4..].to_vec(),
            }
        }
        TAG_CUT => {
            if !(8..=8 + 256).contains(&len) {
                return Err(bad());
            }
            OutEvent::Cut {
                skipped: u64_at(v, 0).ok_or_else(bad)?,
                sgr: v[8..].to_vec(),
            }
        }
        TAG_FULLSCREEN if len == 16 => OutEvent::Fullscreen {
            ms: u64_at(v, 0).ok_or_else(bad)?,
            bytes: u64_at(v, 8).ok_or_else(bad)?,
        },
        TAG_RESIZE if len == 4 => OutEvent::Resize {
            cols: u16::from_le_bytes([v[0], v[1]]),
            rows: u16::from_le_bytes([v[2], v[3]]),
        },
        TAG_LOST if len == 8 => OutEvent::Lost {
            bytes: u64_at(v, 0).ok_or_else(bad)?,
        },
        TAG_END if len == 5 => OutEvent::End {
            exit: match v[0] {
                0 => None,
                1 => Some(i32::from_le_bytes([v[1], v[2], v[3], v[4]])),
                _ => return Err(bad()),
            },
        },
        TAG_FULLSCREEN | TAG_RESIZE | TAG_LOST | TAG_END => return Err(bad()),
        _ => return Err(damaged("an event of an unknown kind")),
    };
    Ok(Some((e, 5 + len)))
}

/// Decodes a whole event sequence (at most [`MAX_EVENTS`]).
pub fn decode_events(b: &[u8]) -> Result<Vec<OutEvent>, ReadError> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < b.len() {
        if out.len() >= MAX_EVENTS {
            return Err(damaged("too many events"));
        }
        match decode_one(&b[at..])? {
            Some((e, n)) => {
                out.push(e);
                at += n;
            }
            None => return Err(damaged("the last event is cut short")),
        }
    }
    Ok(out)
}

/// A random frame id.
pub fn new_id() -> std::io::Result<[u8; ID_LEN]> {
    let mut id = [0u8; ID_LEN];
    getrandom::getrandom(&mut id).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(id)
}

/// Bytes of a frame's blind.
pub const BLIND: usize = 32;

/// 32 random bytes for a frame's blind.
pub fn new_blind() -> std::io::Result<[u8; BLIND]> {
    let mut b = [0u8; BLIND];
    getrandom::getrandom(&mut b).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(b)
}

/// `out_hash`: SHA-256 of the frame id, the frame's blind and the plain
/// events. The blind is secret (inside the seal when the frame is sealed;
/// never in the record), so the hash in the log confirms no guess of the
/// output to someone without the frame.
pub fn out_hash(id: &[u8; ID_LEN], blind: &[u8; BLIND], events: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(id);
    h.update(blind);
    h.update(events);
    h.finalize().into()
}

/// A frame's plain payload: its blind, then its events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plain {
    /// The blind (32 random bytes).
    pub blind: [u8; BLIND],
    /// The events.
    pub events: Vec<u8>,
}

impl Plain {
    /// Splits a decompressed payload: the first 32 bytes are the blind.
    pub fn split(mut p: Vec<u8>) -> Result<Self, ReadError> {
        if p.len() < BLIND {
            return Err(damaged("the output is shorter than its blind"));
        }
        let mut blind = [0u8; BLIND];
        blind.copy_from_slice(&p[..BLIND]);
        p.drain(..BLIND);
        Ok(Self { blind, events: p })
    }
}

/// Lower-case hex.
pub fn hex(b: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

/// A frame id from 32 lower-case hex digits.
pub fn parse_id(s: &str) -> Option<[u8; ID_LEN]> {
    crate::chain::unhex::<ID_LEN>(s)
}

/// zstd at ruzstd's fastest level.
pub fn compress_events(plain: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(plain.len() / 2 + 64);
    compress(plain, &mut out, CompressionLevel::Fastest);
    out
}

fn limit_for(compressed: usize) -> usize {
    MAX_PLAIN.min(
        compressed
            .saturating_mul(MAX_RATIO)
            .saturating_add(RATIO_FLOOR),
    )
}

/// A bounded streaming decoder over one zstd frame.
fn decoder<'a, 'b>(
    input: &'a mut &'b [u8],
) -> Result<StreamingDecoder<&'a mut &'b [u8], ruzstd::decoding::FrameDecoder>, ReadError> {
    let window = (limit_for(input.len()) as u64).clamp(MIN_WINDOW, MAX_WINDOW);
    StreamingDecoder::new_with_max_window_size(input, window)
        .map_err(|_| damaged("the compressed output cannot be read"))
}

/// Decompresses one zstd frame within the bounds; no trailing bytes.
pub fn decompress_events(input: &[u8]) -> Result<Vec<u8>, ReadError> {
    let limit = limit_for(input.len());
    let mut src = input;
    let mut out = Vec::new();
    {
        let mut dec = decoder(&mut src)?;
        let mut chunk = [0u8; 16 << 10];
        loop {
            let n = dec
                .read(&mut chunk)
                .map_err(|_| damaged("the compressed output cannot be read"))?;
            if n == 0 {
                break;
            }
            if out.len() + n > limit {
                return Err(damaged("the output is larger than allowed"));
            }
            out.extend_from_slice(&chunk[..n]);
        }
    }
    if !src.is_empty() {
        return Err(damaged("bytes after the compressed output"));
    }
    Ok(out)
}

/// The 32-byte file header naming the chain whose records name its frames.
pub fn file_header(chain_id: &str) -> [u8; FILE_HEADER] {
    let mut h = [0u8; FILE_HEADER];
    h[..8].copy_from_slice(MAGIC);
    h[8] = FILE_VERSION;
    let id = chain_id.as_bytes();
    let n = id.len().min(16);
    h[9..9 + n].copy_from_slice(&id[..n]);
    h
}

/// The chain id a file header names.
pub fn parse_file_header(h: &[u8]) -> Result<String, ReadError> {
    if h.len() < FILE_HEADER || &h[..8] != MAGIC {
        return Err(damaged("not an output file"));
    }
    if h[8] != FILE_VERSION {
        return Err(damaged("an output file of another version"));
    }
    let id = &h[9..25];
    if !id
        .iter()
        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(damaged("the output file's header is damaged"));
    }
    Ok(String::from_utf8_lossy(id).into_owned())
}

/// The associated data of a sealed frame.
pub fn frame_aad(chain_id: &str, id: &[u8; ID_LEN]) -> Vec<u8> {
    let mut a = b"audit-log output v1\0".to_vec();
    a.extend_from_slice(chain_id.as_bytes());
    a.extend_from_slice(id);
    a
}

/// A whole frame as written: length, id, flags, payload.
pub fn encode_frame(id: &[u8; ID_LEN], flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(FRAME_HEAD + payload.len());
    f.extend_from_slice(&((ID_LEN + 1 + payload.len()) as u32).to_le_bytes());
    f.extend_from_slice(id);
    f.push(flags);
    f.extend_from_slice(payload);
    f
}

/// Builds a frame from plain events: (frame bytes, `out_hash`). A new
/// blind goes in front of the events, inside the compression (and the
/// seal); sealed with a key derived for the frame when `key` is given.
pub fn build_frame(
    id: &[u8; ID_LEN],
    events: &[u8],
    chain_id: &str,
    key: Option<&OutputKey>,
) -> std::io::Result<(Vec<u8>, [u8; 32])> {
    let blind = new_blind()?;
    let hash = out_hash(id, &blind, events);
    let mut plain = Vec::with_capacity(BLIND + events.len());
    plain.extend_from_slice(&blind);
    plain.extend_from_slice(events);
    let z = compress_events(&plain);
    let (flags, payload) = match key {
        Some(k) => {
            let sealed = k.seal_frame(id, &frame_aad(chain_id, id), &z);
            if sealed.is_empty() {
                return Err(std::io::Error::other("the output could not be sealed"));
            }
            (ENCRYPTED, sealed)
        }
        None => (0, z),
    };
    if payload.len() + ID_LEN + 1 > MAX_FRAME {
        return Err(std::io::Error::other("the output is too large for a frame"));
    }
    Ok((encode_frame(id, flags, &payload), hash))
}

/// A frame's parts as read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawFrame {
    /// The id.
    pub id: [u8; ID_LEN],
    /// The flags byte.
    pub flags: u8,
    /// The payload (compressed, maybe sealed).
    pub payload: Vec<u8>,
}

/// Parses the frame at the start of `b`; with its length on disk.
pub fn parse_frame(b: &[u8]) -> Result<(RawFrame, usize), ReadError> {
    let len = u32_at(b, 0).ok_or_else(|| damaged("the frame is cut short"))? as usize;
    if !(ID_LEN + 1..=MAX_FRAME).contains(&len) {
        return Err(damaged("the frame length is out of bounds"));
    }
    let body = b
        .get(4..4 + len)
        .ok_or_else(|| damaged("the frame is cut short"))?;
    let mut id = [0u8; ID_LEN];
    id.copy_from_slice(&body[..ID_LEN]);
    let flags = body[ID_LEN];
    if flags & !ENCRYPTED != 0 {
        return Err(damaged("unknown frame flags"));
    }
    Ok((
        RawFrame {
            id,
            flags,
            payload: body[ID_LEN + 1..].to_vec(),
        },
        4 + len,
    ))
}

/// The compressed events of a frame (opened with `key` when sealed).
pub fn open_payload(
    f: &RawFrame,
    chain_id: &str,
    key: Option<&OutputKey>,
) -> Result<Vec<u8>, ReadError> {
    if f.flags & ENCRYPTED == 0 {
        return Ok(f.payload.clone());
    }
    let k = key.ok_or(ReadError::NoKey)?;
    k.open_frame(&f.id, &frame_aad(chain_id, &f.id), &f.payload)
        .ok_or(ReadError::NoKey)
}

/// What a record says about a frame (the fields the reader needs).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameRef {
    /// `out_file`.
    pub file: String,
    /// `out_offset`.
    pub offset: u64,
    /// `out_stored`.
    pub stored: u64,
    /// `out_frame` (32 hex digits).
    pub frame: String,
    /// `out_hash` (64 hex digits).
    pub hash: String,
}

impl FrameRef {
    /// From a `command` or `output` record whose `out_state` is `stored`.
    pub fn of(r: &crate::record::Record) -> Option<Self> {
        if r.str("out_state") != Some("stored") {
            return None;
        }
        Some(Self {
            file: r.str("out_file")?.to_owned(),
            offset: r.u64("out_offset")?,
            stored: r.u64("out_stored")?,
            frame: r.str("out_frame")?.to_owned(),
            hash: r.str("out_hash")?.to_owned(),
        })
    }
}

/// Reads the bytes of the frame `f` names from `files` (an output folder)
/// and checks the id; with the file header's chain id.
pub fn load(
    files: &dyn crate::store::Store,
    f: &FrameRef,
) -> Result<(RawFrame, String), ReadError> {
    if crate::outstore::OutName::parse(&f.file).is_none() {
        return Err(damaged("the record names no output file"));
    }
    if f.stored > (MAX_FRAME + 4) as u64 || f.stored < FRAME_HEAD as u64 {
        return Err(damaged("the record's frame size is out of bounds"));
    }
    if f.offset < FILE_HEADER as u64 {
        return Err(damaged("the record's frame offset is out of bounds"));
    }
    let head = match files.read_at(&f.file, 0, FILE_HEADER as u64) {
        Ok(h) => h,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ReadError::Removed { at: None });
        }
        Err(e) => return Err(ReadError::Io(e.to_string())),
    };
    let chain_id = parse_file_header(&head)?;
    let bytes = files
        .read_at(&f.file, f.offset, f.stored)
        .map_err(|e| ReadError::Io(e.to_string()))?;
    if bytes.len() as u64 != f.stored {
        return Err(damaged("the output file is shorter than the record says"));
    }
    let (raw, n) = parse_frame(&bytes)?;
    if n as u64 != f.stored {
        return Err(damaged("the frame's size differs from the record's"));
    }
    if parse_id(&f.frame) != Some(raw.id) {
        return Err(damaged("another frame is at the record's place"));
    }
    Ok((raw, chain_id))
}

/// Reads the output a record names and checks it against the record's
/// hash: the blind and the plain events (an export writes both).
pub fn read_plain(
    files: &dyn crate::store::Store,
    f: &FrameRef,
    key: Option<&OutputKey>,
) -> Result<Plain, ReadError> {
    let (raw, chain_id) = load(files, f)?;
    let z = open_payload(&raw, &chain_id, key)?;
    let plain = Plain::split(decompress_events(&z)?)?;
    if hex(&out_hash(&raw.id, &plain.blind, &plain.events)) != f.hash {
        return Err(damaged("the output does not match the record's hash"));
    }
    Ok(plain)
}

/// Reads and checks the output a record names: every event, after the
/// hash (`out_hash`) was verified over the plain events.
pub fn read_frame(
    files: &dyn crate::store::Store,
    f: &FrameRef,
    key: Option<&OutputKey>,
) -> Result<Vec<OutEvent>, ReadError> {
    decode_events(&read_plain(files, f, key)?.events)
}

/// Reads the output a record names up to `budget` bytes of `data`: the
/// events so far and whether it stopped early (the hash is then not
/// checked; a whole read checks it as [`read_frame`] does).
pub fn read_frame_limited(
    files: &dyn crate::store::Store,
    f: &FrameRef,
    key: Option<&OutputKey>,
    budget: usize,
) -> Result<(Vec<OutEvent>, bool), ReadError> {
    let (raw, chain_id) = load(files, f)?;
    let z = open_payload(&raw, &chain_id, key)?;
    let limit = limit_for(z.len());
    let mut src = z.as_slice();
    let mut buf: Vec<u8> = Vec::new();
    let mut all: Vec<u8> = Vec::new();
    let mut blind: Option<[u8; BLIND]> = None;
    let mut events = Vec::new();
    let mut data = 0usize;
    let mut produced = 0usize;
    {
        let mut dec = decoder(&mut src)?;
        let mut chunk = [0u8; 16 << 10];
        loop {
            let n = dec
                .read(&mut chunk)
                .map_err(|_| damaged("the compressed output cannot be read"))?;
            if n == 0 {
                break;
            }
            produced += n;
            if produced > limit {
                return Err(damaged("the output is larger than allowed"));
            }
            buf.extend_from_slice(&chunk[..n]);
            if blind.is_none() {
                // The blind comes first.
                if buf.len() < BLIND {
                    continue;
                }
                let mut b = [0u8; BLIND];
                b.copy_from_slice(&buf[..BLIND]);
                blind = Some(b);
                buf.drain(..BLIND);
                all.extend_from_slice(&buf);
            } else {
                all.extend_from_slice(&chunk[..n]);
            }
            let mut at = 0;
            while let Some((e, k)) = decode_one(&buf[at..])? {
                if let OutEvent::Data { bytes, .. } = &e {
                    data += bytes.len();
                }
                if events.len() >= MAX_EVENTS {
                    return Err(damaged("too many events"));
                }
                events.push(e);
                at += k;
                if data >= budget {
                    return Ok((events, true));
                }
            }
            buf.drain(..at);
        }
    }
    if !src.is_empty() || !buf.is_empty() {
        return Err(damaged("the output ends in the middle of an event"));
    }
    let Some(blind) = blind else {
        return Err(damaged("the output is shorter than its blind"));
    };
    if hex(&out_hash(&raw.id, &blind, &all)) != f.hash {
        return Err(damaged("the output does not match the record's hash"));
    }
    Ok((events, false))
}

/// Base64 (RFC 4648, with padding) for exports.
pub mod b64 {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    /// Encodes.
    pub fn encode(b: &[u8]) -> String {
        let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
        for c in b.chunks(3) {
            let n = (u32::from(c[0]) << 16)
                | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                | u32::from(*c.get(2).unwrap_or(&0));
            s.push(A[(n >> 18) as usize & 63] as char);
            s.push(A[(n >> 12) as usize & 63] as char);
            s.push(if c.len() > 1 {
                A[(n >> 6) as usize & 63] as char
            } else {
                '='
            });
            s.push(if c.len() > 2 {
                A[n as usize & 63] as char
            } else {
                '='
            });
        }
        s
    }

    fn val(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    }

    /// Decodes strictly (padding required, no white space); at most
    /// `max` bytes out.
    pub fn decode(s: &str, max: usize) -> Option<Vec<u8>> {
        let b = s.as_bytes();
        if !b.len().is_multiple_of(4) || b.len() / 4 * 3 > max.saturating_add(3) {
            return None;
        }
        let mut out = Vec::with_capacity(b.len() / 4 * 3);
        for (i, q) in b.chunks(4).enumerate() {
            let last = i + 1 == b.len() / 4;
            let pad = q.iter().rev().take_while(|&&c| c == b'=').count();
            if pad > 2 || (pad > 0 && !last) {
                return None;
            }
            let mut n = 0u32;
            for &c in &q[..4 - pad] {
                n = (n << 6) | val(c)?;
            }
            n <<= 6 * pad as u32;
            out.push((n >> 16) as u8);
            if pad < 2 {
                out.push((n >> 8) as u8);
            }
            if pad < 1 {
                out.push(n as u8);
            }
        }
        (out.len() <= max).then_some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_round_trip_and_refusals() {
        let ev = vec![
            OutEvent::Data {
                ms: 5,
                bytes: b"hi\x1b[31m".to_vec(),
            },
            OutEvent::Cut {
                skipped: 9,
                sgr: b"\x1b[1m".to_vec(),
            },
            OutEvent::Fullscreen { ms: 7, bytes: 8 },
            OutEvent::Resize { cols: 80, rows: 24 },
            OutEvent::Lost { bytes: 3 },
            OutEvent::End { exit: Some(-2) },
            OutEvent::End { exit: None },
        ];
        let mut b = Vec::new();
        for e in &ev {
            encode_event(e, &mut b);
        }
        assert_eq!(decode_events(&b).unwrap(), ev);
        assert!(decode_events(&b[..b.len() - 1]).is_err());
        assert!(decode_events(&[9, 0, 0, 0, 0]).is_err());
        assert!(decode_events(&[TAG_LOST, 1, 0, 0, 0, 0]).is_err());
        let z = compress_events(&b);
        assert_eq!(decompress_events(&z).unwrap(), b);
        let mut extra = z.clone();
        extra.push(0);
        assert!(decompress_events(&extra).is_err());
        assert!(decompress_events(b"not zstd").is_err());
    }

    #[test]
    fn base64() {
        for (p, e) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(b64::encode(p), e);
            assert_eq!(b64::decode(e, 64).as_deref(), Some(p));
        }
        assert!(b64::decode("Zg=", 64).is_none());
        assert!(b64::decode("Z===", 64).is_none());
        assert!(b64::decode("Zg==Zg==", 64).is_none());
        assert!(b64::decode("Zm9vYmFy", 5).is_none());
    }

    #[test]
    fn headers() {
        let h = file_header("0123456789abcdef");
        assert_eq!(parse_file_header(&h).unwrap(), "0123456789abcdef");
        let mut bad = h;
        bad[0] = b'x';
        assert!(parse_file_header(&bad).is_err());
        let f = encode_frame(&[1; 16], 0, b"xyz");
        let (r, n) = parse_frame(&f).unwrap();
        assert_eq!(
            (r.id, r.flags, r.payload.as_slice(), n),
            ([1; 16], 0, &b"xyz"[..], f.len())
        );
        assert!(parse_frame(&encode_frame(&[1; 16], 2, b"")).is_err());
        assert!(parse_frame(&f[..f.len() - 1]).is_err());
    }
}
