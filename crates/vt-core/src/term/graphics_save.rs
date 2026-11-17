//! Save, restore and digest of inline images (inline-images spec 7.5).
//!
//! Restore treats the saved images as untrusted like every other field:
//! sizes against the local [`ImageLimits`], decoded lengths exact, payload
//! lengths within the payload cap, placement indices in range, footprints
//! within the hard caps, the whole within the memory cap. Structural
//! corruption is rejected; placements whose rows the restored grid no
//! longer has are dropped (clamped, like scrollback beyond the local cap).
//! Rows a partial snapshot left out still count as scrollback
//! (`history_omitted`): a mirror pages them in later.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::TermState;
use crate::config::ImageLimits;
use crate::graphics::codec::{Base64Stream, png_size};
use crate::graphics::command::Command;
use crate::graphics::{Graphics, Image, ImageData, ImageFormat, OwnedPixels, Placement, Upload};
use crate::snapshot::{
    DeferredPayload, RestoreError, SavedImage, SavedImageData, SavedImages, SavedPlacement,
    SavedUpload,
};

/// Every response a transmission can fail with before its last chunk
/// (restore maps saved text back to these).
const UPLOAD_ERRORS: [&str; 2] = ["EINVAL:invalid base64 data", "EFBIG:image data too large"];

pub(super) fn save_images(g: &Graphics) -> SavedImages {
    let index: BTreeMap<u64, u32> = g
        .images
        .keys()
        .enumerate()
        .map(|(i, k)| (*k, i as u32))
        .collect();
    let images = g
        .images
        .values()
        .map(|img| SavedImage {
            id: img.id,
            number: img.number,
            width: img.width,
            height: img.height,
            data: match &img.data {
                ImageData::Pending {
                    format,
                    zlib,
                    bytes,
                    ..
                } => SavedImageData::Encoded {
                    format: match format {
                        ImageFormat::Rgb => 24,
                        ImageFormat::Rgba => 32,
                        ImageFormat::Png => 100,
                    },
                    zlib: *zlib,
                    bytes: bytes.to_vec(),
                },
                ImageData::Ready(px) => SavedImageData::Decoded(px.rgba().to_vec()),
                ImageData::Failed => SavedImageData::Failed,
                ImageData::Deferred { tag, payload, len } => SavedImageData::Deferred {
                    tag: *tag,
                    payload: *payload,
                    len: *len,
                },
            },
            last_use: img.last_use,
            charge: img.charge,
        })
        .collect();
    let placements = [0, 1].map(|s| {
        let top = g.top_abs[s];
        g.placements[s]
            .iter()
            .map(|p| SavedPlacement {
                image: index.get(&p.image).copied().unwrap_or(u32::MAX),
                id: p.id,
                row: p.abs_row - top,
                col: p.col,
                cols: p.cols,
                rows: p.rows,
                clip_top: p.clip_top,
                clip_bottom: p.clip_bottom,
                dest: p.dest,
                cell: p.cell,
                src: p.src,
                z: p.z,
                seq: p.seq,
            })
            .collect()
    });
    let upload = g.upload.as_ref().map(|u| {
        let mut control = u.control.clone();
        // A later chunk may have changed the quiet level; the last value
        // of a repeated key wins when parsed again.
        if Command::parse(&control).quiet != u.cmd.quiet {
            control.extend_from_slice(format!(",q={}", u.cmd.quiet).as_bytes());
        }
        let (carry, padded) = u.b64.carry();
        SavedUpload {
            control,
            bytes: u.bytes.clone(),
            carry: carry.to_vec(),
            padded,
            error: u.error.map(str::to_owned),
        }
    });
    SavedImages {
        images,
        placements,
        upload,
        tick: g.tick,
        seq: g.seq,
    }
}

/// Rebuilds the image state. `history` is the restored scrollback length
/// per screen, `size` the restored grid size. `charged` is true for a
/// version 6 state, whose images carry their charge; an older state's
/// charges are derived from what it holds ([`derived_charge`]).
#[allow(clippy::too_many_arguments)]
pub(super) fn restore_images(
    saved: &SavedImages,
    limits: &ImageLimits,
    charged: bool,
    history: [usize; 2],
    rows: u16,
    cols: u16,
    has_alternate: bool,
) -> Result<Graphics, RestoreError> {
    let mut g = Graphics::default();
    if saved.images.len() > limits.max_images as usize {
        return Err(RestoreError::Limits);
    }
    let mut ids: Vec<u32> = Vec::new();
    for (i, s) in saved.images.iter().enumerate() {
        if s.width == 0
            || s.height == 0
            || s.width > limits.max_dimension
            || s.height > limits.max_dimension
            || u64::from(s.width) * u64::from(s.height) > limits.max_pixels
        {
            return Err(RestoreError::Limits);
        }
        if s.id != 0 {
            if ids.contains(&s.id) {
                return Err(RestoreError::Value);
            }
            ids.push(s.id);
        }
        let data = restore_data(s, limits)?;
        let charge = if charged {
            check_charge(s, limits)?
        } else {
            derived_charge(s)
        };
        g.images.insert(
            i as u64 + 1,
            Image {
                id: s.id,
                number: s.number,
                width: s.width,
                height: s.height,
                data,
                last_use: s.last_use,
                deferred: None,
                charge,
            },
        );
    }
    g.next_key = saved.images.len() as u64;
    if g.memory() > limits.max_memory_bytes {
        return Err(RestoreError::Limits);
    }
    let total = saved.placements[0].len() + saved.placements[1].len();
    if total > limits.max_placements as usize {
        return Err(RestoreError::Limits);
    }
    for (s, list) in saved.placements.iter().enumerate() {
        if s == 1 && !has_alternate && !list.is_empty() {
            return Err(RestoreError::Value);
        }
        for p in list {
            let Some(img) = g.images.get(&(u64::from(p.image) + 1)) else {
                return Err(RestoreError::Index);
            };
            if p.cols == 0
                || p.rows == 0
                || p.cols > 4096
                || p.rows > 4096
                || u32::from(p.clip_top) + u32::from(p.clip_bottom) >= u32::from(p.rows)
                || p.col >= cols
                || p.row >= i64::from(rows)
                || p.cell.0 == 0
                || p.cell.1 == 0
                || p.src[2] == 0
                || p.src[3] == 0
                || u64::from(p.src[0]) + u64::from(p.src[2]) > u64::from(img.width)
                || u64::from(p.src[1]) + u64::from(p.src[3]) > u64::from(img.height)
                || p.seq > saved.seq
            {
                return Err(RestoreError::Value);
            }
            // Rows the restored grid no longer has (a smaller local cap;
            // `history` counts rows a partial snapshot left out): the
            // placement goes.
            if p.row + i64::from(p.rows) - i64::from(p.clip_bottom) <= -(history[s] as i64) {
                continue;
            }
            g.placements[s].push(Placement {
                image: u64::from(p.image) + 1,
                id: if img.id == 0 { 0 } else { p.id },
                abs_row: p.row,
                col: p.col,
                cols: p.cols,
                rows: p.rows,
                clip_top: p.clip_top,
                clip_bottom: p.clip_bottom,
                dest: p.dest,
                cell: p.cell,
                src: p.src,
                z: p.z,
                seq: p.seq,
            });
        }
    }
    g.tick = saved.tick;
    g.seq = saved.seq;
    if let Some(u) = &saved.upload {
        let cmd = Command::parse(&u.control);
        let parsed_whole = u.control.len() <= crate::graphics::command::MAX_CONTROL_BYTES;
        if !parsed_whole
            || cmd.invalid
            || !matches!(cmd.action, b't' | b'T' | b'q')
            || u.bytes.len() > limits.max_payload_bytes
        {
            return Err(RestoreError::Value);
        }
        let b64 = Base64Stream::from_carry(&u.carry, u.padded).ok_or(RestoreError::Value)?;
        let error = match &u.error {
            None => None,
            Some(e) => Some(
                *UPLOAD_ERRORS
                    .iter()
                    .find(|k| **k == e.as_str())
                    .ok_or(RestoreError::Value)?,
            ),
        };
        g.upload = Some(Upload {
            control: u.control.clone(),
            cmd,
            b64,
            bytes: u.bytes.clone(),
            error,
        });
    }
    // Anonymous images nothing shows any more cannot be named again.
    g.collect_unplaced(&[]);
    g.generation = 1;
    Ok(g)
}

/// The transmitted encoding named by a saved format and zlib flag.
fn saved_format(format: u32, zlib: bool) -> Result<ImageFormat, RestoreError> {
    match (format, zlib) {
        (24, _) => Ok(ImageFormat::Rgb),
        (32, _) => Ok(ImageFormat::Rgba),
        (100, false) => Ok(ImageFormat::Png),
        _ => Err(RestoreError::Value),
    }
}

/// Whether `bytes` is a payload the engine could have stored for an image
/// of this size and encoding (the checks of a finished transmission).
fn payload_fits(width: u32, height: u32, format: ImageFormat, zlib: bool, bytes: &[u8]) -> bool {
    match format {
        ImageFormat::Png => png_size(bytes) == Some((width, height)),
        _ if zlib => true,
        _ => {
            let bpp = if format == ImageFormat::Rgb { 3 } else { 4 };
            bytes.len() as u64 == u64::from(width) * u64::from(height) * bpp
        }
    }
}

/// The live data of one saved image, validated.
fn restore_data(s: &SavedImage, limits: &ImageLimits) -> Result<ImageData, RestoreError> {
    let want = u64::from(s.width) * u64::from(s.height) * 4;
    Ok(match &s.data {
        SavedImageData::Encoded {
            format,
            zlib,
            bytes,
        } => {
            if bytes.len() > limits.max_payload_bytes {
                return Err(RestoreError::Limits);
            }
            let format = saved_format(*format, *zlib)?;
            if !payload_fits(s.width, s.height, format, *zlib, bytes) {
                return Err(RestoreError::Value);
            }
            ImageData::Pending {
                format,
                zlib: *zlib,
                bytes: Arc::from(bytes.as_slice()),
                queued: false,
            }
        }
        SavedImageData::Decoded(px) => {
            if px.len() as u64 != want {
                return Err(RestoreError::Value);
            }
            ImageData::Ready(Arc::new(OwnedPixels {
                width: s.width,
                height: s.height,
                data: px.clone(),
            }))
        }
        SavedImageData::Failed => ImageData::Failed,
        SavedImageData::Deferred { tag, payload, len } => {
            match *payload {
                DeferredPayload::Rgba => {
                    if *len != want {
                        return Err(RestoreError::Value);
                    }
                }
                DeferredPayload::Encoded { format, zlib } => {
                    if *len > limits.max_payload_bytes as u64 {
                        return Err(RestoreError::Limits);
                    }
                    let f = saved_format(format, zlib)?;
                    if f != ImageFormat::Png && !zlib {
                        let bpp = if f == ImageFormat::Rgb { 3 } else { 4 };
                        if *len != u64::from(s.width) * u64::from(s.height) * bpp {
                            return Err(RestoreError::Value);
                        }
                    }
                }
            }
            ImageData::Deferred {
                tag: *tag,
                payload: *payload,
                len: *len,
            }
        }
    })
}

/// A version 6 image's saved charge, checked: exactly the decoded size plus
/// the payload while the payload is held (it is the payload the image was
/// stored with); otherwise the decoded size plus at most one payload cap.
fn check_charge(s: &SavedImage, limits: &ImageLimits) -> Result<u64, RestoreError> {
    let decoded = Image::charge_for(s.width, s.height, 0);
    let held = match &s.data {
        SavedImageData::Encoded { bytes, .. } => Some(bytes.len() as u64),
        SavedImageData::Deferred {
            payload: DeferredPayload::Encoded { .. },
            len,
            ..
        } => Some(*len),
        _ => None,
    };
    let ok = match held {
        Some(n) => decoded.checked_add(n) == Some(s.charge),
        None => s.charge >= decoded && s.charge - decoded <= limits.max_payload_bytes as u64,
    };
    if ok {
        Ok(s.charge)
    } else {
        Err(RestoreError::Value)
    }
}

/// The charge of an image from a version 5 state, which has none: the
/// decoded size plus the payload when the payload is held. A decoded or
/// failed image counts its decoded size (the payload it was stored with is
/// not known).
fn derived_charge(s: &SavedImage) -> u64 {
    let payload = match &s.data {
        SavedImageData::Encoded { bytes, .. } => bytes.len() as u64,
        _ => 0,
    };
    Image::charge_for(s.width, s.height, payload)
}

/// `saved` as a version 5 state holds it: no charges, and an image whose
/// data has not arrived is saved as failed (the version 5 layout has no
/// deferred data; remote-sessions spec 6.5).
pub(super) fn down_convert_v5(saved: &mut SavedImages) {
    for img in &mut saved.images {
        img.charge = 0;
        if matches!(img.data, SavedImageData::Deferred { .. }) {
            img.data = SavedImageData::Failed;
        }
    }
}

impl TermState {
    /// Fills the deferred images with `tag` from `bytes` (remote-sessions
    /// spec 6.5): an encoded payload becomes a decode job, RGBA becomes the
    /// pixels. Data of the wrong length, or a payload the engine would not
    /// have stored for that image, marks the image failed. The charge does
    /// not change. Returns the number of images filled.
    pub(super) fn provide_image_pixels(&mut self, tag: u64, bytes: Vec<u8>) -> usize {
        let max_payload = self.config.limits.images.max_payload_bytes;
        let shared: Arc<[u8]> = Arc::from(bytes);
        let mut filled = 0;
        for img in self.graphics.images.values_mut() {
            let ImageData::Deferred {
                tag: t,
                payload,
                len,
            } = img.data
            else {
                continue;
            };
            if t != tag {
                continue;
            }
            filled += 1;
            let right_len = shared.len() as u64 == len;
            img.data = match payload {
                DeferredPayload::Rgba if right_len => ImageData::Ready(Arc::new(OwnedPixels {
                    width: img.width,
                    height: img.height,
                    data: shared.to_vec(),
                })),
                DeferredPayload::Encoded { format, zlib }
                    if right_len && shared.len() <= max_payload =>
                {
                    match saved_format(format, zlib) {
                        Ok(f) if payload_fits(img.width, img.height, f, zlib, &shared) => {
                            ImageData::Pending {
                                format: f,
                                zlib,
                                bytes: shared.clone(),
                                queued: false,
                            }
                        }
                        _ => ImageData::Failed,
                    }
                }
                _ => ImageData::Failed,
            };
        }
        if filled > 0 {
            self.graphics.generation += 1;
        }
        filled
    }
    /// Digest bytes for placements (`Terminal::digest`, appended only when
    /// the active screen has placements).
    pub(super) fn digest_images(&self, mut put: impl FnMut(&[u8])) {
        let slot = usize::from(self.active == crate::grid::Screen::Alternate);
        let g = &self.graphics;
        let top = g.top_abs[slot];
        put(b"images");
        for p in &g.placements[slot] {
            let id = g.images.get(&p.image).map_or(0, |i| i.id);
            put(&id.to_le_bytes());
            put(&p.id.to_le_bytes());
            put(&(p.abs_row - top).to_le_bytes());
            for v in [p.col, p.cols, p.rows, p.clip_top, p.clip_bottom] {
                put(&v.to_le_bytes());
            }
            for v in p.dest.iter().chain(&p.src) {
                put(&v.to_le_bytes());
            }
            put(&p.z.to_le_bytes());
        }
    }
}
