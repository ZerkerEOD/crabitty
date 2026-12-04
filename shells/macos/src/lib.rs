//! The macOS shell (AppKit).
//!
//! The shell owns the application object and its main menu, one window
//! type whose view hosts a Metal layer that the shared renderer draws into
//! through wgpu, the translation of AppKit key, text-input, mouse and
//! scroll events into [`crabitty_core::InputEvent`]s, the general
//! pasteboard, and the close question. It owns no terminal logic: the
//! core decides everything else, including whether a window is a session
//! of the background session service (`instance::window_birth`).
//!
//! Logic that does not need AppKit (virtual key codes, modifier flags,
//! click counting, scroll accumulation, points and pixels, menu items and
//! their key equivalents, pasteboard text, the wording of the close
//! question) lives in the modules below and is unit-tested on every
//! system; `mac` holds the thin AppKit layer and exists only on macOS.
//!
//! On other systems [`run`] reports that this shell is for macOS only.

use std::process::ExitCode;

use crabitty_core::LaunchOptions;

/// Runs the application until it quits, without serving single-instance
/// requests.
pub fn run(options: LaunchOptions) -> ExitCode {
    run_with_instance(options, None)
}

/// Runs the application until it quits. With a bound `listener`
/// (daily-driver spec 10), the shell serves it after the first frame unless
/// the loaded configuration says `instance.mode = "multiple"`.
pub fn run_with_instance(
    options: LaunchOptions,
    listener: Option<crabitty_ipc::Listener>,
) -> ExitCode {
    let _ = (options, listener);
    eprintln!(
        "{}: the macOS shell runs on macOS only",
        crabitty_brand::BINARY_NAME
    );
    ExitCode::FAILURE
}
