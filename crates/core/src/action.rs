//! The action registry (`docs/specs/daily-driver.md` section 6; ADR 0126).
//!
//! Every user action has a stable string id and a title. Key bindings
//! (`[keybinds]`), the command palette, native menus (context menu, the
//! new-tab menu, the Windows window menu) and, from Phase 4, plugins all
//! name actions through this one registry, so a binding can never refer to
//! something the palette cannot show and the reverse.
//!
//! - Built-in ids are snake_case words (`copy`, `new_tab`, `split_right`).
//! - Plugin ids (Phase 4) are namespaced with dots: `publisher.plugin.verb`.
//!   The config validator accepts any namespaced id syntactically; the
//!   registry reports unknown ones as warnings, because a plugin may be
//!   disabled.
//! - An invocation may carry one argument after a colon, `new_tab:Ubuntu`,
//!   `goto_tab:3`, `set_theme:hermit-crimson`. [`ArgKind`] says what a
//!   built-in accepts.
//!
//! **Skeleton status.** Types and the built-in table are fixed; the
//! registry's dynamic entries, [`ActionRegistry::search`] and the fuzzy
//! scorer [`fuzzy_score`] return empty results until work package WP-A
//! implements them.

use std::borrow::Cow;

use hermitty_config::ActionRef;

/// Groups for the palette and the settings screen's key-binding page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    /// Copy, paste, select.
    Clipboard,
    /// Scrolling and prompt navigation.
    Scroll,
    /// Font size, theme.
    View,
    /// Tabs.
    Tab,
    /// Splits and pane focus.
    Pane,
    /// Windows.
    Window,
    /// Search.
    Search,
    /// Palette, settings, about, terminfo, theme import.
    App,
}

/// What argument a built-in action takes after the colon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArgKind {
    /// None; an argument is an error.
    None,
    /// Optional profile name (`new_tab`, `new_window`, `split_*`).
    Profile,
    /// A 1-based tab index, or `last`.
    TabIndex,
    /// A theme name.
    Theme,
    /// A palette mode (`open_palette:profiles`).
    PaletteMode,
    /// A direction: `left`, `right`, `up`, `down`.
    Direction,
}

/// Static description of one built-in action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionSpec {
    /// Stable id, as written in `[keybinds]`.
    pub id: &'static str,
    /// Title shown in the palette and menus (English; localisation is not in
    /// scope for Phase 3).
    pub title: &'static str,
    /// Group.
    pub category: Category,
    /// Argument.
    pub arg: ArgKind,
    /// Default chords, merged under `[keybinds]` (Linux and Windows alike
    /// unless the spec says otherwise; section 6.3).
    pub default_chords: &'static [&'static str],
}

const fn a(
    id: &'static str,
    title: &'static str,
    category: Category,
    arg: ArgKind,
    default_chords: &'static [&'static str],
) -> ActionSpec {
    ActionSpec {
        id,
        title,
        category,
        arg,
        default_chords,
    }
}

use ArgKind as K;
use Category as C;

/// Every built-in action. Ids are the `[keybinds]` values; the Phase 2
/// ids keep their meaning. A test checks this list against
/// `hermitty_config::BUILTIN_ACTION_IDS` (the validator's list).
pub const BUILTIN_ACTIONS: &[ActionSpec] = &[
    a("none", "Unbind", C::App, K::None, &[]),
    // Phase 2.
    a(
        "copy",
        "Copy",
        C::Clipboard,
        K::None,
        &["ctrl+shift+c", "ctrl+insert"],
    ),
    a("paste", "Paste", C::Clipboard, K::None, &["ctrl+shift+v"]),
    a(
        "paste_selection",
        "Paste Primary Selection",
        C::Clipboard,
        K::None,
        &["shift+insert"],
    ),
    a(
        "increase_font_size",
        "Increase Font Size",
        C::View,
        K::None,
        &["ctrl+plus"],
    ),
    a(
        "decrease_font_size",
        "Decrease Font Size",
        C::View,
        K::None,
        &["ctrl+minus"],
    ),
    a(
        "reset_font_size",
        "Reset Font Size",
        C::View,
        K::None,
        &["ctrl+0"],
    ),
    a(
        "scroll_line_up",
        "Scroll Up One Line",
        C::Scroll,
        K::None,
        &[],
    ),
    a(
        "scroll_line_down",
        "Scroll Down One Line",
        C::Scroll,
        K::None,
        &[],
    ),
    a(
        "scroll_page_up",
        "Scroll Up One Page",
        C::Scroll,
        K::None,
        &["shift+page_up"],
    ),
    a(
        "scroll_page_down",
        "Scroll Down One Page",
        C::Scroll,
        K::None,
        &["shift+page_down"],
    ),
    a(
        "scroll_to_top",
        "Scroll to Top",
        C::Scroll,
        K::None,
        &["shift+home"],
    ),
    a(
        "scroll_to_bottom",
        "Scroll to Bottom",
        C::Scroll,
        K::None,
        &["shift+end"],
    ),
    // Phase 3: tabs.
    a("new_tab", "New Tab", C::Tab, K::Profile, &["ctrl+shift+t"]),
    a("close_tab", "Close Tab", C::Tab, K::None, &[]),
    a(
        "next_tab",
        "Next Tab",
        C::Tab,
        K::None,
        &["ctrl+tab", "ctrl+page_down"],
    ),
    a(
        "previous_tab",
        "Previous Tab",
        C::Tab,
        K::None,
        &["ctrl+shift+tab", "ctrl+page_up"],
    ),
    a("goto_tab", "Go to Tab", C::Tab, K::TabIndex, &[]),
    a(
        "move_tab_left",
        "Move Tab Left",
        C::Tab,
        K::None,
        &["ctrl+shift+page_up"],
    ),
    a(
        "move_tab_right",
        "Move Tab Right",
        C::Tab,
        K::None,
        &["ctrl+shift+page_down"],
    ),
    a("rename_tab", "Rename Tab", C::Tab, K::None, &[]),
    a("duplicate_tab", "Duplicate Tab", C::Tab, K::None, &[]),
    // Phase 3: panes.
    a(
        "split_right",
        "Split Right",
        C::Pane,
        K::Profile,
        &["ctrl+shift+d"],
    ),
    a(
        "split_down",
        "Split Down",
        C::Pane,
        K::Profile,
        &["ctrl+shift+e"],
    ),
    a(
        "close_pane",
        "Close Pane",
        C::Pane,
        K::None,
        &["ctrl+shift+w"],
    ),
    a("focus_pane", "Focus Pane", C::Pane, K::Direction, &[]),
    a(
        "next_pane",
        "Next Pane",
        C::Pane,
        K::None,
        &["ctrl+shift+]"],
    ),
    a(
        "previous_pane",
        "Previous Pane",
        C::Pane,
        K::None,
        &["ctrl+shift+["],
    ),
    a("resize_pane", "Resize Pane", C::Pane, K::Direction, &[]),
    a(
        "toggle_zoom",
        "Zoom Pane",
        C::Pane,
        K::None,
        &["ctrl+shift+z"],
    ),
    a(
        "equalize_panes",
        "Equalize Pane Sizes",
        C::Pane,
        K::None,
        &[],
    ),
    // Phase 3: windows.
    a(
        "new_window",
        "New Window",
        C::Window,
        K::Profile,
        &["ctrl+shift+n"],
    ),
    a("close_window", "Close Window", C::Window, K::None, &[]),
    a(
        "toggle_fullscreen",
        "Toggle Full Screen",
        C::Window,
        K::None,
        &["f11"],
    ),
    // Phase 3: search and prompts.
    a("search", "Find", C::Search, K::None, &["ctrl+shift+f"]),
    a("search_next", "Find Next", C::Search, K::None, &[]),
    a("search_previous", "Find Previous", C::Search, K::None, &[]),
    a(
        "scroll_to_previous_prompt",
        "Previous Prompt",
        C::Scroll,
        K::None,
        &["ctrl+shift+up"],
    ),
    a(
        "scroll_to_next_prompt",
        "Next Prompt",
        C::Scroll,
        K::None,
        &["ctrl+shift+down"],
    ),
    a(
        "select_command_output",
        "Select Command Output",
        C::Clipboard,
        K::None,
        &[],
    ),
    a(
        "copy_command_output",
        "Copy Command Output",
        C::Clipboard,
        K::None,
        &[],
    ),
    a("select_all", "Select All", C::Clipboard, K::None, &[]),
    a(
        "clear_scrollback",
        "Clear Scrollback",
        C::Scroll,
        K::None,
        &[],
    ),
    // Phase 3: app.
    a(
        "open_palette",
        "Command Palette",
        C::App,
        K::PaletteMode,
        &["ctrl+shift+p"],
    ),
    a("open_settings", "Settings", C::App, K::None, &["ctrl+,"]),
    a("open_config_file", "Open Config File", C::App, K::None, &[]),
    a("reload_config", "Reload Config", C::App, K::None, &[]),
    a("set_theme", "Change Theme", C::View, K::Theme, &[]),
    a("import_theme", "Import Theme…", C::App, K::None, &[]),
    a(
        "install_terminfo",
        "Install Terminfo Entry",
        C::App,
        K::None,
        &[],
    ),
    a("show_about", "About", C::App, K::None, &[]),
];

/// The spec of a built-in id.
pub fn builtin(id: &str) -> Option<&'static ActionSpec> {
    BUILTIN_ACTIONS.iter().find(|s| s.id == id)
}

/// A palette-visible entry: a built-in, or a dynamic entry (one per
/// profile for `new_tab:<name>`, one per theme for `set_theme:<name>`;
/// Phase 4 plugin contributions).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// What runs.
    pub action: ActionRef,
    /// Title shown.
    pub title: Cow<'static, str>,
    /// Extra words matched by the palette but not shown (profile program,
    /// theme variant).
    pub keywords: Cow<'static, str>,
    /// Group.
    pub category: Category,
    /// The chord currently bound to exactly this invocation, for display.
    pub chord: Option<String>,
}

/// Why an invocation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionError {
    /// No built-in or registered action has this id.
    Unknown(String),
    /// The argument does not fit [`ArgKind`].
    BadArgument(String),
    /// Not available in this context (no selection, no shell integration).
    Unavailable(&'static str),
    /// Not implemented yet (skeleton).
    NotImplemented,
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown(id) => write!(f, "unknown action {id:?}"),
            Self::BadArgument(m) => write!(f, "bad argument: {m}"),
            Self::Unavailable(why) => write!(f, "not available: {why}"),
            Self::NotImplemented => f.write_str("not implemented yet"),
        }
    }
}

impl std::error::Error for ActionError {}

/// Built-ins plus the dynamic entries of one window (profiles, themes;
/// plugins from Phase 4).
#[derive(Clone, Debug, Default)]
pub struct ActionRegistry {
    dynamic: Vec<Entry>,
}

impl ActionRegistry {
    /// The built-ins only.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the dynamic entries (after profile detection, a theme
    /// directory change or a config reload).
    pub fn set_dynamic(&mut self, entries: Vec<Entry>) {
        self.dynamic = entries;
    }

    /// Whether `action` names a built-in or a registered entry and its
    /// argument fits.
    ///
    /// Skeleton: checks built-in ids and [`ArgKind::None`] only.
    pub fn check(&self, action: &ActionRef) -> Result<(), ActionError> {
        let Some(spec) = builtin(action.id()) else {
            return Err(ActionError::Unknown(action.id().to_owned()));
        };
        match (spec.arg, action.arg()) {
            (ArgKind::None, Some(a)) => Err(ActionError::BadArgument(a.to_owned())),
            _ => Ok(()),
        }
    }

    /// Palette rows for `query`, best first, at most `limit`, ranked by
    /// [`fuzzy_score`] then by recent use (`recent`, most recent first),
    /// then alphabetically.
    ///
    /// Skeleton: empty.
    pub fn search(&self, query: &str, recent: &[ActionRef], limit: usize) -> Vec<Entry> {
        let _ = (query, recent, limit, &self.dynamic);
        Vec::new()
    }
}

/// The palette's fuzzy match (spec section 6.4): `query` must be a
/// case-insensitive subsequence of `candidate`; the score rewards matches
/// at word starts and consecutive runs and penalises gaps. `None` when it
/// does not match. The exact rule is fixed by the spec so ranking is
/// deterministic and testable.
///
/// Skeleton: `None`.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<u32> {
    let _ = (query, candidate);
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn ids_are_unique_and_match_the_config_list() {
        let ids: BTreeSet<_> = BUILTIN_ACTIONS.iter().map(|s| s.id).collect();
        assert_eq!(ids.len(), BUILTIN_ACTIONS.len(), "duplicate id");
        let config: BTreeSet<_> = hermitty_config::BUILTIN_ACTION_IDS
            .iter()
            .copied()
            .collect();
        assert_eq!(ids, config, "core and config disagree on built-in ids");
    }

    #[test]
    fn default_chords_parse() {
        for spec in BUILTIN_ACTIONS {
            for chord in spec.default_chords {
                assert!(
                    crate::keybind::Chord::parse(chord).is_ok(),
                    "{}: {chord}",
                    spec.id
                );
            }
        }
    }
}
