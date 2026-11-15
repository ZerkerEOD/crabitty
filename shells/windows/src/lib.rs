//! The Windows shell (Win32).
//!
//! **Phase 2 status: skeleton** (renderer spec section 10.2; work package
//! W). The shell owns: the top-level window and its non-client handling
//! (`WM_NCCALCSIZE`, `WM_NCHITTEST` including `HTMAXBUTTON` for snap
//! layouts), DWM attributes and the system backdrop on build 22621+, the
//! DirectComposition device, target and visual handed to the wgpu backend,
//! Per-Monitor v2 DPI (`WM_DPICHANGED`), translation of keyboard, mouse,
//! wheel and focus messages into [`hermitty_core::InputEvent`], IMM32
//! composition, the Win32 clipboard, the OSC 52 read prompt
//! (`TaskDialogIndirect`), the waker (`PostMessageW`), and DXGI frame
//! statistics for the startup trace. It owns no terminal logic.
//!
//! On other platforms [`run`] reports that this shell is Windows-only.

use std::process::ExitCode;

use hermitty_core::LaunchOptions;

#[cfg(windows)]
mod win;

/// Runs the application until its window closes.
pub fn run(options: LaunchOptions) -> ExitCode {
    #[cfg(windows)]
    {
        win::run(options)
    }
    #[cfg(not(windows))]
    {
        let _ = options;
        eprintln!(
            "{}: the Win32 shell runs on Windows only",
            hermitty_brand::BINARY_NAME
        );
        ExitCode::FAILURE
    }
}
