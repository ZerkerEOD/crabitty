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

use crabitty_core::action::BUILTIN_ACTIONS;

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
    pub key: &'static str,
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
}

/// The palette title of action `id`.
pub(crate) fn action_title(id: &str) -> Option<&'static str> {
    BUILTIN_ACTIONS.iter().find(|a| a.id == id).map(|a| a.title)
}

const CMD: u64 = flag::COMMAND;
const SHIFT_CMD: u64 = flag::SHIFT | flag::COMMAND;
const OPT_CMD: u64 = flag::OPTION | flag::COMMAND;
const CTRL_CMD: u64 = flag::CONTROL | flag::COMMAND;

fn action(id: &'static str, key: &'static str, mods: u64) -> Entry {
    action_titled(id, action_title(id).unwrap_or(id), key, mods)
}

fn action_titled(id: &'static str, title: &str, key: &'static str, mods: u64) -> Entry {
    Entry::Item(Item {
        title: title.to_owned(),
        command: Command::Action(id),
        key,
        mods,
    })
}

fn appkit(title: &str, selector: &'static str, key: &'static str, mods: u64) -> Entry {
    Entry::Item(Item {
        title: title.to_owned(),
        command: Command::AppKit(selector),
        key,
        mods,
    })
}

/// The menu bar.
pub(crate) fn main_menu() -> Vec<Menu> {
    let product = crabitty_brand::PRODUCT_NAME;
    let menu = |title: &str, entries: Vec<Entry>| Menu {
        title: title.to_owned(),
        entries,
        windows: false,
    };
    vec![
        menu(
            product,
            vec![
                action_titled("show_about", &format!("About {product}"), "", 0),
                Entry::Separator,
                action_titled("open_settings", "Settings\u{2026}", ",", CMD),
                action("choose_theme", "", 0),
                action("open_config_file", "", 0),
                action("reload_config", "", 0),
                appkit("Plugins\u{2026}", "showPlugins:", "", 0),
                Entry::Separator,
                appkit(&format!("Hide {product}"), "hide:", "h", CMD),
                appkit("Hide Others", "hideOtherApplications:", "h", OPT_CMD),
                appkit("Show All", "unhideAllApplications:", "", 0),
                Entry::Separator,
                action_titled("quit", &format!("Quit {product}"), "q", CMD),
            ],
        ),
        menu(
            "Shell",
            vec![
                action("new_window", "n", CMD),
                action("new_tab", "t", CMD),
                Entry::Separator,
                action("split_right", "d", CMD),
                action("split_down", "d", SHIFT_CMD),
                Entry::Separator,
                action("close_pane", "w", CMD),
                action("close_tab", "", 0),
                action("close_window", "w", SHIFT_CMD),
                Entry::Separator,
                action("move_tab_to_new_window", "", 0),
                action("rename_tab", "", 0),
                Entry::Separator,
                action("pair_device", "", 0),
                action("pair_host", "", 0),
                action("manage_devices", "", 0),
                action("manage_services", "", 0),
                action("manage_sync", "", 0),
            ],
        ),
        menu(
            "Edit",
            vec![
                action("copy", "c", CMD),
                action("paste", "v", CMD),
                action("select_all", "a", CMD),
                Entry::Separator,
                action("search", "f", CMD),
                action("search_next", "g", CMD),
                action("search_previous", "g", SHIFT_CMD),
                Entry::Separator,
                action("clear_scrollback", "k", CMD),
            ],
        ),
        menu(
            "View",
            vec![
                action_titled("increase_font_size", "Bigger", "=", CMD),
                action_titled("decrease_font_size", "Smaller", "-", CMD),
                action_titled("reset_font_size", "Actual Size", "0", CMD),
                Entry::Separator,
                action("toggle_zoom", "", 0),
                action("equalize_panes", "", 0),
                Entry::Separator,
                action("open_overview", "o", SHIFT_CMD),
                action("open_palette", "p", SHIFT_CMD),
                action("toggle_fullscreen", "f", CTRL_CMD),
            ],
        ),
        Menu {
            title: "Window".to_owned(),
            entries: vec![
                appkit("Minimise", "performMiniaturize:", "m", CMD),
                appkit("Zoom", "performZoom:", "", 0),
                Entry::Separator,
                action("next_tab", "}", CMD),
                action("previous_tab", "{", CMD),
                action("next_pane", "]", CMD),
                action("previous_pane", "[", CMD),
                Entry::Separator,
                action("restore_windows", "", 0),
                appkit("Bring All to Front", "arrangeInFront:", "", 0),
            ],
            windows: true,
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
                seen.insert((i.key, i.mods)),
                "{} shares its shortcut",
                i.title
            );
        }
    }

    #[test]
    fn the_brief_s_items_are_there() {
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
}
