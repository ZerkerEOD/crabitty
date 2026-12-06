//! The drawn caption's non-client logic (daily-driver spec 4.4, 4.5; ADR
//! 0110). Pure code: the Win32 layer feeds it message parameters and the
//! core's [`ChromeHit`], and applies what it returns.
//!
//! Sources (Microsoft Learn, read 2026-11-16):
//! - "WM_NCCALCSIZE": with `wParam` TRUE, `rgrc[0]` holds the proposed
//!   window rectangle on entry and must hold the client rectangle on
//!   return; returning 0 after adjusting it keeps that client area.
//! - "Custom Window Frame Using DWM": removing the standard frame by
//!   handling `WM_NCCALCSIZE`, extending the frame into the client area
//!   with `DwmExtendFrameIntoClientArea`, and doing our own `WM_NCHITTEST`.
//! - "Support snap layouts for desktop apps on Windows 11": returning
//!   `HTMAXBUTTON` from `WM_NCHITTEST` over the maximise button shows the
//!   snap flyout on hover.
//! - "WM_NCHITTEST": the `HT*` return values used below.
//! - "GetSystemMetricsForDpi": `SM_CYFRAME`, `SM_CXFRAME`,
//!   `SM_CXPADDEDBORDER`.
//!
//! A maximised window's rectangle extends past the monitor's work area by
//! the frame thickness on every side (the standard frame is outside the
//! monitor); with the top frame removed, the client area would start
//! above the monitor's top, so it is inset by the frame thickness there
//! (spec 4.5: `SM_CYFRAME + SM_CXPADDEDBORDER`).

use crabitty_core::chrome::{CaptionButton, ChromeHit, Edge};

/// `WM_NCHITTEST` results (Microsoft Learn, "WM_NCHITTEST").
#[allow(dead_code)] // the documented table, partly used
pub(crate) mod ht {
    pub(crate) const NOWHERE: u32 = 0;
    pub(crate) const CLIENT: u32 = 1;
    pub(crate) const CAPTION: u32 = 2;
    pub(crate) const MINBUTTON: u32 = 8;
    pub(crate) const MAXBUTTON: u32 = 9;
    pub(crate) const LEFT: u32 = 10;
    pub(crate) const RIGHT: u32 = 11;
    pub(crate) const TOP: u32 = 12;
    pub(crate) const TOPLEFT: u32 = 13;
    pub(crate) const TOPRIGHT: u32 = 14;
    pub(crate) const BOTTOM: u32 = 15;
    pub(crate) const BOTTOMLEFT: u32 = 16;
    pub(crate) const BOTTOMRIGHT: u32 = 17;
    pub(crate) const CLOSE: u32 = 20;
}

/// The hit-test code for what the core says is at a client point.
///
/// Tabs, the new-tab button, the profile drop-down and the status bar are
/// ours (`HTCLIENT`, so the core receives the mouse as client input); the empty
/// strip is the caption (move, double-click maximises, right click opens
/// the system menu: all from `DefWindowProc`); the three window buttons are
/// their `HT*` codes so Windows 11 shows the snap flyout over maximise.
pub(crate) fn hit_code(hit: ChromeHit) -> u32 {
    match hit {
        ChromeHit::Client
        | ChromeHit::Tab(_)
        | ChromeHit::TabClose(_)
        | ChromeHit::NewTab
        | ChromeHit::ProfileMenu
        | ChromeHit::Status(_)
        | ChromeHit::Indicator
        | ChromeHit::Bar(_) => ht::CLIENT,
        ChromeHit::Drag => ht::CAPTION,
        ChromeHit::Caption(CaptionButton::Minimize) => ht::MINBUTTON,
        ChromeHit::Caption(CaptionButton::Maximize) => ht::MAXBUTTON,
        ChromeHit::Caption(CaptionButton::Close) => ht::CLOSE,
        ChromeHit::Resize(Edge::Top) => ht::TOP,
        ChromeHit::Resize(Edge::TopLeft) => ht::TOPLEFT,
        ChromeHit::Resize(Edge::TopRight) => ht::TOPRIGHT,
    }
}

/// The caption button behind a hit-test code, if any.
pub(crate) fn button_for_code(code: u32) -> Option<CaptionButton> {
    match code {
        ht::MINBUTTON => Some(CaptionButton::Minimize),
        ht::MAXBUTTON => Some(CaptionButton::Maximize),
        ht::CLOSE => Some(CaptionButton::Close),
        _ => None,
    }
}

/// What `WM_NCHITTEST` returns.
///
/// `default` is `DefWindowProc`'s answer for the point (it knows the left,
/// right and bottom resize borders we kept); `y` is the point's client
/// row in physical pixels; `core` asks the core's `chrome_hit` for client
/// points. Without a drawn caption (`window.decorations = "none"`, spec
/// 4.5) the core's strip may be hidden: the top `band` rows then still
/// resize, so the window keeps a top border (unless maximised or full
/// screen, `band` 0).
pub(crate) fn nc_hit(
    default: u32,
    x: i32,
    y: i32,
    width: i32,
    band: i32,
    core: impl FnOnce() -> ChromeHit,
) -> u32 {
    if default != ht::CLIENT {
        return default;
    }
    let hit = core();
    // A status bar at the top of a window without a strip is the client's,
    // except in the band, which resizes as without the bar.
    if matches!(hit, ChromeHit::Client | ChromeHit::Bar(_)) && band > 0 && y >= 0 && y < band {
        // The core's strip did not claim the band (it is hidden).
        return if x < band {
            ht::TOPLEFT
        } else if x >= width - band {
            ht::TOPRIGHT
        } else {
            ht::TOP
        };
    }
    hit_code(hit)
}

/// How the window frame is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameState {
    /// A normal or snapped window.
    Normal,
    /// Maximised: the frame lies outside the monitor.
    Maximized,
    /// Full screen: no frame at all (the window covers the monitor).
    Fullscreen,
}

/// The client rectangle's top for `WM_NCCALCSIZE`, given the proposed
/// window top (before `DefWindowProc`) and the frame thickness at the
/// window's DPI (`SM_CYFRAME + SM_CXPADDEDBORDER`). Left, right and bottom
/// keep `DefWindowProc`'s values (the resize borders and shadow stay).
pub(crate) fn client_top(window_top: i32, state: FrameState, frame: i32) -> i32 {
    match state {
        FrameState::Normal | FrameState::Fullscreen => window_top,
        FrameState::Maximized => window_top + frame.max(0),
    }
}

/// The top resize band in client pixels when the core's strip is hidden
/// (4 logical pixels, as the core's own band, spec 4.2).
pub(crate) fn top_band(state: FrameState, scale: f32) -> i32 {
    match state {
        FrameState::Normal => {
            crabitty_core::chrome::px(crabitty_core::chrome::metrics::RESIZE_BAND, scale) as i32
        }
        FrameState::Maximized | FrameState::Fullscreen => 0,
    }
}

/// Hover and press of the drawn caption buttons, tracked from non-client
/// messages (spec 4.5: `DefWindowProc` would draw the legacy buttons on
/// `WM_NCLBUTTONDOWN` over `HTMAXBUTTON`, so the shell handles
/// `WM_NCMOUSEMOVE`, `WM_NCLBUTTONDOWN`/`UP` and `WM_NCMOUSELEAVE` for the
/// three buttons itself).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ButtonTracker {
    /// The button under the pointer.
    pub hover: Option<CaptionButton>,
    /// The button pressed (left button down on it, not yet released).
    pub pressed: Option<CaptionButton>,
}

/// A caption-button event's outcome.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Tracked {
    /// The hover or press state changed (tell the core).
    pub changed: bool,
    /// The message was ours (do not pass it to `DefWindowProc`).
    pub consumed: bool,
    /// A click completed on this button: run its action.
    pub clicked: Option<CaptionButton>,
}

impl ButtonTracker {
    fn set(&mut self, hover: Option<CaptionButton>, pressed: Option<CaptionButton>) -> bool {
        let changed = self.hover != hover || self.pressed != pressed;
        self.hover = hover;
        self.pressed = pressed;
        changed
    }

    /// `WM_NCMOUSEMOVE` with its hit-test code.
    pub(crate) fn nc_move(&mut self, code: u32) -> Tracked {
        let b = button_for_code(code);
        Tracked {
            changed: self.set(b, self.pressed),
            consumed: b.is_some(),
            clicked: None,
        }
    }

    /// `WM_NCLBUTTONDOWN` (or `WM_NCLBUTTONDBLCLK`) with its hit-test code.
    pub(crate) fn nc_down(&mut self, code: u32) -> Tracked {
        let b = button_for_code(code);
        let changed = match b {
            Some(_) => self.set(b, b),
            None => self.set(self.hover, None),
        };
        Tracked {
            changed,
            consumed: b.is_some(),
            clicked: None,
        }
    }

    /// `WM_NCLBUTTONUP` with its hit-test code: a click when released over
    /// the button that was pressed.
    pub(crate) fn nc_up(&mut self, code: u32) -> Tracked {
        let b = button_for_code(code);
        let clicked = match (self.pressed, b) {
            (Some(p), Some(r)) if p == r => Some(p),
            _ => None,
        };
        Tracked {
            changed: self.set(b, None),
            consumed: b.is_some() || clicked.is_some(),
            clicked,
        }
    }

    /// `WM_NCMOUSELEAVE`, or the pointer moved into the client area.
    pub(crate) fn leave(&mut self) -> Tracked {
        Tracked {
            changed: self.set(None, None),
            consumed: false,
            clicked: None,
        }
    }
}

/// `WM_GETMINMAXINFO`'s minimum track size: room for the caption buttons,
/// one tab and the drag area, and two text rows (our choice), in physical
/// pixels at `scale`.
pub(crate) fn min_track_size(scale: f32) -> (i32, i32) {
    use crabitty_core::chrome::{metrics, px};
    let w = 3 * px(metrics::BUTTON_WIDTH, scale)
        + px(metrics::TAB_MIN_WIDTH, scale)
        + px(metrics::NEW_TAB_WIDTH, scale)
        + px(metrics::PROFILE_MENU_WIDTH, scale)
        + px(metrics::DRAG_MIN_WIDTH, scale);
    let h = px(metrics::CAPTION_HEIGHT, scale) + px(48, scale);
    (w as i32, h as i32)
}

/// `MARGINS` for `DwmExtendFrameIntoClientArea` (left, right, top,
/// bottom): the whole window when a system backdrop is on (spec 16:
/// margins −1, so the backdrop shows wherever our surface is
/// translucent); otherwise one pixel at the top, which keeps DWM's frame
/// (and so its shadow) while our surface covers that pixel (our choice).
pub(crate) fn frame_margins(backdrop: bool) -> [i32; 4] {
    if backdrop { [-1; 4] } else { [0, 0, 1, 0] }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_core::layout::TabId;

    #[test]
    fn hit_codes_follow_the_spec_table() {
        assert_eq!(hit_code(ChromeHit::Drag), ht::CAPTION);
        assert_eq!(
            hit_code(ChromeHit::Caption(CaptionButton::Maximize)),
            ht::MAXBUTTON
        );
        assert_eq!(
            hit_code(ChromeHit::Caption(CaptionButton::Minimize)),
            ht::MINBUTTON
        );
        assert_eq!(
            hit_code(ChromeHit::Caption(CaptionButton::Close)),
            ht::CLOSE
        );
        assert_eq!(hit_code(ChromeHit::Resize(Edge::Top)), ht::TOP);
        assert_eq!(hit_code(ChromeHit::Resize(Edge::TopLeft)), ht::TOPLEFT);
        assert_eq!(hit_code(ChromeHit::Resize(Edge::TopRight)), ht::TOPRIGHT);
        let t = TabId(7);
        for h in [
            ChromeHit::Client,
            ChromeHit::Tab(t),
            ChromeHit::TabClose(t),
            ChromeHit::NewTab,
            ChromeHit::ProfileMenu,
        ] {
            assert_eq!(hit_code(h), ht::CLIENT, "{h:?}");
        }
        for b in [
            CaptionButton::Minimize,
            CaptionButton::Maximize,
            CaptionButton::Close,
        ] {
            assert_eq!(button_for_code(hit_code(ChromeHit::Caption(b))), Some(b));
        }
        assert_eq!(button_for_code(ht::CAPTION), None);
    }

    #[test]
    fn borders_from_def_window_proc_win() {
        for code in [
            ht::LEFT,
            ht::RIGHT,
            ht::BOTTOM,
            ht::BOTTOMLEFT,
            ht::BOTTOMRIGHT,
        ] {
            let r = nc_hit(code, 0, 500, 800, 4, || panic!("core not asked"));
            assert_eq!(r, code);
        }
    }

    #[test]
    fn client_points_ask_the_core() {
        let r = nc_hit(ht::CLIENT, 10, 10, 800, 4, || ChromeHit::Drag);
        assert_eq!(r, ht::CAPTION);
        // A hidden strip: the top band still resizes.
        assert_eq!(
            nc_hit(ht::CLIENT, 400, 2, 800, 4, || ChromeHit::Client),
            ht::TOP
        );
        assert_eq!(
            nc_hit(ht::CLIENT, 1, 2, 800, 4, || ChromeHit::Client),
            ht::TOPLEFT
        );
        assert_eq!(
            nc_hit(ht::CLIENT, 798, 2, 800, 4, || ChromeHit::Client),
            ht::TOPRIGHT
        );
        assert_eq!(
            nc_hit(ht::CLIENT, 400, 4, 800, 4, || ChromeHit::Client),
            ht::CLIENT
        );
        // Maximised: no band.
        assert_eq!(
            nc_hit(ht::CLIENT, 400, 0, 800, 0, || ChromeHit::Client),
            ht::CLIENT
        );
    }

    /// Broken, a click on the status bar would move the window (a caption
    /// code) instead of reaching the core, or a bar at the top of a window
    /// without a strip would take away its top resize border.
    #[test]
    fn the_status_bar_is_client_area_below_the_resize_band() {
        assert_eq!(hit_code(ChromeHit::Bar(0)), ht::CLIENT);
        assert_eq!(
            nc_hit(ht::CLIENT, 400, 10, 800, 4, || ChromeHit::Bar(2)),
            ht::CLIENT
        );
        assert_eq!(
            nc_hit(ht::CLIENT, 400, 2, 800, 4, || ChromeHit::Bar(2)),
            ht::TOP
        );
        // Maximised or full screen: the whole bar is the client's.
        assert_eq!(
            nc_hit(ht::CLIENT, 400, 0, 800, 0, || ChromeHit::Bar(0)),
            ht::CLIENT
        );
    }

    #[test]
    fn maximised_client_is_inset_by_the_frame() {
        assert_eq!(client_top(-8, FrameState::Maximized, 8), 0);
        assert_eq!(client_top(100, FrameState::Normal, 8), 100);
        assert_eq!(client_top(0, FrameState::Fullscreen, 8), 0);
        assert_eq!(top_band(FrameState::Normal, 1.0), 4);
        assert_eq!(top_band(FrameState::Normal, 2.0), 8);
        assert_eq!(top_band(FrameState::Maximized, 2.0), 0);
    }

    #[test]
    fn a_click_needs_press_and_release_on_the_same_button() {
        let mut t = ButtonTracker::default();
        let m = t.nc_move(ht::MAXBUTTON);
        assert!(m.changed && m.consumed);
        assert_eq!(t.hover, Some(CaptionButton::Maximize));
        assert!(!t.nc_move(ht::MAXBUTTON).changed);
        let d = t.nc_down(ht::MAXBUTTON);
        assert!(d.changed && d.consumed);
        assert_eq!(t.pressed, Some(CaptionButton::Maximize));
        let u = t.nc_up(ht::MAXBUTTON);
        assert_eq!(u.clicked, Some(CaptionButton::Maximize));
        assert_eq!(t.pressed, None);
        // Pressed on close, released on minimise: nothing.
        t.nc_down(ht::CLOSE);
        let u = t.nc_up(ht::MINBUTTON);
        assert_eq!(u.clicked, None);
        assert!(u.consumed);
        // Pressed on close, released on the caption: nothing, and the
        // caption message goes to DefWindowProc.
        t.nc_down(ht::CLOSE);
        let u = t.nc_up(ht::CAPTION);
        assert_eq!(u.clicked, None);
        assert!(!u.consumed);
        // Down on the caption is not ours (move, double-click).
        assert!(!t.nc_down(ht::CAPTION).consumed);
        t.nc_move(ht::CLOSE);
        let l = t.leave();
        assert!(l.changed);
        assert_eq!(t, ButtonTracker::default());
    }

    #[test]
    fn min_track_size_scales() {
        let (w1, h1) = min_track_size(1.0);
        let (w2, h2) = min_track_size(2.0);
        assert_eq!((w1, h1), (3 * 46 + 64 + 32 + 20 + 46, 36 + 48));
        assert_eq!((w2, h2), (w1 * 2, h1 * 2));
    }

    #[test]
    fn margins() {
        assert_eq!(frame_margins(true), [-1, -1, -1, -1]);
        assert_eq!(frame_margins(false), [0, 0, 1, 0]);
    }
}
