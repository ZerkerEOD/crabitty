//! Tests of the help window's model.

use std::collections::BTreeMap;

use crabitty_config::ActionRef;
use crabitty_config::model::RightClick;

use super::*;
use crate::action::{ActionRegistry, BUILTIN_ACTIONS};
use crate::keybind::{MACOS_MENU_CHORDS, System};

fn config_with(keybinds: &[(&str, &str)]) -> Config {
    Config {
        keybinds: keybinds
            .iter()
            .map(|(k, a)| ((*k).to_owned(), ActionRef::parse(a).expect("action")))
            .collect::<BTreeMap<_, _>>(),
        ..Config::default()
    }
}

fn label(chord: &str) -> String {
    Chord::parse(chord).expect("chord").label(System::current())
}

/// The window's line of `action` (not the terminal client's).
fn line_of_action<'a>(m: &'a HelpModel, action: &str) -> Option<(&'a KeySection, &'a KeyLine)> {
    m.sections()
        .iter()
        .filter(|s| s.group != Group::Client)
        .find_map(|s| {
            s.lines
                .iter()
                .find(|l| l.action.as_deref() == Some(action))
                .map(|l| (s, l))
        })
}

/// Broken, this shows a built-in action (one with a default key on any
/// system above all) that the key sheet could not place in a group, so a
/// key a person has would be missing from the sheet or land under a wrong
/// heading.
#[test]
fn every_built_in_action_has_a_group() {
    for spec in BUILTIN_ACTIONS {
        if spec.id == "none" {
            continue;
        }
        assert!(group_of(spec.id).is_some(), "{} has no group", spec.id);
    }
    for (_, id) in MACOS_MENU_CHORDS {
        assert!(
            group_of(id).is_some(),
            "{id} (a macOS menu key) has no group"
        );
    }
    for id in GROUPS.iter().map(|(i, _)| *i) {
        assert!(builtin(id).is_some(), "{id} in the groups is no action");
    }
}

/// Broken, this shows an action with a default key missing from the key
/// sheet built from the defaults, or listed twice.
#[test]
fn every_default_key_is_on_the_sheet_once() {
    let m = HelpModel::from_config(&Config::default());
    for spec in BUILTIN_ACTIONS {
        if spec.default_chords.is_empty() {
            continue;
        }
        let found: Vec<_> = m
            .sections()
            .iter()
            .filter(|s| s.group != Group::Client)
            .flat_map(|s| s.lines.iter())
            .filter(|l| l.action.as_deref() == Some(spec.id))
            .collect();
        assert_eq!(found.len(), 1, "{}: {found:?}", spec.id);
        for c in spec.default_chords {
            assert!(
                found[0].keys.contains(&label(c)),
                "{}: {c} is not listed in {:?}",
                spec.id,
                found[0].keys
            );
        }
        let (section, _) = line_of_action(&m, spec.id).expect("listed");
        assert_eq!(Some(section.group), group_of(spec.id), "{}", spec.id);
    }
}

/// Broken, this shows the key sheet keeping a list of its own: a binding
/// changed in the configuration still shows the old key, or a key taken
/// away still shows.
#[test]
fn a_changed_binding_shows_changed() {
    let before = HelpModel::from_config(&Config::default());
    let (_, l) = line_of_action(&before, "new_tab").expect("new tab has a key");
    assert!(l.keys.contains(&label("ctrl+shift+t")), "{l:?}");
    let after = HelpModel::from_config(&config_with(&[
        ("ctrl+shift+t", "none"),
        ("ctrl+alt+t", "new_tab"),
        ("ctrl+alt+h", "open_help"),
    ]));
    let (_, l) = line_of_action(&after, "new_tab").expect("new tab has a key");
    assert!(l.keys.contains(&label("ctrl+alt+t")), "{l:?}");
    assert!(!l.keys.contains(&label("ctrl+shift+t")), "{l:?}");
    let (s, l) = line_of_action(&after, "open_help").expect("help has a key");
    assert_eq!(s.group, Group::App);
    assert!(l.keys.contains(&label("ctrl+alt+h")), "{l:?}");
    // A page names an action by id: the key it shows follows the binding.
    let page = after.page("key-bindings").expect("page");
    let help = page
        .blocks
        .iter()
        .flat_map(|b| b.inlines())
        .find_map(|i| match i {
            Inline::Action { id, title, keys } if id == "open_help" => Some((title, keys)),
            _ => None,
        })
        .expect("the page names open_help");
    assert_eq!(help.0, "Help\u{2026}");
    assert!(help.1.contains(&label("ctrl+alt+h")), "{help:?}");
}

/// Broken, this shows the filter missing a line whose title or key holds
/// the text, keeping a line that holds neither, or keeping empty groups.
#[test]
fn the_filter_narrows_by_title_and_key() {
    let m = HelpModel::from_config(&Config::default());
    let all = m.filtered("");
    assert_eq!(all, m.sections());
    let copy = m.filtered("COPY");
    assert!(!copy.is_empty());
    for s in &copy {
        assert!(!s.lines.is_empty(), "{} kept empty", s.title);
        if !s.title.to_lowercase().contains("copy") {
            for l in &s.lines {
                assert!(
                    l.title.to_lowercase().contains("copy")
                        || l.keys.iter().any(|k| k.to_lowercase().contains("copy")),
                    "{l:?}"
                );
            }
        }
    }
    assert!(
        copy.iter()
            .flat_map(|s| s.lines.iter())
            .any(|l| l.action.as_deref() == Some("copy"))
    );
    // By key: the new tab key finds New Tab.
    let key = label("ctrl+shift+t");
    let by_key = m.filtered(&key);
    assert!(
        by_key
            .iter()
            .flat_map(|s| s.lines.iter())
            .any(|l| l.action.as_deref() == Some("new_tab")),
        "{by_key:?}"
    );
    // A group's heading keeps the whole group.
    let panes = m.filtered("panes");
    let full = m
        .sections()
        .iter()
        .find(|s| s.group == Group::Panes)
        .expect("panes");
    assert!(panes.iter().any(|s| s == full));
    assert!(m.filtered("no action is called this").is_empty());
    assert_eq!(m.keys_text("no action is called this"), NO_MATCH);
}

/// Broken, this shows the overview's own keys typed out a second time in
/// the help window (and so able to drift from what the overview does), or
/// the mouse rows not following `mouse.right_click`.
#[test]
fn the_fixed_rows_come_from_the_overview_and_the_setting() {
    let m = HelpModel::from_config(&Config::default());
    let overview = m
        .sections()
        .iter()
        .find(|s| s.group == Group::Overview)
        .expect("overview group");
    let sheet = crate::window::overview_model::key_sheet(
        Config::default().overview.enter,
        System::current() == System::MacOs,
    );
    let fixed: Vec<&KeyLine> = overview
        .lines
        .iter()
        .filter(|l| l.action.is_none())
        .collect();
    assert_eq!(fixed.len(), sheet.len());
    for (l, s) in fixed.iter().zip(&sheet) {
        let (keys, _) = s.split_once(": ").expect("a key line");
        assert_eq!(l.keys, [keys.to_owned()], "{s}");
    }
    let mouse = |right_click: RightClick| {
        let c = Config {
            mouse: crabitty_config::model::Mouse {
                right_click,
                ..Default::default()
            },
            ..Config::default()
        };
        HelpModel::from_config(&c)
            .sections()
            .iter()
            .find(|s| s.group == Group::Mouse)
            .cloned()
            .expect("mouse group")
    };
    let give = |s: &KeySection| {
        s.lines
            .iter()
            .find(|l| l.title.starts_with("Give a right-click"))
            .map(|l| l.keys[0].clone())
            .expect("the line")
    };
    let ask = mouse(RightClick::Ask);
    assert!(ask.note.is_some());
    assert_eq!(give(&ask), "Shift+right-click");
    let menu = mouse(RightClick::Menu);
    assert!(menu.note.is_none());
    assert_eq!(give(&menu), "Shift+right-click");
    assert_eq!(give(&mouse(RightClick::Program)), "Right-click");
}

/// Broken, this shows the terminal client's keys without the prefix key
/// in front, or missing from the sheet.
#[test]
fn the_client_keys_carry_the_prefix() {
    let m = HelpModel::from_config(&Config::default());
    let client = m
        .sections()
        .iter()
        .find(|s| s.group == Group::Client)
        .expect("client group");
    let prefix = label(crabitty_config::remote::DEFAULT_PREFIX);
    assert!(client.note.as_deref().is_some_and(|n| n.contains(&prefix)));
    let detach = client
        .lines
        .iter()
        .find(|l| l.action.as_deref() == Some("detach"))
        .expect("detach");
    assert_eq!(detach.keys, [format!("{prefix}, then d")]);
}

/// Broken, this shows the page format read wrongly: headings, list items
/// and their following lines, paragraphs joined, code spans, action
/// names, a lone backtick, or the product's names not filled in.
#[test]
fn the_page_format() {
    let blocks = parse(
        "# A heading\n\
         First line\n\
         second line with `code`.\n\
         \n\
         - one item\n\
         \x20 that goes on\n\
         - two `action:copy` here\n\
         \n\
         {product} and `{bin} ls`, a lone ` tick\n",
    );
    assert_eq!(
        blocks,
        vec![
            Block::Heading(vec![Inline::Text("A heading".into())]),
            Block::Paragraph(vec![
                Inline::Text("First line second line with ".into()),
                Inline::Code("code".into()),
                Inline::Text(".".into()),
            ]),
            Block::Item(vec![Inline::Text("one item that goes on".into())]),
            Block::Item(vec![
                Inline::Text("two ".into()),
                Inline::Action {
                    id: "copy".into(),
                    title: String::new(),
                    keys: Vec::new(),
                },
                Inline::Text(" here".into()),
            ]),
            Block::Paragraph(vec![
                Inline::Text(format!("{} and ", crabitty_brand::PRODUCT_NAME)),
                Inline::Code(format!("{} ls", crabitty_brand::BINARY_NAME)),
                Inline::Text(", a lone ` tick".into()),
            ]),
        ]
    );
    assert!(parse("").is_empty());
    assert!(parse("\n\n  \n").is_empty());
}

/// Broken, this shows a page that names an action that does not exist
/// (it would show a raw id), a page without text, a page too long for the
/// window's short form, or a part name `open_help` cannot open.
#[test]
fn every_page_reads_and_names_real_actions() {
    let m = HelpModel::from_config(&Config::default());
    assert_eq!(m.pages().len(), PAGES.len());
    for p in PAGES {
        assert!(is_part(p.name), "{}", p.name);
        let blocks = parse(p.text);
        assert!(!blocks.is_empty(), "{} is empty", p.name);
        let lines = p.text.lines().filter(|l| !l.trim().is_empty()).count();
        assert!(lines <= 16, "{} has {lines} lines", p.name);
        for b in &blocks {
            for i in b.inlines() {
                if let Inline::Action { id, .. } = i {
                    assert!(action_exists(id), "{} names `action:{id}`", p.name);
                }
            }
        }
        // Filled in: every action shows its title, not its id.
        let page = m.page(p.name).expect("built");
        for i in page.blocks.iter().flat_map(|b| b.inlines()) {
            if let Inline::Action { id, title, .. } = i {
                assert_ne!(title, id, "{}", p.name);
                assert!(!title.is_empty(), "{}", p.name);
            }
        }
        assert!(!page.text().contains('`'), "{}", p.name);
        assert!(!page.text().contains("{product}"), "{}", p.name);
        assert!(!page.text().contains("{bin}"), "{}", p.name);
    }
    assert!(!action_exists("no_such_action"));
    assert!(!action_exists("dev.example.plugin.verb"));
    assert!(action_exists("open_help:closing"));
    assert!(!action_exists("open_help:no-such-page"));
    let names = part_names();
    assert_eq!(names[0], KEYS);
    assert_eq!(names.len(), PAGES.len() + 1);
    let parts = m.parts();
    assert_eq!(
        parts.iter().map(|p| p.name).collect::<Vec<_>>(),
        names,
        "the window lists the parts open_help names"
    );
}

/// Broken, this shows `open_help` with a page name refused, a name that
/// is no part accepted, or the plain action changed.
#[test]
fn open_help_takes_a_part_name() {
    let reg = ActionRegistry::new();
    let r = |s: &str| reg.resolve(&ActionRef::parse(s).expect("parses"));
    assert_eq!(r("open_help"), Ok(crate::action::ActionArg::HelpPage(None)));
    for name in part_names() {
        assert_eq!(
            r(&format!("open_help:{name}")),
            Ok(crate::action::ActionArg::HelpPage(Some(name.to_owned())))
        );
    }
    assert!(r("open_help:nowhere").is_err());
}

/// Broken, this shows a second `open_help` building a second window
/// instead of bringing the first forward, a page name ignored, or the
/// filter kept after the window closed.
#[test]
fn one_help_window_per_process() {
    let m = HelpModel::from_config(&Config::default());
    let mut w = HelpWindow::default();
    assert!(!w.is_open());
    assert_eq!(w.open(&m, None), Opened::New);
    assert_eq!(w.part_name(&m), KEYS);
    w.set_filter("copy");
    assert_eq!(w.open(&m, Some("closing")), Opened::Again);
    assert_eq!(w.part_name(&m), "closing");
    assert_eq!(w.filter(), "copy");
    // An unknown name keeps the part shown.
    assert_eq!(w.open(&m, Some("nowhere")), Opened::Again);
    assert_eq!(w.part_name(&m), "closing");
    w.closed();
    assert!(!w.is_open());
    assert_eq!(w.filter(), "");
    // Opened again, it shows the part it showed last.
    assert_eq!(w.open(&m, None), Opened::New);
    assert_eq!(w.part_name(&m), "closing");
    w.choose(0);
    assert_eq!(w.part(), 0);
    assert_eq!(w.part_name(&m), KEYS);
}

/// Broken, this shows the plain-text forms (the Windows window's) losing
/// a group heading, a key, or a page's list marks.
#[test]
fn the_plain_text_forms() {
    let m = HelpModel::from_config(&Config::default());
    let keys = m.part_text(KEYS, "").expect("keys");
    assert!(keys.starts_with(KEYS_INTRO));
    assert!(keys.contains(Group::Windows.title()));
    assert!(keys.contains(&format!("New Tab: {}", label("ctrl+shift+t"))));
    let closing = m.part_text("closing", "").expect("page");
    assert!(closing.contains("\u{2022} "), "{closing}");
    assert!(m.part_text("nowhere", "").is_none());
    let a = Inline::Action {
        id: "copy".into(),
        title: "Copy".into(),
        keys: vec!["A".into(), "B".into()],
    };
    assert_eq!(a.plain(), "Copy (A, B)");
    let b = Inline::Action {
        id: "x".into(),
        title: "X".into(),
        keys: Vec::new(),
    };
    assert_eq!(b.plain(), "X");
}
