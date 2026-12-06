//! The renderer core.

use std::ops::Range;
use std::time::Instant;

use crabitty_text::{CellMetrics, FontSystem, ShapedGlyph};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::{LineAttr, Rgb, Underline};
use crabitty_vt_core::term::CursorShape;
use crabitty_vt_core::{Size, unicode};

use crate::atlas::Atlas;
use crate::build::{GlyphCache, Layout, RowCache, RowInstances, build_row, clip, shape};
use crate::capture::{Cluster, RowContent};
use crate::color::{BG_DEFAULT, Colors, Paint, opaque, premul};
use crate::view::HighlightColors;
use crate::{
    AtlasPageDesc, AtlasUpload, BackendCaps, ChromeItem, Frame, GlyphInstance, GlyphSource,
    GridGeometry, Highlight, Pass, Preedit, RectInstance, RectKind, RenderOptions, SceneView, Span,
    SurfaceSize, SyncDecision, SyncGate, ViewInput, ViewKey, Viewport,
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
    /// Image textures the last prepare could not upload within the
    /// per-frame budget (inline-images spec 8.4): the caller should draw
    /// another frame soon, which uploads them.
    pub image_uploads_deferred: u32,
    /// Image texture bytes held on the GPU after the last prepare.
    pub image_texture_bytes: u64,
    /// Image quads in the last prepared frame.
    pub image_quads: u32,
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
    highlights: Vec<Highlight>,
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

/// Everything the renderer keeps per terminal view (one pane): the captured
/// rows, cursor, colours and view inputs, and the pane's sync gate. The
/// caches behind the rows are shared by all views of a renderer.
#[derive(Debug)]
struct ViewSlot {
    sync: SyncGate,
    rows: Vec<VisRow>,
    size: Size,
    colors: Colors,
    cursor: Option<CursorSnap>,
    view: ViewState,
    ambiguous_wide: bool,
    recapture_all: bool,
    /// Inline-image placements of the view (`crate::images`).
    images: crate::images::ViewImages,
}

impl ViewSlot {
    fn new() -> Self {
        Self {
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
            images: crate::images::ViewImages::default(),
        }
    }
}

/// Index ranges of one overlay pass in the renderer's overlay buffers.
type PassRanges = [Range<usize>; 3];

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
    passes: Vec<Pass<'a>>,
    image_frees: &'a [u32],
    image_textures: &'a [crate::ImageTextureDesc],
    image_uploads: Vec<crate::ImageUpload<'a>>,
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
            image_frees: self.image_frees,
            image_textures: self.image_textures,
            image_uploads: &self.image_uploads,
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
/// Several panes of one window share one renderer (daily-driver spec 3.4):
/// [`Renderer::capture_view`] and [`Renderer::prepare_scene`] keep one view
/// state per [`ViewKey`] and one font system, glyph cache, row cache and
/// atlas for all of them. The Phase 2 calls are the [`ViewKey::PRIMARY`]
/// view filling the surface.
///
/// The type parameter is the font source; the product uses
/// [`FontSystem`], tests use a fake ([`GlyphSource`]).
#[derive(Debug)]
pub struct Renderer<F: GlyphSource = FontSystem> {
    fonts: F,
    options: RenderOptions,
    highlight_colors: HighlightColors,
    geometry: GridGeometry,
    // Captured state, per view, in first-capture order.
    views: Vec<(ViewKey, ViewSlot)>,
    /// Views that draw another shape than `options.cursor_shape` while
    /// their program has not chosen one (a pane's profile).
    view_cursor: Vec<(ViewKey, CursorShape)>,
    need: Vec<bool>,
    // Prepare state.
    row_cache: RowCache,
    glyph_cache: GlyphCache,
    atlas: Atlas,
    font_generation: u64,
    gpu_lost: bool,
    shaped: Vec<ShapedGlyph>,
    overlay_inst: RowInstances,
    // Frame buffers: the grid pass, then every overlay pass.
    below: Vec<RectInstance>,
    glyphs: Vec<GlyphInstance>,
    above: Vec<RectInstance>,
    o_below: Vec<RectInstance>,
    o_glyphs: Vec<GlyphInstance>,
    o_above: Vec<RectInstance>,
    o_passes: Vec<PassRanges>,
    // Inline images: the texture cache, this frame's quads, and the view
    // background rectangles that go to a pass of their own when images are
    // drawn under the backgrounds.
    image_cache: crate::images::ImageCache,
    image_layers: crate::images::Layers,
    view_bgs: Vec<usize>,
    pre_below: Vec<RectInstance>,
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
            highlight_colors: HighlightColors::default(),
            geometry,
            views: Vec::new(),
            view_cursor: Vec::new(),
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
            o_passes: Vec::new(),
            image_cache: crate::images::ImageCache::default(),
            image_layers: crate::images::Layers::default(),
            view_bgs: Vec::new(),
            pre_below: Vec::new(),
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
        self.recapture_all();
        self.relayout(self.geometry.surface)
    }

    /// The options in force (the last [`set_options`](Self::set_options),
    /// else those of [`new`](Self::new)). A caller compares them with the
    /// options a new configuration gives to know whether to set them.
    pub fn options(&self) -> &RenderOptions {
        &self.options
    }

    /// Applies the search highlight colours (live apply scope). Every view
    /// is captured again on its next capture.
    pub fn set_highlight_colors(&mut self, colors: HighlightColors) {
        if colors != self.highlight_colors {
            self.highlight_colors = colors;
            self.recapture_all();
        }
    }

    /// The search highlight colours in force.
    pub fn highlight_colors(&self) -> HighlightColors {
        self.highlight_colors
    }

    /// The cursor shape view `key` draws while its program has not chosen
    /// one: `shape`, or with `None` the options' `cursor_shape` (a pane
    /// whose profile names no shape). Takes effect at the view's next
    /// capture. A view dropped by [`retain_views`](Self::retain_views)
    /// forgets its shape, so the caller sets it before each capture.
    pub fn set_view_cursor_shape(&mut self, key: ViewKey, shape: Option<CursorShape>) {
        let at = self.view_cursor.iter().position(|(k, _)| *k == key);
        match (at, shape) {
            (Some(i), Some(s)) => self.view_cursor[i].1 = s,
            (Some(i), None) => {
                self.view_cursor.swap_remove(i);
            }
            (None, Some(s)) => self.view_cursor.push((key, s)),
            (None, None) => {}
        }
    }

    /// The cursor shape view `key` draws while its program has not chosen
    /// one ([`set_view_cursor_shape`](Self::set_view_cursor_shape), else
    /// the options' `cursor_shape`).
    pub fn view_cursor_shape(&self, key: ViewKey) -> CursorShape {
        self.view_cursor
            .iter()
            .find(|(k, _)| *k == key)
            .map_or(self.options.cursor_shape, |(_, s)| *s)
    }

    fn recapture_all(&mut self) {
        for (_, v) in &mut self.views {
            v.recapture_all = true;
        }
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
        self.capture_key(ViewKey::PRIMARY, term, view, now)
    }

    fn slot_index(&self, key: ViewKey) -> Option<usize> {
        self.views.iter().position(|(k, _)| *k == key)
    }

    /// Captures the view `key`, creating its state on first use.
    pub(crate) fn capture_key(
        &mut self,
        key: ViewKey,
        term: &mut Terminal,
        view: &ViewInput<'_>,
        now: Instant,
    ) -> CaptureOutcome {
        let i = match self.slot_index(key) {
            Some(i) => i,
            None => {
                self.views.push((key, ViewSlot::new()));
                self.views.len() - 1
            }
        };
        let default_shape = self.view_cursor_shape(key);
        let slot = &mut self.views[i].1;
        if let SyncDecision::Hold { until } = slot.sync.decide(term.synchronized_output(), now) {
            return CaptureOutcome {
                changed: false,
                held_by_sync: true,
                wake_at: Some(until),
            };
        }
        let options = &self.options;
        let need = &mut self.need;
        let stats = &mut self.stats;
        stats.rows_captured = 0;
        let size = term.size();
        let colors = Colors::from_terminal(term);
        slot.ambiguous_wide = term.config().ambiguous_wide;
        let grid = term.grid();
        let hist = grid.history_len();
        let sb = (view.scroll_back as usize).min(hist);
        let damage = term.damage();
        let any_damage = damage.is_full() || damage.rows().next().is_some();
        let nrows = usize::from(size.rows);
        let mut all = slot.recapture_all
            || size != slot.size
            || colors != slot.colors
            || sb as u32 != slot.view.scroll_back
            || damage.is_full()
            || (sb > 0 && any_damage);
        if slot.rows.len() != nrows {
            slot.rows.resize_with(nrows, VisRow::default);
            all = true;
        }

        let tc = term.cursor();
        let vrow = usize::from(tc.row) + sb;
        let cursor = CursorSnap {
            vrow: (vrow < nrows).then_some(vrow as u16),
            col: tc.col,
            shape: if tc.shape_chosen {
                tc.shape
            } else {
                default_shape
            },
            visible: tc.visible,
        };

        need.clear();
        need.resize(nrows, all);
        if !all {
            for r in damage.rows() {
                if let Some(n) = need.get_mut(usize::from(r)) {
                    *n = true;
                }
            }
            // Rows whose selection or highlights changed.
            let rows = slot
                .view
                .selection
                .iter()
                .chain(view.selection)
                .map(|s| s.row)
                .chain(
                    slot.view
                        .highlights
                        .iter()
                        .chain(view.highlights)
                        .map(|h| h.span.row),
                );
            for row in rows {
                let r = usize::from(row);
                if r < nrows && !need[r] {
                    let old = slot.view.selection.iter().filter(|x| x.row == row);
                    let new = view.selection.iter().filter(|x| x.row == row);
                    let old_h = slot.view.highlights.iter().filter(|x| x.span.row == row);
                    let new_h = view.highlights.iter().filter(|x| x.span.row == row);
                    if !old.eq(new) || !old_h.eq(new_h) {
                        need[r] = true;
                    }
                }
            }
            // The cursor column is part of the row key.
            let old = slot.cursor.and_then(|c| c.vrow.map(|r| (r, c.col)));
            let new = cursor.vrow.map(|r| (r, cursor.col));
            if old != new {
                for (r, _) in [old, new].into_iter().flatten() {
                    if let Some(n) = need.get_mut(usize::from(r)) {
                        *n = true;
                    }
                }
            }
        }
        let mut sel: Vec<Span> = Vec::new();
        let mut marks: Vec<Highlight> = Vec::new();
        let mut memo = crate::contrast::ContrastMemo::default();
        for (r, row) in slot.rows.iter_mut().enumerate() {
            if !need[r] {
                continue;
            }
            let src = if r < sb {
                grid.history_row(hist - sb + r)
            } else {
                grid.active_row((r - sb) as u16)
            };
            sel.clear();
            sel.extend(view.selection.iter().filter(|s| usize::from(s.row) == r));
            marks.clear();
            marks.extend(
                view.highlights
                    .iter()
                    .filter(|h| usize::from(h.span.row) == r),
            );
            let cursor_col = (cursor.vrow == Some(r as u16)).then_some(cursor.col);
            match src {
                Some(src) => row.content.capture(
                    src,
                    &colors,
                    options,
                    &sel,
                    &marks,
                    &self.highlight_colors,
                    cursor_col,
                    slot.ambiguous_wide,
                    &mut memo,
                ),
                None => row.content = RowContent::default(),
            }
            row.dirty = true;
            stats.rows_captured += 1;
        }
        let images_changed = slot
            .images
            .capture(term, sb, all || stats.rows_captured > 0);
        term.clear_damage();

        let v = &mut slot.view;
        let view_changed = view.focused != v.focused
            || view.cursor_blink_on != v.blink_on
            || v.preedit.as_ref() != view.preedit
            || v.banner.as_deref() != view.banner;
        if v.preedit.as_ref() != view.preedit {
            v.preedit = view.preedit.cloned();
        }
        if v.banner.as_deref() != view.banner {
            v.banner = view.banner.map(str::to_owned);
        }
        v.selection.clear();
        v.selection.extend_from_slice(view.selection);
        v.highlights.clear();
        v.highlights.extend_from_slice(view.highlights);
        v.scroll_back = sb as u32;
        v.focused = view.focused;
        v.blink_on = view.cursor_blink_on;

        let changed = stats.rows_captured > 0
            || images_changed
            || view_changed
            || slot.cursor != Some(cursor)
            || slot.recapture_all;
        slot.cursor = Some(cursor);
        slot.colors = colors;
        slot.size = size;
        slot.recapture_all = false;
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
        let bg = self.slot_index(ViewKey::PRIMARY).map_or_else(
            || Colors::default().screen_bg(),
            |i| self.views[i].1.colors.screen_bg(),
        );
        Frame {
            size: [self.geometry.surface.width, self.geometry.surface.height],
            clear: premul(bg, self.opacity_alpha()),
            reset_atlas: false,
            new_pages: &[],
            uploads: &[],
            passes: &[],
            ..Frame::default()
        }
    }

    fn opacity_alpha(&self) -> u8 {
        (self.options.opacity.clamp(0.0, 1.0) * 255.0).round() as u8
    }

    fn layout(&self, cols: u16) -> Layout {
        Layout {
            metrics: self.fonts.metrics(),
            cols,
        }
    }

    /// Step 2, without the lock: shapes changed rows, rasterises missing
    /// glyphs and builds the instance arrays. The frame borrows the
    /// renderer's buffers until the backend has drawn it.
    pub fn prepare_frame(&mut self, caps: BackendCaps) -> PreparedFrame<'_> {
        let s = self.geometry.surface;
        let view = SceneView {
            key: ViewKey::PRIMARY,
            viewport: Viewport {
                rect: [0, 0, s.width, s.height],
                padding: self.options.padding,
            },
            dim: 0.0,
            window: None,
        };
        self.prepare_views(caps, &[view], &[], &[], false)
    }

    /// Builds one frame from `views` (scene order), the chrome items and
    /// the overlay items (daily-driver spec 3.4).
    ///
    /// Passes: the grid pass (every view's rows and cursor, offset to its
    /// viewport); then, when there is chrome or a dimmed view, the chrome
    /// passes (dims, then the items in order); then one pass with every
    /// view's banner and IME pre-edit; then the overlay passes. Items are
    /// drawn in list order: a rectangle that follows text or an icon starts
    /// a new pass, so it covers them. With one view, no chrome and no
    /// overlay this is exactly the Phase 2 frame. `clear_outside_views`:
    /// see [`Scene::clear_outside_views`](crate::Scene).
    pub(crate) fn prepare_views(
        &mut self,
        caps: BackendCaps,
        views: &[SceneView],
        chrome: &[ChromeItem],
        overlay: &[ChromeItem],
        clear_outside_views: bool,
    ) -> PreparedFrame<'_> {
        self.stats.row_cache_hits = 0;
        self.stats.row_cache_misses = 0;
        self.stats.atlas_resets = 0;
        self.glyph_cache.rasterized = 0;
        self.atlas.begin_frame(caps.max_texture_size);
        let generation = self.fonts.generation();
        if generation != self.font_generation {
            self.font_generation = generation;
            self.invalidate_rows();
            self.glyph_cache.clear();
            self.atlas.reset();
            self.stats.atlas_resets += 1;
        }
        if self.gpu_lost {
            self.gpu_lost = false;
            self.glyph_cache.clear();
            self.atlas.reset();
            self.stats.atlas_resets += 1;
            self.image_cache.invalidate();
        }
        self.image_cache.begin_frame();
        // The views to draw: (slot index, scene view).
        let order: Vec<(usize, SceneView)> = views
            .iter()
            .filter_map(|v| self.slot_index(v.key).map(|i| (i, *v)))
            .collect();
        let visible_rows = order.iter().map(|(i, _)| self.views[*i].1.rows.len()).sum();
        self.row_cache.set_capacity(visible_rows);
        self.lookup_rows(&order);
        for attempt in 0..2 {
            match self.build_rows(&order, attempt == 1) {
                Ok(()) => break,
                Err(crate::build::AtlasFull) => {
                    self.glyph_cache.clear();
                    self.atlas.reset();
                    self.stats.atlas_resets += 1;
                }
            }
        }
        let clear = self.assemble(&order, clear_outside_views);
        self.layout_images(&order, caps);
        self.o_below.clear();
        self.o_glyphs.clear();
        self.o_above.clear();
        self.o_passes.clear();
        if !chrome.is_empty() || order.iter().any(|(_, v)| v.dim > 0.0) {
            let mut start = self.pass_start();
            for (i, v) in &order {
                if v.dim > 0.0 {
                    let a = (v.dim.clamp(0.0, 1.0) * 255.0).round() as u8;
                    let [x, y, w, h] = v.viewport.rect.map(|c| c as f32);
                    self.o_below.push(solid(
                        [x, y, w, h],
                        premul(self.views[*i].1.colors.screen_bg(), a),
                    ));
                }
            }
            self.draw_items(chrome, &mut start);
            self.close_pass(&mut start);
        }
        let mut start = self.pass_start();
        for (i, v) in &order {
            self.build_view_overlay(*i, self.origin_of(v.viewport), v.window);
        }
        self.close_pass(&mut start);
        if !overlay.is_empty() {
            let mut start = self.pass_start();
            self.draw_items(overlay, &mut start);
            self.close_pass(&mut start);
        }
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
        let mut passes = Vec::with_capacity(2 + self.o_passes.len());
        if !self.pre_below.is_empty() {
            passes.push(Pass {
                below: &self.pre_below,
                ..Pass::default()
            });
        }
        passes.push(Pass {
            images_under: &self.image_layers.under,
            below: &self.below,
            images_mid: &self.image_layers.mid,
            glyphs: &self.glyphs,
            above: &self.above,
            images_over: &self.image_layers.over,
        });
        for [b, g, a] in &self.o_passes {
            passes.push(Pass {
                below: &self.o_below[b.clone()],
                glyphs: &self.o_glyphs[g.clone()],
                above: &self.o_above[a.clone()],
                ..Default::default()
            });
        }
        let image_staging = &self.image_cache.staging;
        let image_uploads = self
            .image_cache
            .uploads
            .iter()
            .map(|(id, r)| crate::ImageUpload {
                id: *id,
                data: &image_staging[r.clone()],
            })
            .collect();
        PreparedFrame {
            size: [self.geometry.surface.width, self.geometry.surface.height],
            clear,
            reset_atlas,
            new_pages: &self.atlas.new_pages,
            uploads,
            passes,
            image_frees: &self.image_cache.frees,
            image_textures: &self.image_cache.creates,
            image_uploads,
        }
    }

    /// Lays out every drawn view's image placements (inline-images spec
    /// 8.2), runs the texture cache's eviction, and moves the views' own
    /// background rectangles to a pass before the grid when images are
    /// drawn under the backgrounds (they would cover them otherwise).
    fn layout_images(&mut self, order: &[(usize, SceneView)], caps: BackendCaps) {
        self.image_layers.clear();
        self.pre_below.clear();
        let m = self.fonts.metrics();
        let cell = (
            f32::from(m.cell_width.max(1)),
            f32::from(m.cell_height.max(1)),
        );
        for (vi, sv) in order {
            let (key, slot) = &self.views[*vi];
            if slot.images.list.is_empty() {
                continue;
            }
            let (ox, oy) = self.origin_of(sv.viewport);
            let (first, cols, rows) = match sv.window {
                None => ((0, 0), slot.size.cols, slot.size.rows),
                Some(w) => {
                    let (col, row) = (w.col.min(slot.size.cols), w.row.min(slot.size.rows));
                    (
                        (col, row),
                        w.cols.min(slot.size.cols - col),
                        w.rows.min(slot.size.rows - row),
                    )
                }
            };
            let grid = crate::images::GridBox {
                origin: (ox as f32, oy as f32),
                cell,
                cols,
                rows,
                first,
            };
            crate::images::layout_view(
                *key,
                &slot.images,
                grid,
                &mut self.image_cache,
                caps.max_texture_size,
                &mut self.image_layers,
            );
        }
        self.image_cache.end_frame();
        if !self.image_layers.under.is_empty() && !self.view_bgs.is_empty() {
            for &i in &self.view_bgs {
                self.pre_below.push(self.below[i]);
            }
            for &i in self.view_bgs.iter().rev() {
                self.below.remove(i);
            }
        }
        self.stats.image_uploads_deferred = self.image_cache.deferred;
        self.stats.image_texture_bytes = self.image_cache.bytes();
        self.stats.image_quads = (self.image_layers.under.len()
            + self.image_layers.mid.len()
            + self.image_layers.over.len()) as u32;
    }

    /// Where `viewport`'s grid starts on the surface.
    fn origin_of(&self, viewport: Viewport) -> (u32, u32) {
        GridGeometry::compute_in(self.geometry.surface, viewport, &self.fonts.metrics()).origin
    }

    /// Finds every captured row of the drawn views in the row cache,
    /// shaping misses.
    fn lookup_rows(&mut self, order: &[(usize, SceneView)]) {
        self.row_cache.tick();
        // Touch rows that keep their entry first, so evictions below never
        // take an entry still on screen.
        for (i, _) in order {
            for r in &mut self.views[*i].1.rows {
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
        }
        for (i, _) in order {
            for r in &mut self.views[*i].1.rows {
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
    }

    /// Builds the instances of every visible row whose cached instances are
    /// stale (new row, atlas reset, layout change).
    fn build_rows(
        &mut self,
        order: &[(usize, SceneView)],
        allow_skip: bool,
    ) -> Result<(), crate::build::AtlasFull> {
        for (vi, _) in order {
            let slot = &self.views[*vi].1;
            let layout = Layout {
                metrics: self.fonts.metrics(),
                cols: slot.size.cols,
            };
            let valid = Some((self.atlas.epoch, layout));
            for r in &slot.rows {
                let Some((i, _)) = r.slot else { continue };
                let e = &mut self.row_cache.entries[i];
                if e.inst.valid_for == valid {
                    continue;
                }
                build_row(
                    &e.content,
                    &e.shaped,
                    &layout,
                    &mut self.fonts,
                    &mut self.glyph_cache,
                    &mut self.atlas,
                    allow_skip,
                    &mut e.inst,
                )?;
                // A reset during this row invalidates rows built before it.
                if e.inst.valid_for != Some((self.atlas.epoch, layout)) {
                    return Err(crate::build::AtlasFull);
                }
            }
        }
        Ok(())
    }

    /// The cursor's cell span `(col, width)` and paint, if it is drawn.
    fn cursor_cell(slot: &ViewSlot) -> Option<(u16, u16, u16, Paint, LineAttr)> {
        let c = slot.cursor?;
        let vrow = c.vrow?;
        if !c.visible || slot.view.preedit.is_some() || !slot.view.blink_on {
            return None;
        }
        let row = &slot.rows.get(usize::from(vrow))?.content;
        let mut col = c.col.min(slot.size.cols.saturating_sub(1));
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

    /// Copies every drawn view's cached rows into the grid pass, offset to
    /// its viewport, and adds its cursor. Returns the clear colour.
    ///
    /// Window opacity (spec 16) applies to the default background only.
    /// When every view has the same default background it is the clear
    /// colour (the Phase 2 frame). Otherwise views whose background differs
    /// from the first view's get an opaque rectangle; with opacity below 1
    /// the clear is transparent and every view draws its own translucent
    /// background, so nothing is blended twice. `clear_outside` clears
    /// transparent and gives every view its own background, so the area
    /// no view covers (a transparent strip) stays transparent.
    fn assemble(&mut self, order: &[(usize, SceneView)], clear_outside: bool) -> [u8; 4] {
        self.below.clear();
        self.glyphs.clear();
        self.above.clear();
        self.view_bgs.clear();
        let alpha = self.opacity_alpha();
        let bg0 = order.first().map_or_else(
            || self.primary_bg(),
            |(i, _)| self.views[*i].1.colors.screen_bg(),
        );
        let uniform = order
            .iter()
            .all(|(i, _)| self.views[*i].1.colors.screen_bg() == bg0);
        let clear = if clear_outside {
            [0; 4]
        } else if uniform || alpha == 255 {
            premul(bg0, alpha)
        } else {
            [0; 4]
        };
        let m = self.fonts.metrics();
        let ch = f32::from(m.cell_height.max(1));
        for (vi, sv) in order {
            let (ox, oy) = self.origin_of(sv.viewport);
            let slot = &self.views[*vi].1;
            let bg = slot.colors.screen_bg();
            if clear_outside || (!uniform && (alpha < 255 || bg != bg0)) {
                let [x, y, w, h] = sv.viewport.rect.map(|c| c as f32);
                self.view_bgs.push(self.below.len());
                self.below.push(solid([x, y, w, h], premul(bg, alpha)));
            }
            let (ox, oy) = (ox as f32, oy as f32);
            if let Some(w) = sv.window {
                self.assemble_part(*vi, w, (ox, oy));
                continue;
            }
            let cursor = Self::cursor_cell(slot);
            let shape = slot.cursor.map_or(CursorShape::Block, |c| c.shape);
            let focused = slot.view.focused;
            let block = cursor.is_some() && focused && shape == CursorShape::Block;
            let text_color =
                cursor.map(|(_, _, _, p, _)| opaque(self.options.cursor_text.unwrap_or(p.bg)));
            for (r, row) in slot.rows.iter().enumerate() {
                let Some((i, _)) = row.slot else { continue };
                let inst = &self.row_cache.entries[i].inst;
                let dy = oy + r as f32 * ch;
                let shift = |mut x: RectInstance| {
                    x.rect[0] += ox;
                    x.rect[1] += dy;
                    x
                };
                self.below.extend(inst.below.iter().copied().map(shift));
                let on_cursor = cursor.filter(|c| block && usize::from(c.0) == r);
                for (g, &(gc, cells)) in inst.glyphs.iter().zip(&inst.glyph_cols) {
                    let mut g = *g;
                    g.rect[0] += ox;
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
                let x = ox + (u32::from(col) * cw) as f32;
                let y = oy + f32::from(vrow) * ch;
                let w = (u32::from(width) * cw) as f32;
                let t = f32::from(m.underline_thickness.max(1));
                let color = opaque(slot.colors.cursor.unwrap_or(paint.fg));
                if !focused {
                    self.above.push(RectInstance {
                        rect: [x, y, w, ch],
                        color,
                        kind: RectKind::Hollow as u32,
                        param: [t, 0.0],
                    });
                } else {
                    match shape {
                        CursorShape::Block => self.below.push(solid([x, y, w, ch], color)),
                        CursorShape::Bar => self.above.push(solid([x, y, t, ch], color)),
                        CursorShape::Underline => {
                            self.above.push(solid([x, y + ch - t, w, t], color));
                        }
                    }
                }
            }
        }
        clear
    }

    /// One view's rows and cursor for a view that draws only the part
    /// `part` of its grid (a window smaller than the session it shows):
    /// the cell at (`part.col`, `part.row`) goes to `origin`, rows outside
    /// the part are skipped and every instance is cut to the part's columns
    /// here, because the back ends have no clip per view. Rows are whole,
    /// so nothing is cut vertically.
    fn assemble_part(&mut self, vi: usize, part: crate::GridWindow, origin: (f32, f32)) {
        let m = self.fonts.metrics();
        let cw = i64::from(m.cell_width.max(1));
        let ch = f32::from(m.cell_height.max(1));
        let slot = &self.views[vi].1;
        // The part, inside the captured grid.
        let col0 = part.col.min(slot.size.cols);
        let cols = part.cols.min(slot.size.cols - col0);
        let row0 = usize::from(part.row).min(slot.rows.len());
        let row1 = (row0 + usize::from(part.rows)).min(slot.rows.len());
        if cols == 0 || row0 == row1 {
            return;
        }
        // The part's columns in grid pixels, and grid pixels → surface.
        let lo = i64::from(col0) * cw;
        let hi = lo + i64::from(cols) * cw;
        let (ox, oy) = (origin.0 - lo as f32, origin.1);
        let (lo_f, hi_f) = (lo as f32, hi as f32);
        let cursor = Self::cursor_cell(slot);
        let shape = slot.cursor.map_or(CursorShape::Block, |c| c.shape);
        let focused = slot.view.focused;
        let block = cursor.is_some() && focused && shape == CursorShape::Block;
        let text_color =
            cursor.map(|(_, _, _, p, _)| opaque(self.options.cursor_text.unwrap_or(p.bg)));
        for (r, row) in slot.rows.iter().enumerate().take(row1).skip(row0) {
            let Some((i, _)) = row.slot else { continue };
            let inst = &self.row_cache.entries[i].inst;
            let dy = oy + (r - row0) as f32 * ch;
            let place = |x: &RectInstance| {
                cut_rect(*x, lo_f, hi_f).map(|mut x| {
                    x.rect[0] += ox;
                    x.rect[1] += dy;
                    x
                })
            };
            self.below.extend(inst.below.iter().filter_map(place));
            let on_cursor = cursor.filter(|c| block && usize::from(c.0) == r);
            for (g, &(gc, cells)) in inst.glyphs.iter().zip(&inst.glyph_cols) {
                let Some(mut g) = cut_glyph(*g, lo, hi) else {
                    continue;
                };
                g.rect[0] += ox;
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
            self.above.extend(inst.above.iter().filter_map(place));
        }
        if let Some((vrow, col, width, paint, attr)) = cursor
            && (row0..row1).contains(&usize::from(vrow))
        {
            let sx: i64 = if attr == LineAttr::Single { 1 } else { 2 };
            let x = (i64::from(col) * cw * sx) as f32;
            let y = oy + (usize::from(vrow) - row0) as f32 * ch;
            let w = (i64::from(width) * cw * sx) as f32;
            let t = f32::from(m.underline_thickness.max(1));
            let color = opaque(slot.colors.cursor.unwrap_or(paint.fg));
            let (rect, kind, above) = if !focused {
                ([x, y, w, ch], RectKind::Hollow, true)
            } else {
                match shape {
                    CursorShape::Block => ([x, y, w, ch], RectKind::Solid, false),
                    CursorShape::Bar => ([x, y, t, ch], RectKind::Solid, true),
                    CursorShape::Underline => ([x, y + ch - t, w, t], RectKind::Solid, true),
                }
            };
            let whole = RectInstance {
                rect,
                color,
                kind: kind as u32,
                param: if kind == RectKind::Hollow {
                    [t, 0.0]
                } else {
                    [0.0, 0.0]
                },
            };
            if let Some(mut c) = cut_rect(whole, lo_f, hi_f) {
                c.rect[0] += ox;
                if above {
                    self.above.push(c);
                } else {
                    self.below.push(c);
                }
            }
        }
    }

    /// The primary view's screen background (default colours before the
    /// first capture).
    fn primary_bg(&self) -> Rgb {
        self.slot_index(ViewKey::PRIMARY).map_or_else(
            || Colors::default().screen_bg(),
            |i| self.views[i].1.colors.screen_bg(),
        )
    }

    /// Lays `text` out as one overlay row of `cols` columns starting at
    /// `start`, every text cell painted with `paint`.
    fn overlay_content(
        text: &str,
        start: u16,
        cols: u16,
        ambiguous_wide: bool,
        paint: Paint,
        style: crabitty_text::FaceStyle,
    ) -> (RowContent, Vec<(usize, u16)>) {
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
            let w = u16::from(unicode::cluster_width(g, ambiguous_wide).max(1));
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
                style,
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

    /// One view's overlays: the config banner over its top row and the IME
    /// pre-edit at its cursor. With `part` (a view that draws a part of its
    /// grid) the banner lies over the top row drawn, as wide as the part,
    /// and the pre-edit is drawn only when the cursor is in the part.
    fn build_view_overlay(
        &mut self,
        vi: usize,
        origin: (u32, u32),
        part: Option<crate::GridWindow>,
    ) {
        let slot = &self.views[vi].1;
        // The first cell drawn and the columns drawn; the whole grid from
        // its first cell without a part.
        let (col0, row0, cols) = match part {
            None => (0, 0, slot.size.cols),
            Some(w) => {
                let col0 = w.col.min(slot.size.cols);
                (col0, w.row, w.cols.min(slot.size.cols - col0))
            }
        };
        if cols == 0 {
            return;
        }
        let m = self.fonts.metrics();
        let ch = f32::from(m.cell_height.max(1));
        let (ox, oy) = (origin.0 as f32, origin.1 as f32);
        let amb = slot.ambiguous_wide;
        let colors = slot.colors.clone();
        let banner = slot.view.banner.clone();
        let pre = slot.view.preedit.clone();
        let cursor = slot.cursor;
        let layout = self.layout(cols);
        let fg = colors.screen_fg();
        let bg = colors.screen_bg();
        let minimum_contrast = self.options.minimum_contrast;
        let regular = crabitty_text::FaceStyle::Regular;
        if let Some(banner) = banner {
            // Our choice: palette 1 (red) background, palette 15 text.
            let paint = Paint {
                fg: colors.palette[15],
                bg: colors.palette[1],
                deco: colors.palette[15],
                underline: Underline::None,
                bits: 0,
            };
            let (mut content, _) = Self::overlay_content(&banner, 0, cols, amb, paint, regular);
            content.paints.fill(paint);
            self.overlay_row(&content, &layout, ox, oy, None);
        }
        if let (Some(pre), Some(c)) = (pre, cursor)
            && let Some(vrow) = c.vrow
            && let Some((col, vrow)) = match part {
                None => Some((c.col, vrow)),
                // The cursor's cell counted from the first cell drawn, when
                // it is one of the cells drawn.
                Some(w) => c
                    .col
                    .checked_sub(col0)
                    .zip(vrow.checked_sub(row0))
                    .filter(|(col, row)| *col < cols && *row < w.rows),
            }
        {
            let total: u16 = unicode::graphemes(&pre.text)
                .map(|g| u16::from(unicode::cluster_width(g, amb).max(1)))
                .sum();
            let start = col.min(cols.saturating_sub(total));
            // Composed text is default-coloured text: the same minimum
            // contrast as the cells around it.
            let fg = crate::contrast::ensure_contrast(fg, bg, minimum_contrast, false);
            let paint = Paint {
                fg,
                bg,
                deco: fg,
                underline: Underline::Single,
                bits: 0,
            };
            let (content, cols_at) =
                Self::overlay_content(&pre.text, start, cols, amb, paint, regular);
            let y = oy + f32::from(vrow) * ch;
            self.overlay_row(&content, &layout, ox, y, None);
            let col_of = |b: usize| {
                cols_at
                    .iter()
                    .rev()
                    .find(|(o, _)| *o <= b)
                    .map_or(start, |(_, c)| *c)
            };
            let cw = f32::from(m.cell_width.max(1));
            let x_of = |c: u16| ox + f32::from(c) * cw;
            let t = f32::from(m.underline_thickness.max(1));
            let ut = f32::from(m.underline_top).min(ch - t);
            let color = opaque(fg);
            if let Some((a, b)) = pre.highlight {
                let (ca, cb) = (col_of(a), col_of(b));
                if cb > ca {
                    // A second stroke above the underline: twice as thick.
                    self.o_above.push(solid(
                        [x_of(ca), y + (ut - t).max(0.0), x_of(cb) - x_of(ca), t],
                        color,
                    ));
                }
            }
            if let Some(caret) = pre.caret {
                self.o_above
                    .push(solid([x_of(col_of(caret)), y, t, ch], color));
            }
        }
    }

    /// Shapes and builds one overlay row at `(x, y)` into the overlay
    /// buffers. `alpha` (straight, 0..=255) makes its glyphs translucent.
    fn overlay_row(
        &mut self,
        content: &RowContent,
        layout: &Layout,
        x: f32,
        y: f32,
        alpha: Option<u8>,
    ) {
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
        let fade = |c: [u8; 4]| match alpha {
            Some(a) => {
                let m = |v: u8| ((u16::from(v) * u16::from(a) + 127) / 255) as u8;
                [m(c[0]), m(c[1]), m(c[2]), m(c[3])]
            }
            None => c,
        };
        let shift = |mut r: RectInstance| {
            r.rect[0] += x;
            r.rect[1] += y;
            r.color = fade(r.color);
            r
        };
        self.o_below.extend(inst.below.iter().copied().map(shift));
        self.o_glyphs.extend(inst.glyphs.iter().map(|g| {
            let mut g = *g;
            g.rect[0] += x;
            g.rect[1] += y;
            g.color = fade(g.color);
            g
        }));
        self.o_above.extend(inst.above.iter().copied().map(shift));
        self.overlay_inst = inst;
    }

    fn pass_start(&self) -> [usize; 3] {
        [self.o_below.len(), self.o_glyphs.len(), self.o_above.len()]
    }

    /// Ends the overlay pass that began at `start` and begins the next.
    fn close_pass(&mut self, start: &mut [usize; 3]) {
        let end = self.pass_start();
        self.o_passes
            .push([start[0]..end[0], start[1]..end[1], start[2]..end[2]]);
        *start = end;
    }

    /// Draws chrome or overlay items in list order into the overlay
    /// buffers, starting a new pass where a rectangle follows text.
    fn draw_items(&mut self, items: &[ChromeItem], start: &mut [usize; 3]) {
        for item in items {
            match item {
                ChromeItem::Rect {
                    rect,
                    color,
                    kind,
                    border,
                } => {
                    if self.o_glyphs.len() > start[1] || self.o_above.len() > start[2] {
                        self.close_pass(start);
                    }
                    let param = match kind {
                        RectKind::Solid => [0.0; 2],
                        RectKind::Dashed => [*border, (*border * 3.0).max(2.0)],
                        _ => [*border, 0.0],
                    };
                    self.o_below.push(RectInstance {
                        rect: *rect,
                        color: straight(*color),
                        kind: *kind as u32,
                        param,
                    });
                }
                ChromeItem::Text(text) => self.chrome_text(text),
                ChromeItem::Icon { icon, rect, color } => {
                    let [x, y, w, h] = *rect;
                    if !rect.iter().all(|v| v.is_finite()) || w < 1.0 || h < 1.0 {
                        continue;
                    }
                    // One stroke weight for every icon, tied to the scale;
                    // the side has the stroke's parity so centred lines
                    // fall on whole pixels.
                    let stroke = self.icon_stroke();
                    let mut side = w.min(h).floor().min(512.0) as u16;
                    if side > stroke && (side - stroke) % 2 == 1 {
                        side -= 1;
                    }
                    let Some(crate::build::GlyphEntry::Slot { slot, .. }) =
                        self.glyph_cache.icon(*icon, side, stroke, &mut self.atlas)
                    else {
                        continue;
                    };
                    let s = f32::from(side);
                    let gx = (x + (w - s) / 2.0).round();
                    let gy = (y + (h - s) / 2.0).round();
                    self.o_glyphs.push(GlyphInstance {
                        rect: [gx, gy, s, s],
                        uv: [slot.x, slot.y, slot.w, slot.h],
                        color: straight(*color),
                        page: slot.page,
                        format: 0,
                    });
                }
            }
        }
    }

    /// The stroke of chrome icons: one logical pixel, rounded, at least one
    /// physical pixel (daily-driver spec 4.3).
    fn icon_stroke(&self) -> u16 {
        let s = self.geometry.surface.scale.sanitized().0;
        (s.round() as u16).max(1)
    }

    /// One line of chrome text in the primary face, ellipsised to its box.
    fn chrome_text(&mut self, t: &crate::ChromeText) {
        let [x, y, w, h] = t.rect;
        if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) {
            return;
        }
        let m = self.fonts.metrics();
        let cw = f32::from(m.cell_width.max(1));
        let ch = f32::from(m.cell_height.max(1));
        let avail = (w.max(0.0) / cw).floor().min(f32::from(u16::MAX / 2)) as u16;
        let fitted = fit_text(&t.text, avail);
        let cols: u16 = unicode::graphemes(&fitted)
            .map(|g| u16::from(unicode::cluster_width(g, false).max(1)))
            .sum();
        if cols == 0 {
            return;
        }
        let text_w = f32::from(cols) * cw;
        let left = match t.align {
            crate::TextAlign::Start => x,
            crate::TextAlign::Center => x + (w - text_w) / 2.0,
            crate::TextAlign::End => x + w - text_w,
        };
        let left = left.round().max(0.0);
        let top = (y + (h - ch) / 2.0).round();
        let [r, g, b, a] = t.color;
        let rgb = Rgb::new(r, g, b);
        let paint = Paint {
            fg: rgb,
            bg: rgb,
            deco: rgb,
            underline: Underline::None,
            bits: BG_DEFAULT,
        };
        let style = if t.bold {
            crabitty_text::FaceStyle::Bold
        } else {
            crabitty_text::FaceStyle::Regular
        };
        let (content, _) = Self::overlay_content(&fitted, 0, cols, false, paint, style);
        let layout = self.layout(cols);
        self.overlay_row(&content, &layout, left, top, (a < 255).then_some(a));
    }

    /// The GPU lost its resources: the next frame resets the atlas and
    /// re-uploads every glyph it uses.
    pub fn invalidate_gpu(&mut self) {
        self.gpu_lost = true;
    }

    /// Re-shape every visible row of every view on the next frame (fallback
    /// faces were installed, or bold/italic faces changed).
    pub fn invalidate_rows(&mut self) {
        self.row_cache.clear();
        for (_, v) in &mut self.views {
            for r in &mut v.rows {
                r.dirty = true;
                r.slot = None;
            }
        }
    }

    /// Drops the state of every view whose key is not in `keys`.
    pub(crate) fn retain_keys(&mut self, keys: &[ViewKey]) {
        self.views.retain(|(k, _)| keys.contains(k));
        self.view_cursor.retain(|(k, _)| keys.contains(k));
    }

    #[cfg(test)]
    pub(crate) fn row_cache_len(&self) -> usize {
        self.row_cache.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn view_keys(&self) -> Vec<ViewKey> {
        self.views.iter().map(|(k, _)| *k).collect()
    }

    /// Cell metrics in use.
    pub fn metrics(&self) -> CellMetrics {
        self.fonts.metrics()
    }
}

/// `r` (with `x` in grid pixels) cut to the columns `[lo, hi)`; `None` when
/// nothing of it is left. A cut rectangle keeps its kind: a hollow one is
/// then an outline around the part left, and a patterned one starts its
/// pattern at the cut.
fn cut_rect(mut r: RectInstance, lo: f32, hi: f32) -> Option<RectInstance> {
    let x0 = r.rect[0].max(lo);
    let x1 = (r.rect[0] + r.rect[2]).min(hi);
    if x1 > x0 {
        r.rect[0] = x0;
        r.rect[2] = x1 - x0;
        Some(r)
    } else {
        None
    }
}

/// `g` (with `x` in grid pixels) cut to the columns `[lo, hi)`, to whole
/// texels as [`clip`] does it; `None` when nothing of it is left.
fn cut_glyph(mut g: GlyphInstance, lo: i64, hi: i64) -> Option<GlyphInstance> {
    let (x, w) = (g.rect[0] as i64, g.rect[2] as i64);
    if x >= lo && x + w <= hi {
        return Some(g);
    }
    if g.uv[2] == 0 {
        return None;
    }
    // Destination pixels per texel: 1, or 2 on a double-width line.
    let scale = (w / i64::from(g.uv[2])).max(1);
    let (x, w, u, uw) = clip(x, w, lo, hi, scale, g.uv[0], g.uv[2])?;
    g.rect[0] = x as f32;
    g.rect[2] = w as f32;
    g.uv[0] = u;
    g.uv[2] = uw;
    Some(g)
}

/// A solid rectangle.
fn solid(rect: [f32; 4], color: [u8; 4]) -> RectInstance {
    RectInstance {
        rect,
        color,
        kind: RectKind::Solid as u32,
        param: [0.0; 2],
    }
}

/// A straight sRGB RGBA colour as an instance colour (premultiplied).
fn straight(c: [u8; 4]) -> [u8; 4] {
    premul(Rgb::new(c[0], c[1], c[2]), c[3])
}

/// `text` without control characters, cut to at most `cols` columns with a
/// trailing `…` when it does not fit (chrome text, spec 4.3).
pub(crate) fn fit_text(text: &str, cols: u16) -> String {
    let clusters: Vec<(&str, u16)> = unicode::graphemes(text)
        .filter(|g| !g.chars().any(char::is_control))
        .map(|g| (g, u16::from(unicode::cluster_width(g, false).max(1))))
        .collect();
    let total: u32 = clusters.iter().map(|(_, w)| u32::from(*w)).sum();
    if total <= u32::from(cols) {
        return clusters.iter().map(|(g, _)| *g).collect();
    }
    if cols == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for (g, w) in clusters {
        if used + w > cols - 1 {
            break;
        }
        out.push_str(g);
        used += w;
    }
    out.push('…');
    out
}
