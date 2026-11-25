//! The seam to the core's startup API (renderer spec section 12), in the
//! order the core documents:
//!
//! ```text
//! before gtk::init:  Startup::load ─► Startup::spawn_pane (or failed_pane)
//! after gtk::init:   Startup::load_fonts(scale) ─► Startup::surface_size_of
//!                    (sizes the window) ─► TerminalWindow::create_with_fonts
//! ```
//!
//! The window is built before it is presented, so its default size holds
//! exactly `window.columns` × `window.rows` cells and the first frame is
//! drawn at that grid. The scale used for the fonts is GDK's scale of the
//! first monitor; the GLArea's real framebuffer size and scale arrive with
//! the first `render` and go to `surface_changed` (a different monitor
//! scale only re-rasterises; the logical size stays).

use std::ffi::OsString;
use std::sync::Arc;

use crabitty_core::render::SurfaceSize;
use crabitty_core::{CoreError, LaunchOptions, Pane, Scale, Startup, TerminalWindow, Waker};
use gtk4::gdk;
use gtk4::prelude::*;

/// The config is loaded and the pane started; the toolkit is not up yet.
#[derive(Debug)]
pub(crate) struct Prepared {
    pub(crate) startup: Startup,
    pub(crate) pane: Pane,
    /// Why the program could not start (the pane then shows the error).
    pub(crate) spawn_error: Option<CoreError>,
    /// A session window (remote-sessions spec 8.3, 10.2): the pane is a
    /// placeholder until the window is bound with
    /// `TerminalWindow::open_session_window`.
    pub(crate) session: Option<crabitty_core::instance::WindowRequest>,
}

/// Loads the config and spawns the pane (before `gtk::init`). A spawn
/// failure gives a pane that shows the error (spec 8.5).
pub(crate) fn prepare(
    options: &LaunchOptions,
    injected: &[OsString],
    waker: Arc<dyn Waker>,
) -> Prepared {
    prepare_from(Startup::load(options), options, injected, waker)
}

/// [`prepare`] with a loaded configuration (a new window of a running
/// process, possibly with a profile applied).
pub(crate) fn prepare_from(
    startup: Startup,
    options: &LaunchOptions,
    injected: &[OsString],
    waker: Arc<dyn Waker>,
) -> Prepared {
    // A session window spawns nothing locally (remote-sessions 10.1).
    if let Some(session) = crabitty_core::instance::launch_session(options, &startup.config) {
        let pane = TerminalWindow::session_placeholder(&startup.config, "", waker);
        return Prepared {
            startup,
            pane,
            spawn_error: None,
            session: Some(session),
        };
    }
    match startup.spawn_pane(options, injected, waker.clone()) {
        Ok(pane) => Prepared {
            startup,
            pane,
            spawn_error: None,
            session: None,
        },
        Err(e) => {
            eprintln!("{}: {e}", crabitty_brand::BINARY_NAME);
            let pane = startup.failed_pane(options, &e, waker);
            Prepared {
                startup,
                pane,
                spawn_error: Some(e),
                session: None,
            }
        }
    }
}

/// GDK's scale of the first monitor (fractional where the backend knows
/// it), the best guess before the window has a surface.
pub(crate) fn initial_scale(display: &gdk::Display) -> f64 {
    let monitors = display.monitors();
    let scale = monitors
        .item(0)
        .and_downcast::<gdk::Monitor>()
        .map_or(1.0, |m| m.scale());
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

/// A window that starts no program by itself: its one pane is an empty
/// placeholder until the window is filled from a record of an earlier
/// run (`TerminalWindow::restore_plain`).
pub(crate) fn prepare_blank(startup: Startup, waker: Arc<dyn Waker>) -> Prepared {
    let pane = TerminalWindow::session_placeholder(&startup.config, "", waker);
    Prepared {
        startup,
        pane,
        spawn_error: None,
        session: None,
    }
}

/// Loads the primary font at the display's initial scale and builds the
/// terminal window. Returns it with the window's default size in logical
/// pixels: the configured grid plus the strip when it shows from the
/// start (a drawn caption on this display, `tabs.show = "always"`).
///
/// A window that comes back has `tabs` tabs and, when `grid` is given,
/// that many columns and rows instead of the configured size. A recorded
/// size never makes a window larger than the largest monitor.
pub(crate) fn build_sized(
    prepared: Prepared,
    display: &gdk::Display,
    grid: Option<(u16, u16)>,
    tabs: usize,
) -> Result<(TerminalWindow, (i32, i32)), CoreError> {
    let Prepared { startup, pane, .. } = prepared;
    let scale = Scale(initial_scale(display) as f32);
    let fonts = startup.load_fonts(scale)?;
    let decorated = startup.config.window.decorations == crabitty_config::model::Decorations::Auto;
    let caption = super::chrome::display_caption_mode(display, decorated);
    let (mut w, mut h) = startup.surface_size_of(&fonts, scale, caption, grid, tabs);
    if grid.is_some() {
        let (max_w, max_h) = largest_monitor(display, f64::from(scale.0));
        w = w.min(max_w);
        h = h.min(max_h);
    }
    let logical = logical_size((w, h), f64::from(scale.0));
    let surface = SurfaceSize {
        width: w,
        height: h,
        scale,
    };
    Ok((
        TerminalWindow::create_with_fonts(startup, pane, fonts, surface),
        logical,
    ))
}

/// The bound when no monitor is known.
const LARGEST_SURFACE: (u32, u32) = (7680, 4320);

/// The size of the largest monitor in physical pixels at `scale`.
fn largest_monitor(display: &gdk::Display, scale: f64) -> (u32, u32) {
    let monitors = display.monitors();
    let mut best: Option<(u32, u32)> = None;
    for i in 0..monitors.n_items() {
        let Some(monitor) = monitors.item(i).and_downcast::<gdk::Monitor>() else {
            continue;
        };
        let g = monitor.geometry();
        let size = bounded_surface((g.width(), g.height()), scale);
        if best
            .is_none_or(|b| u64::from(size.0) * u64::from(size.1) > u64::from(b.0) * u64::from(b.1))
        {
            best = Some(size);
        }
    }
    best.unwrap_or(LARGEST_SURFACE)
}

/// Logical to physical pixels for a bound: never zero, never beyond
/// [`LARGEST_SURFACE`] times two.
fn bounded_surface((w, h): (i32, i32), scale: f64) -> (u32, u32) {
    let s = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let f = |v: i32, most: u32| {
        let px = (f64::from(v.max(1)) * s).floor();
        if px >= f64::from(most) {
            most
        } else {
            (px as u32).max(1)
        }
    };
    (f(w, LARGEST_SURFACE.0 * 2), f(h, LARGEST_SURFACE.1 * 2))
}

/// Physical to logical pixels, rounded up so the grid fits.
pub(crate) fn logical_size((w, h): (u32, u32), scale: f64) -> (i32, i32) {
    let s = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let f = |v: u32| ((f64::from(v) / s).ceil() as i32).max(1);
    (f(w), f(h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_size_rounds_up() {
        assert_eq!(logical_size((724, 436), 1.0), (724, 436));
        assert_eq!(logical_size((905, 545), 1.25), (724, 436));
        assert_eq!(logical_size((906, 545), 1.25), (725, 436));
        assert_eq!(logical_size((10, 10), f64::NAN), (10, 10));
        assert_eq!(logical_size((0, 0), 2.0), (1, 1));
    }

    #[test]
    fn a_monitor_bound_is_never_zero_and_never_huge() {
        assert_eq!(bounded_surface((1920, 1080), 1.0), (1920, 1080));
        assert_eq!(bounded_surface((1920, 1080), 1.5), (2880, 1620));
        assert_eq!(bounded_surface((0, -5), 2.0), (2, 2));
        assert_eq!(bounded_surface((10, 10), f64::NAN), (10, 10));
        assert_eq!(
            bounded_surface((i32::MAX, i32::MAX), 4.0),
            (LARGEST_SURFACE.0 * 2, LARGEST_SURFACE.1 * 2)
        );
    }
}
