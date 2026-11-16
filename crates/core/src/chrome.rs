//! The window chrome contract between core, renderer and shells
//! (`docs/specs/daily-driver.md` section 4; ADR 0126).
//!
//! Tabs and, where the platform has no title bar of its own, the caption
//! are drawn by the renderer on both platforms. The core owns the model
//! ([`ChromeModel`]), lays the strip out ([`StripLayout`]), turns it into
//! [`ChromeItem`](hermitty_render::ChromeItem)s and handles clicks on it.
//! A shell needs only two things from it:
//!
//! - **hit testing** ([`TerminalWindow::chrome_hit`](crate::TerminalWindow)
//!   in the window package): Win32 maps [`ChromeHit`] to `WM_NCHITTEST`
//!   codes (`HTCAPTION`, `HTMAXBUTTON` for snap layouts, `HTCLOSE`, the
//!   resize edges); GTK starts `gdk_toplevel_begin_move` /
//!   `begin_resize` / `show_window_menu` from a press on
//!   [`ChromeHit::Drag`] or an edge;
//! - **window commands** the core asks for through
//!   [`Host`](crate::Host) (`minimize`, `toggle_maximize`, `begin_move`).
//!
//! Strip layout (spec section 4.2; metrics are our choice): left to
//! right, the tabs (64..240 logical px each, shrinking equally when
//! crowded; when even the minimum does not fit, the run of tabs ending at
//! the selected one is shown), the new-tab button, the profile drop-down,
//! a drag area, then (drawn caption only) minimise, maximise and close. A
//! drawn caption that is not maximised has a 4 px resize band along its
//! top edge.

use hermitty_config::model::Colors;
use hermitty_render::{ChromeIcon, ChromeItem, ChromeText, RectKind, TextAlign};

use crate::layout::{Rect, TabId};

/// What the platform gives us around the content.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CaptionMode {
    /// The system draws the title bar (Linux server-side decorations, X11),
    /// or decorations are off (`window.decorations = "none"`). The strip,
    /// when shown, holds tabs only.
    #[default]
    System,
    /// We draw the caption: the strip is the title bar and carries the
    /// window buttons (Windows always, ADR 0110; GTK on Wayland when the
    /// compositor prefers client-side decorations, ADR 0126).
    Drawn,
}

/// A window button in a drawn caption.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CaptionButton {
    /// Minimise.
    Minimize,
    /// Maximise or restore.
    Maximize,
    /// Close.
    Close,
}

/// A window edge or corner for resizing from a drawn caption's border.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Edge {
    /// Top.
    Top,
    /// Top-left.
    TopLeft,
    /// Top-right.
    TopRight,
}

/// Progress shown on a tab and, on Windows, the taskbar button (OSC 9;4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TabProgress {
    /// 0..=100.
    Normal(u8),
    /// Error, with the last percentage.
    Error(u8),
    /// Paused, with the last percentage.
    Paused(u8),
    /// Busy without a percentage.
    Indeterminate,
}

/// One tab as the strip shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabChrome {
    /// The tab.
    pub id: TabId,
    /// Title: the user's name for the tab, else the focused pane's title
    /// (OSC 0/2, control characters removed), else the program name.
    pub title: String,
    /// A bell rang in a pane of this tab since it was last selected.
    pub bell: bool,
    /// Output arrived since it was last selected.
    pub activity: bool,
    /// Progress, if a pane reported one.
    pub progress: Option<TabProgress>,
    /// Number of panes (shown when more than one).
    pub panes: u16,
    /// A pane is zoomed.
    pub zoomed: bool,
}

/// What the strip shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChromeModel {
    /// Tabs in order.
    pub tabs: Vec<TabChrome>,
    /// Index of the selected tab.
    pub active: usize,
    /// Whether the strip is visible (`tabs.show`, caption mode, full
    /// screen).
    pub visible: bool,
    /// Caption mode.
    pub caption: CaptionMode,
    /// The window is maximised (the maximise button shows "restore").
    pub maximized: bool,
    /// The window has keyboard focus (inactive captions are dimmed).
    pub focused: bool,
}

/// What a point on the surface is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChromeHit {
    /// Terminal content (or nothing special).
    Client,
    /// Empty strip area: moves the window; double-click maximises; secondary
    /// click opens the system window menu.
    Drag,
    /// A tab (select; middle-click closes; drag reorders).
    Tab(TabId),
    /// A tab's close button.
    TabClose(TabId),
    /// The new-tab button.
    NewTab,
    /// The profile drop-down next to it.
    ProfileMenu,
    /// A caption button.
    Caption(CaptionButton),
    /// A resize border inside a drawn caption.
    Resize(Edge),
}

/// Strip geometry for one window, in physical pixels.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StripLayout {
    /// The whole strip; content starts below it.
    pub strip: Rect,
    /// Each shown tab, its close button.
    pub tabs: Vec<(TabId, Rect, Rect)>,
    /// New-tab button.
    pub new_tab: Rect,
    /// Profile menu button.
    pub profile_menu: Rect,
    /// Caption buttons (drawn caption only).
    pub buttons: Vec<(CaptionButton, Rect)>,
    /// Height of the resize band at the top of a drawn caption, physical
    /// pixels; 0 when there is none (system caption, maximised).
    pub resize_band: u32,
}

/// Fixed strip metrics (spec section 4.2), in logical pixels.
pub mod metrics {
    /// Strip height when it is the caption (Windows 11 caption buttons are
    /// this tall at 100% scale).
    pub const CAPTION_HEIGHT: u16 = 36;
    /// Strip height when the system draws the caption.
    pub const STRIP_HEIGHT: u16 = 30;
    /// Caption button width.
    pub const BUTTON_WIDTH: u16 = 46;
    /// Tab width limits.
    pub const TAB_MIN_WIDTH: u16 = 64;
    /// Tab width limits.
    pub const TAB_MAX_WIDTH: u16 = 240;
    /// Height of the invisible resize band at the top of a drawn caption.
    pub const RESIZE_BAND: u16 = 4;
    /// Space above the tabs in a drawn caption (the tabs are then as tall
    /// as in a plain strip; our choice).
    pub const CAPTION_TOP_MARGIN: u16 = 6;
    /// Horizontal padding inside a tab.
    pub const TAB_PADDING: u16 = 10;
    /// A tab's close button (square).
    pub const TAB_CLOSE: u16 = 16;
    /// Width of a marker (bell, activity) in a tab.
    pub const MARKER_WIDTH: u16 = 14;
    /// The new-tab button.
    pub const NEW_TAB_WIDTH: u16 = 32;
    /// The profile drop-down next to it.
    pub const PROFILE_MENU_WIDTH: u16 = 20;
    /// Smallest drag area kept free in a drawn caption, so the window can
    /// always be moved.
    pub const DRAG_MIN_WIDTH: u16 = 46;
    /// Thickness of the active tab's accent bar (spec section 4.3).
    pub const ACCENT_BAR: u16 = 2;
    /// Thickness of a tab's progress bar.
    pub const PROGRESS_BAR: u16 = 2;
    /// The box every procedural icon is drawn in (caption buttons, tab
    /// close, new tab, chevron, markers, search bar and palette): about the
    /// cap height of the default 11 pt text, as Windows 11 draws its
    /// 10 px caption glyphs (our choice). Strokes are one logical pixel.
    pub const ICON: u16 = 10;
}

/// Height of the strip in physical pixels for a window of `tabs` tabs:
/// a drawn caption shows it always (outside full screen), otherwise
/// `tabs.show` decides (spec 4.2). 0 when hidden.
pub fn strip_height(
    show: hermitty_config::model::TabBarMode,
    caption: CaptionMode,
    fullscreen: bool,
    tabs: usize,
    scale: f32,
) -> u32 {
    use hermitty_config::model::TabBarMode;
    let drawn = caption == CaptionMode::Drawn && !fullscreen;
    let visible = drawn
        || match show {
            TabBarMode::Auto => tabs > 1,
            TabBarMode::Always => true,
            TabBarMode::Never => false,
        };
    if !visible {
        return 0;
    }
    px(
        if drawn {
            metrics::CAPTION_HEIGHT
        } else {
            metrics::STRIP_HEIGHT
        },
        scale,
    )
}

/// The box an icon is drawn in: [`metrics::ICON`] logical pixels (never
/// more than `area`), centred in `area` (a button or a marker slot).
pub fn icon_box(area: [f32; 4], scale: f32) -> [f32; 4] {
    let [x, y, w, h] = area;
    let side = (px(metrics::ICON, scale) as f32).min(w).min(h).max(0.0);
    [
        x + ((w - side) / 2.0).floor(),
        y + ((h - side) / 2.0).floor(),
        side,
        side,
    ]
}

/// Logical to physical pixels.
pub fn px(logical: u16, scale: f32) -> u32 {
    let s = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    (f32::from(logical) * s).round() as u32
}

fn inside(r: Rect, x: f64, y: f64) -> bool {
    let [rx, ry, rw, rh] = r.map(f64::from);
    x >= rx && x < rx + rw && y >= ry && y < ry + rh
}

impl StripLayout {
    /// Lays out `model` across a surface `width` physical pixels wide at
    /// `scale`; `text_width` measures a title (renderer
    /// `chrome_text_width`). An invisible strip has height 0 and no parts.
    pub fn compute(
        model: &ChromeModel,
        width: u32,
        scale: f32,
        text_width: &dyn Fn(&str) -> u32,
    ) -> Self {
        use metrics::*;
        if !model.visible {
            return Self::default();
        }
        let drawn = model.caption == CaptionMode::Drawn;
        let h = px(if drawn { CAPTION_HEIGHT } else { STRIP_HEIGHT }, scale);
        let top = if drawn {
            px(CAPTION_TOP_MARGIN, scale).min(h)
        } else {
            0
        };
        let mut right = width;
        let mut buttons = Vec::new();
        if drawn {
            let bw = px(BUTTON_WIDTH, scale);
            for b in [
                CaptionButton::Close,
                CaptionButton::Maximize,
                CaptionButton::Minimize,
            ] {
                let x = right.saturating_sub(bw);
                buttons.push((b, [x, 0, right - x, h]));
                right = x;
            }
            buttons.reverse();
        }
        let drag = if drawn { px(DRAG_MIN_WIDTH, scale) } else { 0 };
        let new_w = px(NEW_TAB_WIDTH, scale);
        let menu_w = px(PROFILE_MENU_WIDTH, scale);
        let avail = right.saturating_sub(drag + new_w + menu_w);
        let (min_w, max_w) = (px(TAB_MIN_WIDTH, scale), px(TAB_MAX_WIDTH, scale));
        let pad = px(TAB_PADDING, scale);
        let close = px(TAB_CLOSE, scale);
        let n = model.tabs.len();
        let natural: Vec<u32> = model
            .tabs
            .iter()
            .map(|t| {
                text_width(&tab_label(t))
                    .saturating_add(3 * pad + close)
                    .clamp(min_w, max_w)
            })
            .collect();
        let (widths, first): (Vec<u32>, usize) = if natural.iter().sum::<u32>() <= avail {
            (natural, 0)
        } else {
            let w = (avail / n.max(1) as u32).clamp(min_w, max_w);
            let shown = ((avail / w).max(1) as usize).min(n);
            let active = model.active.min(n.saturating_sub(1));
            ((vec![w; shown]), (active + 1).saturating_sub(shown))
        };
        let th = h - top;
        let c = close.min(th);
        let mut x = 0u32;
        let mut tabs = Vec::with_capacity(widths.len());
        for (tab, w) in model.tabs[first..].iter().zip(&widths) {
            let close_rect = [(x + w).saturating_sub(pad + c), top + (th - c) / 2, c, c];
            tabs.push((tab.id, [x, top, *w, th], close_rect));
            x += w;
        }
        let resize_band = if drawn && !model.maximized {
            px(RESIZE_BAND, scale).min(h)
        } else {
            0
        };
        Self {
            strip: [0, 0, width, h],
            tabs,
            new_tab: [x, top, new_w, th],
            profile_menu: [x + new_w, top, menu_w, th],
            buttons,
            resize_band,
        }
    }

    /// Height of the strip; content starts below it.
    pub fn height(&self) -> u32 {
        self.strip[3]
    }

    /// What is at `(x, y)` (surface physical pixels).
    pub fn hit(&self, x: f64, y: f64) -> ChromeHit {
        if !inside(self.strip, x, y) {
            return ChromeHit::Client;
        }
        if y < f64::from(self.resize_band) {
            // The corner zones are four times the band (16 logical px).
            let corner = f64::from(self.resize_band * 4);
            return ChromeHit::Resize(if x < corner {
                Edge::TopLeft
            } else if x >= f64::from(self.strip[2]) - corner {
                Edge::TopRight
            } else {
                Edge::Top
            });
        }
        if let Some((b, _)) = self.buttons.iter().find(|(_, r)| inside(*r, x, y)) {
            return ChromeHit::Caption(*b);
        }
        for (id, tab, close) in &self.tabs {
            if inside(*close, x, y) {
                return ChromeHit::TabClose(*id);
            }
            if inside(*tab, x, y) {
                return ChromeHit::Tab(*id);
            }
        }
        if inside(self.new_tab, x, y) {
            return ChromeHit::NewTab;
        }
        if inside(self.profile_menu, x, y) {
            return ChromeHit::ProfileMenu;
        }
        ChromeHit::Drag
    }

    /// The shown tab whose slot contains `x` (reordering by drag).
    pub fn tab_at_x(&self, x: f64) -> Option<TabId> {
        self.tabs
            .iter()
            .find(|(_, r, _)| x >= f64::from(r[0]) && x < f64::from(r[0] + r[2]))
            .map(|(id, _, _)| *id)
    }
}

// ------------------------------------------------------------ drawing

/// Strip colours, straight sRGB RGBA, resolved from `[colors]` (the theme
/// fills the `tab_*`, `accent` and `divider` keys; without them they are
/// derived from the terminal colours; our choice).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChromeColors {
    /// Strip background.
    pub bar: [u8; 4],
    /// Selected tab background.
    pub active_bg: [u8; 4],
    /// Selected tab text.
    pub active_fg: [u8; 4],
    /// Other tabs' text.
    pub inactive_fg: [u8; 4],
    /// Accent bar, progress.
    pub accent: [u8; 4],
    /// Split dividers.
    pub divider: [u8; 4],
    /// Error progress.
    pub error: [u8; 4],
    /// Hover background of buttons and tabs.
    pub hover: [u8; 4],
    /// Hover background of the close caption button (the conventional
    /// red).
    pub close_hover: [u8; 4],
}

fn rgba(c: hermitty_config::ColorValue) -> [u8; 4] {
    [c.r, c.g, c.b, 255]
}

/// `a` moved towards `b` by `t` (0..=1), opaque.
fn mix(a: [u8; 4], b: [u8; 4], t: f32) -> [u8; 4] {
    let m = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2]), 255]
}

impl ChromeColors {
    /// Resolves the strip colours.
    pub fn from_config(c: &Colors) -> Self {
        let bg = rgba(c.background);
        let fg = rgba(c.foreground);
        let red = c.palette.get(1).copied().map_or([0xcd, 0, 0, 255], rgba);
        Self {
            bar: c.tab_bar_background.map_or(mix(bg, fg, 0.08), rgba),
            active_bg: c.tab_active_background.map_or(bg, rgba),
            active_fg: c.tab_active_foreground.map_or(fg, rgba),
            inactive_fg: c.tab_inactive_foreground.map_or(mix(fg, bg, 0.4), rgba),
            accent: c.accent.map_or(red, rgba),
            divider: c.divider.map_or(mix(bg, fg, 0.3), rgba),
            error: red,
            hover: mix(bg, fg, 0.16),
            close_hover: [0xc4, 0x2b, 0x1c, 255],
        }
    }
}

/// Pointer state over the strip, for drawing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChromeState {
    /// What the pointer is over.
    pub hover: Option<ChromeHit>,
    /// What is pressed (button down, not yet released).
    pub pressed: Option<ChromeHit>,
}

fn rectf(r: Rect) -> [f32; 4] {
    r.map(|v| v as f32)
}

/// A filled chrome rectangle.
pub fn solid(r: Rect, color: [u8; 4]) -> ChromeItem {
    ChromeItem::Rect {
        rect: rectf(r),
        color,
        kind: RectKind::Solid,
        border: 0.0,
    }
}

fn dim(mut c: [u8; 4], alpha: f32) -> [u8; 4] {
    c[3] = (f32::from(c[3]) * alpha).round() as u8;
    c
}

/// The title a tab shows: its title, the pane count when split and a zoom
/// marker (text, so no extra icon is needed; our choice).
pub fn tab_label(tab: &TabChrome) -> String {
    let mut s = tab.title.clone();
    if tab.panes > 1 {
        s.push_str(&format!(" [{}]", tab.panes));
    }
    if tab.zoomed {
        s.push_str(" (zoomed)");
    }
    s
}

/// The strip as chrome items (spec section 4.3): background, tabs with
/// the selected tab's accent bar, markers, close buttons on the selected
/// and the hovered tab, the new-tab and profile buttons and, for a drawn
/// caption, the window buttons. An unfocused window draws its caption text
/// at 60% alpha. `transparent_bar` leaves the background out (Windows
/// backdrop, spec section 16).
pub fn strip_items(
    model: &ChromeModel,
    layout: &StripLayout,
    colors: &ChromeColors,
    state: &ChromeState,
    scale: f32,
    transparent_bar: bool,
) -> Vec<ChromeItem> {
    use metrics::*;
    let mut out = Vec::new();
    if layout.height() == 0 {
        return out;
    }
    let alpha = if model.focused { 1.0 } else { 0.6 };
    if !transparent_bar {
        out.push(solid(layout.strip, colors.bar));
    }
    let pad = px(TAB_PADDING, scale);
    let marker = px(MARKER_WIDTH, scale);
    let active_id = model.tabs.get(model.active).map(|t| t.id);
    let plain = |id: TabId| {
        Some(id) != active_id
            && !matches!(
                state.hover,
                Some(ChromeHit::Tab(t) | ChromeHit::TabClose(t)) if t == id
            )
    };
    for (n, (id, r, close)) in layout.tabs.iter().enumerate() {
        let Some(tab) = model.tabs.iter().find(|t| t.id == *id) else {
            continue;
        };
        let active = Some(*id) == active_id;
        let hovered = matches!(
            state.hover,
            Some(ChromeHit::Tab(t) | ChromeHit::TabClose(t)) if t == *id
        );
        // Two plain tabs side by side: a short separator between them,
        // half the tab's height, in the divider colour (our choice).
        if let Some((next, _, _)) = layout.tabs.get(n + 1)
            && plain(*id)
            && plain(*next)
        {
            let w = px(1, scale).max(1);
            let h = r[3] / 2;
            out.push(solid(
                [(r[0] + r[2]).saturating_sub(w), r[1] + (r[3] - h) / 2, w, h],
                colors.divider,
            ));
        }
        if active {
            out.push(solid(*r, colors.active_bg));
            out.push(solid(
                [r[0], r[1], r[2], px(ACCENT_BAR, scale)],
                colors.accent,
            ));
        } else if hovered {
            out.push(solid(*r, colors.hover));
        }
        let fg = dim(
            if active {
                colors.active_fg
            } else {
                colors.inactive_fg
            },
            alpha,
        );
        let mut text_x = r[0] + pad;
        for (on, icon) in [
            (tab.bell, ChromeIcon::Bell),
            (tab.activity, ChromeIcon::Activity),
        ] {
            if on {
                out.push(ChromeItem::Icon {
                    icon,
                    rect: icon_box(rectf([text_x, r[1], marker, r[3]]), scale),
                    color: if icon == ChromeIcon::Bell {
                        dim(colors.accent, alpha)
                    } else {
                        fg
                    },
                });
                text_x += marker;
            }
        }
        let show_close = active || hovered;
        let text_end = if show_close {
            close[0].saturating_sub(pad / 2)
        } else {
            (r[0] + r[2]).saturating_sub(pad)
        };
        out.push(ChromeItem::Text(ChromeText {
            text: tab_label(tab),
            rect: rectf([text_x, r[1], text_end.saturating_sub(text_x), r[3]]),
            color: fg,
            align: TextAlign::Start,
            bold: active,
        }));
        if show_close {
            if state.hover == Some(ChromeHit::TabClose(*id)) {
                out.push(solid(*close, colors.hover));
            }
            out.push(ChromeItem::Icon {
                icon: ChromeIcon::Close,
                rect: icon_box(rectf(*close), scale),
                color: fg,
            });
        }
        if let Some(p) = tab.progress {
            let bar = px(PROGRESS_BAR, scale).min(r[3]);
            let (pct, color, a) = match p {
                TabProgress::Normal(v) => (v, colors.accent, 1.0),
                TabProgress::Error(v) => (v.max(1), colors.error, 1.0),
                TabProgress::Paused(v) => (v.max(1), colors.inactive_fg, 1.0),
                TabProgress::Indeterminate => (100, colors.accent, 0.5),
            };
            let w = (u64::from(r[2]) * u64::from(pct.min(100)) / 100) as u32;
            out.push(solid([r[0], r[1] + r[3] - bar, w, bar], dim(color, a)));
        }
    }
    let fg = dim(colors.active_fg, alpha);
    let mut button = |hit: ChromeHit, r: Rect, hover: [u8; 4], icon: ChromeIcon| {
        if state.hover == Some(hit) || state.pressed == Some(hit) {
            out.push(solid(r, hover));
        }
        out.push(ChromeItem::Icon {
            icon,
            rect: icon_box(rectf(r), scale),
            color: fg,
        });
    };
    button(
        ChromeHit::NewTab,
        layout.new_tab,
        colors.hover,
        ChromeIcon::Add,
    );
    button(
        ChromeHit::ProfileMenu,
        layout.profile_menu,
        colors.hover,
        ChromeIcon::ChevronDown,
    );
    for (b, r) in &layout.buttons {
        let (hover, icon) = match b {
            CaptionButton::Minimize => (colors.hover, ChromeIcon::Minimize),
            CaptionButton::Maximize if model.maximized => (colors.hover, ChromeIcon::Restore),
            CaptionButton::Maximize => (colors.hover, ChromeIcon::Maximize),
            CaptionButton::Close => (colors.close_hover, ChromeIcon::Close),
        };
        button(ChromeHit::Caption(*b), *r, hover, icon);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(id: u64, title: &str) -> TabChrome {
        TabChrome {
            id: TabId(id),
            title: title.into(),
            bell: false,
            activity: false,
            progress: None,
            panes: 1,
            zoomed: false,
        }
    }

    fn model(n: u64, caption: CaptionMode) -> ChromeModel {
        ChromeModel {
            tabs: (1..=n).map(|i| tab(i, "sh")).collect(),
            active: 0,
            visible: true,
            caption,
            maximized: false,
            focused: true,
        }
    }

    /// Titles are measured at 10 px per character at scale 1.
    fn measure(scale: f32) -> impl Fn(&str) -> u32 {
        move |s: &str| (s.chars().count() as f32 * 10.0 * scale).round() as u32
    }

    fn mid(r: Rect) -> (f64, f64) {
        (
            f64::from(r[0]) + f64::from(r[2]) / 2.0,
            f64::from(r[1]) + f64::from(r[3]) / 2.0,
        )
    }

    #[test]
    fn hidden_strip_is_empty_and_hits_client() {
        let mut m = model(1, CaptionMode::System);
        m.visible = false;
        let l = StripLayout::compute(&m, 800, 1.0, &measure(1.0));
        assert_eq!(l.height(), 0);
        assert_eq!(l.hit(10.0, 0.0), ChromeHit::Client);
        let colors = ChromeColors::from_config(&Colors::default());
        assert!(strip_items(&m, &l, &colors, &ChromeState::default(), 1.0, false).is_empty());
    }

    /// Strip table at scales 1, 1.25 and 2 (spec section 21).
    #[test]
    fn system_strip_layout_at_three_scales() {
        // (scale, strip height, minimum tab width)
        for (scale, height, min_w) in [(1.0f32, 30u32, 64u32), (1.25, 38, 80), (2.0, 60, 128)] {
            let m = model(2, CaptionMode::System);
            let l = StripLayout::compute(&m, 1000, scale, &measure(scale));
            assert_eq!(l.height(), height, "scale {scale}");
            assert!(l.buttons.is_empty());
            assert_eq!(l.resize_band, 0);
            // "sh" plus three paddings and the close button.
            let natural = (20.0 * scale).round() as u32 + 3 * px(10, scale) + px(16, scale);
            let w = natural.max(min_w);
            assert_eq!(l.tabs[0].1, [0, 0, w, height], "scale {scale}");
            assert_eq!(l.tabs[1].1[0], w);
            assert_eq!(l.new_tab[0], 2 * w);
            assert_eq!(l.profile_menu[0], 2 * w + px(32, scale));
            let (x, y) = mid(l.tabs[1].1);
            assert_eq!(l.hit(x - 10.0, y), ChromeHit::Tab(TabId(2)));
            let (x, y) = mid(l.tabs[1].2);
            assert_eq!(l.hit(x, y), ChromeHit::TabClose(TabId(2)));
            let (x, y) = mid(l.new_tab);
            assert_eq!(l.hit(x, y), ChromeHit::NewTab);
            let (x, y) = mid(l.profile_menu);
            assert_eq!(l.hit(x, y), ChromeHit::ProfileMenu);
            assert_eq!(l.hit(999.0, 1.0), ChromeHit::Drag);
            assert_eq!(
                l.hit(10.0, f64::from(height)),
                ChromeHit::Client,
                "below the strip"
            );
        }
    }

    #[test]
    fn drawn_caption_buttons_band_and_margin() {
        for scale in [1.0f32, 1.25, 2.0] {
            let m = model(1, CaptionMode::Drawn);
            let l = StripLayout::compute(&m, 1200, scale, &measure(scale));
            let h = px(36, scale);
            let bw = px(46, scale);
            assert_eq!(l.height(), h);
            assert_eq!(
                l.buttons,
                [
                    (CaptionButton::Minimize, [1200 - 3 * bw, 0, bw, h]),
                    (CaptionButton::Maximize, [1200 - 2 * bw, 0, bw, h]),
                    (CaptionButton::Close, [1200 - bw, 0, bw, h]),
                ]
            );
            assert_eq!(l.tabs[0].1[1], px(6, scale));
            let band = px(4, scale);
            assert_eq!(l.resize_band, band);
            assert_eq!(l.hit(2.0, 1.0), ChromeHit::Resize(Edge::TopLeft));
            assert_eq!(l.hit(600.0, 1.0), ChromeHit::Resize(Edge::Top));
            assert_eq!(l.hit(1199.0, 1.0), ChromeHit::Resize(Edge::TopRight));
            let y = f64::from(band) + 0.5;
            let b = |i: u32| f64::from(1200 - i * bw) + 1.0;
            assert_eq!(l.hit(b(1), y), ChromeHit::Caption(CaptionButton::Close));
            assert_eq!(l.hit(b(2), y), ChromeHit::Caption(CaptionButton::Maximize));
            assert_eq!(l.hit(b(3), y), ChromeHit::Caption(CaptionButton::Minimize));
            assert_eq!(l.hit(5.0, y), ChromeHit::Drag, "the margin above the tabs");
            assert_eq!(l.hit(b(3) - 3.0, f64::from(h) - 2.0), ChromeHit::Drag);
            let mut m = m;
            m.maximized = true;
            let l = StripLayout::compute(&m, 1200, scale, &measure(scale));
            assert_eq!(l.resize_band, 0, "no resize band when maximised");
            assert_eq!(l.hit(600.0, 1.0), ChromeHit::Drag);
        }
    }

    #[test]
    fn crowded_tabs_shrink_equally_then_show_the_active_run() {
        let avail = 600 - 32 - 20;
        let mut m = model(5, CaptionMode::System);
        for t in &mut m.tabs {
            t.title = "a much longer title than fits here".into();
        }
        let l = StripLayout::compute(&m, 600, 1.0, &measure(1.0));
        assert_eq!(l.tabs.len(), 5);
        assert!(l.tabs.iter().all(|(_, r, _)| r[2] == avail / 5), "{l:?}");
        let mut m = model(20, CaptionMode::System);
        m.active = 15;
        let l = StripLayout::compute(&m, 600, 1.0, &measure(1.0));
        assert_eq!(l.tabs.len(), (avail / 64) as usize);
        assert_eq!(l.tabs.last().unwrap().0, TabId(16));
        assert!(l.tabs.iter().all(|(_, r, _)| r[2] == 64));
        let mut m = model(1, CaptionMode::System);
        m.tabs[0].title = "x".repeat(100);
        let l = StripLayout::compute(&m, 2000, 1.0, &measure(1.0));
        assert_eq!(l.tabs[0].1[2], 240, "capped");
        assert_eq!(l.tab_at_x(10.0), Some(TabId(1)));
        assert_eq!(l.tab_at_x(300.0), None);
    }

    /// Every icon of the strip gets the same box, about the text's cap
    /// height, centred in its button; hover backgrounds fill the button
    /// (spec 4.3; the caption glyphs were as tall as the strip).
    #[test]
    fn icons_share_one_box_centred_in_their_buttons_at_four_scales() {
        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            let mut m = model(2, CaptionMode::Drawn);
            m.tabs[1].bell = true;
            let l = StripLayout::compute(&m, 1200, scale, &measure(scale));
            let colors = ChromeColors::from_config(&Colors::default());
            let state = ChromeState {
                hover: Some(ChromeHit::Caption(CaptionButton::Maximize)),
                pressed: None,
            };
            let items = strip_items(&m, &l, &colors, &state, scale, false);
            let side = px(metrics::ICON, scale) as f32;
            let icons: Vec<[f32; 4]> = items
                .iter()
                .filter_map(|i| match i {
                    ChromeItem::Icon { rect, .. } => Some(*rect),
                    _ => None,
                })
                .collect();
            assert_eq!(icons.len(), 7, "close, bell, add, chevron, 3 buttons");
            for r in &icons {
                assert_eq!((r[2], r[3]), (side, side), "scale {scale}: {r:?}");
            }
            // The caption buttons: equal widths, glyph centred (to the
            // pixel) in each, hover filling the button.
            let widths: Vec<u32> = l.buttons.iter().map(|(_, r)| r[2]).collect();
            assert!(widths.iter().all(|w| *w == widths[0]), "{widths:?}");
            for ((_, b), g) in l.buttons.iter().zip(&icons[4..]) {
                let b = rectf(*b);
                let (cx, cy) = (b[0] + b[2] / 2.0, b[1] + b[3] / 2.0);
                assert!((g[0] + side / 2.0 - cx).abs() <= 0.5, "scale {scale}");
                assert!((g[1] + side / 2.0 - cy).abs() <= 0.5, "scale {scale}");
            }
            assert!(items.contains(&solid(l.buttons[1].1, colors.hover)));
            // Never larger than the strip's text cell would allow.
            assert!(side < px(STRIP_TEXT_GUARD, scale) as f32);
        }
    }

    /// Plain (inactive, not hovered) neighbours get a separator; the
    /// selected tab's edges do not.
    #[test]
    fn separators_between_plain_tabs_only() {
        let mut m = model(4, CaptionMode::System);
        m.active = 2;
        let l = StripLayout::compute(&m, 1000, 1.0, &measure(1.0));
        let colors = ChromeColors::from_config(&Colors::default());
        let items = strip_items(&m, &l, &colors, &ChromeState::default(), 1.0, false);
        let seps: Vec<f32> = items
            .iter()
            .filter_map(|i| match i {
                ChromeItem::Rect { rect, color, .. }
                    if *color == colors.divider && rect[2] == 1.0 =>
                {
                    Some(rect[0] + 1.0)
                }
                _ => None,
            })
            .collect();
        let end = |i: usize| (l.tabs[i].1[0] + l.tabs[i].1[2]) as f32;
        assert_eq!(seps, [end(0)], "between tabs 1 and 2 only");
    }

    /// Icons stay well below the 30 px strip (half of it, logical).
    const STRIP_TEXT_GUARD: u16 = 15;

    #[test]
    fn items_mark_active_tab_markers_and_hover() {
        let mut m = model(2, CaptionMode::Drawn);
        m.tabs[1].bell = true;
        m.tabs[1].activity = true;
        m.tabs[1].progress = Some(TabProgress::Normal(50));
        m.tabs[0].panes = 2;
        m.tabs[0].zoomed = true;
        m.focused = false;
        let l = StripLayout::compute(&m, 1000, 1.0, &measure(1.0));
        let colors = ChromeColors::from_config(&Colors::default());
        let state = ChromeState {
            hover: Some(ChromeHit::Caption(CaptionButton::Close)),
            pressed: None,
        };
        let items = strip_items(&m, &l, &colors, &state, 1.0, false);
        let icons: Vec<ChromeIcon> = items
            .iter()
            .filter_map(|i| match i {
                ChromeItem::Icon { icon, .. } => Some(*icon),
                _ => None,
            })
            .collect();
        assert_eq!(
            icons,
            [
                ChromeIcon::Close, // the selected tab's close button
                ChromeIcon::Bell,
                ChromeIcon::Activity,
                ChromeIcon::Add,
                ChromeIcon::ChevronDown,
                ChromeIcon::Minimize,
                ChromeIcon::Maximize,
                ChromeIcon::Close,
            ]
        );
        let text = items
            .iter()
            .find_map(|i| match i {
                ChromeItem::Text(t) => Some(t),
                _ => None,
            })
            .unwrap();
        assert_eq!(text.text, "sh [2] (zoomed)");
        assert_eq!(text.color[3], 153, "unfocused: 60% alpha");
        assert!(items.contains(&solid(l.buttons[2].1, colors.close_hover)));
        let t0 = l.tabs[0].1;
        assert!(items.contains(&solid([t0[0], t0[1], t0[2], 2], colors.accent)));
        let r = l.tabs[1].1;
        assert!(items.contains(&solid([r[0], r[1] + r[3] - 2, r[2] / 2, 2], colors.accent)));
        let items = strip_items(&m, &l, &colors, &state, 1.0, true);
        assert!(!items.contains(&solid(l.strip, colors.bar)));
    }
}
