//! Native popup menus from the core's [`MenuItem`]s (daily-driver spec
//! 4.4: `Host::show_menu` → `TrackPopupMenuEx` → `menu_selected`). Pure
//! code: the Win32 layer appends the entries with `AppendMenuW` and tracks
//! the menu with `TPM_RETURNCMD`, which returns the chosen command id, or
//! 0 when the menu was dismissed (Microsoft Learn, "TrackPopupMenuEx").

use crabitty_config::ActionRef;
use crabitty_core::MenuItem;

/// One entry to append.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// `MF_STRING` (greyed when not enabled) with command `id`.
    Item {
        /// Command id, never 0 (0 is "dismissed").
        id: u32,
        /// Text: the label with `&` doubled (no mnemonics) and, after a
        /// tab, the chord as accelerator text.
        text: String,
        /// Not greyed.
        enabled: bool,
    },
    /// `MF_SEPARATOR`.
    Separator,
}

/// The entries and the actions their ids stand for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PopupMenu {
    /// In order.
    pub entries: Vec<Entry>,
    actions: Vec<ActionRef>,
}

/// A label as menu text: control characters removed (the label may hold
/// a profile or tab title, which are untrusted) and `&` doubled, since a
/// single `&` marks a mnemonic.
pub(crate) fn menu_text(label: &str) -> String {
    label
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .replace('&', "&&")
}

impl PopupMenu {
    /// Builds the menu. Leading, trailing and repeated separators are
    /// dropped.
    pub(crate) fn build(items: &[MenuItem]) -> Self {
        let mut m = Self::default();
        for item in items {
            match item {
                MenuItem::Action {
                    label,
                    action,
                    chord,
                    enabled,
                } => {
                    m.actions.push(action.clone());
                    let mut text = menu_text(label);
                    if let Some(c) = chord.as_deref().filter(|c| !c.is_empty()) {
                        text.push('\t');
                        text.push_str(&menu_text(c));
                    }
                    m.entries.push(Entry::Item {
                        id: m.actions.len() as u32,
                        text,
                        enabled: *enabled,
                    });
                }
                MenuItem::Separator => {
                    if matches!(m.entries.last(), Some(Entry::Item { .. })) {
                        m.entries.push(Entry::Separator);
                    }
                }
            }
        }
        if m.entries.last() == Some(&Entry::Separator) {
            m.entries.pop();
        }
        m
    }

    /// The action for `TrackPopupMenuEx`'s result (`None` when dismissed or
    /// out of range).
    pub(crate) fn action_for(&self, cmd: u32) -> Option<&ActionRef> {
        let i = usize::try_from(cmd).ok()?.checked_sub(1)?;
        self.actions.get(i)
    }
}

/// The window (system) menu's About entry (spec 17), appended after a
/// separator. Microsoft Learn, "GetSystemMenu": the predefined items have
/// identifiers above 0xF000, and an application's own items use smaller
/// ones; "WM_SYSCOMMAND": the four low-order bits of `wParam` are used by
/// the system, so the id has them clear and is compared after `& 0xFFF0`.
pub(crate) const SYSTEM_MENU_ABOUT: usize = 0x0010;
const _: () = assert!(SYSTEM_MENU_ABOUT & 0xF == 0 && SYSTEM_MENU_ABOUT < 0xF000);

/// The About entry's text.
pub(crate) fn system_menu_about_text() -> String {
    menu_text(&format!("About {}", crabitty_brand::PRODUCT_NAME))
}

/// The action a `WM_SYSCOMMAND` `wParam` stands for, when it is one of our
/// window-menu entries (`None` for the system's own commands).
pub(crate) fn system_command_action(wparam: usize) -> Option<ActionRef> {
    match wparam & 0xFFF0 {
        SYSTEM_MENU_ABOUT => ActionRef::parse("show_about").ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(label: &str, id: &str, chord: Option<&str>, enabled: bool) -> MenuItem {
        MenuItem::Action {
            label: label.into(),
            action: ActionRef::parse(id).unwrap(),
            chord: chord.map(Into::into),
            enabled,
        }
    }

    #[test]
    fn entries_ids_and_actions() {
        let items = [
            MenuItem::Separator,
            item("Copy", "copy", Some("Ctrl+Shift+C"), true),
            MenuItem::Separator,
            MenuItem::Separator,
            item("Tom & Jerry\x1b[31m", "new_tab", None, false),
            MenuItem::Separator,
        ];
        let m = PopupMenu::build(&items);
        assert_eq!(
            m.entries,
            vec![
                Entry::Item {
                    id: 1,
                    text: "Copy\tCtrl+Shift+C".into(),
                    enabled: true
                },
                Entry::Separator,
                Entry::Item {
                    id: 2,
                    text: "Tom && Jerry[31m".into(),
                    enabled: false
                },
            ]
        );
        assert_eq!(m.action_for(1).map(|a| a.id()), Some("copy"));
        assert_eq!(m.action_for(2).map(|a| a.id()), Some("new_tab"));
        assert_eq!(m.action_for(0), None);
        assert_eq!(m.action_for(3), None);
        assert_eq!(m.action_for(u32::MAX), None);
    }

    #[test]
    fn system_menu_about() {
        assert_eq!(
            system_command_action(SYSTEM_MENU_ABOUT).map(|a| a.id().to_owned()),
            Some("show_about".into())
        );
        assert_eq!(
            system_command_action(SYSTEM_MENU_ABOUT | 0x3).map(|a| a.id().to_owned()),
            Some("show_about".into())
        );
        // SC_CLOSE, SC_MOVE, SC_KEYMENU stay with the system.
        for sc in [0xF060, 0xF010, 0xF100] {
            assert_eq!(system_command_action(sc), None);
        }
        assert!(system_menu_about_text().starts_with("About "));
    }

    #[test]
    fn empty() {
        let m = PopupMenu::build(&[MenuItem::Separator]);
        assert!(m.entries.is_empty());
    }
}
