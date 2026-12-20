//! `[keybinds]` values: an action id with an optional argument
//! (`docs/specs/daily-driver.md` sections 6.2 and 15).
//!
//! Schema v1 extended compatibly: Phase 2 accepted exactly the
//! [`Action`](crate::Action) names; every such value is still valid and
//! means the same. New are the Phase 3 built-in ids, an argument after a
//! colon (`new_tab:Ubuntu`) and, for Phase 4 plugins, namespaced ids
//! (`publisher.plugin.verb`), which the validator accepts by syntax alone.

use std::borrow::Cow;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Action;

/// Longest accepted value, in bytes.
pub const MAX_ACTION_REF_BYTES: usize = 256;

/// Every built-in action id the validator accepts without a namespace.
/// The core's registry (`core::action::BUILTIN_ACTIONS`) must list
/// exactly these; a core test checks it.
pub const BUILTIN_ACTION_IDS: &[&str] = &[
    "none",
    "copy",
    "paste",
    "paste_selection",
    "increase_font_size",
    "decrease_font_size",
    "reset_font_size",
    "scroll_line_up",
    "scroll_line_down",
    "scroll_page_up",
    "scroll_page_down",
    "scroll_to_top",
    "scroll_to_bottom",
    "new_tab",
    "close_tab",
    "next_tab",
    "previous_tab",
    "goto_tab",
    "move_tab_left",
    "move_tab_right",
    "rename_tab",
    "duplicate_tab",
    "close_other_tabs",
    "move_tab_to_new_window",
    "split_right",
    "split_down",
    "close_pane",
    "focus_pane",
    "next_pane",
    "previous_pane",
    "resize_pane",
    "toggle_zoom",
    "equalize_panes",
    "new_window",
    "close_window",
    "restore_windows",
    "toggle_fullscreen",
    "search",
    "search_next",
    "search_previous",
    "scroll_to_previous_prompt",
    "scroll_to_next_prompt",
    "select_command_output",
    "copy_command_output",
    "select_all",
    "clear_scrollback",
    "open_palette",
    "open_settings",
    "open_config_file",
    "reload_config",
    "set_theme",
    "choose_theme",
    "opacity_up",
    "opacity_down",
    "import_theme",
    "install_terminfo",
    "show_about",
    "quit",
    // Phase 6 pages (docs/specs/supporter-services.md 15).
    "pair_device",
    "pair_host",
    "manage_devices",
    "manage_services",
    "manage_sync",
    // Background tasks (docs/specs/background-tasks.md section 10).
    "park_pane",
    "restore_parked",
    "restore_parked_split",
    "restore_parked_here",
    "restore_parked_tab",
    "dismiss_parked",
    "toggle_tray",
    "job_foreground",
    "job_background",
    // Session windows (docs/specs/remote-sessions.md 10.1).
    "session_detach",
    "session_promote",
    "rename_window",
    "session_kill",
    "session_end_idle",
    "session_follow",
    // The overview (docs/specs/remote-sessions.md 32).
    "open_overview",
    // Ending every session, detaching one pane or one tab, and help.
    "session_end_all",
    "detach_pane",
    "detach_tab",
    "open_help",
    // The right-click the window kept for its menu, given to the program.
    "send_right_click",
    // Moving panes and tabs inside a window and to another open window.
    "pane_to_tab",
    "move_pane_to_tab",
    "move_pane_to_window",
    "move_tab_to_window",
    "swap_pane",
];

/// Why a string is not an action reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionRefError(pub String);

impl std::fmt::Display for ActionRefError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ActionRefError {}

/// `id` or `id:argument`.
///
/// - `id`: a built-in id (one of [`BUILTIN_ACTION_IDS`]), or a namespaced
///   id: two or more dot-separated words of `a-z`, `0-9`, `_` and `-`.
/// - `argument`: 1 to 200 bytes without control characters.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ActionRef(String);

impl ActionRef {
    /// The `none` action (removes a binding).
    pub fn none() -> Self {
        Self("none".into())
    }

    /// Parses and checks the syntax above.
    pub fn parse(s: &str) -> Result<Self, ActionRefError> {
        check_action(s, &[]).map(|()| Self(s.to_owned()))
    }
}

/// Checks the [`ActionRef`] syntax, accepting `extra` built-in ids besides
/// [`BUILTIN_ACTION_IDS`] (the in-terminal client's own actions,
/// [`crate::remote::CLIENT_ACTION_IDS`]).
pub(crate) fn check_action(s: &str, extra: &[&str]) -> Result<(), ActionRefError> {
    {
        let bad = |why: &str| Err(ActionRefError(format!("invalid action {s:?}: {why}")));
        if s.is_empty() || s.len() > MAX_ACTION_REF_BYTES {
            return bad("must be 1 to 256 bytes");
        }
        let (id, arg) = match s.split_once(':') {
            Some((i, a)) => (i, Some(a)),
            None => (s, None),
        };
        if let Some(a) = arg
            && (a.is_empty() || a.len() > 200 || a.chars().any(char::is_control))
        {
            return bad("the argument must be 1 to 200 bytes without control characters");
        }
        let word = |w: &str| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        };
        if id.contains('.') {
            if !id.split('.').all(word) {
                return bad("a namespaced id is dot-separated words of a-z, 0-9, `_` and `-`");
            }
        } else if !BUILTIN_ACTION_IDS.contains(&id) && !extra.contains(&id) {
            return bad("not a built-in action");
        }
        Ok(())
    }
}

impl ActionRef {
    /// The whole value.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The id part.
    pub fn id(&self) -> &str {
        self.0.split_once(':').map_or(&self.0, |(i, _)| i)
    }

    /// The argument after the colon, if any.
    pub fn arg(&self) -> Option<&str> {
        self.0.split_once(':').map(|(_, a)| a)
    }

    /// Whether this is a namespaced (plugin) id.
    pub fn is_namespaced(&self) -> bool {
        self.id().contains('.')
    }

    /// The Phase 2 action this names, if it is one and has no argument.
    pub fn builtin_phase2(&self) -> Option<Action> {
        if self.arg().is_some() {
            return None;
        }
        Action::from_id(self.id())
    }
}

impl From<Action> for ActionRef {
    fn from(a: Action) -> Self {
        Self(a.id().to_owned())
    }
}

impl TryFrom<String> for ActionRef {
    type Error = ActionRefError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
    }
}

impl From<ActionRef> for String {
    fn from(a: ActionRef) -> Self {
        a.0
    }
}

impl std::fmt::Display for ActionRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl JsonSchema for ActionRef {
    fn schema_name() -> Cow<'static, str> {
        "ActionRef".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "description": "An action id, optionally followed by `:argument`: a built-in id (see `x-builtin-actions`) or a namespaced plugin id such as `publisher.plugin.verb`.",
            "maxLength": MAX_ACTION_REF_BYTES,
            "pattern": "^(?:[a-z][a-z0-9_]*|[a-z0-9_-]+(?:\\.[a-z0-9_-]+)+)(?::[^\\u0000-\\u001f\\u007f]{1,200})?$",
            "x-builtin-actions": BUILTIN_ACTION_IDS,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_2_values_still_parse() {
        for id in crate::keys::ACTIONS {
            let a = ActionRef::parse(id).unwrap();
            assert_eq!(a.builtin_phase2().map(Action::id), Some(*id));
        }
    }

    #[test]
    fn forms() {
        let a = ActionRef::parse("new_tab:Ubuntu 24.04").unwrap();
        assert_eq!((a.id(), a.arg()), ("new_tab", Some("Ubuntu 24.04")));
        assert!(a.builtin_phase2().is_none());
        assert!(
            ActionRef::parse("dev.example.ssh.connect")
                .unwrap()
                .is_namespaced()
        );
        for bad in ["", "Copy", "nope", "new_tab:", "a..b", "x.Y", "copy:\u{7}"] {
            assert!(ActionRef::parse(bad).is_err(), "{bad:?}");
        }
        assert!(ActionRef::parse(&"x".repeat(300)).is_err());
    }
}
