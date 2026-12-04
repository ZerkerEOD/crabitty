//! A window's size and place: the size the next window opens at (a
//! restored window's grid), what each window tells the core about its
//! screen and frame for the record of windows, and putting a restored
//! window back where it was (`crate::placement` decides).

use std::cell::Cell;

use crabitty_core::chrome::CaptionMode;
use crabitty_core::window_registry::{Desktop, MonitorRecord};
use crabitty_core::window_restore::Place;
use crabitty_core::{DesktopPlace, Scale, Startup};
use crabitty_text::FontSystem;
use objc2_foundation::NSPoint;

use super::controls;
use super::{sys, window};
use crate::placement;

/// A window's grid (columns, rows; `None`: the configured size) and its
/// number of tabs.
type Size = (Option<(u16, u16)>, usize);

thread_local! {
    /// The grid and number of tabs the next window opens with.
    static NEXT: Cell<Option<Size>> = const { Cell::new(None) };
}

/// The next window opened is sized for `grid` (else the configured size)
/// and `tabs` tabs: a restored window, or a window of a layout file.
pub(crate) fn size_next(grid: Option<(u16, u16)>, tabs: usize) {
    NEXT.with(|n| n.set(Some((grid, tabs))));
}

/// Drops a size [`size_next`] asked for that no window took (the window
/// was not made).
pub(crate) fn forget_next() {
    NEXT.with(Cell::take);
}

/// The surface size of a window about to open, in pixels: the size
/// [`size_next`] asked for, never larger than the largest screen, else
/// the configured one.
pub(crate) fn window_size(startup: &Startup, fonts: &FontSystem, scale: f64) -> (u32, u32) {
    let s = Scale(scale as f32);
    match NEXT.with(Cell::take) {
        None => startup.surface_size_for(fonts, s, CaptionMode::System),
        Some((grid, tabs)) => {
            let (w, h) = startup.surface_size_of(fonts, s, CaptionMode::System, grid, tabs);
            if grid.is_none() {
                return (w, h);
            }
            let screens: Vec<placement::Frame> = controls::screens()
                .iter()
                .map(|s| frame_of(s.visible))
                .collect();
            match placement::largest(&screens, scale) {
                Some((mw, mh)) => (w.min(mw), h.min(mh)),
                None => (w, h),
            }
        }
    }
}

fn frame_of(r: objc2_foundation::NSRect) -> placement::Frame {
    [r.origin.x, r.origin.y, r.size.width, r.size.height]
}

/// The desktop a restore runs on and the names of the screens that are
/// there.
pub(crate) fn here() -> (Option<Desktop>, Vec<String>) {
    let names = controls::screens()
        .iter()
        .map(|s| placement::connector(s.number))
        .collect();
    (Some(Desktop::Macos), names)
}

/// Window `key` moved, changed size or screen, or was zoomed: the core
/// hears its screen, its frame and its state for the record.
pub(crate) fn report(key: u64) {
    let Some(c) = window::cell(key) else { return };
    let frame = frame_of(controls::window_frame(&c.window));
    let screen = controls::screen_of(&c.window);
    let zoomed = sys::is_zoomed(&c.window);
    let full = sys::is_full_screen(&c.window);
    window::with_shell(key, |s| {
        s.with_terminal(|t, h| {
            t.set_monitor(screen.as_ref().map(|s| MonitorRecord {
                connector: placement::connector(s.number),
                description: s.name.clone(),
            }));
            t.set_desktop_place(Some(DesktopPlace {
                desktop: Desktop::Macos,
                workspace: None,
                floating: Some(true),
                position: (!full).then(|| placement::position(frame)),
                pixel_size: (!full).then(|| placement::size(frame)),
                state: None,
            }));
            if !full {
                t.set_maximized(h, zoomed);
            }
        });
        // Plugins see the new screen, cells and state at the next wake.
        s.nudge();
    });
}

/// Puts window `key` where `place` says, when that lands on a screen that
/// is there now.
pub(crate) fn put(key: u64, place: &Place) {
    let (Some(c), Some(at)) = (window::cell(key), place.position) else {
        return;
    };
    let now = controls::window_frame(&c.window);
    let screens: Vec<placement::Frame> = controls::screens()
        .iter()
        .map(|s| frame_of(s.visible))
        .collect();
    if placement::lands(at, (now.size.width, now.size.height), &screens) {
        controls::set_window_origin(&c.window, NSPoint::new(f64::from(at.0), f64::from(at.1)));
    }
}

/// Centres window `key` on the screen named `connector` (`display-<n>`),
/// keeping its size; `false` when no such screen is there.
pub(crate) fn put_on_screen(key: u64, connector: &str) -> bool {
    let Some(c) = window::cell(key) else {
        return false;
    };
    let Some(screen) = controls::screens()
        .into_iter()
        .find(|s| placement::connector(s.number) == connector)
    else {
        return false;
    };
    let now = controls::window_frame(&c.window);
    let v = screen.visible;
    let x = v.origin.x + ((v.size.width - now.size.width) / 2.0).max(0.0);
    let y = v.origin.y + ((v.size.height - now.size.height) / 2.0).max(0.0);
    controls::set_window_origin(&c.window, NSPoint::new(x, y));
    true
}
