//! The shell's side of the chrome contract (daily-driver spec 4.4, 4.6):
//! whether we draw the caption, and the mappings from the core's chrome
//! types to GDK's.
//!
//! Decision (spec 4.6): when GTK would draw a client-side header bar, the
//! shell gives the window a zero-height titlebar widget of its own, so
//! GTK draws no header bar (and makes no icon-theme lookup for its
//! buttons before the first frame), and tells the core to draw the
//! caption ([`CaptionMode::Drawn`]). GTK still draws the CSD shadow and
//! resize borders around the window. Everywhere else (server-side
//! decorations, X11 with a window manager's frame, decorations off)
//! nothing changes.
//!
//! When GTK uses client-side decorations: on Wayland when the compositor
//! does not prefer server-side ones (`gdk_wayland_display_prefers_ssd`,
//! GDK API since 4.4, below our 4.14 floor; read through `sys`, which
//! looks the symbol up at run time), and on X11 only with `GTK_CSD=1`
//! (GTK's documented switch in "Running and debugging GTK
//! applications").

use gtk4::gdk;
use hermitty_core::chrome::{CaptionMode, Edge};

/// The windowing system of the display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    /// `GdkWaylandDisplay`.
    Wayland,
    /// `GdkX11Display`.
    X11,
    /// Anything else (Broadway): GTK's defaults.
    Other,
}

impl Backend {
    /// From the display's GObject type name (no backend crate needed).
    pub(crate) fn of_type_name(name: &str) -> Self {
        if name.contains("Wayland") {
            Self::Wayland
        } else if name.contains("X11") {
            Self::X11
        } else {
            Self::Other
        }
    }

    pub(crate) fn of(display: &gdk::Display) -> Self {
        use gtk4::prelude::*;
        Self::of_type_name(display.type_().name())
    }
}

/// Whether GTK would decorate the window client-side, and so whether we
/// draw the caption instead (spec 4.6).
///
/// - `decorated`: `window.decorations` (off: no caption at all).
/// - `prefers_ssd`: the Wayland compositor's preference (`None` when the
///   query is unavailable: GTK then decorates client-side).
/// - `gtk_csd`: the value of `GTK_CSD` (X11 uses CSD only with `1`).
pub(crate) fn caption_mode(
    backend: Backend,
    decorated: bool,
    prefers_ssd: Option<bool>,
    gtk_csd: Option<&str>,
) -> CaptionMode {
    if !decorated {
        return CaptionMode::System;
    }
    let csd = match backend {
        Backend::Wayland => prefers_ssd != Some(true),
        Backend::X11 | Backend::Other => gtk_csd == Some("1"),
    };
    if csd {
        CaptionMode::Drawn
    } else {
        CaptionMode::System
    }
}

/// [`caption_mode`] for a window on `display`: the backend, the Wayland
/// compositor's preference and `GTK_CSD`. The shell sizes a new window
/// with it (the strip is part of the initial surface) and decides its
/// titlebar with it.
pub(crate) fn display_caption_mode(display: &gdk::Display, decorated: bool) -> CaptionMode {
    let backend = Backend::of(display);
    let prefers_ssd = match backend {
        Backend::Wayland => super::sys::wayland_prefers_ssd(display),
        _ => None,
    };
    let gtk_csd = std::env::var("GTK_CSD").ok();
    caption_mode(backend, decorated, prefers_ssd, gtk_csd.as_deref())
}

/// The GDK edge for a resize the core asks for.
pub(crate) fn surface_edge(edge: Edge) -> gdk::SurfaceEdge {
    match edge {
        Edge::Top => gdk::SurfaceEdge::North,
        Edge::TopLeft => gdk::SurfaceEdge::NorthWest,
        Edge::TopRight => gdk::SurfaceEdge::NorthEast,
    }
}

/// Window state the core tracks for drawing (the maximise icon, the
/// resize band, the caption hidden in full screen).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WindowState {
    pub maximized: bool,
    pub fullscreen: bool,
}

impl WindowState {
    pub(crate) fn of(state: gdk::ToplevelState) -> Self {
        Self {
            maximized: state.contains(gdk::ToplevelState::MAXIMIZED),
            fullscreen: state.contains(gdk::ToplevelState::FULLSCREEN),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_from_type_names() {
        assert_eq!(Backend::of_type_name("GdkWaylandDisplay"), Backend::Wayland);
        assert_eq!(Backend::of_type_name("GdkX11Display"), Backend::X11);
        assert_eq!(Backend::of_type_name("GdkBroadwayDisplay"), Backend::Other);
    }

    #[test]
    fn drawn_caption_only_where_gtk_would_use_csd() {
        use Backend::*;
        use CaptionMode::*;
        // Wayland: the compositor decides (GNOME: CSD; KWin, Hyprland,
        // sway: SSD).
        assert_eq!(caption_mode(Wayland, true, Some(false), None), Drawn);
        assert_eq!(caption_mode(Wayland, true, Some(true), None), System);
        assert_eq!(caption_mode(Wayland, true, None, None), Drawn);
        // GTK_CSD does not override a compositor that prefers SSD here
        // (GTK's own rule on Wayland is the compositor's preference).
        assert_eq!(caption_mode(Wayland, true, Some(true), Some("1")), System);
        // X11: window manager frames unless GTK_CSD=1.
        assert_eq!(caption_mode(X11, true, None, None), System);
        assert_eq!(caption_mode(X11, true, None, Some("0")), System);
        assert_eq!(caption_mode(X11, true, None, Some("1")), Drawn);
        // Decorations off: never a caption.
        assert_eq!(caption_mode(Wayland, false, Some(false), None), System);
        assert_eq!(caption_mode(X11, false, None, Some("1")), System);
    }

    #[test]
    fn edges_map_to_gdk() {
        assert_eq!(surface_edge(Edge::Top), gdk::SurfaceEdge::North);
        assert_eq!(surface_edge(Edge::TopLeft), gdk::SurfaceEdge::NorthWest);
        assert_eq!(surface_edge(Edge::TopRight), gdk::SurfaceEdge::NorthEast);
    }

    #[test]
    fn window_state_flags() {
        let s = WindowState::of(gdk::ToplevelState::MAXIMIZED | gdk::ToplevelState::FOCUSED);
        assert_eq!(
            s,
            WindowState {
                maximized: true,
                fullscreen: false
            }
        );
        assert!(WindowState::of(gdk::ToplevelState::FULLSCREEN).fullscreen);
    }
}
