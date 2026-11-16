//! The renderer core.

use std::time::Instant;

use hermitty_text::{CellMetrics, FontSystem, ShapedGlyph};
use hermitty_vt_core::Terminal;
use hermitty_vt_core::grid::{LineAttr, Underline};
use hermitty_vt_core::term::CursorShape;
use hermitty_vt_core::{Size, unicode};

use crate::atlas::Atlas;
use crate::build::{GlyphCache, Layout, RowCache, RowInstances, build_row, shape};
use crate::capture::{Cluster, RowContent};
use crate::color::{BG_DEFAULT, Colors, Paint, opaque, premul};
use crate::{
    AtlasPageDesc, AtlasUpload, BackendCaps, Frame, GlyphInstance, GlyphSource, GridGeometry, Pass,
    Preedit, RectInstance, RectKind, RenderOptions, Span, SurfaceSize, SyncDecision, SyncGate,
    ViewInput,
};

/// What [`Renderer::capture`] found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureOutcome {
    /// Something visible changed; the shell should draw a frame.
    pub changed: bool,
    /// A synchronized update is holding the previous frame.
    pub held_by_sync: bool,
    /// Capture again no later than this (sync timeout); the shell
    /// schedules a wake-up.
    pub wake_at: Option<Instant>,
}

/// Counters of the last [`Renderer::capture`] and
/// [`Renderer::prepare_frame`], for tests, benchmarks and the startup trace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderStats {
    /// Rows copied by the last capture.
    pub rows_captured: u32,
    /// Captured rows the last prepare found in the row cache.
    pub row_cache_hits: u32,
    /// Captured rows the last prepare had to shape.
    pub row_cache_misses: u32,
    /// Glyphs rasterised by the last prepare.
    pub glyphs_rasterized: u32,
    /// Atlas resets in the last prepare (eviction, font generation change
    /// or GPU loss).
    pub atlas_resets: u32,
}

/// The cursor as captured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CursorSnap {
    /// Viewport row, `None` when scrolled out of view.
    vrow: Option<u16>,
    col: u16,
    shape: CursorShape,
    /// DECTCEM.
    visible: bool,
}

/// Non-terminal view state copied at capture.
#[derive(Clone, Debug, Default, PartialEq)]
struct ViewState {
    scroll_back: u32,
    selection: Vec<Span>,
    preedit: Option<Preedit>,
    banner: Option<String>,
    focused: bool,
    blink_on: bool,
}

#[derive(Clone, Debug, Default)]
struct VisRow {
    content: RowContent,
    /// Captured since the last prepare (needs a cache lookup).
    dirty: bool,
    /// Row-cache index and entry id from the last prepare.
    slot: Option<(usize, u64)>,
}

/// A frame built by [`Renderer::prepare_frame`]. It owns the small
/// per-frame tables (upload list, passes) and borrows the instance arrays
/// from the renderer; [`PreparedFrame::frame`] gives the backend its view.
#[derive(Clone, Debug)]
pub struct PreparedFrame<'a> {
    size: [u32; 2],
    clear: [u8; 4],
    reset_atlas: bool,
    new_pages: &'a [AtlasPageDesc],
    uploads: Vec<AtlasUpload<'a>>,
    passes: [Pass<'a>; 2],
}

impl PreparedFrame<'_> {
    /// The frame to hand to [`Backend::draw`](crate::Backend::draw).
    pub fn frame(&self) -> Frame<'_> {
        Frame {
            size: self.size,
            clear: self.clear,
            reset_atlas: self.reset_atlas,
            new_pages: self.new_pages,
            uploads: &self.uploads,
            passes: &self.passes,
        }
    }
}

/// Turns terminal state into [`Frame`]s.
///
/// Two steps per frame, so the terminal lock is held only briefly
/// (renderer spec section 4):
///
/// 1. [`Renderer::capture`], with the pane's terminal locked: copies the
///    damaged visible rows (resolved colours, cluster text, flags), the
///    cursor and the modes the renderer needs, then calls
///    `Terminal::clear_damage`. Nothing is shaped or rasterised here.
/// 2. [`Renderer::prepare_frame`], after unlocking: shapes changed rows
///    (row cache), rasterises missing glyphs into the CPU atlas, and builds
///    the instance arrays.
///
/// The shell then hands the frame to its [`Backend`](crate::Backend).
///
/// The type parameter is the font source; the product uses
/// [`FontSystem`], tests use a fake ([`GlyphSource`]).
#[derive(Debug)]
pub struct Renderer<F: GlyphSource = FontSystem> {
    fonts: F,
    options: RenderOptions,
    geometry: GridGeometry,
    sync: SyncGate,
    // Captured state.
    rows: Vec<VisRow>,
    size: Size,
    colors: Colors,
    cursor: Option<CursorSnap>,
    view: ViewState,
    ambiguous_wide: bool,
    recapture_all: bool,
    need: Vec<bool>,
    // Prepare state.
    row_cache: RowCache,
    glyph_cache: GlyphCache,
    atlas: Atlas,
    font_generation: u64,
    gpu_lost: bool,
    shaped: Vec<ShapedGlyph>,
    overlay_inst: RowInstances,
    // Frame buffers.
    below: Vec<RectInstance>,
    glyphs: Vec<GlyphInstance>,
    above: Vec<RectInstance>,
    o_below: Vec<RectInstance>,
    o_glyphs: Vec<GlyphInstance>,
    o_above: Vec<RectInstance>,
    stats: RenderStats,
}

impl<F: GlyphSource> Renderer<F> {
    /// A renderer for `surface` using the loaded `fonts`.
    pub fn new(fonts: F, options: RenderOptions, surface: SurfaceSize) -> Self {
        let geometry = GridGeometry::compute(surface, &fonts.metrics(), options.padding);
        let font_generation = fonts.generation();
        Self {
            fonts,
            options,
            geometry,
            sync: SyncGate::default(),
            rows: Vec::new(),
            size: Size::new(0, 0),
            colors: Colors::default(),
            cursor: None,
            view: ViewState {
                focused: true,
                blink_on: true,
                ..ViewState::default()
            },
            ambiguous_wide: false,
            recapture_all: true,
            need: Vec::new(),
            row_cache: RowCache::default(),
            glyph_cache: GlyphCache::default(),
            atlas: Atlas::new(),
            font_generation,
            gpu_lost: false,
            shaped: Vec::new(),
            overlay_inst: RowInstances::default(),
            below: Vec::new(),
            glyphs: Vec::new(),
            above: Vec::new(),
            o_below: Vec::new(),
            o_glyphs: Vec::new(),
            o_above: Vec::new(),
            stats: RenderStats::default(),
        }
    }

    /// The font system (for discovery installs and config changes).
    pub fn fonts_mut(&mut self) -> &mut F {
        &mut self.fonts
    }

    /// The font system.
    pub fn fonts(&self) -> &F {
        &self.fonts
    }

    /// Current layout.
    pub fn geometry(&self) -> GridGeometry {
        self.geometry
    }

    /// Counters of the last capture and prepare.
    pub fn stats(&self) -> RenderStats {
        self.stats
    }

    /// Applies live colour, padding and cursor options. Every visible row
    /// is captured again on the next capture.
    pub fn set_options(&mut self, options: RenderOptions) -> GridGeometry {
        self.options = options;
        self.recapture_all = true;
        self.relayout(self.geometry.surface)
    }

    /// The surface changed size or scale. Returns the new layout; the
    /// caller resizes the terminal and the PTY when `grid` changed. A scale
    /// change also updates the font system (re-rasterise at the new scale).
    pub fn set_surface(&mut self, surface: SurfaceSize) -> GridGeometry {
        self.fonts.set_scale(surface.scale);
        self.relayout(surface)
    }

    /// Recomputes the layout after a font change (metrics changed).
    pub fn relayout(&mut self, surface: SurfaceSize) -> GridGeometry {
        self.geometry = GridGeometry::compute(surface, &self.fonts.metrics(), self.options.padding);
        self.geometry
    }

    /// Step 1, under the terminal lock. Honours mode 2026 through
    /// [`SyncGate`]: while a synchronized update is open (and not timed
    /// out) nothing is captured and damage is left in place so it
    /// accumulates.
    pub fn capture(
        &mut self,
        term: &mut Terminal,
        view: &ViewInput<'_>,
        now: Instant,
    ) -> CaptureOutcome {
        if let SyncDecision::Hold { until } = self.sync.decide(term.synchronized_output(), now) {
            return CaptureOutcome {
                changed: false,
                held_by_sync: true,
                wake_at: Some(until),
            };
        }
        self.stats.rows_captured = 0;
        let size = term.size();
        let colors = Colors::from_terminal(term);
        self.ambiguous_wide = term.config().ambiguous_wide;
        let grid = term.grid();
        let hist = grid.history_len();
        let sb = (view.scroll_back as usize).min(hist);
        let damage = term.damage();
        let any_damage = damage.is_full() || damage.rows().next().is_some();
        let nrows = usize::from(size.rows);
        let mut all = self.recapture_all
            || size != self.size
            || colors != self.colors
            || sb as u32 != self.view.scroll_back
            || damage.is_full()
            || (sb > 0 && any_damage);
        if self.rows.len() != nrows {
            self.rows.resize_with(nrows, VisRow::default);
            all = true;
        }
        self.row_cache.set_capacity(nrows);

        let tc = term.cursor();
        let vrow = usize::from(tc.row) + sb;
        let cursor = CursorSnap {
            vrow: (vrow < nrows).then_some(vrow as u16),
            col: tc.col,
            shape: if tc.shape_chosen {
                tc.shape
            } else {
                self.options.cursor_shape
            },
            visible: tc.visible,
        };

        self.need.clear();
        self.need.resize(nrows, all);
        if !all {
            for r in damage.rows() {
                if let Some(n) = self.need.get_mut(usize::from(r)) {
                    *n = true;
                }
            }
            // Rows whose selection changed.
            for s in self.view.selection.iter().chain(view.selection) {
                let r = usize::from(s.row);
                if r < nrows && !self.need[r] {
                    let old = self.view.selection.iter().filter(|x| x.row == s.row);
                    let new = view.selection.iter().filter(|x| x.row == s.row);
                    if !old.eq(new) {
                        self.need[r] = true;
                    }
                }
            }
            // The cursor column is part of the row key.
            let old = self.cursor.and_then(|c| c.vrow.map(|r| (r, c.col)));
            let new = cursor.vrow.map(|r| (r, cursor.col));
            if old != new {
                for (r, _) in [old, new].into_iter().flatten() {
                    if let Some(n) = self.need.get_mut(usize::from(r)) {
                        *n = true;
                    }
                }
            }
        }
        let mut sel: Vec<Span> = Vec::new();
        for (r, row) in self.rows.iter_mut().enumerate() {
            if !self.need[r] {
                continue;
            }
            let src = if r < sb {
                grid.history_row(hist - sb + r)
            } else {
                grid.active_row((r - sb) as u16)
            };
            sel.clear();
            sel.extend(view.selection.iter().filter(|s| usize::from(s.row) == r));
            let cursor_col = (cursor.vrow == Some(r as u16)).then_some(cursor.col);
            match src {
                Some(src) => row.content.capture(
                    src,
                    &colors,
                    &self.options,
                    &sel,
                    cursor_col,
                    self.ambiguous_wide,
                ),
                None => row.content = RowContent::default(),
            }
            row.dirty = true;
            self.stats.rows_captured += 1;
        }
        term.clear_damage();

        let new_view = ViewState {
            scroll_back: sb as u32,
            selection: Vec::new(),
            preedit: None,
            banner: None,
            focused: view.focused,
            blink_on: view.cursor_blink_on,
        };
        let view_changed = new_view.focused != self.view.focused
            || new_view.blink_on != self.view.blink_on
            || self.view.preedit.as_ref() != view.preedit
            || self.view.banner.as_deref() != view.banner;
        if self.view.preedit.as_ref() != view.preedit {
            self.view.preedit = view.preedit.cloned();
        }
        if self.view.banner.as_deref() != view.banner {
            self.view.banner = view.banner.map(str::to_owned);
        }
        self.view.selection.clear();
        self.view.selection.extend_from_slice(view.selection);
        self.view.scroll_back = new_view.scroll_back;
        self.view.focused = new_view.focused;
        self.view.blink_on = new_view.blink_on;

        let changed = self.stats.rows_captured > 0
            || view_changed
            || self.cursor != Some(cursor)
            || self.recapture_all;
        self.cursor = Some(cursor);
        self.colors = colors;
        self.size = size;
        self.recapture_all = false;
        CaptureOutcome {
            changed,
            held_by_sync: false,
            wake_at: None,
        }
    }

    /// Superseded by [`Renderer::prepare_frame`]: a [`Frame`] borrows its
    /// pass and upload tables, which the renderer cannot own and lend out in
    /// safe Rust, so this method returns only the frame header (size and
    /// clear colour, no atlas changes, no passes) and changes no state.
    /// Kept so existing callers compile until they switch.
    pub fn prepare(&mut self, caps: BackendCaps) -> Frame<'_> {
        let _ = caps;
        Frame {
            size: [self.geometry.surface.width, self.geometry.surface.height],
            clear: self.clear_color(),
            reset_atlas: false,
            new_pages: &[],
            uploads: &[],
            passes: &[],
        }
    }

    fn clear_color(&self) -> [u8; 4] {
        let a = (self.options.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        premul(self.colors.screen_bg(), a)
    }

    fn layout(&self) -> Layout {
        Layout {
            metrics: self.fonts.metrics(),
            origin_x: self.geometry.origin.0,
            cols: self.size.cols,
        }
    }

    /// Step 2, without the lock: shapes changed rows, rasterises missing
    /// glyphs and builds the instance arrays. The frame borrows the
    /// renderer's buffers until the backend has drawn it.
    pub fn prepare_frame(&mut self, caps: BackendCaps) -> PreparedFrame<'_> {
        self.stats.row_cache_hits = 0;
        self.stats.row_cache_misses = 0;
        self.stats.atlas_resets = 0;
        self.glyph_cache.rasterized = 0;
        self.atlas.begin_frame(caps.max_texture_size);
        let generation = self.fonts.generation();
        if generation != self.font_generation {
            self.font_generation = generation;
            self.row_cache.clear();
            for r in &mut self.rows {
                r.dirty = true;
                r.slot = None;
            }
            self.glyph_cache.clear();
            self.atlas.reset();
            self.stats.atlas_resets += 1;
        }
        if self.gpu_lost {
            self.gpu_lost = false;
            self.glyph_cache.clear();
            self.atlas.reset();
            self.stats.atlas_resets += 1;
        }
        self.lookup_rows();
        let layout = self.layout();
        for attempt in 0..2 {
            match self.build_rows(&layout, attempt == 1) {
                Ok(()) => break,
                Err(crate::build::AtlasFull) => {
                    self.glyph_cache.clear();
                    self.atlas.reset();
                    self.stats.atlas_resets += 1;
                }
            }
        }
        self.assemble();
        self.build_overlay(&layout);
        self.stats.glyphs_rasterized = self.glyph_cache.rasterized;

        let reset_atlas = std::mem::take(&mut self.atlas.reset_pending);
        let staging = &self.atlas.staging;
        let uploads = self
            .atlas
            .uploads
            .iter()
            .map(|u| AtlasUpload {
                page: u.page,
                rect: u.rect,
                data: &staging[u.data.clone()],
            })
            .collect();
        PreparedFrame {
            size: [self.geometry.surface.width, self.geometry.surface.height],
            clear: self.clear_color(),
            reset_atlas,
            new_pages: &self.atlas.new_pages,
            uploads,
            passes: [
                Pass {
                    below: &self.below,
                    glyphs: &self.glyphs,
                    above: &self.above,
                },
                Pass {
                    below: &self.o_below,
                    glyphs: &self.o_glyphs,
                    above: &self.o_above,
                },
            ],
        }
    }

    /// Finds every captured row in the row cache, shaping misses.
    fn lookup_rows(&mut self) {
        self.row_cache.tick();
        // Touch rows that keep their entry first, so evictions below never
        // take an entry still on screen.
        for r in &mut self.rows {
            if r.dirty {
                continue;
            }
            match r.slot {
                Some((i, id)) if self.row_cache.entries.get(i).is_some_and(|e| e.id == id) => {
                    self.row_cache.touch(i);
                }
                _ => r.dirty = true,
            }
        }
        for r in &mut self.rows {
            if !r.dirty {
                continue;
            }
            let hash = r.content.hash64();
            let i = match self.row_cache.find(hash, &r.content) {
                Some(i) => {
                    self.stats.row_cache_hits += 1;
                    self.row_cache.touch(i);
                    i
                }
                None => {
                    self.stats.row_cache_misses += 1;
                    let i = self.row_cache.insert(hash, &r.content);
                    let e = &mut self.row_cache.entries[i];
                    shape(&e.content, &mut self.fonts, &mut self.shaped);
                    std::mem::swap(&mut e.shaped, &mut self.shaped);
                    i
                }
            };
            r.slot = Some((i, self.row_cache.entries[i].id));
            r.dirty = false;
        }
    }

    /// Builds the instances of every visible row whose cached instances are
    /// stale (new row, atlas reset, layout change).
    fn build_rows(
        &mut self,
        layout: &Layout,
        allow_skip: bool,
    ) -> Result<(), crate::build::AtlasFull> {
        let epoch_layout = |e: u64| Some((e, *layout));
        for r in &self.rows {
            let Some((i, _)) = r.slot else { continue };
            let e = &mut self.row_cache.entries[i];
            if e.inst.valid_for == epoch_layout(self.atlas.epoch) {
                continue;
            }
            build_row(
                &e.content,
                &e.shaped,
                layout,
                &mut self.fonts,
                &mut self.glyph_cache,
                &mut self.atlas,
                allow_skip,
                &mut e.inst,
            )?;
            // A reset during this row invalidates rows built before it.
            if e.inst.valid_for != epoch_layout(self.atlas.epoch) {
                return Err(crate::build::AtlasFull);
            }
        }
        Ok(())
    }

    /// The cursor's cell span `(col, width)` and paint, if it is drawn.
    fn cursor_cell(&self) -> Option<(u16, u16, u16, Paint, LineAttr)> {
        let c = self.cursor?;
        let vrow = c.vrow?;
        if !c.visible || self.view.preedit.is_some() || !self.view.blink_on {
            return None;
        }
        let row = &self.rows.get(usize::from(vrow))?.content;
        let mut col = c.col.min(self.size.cols.saturating_sub(1));
        let mut width = 1;
        if let Some(cl) = row
            .clusters
            .iter()
            .find(|k| k.col <= col && col < k.col + u16::from(k.width))
        {
            col = cl.col;
            width = u16::from(cl.width);
        }
        let paint = row
            .paints
            .get(usize::from(col))
            .copied()
            .unwrap_or_default();
        Some((vrow, col, width, paint, row.line_attr))
    }

    /// Copies every row's cached instances into the grid pass, offset to
    /// its row, and adds the cursor.
    fn assemble(&mut self) {
        self.below.clear();
        self.glyphs.clear();
        self.above.clear();
        let m = self.fonts.metrics();
        let ch = f32::from(m.cell_height.max(1));
        let oy = self.geometry.origin.1 as f32;
        let cursor = self.cursor_cell();
        let block =
            cursor.is_some() && self.view.focused && self.cursor_shape() == CursorShape::Block;
        let text_color =
            cursor.map(|(_, _, _, p, _)| opaque(self.options.cursor_text.unwrap_or(p.bg)));
        for (r, row) in self.rows.iter().enumerate() {
            let Some((i, _)) = row.slot else { continue };
            let inst = &self.row_cache.entries[i].inst;
            let dy = oy + r as f32 * ch;
            let shift = |mut x: RectInstance| {
                x.rect[1] += dy;
                x
            };
            self.below.extend(inst.below.iter().copied().map(shift));
            let on_cursor = cursor.filter(|c| block && usize::from(c.0) == r);
            for (g, &(gc, cells)) in inst.glyphs.iter().zip(&inst.glyph_cols) {
                let mut g = *g;
                g.rect[1] += dy;
                if let (Some((_, cc, cw, _, _)), Some(tc)) = (on_cursor, text_color)
                    && g.format == 0
                    && gc < cc + cw
                    && cc < gc + cells
                {
                    g.color = tc;
                }
                self.glyphs.push(g);
            }
            self.above.extend(inst.above.iter().copied().map(shift));
        }
        if let Some((vrow, col, width, paint, attr)) = cursor {
            let sx: u32 = if attr == LineAttr::Single { 1 } else { 2 };
            let cw = u32::from(m.cell_width.max(1)) * sx;
            let x = (self.geometry.origin.0 + u32::from(col) * cw) as f32;
            let y = oy + f32::from(vrow) * ch;
            let w = (u32::from(width) * cw) as f32;
            let t = f32::from(m.underline_thickness.max(1));
            let color = opaque(self.colors.cursor.unwrap_or(paint.fg));
            let solid = |rect: [f32; 4]| RectInstance {
                rect,
                color,
                kind: RectKind::Solid as u32,
                param: [0.0; 2],
            };
            if !self.view.focused {
                self.above.push(RectInstance {
                    rect: [x, y, w, ch],
                    color,
                    kind: RectKind::Hollow as u32,
                    param: [t, 0.0],
                });
            } else {
                match self.cursor_shape() {
                    CursorShape::Block => self.below.push(solid([x, y, w, ch])),
                    CursorShape::Bar => self.above.push(solid([x, y, t, ch])),
                    CursorShape::Underline => self.above.push(solid([x, y + ch - t, w, t])),
                }
            }
        }
    }

    fn cursor_shape(&self) -> CursorShape {
        self.cursor.map_or(CursorShape::Block, |c| c.shape)
    }

    /// Lays `text` out as one overlay row starting at `start`, at most
    /// `cols` columns, every cell painted with `paint`.
    fn overlay_content(
        &self,
        text: &str,
        start: u16,
        paint: Paint,
    ) -> (RowContent, Vec<(usize, u16)>) {
        let cols = self.size.cols;
        let mut content = RowContent {
            paints: vec![
                Paint {
                    bits: BG_DEFAULT,
                    ..paint
                };
                usize::from(cols)
            ],
            ..RowContent::default()
        };
        // Byte offset → column, for caret and highlight placement.
        let mut cols_at = Vec::new();
        let mut col = start;
        let mut byte = 0;
        for g in unicode::graphemes(text) {
            let w = u16::from(unicode::cluster_width(g, self.ambiguous_wide).max(1));
            if g.chars().any(char::is_control) || col + w > cols {
                if col + w > cols {
                    break;
                }
                byte += g.len();
                continue;
            }
            cols_at.push((byte, col));
            let s = content.text.len() as u32;
            content.text.push_str(g);
            content.clusters.push(Cluster {
                col,
                width: w as u8,
                start: s,
                len: g.len() as u32,
                style: hermitty_text::FaceStyle::Regular,
                squeezed: false,
            });
            for c in col..col + w {
                content.paints[usize::from(c)] = paint;
            }
            col += w;
            byte += g.len();
        }
        cols_at.push((byte, col));
        (content, cols_at)
    }

    /// The overlay pass: config banner over the top row, IME pre-edit at
    /// the cursor.
    fn build_overlay(&mut self, layout: &Layout) {
        self.o_below.clear();
        self.o_glyphs.clear();
        self.o_above.clear();
        let m = layout.metrics;
        let ch = f32::from(m.cell_height.max(1));
        let oy = self.geometry.origin.1 as f32;
        let cols = self.size.cols;
        if cols == 0 {
            return;
        }
        let fg = self.colors.screen_fg();
        let bg = self.colors.screen_bg();
        if let Some(banner) = self.view.banner.clone() {
            // Our choice: palette 1 (red) background, palette 15 text.
            let paint = Paint {
                fg: self.colors.palette[15],
                bg: self.colors.palette[1],
                deco: self.colors.palette[15],
                underline: Underline::None,
                bits: 0,
            };
            let (mut content, _) = self.overlay_content(&banner, 0, paint);
            content.paints.fill(paint);
            self.overlay_row(&content, layout, oy);
        }
        if let (Some(pre), Some(c)) = (self.view.preedit.clone(), self.cursor)
            && let Some(vrow) = c.vrow
        {
            let total: u16 = unicode::graphemes(&pre.text)
                .map(|g| u16::from(unicode::cluster_width(g, self.ambiguous_wide).max(1)))
                .sum();
            let start = c.col.min(cols.saturating_sub(total));
            let paint = Paint {
                fg,
                bg,
                deco: fg,
                underline: Underline::Single,
                bits: 0,
            };
            let (content, cols_at) = self.overlay_content(&pre.text, start, paint);
            let y = oy + f32::from(vrow) * ch;
            self.overlay_row(&content, layout, y);
            let col_of = |b: usize| {
                cols_at
                    .iter()
                    .rev()
                    .find(|(o, _)| *o <= b)
                    .map_or(start, |(_, c)| *c)
            };
            let cw = f32::from(m.cell_width.max(1));
            let x_of = |c: u16| layout.origin_x as f32 + f32::from(c) * cw;
            let t = f32::from(m.underline_thickness.max(1));
            let ut = f32::from(m.underline_top).min(ch - t);
            let color = opaque(fg);
            if let Some((a, b)) = pre.highlight {
                let (ca, cb) = (col_of(a), col_of(b));
                if cb > ca {
                    // A second stroke above the underline: twice as thick.
                    self.o_above.push(RectInstance {
                        rect: [x_of(ca), y + (ut - t).max(0.0), x_of(cb) - x_of(ca), t],
                        color,
                        kind: RectKind::Solid as u32,
                        param: [0.0; 2],
                    });
                }
            }
            if let Some(caret) = pre.caret {
                self.o_above.push(RectInstance {
                    rect: [x_of(col_of(caret)), y, t, ch],
                    color,
                    kind: RectKind::Solid as u32,
                    param: [0.0; 2],
                });
            }
        }
    }

    fn overlay_row(&mut self, content: &RowContent, layout: &Layout, y: f32) {
        shape(content, &mut self.fonts, &mut self.shaped);
        let mut inst = std::mem::take(&mut self.overlay_inst);
        // Overlay glyphs never force an atlas reset: rows already built
        // this frame reference the current atlas.
        let _ = build_row(
            content,
            &self.shaped,
            layout,
            &mut self.fonts,
            &mut self.glyph_cache,
            &mut self.atlas,
            true,
            &mut inst,
        );
        let shift = |mut x: RectInstance| {
            x.rect[1] += y;
            x
        };
        self.o_below.extend(inst.below.iter().copied().map(shift));
        self.o_glyphs.extend(inst.glyphs.iter().map(|g| {
            let mut g = *g;
            g.rect[1] += y;
            g
        }));
        self.o_above.extend(inst.above.iter().copied().map(shift));
        self.overlay_inst = inst;
    }

    /// The GPU lost its resources: the next frame resets the atlas and
    /// re-uploads every glyph it uses.
    pub fn invalidate_gpu(&mut self) {
        self.gpu_lost = true;
    }

    /// Re-shape every visible row on the next frame (fallback faces were
    /// installed, or bold/italic faces changed).
    pub fn invalidate_rows(&mut self) {
        self.row_cache.clear();
        for r in &mut self.rows {
            r.dirty = true;
            r.slot = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn row_cache_len(&self) -> usize {
        self.row_cache.entries.len()
    }

    /// Cell metrics in use.
    pub fn metrics(&self) -> CellMetrics {
        self.fonts.metrics()
    }
}
