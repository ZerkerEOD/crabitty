//! The main menu (renderer spec section 10, macOS): its menus, items,
//! titles and Command-key shortcuts. Pure code; `mac::menu` builds the
//! `NSMenu`s from it.
//!
//! The terminal's commands run the core's actions (the same ids as
//! `[keybinds]` and the command palette, `action::BUILTIN_ACTIONS`), in the
//! window that has the keyboard. The standard items of a Mac application
//! (Hide, Hide Others, Show All, Minimise, Zoom, Bring All to Front) are
//! AppKit's own and go to its responder chain. Shortcuts follow the
//! usual macOS ones (Command+T a new tab, Command+W closes, Command+D a
//! split, as in other Mac terminals).
//!
//! A key the menu takes never reaches the terminal; every other Command key
//! reaches it as Super.
//!
//! The terminal's shortcuts come from the key map ([`Keymap::menu_chord`]):
//! the defaults, or the person's own from `[keybinds]` (a binding to
//! `none` leaves the item without one, and the key then reaches the
//! terminal). The menu bar is built again whenever the configuration is
//! read again, so a change shows at once. AppKit's own items (Hide, Hide
//! Others, Minimise) keep the system's keys. The Help menu is AppKit's
//! help menu, with its search field, and one item of ours that opens the
//! help window.

use crabitty_core::action::BUILTIN_ACTIONS;
use crabitty_core::keybind::Keymap;

use crate::keys::flag;

/// What an item does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    /// A core action by id, in the window that has the keyboard.
    Action(&'static str),
    /// An AppKit message sent along the responder chain (its selector).
    AppKit(&'static str),
}

/// One item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Item {
    /// What the menu shows.
    pub title: String,
    /// What choosing it does.
    pub command: Command,
    /// The key equivalent (`NSMenuItem.keyEquivalent`), empty for none.
    pub key: String,
    /// The modifiers of the key equivalent (`NSEventModifierFlags`).
    pub mods: u64,
}

/// One entry of a menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// An item.
    Item(Item),
    /// A separator.
    Separator,
}

/// One menu of the menu bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Menu {
    /// Its title in the menu bar (the application menu's is replaced by
    /// the application's name by AppKit).
    pub title: String,
    /// Its entries.
    pub entries: Vec<Entry>,
    /// The Window menu (`NSApp.windowsMenu`): AppKit lists the windows in
    /// it.
    pub windows: bool,
    /// The Help menu (`NSApp.helpMenu`): AppKit puts its search field in
    /// it.
    pub help: bool,
}

/// The palette title of action `id`.
pub(crate) fn action_title(id: &str) -> Option<&'static str> {
    BUILTIN_ACTIONS.iter().find(|a| a.id == id).map(|a| a.title)
}

const CMD: u64 = flag::COMMAND;
const OPT_CMD: u64 = flag::OPTION | flag::COMMAND;

/// The key equivalent of action `id` and its modifiers, from the key map:
/// none when no chord with Command runs it, or none the menu can show.
pub(crate) fn shortcut(keymap: &Keymap, id: &str) -> (String, u64) {
    keymap
        .menu_chord(id)
        .and_then(|c| c.menu_key())
        .map_or((String::new(), 0), |k| {
            let mut mods = 0;
            if k.command {
                mods |= flag::COMMAND;
            }
            if k.shift {
                mods |= flag::SHIFT;
            }
            if k.option {
                mods |= flag::OPTION;
            }
            if k.control {
                mods |= flag::CONTROL;
            }
            (k.key, mods)
        })
}

fn action(keymap: &Keymap, id: &'static str) -> Entry {
    action_titled(keymap, id, action_title(id).unwrap_or(id))
}

fn action_titled(keymap: &Keymap, id: &'static str, title: &str) -> Entry {
    let (key, mods) = shortcut(keymap, id);
    Entry::Item(Item {
        title: title.to_owned(),
        command: Command::Action(id),
        key,
        mods,
    })
}

fn appkit(title: &str, selector: &'static str, key: &str, mods: u64) -> Entry {
    Entry::Item(Item {
        title: title.to_owned(),
        command: Command::AppKit(selector),
        key: key.to_owned(),
        mods,
    })
}

/// The title of the Help menu's item that opens the help window.
pub(crate) fn help_title() -> String {
    format!("{} Help", crabitty_brand::PRODUCT_NAME)
}

/// The menu bar, with the shortcuts of `keymap`.
pub(crate) fn main_menu(keymap: &Keymap) -> Vec<Menu> {
    let product = crabitty_brand::PRODUCT_NAME;
    let menu = |title: &str, entries: Vec<Entry>| Menu {
        title: title.to_owned(),
        entries,
        windows: false,
        help: false,
    };
    let k = keymap;
    vec![
        menu(
            product,
            vec![
                action_titled(k, "show_about", &format!("About {product}")),
                Entry::Separator,
                action_titled(k, "open_settings", "Settings\u{2026}"),
                action(k, "choose_theme"),
                action(k, "open_config_file"),
                action(k, "reload_config"),
                appkit("Plugins\u{2026}", "showPlugins:", "", 0),
                Entry::Separator,
                appkit(&format!("Hide {product}"), "hide:", "h", CMD),
                appkit("Hide Others", "hideOtherApplications:", "h", OPT_CMD),
                appkit("Show All", "unhideAllApplications:", "", 0),
                Entry::Separator,
                action_titled(k, "quit", &format!("Quit {product}")),
            ],
        ),
        menu(
            "Shell",
            vec![
                action(k, "new_window"),
                action(k, "new_tab"),
                Entry::Separator,
                action(k, "split_right"),
                action(k, "split_down"),
                Entry::Separator,
                action(k, "pane_to_tab"),
                action(k, "move_pane_to_tab"),
                action(k, "move_pane_to_window"),
                Entry::Separator,
                action(k, "close_pane"),
                action(k, "close_tab"),
                action(k, "close_window"),
                Entry::Separator,
                action(k, "detach_pane"),
                action(k, "detach_tab"),
                action_titled(k, "session_detach", "Detach This Window"),
                action(k, "session_end_all"),
                Entry::Separator,
                action(k, "move_tab_to_new_window"),
                action(k, "move_tab_to_window"),
                action(k, "rename_tab"),
                Entry::Separator,
                action(k, "pair_device"),
                action(k, "pair_host"),
                action(k, "manage_devices"),
                action(k, "manage_services"),
                action(k, "manage_sync"),
            ],
        ),
        menu(
            "Edit",
            vec![
                action(k, "copy"),
                action(k, "paste"),
                action(k, "select_all"),
                Entry::Separator,
                action(k, "search"),
                action(k, "search_next"),
                action(k, "search_previous"),
                Entry::Separator,
                action(k, "clear_scrollback"),
            ],
        ),
        menu(
            "View",
            vec![
                action_titled(k, "increase_font_size", "Bigger"),
                action_titled(k, "decrease_font_size", "Smaller"),
                action_titled(k, "reset_font_size", "Actual Size"),
                Entry::Separator,
                action(k, "toggle_zoom"),
                action(k, "equalize_panes"),
                Entry::Separator,
                action(k, "open_overview"),
                action(k, "open_palette"),
                action(k, "toggle_fullscreen"),
            ],
        ),
        Menu {
            title: "Window".to_owned(),
            entries: vec![
                appkit("Minimise", "performMiniaturize:", "m", CMD),
                appkit("Zoom", "performZoom:", "", 0),
                Entry::Separator,
                action(k, "next_tab"),
                action(k, "previous_tab"),
                action(k, "next_pane"),
                action(k, "previous_pane"),
                Entry::Separator,
                action(k, "restore_windows"),
                appkit("Bring All to Front", "arrangeInFront:", "", 0),
            ],
            windows: true,
            help: false,
        },
        Menu {
            title: "Help".to_owned(),
            entries: vec![action_titled(k, "open_help", &help_title())],
            windows: false,
            help: true,
        },
    ]
}

/// The standard AppKit action (its selector) a terminal item stands for
/// when the window in front is not a terminal (the settings window, the
/// theme chooser): Copy, Paste and Select All edit its text fields, the
/// close items close it.
pub(crate) fn panel_selector(action: &str) -> Option<&'static str> {
    match action {
        "copy" => Some("copy:"),
        "paste" => Some("paste:"),
        "select_all" => Some("selectAll:"),
        "close_pane" | "close_tab" | "close_window" => Some("performClose:"),
        _ => None,
    }
}

/// The menu bar's items that move a pane or a tab (the swaps are in the
/// command palette and the key editor only).
pub(crate) const MOVE_ITEMS: [&str; 4] = [
    "pane_to_tab",
    "move_pane_to_tab",
    "move_pane_to_window",
    "move_tab_to_window",
];

/// What the menu bar knows of the window with the keyboard when it greys a
/// moving item.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MoveFacts {
    /// Panes of the selected tab.
    pub panes_in_tab: usize,
    /// Tabs of the window (a plugin's page shown as a tab is not one).
    pub tabs: usize,
    /// The selected tab is a plugin's page.
    pub view_tab: bool,
    /// Other terminal windows of this process.
    pub other_windows: usize,
}

/// The sentences of the core's own refusals (the window moves of the
/// core) for the cases the menu bar can tell from the window's tabs and
/// panes. Every other refusal (a read-only or ended session, the other
/// window cannot take it) greys nothing here: the action says why when it
/// is chosen, with the core's sentence.
const ONLY_PANE: &str = "This pane is the only one in its tab, so it is a tab of its own already.";
const NO_OTHER_TAB: &str = "This window has no other tab to move the pane into.";
const NO_OTHER_WINDOW: &str = "No other window is open.";
const VIEW_TAB: &str = "A plugin's page stays in its window and cannot be moved.";

/// Why the moving item `id` is greyed in the menu bar, in one sentence;
/// `None` when it can be chosen (or `id` is not a moving item).
pub(crate) fn move_refusal(id: &str, f: MoveFacts) -> Option<&'static str> {
    if !MOVE_ITEMS.contains(&id) {
        return None;
    }
    if f.view_tab {
        return Some(VIEW_TAB);
    }
    match id {
        "pane_to_tab" if f.panes_in_tab < 2 => Some(ONLY_PANE),
        "move_pane_to_tab" if f.tabs < 2 => Some(NO_OTHER_TAB),
        "move_pane_to_window" | "move_tab_to_window" if f.other_windows == 0 => {
            Some(NO_OTHER_WINDOW)
        }
        _ => None,
    }
}

/// Every item of the menu bar, in order.
#[cfg(test)]
pub(crate) fn items(menus: &[Menu]) -> impl Iterator<Item = &Item> {
    menus.iter().flat_map(|m| {
        m.entries.iter().filter_map(|e| match e {
            Entry::Item(i) => Some(i),
            Entry::Separator => None,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::ActionRef;
    use crabitty_core::keybind::MACOS_MENU_CHORDS;

    /// The menu bar with the Mac's default menu keys written out as
    /// `[keybinds]` lines (so that the tests read the same on every
    /// system), and `lines` in place of a default with the same key or the
    /// same action.
    fn menu_with(lines: &[(&str, &str)]) -> Vec<Menu> {
        let mut text = String::from("[keybinds]\n");
        for (chord, id) in MACOS_MENU_CHORDS {
            if !lines.iter().any(|(c, a)| c == chord || a == id) {
                text.push_str(&format!("\"{chord}\" = \"{id}\"\n"));
            }
        }
        for (chord, id) in lines {
            text.push_str(&format!("\"{chord}\" = \"{id}\"\n"));
        }
        let config = crabitty_config::parse_str(&text, crabitty_config::Layer::User)
            .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
            .config;
        super::main_menu(&Keymap::build(&config.keybinds).0)
    }

    /// The menu bar with the default keys.
    fn main_menu() -> Vec<Menu> {
        menu_with(&[])
    }

    #[test]
    fn every_action_exists_and_parses() {
        let menus = main_menu();
        for i in items(&menus) {
            if let Command::Action(id) = i.command {
                assert!(action_title(id).is_some(), "{id} is not a built-in action");
                assert!(ActionRef::parse(id).is_ok(), "{id}");
            }
        }
    }

    #[test]
    fn a_panel_in_front_gets_editing_and_closing() {
        assert_eq!(panel_selector("paste"), Some("paste:"));
        assert_eq!(panel_selector("select_all"), Some("selectAll:"));
        assert_eq!(panel_selector("close_window"), Some("performClose:"));
        // Everything else still goes to the terminal.
        assert_eq!(panel_selector("new_tab"), None);
        assert_eq!(panel_selector("open_settings"), None);
    }

    #[test]
    fn no_two_items_share_a_shortcut() {
        let menus = main_menu();
        let mut seen = std::collections::BTreeSet::new();
        for i in items(&menus) {
            if i.key.is_empty() {
                continue;
            }
            assert!(i.mods & flag::COMMAND != 0, "{} has no Command", i.title);
            assert!(
                seen.insert((i.key.clone(), i.mods)),
                "{} shares its shortcut",
                i.title
            );
        }
    }

    #[test]
    fn the_menu_s_items_are_there() {
        let menus = main_menu();
        let find = |title: &str| items(&menus).find(|i| i.title == title).cloned();
        let product = crabitty_brand::PRODUCT_NAME;
        for (title, key) in [
            (format!("About {product}"), ""),
            (format!("Hide {product}"), "h"),
            (format!("Quit {product}"), "q"),
            ("New Window".to_owned(), "n"),
            ("New Tab".to_owned(), "t"),
            ("Close Pane".to_owned(), "w"),
            ("Close Window".to_owned(), "w"),
            ("Copy".to_owned(), "c"),
            ("Paste".to_owned(), "v"),
            ("Select All".to_owned(), "a"),
            ("Split Right".to_owned(), "d"),
            ("Split Down".to_owned(), "d"),
            ("Settings\u{2026}".to_owned(), ","),
            ("Open Config File".to_owned(), ""),
        ] {
            let i = find(&title).unwrap_or_else(|| panic!("no item {title}"));
            assert_eq!(i.key, key, "{title}");
        }
        assert!(menus.iter().filter(|m| m.windows).count() == 1);
        // Titles a person reads carry no internal ids.
        for i in items(&menus) {
            assert!(!i.title.contains('_'), "{}", i.title);
        }
    }

    // Broken, this shows the menu bar keeping its built-in shortcut after
    // the person moved it in [keybinds], or offering one they removed (the
    // menu would then take the key before the terminal sees it).
    #[test]
    fn the_shortcuts_follow_the_key_map() {
        let find = |menus: &[Menu], title: &str| {
            items(menus)
                .find(|i| i.title == title)
                .cloned()
                .unwrap_or_else(|| panic!("no item {title}"))
        };
        let menus = menu_with(&[("super+y", "new_tab")]);
        let tab = find(&menus, "New Tab");
        assert_eq!((tab.key.as_str(), tab.mods), ("y", CMD));
        let menus = menu_with(&[("super+t", "none")]);
        let tab = find(&menus, "New Tab");
        assert_eq!(tab.key, "", "a removed key leaves the item without one");
        // A shortcut with Shift and Option comes through whole.
        let menus = menu_with(&[("shift+alt+super+k", "clear_scrollback")]);
        let clear = find(&menus, "Clear Scrollback");
        assert_eq!(clear.key, "k");
        assert_eq!(clear.mods, flag::SHIFT | flag::OPTION | flag::COMMAND);
        // AppKit's own items keep the system's keys.
        assert_eq!(find(&menus, "Minimise").key, "m");
    }

    // Broken, this shows the moving items missing from the Shell menu, out
    // of their places beside the pane and tab items, or the swaps in the
    // menu bar (they belong to the palette and the key editor).
    #[test]
    fn the_shell_menu_moves_panes_and_tabs() {
        let menus = main_menu();
        let shell = menus
            .iter()
            .find(|m| m.title == "Shell")
            .expect("the Shell menu");
        let ids: Vec<&str> = shell
            .entries
            .iter()
            .map(|e| match e {
                Entry::Item(Item {
                    command: Command::Action(id),
                    ..
                }) => *id,
                Entry::Item(_) => "appkit",
                Entry::Separator => "-",
            })
            .collect();
        let at = |id: &str| {
            ids.iter()
                .position(|x| *x == id)
                .unwrap_or_else(|| panic!("no {id} in {ids:?}"))
        };
        for id in MOVE_ITEMS {
            at(id);
        }
        assert_eq!(at("pane_to_tab"), at("split_down") + 2);
        assert_eq!(at("move_pane_to_tab"), at("pane_to_tab") + 1);
        assert_eq!(at("move_pane_to_window"), at("move_pane_to_tab") + 1);
        assert_eq!(at("move_tab_to_window"), at("move_tab_to_new_window") + 1);
        let find = |title: &str| items(&menus).find(|i| i.title == title).cloned();
        for title in [
            "Move Pane to New Tab",
            "Move Pane to Tab\u{2026}",
            "Move Pane to Window\u{2026}",
            "Move Tab to Window\u{2026}",
        ] {
            assert!(find(title).is_some(), "no item {title}");
        }
        assert!(
            items(&menus).all(|i| i.command != Command::Action("swap_pane")),
            "the swaps stay out of the menu bar"
        );
    }

    // Broken, this shows a moving item offered where it cannot run (one
    // pane, one tab, no other window, a plugin's page) or greyed where it
    // can, or greyed without its reason.
    #[test]
    fn a_moving_item_is_greyed_with_its_reason() {
        let alone = MoveFacts {
            panes_in_tab: 1,
            tabs: 1,
            view_tab: false,
            other_windows: 0,
        };
        for id in MOVE_ITEMS {
            let why = move_refusal(id, alone).unwrap_or_else(|| panic!("{id} not greyed"));
            assert!(why.ends_with('.') && !why.contains('_'), "{why}");
        }
        let roomy = MoveFacts {
            panes_in_tab: 2,
            tabs: 2,
            view_tab: false,
            other_windows: 1,
        };
        for id in MOVE_ITEMS {
            assert_eq!(move_refusal(id, roomy), None, "{id}");
        }
        assert_eq!(
            move_refusal("move_tab_to_window", MoveFacts { tabs: 1, ..roomy }),
            None,
            "a window's only tab moves as the whole window"
        );
        assert_eq!(
            move_refusal(
                "pane_to_tab",
                MoveFacts {
                    view_tab: true,
                    ..roomy
                }
            ),
            Some(VIEW_TAB)
        );
        assert_eq!(move_refusal("new_tab", alone), None);
    }

    // Broken, this shows the Help menu missing (no search field from
    // AppKit) or its item not opening the help window.
    #[test]
    fn the_help_menu_opens_the_help_window() {
        let menus = main_menu();
        let help: Vec<&Menu> = menus.iter().filter(|m| m.help).collect();
        assert_eq!(help.len(), 1);
        assert_eq!(help[0].title, "Help");
        let item = items(&menus)
            .find(|i| i.title == help_title())
            .expect("the help item");
        assert_eq!(item.command, Command::Action("open_help"));
    }
}
