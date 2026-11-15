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
///
/// `version` is never reported: [`load`](crate::load) always resolves it
/// to [`SCHEMA_VERSION`](crate::SCHEMA_VERSION), and it has no section.
pub fn diff(old: &Config, new: &Config) -> Vec<Change> {
    crate::SETTINGS
        .iter()
        .filter(|s| differs(s.path, old, new).unwrap_or(false))
        .filter_map(|s| {
            Some(Change {
                section: section_of(s.path)?,
                path: s.path,
                scope: s.scope,
            })
        })
        .collect()
}

/// The section a dotted path belongs to.
fn section_of(path: &str) -> Option<Section> {
    let head = path.split('.').next()?;
    Some(match head {
        "font" => Section::Font,
        "colors" => Section::Colors,
        "cursor" => Section::Cursor,
        "window" => Section::Window,
        "shell" => Section::Shell,
        "scrollback" => Section::Scrollback,
        "clipboard" => Section::Clipboard,
        "mouse" => Section::Mouse,
        "keybinds" => Section::Keybinds,
        _ => return None,
    })
}

/// Whether the value at `path` differs; `None` for a path this function
/// does not know (a test checks it knows every key but `version`).
fn differs(path: &str, a: &Config, b: &Config) -> Option<bool> {
    macro_rules! field {
        ($($f:ident).+) => {
            a.$($f).+ != b.$($f).+
        };
    }
    Some(match path {
        "font.family" => field!(font.family),
        "font.size" => a.font.size.to_bits() != b.font.size.to_bits(),
        "font.features" => field!(font.features),
        "font.ligatures" => field!(font.ligatures),
        "font.hinting" => field!(font.hinting),
        "font.builtin_box_drawing" => field!(font.builtin_box_drawing),
        "colors.foreground" => field!(colors.foreground),
        "colors.background" => field!(colors.background),
        "colors.cursor" => field!(colors.cursor),
        "colors.cursor_text" => field!(colors.cursor_text),
        "colors.selection_background" => field!(colors.selection_background),
        "colors.selection_foreground" => field!(colors.selection_foreground),
        "colors.palette" => field!(colors.palette),
        "colors.bold_is_bright" => field!(colors.bold_is_bright),
        "cursor.shape" => field!(cursor.shape),
        "cursor.blink" => field!(cursor.blink),
        "cursor.blink_interval_ms" => field!(cursor.blink_interval_ms),
        "window.columns" => field!(window.columns),
        "window.rows" => field!(window.rows),
        "window.padding" => field!(window.padding),
        "window.decorations" => field!(window.decorations),
        "shell.program" => field!(shell.program),
        "shell.args" => field!(shell.args),
        "shell.login" => field!(shell.login),
        "shell.working_directory" => field!(shell.working_directory),
        "shell.env" => field!(shell.env),
        "shell.term" => field!(shell.term),
        "shell.on_exit" => field!(shell.on_exit),
        "scrollback.lines" => field!(scrollback.lines),
        "clipboard.osc52_write" => field!(clipboard.osc52_write),
        "clipboard.osc52_read" => field!(clipboard.osc52_read),
        "clipboard.copy_on_select" => field!(clipboard.copy_on_select),
        "clipboard.trim_trailing_spaces" => field!(clipboard.trim_trailing_spaces),
        "mouse.hide_while_typing" => field!(mouse.hide_while_typing),
        "mouse.scroll_lines" => field!(mouse.scroll_lines),
        "keybinds" => field!(keybinds),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_but_version_is_known() {
        let c = Config::default();
        for s in crate::SETTINGS {
            let known = differs(s.path, &c, &c).is_some() && section_of(s.path).is_some();
            assert_eq!(known, s.path != "version", "{}", s.path);
        }
    }
}
