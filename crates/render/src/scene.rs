//! Phase 3: several terminal views and the window chrome in one frame
//! (`docs/specs/daily-driver.md` sections 3.4 and 4; ADR 0126).
//!
//! One [`Renderer`] per native window keeps the font system, the glyph
//! cache and the atlas, shared by every pane of that window, plus one
//! per-view state (captured rows, row cache, sync gate, cursor) per
//! [`ViewKey`]. The core captures each visible pane with
//! [`Renderer::capture_view`] under that pane's lock, then builds one frame
//! with [`Renderer::prepare_scene`]. The [`Frame`](crate::Frame) contract
//! does not change: the panes' instances go into the grid pass, offset by
//! their viewports; chrome (tab strip, caption, dividers, inactive-pane dim)
//! and overlays (search bar, command palette, banners, IME pre-edit) go
//! into the overlay pass, in that order.
//!
//! The Phase 2 calls stay: [`Renderer::capture`] and
//! [`Renderer::prepare_frame`] are the one-view case ([`ViewKey::PRIMARY`]
//! filling the surface) and must keep producing byte-identical frames
//! (the existing goldens are the test).
//!
//! Per frame, the core calls, in this order:
//!
//! 1. for each visible pane, with that pane's terminal locked:
//!    [`Renderer::capture_view`] (the key is the pane id, the viewport the
//!    pane's rectangle from the split layout);
//! 2. without any lock: [`Renderer::prepare_scene`] with the visible panes
//!    in drawing order, the chrome items (tab strip, caption, dividers,
//!    focus border) and the overlay items (search bar, palette);
//! 3. the backend draws [`PreparedFrame::frame`](crate::PreparedFrame::frame).
//!
//! When panes close or hidden tabs time out, [`Renderer::retain_views`]
//! drops their state. After `FontSystem::install_discovery` returns `true`
//! (discovery or a targeted fallback), [`Renderer::invalidate_rows`]
//! re-shapes every view's rows.
//!
//! Chrome icons are drawn procedurally (`icons.rs`): no icon font, no icon
//! theme, nothing loaded.

use std::time::Instant;

use crabitty_text::CellMetrics;
use crabitty_vt_core::Terminal;
use crabitty_vt_core::config::{MAX_COLS, MAX_ROWS};
use crabitty_vt_core::{Size, unicode};

use crate::{
    BackendCaps, CaptureOutcome, GlyphSource, GridGeometry, PreparedFrame, RectKind, Renderer,
    SurfaceSize, ViewInput,
};

/// Identifies one terminal view (one pane) inside a [`Renderer`]. The core
/// derives it from its pane id; the renderer only compares keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ViewKey(pub u64);

impl ViewKey {
    /// The view the Phase 2 single-pane calls use.
    pub const PRIMARY: Self = Self(0);
}

/// Where a view sits on the surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    /// `x, y, width, height` in physical pixels, top-left origin, inside the
    /// surface. The grid is laid out inside it with `padding`.
    pub rect: [u32; 4],
    /// Padding around the grid inside `rect`, logical pixels.
    pub padding: u16,
}

/// The part of a view's grid that a [`SceneView`] draws when its viewport
/// shows less than the whole grid (a window smaller than the session it
/// shows). The cell at (`col`, `row`) is drawn where the viewport's grid
/// begins; cells outside the part are not drawn at all, so nothing reaches
/// past the viewport's whole cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GridWindow {
    /// First column drawn.
    pub col: u16,
    /// First row drawn (a row of the captured screen, 0 at its top).
    pub row: u16,
    /// Columns drawn.
    pub cols: u16,
    /// Rows drawn.
    pub rows: u16,
}

/// One view to draw in a [`Scene`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SceneView {
    /// The view, captured this frame or earlier.
    pub key: ViewKey,
    /// Where it goes.
    pub viewport: Viewport,
    /// Inactive-pane dimming: alpha (0..=1) of the default background
    /// colour drawn over the view (`splits.inactive_dim`); 0 draws nothing.
    pub dim: f32,
    /// `None`: the whole grid from its first cell (every view of a window
    /// that shows all of its panes). `Some`: only that part of the grid,
    /// cut on the CPU to whole cells.
    pub window: Option<GridWindow>,
}

/// Horizontal alignment of [`ChromeText`] inside its box.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextAlign {
    /// Left edge.
    #[default]
    Start,
    /// Centred.
    Center,
    /// Right edge.
    End,
}

/// A single line of chrome or overlay text (tab titles, palette rows, the
/// search field). Drawn with the window's primary terminal face (no other
/// font is loaded for chrome in Phase 3; spec section 4.3), clipped to its
/// box with a trailing `…` when it does not fit.
#[derive(Clone, Debug, PartialEq)]
pub struct ChromeText {
    /// The text; control characters are not drawn.
    pub text: String,
    /// `x, y, width, height` box in physical pixels; the text is centred
    /// vertically.
    pub rect: [f32; 4],
    /// Straight (not premultiplied) sRGB RGBA.
    pub color: [u8; 4],
    /// Alignment.
    pub align: TextAlign,
    /// Bold (synthesised until discovery found the bold face).
    pub bold: bool,
}

/// Procedural chrome icons, drawn from geometry like the builtin box
/// drawing (no icon font and no icon theme; spec section 4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChromeIcon {
    /// Close (×): caption button and tab close button.
    Close,
    /// Maximise (□).
    Maximize,
    /// Restore (two overlapping squares).
    Restore,
    /// Minimise (–).
    Minimize,
    /// New tab (+).
    Add,
    /// Drop-down chevron (profile menu).
    ChevronDown,
    /// Bell indicator on a tab.
    Bell,
    /// Activity dot on a tab.
    Activity,
    /// Search field magnifier.
    Search,
    /// The high-risk capability indicator (plugins spec 7.2): an eye. Only
    /// the core draws it; no status segment shows it.
    Eye,
    /// A check mark: connected, in order.
    Check,
    /// A cross, heavier than [`ChromeIcon::Close`]: disconnected, failed.
    Cross,
    /// A robot's helmet without its visor: agents.
    Robot,
    /// The visor of [`ChromeIcon::Robot`], drawn over it in a second colour.
    RobotEyes,
    /// A shield: the audit log.
    Shield,
    /// A filled dot in a ring: recording.
    Record,
    /// A plug: a program attached to the session.
    Plug,
    /// Two people: shared with other accounts.
    People,
    /// A padlock: read-only.
    Lock,
    /// A triangle with an exclamation mark: needs attention.
    Alert,
    /// A small filled dot for the top right corner of another icon.
    Badge,
    /// A line with a fork: a branch of a repository.
    Branch,
}

/// One chrome or overlay primitive.
#[derive(Clone, Debug, PartialEq)]
pub enum ChromeItem {
    /// A rectangle (`RectKind::Solid` or `Hollow`), straight sRGB RGBA.
    Rect {
        /// `x, y, width, height` in physical pixels.
        rect: [f32; 4],
        /// Straight sRGB RGBA.
        color: [u8; 4],
        /// Kind; `Hollow` uses `border` as its thickness.
        kind: RectKind,
        /// Border thickness for `Hollow`, physical pixels.
        border: f32,
    },
    /// Text.
    Text(ChromeText),
    /// An icon centred in `rect`: drawn in the largest whole-pixel square
    /// that fits (one pixel less when that puts its centred strokes on
    /// whole pixels), filling it, with strokes one logical pixel wide (the
    /// core passes the icon's box, not the button's).
    Icon {
        /// The icon.
        icon: ChromeIcon,
        /// `x, y, width, height` in physical pixels.
        rect: [f32; 4],
        /// Straight sRGB RGBA.
        color: [u8; 4],
    },
}

/// Which list an item goes into: chrome is drawn after every view, overlay
/// after the chrome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OverlayLayer {
    /// Tab strip, caption, split dividers, dims.
    Chrome,
    /// Search bar, command palette, banners, IME pre-edit.
    Overlay,
}

/// Everything one multi-view frame shows.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Scene<'a> {
    /// Views in drawing order.
    pub views: &'a [SceneView],
    /// [`OverlayLayer::Chrome`] items.
    pub chrome: &'a [ChromeItem],
    /// [`OverlayLayer::Overlay`] items.
    pub overlay: &'a [ChromeItem],
    /// Clear the surface fully transparent and give every view its own
    /// default background at the window opacity, so whatever no view
    /// covers (the tab strip and caption over a system backdrop,
    /// daily-driver spec 4.3 and 16) stays transparent. False: the
    /// default background at the window opacity is the clear colour.
    pub clear_outside_views: bool,
}

impl GridGeometry {
    /// Lays out a grid of `metrics` cells inside `viewport` of `surface`
    /// (one pane of a split). Like [`GridGeometry::compute`] with the
    /// viewport as the surface, but `origin` is in surface coordinates, so
    /// [`GridGeometry::cell_at`] and [`GridGeometry::cell_rect`] work on
    /// surface positions. A viewport that covers the whole surface gives
    /// exactly `compute(surface, metrics, viewport.padding)`.
    pub fn compute_in(surface: SurfaceSize, viewport: Viewport, metrics: &CellMetrics) -> Self {
        let scale = surface.scale.sanitized().0;
        let pad = (f32::from(viewport.padding) * scale).round() as u32;
        let [x, y, w, h] = viewport.rect;
        let cw = metrics.cell_width.max(1);
        let ch = metrics.cell_height.max(1);
        let cols = (w.saturating_sub(2 * pad) / u32::from(cw)).clamp(1, u32::from(MAX_COLS));
        let rows = (h.saturating_sub(2 * pad) / u32::from(ch)).clamp(1, u32::from(MAX_ROWS));
        Self {
            grid: Size::new(cols as u16, rows as u16),
            cell_width: cw,
            cell_height: ch,
            origin: (x + pad, y + pad),
            first: (0, 0),
            surface,
        }
    }
}

impl<F: GlyphSource> Renderer<F> {
    /// Captures one view under its pane's lock (the multi-pane form of
    /// [`capture`](Self::capture)); the first capture of a key creates its
    /// state and captures every row. The view's grid geometry is
    /// [`GridGeometry::compute_in`] of `viewport`; the caller resizes the
    /// pane when it differs from the terminal's size. Drawing uses the
    /// viewport given to [`prepare_scene`](Self::prepare_scene), so a view
    /// captured once can be drawn at a new place (divider drag) before its
    /// pane is resized.
    pub fn capture_view(
        &mut self,
        key: ViewKey,
        term: &mut Terminal,
        view: &ViewInput<'_>,
        viewport: Viewport,
        now: Instant,
    ) -> CaptureOutcome {
        let _ = viewport;
        self.capture_key(key, term, view, now)
    }

    /// Builds one frame from the captured views, the chrome and the
    /// overlay (the multi-pane form of [`prepare_frame`](Self::prepare_frame)).
    ///
    /// The views share the row cache, glyph cache and atlas: a row shown by
    /// two panes is shaped once, a glyph rasterised and uploaded once. Views
    /// in `scene.views` that were never captured are skipped. Each row is
    /// clipped to its pane's columns (no glyph reaches into a neighbouring
    /// pane); a view with a [`GridWindow`] draws only that part of its grid.
    /// A view with `dim > 0` gets a rectangle of its
    /// default background at that alpha over its viewport, drawn first in
    /// the chrome layer.
    ///
    /// Passes: grid; chrome (when there are chrome items or dims); every
    /// view's banner and IME pre-edit; overlay (when there are overlay
    /// items). Items of a layer are drawn in list order: a rectangle that
    /// follows text or an icon begins a new pass, so a palette box covers
    /// what was drawn before it. With one view covering the surface and no
    /// chrome or overlay the frame equals [`prepare_frame`](Self::prepare_frame)'s.
    pub fn prepare_scene(&mut self, caps: BackendCaps, scene: &Scene<'_>) -> PreparedFrame<'_> {
        self.prepare_views(
            caps,
            scene.views,
            scene.chrome,
            scene.overlay,
            scene.clear_outside_views,
        )
    }

    /// Drops the per-view state of every view not in `keys` (closed panes,
    /// hidden tabs after a timeout chosen by the core). Row-cache entries
    /// only those views used are evicted by the next prepare (the cache is
    /// bounded by twice the rows of the views drawn).
    pub fn retain_views(&mut self, keys: &[ViewKey]) {
        self.retain_keys(keys);
    }

    /// Width in physical pixels of `text` drawn as [`ChromeText`]: chrome
    /// uses the primary monospace face, so this is the sum of the clusters'
    /// cell widths. Used by the core to lay out tabs and palette rows.
    pub fn chrome_text_width(&self, text: &str) -> u32 {
        let cw = u32::from(self.fonts().metrics().cell_width.max(1));
        unicode::graphemes(text)
            .filter(|g| !g.chars().any(char::is_control))
            .map(|g| u32::from(unicode::cluster_width(g, false).max(1)) * cw)
            .sum()
    }
}

mod icons;
#[cfg(test)]
mod record;
#[cfg(test)]
mod tests;

pub(crate) use icons::icon_mask;

#[cfg(test)]
mod geometry_tests {
    use super::*;
    use crabitty_text::Scale;

    fn metrics() -> CellMetrics {
        CellMetrics {
            cell_width: 10,
            cell_height: 20,
            ..CellMetrics::default()
        }
    }

    #[test]
    fn full_viewport_matches_compute() {
        let surface = SurfaceSize {
            width: 812,
            height: 491,
            scale: Scale(1.25),
        };
        let whole = Viewport {
            rect: [0, 0, 812, 491],
            padding: 2,
        };
        assert_eq!(
            GridGeometry::compute_in(surface, whole, &metrics()),
            GridGeometry::compute(surface, &metrics(), 2)
        );
    }

    #[test]
    fn viewport_origin_is_in_surface_coordinates() {
        let surface = SurfaceSize {
            width: 800,
            height: 400,
            scale: Scale(1.0),
        };
        let right = Viewport {
            rect: [401, 0, 399, 400],
            padding: 2,
        };
        let g = GridGeometry::compute_in(surface, right, &metrics());
        assert_eq!(g.origin, (403, 2));
        assert_eq!(g.grid, Size::new(39, 19));
        let hit = g.cell_at(403.0 + 25.0, 2.0 + 5.0);
        assert_eq!((hit.col, hit.row), (2, 0));
    }
}
