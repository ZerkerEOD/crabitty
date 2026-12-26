//! The window chrome contract between core, renderer and shells
//! (`docs/specs/daily-driver.md` section 4; ADR 0126).
//!
//! Tabs and, where the platform has no title bar of its own, the caption
//! are drawn by the renderer on both platforms. The core owns the model
//! ([`ChromeModel`]), lays the strip out ([`StripLayout`]), turns it into
//! [`ChromeItem`](crabitty_render::ChromeItem)s and handles clicks on it.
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
//! right, the tabs (each as wide as its title, at least room for
//! [`metrics::TAB_MIN_CHARS`] characters of the chrome font and at most
//! [`metrics::TAB_MAX_WIDTH`]; when crowded they shrink equally down to
//! [`metrics::TAB_MIN_WIDTH`], and when even that does not fit, the run of
//! tabs ending at the selected one is shown; a title that does not fit is
//! cut in the middle, and the pointer over a tab shows its full title), the
//! new-tab button, the profile drop-down,
//! a drag area, the plugins' status segments, the high-risk capability
//! indicator, then (drawn caption only) minimise, maximise and close. A
//! drawn caption that is not maximised has a 4 px resize band along its
//! top edge.
//!
//! **Status segments** (`docs/specs/plugins.md` 6.6; daily-driver spec 20:
//! "`ChromeModel` can gain status segments"): short plain-text items a
//! plugin sets, right-aligned before the indicator. When space runs out
//! they give way in priority order (lowest first; equal priorities keep
//! model order), each is at most [`metrics::STATUS_MAX_WIDTH`] wide, and
//! together they take at most two fifths of the strip, or what the tabs
//! cannot use even if each were as wide as a tab gets, when that is more
//! (few tabs in a wide window), and never the room of the first two tabs
//! at their minimum width (our choice). That spare room depends on how many
//! tabs there are, not on their titles, so a title that changes moves no
//! segment. A segment that has room at its whole width gets it before any
//! lower one; one that would not fit is narrowed to what is left, its text
//! cut ([`pill_label`]), down to its icon and
//! [`metrics::PILL_MIN_CHARS`] characters
//! ([`metrics::BARE_PILL_MIN_CHARS`] without an icon), and hidden only
//! when not even that fits. A click runs the segment's action. A segment with an action
//! sits on a faint rounded background derived from the strip's colours,
//! with a little space on each side, so it reads as a button; one without
//! is bare text. The pointer over a segment shows the tooltip its plugin
//! sent, if any, and always the whole text of one that was cut.
//!
//! The window's own label (a session window's chip, a plain window's
//! name; [`StatusWidth::Chip`]) is not a plugin segment: it is placed
//! first, may be up to [`metrics::CHIP_MAX_WIDTH`] wide, and gets
//! narrower instead of being hidden, its name cut in the middle so the
//! host and the state after it stay readable.
//!
//! **Calm pills** (`docs/specs/daily-driver.md` 4.3; [`crate::calm`]): a
//! pill may carry a minimum width ([`StatusChrome::min_width`], the room
//! the window remembers it had). The layout gives that room only after
//! every pill that shows has its own and only within the budget: the
//! memory never hides or narrows a pill, never narrows the label and never
//! passes a pill's limit. What a pill needs is measured from its whole
//! text ([`pill_width`]), so a narrowed one is remembered at its whole
//! width; while narrowed it is given no remembered room. The text sits at the pill's start, the spare room at its
//! end.
//!
//! **Icons** (`tabs.status_pills`): a pill may start with a procedural
//! icon ([`PillIcon`]), drawn [`metrics::PILL_ICON`] logical pixels square
//! in a colour of its own ([`IconColor`]), with a second shape over it in
//! another colour where it has one (the robot's visor), and the robot
//! in a warning or error pill carries a small dot in the error colour
//! ([`PillIcon::badge`]). Every icon colour is raised to a contrast of
//! [`ICON_CONTRAST`] against what is behind the pill; text colours are
//! not changed. A pill with an icon and no
//! text is square-ish: the same padding on both sides of the icon. A
//! plugin names an icon from a fixed list ([`status_icon`] maps it), never
//! a picture.
//!
//! **The indicator** (plugins spec 2.5, 7.2): while a plugin uses
//! `scrollback.read`, `terminal.commands`, `terminal.record` or `pty.write`
//! (a bundled plugin using one its manifest declares does not light it;
//! the plugin host decides), the strip shows an eye and what the plugin
//! is doing ("Audit Log is reading commands";
//! [`crate::plugin_ui::indicator_label`]) on a filled red label in
//! fixed colours (no theme, plugin theme included, can change them), at
//! the right end next to the caption buttons, drawn after everything else
//! in the strip. It always gets its room first. A plugin segment can show
//! only an icon of the fixed list (never the eye), and its only
//! background is the faint one the strip's own colours give a clickable
//! segment, so a segment cannot look like it. The pointer over it names
//! each plugin and what it is doing.
//! When the strip is hidden the window draws the same label floating in
//! the top-right corner, last in the overlay layer
//! ([`floating_indicator`]).
//!
//! **The status bar** (`[status_bar] show`): one row of
//! [`metrics::BAR_HEIGHT`] under the strip or along the window's bottom
//! edge, with the line [`crate::status_bar::render`] makes for it laid out
//! by [`BarLayout`] and drawn by [`bar_items`] in the strip's colours.

use crabitty_config::model::Colors;
use crabitty_render::{ChromeIcon, ChromeItem, ChromeText, RectKind, TextAlign};

use crate::calm::PillKey;
use crate::layout::{Rect, TabId};
use crate::plugins::{StatusIcon, Tone};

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
    /// A plugin's view, not a terminal tab: drawn with the magnifier
    /// before its title.
    pub view: bool,
}

/// A status pill as the strip shows it: the window's label and marks, or
/// a plugin's segment (already sanitised by
/// [`crate::plugin_ui::StatusBoard`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusChrome {
    /// One line of plain text; empty for a pill that shows its icon alone.
    pub text: String,
    /// Colour of the text.
    pub tone: Tone,
    /// A procedural icon before the text: the core's own for its pills, or
    /// one of the fixed list a plugin named ([`status_icon`]).
    /// [`ChromeIcon::Eye`] is never drawn in a segment.
    pub icon: Option<PillIcon>,
    /// Which end of the status area.
    pub right: bool,
    /// Higher stays longer when space runs out.
    pub priority: i16,
    /// Has an action (hover feedback).
    pub clickable: bool,
    /// How wide it may get and how it gives way.
    pub width: StatusWidth,
    /// Which pill it is, for the room the window remembers
    /// ([`crate::calm::SlotMemory`]); `None` keeps no memory.
    pub key: Option<PillKey>,
    /// The room it keeps, physical pixels (0: none): the layout gives it
    /// up to this much where the budget has room ([`crate::calm`]).
    pub min_width: u32,
}

/// The colour an icon in a pill is drawn in: a role of the strip's
/// colours, raised to [`ICON_CONTRAST`] against what is behind the pill.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum IconColor {
    /// The pill's text colour (its tone's).
    #[default]
    Text,
    /// The success colour ([`ChromeColors::success`]).
    Success,
    /// The warning colour.
    Warning,
    /// The error colour.
    Error,
    /// The theme's accent (its red).
    Accent,
}

/// An icon in a pill: a shape, its colour, and a second shape drawn over
/// it in the same box in another colour (two layers make two colours).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PillIcon {
    /// The shape.
    pub icon: ChromeIcon,
    /// Its colour.
    pub color: IconColor,
    /// A second shape over it, and its colour.
    pub over: Option<(ChromeIcon, IconColor)>,
}

impl PillIcon {
    /// `icon` in the pill's text colour, alone.
    #[must_use]
    pub const fn plain(icon: ChromeIcon) -> Self {
        Self {
            icon,
            color: IconColor::Text,
            over: None,
        }
    }

    /// `icon` in `color`, alone.
    #[must_use]
    pub const fn colored(icon: ChromeIcon, color: IconColor) -> Self {
        Self {
            icon,
            color,
            over: None,
        }
    }

    /// The colour of the small dot ([`ChromeIcon::Badge`]) this icon
    /// carries in a pill of `tone`, if it carries one: the robot in a
    /// warning or error pill (an agent waits for the person) has a dot in
    /// the error colour on its corner. No other icon has one: an amber
    /// shield or triangle already says what it has to.
    #[must_use]
    pub const fn badge(&self, tone: Tone) -> Option<IconColor> {
        match (self.icon, tone) {
            (ChromeIcon::Robot, Tone::Warning | Tone::Error) => Some(IconColor::Error),
            _ => None,
        }
    }
}

/// The icon a plugin's item shows for the icon its plugin named: the one
/// place the plugin's list meets the renderer's shapes. The robot is two
/// layers: its helmet in the pill's colour, its visor in the accent.
#[must_use]
pub const fn status_icon(icon: StatusIcon) -> PillIcon {
    let shape = match icon {
        StatusIcon::Check => ChromeIcon::Check,
        StatusIcon::Cross => ChromeIcon::Cross,
        StatusIcon::Robot => {
            return PillIcon {
                icon: ChromeIcon::Robot,
                color: IconColor::Text,
                over: Some((ChromeIcon::RobotEyes, IconColor::Accent)),
            };
        }
        StatusIcon::Shield => ChromeIcon::Shield,
        StatusIcon::Record => ChromeIcon::Record,
        StatusIcon::Plug => ChromeIcon::Plug,
        StatusIcon::People => ChromeIcon::People,
        StatusIcon::Lock => ChromeIcon::Lock,
        StatusIcon::Alert => ChromeIcon::Alert,
        StatusIcon::Bell => ChromeIcon::Bell,
        StatusIcon::Search => ChromeIcon::Search,
        StatusIcon::Branch => ChromeIcon::Branch,
    };
    PillIcon::plain(shape)
}

/// The contrast every icon colour in a pill is raised to against what is
/// behind the pill (text colours are not changed by it).
pub const ICON_CONTRAST: f32 = 3.0;

/// How wide a status segment may get and what happens to it when the strip
/// is short.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum StatusWidth {
    /// A plugin's segment or one of the window's marks: at most
    /// [`metrics::STATUS_MAX_WIDTH`], placed by priority; narrowed when
    /// its whole width has no room, and hidden when its floor has none.
    #[default]
    Plugin,
    /// The window's own label (a session window's chip, a plain window's
    /// name): at most [`metrics::CHIP_MAX_WIDTH`], placed before every
    /// other segment, and made narrower rather than hidden. Its text starts
    /// with a name of `name` characters; when the label has to be cut, the
    /// name is cut in its middle so that what follows it (the host and the
    /// state) stays readable.
    Chip {
        /// Characters of the name at the start of the text.
        name: usize,
    },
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
    /// Plugin status segments, in display order.
    pub status: Vec<StatusChrome>,
    /// The high-risk capability indicator's label, while one is in use.
    pub indicator: Option<String>,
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
    /// A plugin status segment (index into [`ChromeModel::status`]).
    Status(usize),
    /// The high-risk capability indicator.
    Indicator,
    /// A segment of the status bar (`[status_bar]`), by its place in
    /// [`BarLine::segments`](crate::status_bar::BarLine::segments). The
    /// bar's free room is [`ChromeHit::Client`].
    Bar(usize),
}

/// Strip geometry for one window, in physical pixels.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StripLayout {
    /// The whole strip; content starts below it.
    pub strip: Rect,
    /// Each shown tab, its close button.
    pub tabs: Vec<(TabId, Rect, Rect)>,
    /// The title each shown tab draws, cut to its room (same order as
    /// [`tabs`](Self::tabs)).
    pub labels: Vec<String>,
    /// Width of each shown tab's pane-count badge with the gap before it,
    /// 0 without one (same order as [`tabs`](Self::tabs)).
    pub badges: Vec<u32>,
    /// New-tab button.
    pub new_tab: Rect,
    /// Profile menu button.
    pub profile_menu: Rect,
    /// Caption buttons (drawn caption only).
    pub buttons: Vec<(CaptionButton, Rect)>,
    /// Shown status segments: index into [`ChromeModel::status`], box.
    pub status: Vec<(usize, Rect)>,
    /// The text each shown status segment draws (same order as
    /// [`status`](Self::status)): its text, already cut to its room
    /// ([`chip_label`], [`pill_label`]).
    pub status_labels: Vec<String>,
    /// The indicator's box, when it shows.
    pub indicator: Option<Rect>,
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
    /// The narrowest a crowded tab gets before tabs are hidden.
    pub const TAB_MIN_WIDTH: u16 = 64;
    /// A tab with room to spare is at least this many characters of the
    /// chrome font wide, plus its paddings and close button, so a short
    /// title such as `~` is not a sliver.
    pub const TAB_MIN_CHARS: usize = 14;
    /// The widest a tab gets (at least the [`TAB_MIN_CHARS`] width).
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
    /// Horizontal padding inside the pane-count badge.
    pub const BADGE_PADDING: u16 = 4;
    /// Space between a tab's title and its pane-count badge.
    pub const BADGE_GAP: u16 = 6;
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
    /// Width of the mark where a dragged tab would land.
    pub const DROP_MARK: u16 = 2;
    /// Horizontal padding inside a status segment and the indicator.
    pub const STATUS_PADDING: u16 = 8;
    /// Widest status segment.
    pub const STATUS_MAX_WIDTH: u16 = 180;
    /// Widest window label ([`super::StatusWidth::Chip`]): room for a
    /// session name, its host and its state in the default font.
    pub const CHIP_MAX_WIDTH: u16 = 320;
    /// Characters of the chrome font a window label keeps at the least
    /// when the strip is short, besides its paddings.
    pub const CHIP_MIN_CHARS: usize = 4;
    /// Characters of the chrome font a narrowed segment with an icon keeps
    /// at the least, the `…` among them.
    pub const PILL_MIN_CHARS: usize = 4;
    /// The same for a segment without an icon, whose text is all it has.
    pub const BARE_PILL_MIN_CHARS: usize = 6;
    /// Space a clickable status segment keeps around its background, split
    /// between its two sides, so two of them side by side read as two
    /// buttons.
    pub const STATUS_GAP: u16 = 6;
    /// Corner radius of a clickable status segment's background.
    pub const STATUS_RADIUS: u16 = 3;
    /// Widest indicator (it is never narrower than its icon): room for a
    /// label such as "Audit Log is reading commands" in the default font,
    /// with some to spare for a longer name.
    pub const INDICATOR_MAX_WIDTH: u16 = 360;
    /// Vertical inset of the indicator's label inside the strip.
    pub const INDICATOR_INSET: u16 = 4;
    /// Height of the floating indicator when the strip is hidden.
    pub const FLOATING_INDICATOR_HEIGHT: u16 = 22;
    /// The box every procedural icon is drawn in (caption buttons, tab
    /// close, new tab, chevron, markers, search bar and palette): about the
    /// cap height of the default 11 pt text, as Windows 11 draws its
    /// 10 px caption glyphs (our choice). Strokes are one logical pixel.
    pub const ICON: u16 = 10;
    /// The box of an icon in a status pill and in the status bar row.
    pub const PILL_ICON: u16 = 12;
    /// Height of the status bar (`[status_bar] show`), one line of the
    /// chrome font with a little room above and below it.
    pub const BAR_HEIGHT: u16 = 22;
    /// Space between the status bar's ends and its first and last
    /// segment.
    pub const BAR_PADDING: u16 = 8;
}

/// Height of the status bar in physical pixels: [`metrics::BAR_HEIGHT`]
/// while `show` puts it at the top or the bottom, 0 when it is off. The
/// bar stays in full screen.
pub fn bar_height(show: crabitty_config::status_bar::BarShow, scale: f32) -> u32 {
    match show {
        crabitty_config::status_bar::BarShow::Off => 0,
        _ => px(metrics::BAR_HEIGHT, scale),
    }
}

/// Height of the strip in physical pixels for a window of `tabs` tabs:
/// a drawn caption shows it always (outside full screen), otherwise
/// `tabs.show` decides (spec 4.2). 0 when hidden.
pub fn strip_height(
    show: crabitty_config::model::TabBarMode,
    caption: CaptionMode,
    fullscreen: bool,
    tabs: usize,
    scale: f32,
) -> u32 {
    use crabitty_config::model::TabBarMode;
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
    icon_box_of(area, px(metrics::ICON, scale))
}

/// The box of a pill's icon: [`metrics::PILL_ICON`] logical pixels (never
/// more than `area`), centred in `area`.
pub fn pill_icon_box(area: [f32; 4], scale: f32) -> [f32; 4] {
    icon_box_of(area, px(metrics::PILL_ICON, scale))
}

fn icon_box_of(area: [f32; 4], side: u32) -> [f32; 4] {
    let [x, y, w, h] = area;
    let side = (side as f32).min(w).min(h).max(0.0);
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

/// The space a clickable segment keeps on each side of its background
/// (0 for plain text).
fn segment_margin(s: &StatusChrome, scale: f32) -> u32 {
    if s.clickable {
        px(metrics::STATUS_GAP, scale) / 2
    } else {
        0
    }
}

/// The room of a pill's icon and the gap between it and the text: the
/// icon's side, and half a padding when text follows.
fn icon_room(has_text: bool, scale: f32) -> u32 {
    let gap = if has_text {
        px(metrics::STATUS_PADDING, scale) / 2
    } else {
        0
    };
    px(metrics::PILL_ICON, scale) + gap
}

/// Everything in a status segment but its text: paddings, its icon and
/// the space around a clickable one's background. A pill with an icon
/// and no text has the same padding on both sides of its icon.
fn segment_extras(s: &StatusChrome, scale: f32) -> u32 {
    let pad = px(metrics::STATUS_PADDING, scale);
    let icon = if s.icon.is_some() {
        icon_room(!s.text.is_empty(), scale)
    } else {
        0
    };
    2 * pad + 2 * segment_margin(s, scale) + icon
}

/// The widest a pill of its kind gets.
fn segment_cap(s: &StatusChrome, scale: f32) -> u32 {
    px(
        match s.width {
            StatusWidth::Plugin => metrics::STATUS_MAX_WIDTH,
            StatusWidth::Chip { .. } => metrics::CHIP_MAX_WIDTH,
        },
        scale,
    )
}

/// A status segment's width: padding, its icon, its text, the space
/// around a clickable one's background, capped by its kind's limit.
fn segment_width(s: &StatusChrome, scale: f32, text_width: &dyn Fn(&str) -> u32) -> u32 {
    let text = if s.text.is_empty() {
        0
    } else {
        text_width(&s.text)
    };
    (segment_extras(s, scale) + text).min(segment_cap(s, scale))
}

/// The width a pill's content needs, as the layout gives it when the strip
/// has room and no memory widens it: what the window's slot memory
/// ([`crate::calm::SlotMemory`]) is told.
pub fn pill_width(s: &StatusChrome, scale: f32, text_width: &dyn Fn(&str) -> u32) -> u32 {
    segment_width(s, scale, text_width)
}

/// The narrowest a window label gets: its extras and
/// [`metrics::CHIP_MIN_CHARS`] characters.
fn chip_min_width(s: &StatusChrome, scale: f32, text_width: &dyn Fn(&str) -> u32) -> u32 {
    segment_extras(s, scale) + text_width(&"0".repeat(metrics::CHIP_MIN_CHARS))
}

/// The narrowest a plugin's segment or a mark gets before it is hidden.
fn pill_min_width(s: &StatusChrome, scale: f32, text_width: &dyn Fn(&str) -> u32) -> u32 {
    let chars = if s.icon.is_some() {
        metrics::PILL_MIN_CHARS
    } else {
        metrics::BARE_PILL_MIN_CHARS
    };
    segment_extras(s, scale) + text_width(&"0".repeat(chars))
}

/// A segment's text cut to `room`: whole when it fits; otherwise its first
/// word is cut in the middle with `…` and what follows it is kept whole (a
/// branch's name gives way before the counts after it). When that leaves
/// less than two characters of the word, the whole text is cut in the
/// middle, and a number that the cut went through is left out: part of a
/// count would be a wrong count.
pub fn pill_label(text: &str, room: u32, text_width: &dyn Fn(&str) -> u32) -> String {
    if text_width(text) <= room {
        return text.to_owned();
    }
    let Some(space) = text.find(' ') else {
        return elide_middle(text, room, text_width);
    };
    let (word, rest) = text.split_at(space);
    let cut = elide_middle(word, room.saturating_sub(text_width(rest)), text_width);
    if word.contains(char::is_alphabetic) && cut != word && cut.chars().count() >= 3 {
        return format!("{cut}{rest}");
    }
    let cut = elide_middle(text, room, text_width);
    let Some((head, tail)) = cut.split_once('\u{2026}') else {
        return cut;
    };
    // What the cut took away around what it left (a text with a `…` of its
    // own may not come apart this way; it stays as it was cut).
    let (Some(gone), Some(gone_back)) = (text.strip_prefix(head), text.strip_suffix(tail)) else {
        return cut;
    };
    let digit = |c: char| c.is_ascii_digit();
    let after = gone.chars().next();
    let before = gone_back.chars().next_back();
    let head = if after.is_some_and(digit) {
        head.trim_end_matches(digit)
    } else {
        head
    };
    let tail = if before.is_some_and(digit) {
        tail.trim_start_matches(digit)
    } else {
        tail
    };
    format!("{head}\u{2026}{tail}")
}

/// Whether a cut text still says something: two letters or digits.
fn says_something(label: &str) -> bool {
    label.chars().filter(|c| c.is_alphanumeric()).count() >= 2
}

/// A window label's text cut to `room`: whole when it fits; otherwise the
/// name (its first `name` characters) cut in the middle with `…`, and the
/// rest (host and state) kept whole. When even the rest does not fit, the
/// name is only `…` and the renderer cuts the end.
pub fn chip_label(text: &str, name: usize, room: u32, text_width: &dyn Fn(&str) -> u32) -> String {
    if text_width(text) <= room {
        return text.to_owned();
    }
    let split = text.char_indices().nth(name).map_or(text.len(), |(i, _)| i);
    let (head, tail) = text.split_at(split);
    let left = room.saturating_sub(text_width(tail));
    let cut = elide_middle(head, left, text_width);
    if cut.is_empty() && !head.is_empty() {
        return format!("\u{2026}{tail}");
    }
    format!("{cut}{tail}")
}

/// The indicator's width for `label`.
fn indicator_width(label: &str, scale: f32, text_width: &dyn Fn(&str) -> u32) -> u32 {
    let pad = px(metrics::STATUS_PADDING, scale);
    let icon = px(metrics::ICON, scale);
    (2 * pad + icon + pad / 2 + text_width(label))
        .min(px(metrics::INDICATOR_MAX_WIDTH, scale))
        .max(2 * pad + icon)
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
        let pad = px(TAB_PADDING, scale);
        let close = px(TAB_CLOSE, scale);
        let floor_w = px(TAB_MIN_WIDTH, scale);
        let min_w = text_width(&"0".repeat(TAB_MIN_CHARS))
            .saturating_add(3 * pad + close)
            .max(floor_w);
        let max_w = px(TAB_MAX_WIDTH, scale).max(min_w);
        let top_th = h - top;
        // The indicator first: it always shows (at least its icon).
        let indicator = model.indicator.as_deref().map(|label| {
            let w = indicator_width(label, scale, text_width).min(right / 2);
            let x = right - w;
            right = x;
            let inset = px(INDICATOR_INSET, scale).min(top_th / 4);
            [x, top + inset, w, top_th - 2 * inset]
        });
        // Then the status segments, by priority, within their budget.
        let tab_reserve = floor_w * (model.tabs.len().min(2) as u32);
        // What stays empty beside the tabs at their widest: a segment that
        // takes it takes nothing from a tab.
        let widest = max_w.saturating_mul(u32::try_from(model.tabs.len()).unwrap_or(u32::MAX));
        let spare = right.saturating_sub((drag + new_w + menu_w).saturating_add(widest));
        let budget = right
            .saturating_sub(drag + new_w + menu_w + tab_reserve)
            .min((width * 2 / 5).max(spare));
        let natural: Vec<u32> = model
            .status
            .iter()
            .map(|s| segment_width(s, scale, text_width))
            .collect();
        let mut widths = natural.clone();
        let mut shown = vec![false; model.status.len()];
        // The text of each narrowed segment.
        let mut cut: Vec<Option<String>> = vec![None; model.status.len()];
        let mut used = 0u32;
        // The window's label first: it shrinks to what is left of the
        // budget (never below its minimum, never past the strip's free
        // room) instead of being hidden.
        for (i, s) in model.status.iter().enumerate() {
            if let StatusWidth::Chip { .. } = s.width {
                let floor = chip_min_width(s, scale, text_width);
                let w = widths[i]
                    .min(budget.saturating_sub(used).max(floor))
                    .min(right.saturating_sub(used));
                widths[i] = w;
                used += w;
                shown[i] = w > 0;
            }
        }
        let mut order: Vec<usize> = (0..model.status.len())
            .filter(|i| model.status[*i].width == StatusWidth::Plugin)
            .collect();
        order.sort_by(|a, b| model.status[*b].priority.cmp(&model.status[*a].priority));
        for i in order {
            let left = budget.saturating_sub(used);
            if widths[i] <= left {
                used += widths[i];
                shown[i] = true;
                continue;
            }
            // No room for all of it: as much of its text as says something,
            // and exactly the width that takes.
            let s = &model.status[i];
            if s.text.is_empty() || left < pill_min_width(s, scale, text_width) {
                continue;
            }
            let extras = segment_extras(s, scale);
            let label = pill_label(&s.text, left - extras, text_width);
            if says_something(&label) {
                widths[i] = extras + text_width(&label);
                used += widths[i];
                shown[i] = true;
                cut[i] = Some(label);
            }
        }
        // The room the pills remember last (`crate::calm`), in the same
        // order (the label, then by priority), and only what the budget
        // has left once every shown pill has its own: the memory never
        // hides or narrows a pill, never narrows the label and never passes
        // a pill's limit.
        let mut extra: Vec<usize> = (0..model.status.len()).filter(|i| shown[*i]).collect();
        extra.sort_by_key(|i| {
            let s = &model.status[*i];
            (
                !matches!(s.width, StatusWidth::Chip { .. }),
                std::cmp::Reverse(s.priority),
            )
        });
        for i in extra {
            let s = &model.status[i];
            if widths[i] < natural[i] {
                // Narrowed to fit: no room to remember.
                continue;
            }
            let want = s.min_width.min(segment_cap(s, scale));
            let add = want
                .saturating_sub(widths[i])
                .min(budget.saturating_sub(used))
                .min(right.saturating_sub(used));
            widths[i] += add;
            used += add;
        }
        let mut status = Vec::new();
        let mut status_labels = Vec::new();
        let mut sx = right - used;
        for side in [false, true] {
            for (i, s) in model.status.iter().enumerate() {
                if shown[i] && s.right == side {
                    status.push((i, [sx, top, widths[i], top_th]));
                    let room = widths[i].saturating_sub(segment_extras(s, scale));
                    status_labels.push(match s.width {
                        StatusWidth::Plugin => cut[i]
                            .take()
                            .unwrap_or_else(|| pill_label(&s.text, room, text_width)),
                        StatusWidth::Chip { name } => chip_label(&s.text, name, room, text_width),
                    });
                    sx += widths[i];
                }
            }
        }
        right -= used;
        let avail = right.saturating_sub(drag + new_w + menu_w);
        let n = model.tabs.len();
        // Everything in a tab but its title.
        let extras = |t: &TabChrome| {
            3 * pad + close + badge_width(t, scale, text_width) + markers_width(t, scale)
        };
        let natural: Vec<u32> = model
            .tabs
            .iter()
            .map(|t| {
                text_width(&tab_label(t))
                    .saturating_add(extras(t))
                    .clamp(min_w, max_w)
            })
            .collect();
        let (widths, first): (Vec<u32>, usize) = if natural.iter().sum::<u32>() <= avail {
            (natural, 0)
        } else {
            let w = (avail / n.max(1) as u32).clamp(floor_w, max_w);
            let shown = ((avail / w).max(1) as usize).min(n);
            let active = model.active.min(n.saturating_sub(1));
            ((vec![w; shown]), (active + 1).saturating_sub(shown))
        };
        let th = h - top;
        let c = close.min(th);
        let mut x = 0u32;
        let mut tabs = Vec::with_capacity(widths.len());
        let mut labels = Vec::with_capacity(widths.len());
        let mut badges = Vec::with_capacity(widths.len());
        for (tab, w) in model.tabs[first..].iter().zip(&widths) {
            let close_rect = [(x + w).saturating_sub(pad + c), top + (th - c) / 2, c, c];
            tabs.push((tab.id, [x, top, *w, th], close_rect));
            badges.push(badge_width(tab, scale, text_width));
            labels.push(elide_middle(
                &tab_label(tab),
                w.saturating_sub(extras(tab)),
                text_width,
            ));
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
            labels,
            badges,
            new_tab: [x, top, new_w, th],
            profile_menu: [x + new_w, top, menu_w, th],
            buttons,
            status,
            status_labels,
            indicator,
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
        if self.indicator.is_some_and(|r| inside(r, x, y)) {
            return ChromeHit::Indicator;
        }
        if let Some((i, _)) = self.status.iter().find(|(_, r)| inside(*r, x, y)) {
            return ChromeHit::Status(*i);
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
    /// Warning text (status segments).
    pub warning: [u8; 4],
    /// The success colour of an icon that says all is well (the theme's
    /// palette colour 2).
    pub success: [u8; 4],
    /// Faint background of a clickable status segment: the strip's
    /// background a little towards the text colour.
    pub chip: [u8; 4],
    /// The same while hovered or pressed.
    pub chip_hover: [u8; 4],
    /// The translucent colours of a glass window ([`ChromeColors::glass`]);
    /// `None` draws the opaque chrome.
    pub glass: Option<GlassColors>,
}

/// The glass look (`window.style = "glass"`): how strongly each part of
/// the chrome tints what shows through the window. Each value is the
/// alpha, 0 to 1, of a theme colour (named per constant); the compositor
/// blurs what is behind, the chrome only tints it and draws thin edges.
/// Text and icons stay opaque. Our choice, tuned by eye over a blurred
/// picture with a dark and a light theme.
pub mod glass {
    /// How far the quieter text (unselected tabs, status items, a card's
    /// status and preview) moves towards the text colour: what shows
    /// through can be bright, and grey text gets lost on it.
    pub const TEXT: f32 = 0.5;
    /// The strip: the bar colour.
    pub const STRIP: f32 = 0.58;
    /// The line along the strip's bottom edge and between two plain
    /// tabs: the text colour.
    pub const HAIRLINE: f32 = 0.10;
    /// The selected tab's fill on a dark theme: the text colour.
    pub const TAB: f32 = 0.10;
    /// The selected tab's fill on a light theme: white (dark text at a
    /// low alpha would make the selected tab the darkest one).
    pub const TAB_LIGHT: f32 = 0.45;
    /// The selected tab's light side edges: the text colour on a dark
    /// theme, white on a light one.
    pub const TAB_EDGE: f32 = 0.22;
    /// A hovered tab's fill on a dark theme: the text colour.
    pub const TAB_HOVER: f32 = 0.06;
    /// A hovered tab's fill on a light theme: white.
    pub const TAB_HOVER_LIGHT: f32 = 0.22;
    /// The glow under the selected tab's accent bar, one row each going
    /// away from the bar: the accent colour.
    pub const GLOW: [f32; 6] = [0.60, 0.42, 0.28, 0.17, 0.09, 0.04];
    /// The hover background of the strip's buttons and of a tab's close
    /// button, and a pane-count badge: the text colour.
    pub const BUTTON_HOVER: f32 = 0.14;
    /// A clickable status item's fill: the text colour.
    pub const CHIP: f32 = 0.08;
    /// Its border: the text colour.
    pub const CHIP_BORDER: f32 = 0.14;
    /// Its fill while hovered or pressed: the text colour.
    pub const CHIP_HOVER: f32 = 0.14;
    /// The border of a warning or error status item: that state's colour.
    pub const CHIP_TONE_BORDER: f32 = 0.5;
    /// The tray's band: the bar colour.
    pub const TRAY: f32 = 0.66;
    /// A tray card's fill: the text colour.
    pub const CARD: f32 = 0.07;
    /// A tray card's border: the text colour. The card under the pointer
    /// takes the accent colour, opaque.
    pub const CARD_BORDER: f32 = 0.12;
    /// The palette's and the search bar's background, and a toast's fill
    /// (the bar colour). Nothing blurs the text under them, so they stay
    /// nearly opaque.
    pub const OVERLAY: f32 = 0.97;
    /// Their border: the text colour.
    pub const OVERLAY_BORDER: f32 = 0.16;
    /// Their light top edge: the text colour on a dark theme, white on a
    /// light one.
    pub const OVERLAY_EDGE: f32 = 0.22;
    /// The palette's selected row and a search switch that is on: the
    /// accent colour.
    pub const OVERLAY_SELECTED: f32 = 0.34;
}

/// The chrome colours of a glass window, straight sRGB RGBA: theme
/// colours at the alphas of [`glass`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlassColors {
    /// The strip's tint.
    pub strip: [u8; 4],
    /// The strip's bottom line and the separator between plain tabs.
    pub hairline: [u8; 4],
    /// Selected tab fill.
    pub tab: [u8; 4],
    /// Selected tab side edges.
    pub tab_edge: [u8; 4],
    /// Hovered tab fill.
    pub tab_hover: [u8; 4],
    /// The rows of glow under the accent bar, nearest first.
    pub glow: [[u8; 4]; 6],
    /// Hover background of buttons, pane-count badge.
    pub button_hover: [u8; 4],
    /// Clickable status item fill.
    pub chip: [u8; 4],
    /// Its border.
    pub chip_border: [u8; 4],
    /// Its fill while hovered or pressed.
    pub chip_hover: [u8; 4],
    /// The tray's tint.
    pub tray: [u8; 4],
    /// Tray card fill.
    pub card: [u8; 4],
    /// Tray card border.
    pub card_border: [u8; 4],
    /// A toast's fill.
    pub toast: [u8; 4],
    /// A toast's border.
    pub toast_border: [u8; 4],
}

/// `c` at `alpha` (0..=1) of its own alpha.
pub(crate) fn tint(c: [u8; 4], alpha: f32) -> [u8; 4] {
    dim(c, alpha.clamp(0.0, 1.0))
}

/// Whether `background` is lighter than `foreground` (a light theme),
/// by relative luminance of the sRGB values (no gamma: only the order
/// matters).
pub(crate) fn light_theme(background: [u8; 4], foreground: [u8; 4]) -> bool {
    let luma =
        |c: [u8; 4]| 0.2126 * f32::from(c[0]) + 0.7152 * f32::from(c[1]) + 0.0722 * f32::from(c[2]);
    luma(background) > luma(foreground)
}

/// The colour of a glass surface's light edge: the text colour on a dark
/// theme, white on a light one (dark text would draw a shadow there).
pub(crate) fn glass_edge(background: [u8; 4], foreground: [u8; 4]) -> [u8; 4] {
    if light_theme(background, foreground) {
        [255, 255, 255, 255]
    } else {
        foreground
    }
}

/// The indicator's background: fixed, not from the theme, so neither a
/// theme nor a plugin's theme can make it unreadable or hide it (white on
/// the caption close red: contrast 5.3:1).
pub const INDICATOR_BACKGROUND: [u8; 4] = [0xc4, 0x2b, 0x1c, 255];
/// The indicator's text and icon.
pub const INDICATOR_FOREGROUND: [u8; 4] = [0xff, 0xff, 0xff, 255];

fn rgba(c: crabitty_config::ColorValue) -> [u8; 4] {
    [c.r, c.g, c.b, 255]
}

/// `a` moved towards `b` by `t` (0..=1), opaque.
fn mix(a: [u8; 4], b: [u8; 4], t: f32) -> [u8; 4] {
    let m = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2]), 255]
}

/// `top` drawn over the opaque `under` (straight alpha), opaque.
fn over(top: [u8; 4], under: [u8; 4]) -> [u8; 4] {
    let a = f32::from(top[3]) / 255.0;
    mix(under, [top[0], top[1], top[2], 255], a)
}

/// `c` raised to [`ICON_CONTRAST`] against `behind` (its alpha kept).
fn raised(c: [u8; 4], behind: [u8; 4]) -> [u8; 4] {
    let rgb = |c: [u8; 4]| crabitty_render::Rgb::new(c[0], c[1], c[2]);
    let r = crabitty_render::ensure_contrast(rgb(c), rgb(behind), ICON_CONTRAST, false);
    [r.r, r.g, r.b, c[3]]
}

impl ChromeColors {
    /// What is behind a pill, as well as it is known: the strip's colour,
    /// with a clickable pill's faint background over it. On glass the
    /// strip's tint lies over what shows through the window, which is not
    /// known; the strip's own colour stands for it.
    #[must_use]
    pub fn behind_pill(&self, clickable: bool) -> [u8; 4] {
        if !clickable {
            return self.bar;
        }
        match &self.glass {
            Some(g) => over(g.chip, self.bar),
            None => self.chip,
        }
    }

    /// The colour of an icon of `color` in a pill whose text is `text`,
    /// on `behind`: raised to [`ICON_CONTRAST`] (the text keeps its own
    /// colour).
    #[must_use]
    pub fn icon_color(&self, color: IconColor, text: [u8; 4], behind: [u8; 4]) -> [u8; 4] {
        let c = match color {
            IconColor::Text => text,
            IconColor::Success => self.success,
            IconColor::Warning => self.warning,
            IconColor::Error => self.error,
            IconColor::Accent => self.accent,
        };
        raised(c, behind)
    }

    /// The text colour of `tone` in a pill or the status bar row: the
    /// accent tone is the bright text (the theme's accent is often a dark
    /// red that does not read on the strip).
    #[must_use]
    pub fn tone_color(&self, tone: Tone) -> [u8; 4] {
        match tone {
            Tone::Normal => self.inactive_fg,
            Tone::Accent => self.active_fg,
            Tone::Warning => self.warning,
            Tone::Error => self.error,
        }
    }
}

/// The icons of `icon` drawn in `rect` (two items when it has a second
/// layer, and the dot where [`PillIcon::badge`] puts one), their colours
/// raised against `behind` and then dimmed to `alpha`.
fn pill_icon_items(
    out: &mut Vec<ChromeItem>,
    icon: &PillIcon,
    rect: [f32; 4],
    colors: &ChromeColors,
    tone: Tone,
    behind: [u8; 4],
    alpha: f32,
) {
    if icon.icon == ChromeIcon::Eye {
        return;
    }
    let text = colors.tone_color(tone);
    out.push(ChromeItem::Icon {
        icon: icon.icon,
        rect,
        color: dim(colors.icon_color(icon.color, text, behind), alpha),
    });
    if let Some((shape, color)) = icon.over.filter(|(s, _)| *s != ChromeIcon::Eye) {
        out.push(ChromeItem::Icon {
            icon: shape,
            rect,
            color: dim(colors.icon_color(color, text, behind), alpha),
        });
    }
    if let Some(color) = icon.badge(tone) {
        out.push(ChromeItem::Icon {
            icon: ChromeIcon::Badge,
            rect,
            color: dim(colors.icon_color(color, text, behind), alpha),
        });
    }
}

/// The side of an icon in the status bar row and the gap after it when
/// text follows, physical pixels (what the window tells the row's model
/// through [`crate::status_bar::BarInput`]).
#[must_use]
pub fn bar_icon_metrics(scale: f32) -> (u32, u32) {
    (
        px(metrics::PILL_ICON, scale),
        px(metrics::STATUS_PADDING, scale) / 2,
    )
}

impl ChromeColors {
    /// Resolves the strip colours.
    pub fn from_config(c: &Colors) -> Self {
        let bg = rgba(c.background);
        let fg = rgba(c.foreground);
        let red = c.palette.get(1).copied().map_or([0xcd, 0, 0, 255], rgba);
        let bar = c.tab_bar_background.map_or(mix(bg, fg, 0.08), rgba);
        Self {
            bar,
            active_bg: c.tab_active_background.map_or(bg, rgba),
            active_fg: c.tab_active_foreground.map_or(fg, rgba),
            inactive_fg: c.tab_inactive_foreground.map_or(mix(fg, bg, 0.4), rgba),
            accent: c.accent.map_or(red, rgba),
            divider: c.divider.map_or(mix(bg, fg, 0.3), rgba),
            error: red,
            hover: mix(bg, fg, 0.16),
            close_hover: [0xc4, 0x2b, 0x1c, 255],
            warning: c.palette.get(3).copied().map_or([0xcd, 0xcd, 0, 255], rgba),
            success: c.palette.get(2).copied().map_or([0, 0xcd, 0, 255], rgba),
            chip: mix(bar, fg, 0.1),
            chip_hover: mix(bar, fg, 0.2),
            glass: None,
        }
    }

    /// The strip colours of a glass window: [`from_config`](Self::from_config)
    /// with the translucent colours of [`glass`].
    pub fn glass(c: &Colors) -> Self {
        let mut colors = Self::from_config(c);
        let fg = rgba(c.foreground);
        let light = light_theme(rgba(c.background), fg);
        let edge = glass_edge(rgba(c.background), fg);
        colors.inactive_fg = mix(colors.inactive_fg, colors.active_fg, glass::TEXT);
        colors.glass = Some(GlassColors {
            strip: tint(colors.bar, glass::STRIP),
            hairline: tint(fg, glass::HAIRLINE),
            tab: if light {
                tint(edge, glass::TAB_LIGHT)
            } else {
                tint(fg, glass::TAB)
            },
            tab_edge: tint(edge, glass::TAB_EDGE),
            tab_hover: if light {
                tint(edge, glass::TAB_HOVER_LIGHT)
            } else {
                tint(fg, glass::TAB_HOVER)
            },
            glow: glass::GLOW.map(|a| tint(colors.accent, a)),
            button_hover: tint(fg, glass::BUTTON_HOVER),
            chip: tint(fg, glass::CHIP),
            chip_border: tint(fg, glass::CHIP_BORDER),
            chip_hover: tint(fg, glass::CHIP_HOVER),
            tray: tint(colors.bar, glass::TRAY),
            card: tint(fg, glass::CARD),
            card_border: tint(fg, glass::CARD_BORDER),
            toast: tint(colors.bar, glass::OVERLAY),
            toast_border: tint(fg, glass::OVERLAY_BORDER),
        });
        colors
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

/// The title a tab shows: its title and a zoom marker (text, so no extra
/// icon is needed; our choice). The pane count is drawn apart, as a badge
/// ([`tab_badge`]).
pub fn tab_label(tab: &TabChrome) -> String {
    let mut s = tab.title.clone();
    if tab.zoomed {
        s.push_str(" (zoomed)");
    }
    s
}

/// The pane-count badge of a split tab (`None` for one pane).
pub fn tab_badge(tab: &TabChrome) -> Option<String> {
    (tab.panes > 1).then(|| tab.panes.to_string())
}

/// A tab's full description for its tooltip: the title, the pane count in
/// words, the zoom.
pub fn tab_tooltip(tab: &TabChrome) -> String {
    let mut s = tab.title.clone();
    if tab.panes > 1 {
        s.push_str(&format!(" \u{2014} {} panes", tab.panes));
    }
    if tab.zoomed {
        s.push_str(" (zoomed)");
    }
    s
}

/// Width of a tab's pane-count badge, 0 without one.
fn badge_width(tab: &TabChrome, scale: f32, text_width: &dyn Fn(&str) -> u32) -> u32 {
    tab_badge(tab).map_or(0, |b| {
        text_width(&b)
            .saturating_add(2 * px(metrics::BADGE_PADDING, scale))
            .saturating_add(px(metrics::BADGE_GAP, scale))
    })
}

/// Width of a tab's view, bell and activity markers.
fn markers_width(tab: &TabChrome, scale: f32) -> u32 {
    px(metrics::MARKER_WIDTH, scale)
        * (u32::from(tab.view) + u32::from(tab.bell) + u32::from(tab.activity))
}

/// `text` cut in the middle with `…` so it measures at most `room`; the
/// end of a title (a file or directory name) is usually the part that
/// tells tabs apart.
pub fn elide_middle(text: &str, room: u32, text_width: &dyn Fn(&str) -> u32) -> String {
    if text_width(text) <= room {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    // The longest cut that fits, keeping a little more of the end.
    let mut keep = chars.len().saturating_sub(1);
    loop {
        let tail = keep.div_ceil(2);
        let head = keep - tail;
        let s: String = chars[..head]
            .iter()
            .chain(std::iter::once(&'\u{2026}'))
            .chain(&chars[chars.len() - tail..])
            .collect();
        if keep == 0 || text_width(&s) <= room {
            return if keep == 0 && text_width(&s) > room {
                String::new()
            } else {
                s
            };
        }
        keep -= 1;
    }
}

/// The strip as chrome items (spec section 4.3): background, tabs with
/// the selected tab's accent bar, markers, close buttons on the selected
/// and the hovered tab, the new-tab and profile buttons and, for a drawn
/// caption, the window buttons. An unfocused window draws its caption text
/// at 60% alpha. `transparent_bar` leaves the background out (Windows
/// backdrop, spec section 16). With [`ChromeColors::glass`] the strip is
/// tinted glass: a translucent bar with a line along its bottom, the
/// selected tab a lighter pane with light side edges and a glow under its
/// accent bar, translucent hover backgrounds, bordered status items.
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
    let glass = colors.glass.as_ref();
    let line = px(1, scale).max(1);
    match glass {
        Some(g) => {
            let [x, y, w, h] = layout.strip;
            out.push(solid(layout.strip, g.strip));
            out.push(solid(
                [x, (y + h).saturating_sub(line), w, line.min(h)],
                g.hairline,
            ));
        }
        None if !transparent_bar => out.push(solid(layout.strip, colors.bar)),
        None => {}
    }
    // Hover backgrounds: translucent on glass.
    let hover_bg = glass.map_or(colors.hover, |g| g.button_hover);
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
                glass.map_or(colors.divider, |g| g.hairline),
            ));
        }
        if active {
            let bar = px(ACCENT_BAR, scale);
            match glass {
                Some(g) => glass_tab(&mut out, *r, bar, line, colors.accent, g),
                None => {
                    out.push(solid(*r, colors.active_bg));
                    out.push(solid([r[0], r[1], r[2], bar], colors.accent));
                }
            }
        } else if hovered {
            out.push(solid(*r, glass.map_or(colors.hover, |g| g.tab_hover)));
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
            (tab.view, ChromeIcon::Search),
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
        let mut text_end = if show_close {
            close[0].saturating_sub(pad / 2)
        } else {
            (r[0] + r[2]).saturating_sub(pad)
        };
        // The pane count: a small badge at the end of the title area, so
        // it reads as a count and not as part of the name.
        if let Some(badge) = tab_badge(tab)
            && let Some(bw) = layout.badges.get(n).copied().filter(|w| *w > 0)
        {
            let gap = px(BADGE_GAP, scale);
            let h = (r[3] / 2).max(1);
            let bx = text_end.saturating_sub(bw.saturating_sub(gap));
            let rect = [bx, r[1] + (r[3] - h) / 2, bw.saturating_sub(gap), h];
            out.push(solid(
                rect,
                glass.map_or(colors.divider, |g| g.button_hover),
            ));
            out.push(ChromeItem::Text(ChromeText {
                text: badge,
                rect: rectf(rect),
                color: fg,
                align: TextAlign::Center,
                bold: false,
            }));
            text_end = bx.saturating_sub(gap);
        }
        out.push(ChromeItem::Text(ChromeText {
            text: layout
                .labels
                .get(n)
                .cloned()
                .unwrap_or_else(|| tab_label(tab)),
            rect: rectf([text_x, r[1], text_end.saturating_sub(text_x), r[3]]),
            color: fg,
            align: TextAlign::Start,
            bold: active,
        }));
        if show_close {
            if state.hover == Some(ChromeHit::TabClose(*id)) {
                out.push(solid(*close, hover_bg));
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
    button(ChromeHit::NewTab, layout.new_tab, hover_bg, ChromeIcon::Add);
    button(
        ChromeHit::ProfileMenu,
        layout.profile_menu,
        hover_bg,
        ChromeIcon::ChevronDown,
    );
    for (b, r) in &layout.buttons {
        let (hover, icon) = match b {
            CaptionButton::Minimize => (hover_bg, ChromeIcon::Minimize),
            CaptionButton::Maximize if model.maximized => (hover_bg, ChromeIcon::Restore),
            CaptionButton::Maximize => (hover_bg, ChromeIcon::Maximize),
            CaptionButton::Close => (colors.close_hover, ChromeIcon::Close),
        };
        button(ChromeHit::Caption(*b), *r, hover, icon);
    }
    status_items(&mut out, model, layout, colors, state, scale, alpha);
    if let (Some(r), Some(label)) = (layout.indicator, model.indicator.as_deref()) {
        indicator_items(&mut out, r, label, scale);
    }
    out
}

/// The mark where a dragged tab would land: a thin bar in the accent
/// colour, as tall as the tabs, centred on `x` (the edge between two tabs,
/// physical pixels) and kept inside the strip. It is drawn over the strip
/// and moves nothing in it. `None` without a strip.
pub fn drop_mark(
    layout: &StripLayout,
    x: u32,
    colors: &ChromeColors,
    scale: f32,
) -> Option<ChromeItem> {
    if layout.height() == 0 {
        return None;
    }
    let w = px(metrics::DROP_MARK, scale).max(1);
    let (top, h) = layout
        .tabs
        .first()
        .map_or((layout.strip[1], layout.strip[3]), |(_, r, _)| (r[1], r[3]));
    let left = x
        .saturating_sub(w / 2)
        .min(layout.strip[2].saturating_sub(w));
    Some(solid([left, top, w, h], colors.accent))
}

/// The status segments: a clickable one on a faint rounded background
/// (stronger while hovered or pressed) with space around it, a plain one
/// as bare text; the icon, the text in the tone's colour; a short divider
/// before the area.
fn status_items(
    out: &mut Vec<ChromeItem>,
    model: &ChromeModel,
    layout: &StripLayout,
    colors: &ChromeColors,
    state: &ChromeState,
    scale: f32,
    alpha: f32,
) {
    use metrics::*;
    let Some((_, first)) = layout.status.first() else {
        return;
    };
    let glass = colors.glass.as_ref();
    let w = px(1, scale).max(1);
    let h = first[3] / 2;
    out.push(solid(
        [first[0], first[1] + (first[3] - h) / 2, w, h],
        glass.map_or(colors.divider, |g| g.hairline),
    ));
    let pad = px(STATUS_PADDING, scale);
    for (k, (i, r)) in layout.status.iter().enumerate() {
        let Some(s) = model.status.get(*i) else {
            continue;
        };
        let text = layout.status_labels.get(k).unwrap_or(&s.text);
        let margin = segment_margin(s, scale);
        if s.clickable {
            let active = state.hover == Some(ChromeHit::Status(*i))
                || state.pressed == Some(ChromeHit::Status(*i));
            let inset = px(INDICATOR_INSET, scale).min(r[3] / 4);
            let pill = [
                r[0] + margin,
                r[1] + inset,
                r[2].saturating_sub(2 * margin),
                r[3].saturating_sub(2 * inset),
            ];
            let radius = px(STATUS_RADIUS, scale);
            match glass {
                Some(g) => {
                    rounded(
                        out,
                        pill,
                        radius,
                        if active { g.chip_hover } else { g.chip },
                    );
                    // A warning or an error shows in the border too.
                    let border = match s.tone {
                        Tone::Warning => tint(colors.warning, glass::CHIP_TONE_BORDER),
                        Tone::Error => tint(colors.error, glass::CHIP_TONE_BORDER),
                        Tone::Normal | Tone::Accent => g.chip_border,
                    };
                    rounded_outline(out, pill, radius, w, border);
                }
                None => rounded(
                    out,
                    pill,
                    radius,
                    if active {
                        colors.chip_hover
                    } else {
                        colors.chip
                    },
                ),
            }
        }
        // The text's box: inside the background's side space.
        let r: Rect = [r[0] + margin, r[1], r[2].saturating_sub(2 * margin), r[3]];
        // The theme's accent is often a dark red that does not read on
        // the strip: accent text is the bright text, bold.
        let color = dim(colors.tone_color(s.tone), alpha);
        let mut x = r[0] + pad;
        if let Some(icon) = &s.icon {
            let side = px(PILL_ICON, scale);
            pill_icon_items(
                out,
                icon,
                pill_icon_box(rectf([x, r[1], side, r[3]]), scale),
                colors,
                s.tone,
                colors.behind_pill(s.clickable),
                alpha,
            );
            x += icon_room(!text.is_empty(), scale);
        }
        if !text.is_empty() {
            out.push(ChromeItem::Text(ChromeText {
                text: text.clone(),
                rect: rectf([x, r[1], (r[0] + r[2]).saturating_sub(x + pad), r[3]]),
                color,
                align: TextAlign::Start,
                bold: s.tone == Tone::Accent,
            }));
        }
    }
}

/// The selected tab of a glass strip in `r`: a lighter pane, the accent
/// bar (`bar` pixels) along its top, the glow under the bar (rows of
/// `line` pixels, fading), and a light edge of `line` pixels down each
/// side below the bar. The glow lies inside the tab, so nothing is drawn
/// outside the strip.
fn glass_tab(
    out: &mut Vec<ChromeItem>,
    r: Rect,
    bar: u32,
    line: u32,
    accent: [u8; 4],
    g: &GlassColors,
) {
    let [x, y, w, h] = r;
    let bar = bar.min(h);
    out.push(solid(r, g.tab));
    out.push(solid([x, y, w, bar], accent));
    let mut row = y + bar;
    for color in g.glow {
        if row + line > y + h {
            break;
        }
        out.push(solid([x, row, w, line], color));
        row += line;
    }
    if w >= 2 * line && h > bar {
        out.push(solid([x, y + bar, line, h - bar], g.tab_edge));
        out.push(solid([x + w - line, y + bar, line, h - bar], g.tab_edge));
    }
}

/// How far a corner of `radius` pixels cuts into row `k` from the top
/// (and from the bottom): the circle's edge at the middle of the row.
fn corner_cut(radius: u32, k: u32) -> u32 {
    let rf = radius as f32;
    let dy = rf - k as f32 - 0.5;
    (rf - (rf * rf - dy * dy).max(0.0).sqrt()).round() as u32
}

/// A filled rectangle with its corners rounded by `radius` pixels, as
/// one-pixel rows at the top and bottom and one rectangle between them
/// (the renderer has no rounded rectangle; the rows do not overlap, so a
/// translucent colour does not blend into itself).
fn rounded(out: &mut Vec<ChromeItem>, r: Rect, radius: u32, color: [u8; 4]) {
    let [x, y, w, h] = r;
    let radius = radius.min(w / 2).min(h / 2);
    if radius == 0 {
        out.push(solid(r, color));
        return;
    }
    out.push(solid([x, y + radius, w, h - 2 * radius], color));
    for k in 0..radius {
        let cut = corner_cut(radius, k);
        let (rx, rw) = (x + cut, w.saturating_sub(2 * cut));
        out.push(solid([rx, y + k, rw, 1], color));
        out.push(solid([rx, y + h - 1 - k, rw, 1], color));
    }
}

/// The outline of [`rounded`]'s shape, `t` pixels thick, drawn inside it:
/// the area between that shape and the same shape `t` pixels smaller. The
/// pieces do not overlap. Straight rows at the top and bottom, one piece
/// each side per corner row, and one rectangle down each side.
fn rounded_outline(out: &mut Vec<ChromeItem>, r: Rect, radius: u32, t: u32, color: [u8; 4]) {
    let [x, y, w, h] = r;
    let radius = radius.min(w / 2).min(h / 2);
    let t = t.max(1);
    if w < 2 * t || h < 2 * t {
        return;
    }
    if radius <= t {
        // The corner is no deeper than the outline: a plain frame, its
        // first rows cut as the fill's.
        for k in 0..radius {
            let cut = corner_cut(radius, k);
            out.push(solid([x + cut, y + k, w - 2 * cut, 1], color));
            out.push(solid([x + cut, y + h - 1 - k, w - 2 * cut, 1], color));
        }
        if t > radius {
            out.push(solid([x, y + radius, w, t - radius], color));
            out.push(solid([x, y + h - t, w, t - radius], color));
        }
        out.push(solid([x, y + t, t, h - 2 * t], color));
        out.push(solid([x + w - t, y + t, t, h - 2 * t], color));
        return;
    }
    let inner = radius - t;
    // The corner rows from the top (mirrored at the bottom) until the
    // outline is a straight side.
    let mut straight = radius;
    for k in 0..radius {
        let cut = corner_cut(radius, k);
        let (rx, rw) = (x + cut, w.saturating_sub(2 * cut));
        if k < t {
            out.push(solid([rx, y + k, rw, 1], color));
            out.push(solid([rx, y + h - 1 - k, rw, 1], color));
            continue;
        }
        // Where the smaller shape starts in this row.
        let inside = t + corner_cut(inner, k - t);
        if cut == 0 && inside == t {
            straight = k;
            break;
        }
        let piece = inside.saturating_sub(cut).max(1).min(rw / 2);
        for py in [y + k, y + h - 1 - k] {
            out.push(solid([rx, py, piece, 1], color));
            out.push(solid([rx + rw - piece, py, piece, 1], color));
        }
    }
    let side_h = h - 2 * straight;
    out.push(solid([x, y + straight, t, side_h], color));
    out.push(solid([x + w - t, y + straight, t, side_h], color));
}

/// The indicator's label in `r`: filled background, eye, name; fixed
/// colours, never dimmed.
fn indicator_items(out: &mut Vec<ChromeItem>, r: Rect, label: &str, scale: f32) {
    use metrics::*;
    let pad = px(STATUS_PADDING, scale);
    let side = px(ICON, scale);
    out.push(solid(r, INDICATOR_BACKGROUND));
    out.push(ChromeItem::Icon {
        icon: ChromeIcon::Eye,
        rect: icon_box(rectf([r[0] + pad, r[1], side, r[3]]), scale),
        color: INDICATOR_FOREGROUND,
    });
    let x = r[0] + pad + side + pad / 2;
    out.push(ChromeItem::Text(ChromeText {
        text: label.to_owned(),
        rect: rectf([x, r[1], (r[0] + r[2]).saturating_sub(x + pad / 2), r[3]]),
        color: INDICATOR_FOREGROUND,
        align: TextAlign::Start,
        bold: true,
    }));
}

/// The indicator floating in the top-right corner of a window without a
/// strip (`surface_width` physical pixels; `text_width` as for the strip),
/// to be drawn last in the overlay layer. Returns its box and items.
pub fn floating_indicator(
    label: &str,
    surface_width: u32,
    scale: f32,
    text_width: &dyn Fn(&str) -> u32,
) -> (Rect, Vec<ChromeItem>) {
    use metrics::*;
    let w = indicator_width(label, scale, text_width).min(surface_width / 2);
    let margin = px(INDICATOR_INSET, scale);
    let h = px(FLOATING_INDICATOR_HEIGHT, scale);
    let r = [surface_width.saturating_sub(w + margin), margin, w, h];
    let mut out = Vec::new();
    indicator_items(&mut out, r, label, scale);
    (r, out)
}

// --------------------------------------------------------- status bar

/// Where the status bar's segments are, physical pixels. The bar's line
/// ([`crate::status_bar::render`]) is laid out from `origin`, one
/// [`metrics::BAR_PADDING`] in from the left end, across `width`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BarLayout {
    /// The whole bar.
    pub bar: Rect,
    /// Where the line's `x` 0 is on the surface.
    pub origin: u32,
    /// The width the line was rendered for.
    pub width: u32,
    /// The bar sits at the top (under the strip): its edge towards the
    /// panes is its bottom one. Otherwise it is the window's last row.
    pub top: bool,
    /// Each segment's box, in the order of
    /// [`BarLine::segments`](crate::status_bar::BarLine::segments).
    pub segments: Vec<Rect>,
}

impl BarLayout {
    /// The width a line gets in a bar `bar_width` physical pixels wide.
    pub fn line_width(bar_width: u32, scale: f32) -> u32 {
        bar_width.saturating_sub(2 * px(metrics::BAR_PADDING, scale))
    }

    /// The boxes of `line`'s segments in `bar`.
    pub fn compute(bar: Rect, top: bool, line: &crate::status_bar::BarLine, scale: f32) -> Self {
        let origin = bar[0] + px(metrics::BAR_PADDING, scale).min(bar[2] / 2);
        let width = Self::line_width(bar[2], scale);
        let segments = line
            .segments()
            .map(|s| {
                let x = origin.saturating_add(s.x.min(width));
                let w = s.width.min(width.saturating_sub(s.x.min(width)));
                [x, bar[1], w, bar[3]]
            })
            .collect();
        Self {
            bar,
            origin,
            width,
            top,
            segments,
        }
    }

    /// What is at `(x, y)`: `None` outside the bar, [`ChromeHit::Bar`] on a
    /// segment, [`ChromeHit::Client`] on the bar's free room.
    pub fn hit(&self, x: f64, y: f64) -> Option<ChromeHit> {
        if self.bar[3] == 0 || !inside(self.bar, x, y) {
            return None;
        }
        Some(
            self.segments
                .iter()
                .position(|r| r[2] > 0 && inside(*r, x, y))
                .map_or(ChromeHit::Client, ChromeHit::Bar),
        )
    }
}

/// The status bar as chrome items: its background as the strip's (left out
/// while the strip is see-through; tinted glass on a glass window, with a
/// line along the edge towards the panes), a faint rounded background under
/// a segment that does something while the pointer is over it or presses
/// it, the separator between two segments of a group, and each segment's
/// text in its tone's colour (the selected tab, the session and the marks
/// bright and bold). An unfocused window draws the text at 60% alpha, as
/// the strip.
pub fn bar_items(
    line: &crate::status_bar::BarLine,
    layout: &BarLayout,
    colors: &ChromeColors,
    state: &ChromeState,
    scale: f32,
    focused: bool,
    transparent_bar: bool,
) -> Vec<ChromeItem> {
    use crate::status_bar::BarHit;
    let mut out = Vec::new();
    let [x, y, w, h] = layout.bar;
    if h == 0 || w == 0 {
        return out;
    }
    let alpha = if focused { 1.0 } else { 0.6 };
    let glass = colors.glass.as_ref();
    let line_px = px(1, scale).max(1).min(h);
    match glass {
        Some(g) => {
            out.push(solid(layout.bar, g.strip));
            let edge = if layout.top { y + h - line_px } else { y };
            out.push(solid([x, edge, w, line_px], g.hairline));
        }
        None if !transparent_bar => out.push(solid(layout.bar, colors.bar)),
        None => {}
    }
    let separator_color = dim(colors.inactive_fg, alpha);
    // The separators: between two shown segments of the same group.
    if !line.separator.trim().is_empty() {
        for group in [&line.left, &line.center, &line.right] {
            let shown: Vec<&crate::status_bar::BarSegment> =
                group.iter().filter(|s| s.width > 0).collect();
            for pair in shown.windows(2) {
                let from = layout.origin + pair[0].x + pair[0].width;
                let to = layout.origin + pair[1].x;
                if to > from {
                    out.push(ChromeItem::Text(ChromeText {
                        text: line.separator.clone(),
                        rect: rectf([from, y, to - from, h]),
                        color: separator_color,
                        align: TextAlign::Center,
                        bold: false,
                    }));
                }
            }
        }
    }
    let (icon_side, icon_gap) = bar_icon_metrics(scale);
    for (i, (seg, r)) in line.segments().zip(&layout.segments).enumerate() {
        if r[2] == 0 || (seg.text.is_empty() && seg.icon.is_none()) {
            continue;
        }
        let active = seg.hit != BarHit::Nothing
            && (state.hover == Some(ChromeHit::Bar(i)) || state.pressed == Some(ChromeHit::Bar(i)));
        if active {
            // The background reaches a little past the text on each side.
            let reach = px(metrics::STATUS_GAP, scale) / 2;
            let inset = px(metrics::INDICATOR_INSET, scale).min(h / 4) / 2;
            let pill = [
                r[0].saturating_sub(reach).max(x),
                y + inset,
                r[2] + 2 * reach,
                h.saturating_sub(2 * inset),
            ];
            rounded(
                &mut out,
                pill,
                px(metrics::STATUS_RADIUS, scale),
                glass.map_or(colors.chip_hover, |g| g.chip_hover),
            );
        }
        let color = dim(colors.tone_color(seg.tone), alpha);
        let mut text_rect = *r;
        if let Some(icon) = &seg.icon {
            let side = icon_side.min(r[2]);
            pill_icon_items(
                &mut out,
                icon,
                icon_box_of(rectf([r[0], r[1], side, r[3]]), side),
                colors,
                seg.tone,
                colors.bar,
                alpha,
            );
            let used = (side + icon_gap).min(r[2]);
            text_rect = [r[0] + used, r[1], r[2] - used, r[3]];
        }
        if !seg.text.is_empty() {
            out.push(ChromeItem::Text(ChromeText {
                text: seg.text.clone(),
                rect: rectf(text_rect),
                color,
                align: TextAlign::Start,
                bold: seg.tone == Tone::Accent,
            }));
        }
    }
    out
}

/// The fewest cells of text a toast is drawn with: three characters and
/// the mark that the rest was cut.
pub const TOAST_MIN_CELLS: u32 = 4;

/// The space between a toast's end and its text: the round end and half
/// a cell.
fn toast_side(height: u32, cell_width: u32) -> u32 {
    height / 2 + cell_width / 2
}

/// Where a toast goes: a pill one text row high (as high as the search
/// bar) at the bottom centre of `area` (the window's content between the
/// strip and the tray, physical pixels), one cell height above its lower
/// edge. `cell` is the cell's width and height, `text_width` the width of
/// the toast's text. The pill is as wide as its text needs and keeps a
/// cell free on each side of the area; where the area is narrower than
/// that the pill takes what there is and the text is cut. `None` when
/// fewer than [`TOAST_MIN_CELLS`] cells of text would show or the area is
/// not high enough: the toast is then not drawn.
pub fn toast_rect(area: Rect, cell: (u32, u32), text_width: u32) -> Option<Rect> {
    let (cw, ch) = (cell.0.max(1), cell.1.max(1));
    let [ax, ay, aw, ah] = area;
    let pad = (ch as f32 * 0.25).round() as u32;
    let h = ch + 2 * pad;
    let side = toast_side(h, cw);
    let margin = ch;
    let room = aw.checked_sub(2 * cw)?;
    if room < 2 * side + TOAST_MIN_CELLS * cw || ah < h + margin {
        return None;
    }
    let w = text_width.saturating_add(2 * side).min(room);
    Some([ax + (aw - w) / 2, ay + ah - margin - h, w, h])
}

/// A toast in `pill` ([`toast_rect`]): one centred line of text on a
/// rounded fill with a border. A solid window fills with the bar colour
/// and borders with the divider colour. A glass window fills with the
/// bar colour at [`glass::OVERLAY`], borders with the text colour at
/// [`glass::OVERLAY_BORDER`] and adds a line in the accent colour along
/// the bottom, between the round ends. The text is opaque in both and is
/// cut with a trailing `…` when the pill is narrower than it.
pub fn toast_items(
    text: &str,
    pill: Rect,
    cell_width: u32,
    colors: &ChromeColors,
    scale: f32,
) -> Vec<ChromeItem> {
    let [x, y, w, h] = pill;
    let radius = h / 2;
    let line = px(1, scale).max(1);
    let mut out = Vec::new();
    match &colors.glass {
        Some(g) => {
            rounded(&mut out, pill, radius, g.toast);
            rounded_outline(&mut out, pill, radius, line, g.toast_border);
            let bar = px(metrics::ACCENT_BAR, scale).max(1);
            if w > 2 * radius && h > 2 * (line + bar) {
                out.push(solid(
                    [x + radius, y + h - line - bar, w - 2 * radius, bar],
                    colors.accent,
                ));
            }
        }
        None => {
            rounded(&mut out, pill, radius, colors.bar);
            rounded_outline(&mut out, pill, radius, line, colors.divider);
        }
    }
    let side = toast_side(h, cell_width.max(1));
    out.push(ChromeItem::Text(ChromeText {
        text: text.to_owned(),
        rect: rectf([x + side, y, w.saturating_sub(2 * side), h]),
        color: colors.active_fg,
        align: TextAlign::Center,
        bold: false,
    }));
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
            view: false,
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
            status: Vec::new(),
            indicator: None,
        }
    }

    fn segment(text: &str, priority: i16, right: bool) -> StatusChrome {
        StatusChrome {
            text: text.into(),
            tone: Tone::Normal,
            icon: None,
            right,
            priority,
            clickable: true,
            width: StatusWidth::Plugin,
            key: None,
            min_width: 0,
        }
    }

    /// Segments sit right of the drag area, before the indicator and the
    /// caption buttons; left-side ones first; each hit-tests to its index.
    #[test]
    fn status_segments_and_indicator_layout_and_hits() {
        for scale in [1.0f32, 1.25, 2.0] {
            let mut m = model(2, CaptionMode::Drawn);
            m.status = vec![segment("rec", 0, true), segment("hosts: 3", 5, false)];
            m.indicator = Some("Audit".into());
            let l = StripLayout::compute(&m, 1200, scale, &measure(scale));
            let ind = l.indicator.expect("indicator");
            let min_button = l.buttons[0].1[0];
            assert_eq!(ind[0] + ind[2], min_button, "next to the caption buttons");
            assert!(ind[1] > 0 && ind[1] + ind[3] < l.height());
            // Model order is kept per side, left side first.
            assert_eq!(l.status.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [1, 0]);
            let (_, a) = l.status[0];
            let (_, b) = l.status[1];
            assert_eq!(a[0] + a[2], b[0]);
            assert_eq!(b[0] + b[2], ind[0]);
            let pad = px(metrics::STATUS_PADDING, scale);
            let gap = 2 * (px(metrics::STATUS_GAP, scale) / 2);
            assert_eq!(b[2], 2 * pad + gap + (30.0 * scale).round() as u32);
            assert!(l.profile_menu[0] + l.profile_menu[2] <= a[0]);
            let (x, y) = mid(a);
            assert_eq!(l.hit(x, y), ChromeHit::Status(1));
            let (x, y) = mid(ind);
            assert_eq!(l.hit(x, y), ChromeHit::Indicator);
            let colors = ChromeColors::from_config(&Colors::default());
            let items = strip_items(&m, &l, &colors, &ChromeState::default(), scale, false);
            // The indicator is drawn last, on its fixed colours.
            let n = items.len();
            assert_eq!(items[n - 3], solid(ind, INDICATOR_BACKGROUND));
            assert!(matches!(
                items[n - 2],
                ChromeItem::Icon {
                    icon: ChromeIcon::Eye,
                    color: INDICATOR_FOREGROUND,
                    ..
                }
            ));
            assert!(matches!(&items[n - 1], ChromeItem::Text(t) if t.text == "Audit" && t.bold));
        }
    }

    /// When space runs out, segments go in priority order; the indicator
    /// and two minimum-width tabs keep their room.
    #[test]
    fn status_segments_give_way_by_priority() {
        let mut m = model(8, CaptionMode::System);
        m.status = (0..6).map(|i| segment(&"x".repeat(14), i, true)).collect();
        m.indicator = Some("a very long plugin name indeed is reading commands".into());
        let l = StripLayout::compute(&m, 800, 1.0, &measure(1.0));
        let shown: Vec<usize> = l.status.iter().map(|(i, _)| *i).collect();
        // Each is 162 px (with the space around a clickable one); after
        // the indicator (360) and the room of two tabs, the new-tab and
        // profile buttons (180), 260 are left: the highest fits, the next
        // is narrowed to seven characters, and the others have no room.
        assert_eq!(shown, [4, 5]);
        assert_eq!(l.status_labels, ["xxx\u{2026}xxx", "x".repeat(14).as_str()]);
        assert_eq!((l.status[0].1[2], l.status[1].1[2]), (92, 162));
        let ind = l.indicator.unwrap();
        assert_eq!(ind[2], 360, "capped");
        assert!(l.tabs.len() >= 2, "{:?}", l.tabs);
        // A tiny window: the indicator still shows, no segment does.
        let l = StripLayout::compute(&m, 120, 1.0, &measure(1.0));
        assert!(l.status.is_empty());
        assert_eq!(l.indicator.unwrap()[2], 60, "half the strip at most");
        // A hostile segment cannot borrow the eye.
        m.status = vec![StatusChrome {
            icon: Some(PillIcon::plain(ChromeIcon::Eye)),
            ..segment("fake", 9, true)
        }];
        m.indicator = None;
        let l = StripLayout::compute(&m, 1000, 1.0, &measure(1.0));
        let colors = ChromeColors::from_config(&Colors::default());
        let items = strip_items(&m, &l, &colors, &ChromeState::default(), 1.0, false);
        assert!(!items.iter().any(|i| matches!(
            i,
            ChromeItem::Icon {
                icon: ChromeIcon::Eye,
                ..
            }
        )));
        assert!(!items.contains(&solid(l.status[0].1, INDICATOR_BACKGROUND)));
    }

    /// A segment with an icon, as the plugins' items have by default.
    fn pill(text: &str, priority: i16) -> StatusChrome {
        StatusChrome {
            icon: Some(PillIcon::plain(ChromeIcon::Shield)),
            ..segment(text, priority, true)
        }
    }

    /// The window's label as a session's chip.
    fn chip(text: &str) -> StatusChrome {
        StatusChrome {
            width: StatusWidth::Chip {
                name: text.find(' ').unwrap_or(text.len()),
            },
            priority: i16::MAX,
            right: false,
            ..pill(text, 0)
        }
    }

    /// Characters of eight pixels, near the default font's.
    fn eight(s: &str) -> u32 {
        s.chars().count() as u32 * 8
    }

    /// Laid out beside four tabs, which leave the pills two fifths of the
    /// strip at every width used here.
    fn laid(status: Vec<StatusChrome>, width: u32) -> (ChromeModel, StripLayout) {
        laid_beside(4, status, width)
    }

    fn laid_beside(tabs: u64, status: Vec<StatusChrome>, width: u32) -> (ChromeModel, StripLayout) {
        let mut m = model(tabs, CaptionMode::System);
        m.status = status;
        let l = StripLayout::compute(&m, width, 1.0, &eight);
        (m, l)
    }

    /// Broken, the branch of a repository would vanish from the strip of a
    /// laptop-sized window because its name is long, with nothing said:
    /// the window of 1260 pixels where that was seen.
    #[test]
    fn a_pill_without_room_is_narrowed_not_dropped() {
        let status = |branch: &str| {
            vec![
                chip("session-1 @ zerker-fw16"),
                pill("17", 0),
                pill("not signed", 0),
                pill(branch, 0),
                segment("SSH 0", 0, true),
            ]
        };
        let (_, l) = laid(status("main"), 1260);
        assert_eq!(l.status_labels[1..], ["17", "not signed", "main"]);
        let (m, l) = laid(status("feature/login"), 1260);
        assert_eq!(
            l.status_labels,
            [
                "session-1 @ zerker-fw16",
                "17",
                "not signed",
                "feat\u{2026}ogin"
            ],
            "the others whole, the last one cut, no room after it"
        );
        let used: u32 = l.status.iter().map(|(_, r)| r[2]).sum();
        assert!(used <= 1260 * 2 / 5, "{used}");
        // What is drawn is the cut text, inside the pill.
        let colors = ChromeColors::from_config(&Colors::default());
        let items = strip_items(&m, &l, &colors, &ChromeState::default(), 1.0, false);
        let r = rectf(l.status[3].1);
        assert!(items.iter().any(|i| matches!(i, ChromeItem::Text(t)
            if t.text == "feat\u{2026}ogin"
                && t.rect[0] >= r[0]
                && t.rect[0] + t.rect[2] <= r[0] + r[2]
                && t.rect[2] >= eight(&t.text) as f32)));
    }

    /// Broken, a branch would be cut to a few characters beside a wide empty
    /// strip (one tab in the window of 1260 pixels where that was seen), or
    /// the pills would keep that room when more tabs need it.
    #[test]
    fn pills_use_the_room_that_the_tabs_cannot() {
        let status = || {
            vec![
                chip("session-1 @ zerker-fw16"),
                pill("16", 0),
                pill("not signed", 0),
                pill("feat/a\u{2026}r-kit", 0),
            ]
        };
        let texts: Vec<String> = status().into_iter().map(|s| s.text).collect();
        for tabs in 1..=2 {
            let (_, l) = laid_beside(tabs, status(), 1260);
            assert_eq!(l.status_labels, texts, "{tabs} tabs");
        }
        // From the third tab on: two fifths, however many more there are.
        let (_, three) = laid_beside(3, status(), 1260);
        assert_eq!(three.status_labels[..3], texts[..3]);
        let cut = &three.status_labels[3];
        assert!(cut.chars().count() < texts[3].chars().count(), "{cut}");
        for tabs in 4..=20 {
            let (_, l) = laid_beside(tabs, status(), 1260);
            assert_eq!(l.status, three.status, "{tabs} tabs");
            assert_eq!(l.status_labels, three.status_labels, "{tabs} tabs");
        }
        // However much room there is, each kind keeps its own limit.
        let long = "x".repeat(100);
        let (_, l) = laid_beside(1, vec![chip(&long), pill(&long, 0)], 4000);
        let widths: Vec<u32> = l.status.iter().map(|(_, r)| r[2]).collect();
        assert_eq!(
            widths,
            [
                u32::from(metrics::CHIP_MAX_WIDTH),
                u32::from(metrics::STATUS_MAX_WIDTH)
            ]
        );
    }

    /// Broken, the pills would lie over a tab or a button, leave the first
    /// tabs less than their least width, or make a tab narrower for more
    /// than their two fifths.
    #[test]
    fn pills_never_take_a_tabs_room() {
        use metrics::*;
        for caption in [CaptionMode::System, CaptionMode::Drawn] {
            for tabs in 1..=12 {
                for width in (600..2600).step_by(13) {
                    let mut m = model(tabs, caption);
                    let bare = StripLayout::compute(&m, width, 1.0, &eight);
                    m.status = vec![
                        chip("a-session-with-a-long-name @ a-computer"),
                        pill("not signed", 0),
                        pill("feature/a-long-branch", 0),
                        segment("SSH 0", 0, true),
                    ];
                    let l = StripLayout::compute(&m, width, 1.0, &eight);
                    let at = format!("{caption:?} {tabs} tabs, {width}");
                    let used: u32 = l.status.iter().map(|(_, r)| r[2]).sum();
                    let end = l.buttons.first().map_or(width, |(_, r)| r[0]);
                    assert_eq!(l.status[0].1[0] + used, end, "{at}");
                    let mut x = 0;
                    for (_, r, _) in &l.tabs {
                        assert_eq!(r[0], x, "{at}");
                        assert!(r[2] >= u32::from(TAB_MIN_WIDTH), "{at}");
                        x += r[2];
                    }
                    let drag = if caption == CaptionMode::Drawn {
                        u32::from(DRAG_MIN_WIDTH)
                    } else {
                        0
                    };
                    let free = l.status[0].1[0] - drag;
                    assert!(l.profile_menu[0] + l.profile_menu[2] <= free, "{at}");
                    assert!(l.tabs.len() as u64 >= tabs.min(2), "{at}");
                    if used > width * 2 / 5 {
                        assert_eq!(l.tabs, bare.tabs, "{at}");
                        assert_eq!(l.labels, bare.labels, "{at}");
                    }
                }
            }
        }
    }

    /// Broken, a click on a narrowed pill would do nothing, or one beside
    /// it would still run its action.
    #[test]
    fn a_narrowed_pill_is_pressed_where_it_is_drawn() {
        let (_, l) = laid(
            vec![
                chip("session-1 @ zerker-fw16"),
                pill("not signed", 0),
                pill("feature/a-very-long-name", 0),
            ],
            1100,
        );
        let (i, r) = l.status[2];
        assert_eq!(i, 2);
        assert!(l.status_labels[2].contains('\u{2026}'), "{l:?}");
        let y = f64::from(r[1] + r[3] / 2);
        let (left, right) = (f64::from(r[0]), f64::from(r[0] + r[2]));
        assert_eq!(l.hit(left, y), ChromeHit::Status(2));
        assert_eq!(l.hit(right - 1.0, y), ChromeHit::Status(2));
        assert_eq!(l.hit(left - 1.0, y), ChromeHit::Status(1));
        assert!(!matches!(l.hit(right, y), ChromeHit::Status(_)));
    }

    /// Broken, a pill would be cut to an icon and a dot that say nothing,
    /// would be hidden while it still could say something, would take more
    /// than its share, or a lower pill would take a higher one's room.
    #[test]
    fn a_pill_gives_way_down_to_its_floor_at_every_width() {
        let long = "feature/login";
        for icon in [true, false] {
            let one = if icon {
                pill(long, 0)
            } else {
                segment(long, 0, true)
            };
            let high = pill("not signed", 5);
            let whole = pill_width(&one, 1.0, &eight);
            let floor = if icon { 4 } else { 6 };
            let (mut narrowest, mut before) = (usize::MAX, 0);
            for width in 60..1200 {
                // The lower one comes first in the model.
                let (_, l) = laid(vec![one.clone(), high.clone()], width);
                let find = |i: usize| l.status.iter().position(|(k, _)| *k == i);
                let budget = width * 2 / 5;
                let used: u32 = l.status.iter().map(|(_, r)| r[2]).sum();
                assert!(used <= budget, "{width}: {used}");
                let Some(k) = find(0) else {
                    assert_eq!(before, 0, "{width}: it went while the strip grew");
                    continue;
                };
                // Of the higher one nothing is cut before the lower goes.
                let h = find(1).expect("the higher one is there");
                assert_eq!(l.status_labels[h], "not signed", "{width}");
                let label = &l.status_labels[k];
                let n = label.chars().count();
                assert!(n >= before, "{width}: {label}");
                before = n;
                narrowest = narrowest.min(n);
                let w = l.status[k].1[2];
                assert_eq!(w, whole - eight(long) + eight(label), "{width}");
                assert_eq!(label == long, w == whole, "{width}");
            }
            assert_eq!((narrowest, before), (floor, long.len()));
        }
    }

    /// Broken, a strip too short for anything but the window's label would
    /// show scraps of pills beside it, or an icon-only pill would be cut.
    #[test]
    fn nothing_but_the_label_in_a_short_strip() {
        let (_, l) = laid(vec![chip("work @ box"), pill("main", 0), pill("", 0)], 340);
        assert_eq!(l.status.len(), 1);
        assert_eq!(l.status[0].0, 0);
        // A picture alone needs no text to say something.
        let (_, l) = laid(vec![pill("", 0)], 340);
        assert_eq!((l.status.len(), l.status_labels[0].as_str()), (1, ""));
    }

    /// Broken, the counts after a branch would go before the middle of its
    /// name, or a cut would turn 12 changes into 2.
    #[test]
    fn a_pills_text_keeps_what_follows_the_name() {
        let text = "feature/very-long-name ~12 \u{2191}3";
        let at = |n: u32| pill_label(text, n * 8, &eight);
        assert_eq!(at(29), text);
        assert_eq!(at(16), "feat\u{2026}name ~12 \u{2191}3");
        assert_eq!(at(10), "f\u{2026}e ~12 \u{2191}3");
        // No room for all counts and a part of the name: whole counts only.
        assert_eq!(at(8), "fea\u{2026} \u{2191}3");
        assert_eq!(at(6), "fe\u{2026} \u{2191}3");
        let cut = |t: &str, n: u32| pill_label(t, n * 8, &eight);
        assert_eq!(cut("12345 files", 6), "\u{2026}les");
        assert_eq!(cut("15 agents", 6), "15\u{2026}nts");
        // One word: from the middle, numbers and all.
        assert_eq!(cut("issue-12345", 7), "iss\u{2026}345");
        // Whatever a plugin sends, at every width: no panic, never wider.
        for t in [
            "",
            " ",
            "a\u{2026}b c\u{2026}d 12",
            "\u{2026}",
            "\u{2026} \u{2026} 9",
            "\u{e9}t\u{e9} \u{65e5}\u{672c} 12\u{2026}34",
            "1 2 3 4 5 6",
        ] {
            for n in 0..20 {
                assert!(eight(&cut(t, n)) <= n * 8, "{t:?} at {n}");
            }
        }
    }

    /// A clickable segment sits on a faint rounded background inside its
    /// box, with space on each side; a plain one is bare text and no
    /// wider than its text and paddings. The background follows the
    /// theme and gets stronger under the pointer.
    #[test]
    fn clickable_segments_read_as_buttons_plain_ones_as_text() {
        for scale in [1.0f32, 1.25, 2.0] {
            let mut m = model(1, CaptionMode::System);
            let plain = StatusChrome {
                clickable: false,
                ..segment("abc", 0, true)
            };
            m.status = vec![segment("abc", 0, true), segment("abc", 0, true), plain];
            let l = StripLayout::compute(&m, 1200, scale, &measure(scale));
            let pad = px(metrics::STATUS_PADDING, scale);
            let side = px(metrics::STATUS_GAP, scale) / 2;
            let text = (30.0 * scale).round() as u32;
            let widths: Vec<u32> = l.status.iter().map(|(_, r)| r[2]).collect();
            assert_eq!(
                widths,
                [
                    2 * pad + 2 * side + text,
                    2 * pad + 2 * side + text,
                    2 * pad + text
                ]
            );
            let colors = ChromeColors::from_config(&Colors::default());
            let items = strip_items(&m, &l, &colors, &ChromeState::default(), scale, false);
            let fills = |color: [u8; 4]| -> Vec<[f32; 4]> {
                items
                    .iter()
                    .filter_map(|i| match i {
                        ChromeItem::Rect { rect, color: c, .. } if *c == color => Some(*rect),
                        _ => None,
                    })
                    .collect()
            };
            let chip = fills(colors.chip);
            assert!(!chip.is_empty(), "scale {scale}");
            assert!(fills(colors.chip_hover).is_empty(), "nothing hovered");
            // Every piece of a background stays inside its segment's box,
            // off its sides; the plain segment has none.
            let boxes: Vec<[f32; 4]> = l.status.iter().map(|(_, r)| rectf(*r)).collect();
            for r in &chip {
                let owner = boxes
                    .iter()
                    .position(|b| r[0] >= b[0] && r[0] + r[2] <= b[0] + b[2])
                    .expect("inside a box");
                assert!(owner < 2, "the plain segment has no background");
                let b = boxes[owner];
                assert!(r[0] >= b[0] + side as f32, "{r:?} in {b:?}");
                assert!(r[0] + r[2] <= b[0] + b[2] - side as f32, "{r:?} in {b:?}");
                assert!(r[1] > b[1] && r[1] + r[3] < b[1] + b[3], "{r:?} in {b:?}");
            }
            // Between the two buttons the strip shows through.
            let gap_x = boxes[1][0];
            assert!(
                !chip
                    .iter()
                    .any(|r| r[0] < gap_x + side as f32 && r[0] + r[2] > gap_x - side as f32),
                "space between neighbours"
            );
            // Rounded: the top row is narrower than the middle.
            let first: Vec<&[f32; 4]> = chip.iter().filter(|r| r[0] < boxes[1][0]).collect();
            let middle = first.iter().map(|r| r[3]).fold(0.0, f32::max);
            let top = first.iter().min_by(|a, b| a[1].total_cmp(&b[1])).unwrap();
            let widest = first.iter().map(|r| r[2]).fold(0.0, f32::max);
            assert!(
                middle > 1.0 && top[3] == 1.0 && top[2] < widest,
                "{first:?}"
            );
            // The text is drawn inside the background's side space.
            let texts: Vec<&ChromeText> = items
                .iter()
                .filter_map(|i| match i {
                    ChromeItem::Text(t) if t.text == "abc" => Some(t),
                    _ => None,
                })
                .collect();
            assert_eq!(texts.len(), 3);
            assert_eq!(texts[0].rect[0], boxes[0][0] + (side + pad) as f32);
            assert_eq!(texts[2].rect[0], boxes[2][0] + pad as f32);
            // Hovered: the stronger background, on that segment only.
            let state = ChromeState {
                hover: Some(ChromeHit::Status(l.status[1].0)),
                pressed: None,
            };
            let items = strip_items(&m, &l, &colors, &state, scale, false);
            let hovered: Vec<[f32; 4]> = items
                .iter()
                .filter_map(|i| match i {
                    ChromeItem::Rect { rect, color, .. } if *color == colors.chip_hover => {
                        Some(*rect)
                    }
                    _ => None,
                })
                .collect();
            assert!(!hovered.is_empty());
            assert!(
                hovered
                    .iter()
                    .all(|r| r[0] >= boxes[1][0] && r[0] + r[2] <= boxes[1][0] + boxes[1][2])
            );
        }
        // The background comes from the theme's strip colours.
        let mut c = Colors::default();
        let dark = ChromeColors::from_config(&c);
        c.tab_bar_background = Some(crabitty_config::ColorValue {
            r: 0x20,
            g: 0x40,
            b: 0x60,
        });
        let themed = ChromeColors::from_config(&c);
        assert_ne!(themed.chip, dark.chip);
        assert_eq!(themed.chip, mix(themed.bar, rgba(c.foreground), 0.1));
        assert_ne!(themed.chip, themed.bar);
        assert_ne!(themed.chip_hover, themed.chip);
    }

    #[test]
    fn rounded_fill_keeps_inside_its_box() {
        let mut out = Vec::new();
        rounded(&mut out, [10, 20, 40, 16], 3, [1, 2, 3, 255]);
        assert_eq!(out.len(), 1 + 2 * 3);
        assert_eq!(out[0], solid([10, 23, 40, 10], [1, 2, 3, 255]));
        for i in &out {
            let ChromeItem::Rect { rect, .. } = i else {
                panic!()
            };
            assert!(rect[0] >= 10.0 && rect[0] + rect[2] <= 50.0);
            assert!(rect[1] >= 20.0 && rect[1] + rect[3] <= 36.0);
        }
        let mut out = Vec::new();
        rounded(&mut out, [0, 0, 5, 1], 3, [1, 2, 3, 255]);
        assert_eq!(
            out,
            [solid([0, 0, 5, 1], [1, 2, 3, 255])],
            "too small to round"
        );
    }

    #[test]
    fn floating_indicator_sits_top_right() {
        let (r, items) = floating_indicator("Audit", 800, 1.0, &measure(1.0));
        assert_eq!(r, [800 - 4 - (16 + 10 + 4 + 50), 4, 80, 22]);
        assert_eq!(items[0], solid(r, INDICATOR_BACKGROUND));
        assert_eq!(items.len(), 3);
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
        for (scale, height) in [(1.0f32, 30u32), (1.25, 38), (2.0, 60)] {
            let m = model(2, CaptionMode::System);
            let l = StripLayout::compute(&m, 1000, scale, &measure(scale));
            assert_eq!(l.height(), height, "scale {scale}");
            assert!(l.buttons.is_empty());
            assert_eq!(l.resize_band, 0);
            // "sh" is short: the tab gets the minimum, 14 characters of the
            // chrome font plus three paddings and the close button.
            let w = (140.0 * scale).round() as u32 + 3 * px(10, scale) + px(16, scale);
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

    /// A short title gets the minimum width (scaled with the font), a long
    /// one at most the maximum and its middle cut; the full title is the
    /// tab's tooltip.
    #[test]
    fn tabs_have_a_readable_minimum_and_cut_long_titles_in_the_middle() {
        let mut m = model(2, CaptionMode::System);
        m.tabs[0].title = "~".into();
        m.tabs[0].panes = 3;
        m.tabs[1].title = "a/very/long/path/to/some/project/directory/name".into();
        let l = StripLayout::compute(&m, 2000, 1.0, &measure(1.0));
        assert_eq!(l.tabs[0].1[2], 140 + 30 + 16, "no sliver for `~`");
        assert_eq!(l.labels[0], "~");
        assert_eq!(l.badges[0], 10 + 8 + 6, "a one-digit badge and its gap");
        assert_eq!(l.tabs[1].1[2], 240, "capped");
        let label = &l.labels[1];
        assert!(label.contains('\u{2026}'), "{label}");
        assert!(
            label.ends_with("name") && label.starts_with("a/very"),
            "{label}"
        );
        assert!(label.chars().count() * 10 <= 240 - 46, "{label}");
        assert_eq!(tab_tooltip(&m.tabs[0]), "~ \u{2014} 3 panes");
        // A larger font makes the minimum larger.
        let wide = |s: &str| s.chars().count() as u32 * 15;
        let l = StripLayout::compute(&m, 3000, 1.0, &wide);
        assert_eq!(l.tabs[0].1[2], 210 + 30 + 16);
    }

    #[test]
    fn elide_middle_cases() {
        let w = measure(1.0);
        assert_eq!(elide_middle("abcdef", 60, &w), "abcdef");
        assert_eq!(elide_middle("abcdefgh", 50, &w), "ab\u{2026}gh");
        assert_eq!(elide_middle("abcdefgh", 10, &w), "\u{2026}");
        assert_eq!(elide_middle("abcdefgh", 5, &w), "");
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
        let texts: Vec<&ChromeText> = items
            .iter()
            .filter_map(|i| match i {
                ChromeItem::Text(t) => Some(t),
                _ => None,
            })
            .collect();
        // The pane count is its own badge, then the title.
        assert_eq!(texts[0].text, "2");
        assert_eq!(texts[0].align, TextAlign::Center);
        let text = texts[1];
        assert_eq!(text.text, "sh (zoomed)");
        assert!(
            text.rect[0] + text.rect[2] <= texts[0].rect[0],
            "title before the badge"
        );
        assert_eq!(text.color[3], 153, "unfocused: 60% alpha");
        assert!(items.contains(&solid(l.buttons[2].1, colors.close_hover)));
        let t0 = l.tabs[0].1;
        assert!(items.contains(&solid([t0[0], t0[1], t0[2], 2], colors.accent)));
        let r = l.tabs[1].1;
        assert!(items.contains(&solid([r[0], r[1] + r[3] - 2, r[2] / 2, 2], colors.accent)));
        let items = strip_items(&m, &l, &colors, &state, 1.0, true);
        assert!(!items.contains(&solid(l.strip, colors.bar)));
    }

    // ---------------------------------------------------------------- glass

    fn light_colors() -> Colors {
        Colors {
            foreground: crabitty_config::ColorValue {
                r: 0x30,
                g: 0x28,
                b: 0x24,
            },
            background: crabitty_config::ColorValue {
                r: 0xf8,
                g: 0xf0,
                b: 0xe8,
            },
            ..Colors::default()
        }
    }

    fn alpha_of(a: f32) -> u8 {
        (255.0 * a).round() as u8
    }

    /// Every glass surface lets the backdrop through at its stated alpha;
    /// text and the accent stay opaque; the opaque chrome has no glass.
    #[test]
    fn glass_colours_are_translucent_and_text_stays_opaque() {
        for (c, light) in [(Colors::default(), false), (light_colors(), true)] {
            let solid_colors = ChromeColors::from_config(&c);
            assert_eq!(solid_colors.glass, None);
            let colors = ChromeColors::glass(&c);
            let g = colors.glass.expect("glass colours");
            let fg = rgba(c.foreground);
            assert_eq!(
                g.strip,
                [
                    colors.bar[0],
                    colors.bar[1],
                    colors.bar[2],
                    alpha_of(glass::STRIP)
                ]
            );
            assert_eq!(g.tray[3], alpha_of(glass::TRAY));
            assert_eq!(g.hairline, [fg[0], fg[1], fg[2], alpha_of(glass::HAIRLINE)]);
            assert_eq!(g.chip, [fg[0], fg[1], fg[2], alpha_of(glass::CHIP)]);
            assert_eq!(g.chip_border[3], alpha_of(glass::CHIP_BORDER));
            assert_eq!(g.chip_hover[3], alpha_of(glass::CHIP_HOVER));
            assert_eq!(g.card[3], alpha_of(glass::CARD));
            assert_eq!(g.card_border[3], alpha_of(glass::CARD_BORDER));
            assert_eq!(g.button_hover[3], alpha_of(glass::BUTTON_HOVER));
            assert_eq!(g.tab_edge[3], alpha_of(glass::TAB_EDGE));
            if light {
                // White, not the dark text colour, where glass catches light.
                assert_eq!(g.tab, [255, 255, 255, alpha_of(glass::TAB_LIGHT)]);
                assert_eq!(
                    g.tab_hover,
                    [255, 255, 255, alpha_of(glass::TAB_HOVER_LIGHT)]
                );
                assert_eq!(&g.tab_edge[..3], [255, 255, 255]);
            } else {
                assert_eq!(g.tab, [fg[0], fg[1], fg[2], alpha_of(glass::TAB)]);
                assert_eq!(
                    g.tab_hover,
                    [fg[0], fg[1], fg[2], alpha_of(glass::TAB_HOVER)]
                );
                assert_eq!(&g.tab_edge[..3], &fg[..3]);
            }
            for (row, a) in g.glow.iter().zip(glass::GLOW) {
                assert_eq!(
                    *row,
                    [
                        colors.accent[0],
                        colors.accent[1],
                        colors.accent[2],
                        alpha_of(a)
                    ]
                );
            }
            assert!(
                glass::GLOW.windows(2).all(|w| w[0] > w[1]),
                "the glow fades"
            );
            for surface in [
                g.strip,
                g.hairline,
                g.tab,
                g.tab_edge,
                g.tab_hover,
                g.button_hover,
                g.chip,
                g.chip_border,
                g.chip_hover,
                g.tray,
                g.card,
                g.card_border,
            ] {
                assert!(surface[3] < 255 && surface[3] > 0, "{surface:?}");
            }
            for text in [
                colors.active_fg,
                colors.inactive_fg,
                colors.accent,
                colors.warning,
                colors.error,
            ] {
                assert_eq!(text[3], 255);
            }
            // The quieter text is nearer the text colour than on the bar.
            assert_eq!(
                colors.inactive_fg,
                mix(
                    solid_colors.inactive_fg,
                    solid_colors.active_fg,
                    glass::TEXT
                )
            );
            // Everything else is the opaque chrome's.
            assert_eq!(
                ChromeColors {
                    glass: None,
                    inactive_fg: solid_colors.inactive_fg,
                    ..colors
                },
                solid_colors
            );
        }
    }

    fn rects(items: &[ChromeItem]) -> Vec<([f32; 4], [u8; 4])> {
        items
            .iter()
            .filter_map(|i| match i {
                ChromeItem::Rect { rect, color, .. } => Some((*rect, *color)),
                _ => None,
            })
            .collect()
    }

    /// The strip of the review pictures: three tabs, the second selected,
    /// two clickable status items, one of them a warning.
    fn glass_model() -> ChromeModel {
        let mut m = model(3, CaptionMode::System);
        m.active = 1;
        m.status = vec![
            segment("main", 0, true),
            StatusChrome {
                tone: Tone::Warning,
                ..segment("3 behind", 1, true)
            },
        ];
        m
    }

    /// A glass strip: the tinted bar and its bottom line first, the
    /// selected tab a pane with the accent bar, a fading glow under it and
    /// side edges, bordered status items, nothing opaque but text, icons
    /// and the accent bar, and everything inside the strip.
    #[test]
    fn glass_strip_is_tinted_with_a_glowing_selected_tab() {
        for scale in [1.0f32, 1.25, 2.0] {
            let m = glass_model();
            let l = StripLayout::compute(&m, (1000.0 * scale) as u32, scale, &measure(scale));
            let colors = ChromeColors::glass(&Colors::default());
            let g = colors.glass.unwrap();
            let items = strip_items(&m, &l, &colors, &ChromeState::default(), scale, false);
            let line = px(1, scale).max(1);
            let [sx, sy, sw, sh] = l.strip;
            assert_eq!(items[0], solid(l.strip, g.strip));
            assert_eq!(items[1], solid([sx, sy + sh - line, sw, line], g.hairline));
            let r = l.tabs[1].1;
            let bar = px(metrics::ACCENT_BAR, scale);
            assert!(items.contains(&solid(r, g.tab)));
            assert!(items.contains(&solid([r[0], r[1], r[2], bar], colors.accent)));
            for (k, color) in g.glow.iter().enumerate() {
                let y = r[1] + bar + k as u32 * line;
                assert!(
                    items.contains(&solid([r[0], y, r[2], line], *color)),
                    "row {k}"
                );
            }
            let edge_h = r[3] - bar;
            assert!(items.contains(&solid([r[0], r[1] + bar, line, edge_h], g.tab_edge)));
            assert!(items.contains(&solid(
                [r[0] + r[2] - line, r[1] + bar, line, edge_h],
                g.tab_edge
            )));
            let solid_colors = ChromeColors::from_config(&Colors::default());
            for (rect, color) in rects(&items) {
                assert!(
                    color[3] < 255 || color == colors.accent,
                    "an opaque rectangle {rect:?} {color:?} at scale {scale}"
                );
                assert_ne!(color, solid_colors.bar);
                assert!(rect[0] >= sx as f32 && rect[0] + rect[2] <= (sx + sw) as f32);
                assert!(rect[1] >= sy as f32 && rect[1] + rect[3] <= (sy + sh) as f32);
            }
            // Text and icons: the same as on the opaque strip, and opaque.
            let plain = strip_items(&m, &l, &solid_colors, &ChromeState::default(), scale, false);
            let texts = |items: &[ChromeItem]| -> Vec<(String, [f32; 4])> {
                items
                    .iter()
                    .filter_map(|i| match i {
                        ChromeItem::Text(t) => Some((t.text.clone(), t.rect)),
                        ChromeItem::Icon { rect, .. } => Some((String::new(), *rect)),
                        ChromeItem::Rect { .. } => None,
                    })
                    .collect()
            };
            assert_eq!(texts(&items), texts(&plain));
            for i in &items {
                match i {
                    ChromeItem::Text(t) => assert_eq!(t.color[3], 255, "{}", t.text),
                    ChromeItem::Icon { color, .. } => assert_eq!(color[3], 255),
                    ChromeItem::Rect { .. } => {}
                }
            }
            // A warning shows in its item's border.
            let warn = tint(colors.warning, glass::CHIP_TONE_BORDER);
            let warning_box = rectf(l.status[1].1);
            let borders: Vec<[f32; 4]> = rects(&items)
                .into_iter()
                .filter(|(_, c)| *c == warn)
                .map(|(r, _)| r)
                .collect();
            assert!(!borders.is_empty());
            assert!(
                borders
                    .iter()
                    .all(|b| b[0] >= warning_box[0]
                        && b[0] + b[2] <= warning_box[0] + warning_box[2])
            );
            assert!(rects(&items).iter().any(|(_, c)| *c == g.chip_border));
        }
    }

    /// What glass costs: the rectangles a frame of the strip draws beyond
    /// the opaque strip's, for three tabs and two status items.
    #[test]
    fn glass_strip_rectangle_count() {
        let m = glass_model();
        let count = |scale: f32, colors: &ChromeColors| {
            let l = StripLayout::compute(&m, (1000.0 * scale) as u32, scale, &measure(scale));
            let items = strip_items(&m, &l, colors, &ChromeState::default(), scale, false);
            (rects(&items).len(), items.len())
        };
        let c = Colors::default();
        let (solid_colors, glass_colors) = (ChromeColors::from_config(&c), ChromeColors::glass(&c));
        let extra = |scale: f32| {
            let (plain, plain_all) = count(scale, &solid_colors);
            let (glass, glass_all) = count(scale, &glass_colors);
            assert_eq!(
                glass_all - plain_all,
                glass - plain,
                "only rectangles are added"
            );
            glass - plain
        };
        // The bottom line (1), the glow (6) and the side edges (2), and
        // per status item its border: 8 pieces at scale 1, 16 at scale 2.
        assert_eq!(extra(1.0), 1 + 6 + 2 + 2 * 8);
        assert_eq!(extra(2.0), 1 + 6 + 2 + 2 * 14);
    }

    /// The outline is the fill's rim: inside the fill, no piece over
    /// another (a translucent colour must not blend into itself), and
    /// every pixel of the fill that touches the outside is in it.
    #[test]
    fn rounded_outline_is_the_rim_of_the_fill() {
        let paint = |items: &[ChromeItem]| {
            let mut grid = vec![[0u8; 64]; 40];
            for (r, _) in rects(items) {
                let (x, y) = (r[0] as usize, r[1] as usize);
                for row in &mut grid[y..y + r[3] as usize] {
                    for cell in &mut row[x..x + r[2] as usize] {
                        *cell += 1;
                    }
                }
            }
            grid
        };
        for (r, radius, t) in [
            ([4u32, 4, 40, 18], 3u32, 1u32),
            ([4, 4, 40, 18], 6, 2),
            ([4, 4, 40, 18], 4, 1),
            ([4, 4, 40, 18], 5, 1),
            ([4, 4, 12, 12], 6, 1),
            ([4, 4, 30, 9], 8, 1),
            ([4, 4, 40, 18], 0, 1),
            ([4, 4, 40, 18], 1, 1),
            ([4, 4, 40, 18], 2, 2),
            ([4, 4, 50, 30], 8, 3),
        ] {
            let (mut fill, mut rim) = (Vec::new(), Vec::new());
            rounded(&mut fill, r, radius, [1, 1, 1, 9]);
            rounded_outline(&mut rim, r, radius, t, [1, 1, 1, 9]);
            let (fill, rim) = (paint(&fill), paint(&rim));
            for y in 1..39 {
                for x in 1..63 {
                    let what = format!("{r:?} radius {radius} border {t} at {x},{y}");
                    assert!(rim[y][x] <= 1, "pieces overlap: {what}");
                    assert!(rim[y][x] <= fill[y][x], "outside the fill: {what}");
                    let edge = fill[y][x] == 1
                        && (fill[y - 1][x] == 0
                            || fill[y + 1][x] == 0
                            || fill[y][x - 1] == 0
                            || fill[y][x + 1] == 0);
                    if edge {
                        assert_eq!(rim[y][x], 1, "a gap in the rim: {what}");
                    }
                }
            }
        }
        // Too small for a border: nothing.
        let mut out = Vec::new();
        rounded_outline(&mut out, [0, 0, 1, 1], 3, 1, [1, 1, 1, 9]);
        assert!(out.is_empty());
    }

    // ---------------------------------------------------------------- toast

    /// The pill sits at the bottom centre, a cell height above the edge,
    /// as wide as its text needs; a narrow area cuts it; below four cells
    /// of text, or without the height, there is none.
    #[test]
    fn toast_sits_bottom_centre_and_gives_way_in_a_small_area() {
        let cell = (10, 16);
        // 16 + 2 * 4 high, 12 + 5 at each end.
        let r = toast_rect([0, 30, 800, 400], cell, 60).unwrap();
        assert_eq!(r, [(800 - 94) / 2, 30 + 400 - 16 - 24, 94, 24]);
        // An area with an offset keeps the pill inside it.
        let r = toast_rect([100, 0, 300, 200], cell, 60).unwrap();
        assert_eq!(r, [100 + (300 - 94) / 2, 200 - 16 - 24, 94, 24]);
        // Text wider than the area: a cell stays free on each side.
        let r = toast_rect([0, 0, 200, 100], cell, 330).unwrap();
        assert_eq!(r, [10, 100 - 16 - 24, 180, 24]);
        // Four cells of text and the ends just fit; one pixel less does not.
        let least = 2 * 10 + 2 * 17 + 4 * 10;
        assert!(toast_rect([0, 0, least, 100], cell, 330).is_some());
        assert_eq!(toast_rect([0, 0, least - 1, 100], cell, 330), None);
        // The pill and the space under it need 40 pixels of height.
        assert!(toast_rect([0, 0, 800, 40], cell, 60).is_some());
        assert_eq!(toast_rect([0, 0, 800, 39], cell, 60), None);
        assert_eq!(toast_rect([0, 0, 0, 0], cell, 60), None);
        // Twice the scale, twice the size.
        let r = toast_rect([0, 0, 1600, 800], (20, 32), 120).unwrap();
        assert_eq!(r, [(1600 - 188) / 2, 800 - 32 - 48, 188, 48]);
    }

    /// Solid: the bar colour and the divider colour, opaque. Glass: the
    /// bar colour nearly opaque, a faint border and the accent line. The
    /// text is opaque, centred between the round ends, in both.
    #[test]
    fn toast_is_a_bordered_pill_with_an_accent_line_on_glass() {
        let c = Colors::default();
        let pill = [100, 50, 94, 24];
        for scale in [1.0f32, 2.0] {
            let solid_colors = ChromeColors::from_config(&c);
            let items = toast_items("Copied", pill, 10, &solid_colors, scale);
            let all = rects(&items);
            assert!(
                all.iter()
                    .all(|(_, color)| *color == solid_colors.bar || *color == solid_colors.divider),
                "{all:?}"
            );
            assert!(all.iter().any(|(_, color)| *color == solid_colors.divider));
            // Inside the pill, and rounded: the top row is the narrowest.
            for (r, _) in &all {
                assert!(r[0] >= 100.0 && r[0] + r[2] <= 194.0, "{r:?}");
                assert!(r[1] >= 50.0 && r[1] + r[3] <= 74.0, "{r:?}");
            }
            let fill: Vec<_> = all
                .iter()
                .filter(|(_, color)| *color == solid_colors.bar)
                .collect();
            let top = fill.iter().find(|(r, _)| r[1] == 50.0).unwrap();
            assert!(top.0[2] < 94.0 && top.0[3] == 1.0, "{top:?}");
            let text = items
                .iter()
                .find_map(|i| match i {
                    ChromeItem::Text(t) => Some(t),
                    _ => None,
                })
                .expect("the text");
            assert_eq!(text.text, "Copied");
            assert_eq!(text.rect, [117.0, 50.0, 60.0, 24.0]);
            assert_eq!(text.align, TextAlign::Center);
            assert_eq!(text.color, solid_colors.active_fg);
            assert_eq!(text.color[3], 255);

            let glass_colors = ChromeColors::glass(&c);
            let g = glass_colors.glass.unwrap();
            assert_eq!(g.toast[..3], glass_colors.bar[..3]);
            assert_eq!(g.toast[3], alpha_of(glass::OVERLAY));
            assert_eq!(g.toast_border[3], alpha_of(glass::OVERLAY_BORDER));
            let items = toast_items("Copied", pill, 10, &glass_colors, scale);
            let all = rects(&items);
            let accent: Vec<_> = all
                .iter()
                .filter(|(_, color)| *color == glass_colors.accent)
                .collect();
            let line = px(1, scale) as f32;
            let bar = px(metrics::ACCENT_BAR, scale) as f32;
            assert_eq!(accent.len(), 1, "{all:?}");
            assert_eq!(
                accent[0].0,
                [112.0, 74.0 - line - bar, 70.0, bar],
                "between the round ends, inside the border"
            );
            assert!(all.iter().any(|(_, color)| *color == g.toast));
            assert!(all.iter().any(|(_, color)| *color == g.toast_border));
            assert!(
                all.iter().all(|(_, color)| *color == g.toast
                    || *color == g.toast_border
                    || *color == glass_colors.accent),
                "{all:?}"
            );
        }
    }

    // ------------------------------------------------------- icons in pills

    fn icons_of(items: &[ChromeItem]) -> Vec<(ChromeIcon, [f32; 4], [u8; 4])> {
        items
            .iter()
            .filter_map(|i| match i {
                ChromeItem::Icon { icon, rect, color } => Some((*icon, *rect, *color)),
                _ => None,
            })
            .collect()
    }

    /// An icon without text is a square-ish pill: padding on both sides of
    /// the icon, no room for text; with text the gap after the icon.
    /// Broken, an icon-only pill would keep room for words it does not
    /// show, or its icon would sit off its middle.
    #[test]
    fn an_icon_only_pill_is_square_ish() {
        for scale in [1.0f32, 1.5, 2.0] {
            let pad = px(metrics::STATUS_PADDING, scale);
            let side = px(metrics::PILL_ICON, scale);
            let margin = px(metrics::STATUS_GAP, scale) / 2;
            let alone = StatusChrome {
                icon: Some(PillIcon::plain(ChromeIcon::Shield)),
                ..segment("", 0, true)
            };
            let worded = StatusChrome {
                icon: Some(PillIcon::plain(ChromeIcon::Shield)),
                ..segment("on", 0, true)
            };
            let text = (20.0 * scale).round() as u32;
            assert_eq!(
                pill_width(&alone, scale, &measure(scale)),
                2 * pad + 2 * margin + side
            );
            assert_eq!(
                pill_width(&worded, scale, &measure(scale)),
                2 * pad + 2 * margin + side + pad / 2 + text
            );
            let mut m = model(1, CaptionMode::System);
            m.status = vec![alone];
            let l = StripLayout::compute(&m, (1000.0 * scale) as u32, scale, &measure(scale));
            let colors = ChromeColors::from_config(&Colors::default());
            let items = strip_items(&m, &l, &colors, &ChromeState::default(), scale, false);
            let r = rectf(l.status[0].1);
            // The pill's own icon: the strip has others (a tab's close
            // button, the new-tab button).
            let icons: Vec<_> = icons_of(&items)
                .into_iter()
                .filter(|(_, b, _)| b[0] >= r[0] && b[0] + b[2] <= r[0] + r[2])
                .collect();
            assert_eq!(icons.len(), 1);
            let (_, b, _) = icons[0];
            let left = b[0] - r[0];
            let right = r[0] + r[2] - (b[0] + b[2]);
            assert!((left - right).abs() <= 1.0, "{left} {right}");
            assert!(
                !items.iter().any(|i| matches!(i, ChromeItem::Text(t) if t.rect[0] >= r[0] && t.rect[0] < r[0] + r[2])),
                "no text item"
            );
        }
    }

    /// The robot a plugin names is two icons in the same box: its head in
    /// the pill's colour, its eyes in the accent. Every name of the
    /// plugins' list maps to a shape, never the eye. Broken, the robot
    /// would lose its second colour, or a plugin could name the eye.
    #[test]
    fn the_robot_is_two_layers_and_the_list_maps_to_shapes() {
        use crate::plugins::StatusIcon as S;
        let robot = status_icon(S::Robot);
        assert_eq!(robot.icon, ChromeIcon::Robot);
        assert_eq!(robot.over, Some((ChromeIcon::RobotEyes, IconColor::Accent)));
        for (named, shape) in [
            (S::Check, ChromeIcon::Check),
            (S::Cross, ChromeIcon::Cross),
            (S::Shield, ChromeIcon::Shield),
            (S::Record, ChromeIcon::Record),
            (S::Plug, ChromeIcon::Plug),
            (S::People, ChromeIcon::People),
            (S::Lock, ChromeIcon::Lock),
            (S::Alert, ChromeIcon::Alert),
            (S::Bell, ChromeIcon::Bell),
            (S::Search, ChromeIcon::Search),
            (S::Branch, ChromeIcon::Branch),
        ] {
            assert_eq!(status_icon(named), PillIcon::plain(shape));
        }
        let mut m = model(1, CaptionMode::System);
        m.status = vec![StatusChrome {
            icon: Some(robot),
            ..segment("2", 0, true)
        }];
        let l = StripLayout::compute(&m, 1000, 1.0, &measure(1.0));
        let colors = ChromeColors::from_config(&Colors::default());
        let items = strip_items(&m, &l, &colors, &ChromeState::default(), 1.0, false);
        let icons = icons_of(&items);
        let head = icons.iter().find(|i| i.0 == ChromeIcon::Robot).unwrap();
        let eyes = icons.iter().find(|i| i.0 == ChromeIcon::RobotEyes).unwrap();
        assert_eq!(head.1, eyes.1, "the same box");
        let behind = colors.behind_pill(true);
        assert_eq!(
            eyes.2,
            colors.icon_color(IconColor::Accent, colors.inactive_fg, behind)
        );
        let at = |icon| icons.iter().position(|i| i.0 == icon).unwrap();
        assert!(
            at(ChromeIcon::Robot) < at(ChromeIcon::RobotEyes),
            "eyes over"
        );
    }

    /// While an agent waits the robot's pill is in the warning tone: the
    /// robot is amber, keeps its count, and carries a dot in the error
    /// colour in the same box, drawn last. A robot in a normal pill has no
    /// dot, and neither has any other icon in a warning pill. Broken, a
    /// waiting agent would look like a running one, or every amber pill
    /// would grow a dot.
    #[test]
    fn a_waiting_robot_carries_a_dot_in_the_error_colour() {
        use crate::plugins::StatusIcon as S;
        let colors = ChromeColors::from_config(&Colors::default());
        let draw = |icon: PillIcon, tone: Tone| {
            let mut m = model(1, CaptionMode::System);
            m.status = vec![StatusChrome {
                tone,
                icon: Some(icon),
                ..segment("15", 0, true)
            }];
            let l = StripLayout::compute(&m, 1000, 1.0, &measure(1.0));
            let r = rectf(l.status[0].1);
            let items = strip_items(&m, &l, &colors, &ChromeState::default(), 1.0, false);
            icons_of(&items)
                .into_iter()
                .filter(|(_, b, _)| b[0] >= r[0] && b[0] + b[2] <= r[0] + r[2])
                .collect::<Vec<_>>()
        };
        let behind = colors.behind_pill(true);
        for tone in [Tone::Warning, Tone::Error] {
            let icons = draw(status_icon(S::Robot), tone);
            let shapes: Vec<_> = icons.iter().map(|i| i.0).collect();
            assert_eq!(
                shapes,
                [ChromeIcon::Robot, ChromeIcon::RobotEyes, ChromeIcon::Badge],
                "{tone:?}"
            );
            assert_eq!(icons[0].1, icons[2].1, "the same box");
            assert_eq!(
                icons[0].2,
                colors.icon_color(IconColor::Text, colors.tone_color(tone), behind)
            );
            assert_eq!(
                icons[2].2,
                colors.icon_color(IconColor::Error, colors.tone_color(tone), behind)
            );
        }
        for tone in [Tone::Normal, Tone::Accent] {
            let icons = draw(status_icon(S::Robot), tone);
            assert!(!icons.iter().any(|i| i.0 == ChromeIcon::Badge), "{tone:?}");
        }
        for named in [S::Shield, S::Alert, S::Cross, S::Record, S::Plug] {
            let icons = draw(status_icon(named), Tone::Warning);
            assert_eq!(icons.len(), 1, "{named:?}");
        }
    }

    /// The success colour is the theme's palette colour 2; an icon colour
    /// that does not reach 3 to 1 against the pill is raised, one that
    /// does is kept; text keeps its own colour. Broken, a check mark would
    /// vanish on a theme whose green is near the strip, or the text would
    /// change colour with the icons.
    #[test]
    fn icon_colours_reach_three_to_one_and_text_is_left_alone() {
        let mut c = Colors::default();
        c.palette[2] = crabitty_config::ColorValue {
            r: 0x12,
            g: 0x34,
            b: 0x56,
        };
        let colors = ChromeColors::from_config(&c);
        assert_eq!(colors.success, [0x12, 0x34, 0x56, 255]);
        let rgb = |c: [u8; 4]| crabitty_render::Rgb::new(c[0], c[1], c[2]);
        let behind = colors.behind_pill(true);
        // A colour as dark as the strip is raised to 3 to 1.
        let dark = [behind[0], behind[1], behind[2], 255];
        let raised = colors.icon_color(IconColor::Text, dark, behind);
        assert!(crabitty_render::contrast_ratio(rgb(raised), rgb(behind)) >= 3.0);
        // One that reads is kept.
        let white = [255, 255, 255, 255];
        let on_dark = colors.icon_color(IconColor::Text, white, [0, 0, 0, 255]);
        assert_eq!(on_dark, white);
        // In a strip: the warning pill's text is the warning colour as it
        // is; its icon at least 3 to 1.
        c.palette[3] = crabitty_config::ColorValue {
            r: c.background.r,
            g: c.background.g,
            b: c.background.b,
        };
        let colors = ChromeColors::from_config(&c);
        let mut m = model(1, CaptionMode::System);
        m.status = vec![StatusChrome {
            tone: Tone::Warning,
            icon: Some(PillIcon::plain(ChromeIcon::Alert)),
            ..segment("look", 0, true)
        }];
        let l = StripLayout::compute(&m, 1000, 1.0, &measure(1.0));
        let items = strip_items(&m, &l, &colors, &ChromeState::default(), 1.0, false);
        let text = items
            .iter()
            .find_map(|i| match i {
                ChromeItem::Text(t) if t.text == "look" => Some(t.color),
                _ => None,
            })
            .unwrap();
        assert_eq!(text, colors.warning, "text unchanged");
        let (_, _, icon) = icons_of(&items)[0];
        assert!(
            crabitty_render::contrast_ratio(rgb(icon), rgb(colors.behind_pill(true))) >= 3.0,
            "{icon:?}"
        );
        // Only the robot carries the dot.
        assert!(!icons_of(&items).iter().any(|i| i.0 == ChromeIcon::Badge));
    }
}
