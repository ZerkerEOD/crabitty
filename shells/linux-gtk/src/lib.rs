//! The Linux shell (GTK4).
//!
//! **Phase 3 status** (daily-driver spec 4.4; work package G): several
//! windows per process, the renderer-drawn caption where GTK would draw a
//! header bar, native menus and prompts, links and files through GTK's
//! launchers, desktop notifications over D-Bus, the settings portal's
//! colour scheme, transparency, the settings window, About, and the
//! single-instance server ([`run_with_instance`]).
//!
//! The shell owns: process start-up rules for GTK (ADR 0109), the
//! `GtkWindow`s and their `GtkGLArea`s, the GL symbol loader, translation
//! of GTK key, pointer, scroll and focus events into
//! [`crabitty_core::InputEvent`], the `GtkIMMulticontext`, `GdkClipboard`
//! (clipboard and primary), prompts and menus, the waker on the GLib
//! main context, frame-clock presentation timings for the startup trace,
//! and decorations. It owns no terminal logic.
//!
//! On other platforms [`run`] reports that this shell is Linux-only, so the
//! workspace builds everywhere.

use std::process::ExitCode;

use crabitty_core::LaunchOptions;

#[cfg(target_os = "linux")]
mod linux;

/// Window smoke-test entry point (renderer spec section 13.5), used by
/// `tests/smoke.rs` inside an isolated X11 or Wayland display. Not part of
/// the product's behaviour.
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn smoke_from_env() -> Result<Vec<String>, String> {
    linux::smoke::run_from_env()
}

/// Test support: a fake notification server and settings portal on the
/// session bus the caller provides, logging to `log` (the notification
/// smoke test). Not part of the product's behaviour.
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn fake_bus_services(log: std::path::PathBuf) -> Result<(), String> {
    linux::smoke::fakebus::run(log)
}

/// The GTK variables for the smoke tests' child process, for the GTK
/// version this process links (start-up rule 1 of ADR 0109; `force_glx`
/// makes GDK use GLX on X11). Not part of the product's behaviour.
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn smoke_gtk_env(force_glx: bool) -> Vec<(&'static str, &'static str)> {
    linux::startup::smoke_env(gtk4::minor_version(), gtk4::micro_version(), force_glx)
}

/// The clipboard's text, from any thread, through the GTK main loop (the
/// plugin host's `clipboard.read`). `Err` when no display answers within
/// `timeout`.
#[cfg(target_os = "linux")]
pub fn read_clipboard_text(timeout: std::time::Duration) -> Result<String, String> {
    linux::clipboard_read_blocking(timeout)
}

/// Runs the application until its last window closes, without serving
/// the single instance.
pub fn run(options: LaunchOptions) -> ExitCode {
    run_with_instance(options, None)
}

/// Runs the application until its last window closes. With a
/// `listener` (bound by the GUI host before anything else started,
/// daily-driver spec 10.2), the process serves the single instance after
/// its first frame: other launches open windows or tabs in it. When the
/// loaded config says `instance.mode = "multiple"`, the listener is
/// dropped (the endpoint removed) instead.
pub fn run_with_instance(
    options: LaunchOptions,
    listener: Option<crabitty_ipc::Listener>,
) -> ExitCode {
    #[cfg(target_os = "linux")]
    {
        linux::run(options, listener)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (options, listener);
        eprintln!(
            "{}: the GTK shell runs on Linux only",
            crabitty_brand::BINARY_NAME
        );
        ExitCode::FAILURE
    }
}
