//! GTK start-up rules (ADR 0109, measured in report 09).
//!
//! 1. Before any thread starts and before `gtk::init`: for each entry of
//!    [`GTK_ENV_DEFAULTS`] whose variable the user has not set, set it in
//!    our own environment (`sys::set_env_before_threads`) and record it, so
//!    `hermitty_core::env::child_command` removes it from the child.
//! 2. Set the default icon name before any window exists, and use plain
//!    `gtk::init` plus `GtkWindow` (no `GtkApplication` in Phase 2: its
//!    start-up indexes the icon theme, about 230 ms). Single-instance mode
//!    (Phase 3) uses a plain `GApplication` (report 09: no measurable cost).
//! 3. No libadwaita; no portal access, icon theme lookup or font
//!    enumeration before the first frame.

/// Variables set only when absent: GTK's GL renderer, and no Vulkan probing
/// (the Vulkan dmabuf probe loads every installed ICD, 110-140 ms with the
/// NVIDIA driver present).
pub(crate) const GTK_ENV_DEFAULTS: &[(&str, &str)] =
    &[("GSK_RENDERER", "gl"), ("GDK_DISABLE", "vulkan")];
