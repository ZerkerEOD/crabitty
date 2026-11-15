//! Diffing snapshots into typed changes, and the scope table (renderer spec
//! sections 11.2 and 11.4).

use hermitty_config::{ApplyScope, Change, Config, Layer, SETTINGS, Section, diff, parse_str};

/// A non-default value for every key except `version`, in TOML syntax.
const NON_DEFAULT: &[(&str, &str)] = &[
    ("font.family", "[\"X\"]"),
    ("font.size", "12.5"),
    ("font.features", "[\"ss01\"]"),
    ("font.ligatures", "false"),
    ("font.hinting", "\"full\""),
    ("font.builtin_box_drawing", "false"),
    ("colors.foreground", "\"#010101\""),
    ("colors.background", "\"#020202\""),
    ("colors.cursor", "\"#030303\""),
    ("colors.cursor_text", "\"#040404\""),
    ("colors.selection_background", "\"#050505\""),
    ("colors.selection_foreground", "\"#060606\""),
    ("colors.palette", "[\"#070707\"]"),
    ("colors.bold_is_bright", "true"),
    ("cursor.shape", "\"bar\""),
    ("cursor.blink", "false"),
    ("cursor.blink_interval_ms", "700"),
    ("window.columns", "120"),
    ("window.rows", "40"),
    ("window.padding", "0"),
    ("window.decorations", "\"none\""),
    ("shell.program", "\"/bin/zsh\""),
    ("shell.args", "[\"-l\"]"),
    ("shell.login", "true"),
    ("shell.working_directory", "\"/tmp\""),
    ("shell.env", "{ A = \"1\" }"),
    ("shell.term", "\"xterm\""),
    ("shell.on_exit", "\"hold\""),
    ("scrollback.lines", "5"),
    ("clipboard.osc52_write", "\"deny\""),
    ("clipboard.osc52_read", "\"deny\""),
    ("clipboard.copy_on_select", "true"),
    ("clipboard.trim_trailing_spaces", "false"),
    ("mouse.hide_while_typing", "false"),
    ("mouse.scroll_lines", "5"),
    ("keybinds", "{ \"ctrl+q\" = \"copy\" }"),
];

fn section_of(path: &str) -> Section {
    match path.split('.').next().unwrap() {
        "font" => Section::Font,
        "colors" => Section::Colors,
        "cursor" => Section::Cursor,
        "window" => Section::Window,
        "shell" => Section::Shell,
        "scrollback" => Section::Scrollback,
        "clipboard" => Section::Clipboard,
        "mouse" => Section::Mouse,
        "keybinds" => Section::Keybinds,
        other => panic!("no section for {other}"),
    }
}

#[test]
fn identical_snapshots_have_no_changes() {
    assert!(diff(&Config::default(), &Config::default()).is_empty());
    let c = parse_str("font.size = 20\nkeybinds = { a = \"copy\" }", Layer::User)
        .unwrap()
        .config;
    assert!(diff(&c, &c.clone()).is_empty());
}

#[test]
fn every_key_is_detected_with_its_section_and_scope() {
    let covered: Vec<_> = NON_DEFAULT.iter().map(|(p, _)| *p).collect();
    let expected: Vec<_> = SETTINGS
        .iter()
        .map(|s| s.path)
        .filter(|p| *p != "version")
        .collect();
    assert_eq!(covered, expected, "the test table must follow SETTINGS");

    let base = Config::default();
    for (path, value) in NON_DEFAULT {
        let new = parse_str(&format!("{path} = {value}"), Layer::User)
            .unwrap_or_else(|r| panic!("{path}: {:#?}", r.diagnostics))
            .config;
        let changes = diff(&base, &new);
        let scope = hermitty_config::scope_of(path).unwrap();
        assert_eq!(
            changes,
            [Change {
                section: section_of(path),
                path,
                scope
            }],
            "{path}"
        );
        // And back again.
        assert_eq!(diff(&new, &base).len(), 1, "{path}");
    }
}

#[test]
fn several_changes_come_in_table_order() {
    let old = Config::default();
    let new = parse_str(
        "window.columns = 100\ncolors.background = \"#123456\"\nfont.size = 14",
        Layer::User,
    )
    .unwrap()
    .config;
    let changes = diff(&old, &new);
    let got: Vec<_> = changes.iter().map(|c| (c.path, c.scope)).collect();
    assert_eq!(
        got,
        [
            ("font.size", ApplyScope::Live),
            ("colors.background", ApplyScope::Live),
            ("window.columns", ApplyScope::NewSurface),
        ]
    );
}

#[test]
fn only_version_is_restart_scoped() {
    for s in SETTINGS {
        assert_eq!(
            s.scope == ApplyScope::Restart,
            s.path == "version",
            "{}",
            s.path
        );
    }
}
