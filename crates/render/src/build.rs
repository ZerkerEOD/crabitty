//! Prepare-side caches and instance building (renderer spec sections 5.2,
//! 6.4, 7.2 and 7.3).
//!
//! - [`RowCache`]: shaped glyphs and row-relative instances per distinct
//!   [`RowContent`], LRU, capacity two screens of rows.
//! - [`GlyphCache`]: `GlyphKey → slot | no pixels | failed`.
//! - [`build_row`]: one row's background, glyph and decoration instances,
//!   with `y` relative to the row's top.

use std::collections::HashMap;

use crabitty_text::{CellMetrics, GlyphFormat, GlyphKey, ShapeCluster, ShapeRow, ShapedGlyph};
use crabitty_vt_core::grid::{LineAttr, Underline};

use crate::atlas::{Atlas, InsertError, Slot};
use crate::capture::RowContent;
use crate::color::{BG_DEFAULT, HIDDEN, OVERLINE, Paint, STRIKE, opaque};
use crate::{AtlasFormat, ChromeIcon, GlyphInstance, GlyphSource, RectInstance, RectKind};

/// What the glyph cache knows about a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GlyphEntry {
    Slot {
        slot: Slot,
        left: i16,
        top: i16,
        color: bool,
    },
    NoPixels,
    /// Rasterisation failed (or the glyph cannot fit any page): draw the
    /// replacement box; never retried within a font generation.
    Failed,
}

/// The atlas has no room and a reset is needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AtlasFull;

#[derive(Debug, Default)]
pub(crate) struct GlyphCache {
    map: HashMap<GlyphKey, GlyphEntry>,
    /// Procedural chrome icons by icon, pixel size and stroke (same atlas,
    /// same lifetime as the glyphs).
    icons: HashMap<(ChromeIcon, u16, u16), GlyphEntry>,
    /// Rasterisations this frame (statistics).
    pub rasterized: u32,
}

impl GlyphCache {
    pub fn clear(&mut self) {
        self.map.clear();
        self.icons.clear();
    }

    /// Looks up or draws `icon` in a `side` × `side` pixel square with
    /// `stroke`-pixel lines. A full atlas yields `None` (not drawn this
    /// frame; chrome never forces a reset).
    pub fn icon(
        &mut self,
        icon: ChromeIcon,
        side: u16,
        stroke: u16,
        atlas: &mut Atlas,
    ) -> Option<GlyphEntry> {
        if let Some(e) = self.icons.get(&(icon, side, stroke)) {
            return Some(*e);
        }
        self.rasterized += 1;
        let data = crate::scene::icon_mask(icon, side, stroke);
        let entry = match atlas.insert(AtlasFormat::Mask8, side, side, &data) {
            Ok(slot) => GlyphEntry::Slot {
                slot,
                left: 0,
                top: 0,
                color: false,
            },
            Err(InsertError::TooLarge) => GlyphEntry::Failed,
            Err(InsertError::Full) => return None,
        };
        self.icons.insert((icon, side, stroke), entry);
        Some(entry)
    }

    /// Looks up or rasterises `key`. With `allow_skip`, a full atlas
    /// yields `Ok(None)` (the glyph is not drawn this frame) instead of
    /// asking for a reset.
    pub fn get<F: GlyphSource>(
        &mut self,
        key: GlyphKey,
        fonts: &mut F,
        atlas: &mut Atlas,
        allow_skip: bool,
    ) -> Result<Option<GlyphEntry>, AtlasFull> {
        if let Some(e) = self.map.get(&key) {
            return Ok(Some(*e));
        }
        self.rasterized += 1;
        let entry = match fonts.rasterize(key) {
            Err(_) => GlyphEntry::Failed,
            Ok(None) => GlyphEntry::NoPixels,
            Ok(Some(g)) if g.width == 0 || g.height == 0 => GlyphEntry::NoPixels,
            Ok(Some(g)) => {
                let (format, color) = match g.format {
                    GlyphFormat::Mask => (AtlasFormat::Mask8, false),
                    GlyphFormat::ColorPremul => (AtlasFormat::Rgba8Premul, true),
                };
                let expect =
                    usize::from(g.width) * usize::from(g.height) * format.bytes_per_texel();
                if g.data.len() != expect {
                    GlyphEntry::Failed
                } else {
                    match atlas.insert(format, g.width, g.height, &g.data) {
                        Ok(slot) => GlyphEntry::Slot {
                            slot,
                            left: g.left,
                            top: g.top,
                            color,
                        },
                        Err(InsertError::TooLarge) => GlyphEntry::Failed,
                        Err(InsertError::Full) if allow_skip => return Ok(None),
                        Err(InsertError::Full) => return Err(AtlasFull),
                    }
                }
            }
        };
        self.map.insert(key, entry);
        Ok(Some(entry))
    }
}

/// Everything about the layout that row instances depend on. Rows are
/// built with the grid's left edge at `x = 0`; assembly moves them to their
/// view, so one cached row serves every pane that shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    pub metrics: CellMetrics,
    /// Columns of the terminal (clipping bound).
    pub cols: u16,
}

impl Layout {
    fn cw(&self) -> i64 {
        i64::from(self.metrics.cell_width.max(1))
    }

    fn ch(&self) -> i64 {
        i64::from(self.metrics.cell_height.max(1))
    }
}

/// A row's instances, `x` relative to the grid's left edge, `y` relative to
/// the row top.
#[derive(Clone, Debug, Default)]
pub(crate) struct RowInstances {
    pub below: Vec<RectInstance>,
    pub glyphs: Vec<GlyphInstance>,
    /// `(first column, cells)` of each glyph, for cursor recolouring.
    pub glyph_cols: Vec<(u16, u16)>,
    pub above: Vec<RectInstance>,
    /// Atlas epoch and layout these were built for.
    pub valid_for: Option<(u64, Layout)>,
}

impl RowInstances {
    fn clear(&mut self) {
        self.below.clear();
        self.glyphs.clear();
        self.glyph_cols.clear();
        self.above.clear();
        self.valid_for = None;
    }
}

/// One cached row.
#[derive(Debug, Default)]
pub(crate) struct RowEntry {
    pub hash: u64,
    pub content: RowContent,
    pub shaped: Vec<ShapedGlyph>,
    pub inst: RowInstances,
    last_used: u64,
    /// Unique per insertion, so a visible row can tell its slot was reused.
    pub id: u64,
}

/// LRU cache of shaped rows.
#[derive(Debug, Default)]
pub(crate) struct RowCache {
    pub entries: Vec<RowEntry>,
    capacity: usize,
    clock: u64,
    next_id: u64,
}

impl RowCache {
    pub fn set_capacity(&mut self, visible_rows: usize) {
        self.capacity = (visible_rows * 2).max(4);
        if self.entries.len() > self.capacity {
            // Shrinking: drop least recently used entries.
            self.entries.sort_by_key(|e| std::cmp::Reverse(e.last_used));
            self.entries.truncate(self.capacity);
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Starts a frame: entries touched from now on are newer than all
    /// earlier ones.
    pub fn tick(&mut self) {
        self.clock += 1;
    }

    pub fn touch(&mut self, i: usize) {
        self.entries[i].last_used = self.clock;
    }

    pub fn find(&self, hash: u64, content: &RowContent) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.hash == hash && e.content == *content)
    }

    /// Inserts `content`, evicting the least recently used entry when full,
    /// and returns its index. The caller shapes into `shaped`.
    pub fn insert(&mut self, hash: u64, content: &RowContent) -> usize {
        self.next_id += 1;
        let i = if self.entries.len() < self.capacity {
            self.entries.push(RowEntry::default());
            self.entries.len() - 1
        } else {
            self.entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.last_used)
                .map_or(0, |(i, _)| i)
        };
        let e = &mut self.entries[i];
        e.hash = hash;
        e.content.clone_from(content);
        e.shaped.clear();
        e.inst.clear();
        e.last_used = self.clock;
        e.id = self.next_id;
        i
    }
}

/// Shapes `content` into `out` (spec 5.2 "Shaping input").
pub(crate) fn shape<F: GlyphSource>(
    content: &RowContent,
    fonts: &mut F,
    out: &mut Vec<ShapedGlyph>,
) {
    out.clear();
    let mut clusters = Vec::with_capacity(content.clusters.len());
    let mut breaks: Vec<u16> = Vec::new();
    let mut prev_fg: Option<[u8; 4]> = None;
    for c in &content.clusters {
        let p = &content.paints[usize::from(c.col)];
        if p.has(HIDDEN) {
            breaks.push(c.col);
            breaks.push(c.col + u16::from(c.width));
            prev_fg = None;
            continue;
        }
        let fg = p.fg_premul();
        if prev_fg.is_some_and(|f| f != fg) {
            breaks.push(c.col);
        }
        prev_fg = Some(fg);
        clusters.push(ShapeCluster {
            col: c.col,
            width: c.width,
            text: content.cluster_text(c),
            style: c.style,
        });
    }
    if let Some(cur) = content.cursor_col {
        let w = content
            .clusters
            .iter()
            .find(|c| c.col == cur)
            .map_or(1, |c| u16::from(c.width));
        breaks.push(cur);
        breaks.push(cur.saturating_add(w));
    }
    breaks.sort_unstable();
    breaks.dedup();
    fonts.shape_row(
        &ShapeRow {
            clusters: &clusters,
            breaks: &breaks,
            cols: u16::try_from(content.paints.len()).unwrap_or(u16::MAX),
        },
        out,
    );
}

/// Clips a 1-D span `[d0, d0 + len)` drawn from texels `[u0, u0 + ulen)` at
/// `scale` destination pixels per texel to `[lo, hi)`. Cuts are rounded up
/// to whole texels.
pub(crate) fn clip(
    d0: i64,
    len: i64,
    lo: i64,
    hi: i64,
    scale: i64,
    u0: u16,
    ulen: u16,
) -> Option<(i64, i64, u16, u16)> {
    let round_up = |v: i64| (v.max(0) + scale - 1) / scale;
    let t0 = round_up(lo - d0);
    let t1 = round_up(d0 + len - hi);
    let tl = i64::from(ulen) - t0 - t1;
    if tl <= 0 {
        return None;
    }
    Some((d0 + t0 * scale, tl * scale, u0 + t0 as u16, tl as u16))
}

fn rect(
    x: i64,
    y: i64,
    w: i64,
    h: i64,
    color: [u8; 4],
    kind: RectKind,
    param: [f32; 2],
) -> RectInstance {
    RectInstance {
        rect: [x as f32, y as f32, w as f32, h as f32],
        color,
        kind: kind as u32,
        param,
    }
}

/// Maps a rectangle of a single-height row to the half of a double-height
/// row (`y` row-relative), clipped to the row. `None` if nothing remains.
fn dh_map(attr: LineAttr, y: i64, h: i64, ch: i64) -> Option<(i64, i64)> {
    let (y, h) = match attr {
        LineAttr::DoubleHeightTop => (2 * y, 2 * h),
        LineAttr::DoubleHeightBottom => (2 * y - ch, 2 * h),
        _ => return Some((y, h)),
    };
    let (a, b) = (y.max(0), (y + h).min(ch));
    (b > a).then_some((a, b - a))
}

/// Builds one row's instances into `out`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_row<F: GlyphSource>(
    content: &RowContent,
    shaped: &[ShapedGlyph],
    layout: &Layout,
    fonts: &mut F,
    glyphs: &mut GlyphCache,
    atlas: &mut Atlas,
    allow_skip: bool,
    out: &mut RowInstances,
) -> Result<(), AtlasFull> {
    out.clear();
    let m = &layout.metrics;
    let (cw, ch) = (layout.cw(), layout.ch());
    let sx: i64 = if content.line_attr == LineAttr::Single {
        1
    } else {
        2
    };
    let cols = i64::from(layout.cols).min(content.paints.len() as i64);
    // Columns that land on screen.
    let vis_cols = (cols + sx - 1) / sx;
    let cell_x = |col: i64| col * cw * sx;
    let grid_right = cols * cw;

    // Backgrounds: runs of one non-default colour.
    let mut col = 0;
    while col < vis_cols {
        let p = content.paints[col as usize];
        if p.has(BG_DEFAULT) {
            col += 1;
            continue;
        }
        let start = col;
        while col < vis_cols && {
            let q = content.paints[col as usize];
            !q.has(BG_DEFAULT) && q.bg == p.bg
        } {
            col += 1;
        }
        let x0 = cell_x(start);
        let x1 = cell_x(col).min(grid_right);
        out.below.push(rect(
            x0,
            0,
            x1 - x0,
            ch,
            opaque(p.bg),
            RectKind::Solid,
            [0.0; 2],
        ));
    }

    // Glyphs.
    for g in shaped {
        let gc = i64::from(g.col);
        if gc >= vis_cols {
            continue;
        }
        let p = content.paints[g.col as usize];
        if p.has(HIDDEN) {
            continue;
        }
        let cells = i64::from(g.cells.max(1));
        let Some(entry) = glyphs.get(g.key, fonts, atlas, allow_skip)? else {
            continue;
        };
        let (slot, left, top, color) = match entry {
            GlyphEntry::NoPixels => continue,
            GlyphEntry::Failed => {
                let x = cell_x(gc);
                let w = (cells * cw * sx).min(grid_right - x);
                if w > 2 && ch > 2 {
                    out.above.push(rect(
                        x + 1,
                        1,
                        w - 2,
                        ch - 2,
                        p.fg_premul(),
                        RectKind::Hollow,
                        [1.0, 0.0],
                    ));
                }
                continue;
            }
            GlyphEntry::Slot {
                slot,
                left,
                top,
                color,
            } => (slot, left, top, color),
        };
        let squeezed = content
            .clusters
            .binary_search_by_key(&g.col, |c| c.col)
            .ok()
            .is_some_and(|i| content.clusters[i].squeezed);
        // Horizontal: pen at the anchor cell, whole pixels.
        let off_x = (i64::from(g.offset_x64.0) + 32).div_euclid(64);
        let off_y = (i64::from(g.offset_x64.1) + 32).div_euclid(64);
        let x0 = cell_x(gc) + (off_x + i64::from(left)) * sx;
        let w = i64::from(slot.w) * sx;
        let cell_l = cell_x(gc);
        let cell_r = cell_x(gc + cells).min(grid_right);
        // Spec 6.4: a glyph is clipped to its cells, except that it may
        // overflow into the next cell when that cell is blank (never past
        // the grid). A squeezed wide cluster never overflows. Daily-driver
        // spec 14.4 mirrors this on the left: an italic overhang (negative
        // left bearing) may reach into a blank cell on the left, never past
        // the grid's left edge.
        let next = gc + cells;
        let hi = if !squeezed && next < vis_cols && content.is_blank(next as u16) {
            cell_x(next + 1).min(grid_right)
        } else {
            cell_r
        };
        let lo = if !squeezed && gc > 0 && content.is_blank((gc - 1) as u16) {
            cell_x(gc - 1)
        } else {
            cell_l
        };
        let Some((x, w, u, uw)) = clip(x0, w, lo, hi, sx, slot.x, slot.w) else {
            continue;
        };
        // Vertical: baseline origin; `offset_x64.1` points down (text crate
        // contract) and `top` is the bitmap top above the baseline; double
        // height doubles and clips.
        let base = i64::from(m.baseline);
        let (y, h, v, vh) = match content.line_attr {
            LineAttr::DoubleHeightTop | LineAttr::DoubleHeightBottom => {
                let y0 = 2 * (base + off_y - i64::from(top))
                    - if content.line_attr == LineAttr::DoubleHeightBottom {
                        ch
                    } else {
                        0
                    };
                let Some(c) = clip(y0, 2 * i64::from(slot.h), 0, ch, 2, slot.y, slot.h) else {
                    continue;
                };
                c
            }
            _ => (
                base + off_y - i64::from(top),
                i64::from(slot.h),
                slot.y,
                slot.h,
            ),
        };
        let a = p.alpha();
        out.glyphs.push(GlyphInstance {
            rect: [x as f32, y as f32, w as f32, h as f32],
            uv: [u, v, uw, vh],
            color: if color { [a, a, a, a] } else { p.fg_premul() },
            page: slot.page,
            format: u16::from(color),
        });
        out.glyph_cols.push((g.col, g.cells.max(1)));
    }

    // Decorations: runs of equal kind and colour.
    let t = i64::from(m.underline_thickness.max(1));
    let ut = i64::from(m.underline_top).min(ch - t).max(0);
    let st_t = i64::from(m.strikeout_thickness.max(1));
    let st = i64::from(m.strikeout_top).min(ch - st_t).max(0);
    let mut push =
        |kind: RectKind, x0: i64, x1: i64, y: i64, h: i64, color: [u8; 4], param: [f32; 2]| {
            if let Some((y, h)) = dh_map(content.line_attr, y, h, ch) {
                out.above.push(rect(x0, y, x1 - x0, h, color, kind, param));
            }
        };
    let deco_runs = |key: &DecoKey<'_>, emit: &mut dyn FnMut(u8, i64, i64, [u8; 4])| {
        let mut col = 0;
        while col < vis_cols {
            let Some(k) = key(&content.paints[col as usize]) else {
                col += 1;
                continue;
            };
            let start = col;
            while col < vis_cols && key(&content.paints[col as usize]) == Some(k) {
                col += 1;
            }
            emit(k.0, cell_x(start), cell_x(col).min(grid_right), k.1);
        }
    };
    let visible = |p: &Paint| !p.has(HIDDEN);
    deco_runs(
        &|p| {
            (visible(p) && p.underline != Underline::None)
                .then(|| (underline_code(p.underline), p.deco_premul()))
        },
        &mut |code, x0, x1, color| match code {
            1 => push(RectKind::Solid, x0, x1, ut, t, color, [0.0; 2]),
            2 => {
                let y1 = ut.min(ch - 3 * t).max(0);
                push(RectKind::Solid, x0, x1, y1, t, color, [0.0; 2]);
                push(RectKind::Solid, x0, x1, y1 + 2 * t, t, color, [0.0; 2]);
            }
            3 => {
                let h = (3 * t).min(ch);
                let y = (ut + t / 2 - h / 2).clamp(0, ch - h);
                push(
                    RectKind::Curly,
                    x0,
                    x1,
                    y,
                    h,
                    color,
                    [t as f32, (cw * sx) as f32],
                );
            }
            4 => push(RectKind::Dotted, x0, x1, ut, t, color, [t as f32, 0.0]),
            _ => {
                let dash = ((cw * sx) / 2).max(2);
                push(
                    RectKind::Dashed,
                    x0,
                    x1,
                    ut,
                    t,
                    color,
                    [t as f32, dash as f32],
                );
            }
        },
    );
    deco_runs(
        &|p| (visible(p) && p.has(STRIKE)).then(|| (0, p.fg_premul())),
        &mut |_, x0, x1, color| push(RectKind::Solid, x0, x1, st, st_t, color, [0.0; 2]),
    );
    deco_runs(
        &|p| (visible(p) && p.has(OVERLINE)).then(|| (0, p.fg_premul())),
        &mut |_, x0, x1, color| push(RectKind::Solid, x0, x1, 0, t, color, [0.0; 2]),
    );
    out.valid_for = Some((atlas.epoch, *layout));
    Ok(())
}

/// A decoration's run key for a cell: `(kind code, colour)`, or `None`.
type DecoKey<'a> = dyn Fn(&Paint) -> Option<(u8, [u8; 4])> + 'a;

fn underline_code(u: Underline) -> u8 {
    match u {
        Underline::None => 0,
        Underline::Single => 1,
        Underline::Double => 2,
        Underline::Curly => 3,
        Underline::Dotted => 4,
        Underline::Dashed => 5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_spans() {
        // Inside: unchanged.
        assert_eq!(clip(10, 8, 0, 100, 1, 5, 8), Some((10, 8, 5, 8)));
        // Right cut.
        assert_eq!(clip(10, 16, 0, 18, 1, 0, 16), Some((10, 8, 0, 8)));
        // Left cut.
        assert_eq!(clip(-2, 8, 0, 100, 1, 3, 8), Some((0, 6, 5, 6)));
        // Doubled: cuts round up to whole texels.
        assert_eq!(clip(0, 16, 3, 100, 2, 0, 8), Some((4, 12, 2, 6)));
        // Nothing left.
        assert_eq!(clip(0, 8, 8, 100, 1, 0, 8), None);
    }

    #[test]
    fn double_height_mapping() {
        assert_eq!(dh_map(LineAttr::Single, 3, 2, 16), Some((3, 2)));
        assert_eq!(dh_map(LineAttr::DoubleHeightTop, 3, 2, 16), Some((6, 4)));
        assert_eq!(dh_map(LineAttr::DoubleHeightTop, 13, 1, 16), None);
        assert_eq!(
            dh_map(LineAttr::DoubleHeightBottom, 13, 1, 16),
            Some((10, 2))
        );
        assert_eq!(dh_map(LineAttr::DoubleHeightBottom, 7, 2, 16), Some((0, 2)));
        assert_eq!(dh_map(LineAttr::DoubleHeightBottom, 2, 2, 16), None);
    }
}
