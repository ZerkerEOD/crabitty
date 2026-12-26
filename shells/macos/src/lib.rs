//! The macOS shell (AppKit).
//!
//! The shell owns the application object and its main menu, one window
//! type whose view hosts a Metal layer that the shared renderer draws into
//! through wgpu, the translation of AppKit key, text-input, mouse and
//! scroll events into [`crabitty_core::InputEvent`]s, the general
//! pasteboard, and the close question. It owns no terminal logic: the
//! core decides everything else, including whether a window is a session
//! of the session daemon (`instance::window_birth`).
//!
//! Logic that does not need AppKit (virtual key codes, modifier flags,
//! click counting, scroll accumulation, points and pixels, menu items and
//! their key equivalents, pasteboard text, the wording of the questions,
//! the bundle's property list) lives in the modules below and is
//! unit-tested on every system; `mac` holds the thin AppKit layer and
//! exists only on macOS.
//!
//! On other systems [`run`] reports that this shell is for macOS only.

use std::process::ExitCode;

use crabitty_core::LaunchOptions;

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod appearance;
pub mod bundle;
// Used only by the AppKit layer; compiled everywhere for the tests.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod dialog;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod drag;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod drop;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod form;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod geometry;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod keys;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod menu;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod mouse;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod notice;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod notify;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod open;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod placement;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod plugin_place;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod settings_layout;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod theme_view;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod waker;

#[cfg(target_os = "macos")]
mod mac;

/// What the end-to-end test of the app drives (macOS only; the app never
/// calls it).
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub mod testing {
    pub use crate::mac::testing::{
        PillPress, StripStatus, WindowFacts, alert_open, click, close_window, command_key, drag_to,
        finish, label_point, later, make_key, mouse_moved, on_main, pane_rows, press, press_at,
        press_pill, release_at, run, run_serving, strip_status, surface, text_span, type_line,
        type_text, windows,
    };
}

/// What the end-to-end test of the settings, appearance and window parts
/// drives (macOS only; the app never calls it).
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub mod testing_windows {
    pub use crate::mac::testing_windows::{
        HelpFacts, SettingsRowShown, cursor_drawn, files_opened, frame_of, help_click_close,
        help_facts, help_press_escape, help_type_filter, look_of, menu_bar, menu_bar_states,
        move_window, offer_bars, offer_click, open_help, open_settings, open_themes, project_bar,
        restore_question, script_tab_drags, select_theme, settings_all_paths, settings_choose,
        settings_click, settings_number, settings_open_config_file, settings_page,
        settings_post_key, settings_row, settings_rows, settings_search, settings_texts,
        tab_drag_end, tab_drag_exit, tab_drag_over, tab_drag_token, tab_drags_begun, tab_drop,
        tab_point, theme_sample, themes_listed,
    };
}

/// What the end-to-end test of the plugins' calls about windows
/// (`tests/plugin_windows.rs`) drives (macOS only; the app never calls
/// it).
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub mod testing_plugin_windows {
    pub use crate::mac::testing_plugin_windows::*;
}

/// The management pages (pairing, devices, services, sync): the window app
/// executable installs an opener that hands each page and the executor of
/// its requests to [`open_page`](pages::open).
#[cfg(target_os = "macos")]
pub mod pages {
    pub use crate::mac::pages::{PageExecutor, open};
}

/// The pasteboard's text for a plugin's `clipboard.read` (the plugin host
/// asked the person first), read on the main thread within `timeout`.
#[cfg(target_os = "macos")]
pub fn read_clipboard_text(timeout: std::time::Duration) -> Result<String, String> {
    mac::plugins::read_clipboard_text(timeout)
}

/// What the end-to-end test of the pages, plugin windows and notices
/// drives (macOS only; the app never calls it).
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub mod pages_testing {
    pub use crate::mac::pages_testing::*;
}

/// What the system answers about notifications, for the workflow's probe
/// inside a bundle of its own (macOS only; the app never calls it).
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub fn notification_probe(wait: std::time::Duration) -> ExitCode {
    mac::notify::probe(wait)
}

/// Runs the application until it quits, without serving single-instance
/// requests.
pub fn run(options: LaunchOptions) -> ExitCode {
    run_with_instance(options, None)
}

/// Runs the application until its last window has closed. With a bound
/// `listener` (daily-driver spec 10), the shell serves it after the first
/// frame unless the loaded configuration says `instance.mode = "multiple"`.
pub fn run_with_instance(
    options: LaunchOptions,
    listener: Option<crabitty_ipc::Listener>,
) -> ExitCode {
    #[cfg(target_os = "macos")]
    {
        mac::run_with_instance(options, listener)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (options, listener);
        eprintln!(
            "{}: the macOS shell runs on macOS only",
            crabitty_brand::BINARY_NAME
        );
        ExitCode::FAILURE
    }
}
