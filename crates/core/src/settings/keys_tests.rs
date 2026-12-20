//! Tests of the key-binding page's model (`settings::keys`).

use super::*;
use crate::action::{Category, Entry};
use crabitty_config::edit::apply_edits;
use crabitty_config::{Layer, parse_str};

fn config(text: &str) -> Config {
    parse_str(text, Layer::User)
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
        .config
}

fn model(text: &str) -> KeysModel {
    KeysModel::from_config(&config(text))
}

fn after(text: &str, edits: &[Edit]) -> String {
    apply_edits(text, edits).unwrap_or_else(|e| panic!("{e}"))
}

fn chord(t: &str) -> Press {
    Press::Chord(Chord::parse(t).unwrap())
}

fn row(m: &KeysModel, list: KeyList, action: &str) -> usize {
    m.find(list, action)
        .unwrap_or_else(|| panic!("no row {action}"))
}

/// The keys of a row: (config form, default).
fn keys(m: &KeysModel, list: KeyList, action: &str) -> Vec<(String, bool)> {
    m.rows()[row(m, list, action)]
        .keys
        .iter()
        .map(|k| (k.config.clone(), k.default))
        .collect()
}

fn has(keys: &[(String, bool)], key: &str, default: bool) -> bool {
    keys.iter().any(|(k, d)| k == key && *d == default)
}

fn set(path: &[&str], value: &str) -> Edit {
    Edit::set_in(path, Value::String(value.to_owned()))
}

fn ev(key: Key, mods: Modifiers) -> KeyEvent {
    KeyEvent {
        key,
        mods,
        kind: KeyEventKind::Press,
        shifted: None,
        base_layout: None,
        text: String::new(),
    }
}

use KeyList::{Client, Window};

/// Broken, this shows the page missing an action, listing it with the
/// wrong keys, marking a default as the person's, losing a binding the
/// person wrote for an invocation the palette does not list, or listing a
/// plugin's binding among the built-ins.
#[test]
fn the_window_list() {
    let m = model("");
    let palette = ActionRegistry::builtin_entries();
    let window = m.rows_of(Window);
    assert_eq!(window.len(), palette.len());
    for (i, e) in window.iter().zip(&palette) {
        assert_eq!(m.rows()[*i].action, e.action.as_str());
        assert_eq!(m.rows()[*i].title, e.title);
    }
    let copy = keys(&m, Window, "copy");
    assert!(has(&copy, "ctrl+shift+c", true), "{copy:?}");
    assert!(has(&copy, "ctrl+insert", true), "{copy:?}");
    assert_eq!(
        has(&copy, "super+c", true),
        cfg!(target_os = "macos"),
        "{copy:?}"
    );
    assert!(keys(&m, Window, "close_tab").is_empty());
    for r in m.rows() {
        assert!(!r.changed, "{}", r.action);
        assert!(!r.title.is_empty() && !r.title.contains('_'), "{}", r.title);
    }

    let m = model(
        "[keybinds]\n\"alt+3\" = \"goto_tab:3\"\n\"ctrl+alt+p\" = \"acme.tool.run\"\n\
         \"ctrl+alt+c\" = \"copy\"\n",
    );
    let goto = row(&m, Window, "goto_tab:3");
    let plugin = row(&m, Window, "acme.tool.run");
    assert!(goto >= palette.len() && plugin > goto);
    assert_eq!(m.rows()[goto].title, "Go to Tab 3");
    assert_eq!(m.rows()[goto].id, "goto_tab");
    assert!(m.rows()[goto].changed && !m.rows()[goto].plugin);
    assert!(m.rows()[plugin].plugin);
    assert_eq!(
        keys(&m, Window, "acme.tool.run"),
        [("ctrl+alt+p".to_owned(), false)]
    );
    let copy = keys(&m, Window, "copy");
    assert!(has(&copy, "ctrl+alt+c", false) && has(&copy, "ctrl+shift+c", true));
}

/// Broken, this shows a key that runs another action taken without the
/// question, the question's answer not taking the key away from the other
/// action (in every spelling), or a written file that does not load as the
/// change asked.
#[test]
fn conflicts_and_replace() {
    let m = model("");
    let paste = row(&m, Window, "paste");
    let copy = row(&m, Window, "copy");
    let c = chord("ctrl+shift+c");
    let conflict = Recorded::Conflict {
        with: copy,
        title: "Copy".into(),
    };
    assert_eq!(m.record(paste, c), conflict);
    assert_eq!(m.apply(paste, c, false), Err(conflict));
    let edits = m.apply(paste, c, true).unwrap();
    assert_eq!(edits, [set(&["keybinds", "ctrl+shift+c"], "paste")]);
    let fresh = model(&after("", &edits));
    assert_eq!(fresh, model("[keybinds]\n\"ctrl+shift+c\" = \"paste\"\n"));
    let p = keys(&fresh, Window, "paste");
    assert!(has(&p, "ctrl+shift+c", false), "{p:?}");
    let c2 = keys(&fresh, Window, "copy");
    assert!(!c2.iter().any(|(k, _)| k == "ctrl+shift+c"), "{c2:?}");
    assert!(has(&c2, "ctrl+insert", true));
    assert!(fresh.rows()[copy].changed && fresh.rows()[paste].changed);

    // Another spelling of a key in force: the conflict is seen, and
    // replacing takes the other spelling away too.
    let reset = row(&m, Window, "reset_font_size");
    let bigger = row(&m, Window, "increase_font_size");
    let eq = chord("ctrl+shift+=");
    assert_eq!(
        m.record(reset, eq),
        Recorded::Conflict {
            with: bigger,
            title: "Increase Font Size".into(),
        }
    );
    let edits = m.apply(reset, eq, true).unwrap();
    assert_eq!(
        model(&after("", &edits)),
        model("[keybinds]\n\"ctrl+plus\" = \"none\"\n\"ctrl+shift+=\" = \"reset_font_size\"\n")
    );

    // A key the row has already changes nothing; a free key is set.
    assert_eq!(m.apply(copy, c, false), Ok(Vec::new()));
    let free = chord("ctrl+alt+shift+k");
    assert_eq!(m.record(copy, free), Recorded::Ok);
    let edits = m.apply(copy, free, false).unwrap();
    assert_eq!(
        model(&after("", &edits)),
        model("[keybinds]\n\"ctrl+alt+shift+k\" = \"copy\"\n")
    );

    // A key that types a character is refused, recorded or typed.
    let why = Recorded::Reserved {
        why: TYPES_A_CHARACTER,
    };
    assert_eq!(m.record(copy, chord("a")), why);
    assert_eq!(m.record(copy, Press::Typed('a')), why);
    assert_eq!(m.apply(copy, chord("shift+a"), true), Err(why));
    // Escape, written in the "Type it" field, can be bound.
    let search = row(&m, Window, "search");
    let esc = m.press_from_text(search, "escape").unwrap();
    assert_eq!(m.record(search, esc), Recorded::Ok);
    // A row that is gone.
    assert_eq!(
        m.record(usize::MAX, c),
        Recorded::Reserved { why: NO_SUCH_ROW }
    );
}

/// Broken, this shows removing a default key doing nothing in the file
/// (the key comes back on reload), removing the person's own key leaving
/// a line, or another spelling in the file left in force.
#[test]
fn unbinding() {
    let m = model("");
    let copy = row(&m, Window, "copy");
    let edits = m.unbind(copy, chord("ctrl+shift+c"));
    assert_eq!(edits, [set(&["keybinds", "ctrl+shift+c"], "none")]);
    let fresh = model(&after("", &edits));
    assert_eq!(fresh, model("[keybinds]\n\"ctrl+shift+c\" = \"none\"\n"));
    assert!(!has(&keys(&fresh, Window, "copy"), "ctrl+shift+c", true));
    assert!(fresh.rows()[copy].changed);
    // A key the row does not have: nothing.
    assert!(m.unbind(copy, chord("ctrl+shift+v")).is_empty());

    // The person's own key goes without a trace.
    let text = "[keybinds]\n\"ctrl+alt+c\" = \"copy\"\n";
    let m = model(text);
    let edits = m.unbind(copy, chord("ctrl+alt+c"));
    assert_eq!(edits, [Edit::unset_in(&["keybinds", "ctrl+alt+c"])]);
    assert_eq!(model(&after(text, &edits)), model(""));

    // The person's key over a default: "none", so the default does not
    // come back to the other action; the person's spelling is kept.
    let text = "[keybinds]\n\"Ctrl+Shift+C\" = \"paste\"\n";
    let m = model(text);
    let paste = row(&m, Window, "paste");
    let edits = m.unbind(paste, chord("ctrl+shift+c"));
    assert_eq!(edits, [set(&["keybinds", "Ctrl+Shift+C"], "none")]);
    let fresh = model(&after(text, &edits));
    assert_eq!(
        fresh.rows(),
        model("[keybinds]\n\"ctrl+shift+c\" = \"none\"\n").rows()
    );
}

/// Broken, this shows "Reset" leaving one of the row's lines, removing a
/// line of another action, or dropping the person's comments and other
/// settings; or "Reset all" touching the other list.
#[test]
fn reset_removes_the_persons_lines_and_nothing_else() {
    let text = "# My settings\nfont.size = 13\n\n[keybinds]\n# copying\n\
                \"ctrl+shift+c\" = \"none\"\n\"ctrl+alt+c\" = \"copy\" # mine\n\
                \"ctrl+alt+v\" = \"paste\"\n\"ctrl+shift+v\" = \"copy\"\n\n\
                [client.prefix_keys]\nq = \"detach\"\n";
    let m = model(text);
    let copy = row(&m, Window, "copy");
    assert!(m.rows()[copy].changed);
    let written = after(text, &m.reset(copy));
    for kept in [
        "# My settings\n",
        "font.size = 13\n",
        "# copying\n",
        "\"ctrl+alt+v\" = \"paste\"\n",
        "q = \"detach\"\n",
    ] {
        assert!(written.contains(kept), "{kept:?} gone:\n{written}");
    }
    for gone in [
        "ctrl+alt+c",
        "\"ctrl+shift+c\"",
        "\"ctrl+shift+v\"",
        "# mine",
    ] {
        assert!(!written.contains(gone), "{gone:?} kept:\n{written}");
    }
    let fresh = model(&written);
    assert_eq!(
        fresh,
        model("[keybinds]\n\"ctrl+alt+v\" = \"paste\"\n[client.prefix_keys]\nq = \"detach\"\n")
    );
    assert_eq!(fresh.rows()[copy], model("").rows()[copy]);
    // A row without lines resets nothing.
    assert!(fresh.reset(row(&fresh, Window, "close_tab")).is_empty());

    // Reset all: every line of the list, the other list untouched.
    let written = after(text, &m.reset_all(Window));
    assert!(written.contains("# My settings\n") && written.contains("font.size = 13\n"));
    assert!(written.contains("q = \"detach\"\n"));
    assert_eq!(
        model(&written),
        model("[client.prefix_keys]\nq = \"detach\"\n")
    );
    let written = after(&written, &model(&written).reset_all(Client));
    assert_eq!(model(&written), model(""));
}

/// Broken, this shows the terminal client's list missing its actions or
/// keys, `J` and `j` taken for one key, the prefix key offered after
/// itself, or a written key that loads as something else.
#[test]
fn the_client_list() {
    let m = model("");
    assert_eq!(keys(&m, Client, "detach"), [("d".to_owned(), true)]);
    assert_eq!(keys(&m, Client, "toggle_tray"), [("j".to_owned(), true)]);
    assert_eq!(keys(&m, Client, "restore_parked"), [("J".to_owned(), true)]);
    assert_eq!(keys(&m, Client, "split_down"), [("\"".to_owned(), true)]);
    assert_eq!(
        keys(&m, Client, "resize_pane:left"),
        [("ctrl+left".to_owned(), true)]
    );
    assert_eq!(m.rows()[row(&m, Client, "goto_tab:1")].title, "Go to Tab 1");
    assert_eq!(
        m.rows()[row(&m, Client, "bring_here")].title,
        "Bring Here\u{2026}"
    );
    for id in CLIENT_ACTION_IDS.iter().chain(CLIENT_WINDOW_IDS) {
        assert!(m.find(Client, id).is_some(), "{id}");
    }
    for i in m.rows_of(Client) {
        let r = &m.rows()[i];
        assert!(!r.title.is_empty() && !r.title.contains('_'), "{}", r.title);
    }
    // The two lists are apart: a window key is free here.
    let detach = row(&m, Client, "detach");
    assert_eq!(m.record(detach, chord("ctrl+shift+t")), Recorded::Ok);
    // J is not j.
    assert_eq!(
        m.record(detach, Press::Typed('J')),
        Recorded::Conflict {
            with: row(&m, Client, "restore_parked"),
            title: "Restore Parked Task".into(),
        }
    );
    // The prefix key, after itself, sends it to the program.
    assert_eq!(
        m.record(detach, chord("ctrl+b")),
        Recorded::Reserved { why: PREFIX_TWICE }
    );
    let m_off = model("[client]\nprefix = \"none\"\n");
    assert_eq!(m_off.record(detach, chord("ctrl+b")), Recorded::Ok);

    // A free key, written and read back.
    assert_eq!(m.record(detach, Press::Typed('q')), Recorded::Ok);
    let edits = m.apply(detach, Press::Typed('q'), false).unwrap();
    assert_eq!(edits, [set(&["client", "prefix_keys", "q"], "detach")]);
    let text = after("", &edits);
    let fresh = model(&text);
    assert_eq!(fresh, model("[client.prefix_keys]\nq = \"detach\"\n"));
    assert_eq!(
        keys(&fresh, Client, "detach"),
        [("d".to_owned(), true), ("q".to_owned(), false)]
    );
    // A default key removed writes "none".
    let edits = fresh.unbind(detach, Press::Typed('d'));
    assert_eq!(edits, [set(&["client", "prefix_keys", "d"], "none")]);
    let text = after(&text, &edits);
    assert_eq!(
        model(&text),
        model("[client.prefix_keys]\nd = \"none\"\nq = \"detach\"\n")
    );
    // Reset gives d back and takes q away.
    let m2 = model(&text);
    assert!(m2.rows()[detach].changed);
    assert_eq!(model(&after(&text, &m2.reset(detach))), model(""));
}

/// Broken, this shows the recorder stopping on a modifier pressed alone,
/// Escape not stopping it, Shift and a letter written as a capital in the
/// window's list, the client's list losing the character a press types,
/// or the "Type it" field reading a key otherwise than the file does.
#[test]
fn key_presses_while_recording() {
    let m = model("");
    let copy = row(&m, Window, "copy");
    let detach = row(&m, Client, "detach");
    let n = Modifiers::NONE;
    for r in [copy, detach] {
        assert_eq!(
            m.press_from_event(r, &ev(Key::Named(NamedKey::LeftShift), Modifiers::SHIFT)),
            RecordStep::Wait
        );
        assert_eq!(
            m.press_from_event(r, &ev(Key::Named(NamedKey::RightControl), Modifiers::CTRL)),
            RecordStep::Wait
        );
        assert_eq!(
            m.press_from_event(r, &ev(Key::Named(NamedKey::Escape), n)),
            RecordStep::Cancel
        );
        assert_eq!(
            m.press_from_event(r, &ev(Key::Named(NamedKey::Escape), Modifiers::CTRL)),
            RecordStep::Got(chord("ctrl+escape"))
        );
        assert_eq!(
            m.press_from_event(r, &ev(Key::Named(NamedKey::MediaPlay), n)),
            RecordStep::Unnamed
        );
        let mut release = ev(Key::Char('t'), Modifiers::CTRL);
        release.kind = KeyEventKind::Release;
        assert_eq!(m.press_from_event(r, &release), RecordStep::Wait);
        assert_eq!(
            m.press_from_event(r, &ev(Key::Named(NamedKey::Left), Modifiers::CTRL)),
            RecordStep::Got(chord("ctrl+left"))
        );
    }
    // The window: Shift and a letter is a chord (and types a character).
    let shift_a = m.press_from_event(copy, &ev(Key::Char('a'), Modifiers::SHIFT));
    assert_eq!(shift_a, RecordStep::Got(chord("shift+a")));
    assert_eq!(
        m.record(copy, chord("shift+a")),
        Recorded::Reserved {
            why: TYPES_A_CHARACTER
        }
    );
    // The client: the character typed, case kept.
    let mut big_j = ev(Key::Char('j'), Modifiers::SHIFT);
    big_j.text = "J".into();
    assert_eq!(
        m.press_from_event(detach, &big_j),
        RecordStep::Got(Press::Typed('J'))
    );
    let mut percent = ev(Key::Char('5'), Modifiers::SHIFT);
    percent.shifted = Some('%');
    assert_eq!(
        m.press_from_event(detach, &percent),
        RecordStep::Got(Press::Typed('%'))
    );
    let bare = ev(Key::Char('j'), Modifiers::SHIFT);
    assert_eq!(
        m.press_from_event(detach, &bare),
        RecordStep::Got(Press::Typed('J'))
    );
    assert_eq!(
        m.press_from_event(detach, &ev(Key::Char('q'), n)),
        RecordStep::Got(Press::Typed('q'))
    );
    assert_eq!(
        m.press_from_event(detach, &ev(Key::Char(' '), n)),
        RecordStep::Got(chord("space"))
    );
    // The "Type it" field.
    assert_eq!(m.press_from_text(copy, "Escape"), Ok(chord("escape")));
    assert_eq!(m.press_from_text(copy, "ctrl+"), Err(BAD_WINDOW_KEY));
    assert_eq!(m.press_from_text(detach, "%"), Ok(Press::Typed('%')));
    assert_eq!(m.press_from_text(detach, "J"), Ok(Press::Typed('J')));
    assert_eq!(
        m.press_from_text(detach, "ctrl+left"),
        Ok(chord("ctrl+left"))
    );
    assert_eq!(m.press_from_text(detach, "nonsense"), Err(BAD_CLIENT_KEY));
    // A typed character and the chord that types it are one key.
    assert!(Press::Typed('J').same(&chord("shift+j")));
    assert!(Press::Typed('%').same(&chord("shift+5")));
    assert!(Press::Typed('q').same(&chord("q")));
    assert!(!Press::Typed('q').same(&chord("ctrl+q")));
}

/// Broken, this shows the search over the page missing an action by its
/// title, its id or one of its keys.
#[test]
fn filtering() {
    let m = model("");
    let copy = row(&m, Window, "copy");
    let page_up = row(&m, Window, "scroll_page_up");
    assert_eq!(m.filter("").len(), m.rows().len());
    assert_eq!(m.filter("   ").len(), m.rows().len());
    assert!(m.filter("COPY").contains(&copy));
    assert!(m.filter("ctrl+shift+c").contains(&copy));
    assert!(m.filter("scroll_page").contains(&page_up));
    assert!(m.filter("page up").contains(&page_up));
    assert!(!m.filter("ctrl+shift+c").contains(&page_up));
    assert!(m.filter("no action has this").is_empty());
}

/// Broken, this shows the settings row of a shell without the editor
/// listing only the person's lines (or nothing), or a shell with the
/// editor getting another row's list.
#[test]
fn the_rows_of_the_settings_window() {
    use super::super::view::{Control, row_view, row_view_keys, row_view_ordered};
    let cfg = config("[keybinds]\n\"ctrl+alt+c\" = \"copy\"\n");
    let settings = super::super::SettingsModel::build(&cfg);
    let keys_row = settings.row("keybinds").unwrap();
    let mine = Chord::parse("ctrl+alt+c").unwrap().label(System::current());
    let text = fallback_text(keys_row).unwrap();
    assert!(text.contains("Copy: Ctrl+Shift+C, Ctrl+Insert, "), "{text}");
    assert!(text.contains(&mine), "{text}");
    assert!(text.contains("Paste: Ctrl+Shift+V"), "{text}");
    let plain = row_view(keys_row, &[]);
    assert_eq!(plain.control, Control::OpenConfig);
    assert!(
        plain.help.contains(KEYS_IN_FORCE) && plain.help.contains(&mine),
        "{}",
        plain.help
    );
    assert!(plain.help.contains(keys_row.read_only_reason().unwrap()));

    let m = KeysModel::from_config(&cfg);
    let drawn = row_view_keys(keys_row, &m, &[]);
    assert_eq!(
        drawn.control,
        Control::Keys(KeysView {
            list: Window,
            model: m.clone(),
        })
    );
    assert!(!drawn.can_reset);
    let client_row = settings.row("client.prefix_keys").unwrap();
    let Control::Keys(view) = row_view_keys(client_row, &m, &[]).control else {
        panic!("no key list");
    };
    assert_eq!(view.list, Client);
    assert!(view.rows().iter().all(|i| m.rows()[*i].list == Client));
    assert!(view.text().contains("Detach: d"), "{}", view.text());
    let client_text = fallback_text(client_row).unwrap();
    assert!(client_text.contains("Detach: d"), "{client_text}");
    // Other rows are as before.
    let font = settings.row("font.size").unwrap();
    assert_eq!(row_view_keys(font, &m, &[]), row_view_ordered(font, &[]));
    assert_eq!(fallback_text(font), None);
}

/// Broken, this shows a plugin's binding missing from the page, its title
/// shown with the control or direction characters its manifest holds, or
/// removing its default key not written so that it stays away.
#[test]
fn plugin_rows() {
    let action = ActionRef::parse("acme.tool.run").unwrap();
    let mut registry = ActionRegistry::new();
    registry.set_plugin_entries(vec![Entry::new(
        action.clone(),
        "Run\u{202e} the\ttool\n",
        Category::Plugin,
    )]);
    let defaults = vec![("ctrl+alt+r".to_owned(), action.clone())];
    let build = |text: &str| KeysModel::build(&config(text), &registry, &defaults, true);
    let m = build("");
    let r = row(&m, Window, "acme.tool.run");
    assert!(r >= ActionRegistry::builtin_entries().len());
    assert!(m.rows()[r].plugin);
    assert_eq!(m.rows()[r].title, "Run the tool");
    assert_eq!(
        keys(&m, Window, "acme.tool.run"),
        [("ctrl+alt+r".to_owned(), true)]
    );
    let edits = m.unbind(r, chord("ctrl+alt+r"));
    assert_eq!(edits, [set(&["keybinds", "ctrl+alt+r"], "none")]);
    let text = after("", &edits);
    let fresh = build(&text);
    // The row stays, without the key, so that it can be reset.
    assert!(keys(&fresh, Window, "acme.tool.run").is_empty());
    assert!(fresh.rows()[r].changed);
    assert_eq!(build(&after(&text, &fresh.reset(r))), m);
    // Another action given the plugin's key takes it from the plugin.
    let copy = row(&m, Window, "copy");
    assert_eq!(
        m.record(copy, chord("ctrl+alt+r")),
        Recorded::Conflict {
            with: r,
            title: "Run the tool".into(),
        }
    );
}

/// Broken, this shows the file "Open config file" creates setting
/// something (a line left in force), not loading, not being the reference
/// of this system, or without the key bindings it tells people to edit.
#[test]
fn a_new_config_file_is_the_reference_of_this_system() {
    let text = crate::settings::reference::reference_text(crate::keybind::System::current());
    assert!(text.starts_with(&crate::settings::reference::first_line()));
    assert!(text.contains("\n[keybinds]\n"));
    assert!(text.contains("\n# version = 1\n"));
    let loaded = parse_str(&text, Layer::User).unwrap_or_else(|r| panic!("{:#?}", r.diagnostics));
    assert!(loaded.warnings.is_empty(), "{:#?}", loaded.warnings);
    assert_eq!(loaded.config, config(""));
    assert!(loaded.config.keybinds.is_empty());
}

/// Broken, this shows an action of the terminal client listed by its
/// internal name, or a window action the client runs not offered.
#[test]
fn client_titles() {
    for id in CLIENT_ACTION_IDS {
        assert!(
            CLIENT_TITLES.iter().any(|(i, _)| i == id),
            "{id} has no title"
        );
    }
    for id in CLIENT_WINDOW_IDS {
        // An action that needs an argument is listed with it
        // (`swap_pane:left`).
        let base = id.split_once(':').map_or(*id, |(i, _)| i);
        assert!(builtin(base).is_some(), "{id}");
        assert!(crate::help::action_exists(id), "{id}");
    }
    assert_eq!(
        replace_question("Ctrl+Shift+C", "Copy", "Paste"),
        "Ctrl+Shift+C runs Copy now. Use it for Paste instead?"
    );
}
