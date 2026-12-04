//! "Option as Meta" (`window.option_as_meta`): whether a key pressed in a
//! window with an Option key held is sent as Meta. The decision is
//! `crate::keys::option_is_meta`; this module reads the window's setting.

use super::window;

/// Whether a key of window `key` with modifier `flags` is sent as Meta
/// (the window's configuration in force; `false` while the window is
/// busy or has no terminal yet).
pub(crate) fn is_meta(key: u64, flags: u64) -> bool {
    let Some(c) = window::cell(key) else {
        return false;
    };
    let Ok(s) = c.shell.try_borrow() else {
        return false;
    };
    s.terminal()
        .is_some_and(|t| crate::keys::option_is_meta(flags, t.config().window.option_as_meta))
}
