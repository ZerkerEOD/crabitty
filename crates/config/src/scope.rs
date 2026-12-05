//! Apply scopes (spec 5.4: every setting declares `live`, `new-surface` or
//! `restart`; aim for `live`).

/// When a changed setting takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ApplyScope {
    /// Applied to every open window at once.
    Live,
    /// Applied to windows (surfaces) created after the change.
    NewSurface,
    /// Applied after the application restarts.
    Restart,
}

/// One setting of schema v1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Setting {
    /// Dotted key path, for example `font.size`.
    pub path: &'static str,
    /// Its apply scope.
    pub scope: ApplyScope,
}

const fn s(path: &'static str, scope: ApplyScope) -> Setting {
    Setting { path, scope }
}

use ApplyScope::{Live, NewSurface, Restart};

/// Every key of schema v1 with its scope. The settings screen (Phase 3) is
/// generated from this table and the JSON Schema; a test checks that it
/// lists exactly the leaf keys of [`Config`](crate::Config).
///
/// Why some keys are not live (renderer spec section 11.2): `shell.*` only
/// matters when a program starts; `window.columns` and `window.rows` size
/// new windows; `scrollback.lines` is a vt-core limit fixed at
/// `Terminal::new`; `version` is the file format. Phase 3 (daily-driver
/// spec section 15): profiles and shell integration apply when a pane
/// starts; `instance.mode` decides whether the process listens at all.
pub const SETTINGS: &[Setting] = &[
    s("version", Restart),
    s("theme", Live),
    s("default_profile", NewSurface),
    s("profile", NewSurface),
    s("profile_detection.enabled", Live),
    s("profile_detection.hidden", Live),
    s("font.family", Live),
    s("font.size", Live),
    s("font.features", Live),
    s("font.ligatures", Live),
    s("font.hinting", Live),
    s("font.builtin_box_drawing", Live),
    s("colors.foreground", Live),
    s("colors.background", Live),
    s("colors.cursor", Live),
    s("colors.cursor_text", Live),
    s("colors.selection_background", Live),
    s("colors.selection_foreground", Live),
    s("colors.palette", Live),
    s("colors.bold_is_bright", Live),
    s("colors.minimum_contrast", Live),
    s("colors.accent", Live),
    s("colors.divider", Live),
    s("colors.tab_bar_background", Live),
    s("colors.tab_active_background", Live),
    s("colors.tab_active_foreground", Live),
    s("colors.tab_inactive_foreground", Live),
    s("colors.search_match_background", Live),
    s("colors.search_match_foreground", Live),
    s("colors.search_current_background", Live),
    s("colors.search_current_foreground", Live),
    s("colors.letterbox", Live),
    s("cursor.shape", Live),
    s("cursor.blink", Live),
    s("cursor.blink_interval_ms", Live),
    s("window.columns", NewSurface),
    s("window.rows", NewSurface),
    s("window.padding", Live),
    s("window.decorations", Live),
    s("window.opacity", Live),
    s("window.blur", Live),
    s("window.backdrop", Live),
    s("window.style", Live),
    s("window.toasts", Live),
    s("window.option_as_meta", Live),
    s("shell.program", NewSurface),
    s("shell.args", NewSurface),
    s("shell.login", NewSurface),
    s("shell.working_directory", NewSurface),
    s("shell.env", NewSurface),
    s("shell.term", NewSurface),
    s("shell.on_exit", Live),
    s("scrollback.lines", NewSurface),
    s("scrollback.max_memory", NewSurface),
    s("clipboard.osc52_write", Live),
    s("clipboard.osc52_read", Live),
    s("clipboard.copy_on_select", Live),
    s("clipboard.trim_trailing_spaces", Live),
    s("clipboard.confirm_multiline_paste", Live),
    s("mouse.hide_while_typing", Live),
    s("mouse.scroll_lines", Live),
    s("mouse.right_click", Live),
    s("selection.word_separators", Live),
    s("tabs.show", Live),
    s("tabs.new_tab_position", Live),
    s("tabs.working_directory", Live),
    s("tabs.confirm_close", Live),
    s("tabs.title", Live),
    s("splits.divider_width", Live),
    s("splits.inactive_dim", Live),
    s("splits.focus_follows_mouse", Live),
    s("splits.working_directory", Live),
    s("search.case", Live),
    s("search.regex", Live),
    s("search.wrap", Live),
    s("search.max_matches", Live),
    s("shell_integration.enabled", NewSurface),
    s("notifications.enabled", Live),
    s("notifications.when", Live),
    s("notifications.osc", Live),
    s("notifications.bell", Live),
    s("notifications.command_finished_seconds", Live),
    s("links.detect_urls", Live),
    s("links.modifier", Live),
    s("links.confirm", Live),
    s("instance.mode", Restart),
    s("instance.open", Live),
    s("parking.preview", Live),
    s("parking.preview_rows", Live),
    s("parking.restore_replaces", Live),
    s("parking.notify", Live),
    s("parking.ctrl_z", Live),
    s("jobs.enabled", NewSurface),
    s("jobs.notify", Live),
    s("restore.after_crash", Live),
    s("restore.after_quit", Live),
    s("restore.placement", Live),
    s("restore.max_windows", Live),
    s("restore.persist_scrollback", Live),
    s("layouts.offer_project", Live),
    // The overview and the status bar: every key is live (the window
    // redraws its bar, the overview reads its keys when it opens).
    s("overview.expand", Live),
    s("overview.enter", Live),
    s("status_bar.show", Live),
    s("status_bar.left", Live),
    s("status_bar.center", Live),
    s("status_bar.right", Live),
    s("status_bar.interval", Live),
    s("status_bar.separator", Live),
    s("status_bar.format.time", Live),
    s("status_bar.format.date", Live),
    s("status_bar.format.cpu", Live),
    s("status_bar.format.load", Live),
    s("status_bar.format.memory", Live),
    s("status_bar.format.disk", Live),
    s("status_bar.format.battery", Live),
    s("status_bar.format.uptime", Live),
    s("status_bar.command", Live),
    s("plugins.enabled", Live),
    s("plugins.allow_untrusted", Live),
    s("plugins.disabled", Live),
    s("plugins.developer_mode", Live),
    s("plugins.registry_url", Live),
    s("plugins.memory_limit_mb", Live),
    s("plugins.call_timeout_ms", Live),
    s("plugins.hide_typed_echo", Live),
    s("plugin", Live),
    s("keybinds", Live),
    // Phase 5 (remote-sessions spec section 21): `live` unless the spec
    // notes otherwise. "[new panes]" is `NewSurface`; "[restart]" means the
    // daemon's restart. `tmux.path` is resolved when the daemon starts, so
    // it is `Restart` too (our reading of the spec's note).
    s("session.lost_after", Live),
    s("session.snapshot_history_rows", Live),
    s("session.subscribe", Live),
    s("session.reattach_banner", Live),
    s("session.host", Live),
    s("sessions.on_close", Live),
    s("sessions.on_idle_close", Live),
    s("sessiond.size_policy", Live),
    s("sessiond.exit_when_idle", Live),
    s("sessiond.output_ring", NewSurface),
    s("sessiond.persist_scrollback", Live),
    s("sessiond.resurrect", Restart),
    s("sessiond.dormant_days", Live),
    s("sessiond.default_persistent", Live),
    s("sessiond.host_label", Live),
    s("sessiond.host_tags", Live),
    s("sessiond.plugins", Live),
    s("sessiond.start_at_login", Live),
    s("sessiond.status_command", Live),
    s("sessiond.limits.sessions", Restart),
    s("sessiond.limits.panes_per_session", Restart),
    s("sessiond.limits.panes", Restart),
    s("sessiond.limits.tabs_per_session", Restart),
    s("sessiond.limits.clients_per_session", Restart),
    s("sessiond.limits.clients", Restart),
    s("sessiond.limits.pending_connections", Restart),
    s("sessiond.limits.image_budget", Restart),
    s("sessiond.limits.event_rate", Restart),
    s("sessiond.limits.control_per_session", Restart),
    s("sessiond.limits.control", Restart),
    s("sessiond.limits.screen_watch.connections", Restart),
    s("sessiond.limits.screen_watch.panes", Restart),
    // Programs that control a session: every key is `live`.
    s("sessiond.control.enabled", Live),
    s("sessiond.control.default_rights", Live),
    s("sessiond.control.log_text", Live),
    // Phase 6 (supporter-services spec section 19): every new key is
    // `live` (the listener rebinds, the broker link and the sync agent
    // restart with the new values).
    s("sessiond.listen.enabled", Live),
    s("sessiond.listen.address", Live),
    s("sessiond.listen.allow_public_bind", Live),
    s("client.prefix", Live),
    s("client.status", Live),
    s("client.direct_bindings", Live),
    s("client.copy_on_select", Live),
    s("client.bell", Live),
    s("client.desktop_notifications", Live),
    s("client.prefix_keys", Live),
    s("client.caps.truecolor", Live),
    s("client.caps.kitty_keyboard", Live),
    s("client.caps.kitty_graphics", Live),
    s("client.caps.hyperlinks", Live),
    s("client.caps.osc52", Live),
    s("notify.long_command", Live),
    s("notify.default_rules", Live),
    s("notify.log_text", Live),
    s("notify.accept_managed", Live),
    s("notify.rule", Live),
    s("notify.channel", Live),
    s("notify.trigger", Live),
    s("relay.url", Live),
    s("relay.interval", Live),
    s("relay.deadline", Live),
    s("relay.alert_on_clean_stop", Live),
    s("relay.allow_http_private", Live),
    s("tmux.path", Restart),
    s("tmux.adopt", Live),
    s("tmux.pause_after", Live),
    s("broker.enabled", Live),
    s("broker.allow_plain_private", Live),
    s("services.sync", Live),
    s("services.tunnel", Live),
    s("sync.enabled", Live),
    s("sync.interval", Live),
    // The daemon applies a changed list at once: connections of a removed
    // account are closed without a restart.
    s("sharing.accounts", Live),
];

/// The scope of a key path, or `None` for an unknown key.
pub fn scope_of(path: &str) -> Option<ApplyScope> {
    SETTINGS.iter().find(|s| s.path == path).map(|s| s.scope)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for s in SETTINGS {
            assert!(seen.insert(s.path), "duplicate {}", s.path);
        }
        assert_eq!(scope_of("font.size"), Some(ApplyScope::Live));
        assert_eq!(scope_of("nope"), None);
    }
}
