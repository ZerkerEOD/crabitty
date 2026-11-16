//! GTK start-up rules (ADR 0109, measured in report 09; renderer spec
//! sections 10.1 and 12).
//!
//! 1. Before any thread starts and before `gtk::init`: for each entry of
//!    [`GTK_ENV_DEFAULTS`] whose variable the user has not set, set it in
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

/// Variables set only when absent: GTK's GL renderer, and no Vulkan probing
/// (the Vulkan dmabuf probe loads every installed ICD, 110-140 ms with the
/// NVIDIA driver present).
pub(crate) const GTK_ENV_DEFAULTS: &[(&str, &str)] =
    &[("GSK_RENDERER", "gl"), ("GDK_DISABLE", "vulkan")];

/// Which defaults to inject, given a lookup of the current environment. An
/// empty value counts as set: the user asked for it.
pub(crate) fn env_to_inject(
    get: impl Fn(&str) -> Option<OsString>,
) -> Vec<(&'static str, &'static str)> {
    GTK_ENV_DEFAULTS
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
    let inject = env_to_inject(|k| std::env::var_os(k));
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
        let none = env_to_inject(|_| None);
        assert_eq!(none, [("GSK_RENDERER", "gl"), ("GDK_DISABLE", "vulkan")]);
        let user_renderer = env_to_inject(|k| (k == "GSK_RENDERER").then(|| "vulkan".into()));
        assert_eq!(user_renderer, [("GDK_DISABLE", "vulkan")]);
        // Set but empty is still the user's choice.
        let empty = env_to_inject(|_| Some(OsString::new()));
        assert!(empty.is_empty());
    }
}
