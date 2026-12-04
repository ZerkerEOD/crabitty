//! See-through windows and glass on macOS (daily-driver spec 16;
//! `window.opacity`, `window.blur`, `window.style`). Pure code; `mac::look`
//! applies it.
//!
//! What macOS gives, and what it does not:
//!
//! - A window that is not opaque (`NSWindow.opaque` off, a clear
//!   background colour) shows what is behind it where its content is not
//!   opaque. The terminal draws into a Metal layer; the layer is made not
//!   opaque through the surface's alpha mode
//!   (`WgpuBackend::set_translucent`). Then the core's background at
//!   `window.opacity`, and its glass, show through.
//! - Blur is an `NSVisualEffectView` behind the terminal's view, blending
//!   what is behind the window (`NSVisualEffectBlendingModeBehindWindow`).
//!   The strength of the blur is the system's; no setting changes it.
//! - The title bar stays the system's, opaque in the system's look: the
//!   glass covers the terminal's area only.
//! - A window that is not opaque costs the window server some compositing,
//!   so the opaque default stays opaque.
//!
//! As in the GTK shell, the core draws glass only once the window can be
//! seen through: a surface that cannot be made see-through keeps the
//! window solid and tells the core nothing.

use crabitty_core::apply::WindowLook;

/// `NSVisualEffectBlendingModeBehindWindow`.
pub(crate) const BLENDING_BEHIND_WINDOW: isize = 0;
/// `NSVisualEffectMaterialUnderWindowBackground` (macOS 10.14): the
/// material for content under a window's own background.
pub(crate) const MATERIAL: isize = 21;
/// `NSVisualEffectStateActive`: blurred also while another application is
/// in front.
pub(crate) const STATE_ACTIVE: isize = 1;

/// What a window shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Applied {
    /// The window is see-through.
    pub translucent: bool,
    /// What is behind it is blurred.
    pub blur: bool,
}

impl Applied {
    /// An opaque window, as every window starts.
    pub(crate) const OPAQUE: Self = Self {
        translucent: false,
        blur: false,
    };

    /// What `look` asks for: see-through for glass or an opacity below 1,
    /// blurred when see-through and blur is asked for (glass always asks).
    pub(crate) fn wanted(look: WindowLook) -> Self {
        let translucent = look.glass || look.opacity < 1.0;
        Self {
            translucent,
            blur: translucent && look.blur,
        }
    }

    /// What a window shows when its surface could (`surface`) or could
    /// not be made see-through.
    pub(crate) fn given(self, surface: bool) -> Self {
        if surface { self } else { Self::OPAQUE }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::model::{Window, WindowStyle};
    use crabitty_core::apply::window_look;

    fn look(style: WindowStyle, opacity: f32, blur: bool) -> WindowLook {
        window_look(&Window {
            style,
            opacity,
            blur,
            ..Window::default()
        })
    }

    #[test]
    fn the_default_window_stays_opaque() {
        assert_eq!(
            Applied::wanted(window_look(&Window::default())),
            Applied::OPAQUE
        );
        // Blur alone does nothing on an opaque window.
        assert_eq!(
            Applied::wanted(look(WindowStyle::Solid, 1.0, true)),
            Applied::OPAQUE
        );
    }

    #[test]
    fn opacity_below_one_or_glass_is_see_through() {
        let a = Applied::wanted(look(WindowStyle::Solid, 0.8, false));
        assert!(a.translucent && !a.blur);
        let a = Applied::wanted(look(WindowStyle::Solid, 0.8, true));
        assert!(a.translucent && a.blur);
        // Glass is see-through and blurred whatever the two keys say.
        let a = Applied::wanted(look(WindowStyle::Glass, 1.0, false));
        assert!(a.translucent && a.blur);
    }

    #[test]
    fn a_surface_that_cannot_be_see_through_keeps_the_window_solid() {
        let a = Applied::wanted(look(WindowStyle::Glass, 1.0, false));
        assert_eq!(a.given(true), a);
        assert_eq!(a.given(false), Applied::OPAQUE);
    }
}
