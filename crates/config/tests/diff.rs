//! Diffing snapshots into typed changes, and the scope table (renderer spec
//! sections 11.2 and 11.4).

use hermitty_config::{ApplyScope, Change, Config, Layer, SETTINGS, Section, diff, parse_str};

/// A non-default value for every key except `version`, in TOML syntax.
const NON_DEFAULT: &[(&str, &str)] = &[
    // A pair whose dark side (used with no system preference) is the
    // default theme, so the resolved colours stay the same and only
    // `theme` changes.
    (
        "theme",
        "{ dark = \"hermit-crimson\", light = \"sand-dollar\" }",
    ),
    ("default_profile", "\"work\""),
    ("profile_detection.enabled", "false"),
    ("profile_detection.hidden", "[\"auto:cmd\"]"),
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
    ("colors.accent", "\"#080808\""),
    ("colors.divider", "\"#090909\""),
    ("colors.tab_bar_background", "\"#0a0a0b\""),
    ("colors.tab_active_background", "\"#0b0b0b\""),
    ("colors.tab_active_foreground", "\"#0c0c0c\""),
    ("colors.tab_inactive_foreground", "\"#0d0d0d\""),
    ("colors.search_match_background", "\"#0e0e0e\""),
    ("colors.search_match_foreground", "\"#0f0f0f\""),
    ("colors.search_current_background", "\"#101010\""),
    ("colors.search_current_foreground", "\"#111111\""),
    ("cursor.shape", "\"bar\""),
    ("cursor.blink", "false"),
    ("cursor.blink_interval_ms", "700"),
    ("window.columns", "120"),
    ("window.rows", "40"),
    ("window.padding", "0"),
    ("window.decorations", "\"none\""),
    ("window.opacity", "0.9"),
    ("window.blur", "true"),
    ("window.backdrop", "\"acrylic\""),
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
    ("clipboard.confirm_multiline_paste", "false"),
    ("mouse.hide_while_typing", "false"),
    ("mouse.scroll_lines", "5"),
    ("selection.word_separators", "\";\""),
    ("tabs.show", "\"always\""),
    ("tabs.new_tab_position", "\"after_current\""),
    ("tabs.working_directory", "\"home\""),
    ("tabs.confirm_close", "\"never\""),
    ("splits.divider_width", "3"),
    ("splits.inactive_dim", "0.3"),
    ("splits.focus_follows_mouse", "true"),
    ("splits.working_directory", "\"profile\""),
    ("search.case", "\"sensitive\""),
    ("search.regex", "true"),
    ("search.wrap", "false"),
    ("search.max_matches", "10"),
    ("shell_integration.enabled", "false"),
    ("notifications.enabled", "false"),
    ("notifications.when", "\"always\""),
    ("notifications.osc", "false"),
    ("notifications.bell", "true"),
    ("notifications.command_finished_seconds", "0"),
    ("links.detect_urls", "false"),
    ("links.modifier", "\"none\""),
    ("links.confirm", "\"always\""),
    ("instance.mode", "\"multiple\""),
    ("instance.open", "\"tab\""),
    ("parking.preview", "false"),
    ("parking.preview_rows", "5"),
    ("parking.restore_replaces", "\"park\""),
    ("parking.notify", "false"),
    ("parking.ctrl_z", "true"),
    ("jobs.enabled", "false"),
    ("jobs.notify", "false"),
    ("plugins.enabled", "false"),
    ("plugins.allow_untrusted", "false"),
    ("plugins.disabled", "[\"dev.example.x\"]"),
    ("plugins.developer_mode", "true"),
    ("plugins.registry_url", "\"https://plugins.example\""),
    ("plugins.memory_limit_mb", "128"),
    ("plugins.call_timeout_ms", "500"),
    ("plugin", "{ \"com.example.tool\" = { label = \"x\" } }"),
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
        "theme" => Section::Theme,
        "default_profile" | "profile" | "profile_detection" => Section::Profiles,
        "selection" => Section::Selection,
        "tabs" => Section::Tabs,
        "splits" => Section::Splits,
        "search" => Section::Search,
        "shell_integration" => Section::ShellIntegration,
        "notifications" => Section::Notifications,
        "links" => Section::Links,
        "instance" => Section::Instance,
        "plugins" | "plugin" => Section::Plugins,
        "parking" => Section::Parking,
        "jobs" => Section::Jobs,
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
        // Profile tables are rejected until work package WP-P validates
        // them (daily-driver spec section 8.2); it adds them here.
        .filter(|p| *p != "profile")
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

/// `instance.mode` decides whether the process listens for other launches
/// at all, so it is the one Phase 3 key that needs a restart (daily-driver
/// spec section 15).
#[test]
fn only_version_and_instance_mode_are_restart_scoped() {
    for s in SETTINGS {
        assert_eq!(
            s.scope == ApplyScope::Restart,
            s.path == "version" || s.path == "instance.mode",
            "{}",
            s.path
        );
    }
}
