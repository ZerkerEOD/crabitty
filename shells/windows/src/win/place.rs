//! A window's size and place: the size the next window opens at (a
//! layout's window, a plugin's window), what each window tells the core
//! about its monitor (what plugins see, what `layout save` writes), and
//! putting a window on a monitor, maximised or in full screen.

use crabitty_core::Startup;
use crabitty_core::layout::WindowId;
use crabitty_core::window_registry::{Desktop, MonitorRecord};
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

/// The desktop a layout's places are judged for, and the names of the
/// monitors that are there. No desktop: the core names no Windows desktop,
/// so a recorded position is not asked for (the monitor is).
pub(crate) fn here() -> (Option<Desktop>, Vec<String>) {
    (None, sp::monitors().into_iter().map(|m| m.name).collect())
}

/// Window `id` moved, changed size or monitor: the core hears its monitor
/// for what plugins see and what `layout save` writes.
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
    app.with_terminal(id, |t, _| t.set_monitor(monitor));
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
