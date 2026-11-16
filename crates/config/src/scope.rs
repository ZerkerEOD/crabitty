//! Apply scopes (spec 5.4: every setting declares `live`, `new-surface` or
//! `restart`; aim for `live`).

/// When a changed setting takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ApplyScope {
    /// Applied to every open window at once.
    Live,
    /// Applied to windows (surfaces) created after the change.
    NewSurface,
    /// Applied after the application restarts.
    Restart,
}

/// One setting of schema v1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Setting {
    /// Dotted key path, for example `font.size`.
    pub path: &'static str,
    /// Its apply scope.
    pub scope: ApplyScope,
}

const fn s(path: &'static str, scope: ApplyScope) -> Setting {
    Setting { path, scope }
}

use ApplyScope::{Live, NewSurface, Restart};

/// Every key of schema v1 with its scope. The settings screen (Phase 3) is
/// generated from this table and the JSON Schema; a test checks that it
/// lists exactly the leaf keys of [`Config`](crate::Config).
///
/// Why some keys are not live (renderer spec section 11.2): `shell.*` only
/// matters when a program starts; `window.columns` and `window.rows` size
/// new windows; `scrollback.lines` is a vt-core limit fixed at
/// `Terminal::new`; `version` is the file format.
pub const SETTINGS: &[Setting] = &[
    s("version", Restart),
    s("font.family", Live),
    s("font.size", Live),
    s("font.features", Live),
    s("font.ligatures", Live),
    s("font.hinting", Live),
    s("font.builtin_box_drawing", Live),
    s("colors.foreground", Live),
    s("colors.background", Live),
    s("colors.cursor", Live),
    s("colors.cursor_text", Live),
    s("colors.selection_background", Live),
    s("colors.selection_foreground", Live),
    s("colors.palette", Live),
    s("colors.bold_is_bright", Live),
    s("cursor.shape", Live),
    s("cursor.blink", Live),
    s("cursor.blink_interval_ms", Live),
    s("window.columns", NewSurface),
    s("window.rows", NewSurface),
    s("window.padding", Live),
    s("window.decorations", Live),
    s("shell.program", NewSurface),
    s("shell.args", NewSurface),
    s("shell.login", NewSurface),
    s("shell.working_directory", NewSurface),
    s("shell.env", NewSurface),
    s("shell.term", NewSurface),
    s("shell.on_exit", Live),
    s("scrollback.lines", NewSurface),
    s("clipboard.osc52_write", Live),
    s("clipboard.osc52_read", Live),
    s("clipboard.copy_on_select", Live),
    s("clipboard.trim_trailing_spaces", Live),
    s("mouse.hide_while_typing", Live),
    s("mouse.scroll_lines", Live),
    s("keybinds", Live),
];

/// The scope of a key path, or `None` for an unknown key.
pub fn scope_of(path: &str) -> Option<ApplyScope> {
    SETTINGS.iter().find(|s| s.path == path).map(|s| s.scope)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for s in SETTINGS {
            assert!(seen.insert(s.path), "duplicate {}", s.path);
        }
        assert_eq!(scope_of("font.size"), Some(ApplyScope::Live));
        assert_eq!(scope_of("nope"), None);
    }
}
