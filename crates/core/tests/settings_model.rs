//! The settings screen's model (daily-driver spec section 12): generated
//! from `SETTINGS` and the JSON Schema, one row per key, search with the
//! palette's fuzzy rule, value sources, and set-then-load for every
//! editable key.

use std::collections::BTreeSet;

use crabitty_config::edit::{self, Edit, Table, Value};
use crabitty_config::{ApplyScope, Config, Layer, SETTINGS, Sources, parse_str};
use crabitty_core::settings::{LayerValues, SettingsModel, ValueKind, ValueSource, Widget};

const CORPUS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../config/tests/edit-corpus");

fn model() -> SettingsModel {
    SettingsModel::build(&Config::default())
}

#[test]
fn one_row_per_key_in_screen_order() {
    let m = model();
    let rows: Vec<_> = m.rows.iter().map(|r| r.path).collect();
    // `[plugin."<id>"]` tables have no row of their own: each plugin with
    // settings gets a page (tests/plugin_settings.rs). Keys nothing reads
    // any more have no row either.
    // A key of other systems only has no row on this one.
    let settings: Vec<_> = SETTINGS
        .iter()
        .filter(|s| s.path != "plugin" && !crabitty_core::settings::NOT_SHOWN.contains(&s.path))
        .filter(|s| s.systems.has(crabitty_config::System::current()))
        .collect();
    let table: BTreeSet<_> = settings.iter().map(|s| s.path).collect();
    let unique: BTreeSet<_> = rows.iter().copied().collect();
    assert_eq!(unique.len(), rows.len());
    assert_eq!(unique, table);
    // Screen order is the layout's, not the config table's.
    let layout: Vec<_> = crabitty_core::settings::LAYOUT
        .iter()
        .map(|(p, _, _)| *p)
        .filter(|p| table.contains(p))
        .collect();
    assert_eq!(rows, layout);
    for s in settings {
        let row = m.row(s.path).unwrap();
        assert_eq!(row.scope, s.scope, "{}", row.path);
    }
    assert_eq!(m.row("font.nope"), None);
}

#[test]
fn every_row_has_text_and_a_type() {
    for row in &model().rows {
        assert!(!row.title.is_empty(), "{} has no title", row.path);
        assert!(
            !row.description.is_empty(),
            "{} has no description",
            row.path
        );
        assert!(
            !row.title.ends_with('.') && !row.title.contains('\n'),
            "{}: {:?}",
            row.path,
            row.title
        );
        for text in [&row.title, &row.help, &row.description] {
            assert!(!text.contains("Phase 3"), "{}: {text}", row.path);
            assert!(!text.contains('\n'), "{}: {text:?}", row.path);
        }
        assert!(!row.page.is_empty());
    }
}

/// Titles are short labels (the settings screen showed whole description
/// sentences with code in them); the description goes underneath.
#[test]
fn titles_are_short_labels_without_code() {
    for row in &model().rows {
        let t = &row.title;
        assert!(t.chars().count() <= 32, "{}: {t:?} is too long", row.path);
        assert!(t.split_whitespace().count() <= 5, "{}: {t:?}", row.path);
        assert!(!t.contains('`'), "{}: {t:?} has code", row.path);
        assert!(
            !t.ends_with(['.', ':', ';', ',']),
            "{}: {t:?} has a punctuation tail",
            row.path
        );
        assert!(
            t.chars().next().is_some_and(char::is_uppercase),
            "{}: {t:?}",
            row.path
        );
        assert!(
            !row.help.is_empty() && row.help == row.description,
            "{}: the description is the help text",
            row.path
        );
    }
    // Rows without an editor say why (and the shells add "Open config
    // file"); edited rows have no reason.
    let m = model();
    for p in ["keybinds", "profile", "shell.env", "version"] {
        assert!(m.row(p).unwrap().read_only_reason().is_some(), "{p}");
    }
    for p in ["theme", "font.size", "cursor.blink", "colors.accent"] {
        assert_eq!(m.row(p).unwrap().read_only_reason(), None, "{p}");
    }
    let c = Config {
        theme: crabitty_config::model::ThemeSetting::FollowSystem {
            dark: "abyssal".into(),
            light: "sand-dollar".into(),
        },
        ..Config::default()
    };
    let m2 = SettingsModel::build(&c);
    assert!(m2.row("theme").unwrap().read_only_reason().is_some());
    assert_eq!(m.row("theme").unwrap().title, "Theme");
    assert_eq!(m.row("default_profile").unwrap().title, "Default profile");
}

#[test]
fn widgets_and_kinds_come_from_the_schema() {
    let m = model();
    let r = |p: &str| m.row(p).unwrap_or_else(|| panic!("{p}"));
    assert_eq!(
        r("font.size").widget,
        Widget::Number {
            min: 4.0,
            max: 200.0,
            integer: false
        }
    );
    assert_eq!(
        r("font.size").kind,
        ValueKind::Float {
            min: 4.0,
            max: 200.0,
            step: 0.5
        }
    );
    assert_eq!(
        r("window.opacity").kind,
        ValueKind::Float {
            min: 0.05,
            max: 1.0,
            step: 0.05
        }
    );
    assert_eq!(
        r("mouse.scroll_lines").kind,
        ValueKind::Integer {
            min: 1,
            max: 100,
            step: 1
        }
    );
    assert_eq!(
        r("cursor.shape").widget,
        Widget::Choice(vec!["block".into(), "bar".into(), "underline".into()])
    );
    match &r("cursor.shape").kind {
        ValueKind::Enum(choices) => {
            assert_eq!(choices[1].value, "bar");
            assert_eq!(choices[1].description, "Vertical bar.");
        }
        other => panic!("{other:?}"),
    }
    // The window style: a choice of two, labelled in plain words, on the
    // window page, described by what glass shows and what it needs.
    let style = r("window.style");
    assert_eq!(
        (style.title.as_str(), style.page),
        ("Window style", "window")
    );
    assert_eq!(
        style.widget,
        Widget::Choice(vec!["solid".into(), "glass".into()])
    );
    match &style.kind {
        ValueKind::Enum(choices) => {
            let labels: Vec<&str> = choices.iter().map(|c| c.label.as_str()).collect();
            assert_eq!(labels, ["Solid", "Glass"]);
            assert!(choices.iter().all(|c| !c.description.is_empty()));
        }
        other => panic!("{other:?}"),
    }
    assert!(
        style.help.contains("behind the window") && style.help.contains("compositor"),
        "{}",
        style.help
    );
    assert!(style.editable);
    // Confirmations: a switch on the window page, described by what shows.
    let toasts = r("window.toasts");
    assert_eq!(
        (toasts.title.as_str(), toasts.page),
        ("Show confirmations", "window")
    );
    assert_eq!(toasts.widget, Widget::Toggle);
    assert_eq!(toasts.kind, ValueKind::Bool);
    assert_eq!(
        toasts.help,
        "A short note in the window when something like a copy has happened."
    );
    assert!(toasts.editable);
    // Minimum contrast: a number on the appearance page, in half steps.
    let contrast = r("colors.minimum_contrast");
    assert_eq!(
        (contrast.title.as_str(), contrast.page),
        ("Minimum contrast", "appearance")
    );
    assert_eq!(
        contrast.widget,
        Widget::Number {
            min: 1.0,
            max: 21.0,
            integer: false
        }
    );
    assert_eq!(
        contrast.kind,
        ValueKind::Float {
            min: 1.0,
            max: 21.0,
            step: 0.5
        }
    );
    assert_eq!(
        contrast.help,
        "Lightens or darkens text that a program draws too close to its background. \
         1 leaves every colour as the program asked."
    );
    assert!(contrast.editable);
    assert_eq!(r("font.ligatures").widget, Widget::Toggle);
    assert_eq!(r("font.ligatures").kind, ValueKind::Bool);
    assert_eq!(
        r("colors.foreground").widget,
        Widget::Color { optional: false }
    );
    assert_eq!(r("colors.cursor").widget, Widget::Color { optional: true });
    assert_eq!(
        r("colors.palette").kind,
        ValueKind::ColorList { max_len: 256 }
    );
    assert_eq!(r("font.family").kind, ValueKind::FontFamilies);
    assert_eq!(r("font.family").widget, Widget::TextList);
    assert_eq!(r("font.features").kind, ValueKind::StringList);
    assert_eq!(
        r("shell.program").kind,
        ValueKind::String { optional: true }
    );
    assert_eq!(
        r("selection.word_separators").kind,
        ValueKind::String { optional: false }
    );
    assert_eq!(r("shell.program").widget, Widget::Text);
    assert_eq!(r("theme").widget, Widget::Theme);
    assert_eq!(r("keybinds").widget, Widget::Keybinds);
    assert_eq!(r("keybinds").kind, ValueKind::KeyChordMap);
    assert_eq!(r("profile").widget, Widget::Profiles);
    assert_eq!(r("shell.env").widget, Widget::EnvMap);
    assert_eq!(r("shell.env").kind, ValueKind::StringMap);
    // Read-only in Phase 3 (spec 12.3).
    assert!(!r("shell.env").editable);
    assert!(!r("version").editable);
    assert_eq!(r("version").widget, Widget::Unsupported);
    for p in [
        "font.size",
        "theme",
        "keybinds",
        "profile",
        "colors.palette",
        "shell.args",
    ] {
        assert!(r(p).editable, "{p}");
    }
}

#[test]
fn every_scalar_list_and_colour_key_is_editable() {
    // Phase 5 (remote-sessions spec 21): the SSH host tables and the raw
    // `[notify]` arrays are edited in the file, with a reason shown.
    let file_only = |p: &str| {
        matches!(
            p,
            "session.host"
                | "sharing.accounts"
                | "notify.rule"
                | "notify.channel"
                | "notify.trigger"
                | "status_bar.command"
                | "sessiond.status_command"
        )
    };
    for row in &model().rows {
        let expect = !matches!(row.path, "version" | "shell.env") && !file_only(row.path);
        assert_eq!(row.editable, expect, "{}", row.path);
        assert_eq!(
            row.widget == Widget::Unsupported,
            row.path == "version" || file_only(row.path),
            "{}",
            row.path
        );
    }
}

#[test]
fn defaults_and_current_values() {
    let mut c = Config::default();
    c.font.size = 15.0;
    c.colors.cursor = Some(crabitty_config::ColorValue::new(1, 2, 3));
    let m = SettingsModel::build(&c);
    let r = |p: &str| m.row(p).unwrap();
    assert_eq!(r("font.size").default, Some(Value::Float(11.0)));
    assert_eq!(r("font.size").current, Some(Value::Float(15.0)));
    assert!(!r("font.size").is_default());
    assert!(r("font.ligatures").is_default());
    assert_eq!(
        r("colors.cursor").default,
        Some(Value::from("#e5243b")),
        "the default theme's cursor colour"
    );
    assert_eq!(r("colors.cursor").current, Some(Value::from("#010203")));
    assert_eq!(r("theme").default, Some(Value::from("crab-crimson")));
    assert_eq!(r("keybinds").default, Some(Value::Table(Table::new())));
    assert_eq!(r("cursor.shape").current, Some(Value::from("block")));
}

#[test]
fn scope_hints() {
    let m = model();
    assert_eq!(m.row("font.size").unwrap().scope, ApplyScope::Live);
    assert_eq!(m.row("font.size").unwrap().scope_hint(), None);
    assert_eq!(
        m.row("shell.program").unwrap().scope_hint(),
        Some("Applies to new tabs, windows and panes.")
    );
    assert_eq!(
        m.row("instance.mode").unwrap().scope_hint(),
        Some("Applies after the application restarts.")
    );
}

#[test]
fn pages_group_keys_by_task() {
    let m = model();
    let pages = m.pages();
    let ids: Vec<_> = pages.iter().map(|p| p.id).collect();
    assert_eq!(ids[0], "appearance");
    assert_eq!(ids.last(), Some(&"advanced"));
    assert!(ids.contains(&"text") && ids.contains(&"keybinds") && ids.contains(&"shell"));
    let unique: BTreeSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len());
    let page = |k: &str| m.row(k).unwrap().page;
    assert_eq!(page("theme"), "appearance");
    assert_eq!(page("font.size"), "text");
    assert_eq!(page("shell_integration.enabled"), "shell");
    assert_eq!(page("profile"), "shell");
    assert_eq!(page("colors.cursor"), "cursor");
    assert_eq!(page("scrollback.max_memory"), "scrollback");
    // Tuning knobs and safety limits are under Advanced.
    for k in [
        "sessiond.limits.sessions",
        "sessiond.limits.image_budget",
        "sessiond.output_ring",
        "session.snapshot_history_rows",
        "plugins.memory_limit_mb",
        "version",
    ] {
        assert_eq!(page(k), "advanced", "{k}");
    }
    for p in &pages {
        assert!(!p.title.is_empty());
        assert!(m.rows.iter().any(|r| r.page == p.id));
    }
    let title = |id: &str| pages.iter().find(|p| p.id == id).unwrap().title.clone();
    assert_eq!(title("text"), "Text and font");
    assert_eq!(title("remote"), "Remote access and devices");
}

// ------------------------------------------------------------ search

#[test]
fn search_table() {
    let m = model();
    let first = |q: &str| m.search(q).first().map(|r| r.path);
    assert_eq!(m.search("").len(), m.rows.len(), "empty query keeps all");
    assert_eq!(first("font.size"), Some("font.size"));
    assert_eq!(first("FONT.SIZE"), Some("font.size"), "case-insensitive");
    assert_eq!(first("opacity"), Some("window.opacity"));
    assert_eq!(first("blink_interval"), Some("cursor.blink_interval_ms"));
    assert_eq!(first("scrollback.lines"), Some("scrollback.lines"));
    assert!(m.search("zzzzqqq").is_empty());
    // Every result matches; results are unique.
    let hits = m.search("lig");
    assert!(hits.iter().any(|r| r.path == "font.ligatures"));
    let unique: BTreeSet<_> = hits.iter().map(|r| r.path).collect();
    assert_eq!(unique.len(), hits.len());
    // Word starts beat scattered letters.
    let hits = m.search("fs");
    let pos = |p: &str| hits.iter().position(|r| r.path == p);
    assert!(pos("font.size") < pos("notifications.osc"), "{hits:?}");
}

#[test]
fn search_is_deterministic_and_bounded() {
    let m = model();
    let a: Vec<_> = m.search("color").iter().map(|r| r.path).collect();
    let b: Vec<_> = m.search("color").iter().map(|r| r.path).collect();
    assert_eq!(a, b);
    // A long hostile query costs little and matches nothing.
    let q = "a".repeat(10_000);
    assert!(m.search(&q).is_empty());
}

// ------------------------------------------------------------ sources

#[test]
fn value_sources_follow_the_layers() {
    let layers = LayerValues {
        system: edit::parse_table("[font]\nsize = 13.0\n[cursor]\nshape = \"bar\"\n"),
        user: edit::parse_table(
            "[cursor]\nshape = \"underline\"\n[keybinds]\n\"ctrl+a\" = \"copy\"\n",
        ),
        local: None,
        command_line: edit::parse_table("window.padding = 9\ntheme = \"abyssal\""),
        session: None,
    };
    // The palette's theme choice is this session's, above every file and
    // the command line (it showed as "Command line (-o)", read-only).
    let session = layers.clone().with_session_theme(Some("tidepool"));
    let m = SettingsModel::build_with_layers(&Config::default(), &session);
    assert_eq!(m.row("theme").unwrap().source, ValueSource::Session);
    assert!(m.row("theme").unwrap().editable);
    let m = SettingsModel::build_with_layers(&Config::default(), &layers);
    let src = |p: &str| m.row(p).unwrap().source;
    assert_eq!(src("theme"), ValueSource::CommandLine);
    assert_eq!(src("font.size"), ValueSource::System);
    assert_eq!(src("cursor.shape"), ValueSource::User);
    assert_eq!(src("window.padding"), ValueSource::CommandLine);
    assert_eq!(src("keybinds"), ValueSource::User);
    assert_eq!(src("font.ligatures"), ValueSource::Default);
    assert_eq!(src("colors.accent"), ValueSource::Theme);
    assert_eq!(src("colors.palette"), ValueSource::Theme);
    assert_eq!(src("colors.bold_is_bright"), ValueSource::Default);
    // Without layers everything is a default (or the theme's).
    let plain = model();
    assert_eq!(plain.row("font.size").unwrap().source, ValueSource::Default);
}

#[test]
fn layers_are_read_from_the_sources() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("settings-layers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let system = dir.join("system.toml");
    let user = dir.join("user.toml");
    std::fs::write(&system, "\u{feff}[font]\r\nsize = 13.0\r\n").unwrap();
    std::fs::write(&user, "[mouse]\nscroll_lines = 4\n").unwrap();
    let sources = Sources {
        system: Some(system),
        user: Some(user),
        overrides: vec!["cursor.blink=false".into(), "not toml".into()],
        prefers_dark: None,
    };
    let layers = LayerValues::read(&sources);
    let loaded = crabitty_config::load(&Sources {
        overrides: vec!["cursor.blink=false".into()],
        ..sources.clone()
    })
    .unwrap();
    let m = SettingsModel::build_with_layers(&loaded.config, &layers);
    assert_eq!(m.row("font.size").unwrap().source, ValueSource::System);
    assert_eq!(
        m.row("mouse.scroll_lines").unwrap().source,
        ValueSource::User
    );
    assert_eq!(
        m.row("cursor.blink").unwrap().source,
        ValueSource::CommandLine
    );
    assert_eq!(
        m.row("mouse.scroll_lines").unwrap().current,
        Some(Value::Integer(4))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------ set, then load

/// A value different from the default for each kind.
fn sample(path: &str, kind: &ValueKind) -> Vec<Value> {
    let strs = |v: &[&str]| Value::Array(v.iter().map(|s| Value::from(*s)).collect());
    // Phase 5 text keys with a syntax of their own (remote-sessions spec
    // 21): durations, sizes, a chord, a URL, tags. Each sample is valid on
    // its own (the relay's deadline stays at least twice its interval).
    let own: &[&str] = match path {
        "session.lost_after" => &["5s", "300s"],
        "sessiond.exit_when_idle" | "notify.long_command" => &["0s", "1500ms", "86400s"],
        "sessiond.output_ring" => &["64KiB", "64MiB"],
        "sessiond.limits.image_budget" => &["16MiB", "4GiB"],
        "client.prefix" => &["ctrl+a", "none"],
        "relay.url" => &["https://relay.example", "http://127.0.0.1:8787/x"],
        "relay.interval" => &["1s", "90s"],
        "relay.deadline" => &["120s", "86400s"],
        "tmux.pause_after" => &["1s", "3600s"],
        // Phase 6 (supporter-services spec 19).
        "sessiond.listen.address" => &["127.0.0.1:7443", "[fd00::5]:7443"],
        "services.sync" | "services.tunnel" => &["https://s.example", "http://127.0.0.1:9000/x"],
        "sync.interval" => &["60s", "86400s"],
        // The status bar: its interval, and a separator and formats that
        // the file accepts.
        "status_bar.interval" => &["1s", "60s"],
        "status_bar.separator" => &[" | ", ""],
        "status_bar.format.time" | "status_bar.format.date" => &["%H %M", "x y"],
        "status_bar.format.cpu" => &["{percent}", "x y"],
        _ => &[],
    };
    if !own.is_empty() {
        return own.iter().map(|s| Value::from(*s)).collect();
    }
    if path == "sessiond.host_tags" {
        return vec![strs(&["prod", "eu-west"]), strs(&[])];
    }
    // The names of the rights, each at most once; an empty list is a value.
    if path == "sessiond.control.default_rights" {
        return vec![
            strs(&["read_screen"]),
            strs(&["write", "read_history"]),
            strs(&[]),
        ];
    }
    match kind {
        ValueKind::Bool => vec![Value::from(true), Value::from(false)],
        ValueKind::Integer { min, max, .. } => {
            vec![
                Value::Integer(*min),
                Value::Integer(*max),
                Value::Integer((min + max) / 2),
            ]
        }
        ValueKind::Float { min, max, .. } => {
            let mid = ((min + max) / 2.0 * 4.0).round() / 4.0;
            vec![Value::Float(mid), Value::Float(*max), Value::Float(*min)]
        }
        ValueKind::Enum(choices) => choices
            .iter()
            .map(|c| Value::from(c.value.as_str()))
            .collect(),
        ValueKind::String { .. } => vec![Value::from("x y"), Value::from("'quoted' \"too\"")],
        ValueKind::Color { .. } => vec![Value::from("#123abc")],
        ValueKind::ColorList { .. } => vec![strs(&["#000000", "#ffffff"]), strs(&[])],
        ValueKind::StringList | ValueKind::FontFamilies => {
            vec![strs(&["a", "b c"]), strs(&[])]
        }
        // The status bar's items, in an order of their own.
        ValueKind::OrderedList { .. } => vec![strs(&["time", "disk:/", "session"]), strs(&[])],
        ValueKind::Theme => {
            let mut t = Table::new();
            t.insert("dark".into(), "night".into());
            t.insert("light".into(), "day".into());
            vec![Value::from("sand-dollar"), Value::Table(t)]
        }
        ValueKind::KeyChordMap => {
            let mut t = Table::new();
            t.insert("ctrl+shift+f12".into(), "copy".into());
            t.insert("ctrl+alt+1".into(), "new_tab:Work".into());
            vec![Value::Table(t)]
        }
        ValueKind::StringMap => {
            let mut t = Table::new();
            t.insert("EDITOR".into(), "vi".into());
            vec![Value::Table(t)]
        }
        // Rejected by the loader until work package WP-P.
        ValueKind::Profiles => Vec::new(),
        // Above the former 1,000,000 cap, the type's largest finite value,
        // and no limit.
        ValueKind::LineLimit => vec![
            Value::Integer(0),
            Value::Integer(3_000_000),
            Value::Integer(i64::from(u32::MAX) - 1),
            Value::from("unlimited"),
        ],
        ValueKind::MemoryLimit => vec![
            Value::from("1MiB"),
            Value::from("64GiB"),
            Value::from("unlimited"),
        ],
        #[allow(unreachable_patterns)]
        other => panic!("{path}: no sample for {other:?}"),
    }
}

/// Floats compared at the model's f32 precision.
fn as_f32(v: Value) -> Value {
    match v {
        Value::Float(f) => Value::Float(f64::from(f as f32)),
        other => other,
    }
}

#[test]
fn set_then_load_gives_the_value_for_every_editable_key() {
    let m = model();
    let bases = [
        String::new(),
        std::fs::read_to_string(format!("{CORPUS}/comments.toml")).unwrap(),
        std::fs::read_to_string(format!("{CORPUS}/inline.toml")).unwrap(),
        std::fs::read_to_string(format!("{CORPUS}/dotted.toml")).unwrap(),
        std::fs::read_to_string(format!("{CORPUS}/unusual.toml")).unwrap(),
        std::fs::read_to_string(format!("{CORPUS}/arrays.toml"))
            .unwrap()
            // Normalised first, so a CRLF checkout does not become CR CR LF.
            .replace("\r\n", "\n")
            .replace('\n', "\r\n"),
    ];
    let mut checked = 0;
    for row in m.rows.iter().filter(|r| r.editable) {
        for value in sample(row.path, &row.kind) {
            for base in &bases {
                let out = edit::apply_edits(base, &[row.set(value.clone())])
                    .unwrap_or_else(|e| panic!("{} = {value:?} on {base:?}: {e}", row.path));
                let cfg = parse_str(&out, Layer::User)
                    .unwrap_or_else(|r| panic!("{out}\n{:?}", r.diagnostics))
                    .config;
                assert_eq!(
                    edit::value_at(&cfg, row.path).map(as_f32),
                    Some(as_f32(value.clone())),
                    "{} on {base:?}:\n{out}",
                    row.path
                );
                // Reset brings the default back.
                let reset = edit::apply_edits(&out, &[row.reset()]).unwrap();
                let cfg = parse_str(&reset, Layer::User).unwrap().config;
                assert_eq!(
                    edit::value_at(&cfg, row.path),
                    row.default,
                    "reset {}",
                    row.path
                );
                checked += 1;
            }
        }
    }
    assert!(checked > 300, "{checked}");
}

#[test]
fn unset_optional_colour_goes_back_to_the_theme() {
    let m = model();
    let row = m.row("colors.cursor").unwrap();
    let out = edit::apply_edits("", &[row.set(Value::from("#ff0000"))]).unwrap();
    assert_eq!(out, "[colors]\ncursor = \"#ff0000\"\n");
    let back = edit::apply_edits(&out, &[row.reset()]).unwrap();
    assert_eq!(back, "");
    assert_eq!(row.reset(), Edit::unset("colors.cursor"));
}

/// Plugin pages (plugins spec 9.5): a row per declared setting, written to
/// `[plugin."<id>"]` through the lossless editor, read back, reset; a
/// configured value that does not fit the declaration shows the default.
#[test]
fn plugin_pages_write_their_table() {
    use crabitty_core::plugins::{PluginSetting, PluginSettingKind, PluginSettingsPage};
    let page = PluginSettingsPage {
        plugin: "com.example.tool".into(),
        name: "Tool".into(),
        settings: vec![
            PluginSetting {
                key: "count".into(),
                title: "Count".into(),
                description: "How many.".into(),
                kind: PluginSettingKind::Integer { min: 1, max: 10 },
                default: "2".into(),
            },
            PluginSetting {
                key: "mode".into(),
                title: "Mode".into(),
                description: String::new(),
                kind: PluginSettingKind::Choice(vec![
                    ("fast".into(), "As soon as it can".into()),
                    ("slow".into(), "slow".into()),
                ]),
                default: "\"fast\"".into(),
            },
        ],
    };
    let base = "# mine\n[font]\nsize = 13.0\n\n[plugin.\"com.example.tool\"]\ncount = 99\n";
    let cfg = parse_str(base, Layer::User).unwrap().config;
    let layers = LayerValues {
        user: edit::parse_table(base),
        ..LayerValues::default()
    };
    let m = SettingsModel::build_with_plugins(&cfg, &layers, std::slice::from_ref(&page));
    let count = m.row("plugin.com.example.tool.count").unwrap();
    assert_eq!(
        count.widget,
        Widget::Number {
            min: 1.0,
            max: 10.0,
            integer: true
        }
    );
    assert_eq!(count.source, ValueSource::User);
    assert_eq!(count.default, Some(Value::Integer(2)));
    assert_eq!(
        count.current,
        Some(Value::Integer(2)),
        "99 does not fit: the default"
    );
    let mode = m.row("plugin.com.example.tool.mode").unwrap();
    assert_eq!(
        mode.widget,
        Widget::Choice(vec!["fast".into(), "slow".into()])
    );
    assert_eq!(mode.source, ValueSource::Default);
    // The control shows the labels and writes the values.
    assert_eq!(mode.choice_labels(), ["As soon as it can", "slow"]);
    let picked = edit::apply_edits(base, &[mode.set(Value::String("slow".into()))]).unwrap();
    assert!(picked.contains("mode = \"slow\""), "{picked}");
    assert!(!picked.contains("As soon"), "{picked}");
    // The rows are shown in the plugin's card, not on a page of their own.
    assert_eq!(m.plugin_page_title(count.page), Some("Tool"));
    assert!(!m.pages().iter().any(|p| p.id.starts_with("plugin:")));
    assert_eq!(
        m.plugin_rows("com.example.tool")
            .iter()
            .map(|r| r.path)
            .collect::<Vec<_>>(),
        [
            "plugin.com.example.tool.count",
            "plugin.com.example.tool.mode"
        ]
    );
    assert!(m.plugin_rows("com.example.other").is_empty());

    let out = edit::apply_edits(base, &[count.set(Value::Integer(5))]).unwrap();
    assert_eq!(out, base.replace("count = 99", "count = 5"));
    let cfg = parse_str(&out, Layer::User).unwrap().config;
    let m = SettingsModel::build_with_plugins(&cfg, &LayerValues::default(), &[page]);
    let count = m.row("plugin.com.example.tool.count").unwrap();
    assert_eq!(count.current, Some(Value::Integer(5)));
    let back = edit::apply_edits(&out, &[count.reset()]).unwrap();
    assert!(!back.contains("count"), "{back}");
    assert!(back.starts_with("# mine\n[font]\nsize = 13.0\n"), "{back}");
}

fn tool_page(id: &str, name: &str) -> crabitty_core::plugins::PluginSettingsPage {
    use crabitty_core::plugins::{PluginSetting, PluginSettingKind, PluginSettingsPage};
    PluginSettingsPage {
        plugin: id.into(),
        name: name.into(),
        settings: vec![
            PluginSetting {
                key: "retention".into(),
                title: "Keep records for".into(),
                description: "Days.".into(),
                kind: PluginSettingKind::Integer { min: 1, max: 365 },
                default: "30".into(),
            },
            PluginSetting {
                key: "redact".into(),
                title: "Hide secrets".into(),
                description: String::new(),
                kind: PluginSettingKind::Bool,
                default: "true".into(),
            },
        ],
    }
}

/// A plugin's name finds every row of it, even when neither its id, nor
/// a row's key or title, holds the word.
#[test]
fn search_finds_plugin_rows_by_plugin_name() {
    let page = tool_page("dev.example.records", "Audit Log");
    let m = SettingsModel::build_with_plugins(
        &Config::default(),
        &LayerValues::default(),
        std::slice::from_ref(&page),
    );
    let hits: Vec<&str> = m
        .search("audit")
        .into_iter()
        .filter(|r| r.plugin().is_some())
        .map(|r| r.path)
        .collect();
    assert!(
        hits.contains(&"plugin.dev.example.records.retention"),
        "{hits:?}"
    );
    assert!(
        hits.contains(&"plugin.dev.example.records.redact"),
        "{hits:?}"
    );
    // The rows are where they were.
    assert_eq!(m.plugin_rows("dev.example.records").len(), 2);
    assert!(m.row("plugin.dev.example.records.redact").is_some());
    // A name that matches nothing finds none of them.
    assert!(m.search("zzqqx").into_iter().all(|r| r.plugin().is_none()));
}

/// The page list with plugins: the ordinary pages first, then one page
/// per plugin with settings, titled with an arrow, in the plugins' order.
#[test]
fn pages_with_plugins_lists_them_as_before() {
    let pages = [
        tool_page("dev.example.records", "Audit Log"),
        tool_page("dev.example.hosts", "Hosts"),
    ];
    let m = SettingsModel::build_with_plugins(&Config::default(), &LayerValues::default(), &pages);
    let all = m.pages_with_plugins();
    let plain = m.pages();
    assert_eq!(all.len(), plain.len() + 2);
    assert_eq!(&all[..plain.len()], &plain[..]);
    let tail: Vec<(&str, &str)> = all[plain.len()..]
        .iter()
        .map(|p| (p.id, p.title.as_str()))
        .collect();
    assert_eq!(
        tail,
        [
            ("plugin:dev.example.records", "Plugins → Audit Log"),
            ("plugin:dev.example.hosts", "Plugins → Hosts"),
        ]
    );
    assert_eq!(
        m.plugin_page_title("plugin:dev.example.hosts"),
        Some("Hosts")
    );
    assert_eq!(m.plugin_page_title("font"), None);
}
