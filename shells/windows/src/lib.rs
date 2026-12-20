//! The Windows shell (Win32).
//!
//! Renderer spec section 10.2, ADR 0110; work package W. The shell owns:
//! the top-level window, DWM title-bar attributes, the DirectComposition
//! device, target and visual handed to the wgpu backend, Per-Monitor v2
//! DPI (`WM_DPICHANGED`), translation of keyboard, mouse, wheel and focus
//! messages into [`crabitty_core::InputEvent`], IMM32 composition, the
//! Win32 clipboard, the OSC 52 read prompt, the waker (`PostMessageW`), and
//! device-loss recovery. It owns no terminal logic.
//!
//! Phase 2 keeps the standard DWM frame: the renderer-drawn caption with
//! `WM_NCCALCSIZE`/`WM_NCHITTEST` and the Mica backdrop are Phase 3
//! (orchestrator decision; owner spec puts transparency and themes in
//! Phase 3). DXGI frame statistics are not
//! reachable through wgpu 30's public API: presentation marks use the time
//! `present` returned (trace source `present_return`).
//!
//! Logic that does not need Windows (scan-code and virtual-key tables,
//! message parameter decoding, AltGr detection, dead keys, surrogate
//! assembly, wheel accumulation, click counting, DPI maths, IME strings,
//! clipboard text, wake coalescing, what plugins' window calls can get,
//! where the parts of an offer bar go, which window hears what during a
//! tab drag)
//! is in the modules below and unit-tested on every platform; `win` holds
//! the thin Win32 layer.
//!
//! On other platforms [`run`] reports that this shell is Windows-only.

use std::process::ExitCode;

use crabitty_core::LaunchOptions;

// Used only by the Win32 layer; compiled everywhere for the tests.
#[cfg_attr(not(windows), allow(dead_code))]
mod about;
#[cfg_attr(not(windows), allow(dead_code))]
mod appearance;
#[cfg_attr(not(windows), allow(dead_code))]
mod caption;
#[cfg_attr(not(windows), allow(dead_code))]
mod clipboard;
#[cfg_attr(not(windows), allow(dead_code))]
mod geometry;
#[cfg_attr(not(windows), allow(dead_code))]
mod ime;
#[cfg_attr(not(windows), allow(dead_code))]
mod keys;
#[cfg_attr(not(windows), allow(dead_code))]
mod menu;
/// The Phase 6 page models (supporter-services spec 15), the same source as
/// `crates/gui`'s (written in the core's tree; see that crate's `models`).
mod models {
    // The picker module is used by the Win32 layer only.
    #[allow(unused_imports)]
    pub(crate) use crabitty_core::{pairing_ui, session_picker};
}
#[cfg_attr(not(windows), allow(dead_code))]
mod mouse;
#[cfg_attr(not(windows), allow(dead_code))]
mod offer_bar;
#[cfg_attr(not(windows), allow(dead_code))]
mod page_layout;
#[cfg_attr(not(windows), allow(dead_code))]
mod plugin_place;
#[cfg_attr(not(windows), allow(dead_code))]
mod plugin_view;
#[cfg_attr(not(windows), allow(dead_code))]
mod settings_ui;
#[cfg_attr(not(windows), allow(dead_code))]
mod shellexec;
#[cfg_attr(not(windows), allow(dead_code))]
mod tab_drag;
#[cfg_attr(not(windows), allow(dead_code))]
mod toast;
#[cfg_attr(not(windows), allow(dead_code))]
mod view_report;
#[cfg_attr(not(windows), allow(dead_code))]
mod waker;
#[cfg_attr(not(windows), allow(dead_code))]
mod window_report;

#[cfg(windows)]
mod win;

/// Windows release builds use the GUI subsystem and have no console:
/// `main` calls this before printing `--version` or `--help` so the text
/// reaches the console the program was started from (spec section 10.2).
/// Returns false where there is no such console. A no-op elsewhere.
pub fn attach_parent_console() -> bool {
    #[cfg(windows)]
    {
        win::sys::attach_parent_console()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Runs the application until its last window closes, without serving
/// single-instance requests.
pub fn run(options: LaunchOptions) -> ExitCode {
    run_with_instance(options, None)
}

/// Runs the application until its last window closes. With a bound
/// `listener` (daily-driver spec 10), the shell serves it after the first
/// frame (`ipc_listening`) unless the loaded configuration says
/// `instance.mode = "multiple"`, and opens windows and tabs for later
/// launches in this process.
pub fn run_with_instance(
    options: LaunchOptions,
    listener: Option<crabitty_ipc::Listener>,
) -> ExitCode {
    #[cfg(windows)]
    {
        win::run_with_instance(options, listener)
    }
    #[cfg(not(windows))]
    {
        let _ = (options, listener);
        eprintln!(
            "{}: the Win32 shell runs on Windows only",
            crabitty_brand::BINARY_NAME
        );
        ExitCode::FAILURE
    }
}
