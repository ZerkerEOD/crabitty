//! Process-level state for several windows and single-instance mode
//! (`docs/specs/daily-driver.md` sections 3.1 and 10; ADR 0126).
//!
//! One process owns every window (single-instance mode) or one window
//! (`instance.mode = "multiple"`, or a launch that bypasses the instance).
//! What is per process rather than per window: the config snapshot and its
//! watcher, the startup-cache writer, detected profiles, the theme list,
//! the notification rate limiter, and the IPC listener
//! (the ipc crate). Each shell keeps one [`Instance`] on its UI thread and
//! one `TerminalWindow` per native window.
//!
//! **Skeleton status.** Types fixed; the registry works; nothing calls it
//! until work package WP-W moves the watcher here and WP-Q adds the
//! listener.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::layout::WindowId;

/// A window or tab to open (from a key binding, the palette, a tab dragged
/// out, or another launch through IPC).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowRequest {
    /// Profile name (user or `auto:` id); `None` uses `default_profile`.
    pub profile: Option<String>,
    /// `-e` command line, replacing the profile's program.
    pub command: Vec<OsString>,
    /// Working directory.
    pub working_directory: Option<PathBuf>,
    /// Open as a tab of the most recently focused window instead.
    pub as_tab: bool,
    /// Wayland `xdg_activation_v1` token or X11 startup id from the
    /// launching process (`XDG_ACTIVATION_TOKEN`, `DESKTOP_STARTUP_ID`),
    /// passed to the new window so the compositor lets it take focus.
    pub activation_token: Option<String>,
}

/// The windows of this process, most recently focused last.
#[derive(Clone, Debug, Default)]
pub struct Instance {
    windows: Vec<WindowId>,
    next: u64,
}

impl Instance {
    /// No windows.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a new window.
    pub fn add_window(&mut self) -> WindowId {
        self.next += 1;
        let id = WindowId(self.next);
        self.windows.push(id);
        id
    }

    /// A window got focus.
    pub fn focused(&mut self, id: WindowId) {
        if let Some(i) = self.windows.iter().position(|w| *w == id) {
            let w = self.windows.remove(i);
            self.windows.push(w);
        }
    }

    /// A window closed; returns whether it was the last (the process ends).
    pub fn remove_window(&mut self, id: WindowId) -> bool {
        self.windows.retain(|w| *w != id);
        self.windows.is_empty()
    }

    /// The window a tab request goes to.
    pub fn most_recent(&self) -> Option<WindowId> {
        self.windows.last().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn most_recently_focused_window() {
        let mut i = Instance::new();
        let a = i.add_window();
        let b = i.add_window();
        assert_eq!(i.most_recent(), Some(b));
        i.focused(a);
        assert_eq!(i.most_recent(), Some(a));
        assert!(!i.remove_window(a));
        assert!(i.remove_window(b));
    }
}
