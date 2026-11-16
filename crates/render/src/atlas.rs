//! The CPU side of the glyph atlas: shelf packing, page bookkeeping and the
//! per-frame upload list (renderer spec section 5.2).
//!
//! Pages are allocated per format (`Mask8`, `Rgba8Premul`), at most
//! [`MAX_PAGES_PER_FORMAT`] each. A page is [`DEFAULT_PAGE_EDGE`] texels
//! square, or larger (a power of two) when one glyph needs it, and never
//! larger than `min(BackendCaps::max_texture_size, 4096)`. Packing is
//! shelves: a glyph goes on the lowest-waste shelf it fits, else on a new
//! shelf. When nothing fits and no page can be added the caller resets the
//! whole atlas (spec: whole-atlas reset, our choice). Pixels are not kept on
//! the CPU after upload: a reset or a GPU loss re-rasterises.
//!
//! Glyphs are separated by [`PAD`] unused texels; with nearest sampling and
//! whole-texel source rectangles nothing outside a glyph's rectangle is
//! ever sampled, so the padding is a safety margin only.

use std::ops::Range;

use crate::{AtlasFormat, AtlasPageDesc};

/// Default page edge in texels.
pub(crate) const DEFAULT_PAGE_EDGE: u16 = 1024;
/// Largest page edge regardless of device limits.
pub(crate) const MAX_PAGE_EDGE: u32 = 4096;
/// Pages per format before the atlas must be reset.
pub(crate) const MAX_PAGES_PER_FORMAT: usize = 4;
/// Unused texels right of and below every glyph.
pub(crate) const PAD: u16 = 1;

/// Where a glyph's texels are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Slot {
    pub page: u16,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

/// Why a glyph was not placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InsertError {
    /// Every page of the format is full and no page can be added: reset.
    Full,
    /// The glyph is larger than the largest page the device allows.
    TooLarge,
}

#[derive(Clone, Copy, Debug)]
struct Shelf {
    y: u16,
    h: u16,
    x: u16,
}

#[derive(Clone, Debug)]
struct Page {
    format: AtlasFormat,
    width: u16,
    height: u16,
    shelves: Vec<Shelf>,
    next_y: u16,
}

impl Page {
    fn alloc(&mut self, w: u16, h: u16) -> Option<(u16, u16)> {
        let fits = |s: &Shelf| s.h >= h && u32::from(s.x) + u32::from(w) <= u32::from(self.width);
        // Lowest-waste shelf among those not much taller than the glyph.
        let tight = self
            .shelves
            .iter_mut()
            .filter(|s| fits(s) && s.h <= h + h / 4 + 2)
            .min_by_key(|s| s.h);
        if let Some(s) = tight {
            let x = s.x;
            s.x += w;
            return Some((x, s.y));
        }
        if u32::from(self.next_y) + u32::from(h) <= u32::from(self.height) && w <= self.width {
            let y = self.next_y;
            self.next_y += h;
            self.shelves.push(Shelf { y, h, x: w });
            return Some((0, y));
        }
        // Out of fresh rows: accept a taller shelf.
        let s = self
            .shelves
            .iter_mut()
            .filter(|s| fits(s))
            .min_by_key(|s| s.h)?;
        let x = s.x;
        s.x += w;
        Some((x, s.y))
    }
}

/// One rectangle of texels to upload this frame; `data` indexes the
/// staging buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingUpload {
    pub page: u16,
    pub rect: [u16; 4],
    pub data: Range<usize>,
}

/// The atlas.
#[derive(Debug, Default)]
pub(crate) struct Atlas {
    pages: Vec<Page>,
    max_edge: u16,
    /// Bumped by every reset; cached instances that reference slots are
    /// valid only within one epoch.
    pub epoch: u64,
    /// The backend must drop every page before this frame's changes.
    pub reset_pending: bool,
    pub new_pages: Vec<AtlasPageDesc>,
    pub uploads: Vec<PendingUpload>,
    pub staging: Vec<u8>,
}

impl Atlas {
    pub fn new() -> Self {
        Self {
            max_edge: DEFAULT_PAGE_EDGE,
            ..Self::default()
        }
    }

    /// Starts a frame: clears last frame's change lists and applies the
    /// device limit.
    pub fn begin_frame(&mut self, max_texture_size: u32) {
        self.new_pages.clear();
        self.uploads.clear();
        self.staging.clear();
        self.max_edge = max_texture_size.clamp(1, MAX_PAGE_EDGE) as u16;
    }

    /// Drops every page. The frame being built then starts from an empty
    /// atlas and tells the backend to drop its pages.
    pub fn reset(&mut self) {
        self.pages.clear();
        self.new_pages.clear();
        self.uploads.clear();
        self.staging.clear();
        self.epoch += 1;
        self.reset_pending = true;
    }

    /// Pages in use.
    #[cfg(test)]
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Places a `w`×`h` glyph of `format` and queues its texels.
    pub fn insert(
        &mut self,
        format: AtlasFormat,
        w: u16,
        h: u16,
        data: &[u8],
    ) -> Result<Slot, InsertError> {
        debug_assert_eq!(
            data.len(),
            usize::from(w) * usize::from(h) * format.bytes_per_texel()
        );
        let (pw, ph) = (u32::from(w) + u32::from(PAD), u32::from(h) + u32::from(PAD));
        if pw > u32::from(self.max_edge) || ph > u32::from(self.max_edge) {
            return Err(InsertError::TooLarge);
        }
        let (pw, ph) = (pw as u16, ph as u16);
        let mut placed = None;
        for (i, p) in self.pages.iter_mut().enumerate() {
            if p.format == format
                && let Some((x, y)) = p.alloc(pw, ph)
            {
                placed = Some((i, x, y));
                break;
            }
        }
        if placed.is_none() {
            let used = self.pages.iter().filter(|p| p.format == format).count();
            if used >= MAX_PAGES_PER_FORMAT || self.pages.len() >= usize::from(u16::MAX) {
                return Err(InsertError::Full);
            }
            let need = u32::from(pw.max(ph)).next_power_of_two();
            let edge = need
                .max(u32::from(DEFAULT_PAGE_EDGE))
                .min(u32::from(self.max_edge)) as u16;
            let mut page = Page {
                format,
                width: edge,
                height: edge,
                shelves: Vec::new(),
                next_y: 0,
            };
            let (x, y) = page.alloc(pw, ph).ok_or(InsertError::TooLarge)?;
            let n = self.pages.len();
            self.new_pages.push(AtlasPageDesc {
                page: n as u16,
                format,
                width: edge,
                height: edge,
            });
            self.pages.push(page);
            placed = Some((n, x, y));
        }
        let (page, x, y) = placed.ok_or(InsertError::Full)?;
        let start = self.staging.len();
        self.staging.extend_from_slice(data);
        self.uploads.push(PendingUpload {
            page: page as u16,
            rect: [x, y, w, h],
            data: start..self.staging.len(),
        });
        Ok(Slot {
            page: page as u16,
            x,
            y,
            w,
            h,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mask(w: u16, h: u16) -> Vec<u8> {
        vec![7; usize::from(w) * usize::from(h)]
    }

    #[test]
    fn packs_on_shelves_without_overlap() {
        let mut a = Atlas::new();
        a.begin_frame(64);
        let mut slots = Vec::new();
        for i in 0..20u16 {
            let h = 8 + (i % 3);
            slots.push(a.insert(AtlasFormat::Mask8, 7, h, &mask(7, h)).unwrap());
        }
        assert_eq!(a.page_count(), 1);
        assert_eq!(a.new_pages.len(), 1);
        assert_eq!(a.new_pages[0].width, 64);
        for (i, s) in slots.iter().enumerate() {
            assert!(u32::from(s.x) + u32::from(s.w) < 64 && u32::from(s.y) + u32::from(s.h) < 64);
            for t in &slots[i + 1..] {
                let disjoint = s.x + s.w + PAD <= t.x
                    || t.x + t.w + PAD <= s.x
                    || s.y + s.h + PAD <= t.y
                    || t.y + t.h + PAD <= s.y;
                assert!(disjoint, "{s:?} overlaps {t:?}");
            }
        }
        assert_eq!(a.uploads.len(), 20);
        assert_eq!(
            a.uploads[3].data.len(),
            usize::from(slots[3].w * slots[3].h)
        );
    }

    #[test]
    fn adds_pages_per_format_then_reports_full() {
        let mut a = Atlas::new();
        a.begin_frame(32);
        // 15×15 + pad = 16: four per 32² page.
        let d = mask(15, 15);
        for _ in 0..16 {
            a.insert(AtlasFormat::Mask8, 15, 15, &d).unwrap();
        }
        assert_eq!(a.page_count(), 4);
        assert_eq!(
            a.insert(AtlasFormat::Mask8, 15, 15, &d),
            Err(InsertError::Full)
        );
        // The colour format has its own pages.
        let c = vec![1; 15 * 15 * 4];
        let s = a.insert(AtlasFormat::Rgba8Premul, 15, 15, &c).unwrap();
        assert_eq!(s.page, 4);
        assert_eq!(a.new_pages.last().unwrap().format, AtlasFormat::Rgba8Premul);
        // Reset empties everything and bumps the epoch.
        let e = a.epoch;
        a.reset();
        assert!(a.reset_pending && a.epoch == e + 1 && a.page_count() == 0);
        assert!(a.uploads.is_empty() && a.new_pages.is_empty());
        assert_eq!(a.insert(AtlasFormat::Mask8, 15, 15, &d).unwrap().page, 0);
    }

    #[test]
    fn page_size_follows_limits() {
        let mut a = Atlas::new();
        a.begin_frame(1 << 20);
        a.insert(AtlasFormat::Mask8, 4, 4, &mask(4, 4)).unwrap();
        assert_eq!(a.new_pages[0].width, DEFAULT_PAGE_EDGE);
        // A glyph larger than the default page gets a larger page.
        a.insert(AtlasFormat::Mask8, 1500, 10, &mask(1500, 10))
            .unwrap();
        assert_eq!(a.new_pages[1].width, 2048);
        assert_eq!(
            a.insert(AtlasFormat::Mask8, 4096, 1, &mask(4096, 1)),
            Err(InsertError::TooLarge)
        );
        a.begin_frame(16);
        assert!(a.new_pages.is_empty() && a.uploads.is_empty());
        assert_eq!(
            a.insert(AtlasFormat::Rgba8Premul, 16, 1, &[0; 64]),
            Err(InsertError::TooLarge)
        );
    }
}
