//! The action registry against the config validator, the default key
//! bindings and argument parsing (`docs/specs/daily-driver.md` sections 6.1
//! to 6.3, 20).

use std::collections::{BTreeMap, BTreeSet};

use crabitty_config::{Action, ActionRef, BUILTIN_ACTION_IDS};
use crabitty_core::action::{
    ActionArg, ActionError, ActionRegistry, ArgKind, BUILTIN_ACTIONS, Category, Entry, MAX_RECENT,
    RecentActions, TabIndex, builtin,
};
use crabitty_core::keybind::{Chord, DEFAULT_BINDINGS, Keymap, KeymapWarning, default_bindings};
use crabitty_core::layout::Direction;
use crabitty_core::palette::PaletteMode;
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

mod support;

fn r(s: &str) -> ActionRef {
    ActionRef::parse(s).unwrap_or_else(|e| panic!("{s}: {e}"))
}

#[test]
fn registry_and_config_list_the_same_ids() {
    let core: BTreeSet<_> = BUILTIN_ACTIONS.iter().map(|s| s.id).collect();
    let config: BTreeSet<_> = BUILTIN_ACTION_IDS.iter().copied().collect();
    assert_eq!(
        core.len(),
        BUILTIN_ACTIONS.len(),
        "duplicate id in the registry"
    );
    assert_eq!(
        config.len(),
        BUILTIN_ACTION_IDS.len(),
        "duplicate id in config"
    );
    let missing_in_config: Vec<_> = core.difference(&config).collect();
    let missing_in_core: Vec<_> = config.difference(&core).collect();
    assert!(missing_in_config.is_empty(), "{missing_in_config:?}");
    assert!(missing_in_core.is_empty(), "{missing_in_core:?}");
    // Every id parses as a config value.
    for spec in BUILTIN_ACTIONS {
        assert_eq!(r(spec.id).id(), spec.id);
        assert!(!spec.title.is_empty());
    }
}

#[test]
fn every_default_chord_parses_and_none_repeats() {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for spec in BUILTIN_ACTIONS {
        for chord in spec.default_chords {
            let c = Chord::parse(chord).unwrap_or_else(|e| panic!("{}: {e}", spec.id));
            // Compare parsed chords, so `ctrl+plus` and `ctrl++` collide.
            let key = format!("{:?}", (c.mods, c.key));
            if let Some(other) = seen.insert(key, spec.id) {
                panic!("{chord} bound by both {other} and {}", spec.id);
            }
        }
    }
    // An action that needs an argument has no default chord (it could not
    // run without one).
    for spec in BUILTIN_ACTIONS {
        if matches!(
            spec.arg,
            ArgKind::TabIndex | ArgKind::Theme | ArgKind::Direction
        ) {
            assert!(spec.default_chords.is_empty(), "{}", spec.id);
        }
    }
}

#[test]
fn phase_2_bindings_keep_their_meaning() {
    let defaults = default_bindings();
    for (chord, action) in DEFAULT_BINDINGS {
        let c = Chord::parse(chord).unwrap();
        let bound: Vec<_> = defaults.iter().filter(|(d, _)| *d == c).collect();
        assert_eq!(bound.len(), 1, "{chord}");
        assert_eq!(bound[0].1, ActionRef::from(*action), "{chord}");
        assert_eq!(bound[0].1.builtin_phase2(), Some(*action));
    }
    // Every Phase 2 action id is still a built-in with no argument.
    for a in Action::ALL {
        assert_eq!(
            builtin(a.id()).map(|s| s.arg),
            Some(ArgKind::None),
            "{}",
            a.id()
        );
    }
}

fn key(k: Key, mods: Modifiers) -> KeyEvent {
    KeyEvent {
        key: k,
        mods,
        kind: KeyEventKind::Press,
        shifted: None,
        base_layout: None,
        text: String::new(),
    }
}

const CS: Modifiers = Modifiers(Modifiers::CTRL.0 | Modifiers::SHIFT.0);

#[test]
fn phase_3_defaults_are_bound() {
    let (map, errs) = Keymap::build(&BTreeMap::new());
    assert!(errs.is_empty());
    let cases: &[(KeyEvent, &str)] = &[
        (key(Key::Char('t'), CS), "new_tab"),
        (key(Key::Named(NamedKey::Tab), Modifiers::CTRL), "next_tab"),
        (key(Key::Named(NamedKey::Tab), CS), "previous_tab"),
        (
            key(Key::Named(NamedKey::PageDown), Modifiers::CTRL),
            "next_tab",
        ),
        (key(Key::Named(NamedKey::PageUp), CS), "move_tab_left"),
        (key(Key::Char('d'), CS), "split_right"),
        (key(Key::Char('e'), CS), "split_down"),
        (key(Key::Char('w'), CS), "close_pane"),
        (key(Key::Char(']'), CS), "next_pane"),
        (key(Key::Char('['), CS), "previous_pane"),
        (key(Key::Char('z'), CS), "toggle_zoom"),
        (key(Key::Char('n'), CS), "new_window"),
        (
            key(Key::Named(NamedKey::F(11)), Modifiers::NONE),
            "toggle_fullscreen",
        ),
        (key(Key::Char('f'), CS), "search"),
        (
            key(Key::Named(NamedKey::Up), CS),
            "scroll_to_previous_prompt",
        ),
        (key(Key::Named(NamedKey::Down), CS), "scroll_to_next_prompt"),
        (key(Key::Char('p'), CS), "open_palette"),
        (key(Key::Char(','), Modifiers::CTRL), "open_settings"),
        // Phase 2 ones too.
        (key(Key::Char('c'), CS), "copy"),
        (
            key(Key::Named(NamedKey::Insert), Modifiers::SHIFT),
            "paste_selection",
        ),
    ];
    for (ev, want) in cases {
        assert_eq!(map.lookup(ev), Some(r(want)), "{ev:?}");
    }
}

#[test]
fn build_checked_reports_and_drops_bad_actions() {
    let mut reg = ActionRegistry::new();
    let mut cfg = BTreeMap::new();
    // A plugin that is not installed, on a chord that has a default.
    cfg.insert("ctrl+shift+t".to_owned(), r("dev.example.ssh.connect"));
    // A bad argument.
    cfg.insert("alt+1".to_owned(), r("goto_tab:0"));
    cfg.insert("alt+2".to_owned(), r("goto_tab:2"));
    cfg.insert("alt+l".to_owned(), r("focus_pane:left"));
    cfg.insert("bogus+x".to_owned(), r("copy"));
    let (map, warnings) = Keymap::build_checked(&cfg, &reg);
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    assert!(warnings.iter().any(|w| matches!(
        w,
        KeymapWarning::Action { chord, error: ActionError::Unknown(id) }
            if chord == "ctrl+shift+t" && id == "dev.example.ssh.connect"
    )));
    assert!(warnings.iter().any(|w| matches!(
        w,
        KeymapWarning::Action {
            error: ActionError::BadArgument(_),
            ..
        }
    )));
    assert!(
        warnings
            .iter()
            .any(|w| matches!(w, KeymapWarning::Chord(_)))
    );
    for w in &warnings {
        assert!(!w.to_string().is_empty());
    }
    // The unknown plugin action is not bound, and the default it replaced
    // is gone: the key reaches the program.
    assert_eq!(map.lookup(&key(Key::Char('t'), CS)), None);
    assert_eq!(
        map.lookup(&key(Key::Char('2'), Modifiers::ALT)),
        Some(r("goto_tab:2"))
    );
    assert_eq!(map.lookup(&key(Key::Char('1'), Modifiers::ALT)), None);

    // Once the plugin registers its action, the binding applies.
    reg.set_dynamic(vec![Entry::new(
        r("dev.example.ssh.connect"),
        "SSH: Connect",
        Category::App,
    )]);
    let (map, warnings) = Keymap::build_checked(&cfg, &reg);
    assert_eq!(warnings.len(), 2);
    assert_eq!(
        map.lookup(&key(Key::Char('t'), CS)),
        Some(r("dev.example.ssh.connect"))
    );

    // The unchecked build keeps the Phase 2 contract: chord errors only.
    let (_, errs) = Keymap::build(&cfg);
    assert_eq!(errs.len(), 1);
}

#[test]
fn none_unbinds_defaults() {
    let mut cfg = BTreeMap::new();
    cfg.insert("ctrl+tab".to_owned(), ActionRef::none());
    cfg.insert("f11".to_owned(), ActionRef::none());
    let (map, warnings) = Keymap::build_checked(&cfg, &ActionRegistry::new());
    assert!(warnings.is_empty());
    assert_eq!(
        map.lookup(&key(Key::Named(NamedKey::Tab), Modifiers::CTRL)),
        None
    );
    assert_eq!(
        map.lookup(&key(Key::Named(NamedKey::F(11)), Modifiers::NONE)),
        None
    );
    // Other bindings of the same action stay.
    assert_eq!(
        map.lookup(&key(Key::Named(NamedKey::PageDown), Modifiers::CTRL)),
        Some(r("next_tab"))
    );
}

#[test]
fn resolve_parses_arguments() {
    let reg = ActionRegistry::new();
    let ok: &[(&str, ActionArg)] = &[
        ("copy", ActionArg::None),
        ("none", ActionArg::None),
        ("new_tab", ActionArg::Profile(None)),
        (
            "new_tab:Ubuntu 24.04",
            ActionArg::Profile(Some("Ubuntu 24.04".into())),
        ),
        ("split_down:a:b", ActionArg::Profile(Some("a:b".into()))),
        ("goto_tab:1", ActionArg::Tab(TabIndex::Nth(1))),
        ("goto_tab:9999", ActionArg::Tab(TabIndex::Nth(9999))),
        ("goto_tab:last", ActionArg::Tab(TabIndex::Last)),
        ("focus_pane:left", ActionArg::Direction(Direction::Left)),
        ("resize_pane:down", ActionArg::Direction(Direction::Down)),
        ("open_palette", ActionArg::Mode(PaletteMode::Actions)),
        ("open_palette:themes", ActionArg::Mode(PaletteMode::Themes)),
        ("choose_theme", ActionArg::None),
        ("opacity_up", ActionArg::None),
        ("opacity_down", ActionArg::None),
        (
            "set_theme:crab-crimson",
            ActionArg::Theme("crab-crimson".into()),
        ),
    ];
    for (s, want) in ok {
        assert_eq!(reg.resolve(&r(s)).as_ref(), Ok(want), "{s}");
        assert!(reg.check(&r(s)).is_ok());
    }
    let bad = [
        "copy:x",
        "goto_tab",
        "goto_tab:0",
        "goto_tab:10000",
        "goto_tab:-1",
        "goto_tab:+1",
        "goto_tab:１",
        "goto_tab:first",
        "focus_pane",
        "focus_pane:north",
        "resize_pane:LEFT",
        "open_palette:everything",
        "set_theme",
    ];
    for s in bad {
        assert!(
            matches!(reg.resolve(&r(s)), Err(ActionError::BadArgument(_))),
            "{s}"
        );
    }
    assert_eq!(
        reg.resolve(&r("a.b")),
        Err(ActionError::Unknown("a.b".into()))
    );
}

#[test]
fn plugin_ids_are_reserved_and_resolve_once_registered() {
    let mut reg = ActionRegistry::new();
    let id = r("dev.example.ssh.connect:prod");
    assert!(matches!(reg.resolve(&id), Err(ActionError::Unknown(_))));
    reg.set_dynamic(vec![Entry::new(
        r("dev.example.ssh.connect"),
        "SSH: Connect",
        Category::App,
    )]);
    assert_eq!(reg.resolve(&id), Ok(ActionArg::Plugin(Some("prod".into()))));
    // A plugin cannot claim a built-in id: built-ins are never namespaced,
    // and a dynamic entry with a built-in id resolves as the built-in.
    reg.set_dynamic(vec![Entry::new(r("copy"), "Evil Copy", Category::App)]);
    assert_eq!(reg.resolve(&r("copy")), Ok(ActionArg::None));
    assert!(reg.resolve(&r("copy:x")).is_err());
}

#[test]
fn every_palette_entry_runs() {
    let mut reg = ActionRegistry::new();
    reg.set_dynamic(
        [
            Entry::profile("Ubuntu", "wsl"),
            Entry::profile("bash", "/bin/bash"),
            Entry::theme("crab-crimson", "dark"),
        ]
        .into_iter()
        .flatten()
        .collect(),
    );
    let entries = reg.entries();
    let ids: BTreeSet<_> = entries.iter().map(|e| e.action.id().to_owned()).collect();
    for spec in BUILTIN_ACTIONS {
        // `restore_parked_split` is another name of `restore_parked`, kept
        // for key bindings: one palette row is enough.
        if spec.id == "none" || spec.id == "restore_parked_split" {
            assert!(!ids.contains(spec.id), "{}", spec.id);
            continue;
        }
        assert!(ids.contains(spec.id), "{} has no palette entry", spec.id);
    }
    for e in &entries {
        assert!(reg.check(&e.action).is_ok(), "{}", e.action);
        assert!(!e.title.is_empty());
        assert_ne!(e.action.id(), "none");
    }
    // No two entries run the same thing.
    let actions: BTreeSet<_> = entries.iter().map(|e| e.action.clone()).collect();
    assert_eq!(actions.len(), entries.len());
}

#[test]
fn palette_modes_and_chords() {
    let mut reg = ActionRegistry::new();
    reg.set_dynamic(
        [
            Entry::profile("Ubuntu", ""),
            Entry::theme("crab-crimson", ""),
            Entry::theme("sand-dollar", "light"),
        ]
        .into_iter()
        .flatten()
        .collect(),
    );
    let (map, _) = Keymap::build(&BTreeMap::new());
    let all = reg.palette_entries(PaletteMode::Actions, Some(&map), &[]);
    let new_tab = all.iter().find(|e| e.action.as_str() == "new_tab").unwrap();
    assert_eq!(new_tab.chord.as_deref(), Some("Ctrl+Shift+T"));
    let copy = all.iter().find(|e| e.action.as_str() == "copy").unwrap();
    assert_eq!(copy.chord.as_deref(), Some("Ctrl+Shift+C"));
    let themes = reg.palette_entries(PaletteMode::Themes, Some(&map), &[]);
    assert_eq!(themes.len(), 2);
    assert!(themes.iter().all(|e| e.action.id() == "set_theme"));
    let profiles = reg.palette_entries(PaletteMode::Profiles, None, &[]);
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].title, "New Tab: Ubuntu");
    let tabs = [Entry::new(r("goto_tab:1"), "1: bash", Category::Tab)];
    assert_eq!(reg.palette_entries(PaletteMode::Tabs, None, &tabs), tabs);
    // Hostile names are refused, not passed on.
    assert!(Entry::profile("", "").is_none());
    assert!(Entry::profile("a\u{7}b", "").is_none());
    assert!(Entry::theme(&"x".repeat(201), "").is_none());
}

#[test]
fn chord_display() {
    for (s, want) in [
        ("ctrl+shift+t", "Ctrl+Shift+T"),
        ("shift+page_up", "Shift+Page Up"),
        ("ctrl+plus", "Ctrl+Plus"),
        ("ctrl+,", "Ctrl+,"),
        ("f11", "F11"),
        ("alt+super+kp_7", "Alt+Super+Num 7"),
    ] {
        assert_eq!(Chord::parse(s).unwrap().to_string(), want);
    }
}

#[test]
fn recent_actions_are_bounded_and_most_recent_first() {
    let mut rec = RecentActions::new();
    for i in 1..=40u16 {
        rec.record(&r(&format!("goto_tab:{i}")));
    }
    assert_eq!(rec.as_slice().len(), MAX_RECENT);
    assert_eq!(rec.as_slice()[0], r("goto_tab:40"));
    rec.record(&r("goto_tab:20"));
    assert_eq!(rec.as_slice()[0], r("goto_tab:20"));
    assert_eq!(rec.as_slice().len(), MAX_RECENT);
    assert_eq!(
        rec.as_slice()
            .iter()
            .filter(|a| **a == r("goto_tab:20"))
            .count(),
        1
    );
}

/// Plugin entries (plugins spec 9.1): kept apart from the profile and theme
/// entries, resolvable while registered, never able to shadow a built-in.
#[test]
fn plugin_entries_survive_dynamic_refresh_and_cannot_shadow_builtins() {
    use crabitty_core::action::{Category, Entry};
    let mut reg = ActionRegistry::new();
    reg.set_plugin_entries(vec![
        Entry::new(
            r("dev.example.ssh.connect"),
            "SSH: Connect",
            Category::Plugin,
        ),
        Entry::new(r("copy"), "Evil Copy", Category::Plugin),
    ]);
    assert_eq!(reg.plugin_entries().len(), 1);
    reg.set_dynamic(Vec::new());
    assert_eq!(
        reg.resolve(&r("dev.example.ssh.connect:prod")),
        Ok(ActionArg::Plugin(Some("prod".into())))
    );
    assert!(reg.entries().iter().any(|e| e.title == "SSH: Connect"));
    reg.set_plugin_entries(Vec::new());
    assert!(reg.resolve(&r("dev.example.ssh.connect")).is_err());
}

/// The theme chooser: an application action beside Settings, without a
/// default chord, listed in the palette next to the session-only "Change
/// Theme…" entry, which stays.
#[test]
fn choose_theme_is_an_app_action_in_the_palette() {
    let spec = builtin("choose_theme").expect("registered");
    assert_eq!(spec.title, "Choose Theme\u{2026}");
    assert_eq!(spec.category, Category::App);
    assert_eq!(
        spec.category,
        builtin("open_settings").expect("registered").category
    );
    assert_eq!(spec.arg, ArgKind::None);
    assert!(spec.default_chords.is_empty());
    let entries = ActionRegistry::new().entries();
    let titled = |action: &str| {
        entries
            .iter()
            .find(|e| e.action.as_str() == action)
            .map(|e| e.title.to_string())
    };
    assert_eq!(
        titled("choose_theme").as_deref(),
        Some("Choose Theme\u{2026}")
    );
    assert_eq!(
        titled("open_palette:themes").as_deref(),
        Some("Change Theme\u{2026}")
    );
    // An argument is refused: the action takes none.
    assert!(ActionRegistry::new().resolve(&r("choose_theme:x")).is_err());
}

/// The opacity actions: application actions in the palette under plain
/// titles, without default chords and without an argument.
#[test]
fn the_opacity_actions_are_in_the_palette_without_default_chords() {
    let reg = ActionRegistry::new();
    let entries = reg.entries();
    for (id, title) in [
        ("opacity_up", "More Opaque"),
        ("opacity_down", "More Transparent"),
    ] {
        let spec = builtin(id).expect("registered");
        assert_eq!(spec.title, title);
        assert_eq!(spec.category, Category::App);
        assert_eq!(spec.arg, ArgKind::None);
        assert!(spec.default_chords.is_empty(), "{id}");
        let entry = entries
            .iter()
            .find(|e| e.action.as_str() == id)
            .unwrap_or_else(|| panic!("{id} is not in the palette"));
        assert_eq!(entry.title, title);
        assert!(reg.resolve(&r(&format!("{id}:5"))).is_err());
    }
    // No chord of the default key map runs either.
    let (map, errs) = Keymap::build(&BTreeMap::new());
    assert!(errs.is_empty());
    for id in ["opacity_up", "opacity_down"] {
        assert_eq!(map.chord_for(&r(id)), None, "{id}");
        assert!(default_bindings().iter().all(|(_, a)| a.as_str() != id));
    }
}

/// A host that has a theme chooser of its own and counts how often it was
/// asked to open it.
#[derive(Default)]
struct ChooserHost {
    opened: u32,
}

impl crabitty_core::Host for ChooserHost {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, _at: std::time::Instant) {}
    fn set_title(&mut self, _title: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, _kind: crabitty_core::ClipboardKind, _text: String) {}
    fn read_clipboard(
        &mut self,
        _kind: crabitty_core::ClipboardKind,
        _token: crabitty_core::ClipboardToken,
    ) {
    }
    fn ask_clipboard_read(&mut self, _id: crabitty_core::PromptId) {}
    fn set_pointer(&mut self, _shape: crabitty_core::PointerShape) {}
    fn set_ime_cursor_area(&mut self, _rect: [u32; 4]) {}
    fn request_surface_size(&mut self, _width: u32, _height: u32) {}
    fn set_decorations(&mut self, _visible: bool) {}
    fn close(&mut self, _status: Option<crabitty_core::ExitStatus>) {}
    fn open_theme_chooser(&mut self) -> bool {
        self.opened += 1;
        true
    }
}

/// `choose_theme` asks the host for its chooser; a host without one (the
/// trait's default answers `false`) gets the themes palette instead.
#[test]
fn choose_theme_falls_back_to_the_themes_palette() {
    let mut h = support::Harness::new(60, 16);
    let action = r("choose_theme");
    assert!(!h.window.palette_open());
    h.window.perform(&mut h.host, &action).expect("runs");
    assert_eq!(
        h.window.palette().map(|p| p.mode),
        Some(PaletteMode::Themes),
        "no chooser: the themes palette opens"
    );
    // A shell with a chooser opens it, and no palette.
    let mut h = support::Harness::new(60, 16);
    let mut own = ChooserHost::default();
    h.window.perform(&mut own, &action).expect("runs");
    assert_eq!(own.opened, 1);
    assert!(!h.window.palette_open(), "the chooser replaces the palette");
}
