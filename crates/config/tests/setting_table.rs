//! The table of settings says, for every key, the systems it acts on and
//! the process that reads it. The lists below are the decision for each
//! key, written out: a key added to the table without one is in none of
//! them, and `every_key_is_in_exactly_one_list` fails until it is placed.

use std::collections::BTreeSet;

use crabitty_config::{
    ApplyScope, DaemonScope, Reader, SETTINGS, Setting, System, Systems, scope_of, setting,
};

/// Read by the window alone, on Linux, macOS and Windows.
const WINDOW_EVERY_SYSTEM: &[&str] = &[
    "font.family",
    "font.size",
    "font.features",
    "font.ligatures",
    "font.hinting",
    "font.builtin_box_drawing",
    "colors.cursor_text",
    "colors.selection_background",
    "colors.selection_foreground",
    "colors.bold_is_bright",
    "colors.minimum_contrast",
    "colors.accent",
    "colors.divider",
    "colors.tab_bar_background",
    "colors.tab_active_background",
    "colors.tab_active_foreground",
    "colors.tab_inactive_foreground",
    "colors.search_match_background",
    "colors.search_match_foreground",
    "colors.search_current_background",
    "colors.search_current_foreground",
    "colors.letterbox",
    "cursor.shape",
    "cursor.blink",
    "cursor.blink_interval_ms",
    "window.columns",
    "window.rows",
    "window.padding",
    "window.decorations",
    "window.opacity",
    "window.blur",
    "window.style",
    "window.toasts",
    "clipboard.osc52_write",
    "clipboard.osc52_read",
    "clipboard.copy_on_select",
    "clipboard.trim_trailing_spaces",
    "clipboard.confirm_multiline_paste",
    "mouse.hide_while_typing",
    "mouse.scroll_lines",
    "mouse.program_scroll_steps",
    "mouse.touchpad_scroll_speed",
    "mouse.scroll_acceleration",
    "mouse.right_click",
    "selection.word_separators",
    "tabs.show",
    "tabs.new_tab_position",
    "tabs.working_directory",
    "tabs.confirm_close",
    "tabs.title",
    "tabs.status_pills",
    "splits.divider_width",
    "splits.inactive_dim",
    "splits.focus_follows_mouse",
    "splits.working_directory",
    "search.case",
    "search.regex",
    "search.wrap",
    "search.max_matches",
    "links.detect_urls",
    "links.modifier",
    "links.confirm",
    "instance.mode",
    "instance.open",
    "parking.preview",
    "parking.preview_rows",
    "parking.notify",
    "parking.ctrl_z",
    "jobs.notify",
    "restore.after_crash",
    "restore.after_quit",
    "restore.placement",
    "restore.max_windows",
    "restore.persist_scrollback",
    "layouts.offer_project",
    "overview.expand",
    "overview.enter",
    "status_bar.show",
    "status_bar.left",
    "status_bar.center",
    "status_bar.right",
    "status_bar.interval",
    "status_bar.separator",
    "status_bar.format.time",
    "status_bar.format.date",
    "status_bar.format.cpu",
    "status_bar.format.load",
    "status_bar.format.memory",
    "status_bar.format.disk",
    "status_bar.format.battery",
    "status_bar.format.uptime",
    "status_bar.command",
    "plugins.registry_url",
    "keybinds",
    "session.reattach_banner",
    "sessions.on_close",
    "sessions.on_idle_close",
    "sessiond.default_persistent",
    "sessiond.start_at_login",
];

/// Read by the window and by the session daemon, which takes a change
/// at once.
const BOTH_LIVE: &[&str] = &[
    "theme",
    "colors.foreground",
    "colors.background",
    "colors.cursor",
    "colors.palette",
    "shell.on_exit",
    "notifications.enabled",
    "notifications.when",
    "notifications.osc",
    "notifications.bell",
    "notifications.command_finished_seconds",
    "plugins.enabled",
    "plugins.allow_untrusted",
    "plugins.disabled",
    "plugins.developer_mode",
    "plugins.memory_limit_mb",
    "plugins.call_timeout_ms",
    "plugins.hide_typed_echo",
    "plugin",
    "notify.long_command",
    "notify.default_rules",
    "notify.log_text",
    "notify.rule",
    "notify.channel",
    "notify.trigger",
];

/// Read by the window and by the session daemon, which takes a change
/// for the panes it starts after it.
const BOTH_NEW_PANES: &[&str] = &[
    "default_profile",
    "profile",
    "profile_detection.enabled",
    "profile_detection.hidden",
    "shell.program",
    "shell.args",
    "shell.login",
    "shell.working_directory",
    "shell.env",
    "shell.term",
    "scrollback.lines",
    "scrollback.max_memory",
    "shell_integration.enabled",
    "jobs.enabled",
];

/// Read by the window and by the session daemon, which takes a change
/// when it restarts (the window may take it at once: the computer's name
/// and tags, and the event rate, reach its own event bus at once).
const BOTH_RESTART: &[&str] = &[
    "version",
    "sessiond.resurrect",
    "sessiond.limits.event_rate",
    "sessiond.host_label",
    "sessiond.host_tags",
];

/// Read by the session daemon alone, at once.
const DAEMON_LIVE: &[&str] = &[
    "sessiond.exit_when_idle",
    "sessiond.persist_scrollback",
    "sessiond.dormant_days",
    "sessiond.plugins",
    "sessiond.status_command",
    "sessiond.control.enabled",
    "sessiond.control.default_rights",
    "sessiond.control.log_text",
    "sessiond.listen.enabled",
    "sessiond.listen.address",
    "sessiond.listen.allow_public_bind",
    "notify.accept_managed",
    "relay.url",
    "relay.interval",
    "relay.deadline",
    "relay.alert_on_clean_stop",
    "relay.allow_http_private",
    "tmux.adopt",
    "broker.enabled",
    "broker.allow_plain_private",
    "services.sync",
    "services.tunnel",
    "sync.enabled",
    "sync.interval",
    "sharing.accounts",
];

/// Read by the session daemon alone, for the panes it starts after the
/// change.
const DAEMON_NEW_PANES: &[&str] = &["sessiond.output_ring"];

/// Read by the session daemon alone, for the sessions made after the
/// change (an adopted tmux session is one).
const DAEMON_NEW_SESSIONS: &[&str] = &["sessiond.size_policy", "tmux.pause_after"];

/// Read by the session daemon alone, for the connections made after the
/// change.
const DAEMON_NEW_CONNECTIONS: &[&str] = &["session.snapshot_history_rows"];

/// Read by the session daemon alone, when it restarts.
const DAEMON_RESTART: &[&str] = &[
    "sessiond.limits.sessions",
    "sessiond.limits.panes_per_session",
    "sessiond.limits.panes",
    "sessiond.limits.tabs_per_session",
    "sessiond.limits.clients_per_session",
    "sessiond.limits.clients",
    "sessiond.limits.pending_connections",
    "sessiond.limits.image_budget",
    "sessiond.limits.control_per_session",
    "sessiond.limits.control",
    "sessiond.limits.screen_watch.connections",
    "sessiond.limits.screen_watch.panes",
    "tmux.path",
];

/// Read by the terminal client.
const TERMINAL_CLIENT: &[&str] = &[
    "client.prefix",
    "client.status",
    "client.direct_bindings",
    "client.copy_on_select",
    "client.focus_follows_mouse",
    "client.bell",
    "client.desktop_notifications",
    "client.prefix_keys",
    "client.caps.truecolor",
    "client.caps.kitty_keyboard",
    "client.caps.kitty_graphics",
    "client.caps.hyperlinks",
    "client.caps.osc52",
];

/// Read when a connection to a session daemon opens.
const CONNECTION: &[&str] = &["session.lost_after", "session.subscribe", "session.host"];

/// Read by the window alone, on some systems only (see
/// [`not_every_system`]).
const WINDOW_SOME_SYSTEMS: &[&str] = &["window.backdrop", "window.option_as_meta"];

/// Every list with the reader it gives its keys.
const LISTS: [(&[&str], Reader); 12] = [
    (WINDOW_EVERY_SYSTEM, Reader::Window),
    (WINDOW_SOME_SYSTEMS, Reader::Window),
    (BOTH_LIVE, Reader::Both(DaemonScope::Live)),
    (BOTH_NEW_PANES, Reader::Both(DaemonScope::NewPanes)),
    (BOTH_RESTART, Reader::Both(DaemonScope::Restart)),
    (DAEMON_LIVE, Reader::Daemon(DaemonScope::Live)),
    (DAEMON_NEW_PANES, Reader::Daemon(DaemonScope::NewPanes)),
    (
        DAEMON_NEW_SESSIONS,
        Reader::Daemon(DaemonScope::NewSessions),
    ),
    (
        DAEMON_NEW_CONNECTIONS,
        Reader::Daemon(DaemonScope::NewConnections),
    ),
    (DAEMON_RESTART, Reader::Daemon(DaemonScope::Restart)),
    (TERMINAL_CLIENT, Reader::TerminalClient),
    (CONNECTION, Reader::Connection),
];

/// The keys that act on some systems only, with those systems.
fn not_every_system() -> Vec<(&'static str, Systems)> {
    vec![
        ("window.backdrop", Systems::WINDOWS),
        ("window.option_as_meta", Systems::MACOS),
        ("shell.login", Systems::LINUX.with(Systems::MACOS)),
    ]
}

/// The readers the lists give `path` (one, when the lists are right).
fn listed(path: &str) -> Vec<Reader> {
    LISTS
        .iter()
        .filter(|(keys, _)| keys.contains(&path))
        .map(|(_, r)| *r)
        .collect()
}

#[test]
fn every_key_is_in_exactly_one_list() {
    // Broken, this shows a key added to the table with no decision on who
    // reads it (it keeps the defaults of `s` and is in no list), a key in
    // two lists, or a row whose reader is not the one its list says.
    for s in SETTINGS {
        let r = listed(s.path);
        assert_eq!(r.len(), 1, "{}: in {} lists", s.path, r.len());
        assert_eq!(s.reader, r[0], "{}", s.path);
    }
    let all: BTreeSet<&str> = SETTINGS.iter().map(|s| s.path).collect();
    for (keys, _) in LISTS {
        for k in keys {
            assert!(all.contains(k), "{k} is listed but not in the table");
        }
    }
}

#[test]
fn the_window_keys_of_every_system_are_exactly_the_listed_ones() {
    // Broken, this shows a row that keeps both defaults (the window, every
    // system) without being written down as that choice, or a listed key
    // that a builder has since changed.
    let defaults: Vec<&str> = SETTINGS
        .iter()
        .filter(|s| s.reader == Reader::Window && s.systems.is_all())
        .map(|s| s.path)
        .collect();
    assert_eq!(defaults, WINDOW_EVERY_SYSTEM);
}

#[test]
fn only_the_listed_keys_are_for_some_systems() {
    // Broken, this shows a key offered on a system where nothing reads it
    // (a list that lost a key), or a key hidden on a system that acts on
    // it (a list that gained one).
    let mut some: Vec<(&str, Systems)> = SETTINGS
        .iter()
        .filter(|s| !s.systems.is_all())
        .map(|s| (s.path, s.systems))
        .collect();
    let mut want = not_every_system();
    some.sort_by_key(|(p, _)| *p);
    want.sort_by_key(|(p, _)| *p);
    assert_eq!(some, want);
    for s in SETTINGS {
        assert!(
            s.systems.iter().next().is_some(),
            "{}: on no system at all",
            s.path
        );
    }
}

#[test]
fn setting_finds_every_key() {
    // Broken, this shows a key the lookup does not find, finds as another
    // row (a path listed twice), or a scope that `scope_of` reports
    // differently.
    for s in SETTINGS {
        let found: &Setting = setting(s.path).unwrap_or_else(|| panic!("{}: not found", s.path));
        assert_eq!(found, s);
        assert_eq!(
            SETTINGS.iter().filter(|other| other.path == s.path).count(),
            1,
            "{}: listed more than once",
            s.path
        );
        assert_eq!(scope_of(s.path), Some(s.scope));
    }
    assert_eq!(setting("nope"), None);
    assert_eq!(setting(""), None);
    assert_eq!(setting("window"), None);
}

#[test]
fn the_daemon_takes_its_keys_as_the_table_of_the_daemon_says() {
    // Broken, this shows a key the session daemon takes at another time
    // than the one the settings screen will name: shell settings that
    // claim to apply to running panes, limits that claim to apply without
    // a restart, colours told to programs that claim to wait.
    let scope = |p: &str| setting(p).unwrap().reader.daemon_scope();
    for p in [
        "theme",
        "colors.foreground",
        "colors.background",
        "colors.cursor",
        "colors.palette",
        "shell.on_exit",
        "sessiond.exit_when_idle",
        "sessiond.persist_scrollback",
        "sessiond.dormant_days",
        "tmux.adopt",
        "sessiond.listen.enabled",
        "sessiond.control.enabled",
        "sessiond.plugins",
        "sessiond.status_command",
        "notify.rule",
        "relay.url",
        "broker.enabled",
        "services.sync",
        "sync.enabled",
        "sharing.accounts",
        "plugins.enabled",
        "plugin",
        "notifications.enabled",
    ] {
        assert_eq!(scope(p), Some(DaemonScope::Live), "{p}");
    }
    for p in [
        "shell.program",
        "shell.args",
        "shell.login",
        "shell.working_directory",
        "shell.env",
        "shell.term",
        "scrollback.lines",
        "scrollback.max_memory",
        "shell_integration.enabled",
        "jobs.enabled",
        "profile",
        "default_profile",
        "sessiond.output_ring",
    ] {
        assert_eq!(scope(p), Some(DaemonScope::NewPanes), "{p}");
    }
    for p in [
        "sessiond.resurrect",
        "tmux.path",
        "sessiond.host_label",
        "sessiond.host_tags",
    ] {
        assert_eq!(scope(p), Some(DaemonScope::Restart), "{p}");
    }
    // What reaches only what is made after a change says so.
    for p in ["sessiond.size_policy", "tmux.pause_after"] {
        assert_eq!(scope(p), Some(DaemonScope::NewSessions), "{p}");
    }
    assert_eq!(
        scope("session.snapshot_history_rows"),
        Some(DaemonScope::NewConnections)
    );
    for s in SETTINGS
        .iter()
        .filter(|s| s.path.starts_with("sessiond.limits."))
    {
        assert_eq!(
            s.reader.daemon_scope(),
            Some(DaemonScope::Restart),
            "{}",
            s.path
        );
    }
    // Every `shell.*` key but `on_exit` starts with the pane.
    for s in SETTINGS.iter().filter(|s| s.path.starts_with("shell.")) {
        let want = if s.path == "shell.on_exit" {
            DaemonScope::Live
        } else {
            DaemonScope::NewPanes
        };
        assert_eq!(s.reader, Reader::Both(want), "{}", s.path);
    }
    // New windows, not the daemon, read whether they are sessions.
    let d = setting("sessiond.default_persistent").unwrap();
    assert_eq!(
        (d.scope, d.reader),
        (ApplyScope::NewSurface, Reader::Window)
    );
    // The terminal client reads its table; a connection its own keys.
    for s in SETTINGS {
        assert_eq!(
            s.reader == Reader::TerminalClient,
            s.path.starts_with("client."),
            "{}",
            s.path
        );
    }
    assert_eq!(
        setting("session.lost_after").unwrap().reader,
        Reader::Connection
    );
}

#[test]
fn a_restart_of_the_daemon_and_a_restart_scope_go_together() {
    // Broken, this shows a key whose window and daemon halves disagree in
    // a way no hint says: a window that waits for the application's
    // restart while the daemon takes the key earlier, or a daemon that
    // waits for its restart while the window waits for new windows. A
    // window that takes a key at once while the daemon waits for its
    // restart is said ("Applies at once; the session daemon takes it when
    // it restarts."), and only the listed keys do that.
    let mut at_once_here: Vec<&str> = Vec::new();
    for s in SETTINGS {
        if let Some(d) = s.reader.daemon_scope() {
            if s.scope == ApplyScope::Restart {
                assert_eq!(d, DaemonScope::Restart, "{}", s.path);
            }
            if d == DaemonScope::Restart && s.scope != ApplyScope::Restart {
                assert_eq!(s.scope, ApplyScope::Live, "{}", s.path);
                assert!(s.reader.in_window(), "{}", s.path);
                at_once_here.push(s.path);
            }
        }
    }
    assert_eq!(
        at_once_here,
        [
            "sessiond.host_label",
            "sessiond.host_tags",
            "sessiond.limits.event_rate"
        ]
    );
}

#[test]
fn systems_hold_what_they_say() {
    // Broken, this shows a set that loses or invents a system, so rows
    // would be shown or hidden on the wrong systems.
    assert!(Systems::ALL.is_all());
    for sys in System::ALL {
        assert!(Systems::ALL.has(sys));
        assert!(Systems::of(sys).has(sys));
        assert!(!Systems::of(sys).is_all());
        assert_eq!(Systems::of(sys).iter().collect::<Vec<_>>(), [sys]);
    }
    assert!(Systems::current().has(System::current()));
    assert!(!Systems::WINDOWS.has(System::Linux));
    assert!(!Systems::MACOS.has(System::Windows));
    let unix = Systems::LINUX.with(Systems::MACOS);
    assert_eq!(
        unix.iter().collect::<Vec<_>>(),
        [System::Linux, System::Macos]
    );
    assert!(!unix.has(System::Windows));
    assert_eq!(Systems::ALL.iter().count(), 3);
    assert_eq!(format!("{unix:?}"), "{Linux, Macos}");
    assert_eq!(System::ALL.map(System::name), ["Linux", "macOS", "Windows"]);
    let expected = if cfg!(target_os = "macos") {
        System::Macos
    } else if cfg!(windows) {
        System::Windows
    } else {
        System::Linux
    };
    assert_eq!(System::current(), expected);
}

#[test]
fn the_reader_says_who_applies_it() {
    // Broken, this shows the window treating a key of the daemon as its
    // own, or missing one it applies itself.
    assert!(Reader::Window.in_window());
    assert!(Reader::Both(DaemonScope::Live).in_window());
    assert!(!Reader::Daemon(DaemonScope::Live).in_window());
    assert!(!Reader::TerminalClient.in_window());
    assert!(!Reader::Connection.in_window());
    assert_eq!(Reader::Window.daemon_scope(), None);
    assert_eq!(Reader::TerminalClient.daemon_scope(), None);
    assert_eq!(Reader::Connection.daemon_scope(), None);
    assert_eq!(
        Reader::Both(DaemonScope::NewPanes).daemon_scope(),
        Some(DaemonScope::NewPanes)
    );
    assert_eq!(
        Reader::Daemon(DaemonScope::Restart).daemon_scope(),
        Some(DaemonScope::Restart)
    );
}
