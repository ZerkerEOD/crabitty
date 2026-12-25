//! Apply scopes (spec 5.4: every setting declares `live`, `new-surface` or
//! `restart`; aim for `live`), and for every setting the systems it acts
//! on and the process that reads it.
//!
//! [`ApplyScope`] says when a change takes effect in the window. A setting
//! the session daemon reads too says, in [`Reader`], when the daemon takes
//! it ([`DaemonScope`]). [`Systems`] lists the systems on which the setting
//! does anything; on the others it is not offered. Each row of
//! [`SETTINGS`] is one line: `s` makes a setting of the window on every
//! system, and the `const fn` builders ([`Setting::only`],
//! [`Setting::both`], [`Setting::daemon`], [`Setting::client`],
//! [`Setting::connection`]) change that. A test lists the rows that keep
//! both defaults, so a new key cannot be added without that choice.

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

/// One operating system the program is built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum System {
    /// Linux and the other Unix systems that are not macOS.
    Linux,
    /// macOS.
    Macos,
    /// Windows.
    Windows,
}

impl System {
    /// Every system, in this order.
    pub const ALL: [System; 3] = [System::Linux, System::Macos, System::Windows];

    /// The system this program was built for.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Linux
        }
    }

    /// The system's name as people write it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Linux => "Linux",
            Self::Macos => "macOS",
            Self::Windows => "Windows",
        }
    }

    const fn bit(self) -> u8 {
        match self {
            Self::Linux => 1,
            Self::Macos => 2,
            Self::Windows => 4,
        }
    }
}

/// A set of [`System`]s: the systems on which a setting does anything.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Systems(u8);

impl Systems {
    /// Linux alone.
    pub const LINUX: Systems = Systems::of(System::Linux);
    /// macOS alone.
    pub const MACOS: Systems = Systems::of(System::Macos);
    /// Windows alone.
    pub const WINDOWS: Systems = Systems::of(System::Windows);
    /// Every system (the default of a row).
    pub const ALL: Systems = Systems::LINUX.with(Systems::MACOS).with(Systems::WINDOWS);

    /// The set holding `system` alone.
    #[must_use]
    pub const fn of(system: System) -> Self {
        Self(system.bit())
    }

    /// The set holding the system this program was built for.
    #[must_use]
    pub const fn current() -> Self {
        Self::of(System::current())
    }

    /// The systems of both sets.
    #[must_use]
    pub const fn with(self, other: Systems) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether `system` is in the set.
    #[must_use]
    pub const fn has(self, system: System) -> bool {
        self.0 & system.bit() != 0
    }

    /// Whether every system is in the set.
    #[must_use]
    pub const fn is_all(self) -> bool {
        self.0 == Self::ALL.0
    }

    /// The systems of the set, in [`System::ALL`] order.
    pub fn iter(self) -> impl Iterator<Item = System> {
        System::ALL.into_iter().filter(move |s| self.has(*s))
    }
}

impl std::fmt::Debug for Systems {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

/// When the session daemon takes a changed setting it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DaemonScope {
    /// At once: running sessions and panes follow.
    Live,
    /// For panes the daemon starts after the change; running panes keep
    /// what they started with.
    NewPanes,
    /// For sessions made after the change (an adopted tmux session is
    /// one); running sessions keep what they had.
    NewSessions,
    /// For connections to the daemon made after the change; open ones
    /// keep what they had.
    NewConnections,
    /// When the daemon restarts.
    Restart,
}

/// Which process reads a setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reader {
    /// The window process alone, at the setting's [`ApplyScope`].
    Window,
    /// The session daemon alone, at this [`DaemonScope`].
    Daemon(DaemonScope),
    /// The window process at the setting's [`ApplyScope`] (plain windows,
    /// the window's own parts), and the session daemon at this
    /// [`DaemonScope`] (session panes).
    Both(DaemonScope),
    /// The terminal client (`attach` in a terminal).
    TerminalClient,
    /// Whoever opens a connection to a session daemon (a window or the
    /// terminal client), when it opens the next one.
    Connection,
}

impl Reader {
    /// When the session daemon takes the setting, if it reads it.
    #[must_use]
    pub const fn daemon_scope(self) -> Option<DaemonScope> {
        match self {
            Self::Daemon(d) | Self::Both(d) => Some(d),
            Self::Window | Self::TerminalClient | Self::Connection => None,
        }
    }

    /// Whether the window process applies the setting itself.
    #[must_use]
    pub const fn in_window(self) -> bool {
        matches!(self, Self::Window | Self::Both(_))
    }
}

/// One setting of schema v1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Setting {
    /// Dotted key path, for example `font.size`.
    pub path: &'static str,
    /// Its apply scope.
    pub scope: ApplyScope,
    /// The systems on which it does anything.
    pub systems: Systems,
    /// The process that reads it.
    pub reader: Reader,
}

impl Setting {
    /// Only on `systems`.
    #[must_use]
    pub const fn only(self, systems: Systems) -> Self {
        Self { systems, ..self }
    }

    /// Read by the window and by the session daemon, which takes a
    /// change at `daemon`.
    #[must_use]
    pub const fn both(self, daemon: DaemonScope) -> Self {
        Self {
            reader: Reader::Both(daemon),
            ..self
        }
    }

    /// Read by the session daemon alone, which takes a change at
    /// `daemon`.
    #[must_use]
    pub const fn daemon(self, daemon: DaemonScope) -> Self {
        Self {
            reader: Reader::Daemon(daemon),
            ..self
        }
    }

    /// Read by the terminal client.
    #[must_use]
    pub const fn client(self) -> Self {
        Self {
            reader: Reader::TerminalClient,
            ..self
        }
    }

    /// Read when a connection to a session daemon opens.
    #[must_use]
    pub const fn connection(self) -> Self {
        Self {
            reader: Reader::Connection,
            ..self
        }
    }
}

/// A setting of the window on every system; the builders of [`Setting`]
/// change that.
const fn s(path: &'static str, scope: ApplyScope) -> Setting {
    Setting {
        path,
        scope,
        systems: Systems::ALL,
        reader: Reader::Window,
    }
}

/// `shell.login`: Windows starts no login shells.
const LINUX_MACOS: Systems = Systems::LINUX.with(Systems::MACOS);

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
///
/// Who reads each key, as the code does it. The session daemon runs the
/// panes of sessions: it reads what a pane starts with (`shell.*` but
/// `on_exit`, `scrollback.*`, `shell_integration.enabled`, `jobs.enabled`,
/// profiles and the shells offered), the colours it tells programs that
/// ask (`theme` and the four colours of the engine), what its own parts
/// do (notifications and their rules, plugins, the computer's name and
/// tags) and its own tables. The window reads its own copy of most of
/// these for plain windows. The terminal client reads `client.*` and
/// follows the config file while it is attached; a connection reads
/// `session.lost_after`, `session.subscribe` and the `session.host` table
/// when it opens (the only keys the terminal client takes at its next
/// attach). Keys of the window that the terminal client also reads and
/// follows (`keybinds`, `search.*`, the items and formats of
/// `status_bar.*` but not `status_bar.show`, since `client.status` places
/// its line, `clipboard.osc52_write`, `colors.accent`, `colors.letterbox`)
/// stay [`Reader::Window`].
///
/// The session daemon's part follows what the daemon does
/// (`crabitty_sessiond::actor::DAEMON_KEYS`): the computer's name and tags
/// are copied by its services when they start, so they wait for its
/// restart, while the window's own event bus takes them at once, as it
/// takes the event rate; the size policy and the pause of adopted tmux
/// panes reach sessions made after a change, the scrollback sent on
/// attach the connections made after it.
pub const SETTINGS: &[Setting] = &[
    s("version", Restart).both(DaemonScope::Restart),
    s("theme", Live).both(DaemonScope::Live),
    s("default_profile", NewSurface).both(DaemonScope::NewPanes),
    s("profile", NewSurface).both(DaemonScope::NewPanes),
    s("profile_detection.enabled", Live).both(DaemonScope::NewPanes),
    s("profile_detection.hidden", Live).both(DaemonScope::NewPanes),
    s("font.family", Live),
    s("font.size", Live),
    s("font.features", Live),
    s("font.ligatures", Live),
    s("font.hinting", Live),
    s("font.builtin_box_drawing", Live),
    s("colors.foreground", Live).both(DaemonScope::Live),
    s("colors.background", Live).both(DaemonScope::Live),
    s("colors.cursor", Live).both(DaemonScope::Live),
    s("colors.cursor_text", Live),
    s("colors.selection_background", Live),
    s("colors.selection_foreground", Live),
    s("colors.palette", Live).both(DaemonScope::Live),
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
    s("window.backdrop", Live).only(Systems::WINDOWS),
    s("window.style", Live),
    s("window.toasts", Live),
    s("window.option_as_meta", Live).only(Systems::MACOS),
    s("shell.program", NewSurface).both(DaemonScope::NewPanes),
    s("shell.args", NewSurface).both(DaemonScope::NewPanes),
    s("shell.login", NewSurface)
        .both(DaemonScope::NewPanes)
        .only(LINUX_MACOS),
    s("shell.working_directory", NewSurface).both(DaemonScope::NewPanes),
    s("shell.env", NewSurface).both(DaemonScope::NewPanes),
    s("shell.term", NewSurface).both(DaemonScope::NewPanes),
    s("shell.on_exit", Live).both(DaemonScope::Live),
    s("scrollback.lines", NewSurface).both(DaemonScope::NewPanes),
    s("scrollback.max_memory", NewSurface).both(DaemonScope::NewPanes),
    s("clipboard.osc52_write", Live),
    s("clipboard.osc52_read", Live),
    s("clipboard.copy_on_select", Live),
    s("clipboard.trim_trailing_spaces", Live),
    s("clipboard.confirm_multiline_paste", Live),
    s("mouse.hide_while_typing", Live),
    s("mouse.scroll_lines", Live),
    s("mouse.program_scroll_steps", Live),
    s("mouse.touchpad_scroll_speed", Live),
    s("mouse.scroll_acceleration", Live),
    s("mouse.right_click", Live),
    s("selection.word_separators", Live),
    s("tabs.show", Live),
    s("tabs.new_tab_position", Live),
    s("tabs.working_directory", Live),
    s("tabs.confirm_close", Live),
    s("tabs.title", Live),
    s("tabs.status_pills", Live),
    s("splits.divider_width", Live),
    s("splits.inactive_dim", Live),
    s("splits.focus_follows_mouse", Live),
    s("splits.working_directory", Live),
    s("search.case", Live),
    s("search.regex", Live),
    s("search.wrap", Live),
    s("search.max_matches", Live),
    s("shell_integration.enabled", NewSurface).both(DaemonScope::NewPanes),
    s("notifications.enabled", Live).both(DaemonScope::Live),
    s("notifications.when", Live).both(DaemonScope::Live),
    s("notifications.osc", Live).both(DaemonScope::Live),
    s("notifications.bell", Live).both(DaemonScope::Live),
    s("notifications.command_finished_seconds", Live).both(DaemonScope::Live),
    s("links.detect_urls", Live),
    s("links.modifier", Live),
    s("links.confirm", Live),
    s("instance.mode", Restart),
    s("instance.open", Live),
    s("parking.preview", Live),
    s("parking.preview_rows", Live),
    s("parking.notify", Live),
    s("parking.ctrl_z", Live),
    s("jobs.enabled", NewSurface).both(DaemonScope::NewPanes),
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
    s("plugins.enabled", Live).both(DaemonScope::Live),
    s("plugins.allow_untrusted", Live).both(DaemonScope::Live),
    s("plugins.disabled", Live).both(DaemonScope::Live),
    s("plugins.developer_mode", Live).both(DaemonScope::Live),
    s("plugins.registry_url", Live),
    s("plugins.memory_limit_mb", Live).both(DaemonScope::Live),
    s("plugins.call_timeout_ms", Live).both(DaemonScope::Live),
    s("plugins.hide_typed_echo", Live).both(DaemonScope::Live),
    s("plugin", Live).both(DaemonScope::Live),
    s("keybinds", Live),
    // Phase 5 (remote-sessions spec section 21): `live` unless the spec
    // notes otherwise. "[new panes]" is `NewSurface`; "[restart]" means the
    // daemon's restart. `tmux.path` is resolved when the daemon starts, so
    // it is `Restart` too (our reading of the spec's note).
    s("session.lost_after", Live).connection(),
    s("session.snapshot_history_rows", Live).daemon(DaemonScope::NewConnections),
    s("session.subscribe", Live).connection(),
    s("session.reattach_banner", Live),
    s("session.host", Live).connection(),
    s("sessions.on_close", Live),
    s("sessions.on_idle_close", Live),
    s("sessiond.size_policy", Live).daemon(DaemonScope::NewSessions),
    s("sessiond.exit_when_idle", Live).daemon(DaemonScope::Live),
    s("sessiond.output_ring", NewSurface).daemon(DaemonScope::NewPanes),
    s("sessiond.persist_scrollback", Live).daemon(DaemonScope::Live),
    s("sessiond.resurrect", Restart).both(DaemonScope::Restart),
    s("sessiond.dormant_days", Live).daemon(DaemonScope::Live),
    s("sessiond.default_persistent", NewSurface),
    s("sessiond.host_label", Live).both(DaemonScope::Restart),
    s("sessiond.host_tags", Live).both(DaemonScope::Restart),
    s("sessiond.plugins", Live).daemon(DaemonScope::Live),
    s("sessiond.start_at_login", Live),
    s("sessiond.status_command", Live).daemon(DaemonScope::Live),
    s("sessiond.limits.sessions", Restart).daemon(DaemonScope::Restart),
    s("sessiond.limits.panes_per_session", Restart).daemon(DaemonScope::Restart),
    s("sessiond.limits.panes", Restart).daemon(DaemonScope::Restart),
    s("sessiond.limits.tabs_per_session", Restart).daemon(DaemonScope::Restart),
    s("sessiond.limits.clients_per_session", Restart).daemon(DaemonScope::Restart),
    s("sessiond.limits.clients", Restart).daemon(DaemonScope::Restart),
    s("sessiond.limits.pending_connections", Restart).daemon(DaemonScope::Restart),
    s("sessiond.limits.image_budget", Restart).daemon(DaemonScope::Restart),
    s("sessiond.limits.event_rate", Live).both(DaemonScope::Restart),
    s("sessiond.limits.control_per_session", Restart).daemon(DaemonScope::Restart),
    s("sessiond.limits.control", Restart).daemon(DaemonScope::Restart),
    s("sessiond.limits.screen_watch.connections", Restart).daemon(DaemonScope::Restart),
    s("sessiond.limits.screen_watch.panes", Restart).daemon(DaemonScope::Restart),
    // Programs that control a session: every key is `live`.
    s("sessiond.control.enabled", Live).daemon(DaemonScope::Live),
    s("sessiond.control.default_rights", Live).daemon(DaemonScope::Live),
    s("sessiond.control.log_text", Live).daemon(DaemonScope::Live),
    // Phase 6 (supporter-services spec section 19): every new key is
    // `live` (the listener rebinds, the broker link and the sync agent
    // restart with the new values).
    s("sessiond.listen.enabled", Live).daemon(DaemonScope::Live),
    s("sessiond.listen.address", Live).daemon(DaemonScope::Live),
    s("sessiond.listen.allow_public_bind", Live).daemon(DaemonScope::Live),
    s("client.prefix", Live).client(),
    s("client.status", Live).client(),
    s("client.direct_bindings", Live).client(),
    s("client.copy_on_select", Live).client(),
    s("client.focus_follows_mouse", Live).client(),
    s("client.bell", Live).client(),
    s("client.desktop_notifications", Live).client(),
    s("client.prefix_keys", Live).client(),
    s("client.caps.truecolor", Live).client(),
    s("client.caps.kitty_keyboard", Live).client(),
    s("client.caps.kitty_graphics", Live).client(),
    s("client.caps.hyperlinks", Live).client(),
    s("client.caps.osc52", Live).client(),
    s("notify.long_command", Live).both(DaemonScope::Live),
    s("notify.default_rules", Live).both(DaemonScope::Live),
    s("notify.log_text", Live).both(DaemonScope::Live),
    s("notify.accept_managed", Live).daemon(DaemonScope::Live),
    s("notify.rule", Live).both(DaemonScope::Live),
    s("notify.channel", Live).both(DaemonScope::Live),
    s("notify.trigger", Live).both(DaemonScope::Live),
    s("relay.url", Live).daemon(DaemonScope::Live),
    s("relay.interval", Live).daemon(DaemonScope::Live),
    s("relay.deadline", Live).daemon(DaemonScope::Live),
    s("relay.alert_on_clean_stop", Live).daemon(DaemonScope::Live),
    s("relay.allow_http_private", Live).daemon(DaemonScope::Live),
    s("tmux.path", Restart).daemon(DaemonScope::Restart),
    s("tmux.adopt", Live).daemon(DaemonScope::Live),
    s("tmux.pause_after", Live).daemon(DaemonScope::NewSessions),
    s("broker.enabled", Live).daemon(DaemonScope::Live),
    s("broker.allow_plain_private", Live).daemon(DaemonScope::Live),
    s("services.sync", Live).daemon(DaemonScope::Live),
    s("services.tunnel", Live).daemon(DaemonScope::Live),
    s("sync.enabled", Live).daemon(DaemonScope::Live),
    s("sync.interval", Live).daemon(DaemonScope::Live),
    // The daemon applies a changed list at once: connections of a removed
    // account are closed without a restart.
    s("sharing.accounts", Live).daemon(DaemonScope::Live),
];

/// The row of a key path, or `None` for an unknown key.
#[must_use]
pub fn setting(path: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|s| s.path == path)
}

/// The scope of a key path, or `None` for an unknown key.
pub fn scope_of(path: &str) -> Option<ApplyScope> {
    setting(path).map(|s| s.scope)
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
