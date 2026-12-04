//! What the end-to-end test of the plugins' calls about windows
//! (`tests/plugin_windows.rs`) drives and reads. The app never calls any
//! of it. Call every function on the main thread (`testing::on_main`).

use crabitty_core::layout::WindowId;
use crabitty_core::plugins::PaneAccess as _;
use crabitty_core::plugins::windows::{WindowAnswer, WindowCall, WindowError, WindowSnapshot};

use super::{controls, plugin_windows, plugins, sys, window};
use crate::placement;

/// Hands `call` to terminal window `key` as the core hands a plugin's call
/// to the shell (`Host::plugin_window_call`); the answer is kept for
/// [`answer`]. The call's token, `None` when the window did not take it.
pub fn call(key: u64, call: WindowCall) -> Option<u64> {
    plugin_windows::test_call(key, call)
}

/// The answer of the call `token`, once it was given (taken once).
pub fn answer(token: u64) -> Option<Result<WindowAnswer, WindowError>> {
    plugin_windows::test_answer(token)
}

/// The windows as plugins see them.
pub fn snapshots() -> Vec<WindowSnapshot> {
    plugins::process().map_or_else(Vec::new, |p| p.plugin_panes().windows())
}

/// The id of terminal window `key`.
pub fn window_id(key: u64) -> Option<WindowId> {
    let c = window::cell(key)?;
    let s = c.shell.try_borrow().ok()?;
    s.terminal().map(crabitty_core::TerminalWindow::id)
}

/// The key of the terminal window with id `id`.
pub fn key_of(id: WindowId) -> Option<u64> {
    window::cells()
        .into_iter()
        .map(|c| c.key)
        .find(|k| window_id(*k) == Some(id))
}

/// The screens: their names as plugins give them (`display-<n>`) and
/// their visible frames (lower left corner and size, in points).
pub fn screens() -> Vec<(String, [f64; 4])> {
    controls::screens()
        .iter()
        .map(|s| {
            let v = s.visible;
            (
                placement::connector(s.number),
                [v.origin.x, v.origin.y, v.size.width, v.size.height],
            )
        })
        .collect()
}

/// Whether terminal window `key` is in full screen and whether it is
/// zoomed.
pub fn shown(key: u64) -> Option<(bool, bool)> {
    let c = window::cell(key)?;
    Some((sys::is_full_screen(&c.window), sys::is_zoomed(&c.window)))
}
