//! Palette key handling and overlay items (`docs/specs/daily-driver.md`
//! section 6.4).

use std::collections::BTreeMap;

use crabitty_config::ActionRef;
use crabitty_core::action::{ActionRegistry, Category, Entry};
use crabitty_core::keybind::Keymap;
use crabitty_core::palette::{
    MAX_PALETTE_QUERY, OverlayMetrics, OverlayStyle, PALETTE_ROWS, Palette, PaletteMode,
    PaletteOutcome, TextPrompt,
};
use crabitty_render::{ChromeItem, RectKind};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

fn named(k: NamedKey) -> KeyEvent {
    KeyEvent {
        key: Key::Named(k),
        mods: Modifiers::NONE,
        kind: KeyEventKind::Press,
        shifted: None,
        base_layout: None,
        text: String::new(),
    }
}

fn typed(s: &str) -> KeyEvent {
    KeyEvent {
        key: Key::Char(s.chars().next().unwrap_or('x')),
        mods: Modifiers::NONE,
        kind: KeyEventKind::Press,
        shifted: None,
        base_layout: None,
        text: s.to_owned(),
    }
}

fn type_str(p: &mut Palette, s: &str) {
    for c in s.chars() {
        assert_eq!(p.key(&typed(&c.to_string())), PaletteOutcome::Open);
    }
}

fn actions_palette() -> Palette {
    let reg = ActionRegistry::new();
    let (map, _) = Keymap::build(&BTreeMap::new());
    let mut p = Palette::new(PaletteMode::Actions);
    p.set_candidates(
        reg.palette_entries(PaletteMode::Actions, Some(&map), &[]),
        &[],
    );
    p
}

#[test]
fn typing_filters_and_enter_runs() {
    let mut p = actions_palette();
    assert!(p.rows().len() > PALETTE_ROWS, "every action listed");
    type_str(&mut p, "spr");
    assert_eq!(p.query, "spr");
    assert_eq!(p.rows()[0].action.as_str(), "split_right");
    assert_eq!(
        p.key(&named(NamedKey::Enter)),
        PaletteOutcome::Run(ActionRef::parse("split_right").unwrap())
    );
}

#[test]
fn navigation_wraps_and_pages_stop() {
    let mut p = actions_palette();
    let n = p.rows().len();
    assert_eq!(p.selected, 0);
    p.key(&named(NamedKey::Up));
    assert_eq!(p.selected, n - 1, "Up from the first row wraps");
    p.key(&named(NamedKey::Down));
    assert_eq!(p.selected, 0, "Down from the last row wraps");
    p.key(&named(NamedKey::PageDown));
    assert_eq!(p.selected, PALETTE_ROWS);
    assert_eq!(p.first_visible(), 1);
    p.key(&named(NamedKey::PageUp));
    p.key(&named(NamedKey::PageUp));
    assert_eq!(p.selected, 0, "PageUp stops at the top");
    for _ in 0..100 {
        p.key(&named(NamedKey::PageDown));
    }
    assert_eq!(p.selected, n - 1, "PageDown stops at the bottom");
    assert_eq!(p.first_visible(), n - PALETTE_ROWS);
    // Typing resets the selection.
    type_str(&mut p, "c");
    assert_eq!(p.selected, 0);
}

#[test]
fn escape_backspace_tab_and_ignored_keys() {
    let mut p = actions_palette();
    type_str(&mut p, "zoom");
    let before = p.rows().len();
    p.key(&named(NamedKey::Backspace));
    assert_eq!(p.query, "zoo");
    assert!(p.rows().len() >= before);
    // Tab completes the selected title.
    p.key(&named(NamedKey::Tab));
    assert_eq!(p.query, "Zoom Pane");
    assert_eq!(p.rows()[0].title, "Zoom Pane");
    // Releases and Ctrl chords do not type.
    let mut rel = typed("x");
    rel.kind = KeyEventKind::Release;
    assert_eq!(p.key(&rel), PaletteOutcome::Open);
    let mut ctrl = typed("x");
    ctrl.mods = Modifiers::CTRL;
    p.key(&ctrl);
    assert_eq!(p.query, "Zoom Pane");
    // Control characters in key text are dropped.
    p.key(&typed("\u{1b}[A"));
    assert_eq!(p.query, "Zoom Pane[A");
    assert_eq!(p.key(&named(NamedKey::Escape)), PaletteOutcome::Closed);
}

#[test]
fn no_rows_enter_stays_open() {
    let mut p = actions_palette();
    type_str(&mut p, "qqqqqq");
    assert!(p.rows().is_empty());
    assert_eq!(p.key(&named(NamedKey::Enter)), PaletteOutcome::Open);
    assert_eq!(p.key(&named(NamedKey::Down)), PaletteOutcome::Open);
    assert_eq!(p.selected_entry(), None);
}

#[test]
fn query_is_capped() {
    let mut p = actions_palette();
    p.insert_text(&"é".repeat(MAX_PALETTE_QUERY));
    assert!(p.query.len() <= MAX_PALETTE_QUERY);
    assert!(p.query.len() > MAX_PALETTE_QUERY - 2);
}

#[test]
fn text_prompt() {
    let mut p = Palette::text_prompt(TextPrompt::RenameTab, "bash");
    type_str(&mut p, "!");
    p.key(&named(NamedKey::Down));
    assert_eq!(
        p.key(&named(NamedKey::Enter)),
        PaletteOutcome::Text(TextPrompt::RenameTab, "bash!".into())
    );
    assert_eq!(p.key(&named(NamedKey::Escape)), PaletteOutcome::Closed);
}

#[test]
fn themes_mode_previews_selection() {
    let mut reg = ActionRegistry::new();
    reg.set_dynamic(
        ["a-theme", "b-theme", "c-theme"]
            .iter()
            .filter_map(|n| Entry::theme(n, ""))
            .collect(),
    );
    let mut p = Palette::new(PaletteMode::Themes);
    p.set_candidates(reg.palette_entries(PaletteMode::Themes, None, &[]), &[]);
    assert_eq!(p.rows().len(), 3);
    assert_eq!(
        p.selected_entry().unwrap().action.as_str(),
        "set_theme:a-theme"
    );
    p.key(&named(NamedKey::Down));
    assert_eq!(
        p.selected_entry().unwrap().action.as_str(),
        "set_theme:b-theme"
    );
}

#[test]
fn recent_ranks_first_on_empty_query() {
    let reg = ActionRegistry::new();
    let mut p = Palette::new(PaletteMode::Actions);
    let recent = [ActionRef::parse("show_about").unwrap()];
    p.set_candidates(
        reg.palette_entries(PaletteMode::Actions, None, &[]),
        &recent,
    );
    assert_eq!(p.rows()[0].action.as_str(), "show_about");
}

fn metrics() -> OverlayMetrics {
    OverlayMetrics {
        cell_width: 10.0,
        cell_height: 20.0,
        scale: 1.0,
    }
}

fn style() -> OverlayStyle {
    OverlayStyle::derive([0xee; 3], [0x11; 3], [0xc0, 0x20, 0x40])
}

#[test]
fn overlay_items() {
    let mut p = actions_palette();
    type_str(&mut p, "tab");
    let items = p.overlay([0.0, 30.0, 1000.0, 600.0], &metrics(), &style(), Some("あ"));
    let texts: Vec<&str> = items
        .iter()
        .filter_map(|i| match i {
            ChromeItem::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(texts.contains(&"tabあ"), "{texts:?}");
    let shown = p.rows().len().min(PALETTE_ROWS);
    for e in &p.rows()[..shown] {
        assert!(texts.contains(&e.title.as_ref()), "{}", e.title);
    }
    assert!(texts.contains(&"Ctrl+Shift+T"));
    // Panel within the area, selection highlight present.
    let ChromeItem::Rect { rect, kind, .. } = &items[0] else {
        panic!("first item is the panel");
    };
    assert_eq!(*kind, RectKind::Solid);
    assert!(rect[0] >= 0.0 && rect[0] + rect[2] <= 1000.0);
    assert!(rect[1] >= 30.0);
    assert!(items.iter().any(|i| matches!(
        i,
        ChromeItem::Rect { color, .. } if *color == style().selected_background
    )));
    // Tiny areas and empty lists do not panic.
    let _ = p.overlay([0.0, 0.0, 1.0, 1.0], &metrics(), &style(), None);
    type_str(&mut p, "qqqq");
    let items = p.overlay([0.0, 0.0, 800.0, 600.0], &metrics(), &style(), None);
    assert!(
        items
            .iter()
            .any(|i| matches!(i, ChromeItem::Text(t) if t.text.contains("No matching")))
    );
    let prompt = Palette::text_prompt(TextPrompt::RenameTab, "x");
    let items = prompt.overlay([0.0, 0.0, 800.0, 600.0], &metrics(), &style(), None);
    assert!(
        items
            .iter()
            .any(|i| matches!(i, ChromeItem::Text(t) if t.text == "Rename tab:"))
    );
}

#[test]
fn tabs_mode_uses_window_entries() {
    let reg = ActionRegistry::new();
    let tabs: Vec<Entry> = (1..=3)
        .map(|i| {
            Entry::new(
                ActionRef::parse(&format!("goto_tab:{i}")).unwrap(),
                format!("{i}: shell"),
                Category::Tab,
            )
        })
        .collect();
    let mut p = Palette::new(PaletteMode::Tabs);
    p.set_candidates(reg.palette_entries(PaletteMode::Tabs, None, &tabs), &[]);
    type_str(&mut p, "2");
    assert_eq!(
        p.key(&named(NamedKey::Enter)),
        PaletteOutcome::Run(ActionRef::parse("goto_tab:2").unwrap())
    );
}
