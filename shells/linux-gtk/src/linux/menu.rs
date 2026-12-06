//! Native menus (daily-driver spec 4.4: `GtkPopoverMenu`) from the core's
//! [`MenuItem`]s: the pane context menu, the tab menu and the new-tab
//! profile drop-down. Built when a menu opens, never before the first
//! frame.
//!
//! Each entry becomes a `GMenuItem` whose action is `menu.item-N` in a
//! `GSimpleActionGroup` inserted on the popover; separators split the
//! entries into sections (GTK draws a separator between sections).
//! Labels are plain text: GTK treats `_` in a menu label as a mnemonic
//! marker, so it is doubled. A chord is shown as the accelerator text
//! when GTK can parse its accelerator form.

use crabitty_config::ActionRef;
use crabitty_core::MenuItem;
use gtk4::{gio, glib};

/// The action group's prefix.
pub(crate) const GROUP: &str = "menu";

/// One activatable entry: its action name in the group, what it runs,
/// and whether it is enabled.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    pub name: String,
    pub label: String,
    pub action: ActionRef,
    pub accel: Option<String>,
    pub enabled: bool,
    /// Why a greyed entry cannot be chosen (`Host::show_menu_tipped`).
    /// Such an entry is drawn as a row of ours ([`tipped_row`]), because a
    /// menu item of GTK's has no tooltip.
    pub tip: Option<TippedRow>,
}

/// A greyed entry with its reason: a custom child of the popover, placed
/// where the model's item names `id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TippedRow {
    /// The custom child's id in the model.
    pub id: String,
    /// The label, shown literally.
    pub label: String,
    /// The reason, as the row's tooltip.
    pub tip: String,
}

/// Groups entries into sections, dropping leading, trailing and repeated
/// separators. `tips[i]` is the reason of the `i`-th item of `items`
/// (separators counted), used only when that item is greyed.
pub(crate) fn sections(items: &[MenuItem], tips: &[Option<String>]) -> Vec<Vec<Entry>> {
    let mut out: Vec<Vec<Entry>> = vec![Vec::new()];
    let mut n = 0;
    for (i, item) in items.iter().enumerate() {
        match item {
            MenuItem::Separator => {
                if out.last().is_some_and(|s| !s.is_empty()) {
                    out.push(Vec::new());
                }
            }
            MenuItem::Action {
                label,
                action,
                chord,
                enabled,
            } => {
                let tip = tips
                    .get(i)
                    .and_then(Option::as_deref)
                    .map(str::trim)
                    .filter(|t| !*enabled && !t.is_empty())
                    .map(|t| TippedRow {
                        id: format!("tip-{n}"),
                        label: label.chars().filter(|c| !c.is_control()).collect(),
                        tip: t.chars().filter(|c| !c.is_control()).collect(),
                    });
                out.last_mut().expect("one section").push(Entry {
                    name: format!("item-{n}"),
                    label: mnemonic_safe(label),
                    action: action.clone(),
                    accel: chord.as_deref().and_then(accel_of),
                    enabled: *enabled,
                    tip,
                });
                n += 1;
            }
        }
    }
    out.retain(|s| !s.is_empty());
    out
}

/// The row of a greyed entry with its reason: the label, dimmed like a
/// greyed item, with the reason as its tooltip.
pub(crate) fn tipped_row(row: &TippedRow) -> gtk4::Widget {
    use gtk4::prelude::*;
    let label = gtk4::Label::new(Some(&row.label));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_margin_start(12);
    label.set_margin_end(12);
    label.set_margin_top(6);
    label.set_margin_bottom(6);
    label.add_css_class("dim-label");
    label.set_tooltip_text(Some(&row.tip));
    label.upcast()
}

/// A label shown literally (no mnemonic, no control characters).
pub(crate) fn mnemonic_safe(label: &str) -> String {
    label
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .replace('_', "__")
}

/// `Ctrl+Shift+C` (the core's chord text) to GTK's accelerator syntax
/// (`<Control><Shift>c`), or `None` when it is not one GTK can show.
pub(crate) fn accel_of(chord: &str) -> Option<String> {
    let mut out = String::new();
    let parts: Vec<&str> = chord.split('+').collect();
    let (key, mods) = match parts.as_slice() {
        // "Ctrl++" (the plus key) splits into an empty last pair.
        [mods @ .., "", ""] => ("plus", mods),
        [mods @ .., key] => (*key, mods),
        [] => return None,
    };
    for m in mods {
        out.push_str(match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "<Control>",
            "shift" => "<Shift>",
            "alt" => "<Alt>",
            "super" => "<Super>",
            _ => return None,
        });
    }
    let key = match key.to_ascii_lowercase().as_str() {
        "" => return None,
        "+" | "plus" => "plus".to_owned(),
        "-" | "minus" => "minus".to_owned(),
        "," | "comma" => "comma".to_owned(),
        "." | "period" => "period".to_owned(),
        "[" | "bracketleft" => "bracketleft".to_owned(),
        "]" | "bracketright" => "bracketright".to_owned(),
        "pageup" => "Page_Up".to_owned(),
        "pagedown" => "Page_Down".to_owned(),
        "enter" | "return" => "Return".to_owned(),
        "esc" | "escape" => "Escape".to_owned(),
        "tab" => "Tab".to_owned(),
        "space" => "space".to_owned(),
        "up" => "Up".to_owned(),
        "down" => "Down".to_owned(),
        "left" => "Left".to_owned(),
        "right" => "Right".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "insert" => "Insert".to_owned(),
        "delete" => "Delete".to_owned(),
        k if k.len() > 1 && k.starts_with('f') && k[1..].parse::<u8>().is_ok() => {
            format!("F{}", &k[1..])
        }
        k if k.chars().count() == 1 && k.chars().all(|c| c.is_ascii_alphanumeric()) => k.to_owned(),
        _ => return None,
    };
    out.push_str(&key);
    Some(out)
}

/// The menu model, its action group and the rows of greyed entries with
/// a reason (added by the caller as the popover's custom children).
/// `activate` runs with the chosen entry's action.
pub(crate) fn build_tipped(
    items: &[MenuItem],
    tips: &[Option<String>],
    activate: impl Fn(ActionRef) + Clone + 'static,
) -> (gio::Menu, gio::SimpleActionGroup, Vec<TippedRow>) {
    use gtk4::prelude::*;
    let menu = gio::Menu::new();
    let group = gio::SimpleActionGroup::new();
    let mut rows = Vec::new();
    for section in sections(items, tips) {
        let sub = gio::Menu::new();
        for e in section {
            if let Some(row) = e.tip {
                let item = gio::MenuItem::new(None, None);
                item.set_attribute_value("custom", Some(&row.id.to_variant()));
                sub.append_item(&item);
                rows.push(row);
                continue;
            }
            let item = gio::MenuItem::new(Some(&e.label), Some(&format!("{GROUP}.{}", e.name)));
            if let Some(accel) = e
                .accel
                .as_deref()
                .filter(|a| gtk4::accelerator_parse(*a).is_some())
            {
                item.set_attribute_value("accel", Some(&glib::Variant::from(accel)));
            }
            sub.append_item(&item);
            let action = gio::SimpleAction::new(&e.name, None);
            action.set_enabled(e.enabled);
            let run = activate.clone();
            let chosen = e.action.clone();
            action.connect_activate(move |_, _| run(chosen.clone()));
            group.add_action(&action);
        }
        menu.append_section(None, &sub);
    }
    (menu, group, rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn act(label: &str, id: &str, enabled: bool) -> MenuItem {
        MenuItem::Action {
            label: label.into(),
            action: ActionRef::parse(id).unwrap(),
            chord: None,
            enabled,
        }
    }

    #[test]
    fn separators_make_sections_and_extra_ones_vanish() {
        let items = [
            MenuItem::Separator,
            act("Copy", "copy", false),
            act("Paste", "paste", true),
            MenuItem::Separator,
            MenuItem::Separator,
            act("Split_Right", "split_right", true),
            MenuItem::Separator,
        ];
        let s = sections(&items, &[]);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].len(), 2);
        assert_eq!(s[0][0].name, "item-0");
        assert!(!s[0][0].enabled);
        assert_eq!(s[1][0].name, "item-2");
        assert_eq!(s[1][0].label, "Split__Right");
        assert_eq!(s[1][0].action.id(), "split_right");
        assert!(sections(&[MenuItem::Separator], &[]).is_empty());
    }

    // Broken, this shows a greyed item's reason lost (no row of ours for
    // it), or an enabled item drawn as a row that cannot be chosen.
    #[test]
    fn a_greyed_item_with_a_reason_becomes_a_row_with_a_tooltip() {
        let items = [
            act("Bring Here", "copy", false),
            MenuItem::Separator,
            act("Paste", "paste", true),
            act("Rename", "split_right", false),
        ];
        let tips = [
            Some("The session is on another computer.".to_owned()),
            None,
            Some("not used: the item can be chosen".to_owned()),
            None,
        ];
        let s = sections(&items, &tips);
        let row = s[0][0].tip.as_ref().expect("a row");
        assert_eq!(row.label, "Bring Here");
        assert_eq!(row.tip, "The session is on another computer.");
        assert_eq!(row.id, "tip-0");
        assert!(s[1][0].tip.is_none(), "an enabled item keeps its action");
        assert!(
            s[1][1].tip.is_none(),
            "a greyed item without a reason stays an item"
        );
    }

    #[test]
    fn labels_are_literal() {
        assert_eq!(mnemonic_safe("New _Tab\u{7}"), "New __Tab");
    }

    #[test]
    fn chords_become_gtk_accelerators() {
        assert_eq!(
            accel_of("Ctrl+Shift+C").as_deref(),
            Some("<Control><Shift>c")
        );
        assert_eq!(accel_of("Ctrl+,").as_deref(), Some("<Control>comma"));
        assert_eq!(accel_of("Ctrl++").as_deref(), Some("<Control>plus"));
        assert_eq!(accel_of("F11").as_deref(), Some("F11"));
        assert_eq!(
            accel_of("Ctrl+Shift+PageUp").as_deref(),
            Some("<Control><Shift>Page_Up")
        );
        assert_eq!(accel_of("Hyper+X"), None);
        assert_eq!(accel_of("Ctrl+Ü"), None);
        assert_eq!(accel_of(""), None);
    }
}
