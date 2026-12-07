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
//!   API for it (ADR 0106). It takes the region to blur from the window's
//!   own drawing: a `backdrop-filter: blur(...)` that reaches the
//!   surface's background, with a blur radius of at least 20, which is a
//!   CSS length of 10px (GTK 4.24.1, `gdk/wayland/gdksurface-wayland.c`
//!   and `BACKGROUND_BLUR_THRESHOLD` in `gsk/gskblurutils.c`). So the
//!   window asks with that CSS property. A compositor may blur a GTK
//!   window only when asked this way: Hyprland 0.57.2 does not blur a
//!   surface that has a background-effect object and an empty region
//!   (`CWindow::shouldBlur`).
//!
//!   Asking has a price: GTK also draws that blur itself, over the whole
//!   window, in every frame. On a graphics card this is not measurable
//!   (`gtk4-rendernode-tool benchmark` at 2560x1600, 1 ms resolution); on
//!   a software rasteriser it is about half a second of processor time a
//!   frame. So the window asks only where the answer can be a blur
//!   ([`blur_support`]): on Wayland, when the compositor offers the
//!   protocol, and when the terminal's GL context is not a software one.
//!   On older GTK the property is unknown to the CSS parser (it would
//!   warn), so it is not used and blur does nothing.
//! - `window.style = "glass"`: the window is translucent whatever the
//!   opacity and asks for blur as if `window.blur` were set, under the
//!   same conditions; the core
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
use std::ffi::CStr;

use crabitty_core::settings::effect::BlurSupport;
use gtk4::gdk;
use gtk4::prelude::*;

/// The CSS class of a translucent window.
const TRANSLUCENT: &str = "translucent-background";
/// The CSS class of a window that asks for background blur.
const BLURRED: &str = "blurred-background";
/// Blur radius in logical pixels. Compositors apply their own strength;
/// GTK passes the request on only from 10px (see the module text).
const BLUR_RADIUS_PX: u32 = 16;
// GTK passes a `backdrop-filter` blur on to the compositor only from a
// blur radius of 20, twice the CSS length.
const _: () = assert!(BLUR_RADIUS_PX >= 10);
/// The Wayland global of a compositor that blurs behind windows on
/// request.
const BLUR_GLOBAL: &CStr = c"ext_background_effect_manager_v1";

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
    /// of them) for `display`. The display is looked at only for a
    /// see-through window that wants blur.
    pub(crate) fn wanted(display: &gdk::Display, opacity: f32, blur: bool) -> Self {
        let translucent = opacity.is_finite() && opacity < 1.0;
        Self::wanted_for(opacity, blur, translucent && blur && can_blur(display))
    }

    /// `can_blur`: asking for blur can give one ([`can_blur`]).
    pub(crate) fn wanted_for(opacity: f32, blur: bool, can_blur: bool) -> Self {
        let translucent = opacity.is_finite() && opacity < 1.0;
        Self {
            translucent,
            blur: translucent && blur && can_blur,
        }
    }
}

thread_local! {
    /// Whether the compositor offers blur, once asked.
    static COMPOSITOR_BLURS: Cell<Option<bool>> = const { Cell::new(None) };
    /// The terminal draws with a software rasteriser (known from the
    /// first GL context on).
    static SOFTWARE_GL: Cell<bool> = const { Cell::new(false) };
}

/// Whether asking for blur on `display` can give one, as far as is known
/// now (see the module text). The answer turns to no once a software GL
/// context is seen ([`note_gl_renderer`]).
pub(crate) fn can_blur(display: &gdk::Display) -> bool {
    blur_support(display) == BlurSupport::Available
}

/// What blur behind a window this desktop can give, and if none, the one
/// reason the settings window names ([`can_blur`] is "available"). The
/// three checks: GTK passes the request on, the compositor offers the
/// protocol, and the terminal is not drawn by a software rasteriser.
pub(crate) fn blur_support(display: &gdk::Display) -> BlurSupport {
    let compositor = COMPOSITOR_BLURS.with(|c| {
        c.get().unwrap_or_else(|| {
            let offers = super::sys::wayland_has_global(display, BLUR_GLOBAL) == Some(true);
            c.set(Some(offers));
            offers
        })
    });
    blur_support_of(
        gtk_has_blur(gtk4::minor_version(), gtk4::micro_version()),
        compositor,
        SOFTWARE_GL.with(Cell::get),
    )
}

/// The rule of [`blur_support`]: GTK passes the request on, the
/// compositor offers blur, and GTK's own copy of the blur is not drawn in
/// software. Where more than one is missing, the first of those three is
/// named: it is the one to change first.
pub(crate) fn blur_support_of(
    gtk_blur: bool,
    compositor_blurs: bool,
    software_gl: bool,
) -> BlurSupport {
    if !gtk_blur {
        BlurSupport::ToolkitTooOld
    } else if !compositor_blurs {
        BlurSupport::CompositorLacks
    } else if software_gl {
        BlurSupport::SoftwareRendering
    } else {
        BlurSupport::Available
    }
}

/// Whether a `GL_RENDERER` string names a software rasteriser (Mesa's
/// llvmpipe, softpipe and swrast; SwiftShader).
pub(crate) fn is_software_renderer(gl_renderer: &str) -> bool {
    let name = gl_renderer.to_ascii_lowercase();
    [
        "llvmpipe",
        "softpipe",
        "swrast",
        "swiftshader",
        "software rasterizer",
    ]
    .iter()
    .any(|soft| name.contains(soft))
}

/// Records the terminal's `GL_RENDERER`. Returns whether what
/// [`can_blur`] answers may have changed, so that the caller applies the
/// window's look again.
pub(crate) fn note_gl_renderer(gl_renderer: &str) -> bool {
    let software = is_software_renderer(gl_renderer);
    SOFTWARE_GL.with(|s| s.replace(software)) != software
}

/// GTK binds `ext-background-effect-v1` from 4.23.3 (GTK NEWS).
pub(crate) fn gtk_has_blur(minor: u32, micro: u32) -> bool {
    minor > 23 || (minor == 23 && micro >= 3)
}

/// The style sheet (the blur rule only where GTK knows
/// `backdrop-filter`; the class is set only where [`can_blur`]).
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
        // No blur where asking cannot give one, nor on an opaque window.
        assert!(!Applied::wanted_for(0.85, true, false).blur);
        assert!(!Applied::wanted_for(f32::NAN, true, true).translucent);
    }

    /// Blur is asked for only where the compositor can give it and GTK's
    /// own copy of it is cheap: never on X11 or a compositor without the
    /// protocol (GTK would still draw its blur in every frame), never
    /// with a software rasteriser.
    ///
    /// Broken, this also shows the settings window naming another reason
    /// than the one that stops blur here (or none while one does).
    #[test]
    fn blur_is_asked_only_where_it_can_be_given() {
        assert_eq!(blur_support_of(true, true, false), BlurSupport::Available);
        assert_eq!(
            blur_support_of(false, true, false),
            BlurSupport::ToolkitTooOld,
            "GTK too old"
        );
        assert_eq!(
            blur_support_of(true, false, false),
            BlurSupport::CompositorLacks,
            "no protocol"
        );
        assert_eq!(
            blur_support_of(true, true, true),
            BlurSupport::SoftwareRendering,
            "software GL"
        );
        // Several missing: the first of GTK, compositor, software.
        assert_eq!(
            blur_support_of(false, false, true),
            BlurSupport::ToolkitTooOld
        );
        assert_eq!(
            blur_support_of(true, false, true),
            BlurSupport::CompositorLacks
        );
    }

    #[test]
    fn software_rasterisers_by_name() {
        for soft in [
            "llvmpipe (LLVM 21.1.4, 256 bits)",
            "softpipe",
            "Software Rasterizer",
            "Google SwiftShader",
            "Mesa swrast",
        ] {
            assert!(is_software_renderer(soft), "{soft}");
        }
        for card in [
            "AMD Radeon 780M Graphics (radeonsi, phoenix, LLVM 21.1.4, DRM 3.64)",
            "NVIDIA GeForce RTX 5070/PCIe/SSE2",
            "Mesa Intel(R) Xe Graphics (TGL GT2)",
            "Apple M2",
        ] {
            assert!(!is_software_renderer(card), "{card}");
        }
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
        // No blur where asking cannot give one: still translucent.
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
