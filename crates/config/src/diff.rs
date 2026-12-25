//! Diffing two snapshots into typed changes.

use crate::{ApplyScope, Config};

/// A top-level section, the unit consumers subscribe to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Section {
    /// `[font]`.
    Font,
    /// `[colors]`.
    Colors,
    /// `[cursor]`.
    Cursor,
    /// `[window]`.
    Window,
    /// `[shell]`.
    Shell,
    /// `[scrollback]`.
    Scrollback,
    /// `[clipboard]`.
    Clipboard,
    /// `[mouse]`.
    Mouse,
    /// `[keybinds]`.
    Keybinds,
    /// `theme` (Phase 3).
    Theme,
    /// `default_profile`, `profile`, `profile_detection` (Phase 3).
    Profiles,
    /// `[selection]` (Phase 3).
    Selection,
    /// `[tabs]` (Phase 3).
    Tabs,
    /// `[splits]` (Phase 3).
    Splits,
    /// `[search]` (Phase 3).
    Search,
    /// `[shell_integration]` (Phase 3).
    ShellIntegration,
    /// `[notifications]` (Phase 3).
    Notifications,
    /// `[links]` (Phase 3).
    Links,
    /// `[instance]` (Phase 3).
    Instance,
    /// `[plugins]` (Phase 4).
    Plugins,
    /// `[parking]` (Phase 4, background tasks).
    Parking,
    /// `[jobs]` (Phase 4, background tasks).
    Jobs,
    /// `[restore]` (window restore).
    Restore,
    /// `[layouts]` (a project's layout file).
    Layouts,
    /// `[overview]`.
    Overview,
    /// `[status_bar]` and `[status_bar.format]`.
    StatusBar,
    /// `[session]` (Phase 5) and `[sessions]`.
    Session,
    /// `[sessiond]`, `[sessiond.limits]` (Phase 5), `[sessiond.listen]`
    /// (Phase 6) and `[sessiond.control]`.
    Sessiond,
    /// `[client]` (Phase 5, the in-terminal client).
    Client,
    /// `[notify]` (Phase 5).
    Notify,
    /// `[relay]` (Phase 5).
    Relay,
    /// `[tmux]` (Phase 5).
    Tmux,
    /// `[broker]` (Phase 6).
    Broker,
    /// `[services]` (Phase 6).
    Services,
    /// `[sync]` (Phase 6).
    Sync,
    /// `[sharing]` (session sharing).
    Sharing,
}

/// One changed key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Change {
    /// Its section.
    pub section: Section,
    /// Its dotted path, as in [`SETTINGS`](crate::SETTINGS).
    pub path: &'static str,
    /// When it applies.
    pub scope: ApplyScope,
}

/// Every key whose value differs between `old` and `new`, in
/// [`SETTINGS`](crate::SETTINGS) order. Empty when nothing changed (a save
/// without edits dispatches nothing).
///
/// `version` is never reported: [`load`](crate::load) always resolves it
/// to [`SCHEMA_VERSION`](crate::SCHEMA_VERSION), and it has no section.
pub fn diff(old: &Config, new: &Config) -> Vec<Change> {
    crate::SETTINGS
        .iter()
        .filter(|s| differs(s.path, old, new).unwrap_or(false))
        .filter_map(|s| {
            Some(Change {
                section: section_of(s.path)?,
                path: s.path,
                scope: s.scope,
            })
        })
        .collect()
}

/// The section a dotted path belongs to.
fn section_of(path: &str) -> Option<Section> {
    let head = path.split('.').next()?;
    Some(match head {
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
        _ => return None,
    })
}

/// Whether the value at `path` differs; `None` for a path this function
/// does not know (a test checks it knows every key but `version`).
fn differs(path: &str, a: &Config, b: &Config) -> Option<bool> {
    macro_rules! field {
        ($($f:ident).+) => {
            a.$($f).+ != b.$($f).+
        };
    }
    Some(match path {
        "font.family" => field!(font.family),
        "font.size" => a.font.size.to_bits() != b.font.size.to_bits(),
        "font.features" => field!(font.features),
        "font.ligatures" => field!(font.ligatures),
        "font.hinting" => field!(font.hinting),
        "font.builtin_box_drawing" => field!(font.builtin_box_drawing),
        "colors.foreground" => field!(colors.foreground),
        "colors.background" => field!(colors.background),
        "colors.cursor" => field!(colors.cursor),
        "colors.cursor_text" => field!(colors.cursor_text),
        "colors.selection_background" => field!(colors.selection_background),
        "colors.selection_foreground" => field!(colors.selection_foreground),
        "colors.palette" => field!(colors.palette),
        "colors.bold_is_bright" => field!(colors.bold_is_bright),
        "colors.minimum_contrast" => {
            a.colors.minimum_contrast.to_bits() != b.colors.minimum_contrast.to_bits()
        }
        "cursor.shape" => field!(cursor.shape),
        "cursor.blink" => field!(cursor.blink),
        "cursor.blink_interval_ms" => field!(cursor.blink_interval_ms),
        "window.columns" => field!(window.columns),
        "window.rows" => field!(window.rows),
        "window.padding" => field!(window.padding),
        "window.decorations" => field!(window.decorations),
        "shell.program" => field!(shell.program),
        "shell.args" => field!(shell.args),
        "shell.login" => field!(shell.login),
        "shell.working_directory" => field!(shell.working_directory),
        "shell.env" => field!(shell.env),
        "shell.term" => field!(shell.term),
        "shell.on_exit" => field!(shell.on_exit),
        "scrollback.lines" => field!(scrollback.lines),
        "scrollback.max_memory" => field!(scrollback.max_memory),
        "clipboard.osc52_write" => field!(clipboard.osc52_write),
        "clipboard.osc52_read" => field!(clipboard.osc52_read),
        "clipboard.copy_on_select" => field!(clipboard.copy_on_select),
        "clipboard.trim_trailing_spaces" => field!(clipboard.trim_trailing_spaces),
        "mouse.hide_while_typing" => field!(mouse.hide_while_typing),
        "mouse.scroll_lines" => field!(mouse.scroll_lines),
        "mouse.program_scroll_steps" => field!(mouse.program_scroll_steps),
        "mouse.touchpad_scroll_speed" => {
            a.mouse.touchpad_scroll_speed.to_bits() != b.mouse.touchpad_scroll_speed.to_bits()
        }
        "mouse.scroll_acceleration" => {
            a.mouse.scroll_acceleration.to_bits() != b.mouse.scroll_acceleration.to_bits()
        }
        "mouse.right_click" => field!(mouse.right_click),
        "keybinds" => field!(keybinds),
        "theme" => field!(theme),
        "default_profile" => field!(default_profile),
        "profile" => field!(profile),
        "profile_detection.enabled" => field!(profile_detection.enabled),
        "profile_detection.hidden" => field!(profile_detection.hidden),
        "colors.accent" => field!(colors.accent),
        "colors.divider" => field!(colors.divider),
        "colors.tab_bar_background" => field!(colors.tab_bar_background),
        "colors.tab_active_background" => field!(colors.tab_active_background),
        "colors.tab_active_foreground" => field!(colors.tab_active_foreground),
        "colors.tab_inactive_foreground" => field!(colors.tab_inactive_foreground),
        "colors.search_match_background" => field!(colors.search_match_background),
        "colors.search_match_foreground" => field!(colors.search_match_foreground),
        "colors.search_current_background" => field!(colors.search_current_background),
        "colors.search_current_foreground" => field!(colors.search_current_foreground),
        "window.opacity" => a.window.opacity.to_bits() != b.window.opacity.to_bits(),
        "window.blur" => field!(window.blur),
        "window.backdrop" => field!(window.backdrop),
        "window.style" => field!(window.style),
        "window.toasts" => field!(window.toasts),
        "window.option_as_meta" => field!(window.option_as_meta),
        "clipboard.confirm_multiline_paste" => field!(clipboard.confirm_multiline_paste),
        "selection.word_separators" => field!(selection.word_separators),
        "tabs.show" => field!(tabs.show),
        "tabs.new_tab_position" => field!(tabs.new_tab_position),
        "tabs.working_directory" => field!(tabs.working_directory),
        "tabs.confirm_close" => field!(tabs.confirm_close),
        "tabs.title" => field!(tabs.title),
        "tabs.status_pills" => field!(tabs.status_pills),
        "splits.divider_width" => field!(splits.divider_width),
        "splits.inactive_dim" => a.splits.inactive_dim.to_bits() != b.splits.inactive_dim.to_bits(),
        "splits.focus_follows_mouse" => field!(splits.focus_follows_mouse),
        "splits.working_directory" => field!(splits.working_directory),
        "search.case" => field!(search.case),
        "search.regex" => field!(search.regex),
        "search.wrap" => field!(search.wrap),
        "search.max_matches" => field!(search.max_matches),
        "shell_integration.enabled" => field!(shell_integration.enabled),
        "notifications.enabled" => field!(notifications.enabled),
        "notifications.when" => field!(notifications.when),
        "notifications.osc" => field!(notifications.osc),
        "notifications.bell" => field!(notifications.bell),
        "notifications.command_finished_seconds" => {
            field!(notifications.command_finished_seconds)
        }
        "links.detect_urls" => field!(links.detect_urls),
        "links.modifier" => field!(links.modifier),
        "links.confirm" => field!(links.confirm),
        "instance.mode" => field!(instance.mode),
        "instance.open" => field!(instance.open),
        "parking.preview" => field!(parking.preview),
        "parking.preview_rows" => field!(parking.preview_rows),
        "parking.notify" => field!(parking.notify),
        "parking.ctrl_z" => field!(parking.ctrl_z),
        "jobs.enabled" => field!(jobs.enabled),
        "jobs.notify" => field!(jobs.notify),
        "restore.after_crash" => field!(restore.after_crash),
        "restore.after_quit" => field!(restore.after_quit),
        "restore.placement" => field!(restore.placement),
        "restore.max_windows" => field!(restore.max_windows),
        "restore.persist_scrollback" => field!(restore.persist_scrollback),
        "layouts.offer_project" => field!(layouts.offer_project),
        "overview.expand" => field!(overview.expand),
        "overview.enter" => field!(overview.enter),
        "status_bar.show" => field!(status_bar.show),
        "status_bar.left" => field!(status_bar.left),
        "status_bar.center" => field!(status_bar.center),
        "status_bar.right" => field!(status_bar.right),
        "status_bar.interval" => field!(status_bar.interval),
        "status_bar.separator" => field!(status_bar.separator),
        "status_bar.format.time" => field!(status_bar.format.time),
        "status_bar.format.date" => field!(status_bar.format.date),
        "status_bar.format.cpu" => field!(status_bar.format.cpu),
        "status_bar.format.load" => field!(status_bar.format.load),
        "status_bar.format.memory" => field!(status_bar.format.memory),
        "status_bar.format.disk" => field!(status_bar.format.disk),
        "status_bar.format.battery" => field!(status_bar.format.battery),
        "status_bar.format.uptime" => field!(status_bar.format.uptime),
        "status_bar.command" => field!(status_bar.command),
        "plugins.enabled" => field!(plugins.enabled),
        "plugins.allow_untrusted" => field!(plugins.allow_untrusted),
        "plugins.disabled" => field!(plugins.disabled),
        "plugins.developer_mode" => field!(plugins.developer_mode),
        "plugins.registry_url" => field!(plugins.registry_url),
        "plugins.memory_limit_mb" => field!(plugins.memory_limit_mb),
        "plugins.call_timeout_ms" => field!(plugins.call_timeout_ms),
        "plugins.hide_typed_echo" => field!(plugins.hide_typed_echo),
        "plugin" => field!(plugin),
        "colors.letterbox" => field!(colors.letterbox),
        "session.lost_after" => field!(session.lost_after),
        "session.snapshot_history_rows" => field!(session.snapshot_history_rows),
        "session.subscribe" => field!(session.subscribe),
        "session.reattach_banner" => field!(session.reattach_banner),
        "session.host" => field!(session.host),
        "sessions.on_close" => field!(sessions.on_close),
        "sessions.on_idle_close" => field!(sessions.on_idle_close),
        "sessiond.size_policy" => field!(sessiond.size_policy),
        "sessiond.exit_when_idle" => field!(sessiond.exit_when_idle),
        "sessiond.output_ring" => field!(sessiond.output_ring),
        "sessiond.persist_scrollback" => field!(sessiond.persist_scrollback),
        "sessiond.resurrect" => field!(sessiond.resurrect),
        "sessiond.dormant_days" => field!(sessiond.dormant_days),
        "sessiond.default_persistent" => field!(sessiond.default_persistent),
        "sessiond.host_label" => field!(sessiond.host_label),
        "sessiond.host_tags" => field!(sessiond.host_tags),
        "sessiond.plugins" => field!(sessiond.plugins),
        "sessiond.start_at_login" => field!(sessiond.start_at_login),
        "sessiond.status_command" => field!(sessiond.status_command),
        "sessiond.limits.sessions" => field!(sessiond.limits.sessions),
        "sessiond.limits.panes_per_session" => field!(sessiond.limits.panes_per_session),
        "sessiond.limits.panes" => field!(sessiond.limits.panes),
        "sessiond.limits.tabs_per_session" => field!(sessiond.limits.tabs_per_session),
        "sessiond.limits.clients_per_session" => field!(sessiond.limits.clients_per_session),
        "sessiond.limits.clients" => field!(sessiond.limits.clients),
        "sessiond.limits.pending_connections" => field!(sessiond.limits.pending_connections),
        "sessiond.limits.image_budget" => field!(sessiond.limits.image_budget),
        "sessiond.limits.event_rate" => field!(sessiond.limits.event_rate),
        "sessiond.limits.control_per_session" => field!(sessiond.limits.control_per_session),
        "sessiond.limits.control" => field!(sessiond.limits.control),
        "sessiond.limits.screen_watch.connections" => {
            field!(sessiond.limits.screen_watch.connections)
        }
        "sessiond.limits.screen_watch.panes" => field!(sessiond.limits.screen_watch.panes),
        "sessiond.control.enabled" => field!(sessiond.control.enabled),
        "sessiond.control.default_rights" => field!(sessiond.control.default_rights),
        "sessiond.control.log_text" => field!(sessiond.control.log_text),
        "client.prefix" => field!(client.prefix),
        "client.status" => field!(client.status),
        "client.direct_bindings" => field!(client.direct_bindings),
        "client.copy_on_select" => field!(client.copy_on_select),
        "client.focus_follows_mouse" => field!(client.focus_follows_mouse),
        "client.bell" => field!(client.bell),
        "client.desktop_notifications" => field!(client.desktop_notifications),
        "client.prefix_keys" => field!(client.prefix_keys),
        "client.caps.truecolor" => field!(client.caps.truecolor),
        "client.caps.kitty_keyboard" => field!(client.caps.kitty_keyboard),
        "client.caps.kitty_graphics" => field!(client.caps.kitty_graphics),
        "client.caps.hyperlinks" => field!(client.caps.hyperlinks),
        "client.caps.osc52" => field!(client.caps.osc52),
        "notify.long_command" => field!(notify.long_command),
        "notify.default_rules" => field!(notify.default_rules),
        "notify.log_text" => field!(notify.log_text),
        "notify.rule" => field!(notify.rule),
        "notify.channel" => field!(notify.channel),
        "notify.trigger" => field!(notify.trigger),
        "relay.url" => field!(relay.url),
        "relay.interval" => field!(relay.interval),
        "relay.deadline" => field!(relay.deadline),
        "relay.alert_on_clean_stop" => field!(relay.alert_on_clean_stop),
        "relay.allow_http_private" => field!(relay.allow_http_private),
        "tmux.path" => field!(tmux.path),
        "tmux.adopt" => field!(tmux.adopt),
        "tmux.pause_after" => field!(tmux.pause_after),
        "sessiond.listen.enabled" => field!(sessiond.listen.enabled),
        "sessiond.listen.address" => field!(sessiond.listen.address),
        "sessiond.listen.allow_public_bind" => field!(sessiond.listen.allow_public_bind),
        "notify.accept_managed" => field!(notify.accept_managed),
        "broker.enabled" => field!(broker.enabled),
        "broker.allow_plain_private" => field!(broker.allow_plain_private),
        "services.sync" => field!(services.sync),
        "services.tunnel" => field!(services.tunnel),
        "sync.enabled" => field!(sync.enabled),
        "sync.interval" => field!(sync.interval),
        "sharing.accounts" => field!(sharing.accounts),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_but_version_is_known() {
        let c = Config::default();
        for s in crate::SETTINGS {
            let known = differs(s.path, &c, &c).is_some() && section_of(s.path).is_some();
            assert_eq!(known, s.path != "version", "{}", s.path);
        }
    }
}
