//! Transparency and blur (daily-driver spec 16; ADR 0106).
//!
//! - `window.opacity` < 1: the core multiplies the default background by
//!   it (premultiplied, renderer spec 7.4). GTK 4's `GtkGLArea` has no
//!   `has-alpha` switch (GTK 3 had one): its texture keeps the alpha the
//!   renderer cleared with. The shell gives the window a transparent CSS
//!   background, so the compositor sees a translucent surface. The style
//!   provider is installed only the first time a window turns
//!   translucent: the opaque default adds nothing to start-up.
//! - `window.blur` (with opacity < 1): GTK binds Wayland's
//!   `ext-background-effect-v1` itself from 4.23.3 (GTK NEWS) and has no
//!   API for it (ADR 0106). GTK 4.24's library contains the CSS property
//!   name `backdrop-filter` next to its background-effect code
//!   (`set_blur_region`), so the window asks for blur with
//!   `backdrop-filter: blur(...)` in CSS. **Unverified**: no compositor
//!   here implements the protocol (cage, Xvfb), so whether GTK turns that
//!   CSS into a blur region is not observed; the owner's Hyprland check
//!   (L-7) covers it, and Hyprland blurs translucent windows by its own
//!   rules anyway. On older GTK the property is unknown to the CSS parser
//!   (it would warn), so it is not used and blur does nothing.
//! - `window.style = "glass"`: the window is translucent whatever the
//!   opacity and asks for blur as if `window.blur` were set; the core
//!   says how see-through its background then is
//!   (`crabitty_core::apply::window_look`) and draws the bars and panels
//!   as glass once the window tells it so (`TerminalWindow::set_glass`).
//! - X11: translucency needs a compositing manager; GTK picks an RGBA
//!   visual when the screen is composited. No blur (no standard
//!   protocol).
//!
//! A GL context without alpha renders opaque: GTK reports nothing, so the
//! settings screen shows the configured state (spec 16 fallback).

use std::cell::Cell;

use gtk4::gdk;
use gtk4::prelude::*;

/// The CSS class of a translucent window.
const TRANSLUCENT: &str = "translucent-background";
/// The CSS class of a window that asks for background blur.
const BLURRED: &str = "blurred-background";
/// Blur radius in logical pixels (our choice; compositors usually apply
/// their own strength).
const BLUR_RADIUS_PX: u32 = 16;

/// What a window shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Applied {
    pub translucent: bool,
    pub blur: bool,
}

impl Applied {
    pub(crate) const OPAQUE: Self = Self {
        translucent: false,
        blur: false,
    };

    /// From the background's opacity and whether blur is asked for
    /// (`window.opacity` and `window.blur`, or what a glass window makes
    /// of them) for the running GTK.
    pub(crate) fn wanted(opacity: f32, blur: bool) -> Self {
        Self::wanted_for(
            opacity,
            blur,
            gtk_has_blur(gtk4::minor_version(), gtk4::micro_version()),
        )
    }

    pub(crate) fn wanted_for(opacity: f32, blur: bool, gtk_blur: bool) -> Self {
        let translucent = opacity.is_finite() && opacity < 1.0;
        Self {
            translucent,
            blur: translucent && blur && gtk_blur,
        }
    }
}

/// GTK binds `ext-background-effect-v1` from 4.23.3 (GTK NEWS).
pub(crate) fn gtk_has_blur(minor: u32, micro: u32) -> bool {
    minor > 23 || (minor == 23 && micro >= 3)
}

/// The style sheet (blur only where GTK knows `backdrop-filter`).
pub(crate) fn css(blur_supported: bool) -> String {
    let mut s = format!("window.{TRANSLUCENT} {{ background: transparent; }}\n");
    if blur_supported {
        s.push_str(&format!(
            "window.{BLURRED} {{ backdrop-filter: blur({BLUR_RADIUS_PX}px); }}\n"
        ));
    }
    s
}

thread_local! {
    static PROVIDER: Cell<bool> = const { Cell::new(false) };
}

fn ensure_provider(display: &gdk::Display) {
    if PROVIDER.with(|p| p.replace(true)) {
        return;
    }
    let provider = gtk4::CssProvider::new();
    provider.load_from_string(&css(gtk_has_blur(
        gtk4::minor_version(),
        gtk4::micro_version(),
    )));
    gtk4::style_context_add_provider_for_display(
        display,
        &provider,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

/// Applies `want` to a window and its GL area.
pub(crate) fn apply(window: &gtk4::Window, area: &gtk4::GLArea, want: Applied) {
    if want.translucent {
        ensure_provider(&WidgetExt::display(window));
    }
    for (class, on) in [(TRANSLUCENT, want.translucent), (BLURRED, want.blur)] {
        if on {
            window.add_css_class(class);
        } else {
            window.remove_css_class(class);
        }
    }
    area.queue_render();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translucent_only_below_one() {
        assert_eq!(Applied::wanted_for(1.0, true, true), Applied::OPAQUE);
        assert_eq!(
            Applied::wanted_for(0.85, false, true),
            Applied {
                translucent: true,
                blur: false
            }
        );
        assert_eq!(
            Applied::wanted_for(0.85, true, true),
            Applied {
                translucent: true,
                blur: true
            }
        );
        // No blur where GTK cannot ask for it, nor on an opaque window.
        assert!(!Applied::wanted_for(0.85, true, false).blur);
        assert!(!Applied::wanted_for(f32::NAN, true, true).translucent);
    }

    /// A glass window is translucent and asks for blur at any opacity; a
    /// solid one follows `window.opacity` and `window.blur` as before.
    #[test]
    fn glass_is_translucent_at_full_opacity() {
        use crabitty_config::model::{Window, WindowStyle};
        use crabitty_core::apply::window_look;
        let wanted = |w: &Window| {
            let look = window_look(w);
            Applied::wanted_for(look.opacity, look.blur, true)
        };
        let solid = Window::default();
        assert_eq!(wanted(&solid), Applied::OPAQUE);
        let glass = Window {
            style: WindowStyle::Glass,
            ..Window::default()
        };
        assert_eq!(glass.opacity, 1.0);
        assert!(!glass.blur);
        let on = Applied {
            translucent: true,
            blur: true,
        };
        assert_eq!(wanted(&glass), on);
        let thin = Window {
            opacity: 0.4,
            ..glass.clone()
        };
        assert_eq!(wanted(&thin), on);
        // No blur where GTK cannot ask for it: still translucent.
        let look = window_look(&glass);
        assert_eq!(
            Applied::wanted_for(look.opacity, look.blur, false),
            Applied {
                translucent: true,
                blur: false
            }
        );
    }

    #[test]
    fn blur_needs_gtk_4_23_3() {
        assert!(!gtk_has_blur(14, 2));
        assert!(!gtk_has_blur(22, 9));
        assert!(!gtk_has_blur(23, 2));
        assert!(gtk_has_blur(23, 3));
        assert!(gtk_has_blur(24, 1));
    }

    #[test]
    fn css_mentions_backdrop_filter_only_when_supported() {
        assert!(!css(false).contains("backdrop-filter"));
        assert!(css(true).contains("backdrop-filter: blur(16px)"));
        assert!(css(false).contains("background: transparent"));
    }
}
