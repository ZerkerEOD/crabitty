//! The per-pane record stream (spec 6.5). Complete (WP-0).
//!
//! A pane's engine is fed by one stream of records; `seq` is the byte
//! offset of a record in that stream, counting tag and length bytes. The
//! daemon appends to the pane's output ring under the same terminal-lock
//! hold in which it changes the engine, so a snapshot names the exact `seq`
//! it reflects.
//!
//! Encoding (normative; also in `WIRE.md`): one tag byte, then
//! - tag 0 `Data`: `len: u32` LE (1 to 65 536), then the bytes;
//! - tag 1 `Resized`: `cols, rows, cell_w, cell_h` as `u16` LE;
//! - tag 2 `Digest`: `u64` LE;
//! - tag 3 `ImageUploadAborted`: nothing.
//!
//! An unknown tag is a protocol error.

/// Largest `Data` payload (spec 6.5, 6.13).
pub const DATA_MAX: usize = 65_536;

/// Tag of `Data`.
pub const TAG_DATA: u8 = 0;
/// Tag of `Resized`.
pub const TAG_RESIZED: u8 = 1;
/// Tag of `Digest`.
pub const TAG_DIGEST: u8 = 2;
/// Tag of `ImageUploadAborted`.
pub const TAG_IMAGE_UPLOAD_ABORTED: u8 = 3;

/// One record. Every engine change outside `advance` is a record (spec 6.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Record<'a> {
    /// Output bytes, 1 to [`DATA_MAX`] of them (fed to `Terminal::advance`).
    Data(&'a [u8]),
    /// `Terminal::resize` to `cols × rows` and `set_cell_pixels(cell_w,
    /// cell_h)`, in that order.
    Resized {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
        /// Cell width in pixels (0: unknown).
        cell_w: u16,
        /// Cell height in pixels (0: unknown).
        cell_h: u16,
    },
    /// `Terminal::digest` of the daemon's engine at this point (spec 6.6).
    Digest(u64),
    /// `Terminal::abort_image_upload` (the daemon's stalled-upload timer).
    ImageUploadAborted,
}

impl Record<'_> {
    /// Encoded length in bytes (what `seq` advances by).
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        match self {
            Self::Data(b) => 5 + b.len(),
            Self::Resized { .. } => 9,
            Self::Digest(_) => 9,
            Self::ImageUploadAborted => 1,
        }
    }
}

/// Appends `r` to `out`. The record's `seq` is `out.len()` before the call
/// (plus the stream offset of `out[0]`).
///
/// # Panics
/// Never for valid records; a `Data` record outside 1 to [`DATA_MAX`]
/// bytes is a caller bug and is split or skipped instead: an empty `Data`
/// appends nothing, a longer one is appended as several records.
pub fn append(out: &mut Vec<u8>, r: &Record<'_>) {
    match *r {
        Record::Data(bytes) => {
            for chunk in bytes.chunks(DATA_MAX) {
                out.push(TAG_DATA);
                out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
                out.extend_from_slice(chunk);
            }
        }
        Record::Resized {
            cols,
            rows,
            cell_w,
            cell_h,
        } => {
            out.push(TAG_RESIZED);
            for v in [cols, rows, cell_w, cell_h] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        Record::Digest(d) => {
            out.push(TAG_DIGEST);
            out.extend_from_slice(&d.to_le_bytes());
        }
        Record::ImageUploadAborted => out.push(TAG_IMAGE_UPLOAD_ABORTED),
    }
}

/// Iterates the records of a byte buffer that holds whole records (an
/// `Output` message's `records`). Yields `(offset, record)` with `offset`
/// relative to the buffer's start; stops at the first error, which it
/// yields once: an unknown tag, a `Data` length outside 1 to [`DATA_MAX`],
/// or a truncated record. `Resized` sizes are checked by the consumer
/// against vt-core's limits.
#[cfg(feature = "codec")]
#[derive(Clone, Debug)]
pub struct RecordReader<'a> {
    buf: &'a [u8],
    pos: usize,
    failed: bool,
}

#[cfg(feature = "codec")]
impl<'a> RecordReader<'a> {
    /// A reader over `buf`.
    #[must_use]
    pub fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            pos: 0,
            failed: false,
        }
    }

    /// Bytes consumed so far.
    #[must_use]
    pub fn position(&self) -> usize {
        self.pos
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }

    fn read(&mut self) -> Result<Record<'a>, crate::ProtoError> {
        use crate::ProtoError::Record as E;
        let tag = self.take(1).ok_or(E("truncated"))?[0];
        match tag {
            TAG_DATA => {
                let l = self.take(4).ok_or(E("truncated"))?;
                let len = u32::from_le_bytes([l[0], l[1], l[2], l[3]]) as usize;
                if !(1..=DATA_MAX).contains(&len) {
                    return Err(E("data length"));
                }
                Ok(Record::Data(self.take(len).ok_or(E("truncated"))?))
            }
            TAG_RESIZED => {
                let b = self.take(8).ok_or(E("truncated"))?;
                let v = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
                Ok(Record::Resized {
                    cols: v(0),
                    rows: v(2),
                    cell_w: v(4),
                    cell_h: v(6),
                })
            }
            TAG_DIGEST => {
                let b = self.take(8).ok_or(E("truncated"))?;
                let mut a = [0; 8];
                a.copy_from_slice(b);
                Ok(Record::Digest(u64::from_le_bytes(a)))
            }
            TAG_IMAGE_UPLOAD_ABORTED => Ok(Record::ImageUploadAborted),
            _ => Err(E("unknown tag")),
        }
    }
}

#[cfg(feature = "codec")]
impl<'a> Iterator for RecordReader<'a> {
    type Item = Result<(usize, Record<'a>), crate::ProtoError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.pos >= self.buf.len() {
            return None;
        }
        let at = self.pos;
        match self.read() {
            Ok(r) => Some(Ok((at, r))),
            Err(e) => {
                self.failed = true;
                Some(Err(e))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_encoding() {
        let mut out = Vec::new();
        append(&mut out, &Record::Data(b"hi"));
        append(
            &mut out,
            &Record::Resized {
                cols: 80,
                rows: 24,
                cell_w: 9,
                cell_h: 18,
            },
        );
        append(&mut out, &Record::Digest(0x0102_0304_0506_0708));
        append(&mut out, &Record::ImageUploadAborted);
        assert_eq!(
            out,
            [
                0, 2, 0, 0, 0, b'h', b'i', //
                1, 80, 0, 24, 0, 9, 0, 18, 0, //
                2, 8, 7, 6, 5, 4, 3, 2, 1, //
                3,
            ]
        );
        assert_eq!(Record::Data(b"hi").encoded_len(), 7);
    }

    #[test]
    fn long_data_is_split_and_empty_data_is_skipped() {
        let mut out = Vec::new();
        append(&mut out, &Record::Data(&[]));
        assert!(out.is_empty());
        let big = vec![7u8; DATA_MAX + 1];
        append(&mut out, &Record::Data(&big));
        assert_eq!(out.len(), 5 + DATA_MAX + 5 + 1);
    }

    #[cfg(feature = "codec")]
    #[test]
    fn reader_round_trips_and_stops_at_errors() {
        let recs = [
            Record::Data(b"abc"),
            Record::Resized {
                cols: 1,
                rows: 2,
                cell_w: 0,
                cell_h: 0,
            },
            Record::Digest(9),
            Record::ImageUploadAborted,
        ];
        let mut out = Vec::new();
        let mut offsets = Vec::new();
        for r in &recs {
            offsets.push(out.len());
            append(&mut out, r);
        }
        let got: Vec<_> = RecordReader::new(&out).map(Result::unwrap).collect();
        assert_eq!(got, offsets.into_iter().zip(recs).collect::<Vec<_>>());

        for bad in [
            &[9u8][..],
            &[0, 0, 0, 0, 0],
            &[0, 1, 0, 1, 0, 0],
            &[0, 2, 0, 0, 0, 1],
            &[1, 0, 0],
            &[2, 1, 2, 3],
        ] {
            let mut r = RecordReader::new(bad);
            assert!(r.next().unwrap().is_err(), "{bad:?}");
            assert!(r.next().is_none());
        }
    }
}
