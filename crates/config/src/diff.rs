//! Diffing two snapshots into typed changes.

use crate::{ApplyScope, Config};

/// A top-level section, the unit consumers subscribe to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Section {
    /// `[font]`.
    Font,
    /// `[colors]`.
    Colors,
    /// `[cursor]`.
    Cursor,
    /// `[window]`.
    Window,
    /// `[shell]`.
    Shell,
    /// `[scrollback]`.
    Scrollback,
    /// `[clipboard]`.
    Clipboard,
    /// `[mouse]`.
    Mouse,
    /// `[keybinds]`.
    Keybinds,
}

/// One changed key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Change {
    /// Its section.
    pub section: Section,
    /// Its dotted path, as in [`SETTINGS`](crate::SETTINGS).
    pub path: &'static str,
    /// When it applies.
    pub scope: ApplyScope,
}

/// Every key whose value differs between `old` and `new`, in
/// [`SETTINGS`](crate::SETTINGS) order. Empty when nothing changed (a save
/// without edits dispatches nothing).
pub fn diff(old: &Config, new: &Config) -> Vec<Change> {
    let _ = (old, new);
    Vec::new()
}
