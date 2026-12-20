//! Action ids to what the client does (spec 9.4): the ids of
//! `[client.prefix_keys]` and direct `[keybinds]` (the GUI's action ids and
//! [`CLIENT_ACTION_IDS`](crate::input::CLIENT_ACTION_IDS)), with an optional
//! `:argument`.

use crabitty_core::layout::Direction;

/// What an action id asks the client to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// `detach`.
    Detach,
    /// `open_as_window`: the session in a real window, then detach.
    OpenAsWindow,
    /// `new_tab`.
    NewTab,
    /// `close_tab` (with confirmation).
    CloseTab,
    /// `next_tab`.
    NextTab,
    /// `previous_tab`.
    PreviousTab,
    /// `goto_tab:N` (1-based).
    GotoTab(usize),
    /// `move_tab_left` / `move_tab_right`.
    MoveTab {
        /// Towards the end.
        right: bool,
    },
    /// `rename_tab` (asks for the name).
    RenameTab,
    /// `duplicate_tab`.
    DuplicateTab,
    /// `split_right`.
    SplitRight,
    /// `split_down`.
    SplitDown,
    /// `close_pane` (with confirmation).
    ClosePane,
    /// `focus_pane:<dir>`.
    FocusPane(Direction),
    /// `next_pane` / `previous_pane`.
    CyclePane {
        /// Forward.
        forward: bool,
    },
    /// `resize_pane:<dir>`.
    ResizePane(Direction),
    /// `toggle_zoom`.
    ToggleZoom,
    /// `equalize_panes`.
    Equalize,
    /// `rename_session` (asks for the name).
    RenameSession,
    /// `park_pane`.
    ParkPane,
    /// `toggle_tray`.
    ToggleTray,
    /// `restore_parked` and `restore_parked_split` (beside the focused
    /// pane), `restore_parked_here` (swapped with it), `restore_parked_tab`;
    /// each opens the picker.
    RestoreParked(super::link::RestoreHow),
    /// `dismiss_parked` (picker).
    DismissParked,
    /// `monitor_activity` (toggle).
    MonitorActivity,
    /// `monitor_silence` (asks for seconds).
    MonitorSilence,
    /// `job_foreground` / `job_background` (picker).
    Job {
        /// `bg` instead of `fg`.
        background: bool,
    },
    /// `copy_mode`.
    CopyMode,
    /// `search` (copy mode with its search prompt).
    Search,
    /// `scroll_page_up` and friends: copy mode, moved.
    Scroll(ScrollTo),
    /// `session_picker`.
    SessionPicker,
    /// `open_palette`.
    Palette,
    /// `redraw`.
    Redraw,
    /// `key_help`.
    KeyHelp,
    /// `session_programs`: the programs that control the session, with
    /// the disconnect key where the client may manage the session.
    SessionPrograms,
    /// `bring_here`: a session, tab or pane of the same daemon into this
    /// session (asks for its name).
    BringHere,
    /// `session_end_all`: every session the client may end, after a
    /// question.
    EndAllSessions,
    /// `detach_pane`: the focused pane into a session of its own.
    DetachPane,
    /// `history`: the History screen opens, or closes when it is open.
    History,
    /// `pane_to_tab`: the focused pane becomes a tab of its own.
    PaneToTab,
    /// `swap_pane:<dir>`: the focused pane changes places with its
    /// neighbour.
    SwapPane(Direction),
    /// `move_pane_to_tab`: the focused pane joins another tab (asks for
    /// its number when there are several).
    MovePaneToTab,
    /// `move_pane_to_window`: the focused pane goes to another session of
    /// the same daemon as a tab (asks for its name).
    MovePaneToWindow,
    /// `move_tab_to_window`: the active tab goes to another session of the
    /// same daemon (asks for its name).
    MoveTabToWindow,
    /// `paste`, `copy` and others that have no meaning in the terminal
    /// client: a message, nothing else.
    Unavailable(String),
    /// `none`.
    Nothing,
}

/// Where a scroll action goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollTo {
    /// One line up.
    LineUp,
    /// One line down.
    LineDown,
    /// A page up.
    PageUp,
    /// A page down.
    PageDown,
    /// The oldest row.
    Top,
    /// The live screen.
    Bottom,
}

/// Parses an action reference (`id` or `id:argument`). `None` for an id the
/// client does not know at all (a plugin's namespaced id).
#[must_use]
pub fn parse(action: &str) -> Option<Action> {
    let (id, arg) = match action.split_once(':') {
        Some((i, a)) => (i, Some(a)),
        None => (action, None),
    };
    let dir = || arg.and_then(Direction::parse);
    Some(match id {
        "none" => Action::Nothing,
        "detach" | "session_detach" => Action::Detach,
        "new_tab" => Action::NewTab,
        "close_tab" => Action::CloseTab,
        "next_tab" => Action::NextTab,
        "previous_tab" => Action::PreviousTab,
        "goto_tab" => Action::GotoTab(arg.and_then(|a| a.parse().ok()).filter(|n| *n > 0)?),
        "move_tab_left" => Action::MoveTab { right: false },
        "move_tab_right" => Action::MoveTab { right: true },
        "rename_tab" => Action::RenameTab,
        "duplicate_tab" => Action::DuplicateTab,
        "split_right" => Action::SplitRight,
        "split_down" => Action::SplitDown,
        "close_pane" => Action::ClosePane,
        "focus_pane" => Action::FocusPane(dir()?),
        "next_pane" => Action::CyclePane { forward: true },
        "previous_pane" => Action::CyclePane { forward: false },
        "resize_pane" => Action::ResizePane(dir()?),
        "toggle_zoom" => Action::ToggleZoom,
        "equalize_panes" => Action::Equalize,
        "rename_session" => Action::RenameSession,
        "park_pane" => Action::ParkPane,
        "toggle_tray" => Action::ToggleTray,
        "restore_parked" | "restore_parked_split" => {
            Action::RestoreParked(super::link::RestoreHow::Split)
        }
        "restore_parked_here" => Action::RestoreParked(super::link::RestoreHow::Replace),
        "restore_parked_tab" => Action::RestoreParked(super::link::RestoreHow::Tab),
        "dismiss_parked" => Action::DismissParked,
        "monitor_activity" => Action::MonitorActivity,
        "monitor_silence" => Action::MonitorSilence,
        "job_foreground" => Action::Job { background: false },
        "job_background" => Action::Job { background: true },
        "copy_mode" => Action::CopyMode,
        "search" => Action::Search,
        "scroll_line_up" => Action::Scroll(ScrollTo::LineUp),
        "scroll_line_down" => Action::Scroll(ScrollTo::LineDown),
        "scroll_page_up" => Action::Scroll(ScrollTo::PageUp),
        "scroll_page_down" => Action::Scroll(ScrollTo::PageDown),
        "scroll_to_top" => Action::Scroll(ScrollTo::Top),
        "scroll_to_bottom" => Action::Scroll(ScrollTo::Bottom),
        "session_picker" => Action::SessionPicker,
        "open_as_window" => Action::OpenAsWindow,
        "open_palette" => Action::Palette,
        "redraw" => Action::Redraw,
        "key_help" => Action::KeyHelp,
        "session_programs" => Action::SessionPrograms,
        "bring_here" => Action::BringHere,
        "session_end_all" => Action::EndAllSessions,
        "detach_pane" => Action::DetachPane,
        "history" => Action::History,
        "pane_to_tab" => Action::PaneToTab,
        "swap_pane" => Action::SwapPane(dir()?),
        "move_pane_to_tab" => Action::MovePaneToTab,
        "move_pane_to_window" => Action::MovePaneToWindow,
        "move_tab_to_window" => Action::MoveTabToWindow,
        other if crabitty_config::BUILTIN_ACTION_IDS.contains(&other) => {
            Action::Unavailable(other.to_owned())
        }
        _ => return None,
    })
}

/// The ids the palette offers (`:`), in the order shown.
pub const PALETTE_IDS: &[&str] = &[
    "detach",
    "new_tab",
    "close_tab",
    "next_tab",
    "previous_tab",
    "move_tab_left",
    "move_tab_right",
    "rename_tab",
    "duplicate_tab",
    "split_right",
    "split_down",
    "close_pane",
    "next_pane",
    "previous_pane",
    "toggle_zoom",
    "equalize_panes",
    "rename_session",
    "park_pane",
    "toggle_tray",
    "restore_parked",
    "restore_parked_split",
    "restore_parked_here",
    "restore_parked_tab",
    "dismiss_parked",
    "monitor_activity",
    "monitor_silence",
    "job_foreground",
    "job_background",
    "copy_mode",
    "search",
    "redraw",
    "key_help",
    "session_programs",
    "bring_here",
    "detach_pane",
    "session_end_all",
    "history",
    "pane_to_tab",
    "move_pane_to_tab",
    "move_pane_to_window",
    "move_tab_to_window",
    "swap_pane:left",
    "swap_pane:right",
    "swap_pane:up",
    "swap_pane:down",
];

/// Palette entries matching `query`: every character of the query in order
/// (a subsequence, case folded), shortest id first.
#[must_use]
pub fn palette_matches(query: &str) -> Vec<&'static str> {
    let q: Vec<char> = query.to_lowercase().chars().filter(|c| *c != ' ').collect();
    let mut v: Vec<&'static str> = PALETTE_IDS
        .iter()
        .copied()
        .filter(|id| {
            let mut it = q.iter().peekable();
            for c in id.chars() {
                if it
                    .peek()
                    .is_some_and(|q| **q == c || (**q == '_' && c == ' '))
                {
                    it.next();
                }
            }
            it.peek().is_none()
        })
        .collect();
    v.sort_by_key(|id| (!id.starts_with(&*query.to_lowercase()), id.len()));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::link::RestoreHow;

    #[test]
    fn every_default_prefix_key_names_an_action_the_client_runs() {
        for (key, action) in crate::input::DEFAULT_PREFIX_KEYS {
            let a = parse(action).unwrap_or_else(|| panic!("{key} -> {action}"));
            assert!(
                !matches!(a, Action::Unavailable(_) | Action::Nothing),
                "{key} -> {action} does nothing in the client"
            );
        }
    }

    #[test]
    fn every_client_action_id_parses() {
        for id in crate::input::CLIENT_ACTION_IDS {
            assert!(parse(id).is_some(), "{id}");
        }
    }

    #[test]
    fn arguments() {
        assert_eq!(parse("goto_tab:10"), Some(Action::GotoTab(10)));
        assert_eq!(parse("goto_tab:0"), None);
        assert_eq!(parse("goto_tab"), None);
        assert_eq!(
            parse("focus_pane:left"),
            Some(Action::FocusPane(Direction::Left))
        );
        assert_eq!(parse("focus_pane:sideways"), None);
        assert_eq!(
            parse("resize_pane:down"),
            Some(Action::ResizePane(Direction::Down))
        );
        assert_eq!(
            parse("restore_parked_tab"),
            Some(Action::RestoreParked(RestoreHow::Tab))
        );
        assert_eq!(
            parse("increase_font_size"),
            Some(Action::Unavailable("increase_font_size".into()))
        );
        assert_eq!(parse("some.plugin_action"), None);
    }

    #[test]
    fn restore_actions_put_the_task_beside_unless_here_or_a_tab_is_asked() {
        for (id, how) in [
            ("restore_parked", RestoreHow::Split),
            ("restore_parked_split", RestoreHow::Split),
            ("restore_parked_here", RestoreHow::Replace),
            ("restore_parked_tab", RestoreHow::Tab),
        ] {
            assert_eq!(parse(id), Some(Action::RestoreParked(how)), "{id}");
            assert!(PALETTE_IDS.contains(&id), "{id}");
        }
    }

    /// Broken, this shows the settings window's list of the terminal
    /// client's keys and this client's palette out of step: an action the
    /// client runs that the list offers no key for, or a row in the list
    /// the client cannot run (the list is kept by hand in the core).
    #[test]
    fn the_settings_key_list_and_the_palette_agree() {
        use crabitty_core::settings::keys::{KeyList, KeysModel};
        let model = KeysModel::from_config(&crabitty_config::Config::default());
        let listed: Vec<String> = model
            .rows_of(KeyList::Client)
            .into_iter()
            .filter_map(|i| model.row_at(i).map(|r| r.action.clone()))
            .collect();
        let listed_actions: Vec<Action> = listed.iter().filter_map(|a| parse(a)).collect();
        for a in &listed {
            let parsed = parse(a).unwrap_or_else(|| panic!("{a} is listed but unknown here"));
            assert!(
                !matches!(parsed, Action::Unavailable(_)),
                "{a} is listed but does nothing in the terminal client"
            );
        }
        for id in PALETTE_IDS {
            let parsed = parse(id).unwrap_or_else(|| panic!("{id}"));
            assert!(
                listed_actions.contains(&parsed),
                "{id} is in the palette but the key list offers no key for it"
            );
        }
    }

    /// Broken, this shows the actions that move panes and tabs unknown
    /// to the terminal client, called unavailable, or swapping without its
    /// direction taken as something else.
    #[test]
    fn the_moving_actions_parse() {
        assert_eq!(parse("pane_to_tab"), Some(Action::PaneToTab));
        assert_eq!(parse("move_pane_to_tab"), Some(Action::MovePaneToTab));
        assert_eq!(parse("move_pane_to_window"), Some(Action::MovePaneToWindow));
        assert_eq!(parse("move_tab_to_window"), Some(Action::MoveTabToWindow));
        assert_eq!(parse("swap_pane:up"), Some(Action::SwapPane(Direction::Up)));
        assert_eq!(parse("swap_pane"), None);
        assert_eq!(parse("swap_pane:sideways"), None);
        for id in [
            "pane_to_tab",
            "move_pane_to_tab",
            "move_pane_to_window",
            "move_tab_to_window",
            "swap_pane:left",
            "swap_pane:down",
        ] {
            assert!(PALETTE_IDS.contains(&id), "{id}");
        }
        // The prefix key for a pane to a tab of its own.
        assert!(
            crate::input::DEFAULT_PREFIX_KEYS
                .iter()
                .any(|(k, a)| *k == "!" && *a == "pane_to_tab")
        );
    }

    #[test]
    fn palette_is_a_subsequence_match() {
        let m = palette_matches("spr");
        assert_eq!(m.first(), Some(&"split_right"));
        assert!(palette_matches("zzz").is_empty());
        // The exact id first, then the longer ones it starts.
        assert_eq!(palette_matches("detach"), vec!["detach", "detach_pane"]);
        assert_eq!(palette_matches("bring").first(), Some(&"bring_here"));
        assert_eq!(palette_matches("end all").first(), Some(&"session_end_all"));
        for id in PALETTE_IDS {
            assert!(parse(id).is_some(), "{id}");
        }
    }
}
