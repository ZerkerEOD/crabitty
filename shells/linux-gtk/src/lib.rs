//! The Linux shell (GTK4).
//!
//! **Phase 2 status: skeleton** (renderer spec section 10.1; work package
//! L). The shell owns: process start-up rules for GTK (ADR 0109), the
//! `GtkWindow` and its `GtkGLArea`, the GL symbol loader, translation of
//! GTK key, pointer, scroll and focus events into
//! [`hermitty_core::InputEvent`], the `GtkIMMulticontext`, `GdkClipboard`
//! (clipboard and primary), the OSC 52 read prompt, the waker on the GLib
//! main context, frame-clock presentation timings for the startup trace,
//! and decorations. It owns no terminal logic.
//!
//! On other platforms [`run`] reports that this shell is Linux-only, so the
//! workspace builds everywhere.

use std::process::ExitCode;

use hermitty_core::LaunchOptions;

#[cfg(target_os = "linux")]
mod linux;

/// Runs the application until its window closes.
pub fn run(options: LaunchOptions) -> ExitCode {
    #[cfg(target_os = "linux")]
    {
        linux::run(options)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = options;
        eprintln!(
            "{}: the GTK shell runs on Linux only",
            hermitty_brand::BINARY_NAME
        );
        ExitCode::FAILURE
    }
}
