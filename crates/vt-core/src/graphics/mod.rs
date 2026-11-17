//! Inline images: the Kitty graphics protocol's engine side
//! (`docs/specs/inline-images.md`, ADR 0129).
//!
//! The engine parses graphics commands, assembles chunked transmissions,
//! validates sizes and limits, keeps the image table and the placements of
//! both screens, applies the scroll, erase, reset, alternate-screen and
//! reflow rules, answers, and evicts under pressure. It never decodes: a
//! transmitted image is stored as opaque bytes and handed to the embedder as
//! a [`DecodeJob`] ([`Terminal::take_image_decodes`]); the embedder decodes
//! off the parser thread and returns the pixels as an [`ImagePixels`]
//! handle ([`Terminal::finish_image_decode`]). Placement geometry never
//! depends on decoding: sizes come from the command (`s`, `v`) or from the
//! PNG IHDR header, so the same bytes give the same state everywhere.
//!
//! [`Terminal::take_image_decodes`]: crate::Terminal::take_image_decodes
//! [`Terminal::finish_image_decode`]: crate::Terminal::finish_image_decode

pub(crate) mod codec;
pub(crate) mod command;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use crate::config::ImageLimits;
use codec::Base64Stream;
use command::Command;

/// Identifies one stored image inside one terminal for its lifetime. Never
/// reused by that terminal; not saved in snapshots (a restored terminal
/// numbers its images afresh).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ImageKey(pub u64);

/// Decoded pixels, supplied by the embedder's decoder: premultiplied sRGB
/// RGBA, 8 bits per channel, rows top to bottom, `width * height * 4`
/// bytes. The engine treats them as opaque and only checks the size.
pub trait ImagePixels: Send + Sync + fmt::Debug {
    /// Width in pixels.
    fn width(&self) -> u32;
    /// Height in pixels.
    fn height(&self) -> u32;
    /// The pixels.
    fn rgba(&self) -> &[u8];
}

/// Pixels owned by a plain vector (restored snapshots, tests).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedPixels {
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
    /// Premultiplied RGBA, `width * height * 4` bytes.
    pub data: Vec<u8>,
}

impl ImagePixels for OwnedPixels {
    fn width(&self) -> u32 {
        self.width
    }
    fn height(&self) -> u32 {
        self.height
    }
    fn rgba(&self) -> &[u8] {
        &self.data
    }
}

/// The transmitted encoding of an image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    /// `f=24`: 3 bytes per pixel.
    Rgb,
    /// `f=32`: 4 bytes per pixel, straight alpha.
    Rgba,
    /// `f=100`: a PNG file.
    Png,
}

/// Work for the embedder's decoder.
#[derive(Clone, Debug)]
pub struct DecodeJob {
    /// The image; pass it back to `finish_image_decode`.
    pub key: ImageKey,
    /// Encoding of `data`.
    pub format: ImageFormat,
    /// `data` is zlib-compressed (`o=z`; RGB and RGBA only).
    pub zlib: bool,
    /// Expected width and height. For raw formats the decompressed data
    /// must be exactly `width * height * bpp` bytes; a PNG must have this
    /// IHDR size (it does: the engine read it there).
    pub width: u32,
    /// Expected height.
    pub height: u32,
    /// The payload after base64 (and, for uncompressed raw data, cut to
    /// the exact size).
    pub data: Arc<[u8]>,
}

/// Why decoding failed; each maps to a documented response code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DecodeError {
    /// Corrupt PNG or zlib data, or a stream that inflates beyond the
    /// expected size (`EBADPNG`).
    Corrupt,
    /// Less data than the size needs (`ENODATA`).
    Short,
    /// Over a size limit (`EFBIG`).
    TooLarge,
    /// The decoder's memory budget is exhausted (`ENOSPC`).
    NoMemory,
}

/// Where an image is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageState {
    /// Waiting for (or being) decoded, or restored with its data still to
    /// come (`Terminal::provide_image_pixels`); placements draw nothing yet.
    Pending,
    /// Pixels available.
    Ready,
    /// Decoding failed; placements draw nothing.
    Failed,
}

/// A stored image as the embedder sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageInfo {
    /// Its key.
    pub key: ImageKey,
    /// Protocol id (`i`; 0 for an anonymous image).
    pub id: u32,
    /// Protocol number (`I`; 0 if none).
    pub number: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Decode state.
    pub state: ImageState,
}

/// One placement of the active screen, for the renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PlacementView {
    /// The image.
    pub image: ImageKey,
    /// The image's protocol id (0 for anonymous images); orders placements
    /// of equal `z`.
    pub image_id: u32,
    /// Placement id (`p`), 0 if none.
    pub id: u32,
    /// Row of the anchor cell relative to the top of the active area;
    /// negative rows are scrollback (`-1` the newest history row).
    pub row: i64,
    /// Column of the anchor cell.
    pub col: u16,
    /// Footprint in cells.
    pub cols: u16,
    /// Footprint in rows.
    pub rows: u16,
    /// Footprint rows hidden at the top and bottom by scroll-region
    /// clipping (inline-images spec 7.1); the visible rows are
    /// `row + clip_top .. row + rows - clip_bottom`.
    pub clip_top: u16,
    /// See `clip_top`.
    pub clip_bottom: u16,
    /// Drawing rectangle `x, y, w, h` in pixels relative to the anchor
    /// cell's top-left corner, at the cell size `cell`.
    pub dest: [u32; 4],
    /// Cell width and height in pixels when the placement was made; the
    /// renderer scales `dest` by the current cell size over this.
    pub cell: (u16, u16),
    /// Source rectangle `x, y, w, h` in image pixels.
    pub src: [u32; 4],
    /// Z-index.
    pub z: i32,
    /// Creation order (orders placements of equal `z` and image id).
    pub seq: u64,
}

impl PlacementView {
    /// First and one-past-last visible row, relative to the active top.
    pub fn visible_rows(&self) -> (i64, i64) {
        (
            self.row + i64::from(self.clip_top),
            self.row + i64::from(self.rows) - i64::from(self.clip_bottom),
        )
    }
}

/// Where an image's pixels are.
#[derive(Clone, Debug)]
pub(crate) enum ImageData {
    /// Payload awaiting decoding; `queued` once handed to the embedder.
    Pending {
        format: ImageFormat,
        zlib: bool,
        bytes: Arc<[u8]>,
        queued: bool,
    },
    Ready(Arc<dyn ImagePixels>),
    Failed,
    /// Restored without its data, which the embedder supplies later
    /// (`Terminal::provide_image_pixels`; remote-sessions spec 6.5).
    Deferred {
        tag: u64,
        payload: crate::snapshot::DeferredPayload,
        len: u64,
    },
}

/// A response waiting for the decoder (inline-images spec 3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Deferred {
    pub id: u32,
    pub number: u32,
    pub placement: u32,
    pub quiet: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct Image {
    pub id: u32,
    pub number: u32,
    pub width: u32,
    pub height: u32,
    pub data: ImageData,
    /// Deterministic "last used" tick (transmitted or placed).
    pub last_use: u64,
    pub deferred: Option<Deferred>,
    /// Bytes this image counts against `max_memory_bytes`, fixed when it
    /// was stored (remote-sessions spec 6.5): its decoded size plus the
    /// payload it was stored with. Decoding, a decode failure and pixels
    /// supplied later never change it, so which image a later transmission
    /// evicts depends only on the bytes, not on decode timing.
    pub charge: u64,
}

impl Image {
    /// The charge of an image stored now: `width * height * 4` plus the
    /// payload held for decoding.
    pub(crate) fn charge_for(width: u32, height: u32, payload: u64) -> u64 {
        u64::from(width) * u64::from(height) * 4 + payload
    }

    /// Bytes this image counts against `max_memory_bytes` (its fixed
    /// charge).
    pub(crate) fn cost(&self) -> u64 {
        self.charge
    }

    pub(crate) fn state(&self) -> ImageState {
        match self.data {
            ImageData::Pending { .. } | ImageData::Deferred { .. } => ImageState::Pending,
            ImageData::Ready(_) => ImageState::Ready,
            ImageData::Failed => ImageState::Failed,
        }
    }
}

/// A placement. `abs_row` is absolute against the screen's `top_abs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement {
    pub image: u64,
    pub id: u32,
    pub abs_row: i64,
    pub col: u16,
    pub cols: u16,
    pub rows: u16,
    pub clip_top: u16,
    pub clip_bottom: u16,
    pub dest: [u32; 4],
    pub cell: (u16, u16),
    pub src: [u32; 4],
    pub z: i32,
    pub seq: u64,
}

impl Placement {
    /// Visible rows `[top, end)` relative to the active top.
    pub(crate) fn rows_rel(&self, top_abs: i64) -> (i64, i64) {
        let r = self.abs_row - top_abs;
        (
            r + i64::from(self.clip_top),
            r + i64::from(self.rows) - i64::from(self.clip_bottom),
        )
    }

    /// Columns `[left, end)`.
    pub(crate) fn cols_range(&self) -> (u32, u32) {
        (
            u32::from(self.col),
            u32::from(self.col) + u32::from(self.cols),
        )
    }
}

/// A chunked transmission in assembly.
#[derive(Clone, Debug)]
pub(crate) struct Upload {
    /// The first chunk's control data, as received (snapshots).
    pub control: Vec<u8>,
    pub cmd: Command,
    pub b64: Base64Stream,
    pub bytes: Vec<u8>,
    /// The first error; the rest of the transmission is skipped.
    pub error: Option<&'static str>,
}

/// The engine's image state (crate-internal; `TermState::graphics`).
#[derive(Clone, Debug, Default)]
pub(crate) struct Graphics {
    pub images: BTreeMap<u64, Image>,
    pub next_key: u64,
    /// Placements per screen (0 primary, 1 alternate).
    pub placements: [Vec<Placement>; 2],
    /// Absolute row number of the top active row, per screen. Only
    /// meaningful relative to that screen's placements, so it is not
    /// maintained while a screen has none.
    pub top_abs: [i64; 2],
    pub upload: Option<Upload>,
    /// "Last used" clock and placement sequence (deterministic counters).
    pub tick: u64,
    pub seq: u64,
    /// Bumped on every change a renderer must see (not on full-screen
    /// scrolls, which damage the grid anyway).
    pub generation: u64,
}

impl Graphics {
    pub(crate) fn has_placements(&self, screen: usize) -> bool {
        !self.placements[screen].is_empty()
    }

    pub(crate) fn memory(&self) -> u64 {
        self.images.values().map(Image::cost).sum::<u64>()
            + self.upload.as_ref().map_or(0, |u| u.bytes.len() as u64)
    }

    pub(crate) fn placement_count(&self) -> usize {
        self.placements[0].len() + self.placements[1].len()
    }

    pub(crate) fn touch(&mut self, key: u64) {
        self.tick += 1;
        if let Some(img) = self.images.get_mut(&key) {
            img.last_use = self.tick;
        }
    }

    /// The key of the image with protocol id `id`.
    pub(crate) fn by_id(&self, id: u32) -> Option<u64> {
        if id == 0 {
            return None;
        }
        self.images
            .iter()
            .find(|(_, i)| i.id == id)
            .map(|(k, _)| *k)
    }

    /// The newest image with number `n`.
    pub(crate) fn by_number(&self, n: u32) -> Option<u64> {
        if n == 0 {
            return None;
        }
        self.images
            .iter()
            .rev()
            .find(|(_, i)| i.number == n)
            .map(|(k, _)| *k)
    }

    /// An unused image id: one above the largest in use, wrapping to the
    /// smallest free id from 1 (inline-images spec 4.5).
    pub(crate) fn free_id(&self) -> u32 {
        let max = self.images.values().map(|i| i.id).max().unwrap_or(0);
        if max < u32::MAX {
            return max + 1;
        }
        let mut used: Vec<u32> = self.images.values().map(|i| i.id).collect();
        used.sort_unstable();
        let mut want = 1u32;
        for u in used {
            if u == want {
                want += 1;
            } else if u > want {
                break;
            }
        }
        want
    }

    /// Removes an image and every placement of it. Returns whether it
    /// existed.
    pub(crate) fn remove_image(&mut self, key: u64) -> bool {
        let existed = self.images.remove(&key).is_some();
        for p in &mut self.placements {
            p.retain(|x| x.image != key);
        }
        if existed {
            self.generation += 1;
        }
        existed
    }

    /// Deletes images that can no longer be shown: anonymous images
    /// without placements (nothing can name them), and, when `free` is
    /// given, the images in it that have no placement left.
    pub(crate) fn collect_unplaced(&mut self, free: &[u64]) {
        let placed = |g: &Self, k: u64| g.placements.iter().flatten().any(|p| p.image == k);
        let doomed: Vec<u64> = self
            .images
            .iter()
            .filter(|(k, i)| (i.id == 0 || free.contains(k)) && !placed(self, **k))
            .map(|(k, _)| *k)
            .collect();
        for k in doomed {
            self.images.remove(&k);
            self.generation += 1;
        }
    }

    /// Makes room for an image of `cost` bytes (inline-images spec 9):
    /// evicts images without placements, then images placed only outside
    /// the active area, then the rest, each tier least recently used
    /// first. `visible(p, screen)` says whether a placement is visible.
    /// Returns false when the image cannot fit at all.
    pub(crate) fn make_room(
        &mut self,
        cost: u64,
        limits: &ImageLimits,
        active_screen: usize,
        rows: u16,
    ) -> bool {
        if cost > limits.max_memory_bytes {
            return false;
        }
        loop {
            let mem = self.memory();
            let count = self.images.len() as u64;
            if mem + cost <= limits.max_memory_bytes && count < u64::from(limits.max_images) {
                return true;
            }
            let tier = |g: &Self, k: u64| -> u8 {
                let mut any = false;
                for (s, list) in g.placements.iter().enumerate() {
                    for p in list.iter().filter(|p| p.image == k) {
                        any = true;
                        let (a, b) = p.rows_rel(g.top_abs[s]);
                        if s == active_screen && b > 0 && a < i64::from(rows) {
                            return 2;
                        }
                    }
                }
                u8::from(any)
            };
            let victim = self
                .images
                .iter()
                .map(|(k, i)| ((tier(self, *k), i.last_use, *k), *k))
                .min()
                .map(|(_, k)| k);
            match victim {
                Some(k) => {
                    self.remove_image(k);
                }
                None => return false,
            }
        }
    }

    /// Adds a placement, replacing one with the same non-zero image id and
    /// placement id, and dropping the oldest when over the limit.
    pub(crate) fn add_placement(&mut self, screen: usize, p: Placement, image_id: u32, limit: u32) {
        if image_id != 0 && p.id != 0 {
            let same = |x: &Placement| x.image == p.image && x.id == p.id;
            for list in &mut self.placements {
                list.retain(|x| !same(x));
            }
        }
        while self.placement_count() >= limit as usize {
            let oldest = (0..2)
                .filter_map(|s| {
                    self.placements[s]
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, x)| x.seq)
                        .map(|(i, x)| (x.seq, s, i))
                })
                .min();
            match oldest {
                Some((_, s, i)) => {
                    self.placements[s].remove(i);
                }
                None => break,
            }
        }
        self.placements[screen].push(p);
        self.generation += 1;
        self.collect_unplaced(&[]);
    }

    pub(crate) fn reset(&mut self) {
        let generation = self.generation + 1;
        let next_key = self.next_key;
        *self = Self::default();
        self.generation = generation;
        self.next_key = next_key;
    }

    // ------------------------------------------------------------ scrolling

    /// A scroll up by `n` of rows `top..=bottom`, columns `left..=right`
    /// on `screen` (inline-images spec 7.1). `history` is true when the
    /// scrolled-out rows went to scrollback (primary, full width, top at
    /// row 0); `full` when the region is the whole screen. `history_len`
    /// is the scrollback length after the scroll.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn scroll_up(
        &mut self,
        screen: usize,
        region: (u16, u16, u16, u16),
        n: u16,
        full: bool,
        history: bool,
        history_len: usize,
    ) {
        if self.placements[screen].is_empty() || n == 0 {
            return;
        }
        let (top, bottom, left, right) = region;
        let n64 = i64::from(n);
        if full || history {
            let old_top = self.top_abs[screen];
            self.top_abs[screen] += n64;
            if !full {
                // Rows below the region stay where they are: placements
                // not inside the region keep their screen position.
                for p in &mut self.placements[screen] {
                    let (_, end) = p.rows_rel(old_top);
                    if end - 1 > i64::from(bottom) {
                        p.abs_row += n64;
                    }
                }
            }
            self.prune(screen, history_len);
            return;
        }
        let top_abs = self.top_abs[screen];
        let mut changed = false;
        self.placements[screen].retain_mut(|p| {
            let (a, b) = p.rows_rel(top_abs);
            let (l, r) = p.cols_range();
            let inside = a >= i64::from(top)
                && b - 1 <= i64::from(bottom)
                && l >= u32::from(left)
                && r - 1 <= u32::from(right);
            if !inside {
                return true;
            }
            changed = true;
            p.abs_row -= n64;
            let new_a = a - n64;
            if new_a < i64::from(top) {
                let cut = i64::from(top) - (p.abs_row - top_abs);
                p.clip_top = u16::try_from(cut.max(0)).unwrap_or(u16::MAX);
            }
            u32::from(p.clip_top) + u32::from(p.clip_bottom) < u32::from(p.rows)
        });
        if changed {
            self.generation += 1;
            self.collect_unplaced(&[]);
        }
    }

    /// A scroll down by `n` of a region (never feeds scrollback).
    pub(crate) fn scroll_down(&mut self, screen: usize, region: (u16, u16, u16, u16), n: u16) {
        if self.placements[screen].is_empty() || n == 0 {
            return;
        }
        let (top, bottom, left, right) = region;
        let n64 = i64::from(n);
        let top_abs = self.top_abs[screen];
        let mut changed = false;
        self.placements[screen].retain_mut(|p| {
            let (a, b) = p.rows_rel(top_abs);
            let (l, r) = p.cols_range();
            let inside = a >= i64::from(top)
                && b - 1 <= i64::from(bottom)
                && l >= u32::from(left)
                && r - 1 <= u32::from(right);
            if !inside {
                return true;
            }
            changed = true;
            p.abs_row += n64;
            let new_b = b + n64;
            if new_b - 1 > i64::from(bottom) {
                let row = p.abs_row - top_abs;
                let cut = row + i64::from(p.rows) - 1 - i64::from(bottom);
                p.clip_bottom = u16::try_from(cut.max(0)).unwrap_or(u16::MAX);
            }
            u32::from(p.clip_top) + u32::from(p.clip_bottom) < u32::from(p.rows)
        });
        if changed {
            self.generation += 1;
            self.collect_unplaced(&[]);
        }
    }

    /// Deletes placements that left the scrollback (or, on the alternate
    /// screen, scrolled off the top).
    pub(crate) fn prune(&mut self, screen: usize, history_len: usize) {
        let top_abs = self.top_abs[screen];
        let limit = -(history_len as i64);
        let before = self.placements[screen].len();
        self.placements[screen].retain(|p| p.rows_rel(top_abs).1 > limit);
        if self.placements[screen].len() != before {
            self.generation += 1;
            self.collect_unplaced(&[]);
        }
    }

    /// Deletes the placements of `screen` matching `pred` (given the
    /// placement and its visible rows relative to the active top); with
    /// `free`, also the affected images left without placements.
    pub(crate) fn delete_where(
        &mut self,
        screen: usize,
        free: bool,
        mut pred: impl FnMut(&Placement, (i64, i64)) -> bool,
    ) {
        let top_abs = self.top_abs[screen];
        let mut affected: Vec<u64> = Vec::new();
        self.placements[screen].retain(|p| {
            if pred(p, p.rows_rel(top_abs)) {
                affected.push(p.image);
                false
            } else {
                true
            }
        });
        if !affected.is_empty() {
            self.generation += 1;
        }
        affected.sort_unstable();
        affected.dedup();
        self.collect_unplaced(if free { &affected } else { &[] });
    }
}
