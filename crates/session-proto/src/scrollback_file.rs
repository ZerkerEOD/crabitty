//! A pane's saved screen and scrollback as a file: the format the session
//! daemon writes for `sessiond.persist_scrollback` and the GUI writes for
//! `restore.persist_scrollback`, so that both read and write the same bytes.
//!
//! A file is a frame (magic, format version, body length, SHA-256 of the
//! body) around a body of a session id, a pane id and a save time (each
//! `u64`, little-endian) followed by the attach protocol's snapshot
//! container with inline images, zstd-compressed. The ids are checked
//! against what the reader expects (the file's name), the decompression is
//! bounded by [`Limits::snapshot_bytes`] and the container passes the
//! snapshot decoder's own validation.
//!
//! Nothing here touches the file system: the callers open, check, write
//! and remove the files. The contents are untrusted when read back: a
//! decoded state is turned into output only through rows of text and SGR
//! (the core crate's `restore::restored_prefix`).

use sha2::Digest as _;

use crabitty_vt_core::EngineParams;
use crabitty_vt_core::snapshot::SavedState;

use crate::ids::{PaneId, SessionId};
use crate::snapshot::{self, Decoded, EncodeOptions};
use crate::{Limits, compress_body, decompress_bounded};

/// Version of the framed file formats (the daemon's layout files share
/// it). A file of another version is refused.
pub const FORMAT_VERSION: u32 = 1;
/// First bytes of a scrollback file.
pub const SNAP_MAGIC: [u8; 8] = *b"SDSCROLL";
/// Largest scrollback file read or written (compressed); the decompressed
/// container is capped by `Limits::snapshot_bytes` (32 MiB).
pub const SNAP_FILE_MAX: usize = 32 << 20;
/// Header of the frame: magic (8), version (u32 LE), body length (u32 LE),
/// SHA-256 of the body (32).
pub const HEADER_LEN: usize = 8 + 4 + 4 + 32;
/// Scrollback header after the frame: session (u64 LE), pane (u64 LE),
/// saved time (u64 LE).
pub const SNAP_META_LEN: usize = 24;

/// Why a file was refused. The reasons are fixed words; none holds a byte
/// of the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileError {
    /// The contents were refused; the word says which check failed.
    Invalid(&'static str),
    /// The file is larger than its cap.
    TooLarge,
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(w) => write!(f, "invalid file: {w}"),
            Self::TooLarge => f.write_str("file too large"),
        }
    }
}

impl std::error::Error for FileError {}

fn sha256(b: &[u8]) -> [u8; 32] {
    sha2::Sha256::digest(b).into()
}

/// Puts the frame around `body`.
#[must_use]
pub fn frame(magic: [u8; 8], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(&magic);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&u32::try_from(body.len()).unwrap_or(u32::MAX).to_le_bytes());
    out.extend_from_slice(&sha256(body));
    out.extend_from_slice(body);
    out
}

/// Checks the frame of `b` (magic, version, exact length, check sum) and
/// returns its body.
pub fn unframe(magic: [u8; 8], b: &[u8]) -> Result<&[u8], FileError> {
    if b.len() < HEADER_LEN {
        return Err(FileError::Invalid("truncated header"));
    }
    if b[..8] != magic {
        return Err(FileError::Invalid("magic"));
    }
    let version = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
    if version != FORMAT_VERSION {
        return Err(FileError::Invalid("format version"));
    }
    let len = u32::from_le_bytes([b[12], b[13], b[14], b[15]]) as usize;
    let body = &b[HEADER_LEN..];
    if body.len() != len {
        return Err(FileError::Invalid("truncated or extended body"));
    }
    if sha256(body)[..] != b[16..48] {
        return Err(FileError::Invalid("checksum"));
    }
    Ok(body)
}

/// Encodes a pane's saved state as a scrollback file: the attach-protocol
/// snapshot container with inline images, zstd. History is halved until
/// the container fits `Limits::snapshot_bytes`.
pub fn encode_scrollback(
    session: SessionId,
    pane: PaneId,
    saved_ms: u64,
    state: &SavedState,
    params: &EngineParams,
) -> Result<Vec<u8>, FileError> {
    let cap = Limits::default().snapshot_bytes;
    let mut rows: Option<usize> = None;
    let container = loop {
        let enc = snapshot::encode(
            state,
            params,
            &EncodeOptions {
                history_rows: rows,
                inline_images: true,
                seq: 0,
                input_ack: 0,
            },
        )
        .map_err(|_| FileError::Invalid("snapshot"))?;
        if enc.bytes.len() <= cap {
            break enc.bytes;
        }
        let have = rows.unwrap_or(state.primary.history.len());
        if have == 0 {
            return Err(FileError::TooLarge);
        }
        rows = Some(have / 2);
    };
    let mut body = Vec::with_capacity(SNAP_META_LEN + container.len() / 4);
    body.extend_from_slice(&session.0.to_le_bytes());
    body.extend_from_slice(&pane.0.to_le_bytes());
    body.extend_from_slice(&saved_ms.to_le_bytes());
    body.extend_from_slice(&compress_body(&container));
    if body.len() + HEADER_LEN > SNAP_FILE_MAX {
        return Err(FileError::TooLarge);
    }
    Ok(frame(SNAP_MAGIC, &body))
}

/// A scrollback file read back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedScrollback {
    /// Session.
    pub session: SessionId,
    /// Pane.
    pub pane: PaneId,
    /// When it was saved (ms).
    pub saved_ms: u64,
    /// The decoded snapshot (images inline, so none `Deferred`).
    pub snapshot: Decoded,
}

/// Decodes and validates a scrollback file: frame, ids (equal to `expect`
/// when given), zstd bounded by `Limits::snapshot_bytes`, and the snapshot
/// decoder's own validation.
pub fn decode_scrollback(
    b: &[u8],
    expect: Option<(SessionId, PaneId)>,
) -> Result<SavedScrollback, FileError> {
    if b.len() > SNAP_FILE_MAX {
        return Err(FileError::TooLarge);
    }
    let body = unframe(SNAP_MAGIC, b)?;
    if body.len() < SNAP_META_LEN {
        return Err(FileError::Invalid("truncated scrollback header"));
    }
    let u = |i: usize| {
        let mut a = [0u8; 8];
        a.copy_from_slice(&body[i..i + 8]);
        u64::from_le_bytes(a)
    };
    let (session, pane, saved_ms) = (SessionId(u(0)), PaneId(u(8)), u(16));
    if expect.is_some_and(|e| e != (session, pane)) {
        return Err(FileError::Invalid("ids differ from the file name"));
    }
    let limits = Limits::default();
    let mut container = Vec::new();
    decompress_bounded(
        &body[SNAP_META_LEN..],
        limits.snapshot_bytes,
        u32::MAX,
        &mut container,
    )
    .map_err(|_| FileError::Invalid("compression"))?;
    let snapshot =
        snapshot::decode(&container, &limits).map_err(|_| FileError::Invalid("snapshot"))?;
    if !snapshot.blobs.is_empty() {
        return Err(FileError::Invalid("snapshot refers to blobs"));
    }
    Ok(SavedScrollback {
        session,
        pane,
        saved_ms,
        snapshot,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_vt_core::snapshot::SaveOptions;
    use crabitty_vt_core::{Config, Size, Terminal};

    fn state() -> (SavedState, EngineParams) {
        let mut t = Terminal::new(Config {
            size: Size::new(40, 6),
            ..Config::default()
        });
        for i in 0..50 {
            t.advance(format!("\x1b[3{}mline {i}\x1b[m\r\n", i % 8).as_bytes());
        }
        (
            t.save_state(&SaveOptions { history_rows: None }),
            t.engine_params(),
        )
    }

    #[test]
    fn a_file_round_trips_and_checks_its_ids() {
        let (state, params) = state();
        let b = encode_scrollback(SessionId(9), PaneId(4), 1234, &state, &params).unwrap();
        assert_eq!(&b[..8], b"SDSCROLL");
        let back = decode_scrollback(&b, Some((SessionId(9), PaneId(4)))).unwrap();
        assert_eq!(
            (back.session, back.pane, back.saved_ms),
            (SessionId(9), PaneId(4), 1234)
        );
        assert_eq!(
            back.snapshot.state.primary.history.len(),
            state.primary.history.len()
        );
        assert_eq!(
            decode_scrollback(&b, Some((SessionId(9), PaneId(5)))).err(),
            Some(FileError::Invalid("ids differ from the file name"))
        );
        assert!(decode_scrollback(&b, None).is_ok());
    }

    #[test]
    fn a_damaged_frame_is_refused_with_its_reason() {
        let (state, params) = state();
        let b = encode_scrollback(SessionId(1), PaneId(1), 0, &state, &params).unwrap();
        let reason = |b: &[u8]| decode_scrollback(b, None).err();
        assert_eq!(
            reason(&b[..10]),
            Some(FileError::Invalid("truncated header"))
        );
        assert_eq!(
            reason(&b[..b.len() - 1]),
            Some(FileError::Invalid("truncated or extended body"))
        );
        let mut m = b.clone();
        m[0] ^= 1;
        assert_eq!(reason(&m), Some(FileError::Invalid("magic")));
        let mut m = b.clone();
        m[8] = 2;
        assert_eq!(reason(&m), Some(FileError::Invalid("format version")));
        let mut m = b.clone();
        let last = m.len() - 1;
        m[last] ^= 0x55;
        assert_eq!(reason(&m), Some(FileError::Invalid("checksum")));
        assert_eq!(
            reason(&frame(SNAP_MAGIC, &[0u8; 10])),
            Some(FileError::Invalid("truncated scrollback header"))
        );
        assert_eq!(
            reason(&vec![0u8; SNAP_FILE_MAX + 1]),
            Some(FileError::TooLarge)
        );
        assert_eq!(unframe(SNAP_MAGIC, &frame(SNAP_MAGIC, b"x")), Ok(&b"x"[..]));
    }
}
