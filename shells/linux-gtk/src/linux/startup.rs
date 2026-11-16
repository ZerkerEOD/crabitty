//! GTK start-up rules (ADR 0109, measured in report 09; renderer spec
//! sections 10.1 and 12).
//!
//! 1. Before any thread starts and before `gtk::init`: for each entry of
//!    [`gtk_env_defaults`] whose variable the user has not set, set it in
//!    our own environment (`sys::set_env_before_threads`) and record it, so
//!    `hermitty_core::env::child_command` removes it from the child.
//! 2. Identity before GTK opens the display: `g_set_prgname(APP_ID)` and
//!    `g_set_application_name(PRODUCT_NAME)`. GTK 4 uses the program name
//!    as the Wayland `xdg_toplevel` app id when no `GApplication` sets one,
//!    and for the X11 `WM_CLASS` (verified by work package L: see
//!    `tests/smoke.rs`, which checks both).
//! 3. Use plain `gtk::init` plus `GtkWindow` (no `GtkApplication` in
//!    Phase 2: its start-up indexes the icon theme, about 230 ms). The
//!    window icon (`APP_ID`) is set after the first content is presented,
//!    not before the window exists: resolving it is the first icon-theme
//!    lookup, and with a large theme from the settings portal (Papirus
//!    here) a miss makes GTK scan its resource icons for every directory
//!    of the theme, 190-250 ms measured inside `present()` (work package
//!    L integration report). Rule 4 already keeps icon lookups out of the
//!    first frame.
//! 4. No libadwaita; no portal access, icon theme lookup or font
//!    enumeration before the first frame.

use std::ffi::{OsStr, OsString};

use super::sys;

/// Variables set only when absent, for the running GTK's minor version:
/// GTK's GL renderer, and no Vulkan probing (the Vulkan dmabuf probe loads
/// every installed ICD, 110-140 ms with the NVIDIA driver present).
///
/// The renderer is named `ngl` (daily-driver spec 4.7): GTK's NEWS says
/// 4.13.6 made `ngl` the default GL renderer while `gl` still named the
/// old one, 4.17.4 dropped the old renderer (so `gl` is no valid name on
/// 4.17.4 to 4.19.0), and 4.19.1 made `gl` an alias of the current one.
/// `ngl` names the current GL renderer on every version we support.
///
/// `GDK_DISABLE` exists from GTK 4.16 (4.15.6 NEWS: "Split the GDK_DEBUG
/// env var into GDK_DEBUG and GDK_DISABLE"); GTK 4.14, the oldest we
/// support (Ubuntu 24.04), ignores it and has the same switch as
/// `GDK_DEBUG=vulkan-disable` ("Disable Vulkan support", GTK 4.14
/// `docs/reference/gtk/running.md`; parsed in release builds too,
/// `gdk/gdk.c`). Vulkan is used for dmabuf support from 4.13.5 (NEWS), so
/// 4.14 probes it as well. 4.16 and later report `vulkan-disable` as an
/// unrecognized `GDK_DEBUG` value, hence the version split.
pub(crate) fn gtk_env_defaults(minor: u32) -> &'static [(&'static str, &'static str)] {
    if minor >= 16 {
        &[("GSK_RENDERER", "ngl"), ("GDK_DISABLE", "vulkan")]
    } else {
        &[("GSK_RENDERER", "ngl"), ("GDK_DEBUG", "vulkan-disable")]
    }
}

/// The variables the window smoke tests give their child process (which
/// is a test thread, so rule 1 cannot run in it): [`gtk_env_defaults`],
/// and with `force_glx` the switch that keeps GDK off EGL on X11 so it
/// uses GLX (`GDK_DISABLE=egl` from 4.16; `GDK_DEBUG=gl-glx`, "Use GLX on
/// X11", in GTK 4.14's `running.md`).
pub(crate) fn smoke_env(minor: u32, force_glx: bool) -> Vec<(&'static str, &'static str)> {
    gtk_env_defaults(minor)
        .iter()
        .map(|&(k, v)| match (k, force_glx) {
            ("GDK_DISABLE", true) => (k, "vulkan,egl"),
            ("GDK_DEBUG", true) => (k, "vulkan-disable,gl-glx"),
            _ => (k, v),
        })
        .collect()
}

/// Which defaults to inject, given the GTK minor version and a lookup of
/// the current environment. An empty value counts as set: the user asked
/// for it.
pub(crate) fn env_to_inject(
    minor: u32,
    get: impl Fn(&str) -> Option<OsString>,
) -> Vec<(&'static str, &'static str)> {
    gtk_env_defaults(minor)
        .iter()
        .copied()
        .filter(|(k, _)| get(k).is_none())
        .collect()
}

/// Applies rule 1. Returns the names of the variables we set, for
/// `hermitty_core::env::child_command`.
///
/// Must run before any thread exists.
pub(crate) fn apply_env_rules() -> Vec<OsString> {
    // The linked library's version; readable before `gtk::init`.
    let inject = env_to_inject(gtk4::minor_version(), |k| std::env::var_os(k));
    for (k, v) in &inject {
        sys::set_env_before_threads(k, OsStr::new(v));
    }
    inject.into_iter().map(|(k, _)| OsString::from(k)).collect()
}

/// Applies rule 2. Safe to call before or after threads exist (GLib guards
/// both names with a lock).
pub(crate) fn set_identity() {
    gtk4::glib::set_prgname(Some(hermitty_brand::APP_ID));
    gtk4::glib::set_application_name(hermitty_brand::PRODUCT_NAME);
}

/// Rules 3 and 4: initialises GTK on the calling thread, which becomes the
/// UI thread.
pub(crate) fn init_gtk() -> Result<(), String> {
    gtk4::init().map_err(|e| e.to_string())
}

/// Rule 3: the window icon, once the first content is on screen (X11
/// `_NET_WM_ICON`; Wayland `xdg_toplevel_icon_v1` where GTK and the
/// compositor support it, otherwise the compositor uses the app id's
/// desktop file).
pub(crate) fn set_icon(window: &gtk4::Window) {
    gtk4::Window::set_default_icon_name(hermitty_brand::APP_ID);
    gtk4::prelude::GtkWindowExt::set_icon_name(window, Some(hermitty_brand::APP_ID));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injects_only_unset_variables() {
        let none = env_to_inject(24, |_| None);
        assert_eq!(none, [("GSK_RENDERER", "ngl"), ("GDK_DISABLE", "vulkan")]);
        let user_renderer = env_to_inject(24, |k| (k == "GSK_RENDERER").then(|| "vulkan".into()));
        assert_eq!(user_renderer, [("GDK_DISABLE", "vulkan")]);
        // Set but empty is still the user's choice.
        let empty = env_to_inject(24, |_| Some(OsString::new()));
        assert!(empty.is_empty());
    }

    #[test]
    fn gtk_4_14_disables_vulkan_through_gdk_debug() {
        assert_eq!(
            env_to_inject(14, |_| None),
            [("GSK_RENDERER", "ngl"), ("GDK_DEBUG", "vulkan-disable")]
        );
        assert_eq!(gtk_env_defaults(15), gtk_env_defaults(14));
        assert_eq!(gtk_env_defaults(16), gtk_env_defaults(24));
        // The user's own GDK_DEBUG (any flags) is left alone.
        let user_debug = env_to_inject(14, |k| (k == "GDK_DEBUG").then(|| "misc".into()));
        assert_eq!(user_debug, [("GSK_RENDERER", "ngl")]);
    }

    #[test]
    fn smoke_env_forces_glx_per_version() {
        assert_eq!(smoke_env(24, false), gtk_env_defaults(24));
        assert_eq!(
            smoke_env(24, true),
            [("GSK_RENDERER", "ngl"), ("GDK_DISABLE", "vulkan,egl")]
        );
        assert_eq!(
            smoke_env(14, true),
            [
                ("GSK_RENDERER", "ngl"),
                ("GDK_DEBUG", "vulkan-disable,gl-glx")
            ]
        );
    }
}
