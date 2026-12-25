//! Diffing snapshots into typed changes, and the scope table (renderer spec
//! sections 11.2 and 11.4).

use crabitty_config::{ApplyScope, Change, Config, Layer, SETTINGS, Section, diff, parse_str};

/// A non-default value for every key except `version`, in TOML syntax.
const NON_DEFAULT: &[(&str, &str)] = &[
    // A pair whose dark side (used with no system preference) is the
    // default theme, so the resolved colours stay the same and only
    // `theme` changes.
    (
        "theme",
        "{ dark = \"crab-crimson\", light = \"sand-dollar\" }",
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
    ("colors.minimum_contrast", "7"),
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
    ("colors.letterbox", "\"#121212\""),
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
    ("window.style", "\"glass\""),
    ("window.toasts", "false"),
    ("window.option_as_meta", "\"both\""),
    ("shell.program", "\"/bin/zsh\""),
    ("shell.args", "[\"-l\"]"),
    ("shell.login", "true"),
    ("shell.working_directory", "\"/tmp\""),
    ("shell.env", "{ A = \"1\" }"),
    ("shell.term", "\"xterm\""),
    ("shell.on_exit", "\"hold\""),
    ("scrollback.lines", "5"),
    ("scrollback.max_memory", "\"1GiB\""),
    ("clipboard.osc52_write", "\"deny\""),
    ("clipboard.osc52_read", "\"deny\""),
    ("clipboard.copy_on_select", "true"),
    ("clipboard.trim_trailing_spaces", "false"),
    ("clipboard.confirm_multiline_paste", "false"),
    ("mouse.hide_while_typing", "false"),
    ("mouse.scroll_lines", "5"),
    ("mouse.program_scroll_steps", "3"),
    ("mouse.touchpad_scroll_speed", "2.5"),
    ("mouse.scroll_acceleration", "4.0"),
    ("mouse.right_click", "\"menu\""),
    ("selection.word_separators", "\";\""),
    ("tabs.show", "\"always\""),
    ("tabs.new_tab_position", "\"after_current\""),
    ("tabs.working_directory", "\"home\""),
    ("tabs.confirm_close", "\"never\""),
    ("tabs.title", "\"{dir}\""),
    ("tabs.status_pills", "\"words\""),
    ("splits.divider_width", "3"),
    ("splits.inactive_dim", "0.3"),
    ("splits.focus_follows_mouse", "false"),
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
    ("parking.notify", "false"),
    ("parking.ctrl_z", "false"),
    ("jobs.enabled", "false"),
    ("jobs.notify", "false"),
    ("restore.after_crash", "\"off\""),
    ("restore.after_quit", "\"restore\""),
    ("restore.placement", "\"state\""),
    ("restore.max_windows", "4"),
    ("restore.persist_scrollback", "true"),
    ("layouts.offer_project", "false"),
    ("overview.expand", "\"none\""),
    ("overview.enter", "\"here\""),
    ("status_bar.show", "\"bottom\""),
    ("status_bar.left", "[\"cpu\"]"),
    ("status_bar.center", "[]"),
    ("status_bar.right", "[\"time\", \"disk:/\"]"),
    ("status_bar.interval", "\"5s\""),
    ("status_bar.separator", "\" | \""),
    ("status_bar.format.time", "\"%H:%M:%S\""),
    ("status_bar.format.date", "\"%Y-%m-%d\""),
    ("status_bar.format.cpu", "\"{percent}%\""),
    ("status_bar.format.load", "\"{1m} {5m}\""),
    ("status_bar.format.memory", "\"{used}/{total}\""),
    ("status_bar.format.disk", "\"{free}\""),
    ("status_bar.format.battery", "\"{percent}% {state}\""),
    ("status_bar.format.uptime", "\"{uptime}\""),
    (
        "status_bar.command",
        "[{ name = \"w\", argv = [\"date\"] }]",
    ),
    ("plugins.enabled", "false"),
    ("plugins.allow_untrusted", "false"),
    ("plugins.disabled", "[\"dev.example.x\"]"),
    ("plugins.developer_mode", "true"),
    ("plugins.registry_url", "\"https://plugins.example\""),
    ("plugins.memory_limit_mb", "128"),
    ("plugins.call_timeout_ms", "500"),
    ("plugins.hide_typed_echo", "false"),
    ("plugin", "{ \"com.example.tool\" = { label = \"x\" } }"),
    ("keybinds", "{ \"ctrl+q\" = \"copy\" }"),
    // Phase 5 (remote-sessions spec section 21).
    ("session.lost_after", "\"30s\""),
    ("session.snapshot_history_rows", "50"),
    ("session.subscribe", "\"visible\""),
    ("session.reattach_banner", "false"),
    ("session.host", "{ prod1 = { read_only = true } }"),
    ("sessions.on_close", "\"detach\""),
    ("sessions.on_idle_close", "\"keep\""),
    ("sessiond.size_policy", "\"active\""),
    ("sessiond.exit_when_idle", "\"0s\""),
    ("sessiond.output_ring", "\"8MiB\""),
    ("sessiond.persist_scrollback", "true"),
    ("sessiond.resurrect", "\"ask\""),
    ("sessiond.dormant_days", "1"),
    ("sessiond.default_persistent", "false"),
    ("sessiond.host_label", "\"Build box\""),
    ("sessiond.host_tags", "[\"prod\"]"),
    ("sessiond.plugins", "false"),
    ("sessiond.start_at_login", "true"),
    ("sessiond.status_command", "{ w = { argv = [\"date\"] } }"),
    ("sessiond.limits.sessions", "8"),
    ("sessiond.limits.panes_per_session", "8"),
    ("sessiond.limits.panes", "8"),
    ("sessiond.limits.tabs_per_session", "8"),
    ("sessiond.limits.clients_per_session", "8"),
    ("sessiond.limits.clients", "8"),
    ("sessiond.limits.pending_connections", "8"),
    ("sessiond.limits.image_budget", "\"256MiB\""),
    ("sessiond.limits.event_rate", "8"),
    ("sessiond.limits.control_per_session", "4"),
    ("sessiond.limits.control", "4"),
    ("sessiond.limits.screen_watch.connections", "2"),
    ("sessiond.limits.screen_watch.panes", "8"),
    ("sessiond.control.enabled", "false"),
    ("sessiond.control.default_rights", "[\"read_screen\"]"),
    ("sessiond.control.log_text", "true"),
    ("sessiond.listen.enabled", "true"),
    ("sessiond.listen.address", "\"127.0.0.1:7443\""),
    ("sessiond.listen.allow_public_bind", "\"i-understand\""),
    ("client.prefix", "\"ctrl+a\""),
    ("client.status", "\"top\""),
    ("client.direct_bindings", "false"),
    ("client.copy_on_select", "false"),
    ("client.focus_follows_mouse", "true"),
    ("client.bell", "\"ignore\""),
    ("client.desktop_notifications", "true"),
    ("client.prefix_keys", "{ y = \"detach\" }"),
    ("client.caps.truecolor", "false"),
    ("client.caps.kitty_keyboard", "true"),
    ("client.caps.kitty_graphics", "\"false\""),
    ("client.caps.hyperlinks", "true"),
    ("client.caps.osc52", "\"auto\""),
    ("notify.long_command", "\"1m\""),
    ("notify.default_rules", "false"),
    ("notify.log_text", "true"),
    ("notify.accept_managed", "false"),
    ("notify.rule", "[{ name = \"r\", events = [\"bell\"] }]"),
    ("notify.channel", "[{ name = \"c\", kind = \"log\" }]"),
    ("notify.trigger", "[{ name = \"t\", regex = \"x\" }]"),
    ("relay.url", "\"https://relay.example\""),
    ("relay.interval", "\"30s\""),
    ("relay.deadline", "\"10m\""),
    ("relay.alert_on_clean_stop", "true"),
    ("relay.allow_http_private", "true"),
    ("tmux.path", "\"/usr/bin/tmux\""),
    ("tmux.adopt", "[\"*\"]"),
    ("tmux.pause_after", "\"10s\""),
    ("broker.enabled", "true"),
    ("broker.allow_plain_private", "true"),
    ("services.sync", "\"https://sync.example\""),
    ("services.tunnel", "\"https://tunnel.example\""),
    ("sync.enabled", "true"),
    ("sync.interval", "\"1h\""),
    (
        "sharing.accounts",
        "[{ user = \"dana\", role = \"read-only\" }]",
    ),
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
        "restore" => Section::Restore,
        "layouts" => Section::Layouts,
        "overview" => Section::Overview,
        "status_bar" => Section::StatusBar,
        "session" | "sessions" => Section::Session,
        "sessiond" => Section::Sessiond,
        "client" => Section::Client,
        "notify" => Section::Notify,
        "relay" => Section::Relay,
        "tmux" => Section::Tmux,
        "broker" => Section::Broker,
        "services" => Section::Services,
        "sync" => Section::Sync,
        "sharing" => Section::Sharing,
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
        let scope = crabitty_config::scope_of(path).unwrap();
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
/// spec section 15). Phase 5: the daemon's limits and resurrection policy
/// (remote-sessions spec 21 "[restart]") and `tmux.path` (resolved when the
/// daemon starts) need a restart of the daemon. The event rate is the
/// one limit a window takes at once (its own event bus); the daemon still
/// takes it when it restarts, which its reader says.
#[test]
fn only_the_listed_keys_are_restart_scoped() {
    for s in SETTINGS {
        assert_eq!(
            s.scope == ApplyScope::Restart,
            s.path == "version"
                || s.path == "instance.mode"
                || s.path == "sessiond.resurrect"
                || s.path == "tmux.path"
                || (s.path.starts_with("sessiond.limits.")
                    && s.path != "sessiond.limits.event_rate"),
            "{}",
            s.path
        );
    }
}
