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
//! **Skeleton status.** Types fixed; [`StripLayout::compute`] and
//! [`StripLayout::hit`] return empty results until work package WP-C.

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
    /// Each tab, its close button.
    pub tabs: Vec<(TabId, Rect, Rect)>,
    /// New-tab button.
    pub new_tab: Rect,
    /// Profile menu button.
    pub profile_menu: Rect,
    /// Caption buttons (drawn caption only).
    pub buttons: Vec<(CaptionButton, Rect)>,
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
}

impl StripLayout {
    /// Lays out `model` across a surface `width` physical pixels wide at
    /// `scale`; `text_width` measures a title (renderer
    /// `chrome_text_width`).
    ///
    /// Skeleton: an empty layout (no strip).
    pub fn compute(
        model: &ChromeModel,
        width: u32,
        scale: f32,
        text_width: &dyn Fn(&str) -> u32,
    ) -> Self {
        let _ = (model, width, scale, text_width);
        Self::default()
    }

    /// Height of the strip; content starts below it.
    pub fn height(&self) -> u32 {
        self.strip[3]
    }

    /// What is at `(x, y)`.
    ///
    /// Skeleton: always [`ChromeHit::Client`].
    pub fn hit(&self, x: f64, y: f64) -> ChromeHit {
        let _ = (x, y);
        ChromeHit::Client
    }
}
