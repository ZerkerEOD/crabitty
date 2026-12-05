//! A window's size and place: the size the next window opens at (a
//! layout's window, a plugin's window, a restored window), what each
//! window tells the core about its monitor and its frame (what plugins
//! see, what `layout save` writes, what the record of the windows keeps),
//! and putting a window on a monitor, at a position, maximised or in full
//! screen.
//!
//! The record of a window keeps its frame as Windows has it
//! (`Desktop::Windows`): the top left corner and the size of the frame in
//! physical pixels of the virtual screen, read while the window is neither
//! maximised nor in full screen. A restored window gets its size from its
//! cells and is moved to the recorded corner, kept inside the work area of
//! the monitor it lands on.

use crabitty_core::DesktopPlace;
use crabitty_core::Startup;
use crabitty_core::layout::WindowId;
use crabitty_core::window_registry::{Desktop, MonitorRecord};
use crabitty_core::window_restore::Place;
use crabitty_text::FontSystem;

use super::app::App;
use super::sys::{self, place as sp};
use super::window::Deferred;

/// A window's grid (columns, rows; `None`: the configured size) and its
/// number of tabs.
pub(crate) type Size = (Option<(u16, u16)>, usize);

/// The client size of a window about to open, in pixels: for `next`, never
/// larger than the largest monitor's work area, else the configured one.
pub(crate) fn client_size(
    startup: &Startup,
    fonts: &FontSystem,
    scale: crabitty_core::Scale,
    next: Option<Size>,
) -> (u32, u32) {
    let Some((grid, tabs)) = next else {
        return super::client_for_grid(startup, fonts, scale);
    };
    let (w, h) = startup.surface_size_of(fonts, scale, super::caption_mode(startup), grid, tabs);
    if grid.is_none() {
        return (w, h);
    }
    let largest = sp::monitors()
        .iter()
        .map(|m| {
            (
                u32::try_from(m.work[2]).unwrap_or(0),
                u32::try_from(m.work[3]).unwrap_or(0),
            )
        })
        .max_by_key(|(w, h)| u64::from(*w) * u64::from(*h));
    match largest {
        Some((mw, mh)) if mw > 0 && mh > 0 => (w.min(mw), h.min(mh)),
        _ => (w, h),
    }
}

/// The desktop a restore's and a layout's places are judged for, and the
/// names of the monitors that are there.
pub(crate) fn here() -> (Option<Desktop>, Vec<String>) {
    (
        Some(Desktop::Windows),
        sp::monitors().into_iter().map(|m| m.name).collect(),
    )
}

/// Window `id` moved, changed size or monitor: the core hears its monitor
/// for what plugins see and what `layout save` writes, and its frame for
/// the record of the windows (only while it is neither maximised nor in
/// full screen; its state is the window's own word).
pub(crate) fn report(app: &App, id: WindowId) {
    let Some(hwnd) = app.hwnd_of(id) else { return };
    if sp::is_iconic(hwnd) {
        return;
    }
    let list = sp::monitors();
    let monitor = sp::monitor_of(hwnd, &list).map(|i| MonitorRecord {
        connector: list[i].name.clone(),
        description: list[i].name.clone(),
    });
    let normal = !is_full_screen(app, id) && !sys::is_zoomed(hwnd);
    let frame = sp::window_rect(hwnd).filter(|_| normal);
    let place = DesktopPlace {
        desktop: Desktop::Windows,
        workspace: None,
        floating: Some(true),
        position: frame.map(|r| (r[0], r[1])),
        pixel_size: frame
            .and_then(|r| Some((u32::try_from(r[2]).ok()?, u32::try_from(r[3]).ok()?))),
        state: None,
    };
    app.with_terminal(id, |t, _| {
        t.set_monitor(monitor);
        t.set_desktop_place(Some(place));
    });
}

/// Moves window `id` to the position `place` asks for, keeping its size,
/// inside the work area of the monitor that corner is on (or the nearest);
/// `false` when no position is asked for or no monitor is there.
pub(crate) fn put(app: &App, id: WindowId, place: &Place) -> bool {
    let (Some(hwnd), Some(at)) = (app.hwnd_of(id), place.position) else {
        return false;
    };
    let Some(now) = sp::window_rect(hwnd) else {
        return false;
    };
    let screens: Vec<crate::plugin_place::Frame> = sp::monitors().iter().map(|m| m.work).collect();
    let size = (now[2], now[3]);
    let Some(i) = crate::plugin_place::screen_for(at, size, &screens, None) else {
        return false;
    };
    let size = crate::plugin_place::window_within(size, screens[i]);
    if size != (now[2], now[3]) {
        sys::set_window_rect(hwnd, 0, 0, size.0, size.1, false);
    }
    let (x, y) = crate::plugin_place::clamp_corner(at, size, screens[i]);
    sp::move_to(hwnd, x, y);
    true
}

/// Centres window `id` on the monitor named `name`, keeping its size;
/// `false` when no such monitor is there.
pub(crate) fn put_on_monitor(app: &App, id: WindowId, name: &str) -> bool {
    let Some(hwnd) = app.hwnd_of(id) else {
        return false;
    };
    let Some(m) = sp::monitors().into_iter().find(|m| m.name == name) else {
        return false;
    };
    let Some(r) = sp::window_rect(hwnd) else {
        return false;
    };
    let size = crate::plugin_place::window_within((r[2], r[3]), m.work);
    if size != (r[2], r[3]) {
        sys::set_window_rect(hwnd, 0, 0, size.0, size.1, false);
    }
    let (x, y) = crate::plugin_place::centred(size, m.work);
    sp::move_to(hwnd, x, y);
    true
}

/// Maximises window `id`.
pub(crate) fn maximize(app: &App, id: WindowId) {
    if let Some(hwnd) = app.hwnd_of(id)
        && !sys::is_zoomed(hwnd)
    {
        sp::maximize(hwnd);
    }
}

/// Puts window `id` in full screen (the window's own toggle, as its
/// action does).
pub(crate) fn full_screen(app: &App, id: WindowId) {
    if !is_full_screen(app, id) {
        toggle_full_screen(app, id);
    }
}

/// Enters or leaves full screen in window `id`.
pub(crate) fn toggle_full_screen(app: &App, id: WindowId) {
    if let Some(w) = app.window(id) {
        let _ = w.with(|_, d| d.push(Deferred::ToggleFullscreen));
    }
}

/// Whether window `id` is in full screen.
pub(crate) fn is_full_screen(app: &App, id: WindowId) -> bool {
    app.window(id)
        .and_then(|w| w.with(|s, _| s.is_fullscreen()))
        .unwrap_or(false)
}
