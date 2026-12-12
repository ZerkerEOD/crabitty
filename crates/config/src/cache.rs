//! The resolved-config snapshot for fast starts (spec 5.4: "Cache a binary
//! snapshot of resolved config for startup and verify it asynchronously";
//! renderer spec section 11.5).
//!
//! Format: the 8-byte [`SNAPSHOT_MAGIC`], a postcard-encoded header
//! (snapshot format version, [`SCHEMA_VERSION`], the crate version, the
//! sources fingerprint), then the postcard-encoded [`Config`]. Any decode
//! error, trailing byte, version or fingerprint mismatch, or a decoded
//! config that fails [`validate`](crate::validate) means "no snapshot": the
//! caller parses the TOML instead. Nothing here panics on any input.
//!
//! `core::cache` owns the file on disk (with the font records next to the
//! config); it uses [`Sources::fingerprint`] and may embed these bytes or
//! the [`Config`] directly.
//!
//! The fingerprint covers each source file's path, existence, size and
//! modification time (ns) plus the overrides. An edit that keeps both the
//! size and the modification time (possible on file systems with coarse
//! timestamps) is not seen at start; the background re-read after the
//! first frame (section 11.5) catches it and applies it like a hot reload.

use std::path::Path;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::{Config, SCHEMA_VERSION, Sources};

/// First 8 bytes of a snapshot.
pub const SNAPSHOT_MAGIC: [u8; 8] = *b"CRBTCF01";

/// Bumped whenever the snapshot encoding changes (independently of the
/// schema version). 4: `[plugin."<id>"]` tables (plugins spec 9.3). 5:
/// `[parking]` and `[jobs]` (background-tasks spec 10). 6: the Phase 5
/// tables, `colors.letterbox` and the profile keys `persistent` and
/// `monitor` (remote-sessions spec 21). 7: the Phase 6 tables
/// (`[sessiond.listen]`, `[broker]`, `[services]`, `[sync]`) and
/// `notify.accept_managed` (supporter-services spec 19). 8:
/// `scrollback.max_memory`, and `scrollback.lines` may be unlimited (its
/// encoding is unchanged). 9: `tabs.title`. 10: `window.style`. 11:
/// `window.toasts`. 12: `colors.minimum_contrast`. 13: its default went
/// from 3 to 4.5 (a snapshot holds defaults too). 14: `[sessions]`
/// (`sessions.on_close`). 15: `[restore]`. 16: `[sharing]`. 17:
/// `[sessiond.control]`, `sessiond.limits.control_per_session` and
/// `sessiond.limits.control`. 18: a switch under `[sessiond.control]`.
/// 19: that switch removed, the right `write` in place of the right that
/// typed after a person allowed it, and under `[restore]` the keys
/// `after_crash`, `after_quit` and `persist_scrollback` in place of
/// `windows`. 20: `[layouts]`. 21: `[sessiond.limits.screen_watch]`. 22:
/// `sessions.on_idle_close`. 23: `sessiond.default_persistent` defaults to
/// true (a snapshot holds defaults too). 24: `window.option_as_meta`. 25:
/// `plugins.hide_typed_echo` and `sessiond.start_at_login`. 26:
/// `[overview]`, `[status_bar]`, `mouse.right_click` and
/// `sessiond.status_command`, and `sessions.on_idle_close` defaults to
/// ask (a snapshot holds defaults too). 27: `parking.restore_replaces`
/// removed. 28: `mouse.program_scroll_steps`, `mouse.touchpad_scroll_speed`
/// and `mouse.scroll_acceleration`.
/// Version 5, 6 and 27 snapshots are migrated (the `v5`, `v6` and `v27`
/// modules: the new keys take their defaults); a version 7 to 26 snapshot
/// is not migrated and is simply not used (the header also names the build,
/// so it only ever served starts of the same build).
pub const SNAPSHOT_VERSION: u32 = 28;

/// Snapshots larger than this are not decoded.
const MAX_SNAPSHOT_BYTES: usize = 4 << 20;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Header {
    snapshot_version: u32,
    schema_version: u32,
    app_version: String,
    fingerprint: u64,
}

impl Header {
    fn current(fingerprint: u64) -> Self {
        Self {
            snapshot_version: SNAPSHOT_VERSION,
            schema_version: SCHEMA_VERSION,
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            fingerprint,
        }
    }
}

/// Encodes `config` with the fingerprint of the sources it was loaded
/// from.
pub fn encode_snapshot(sources_fingerprint: u64, config: &Config) -> Vec<u8> {
    // Serialising these types into a Vec cannot fail (no unsupported
    // types); an empty result would only be ignored by `decode_snapshot`.
    postcard::to_extend(
        &Header::current(sources_fingerprint),
        SNAPSHOT_MAGIC.to_vec(),
    )
    .and_then(|v| postcard::to_extend(config, v))
    .unwrap_or_default()
}

/// Decodes a snapshot; `None` unless it is intact, from this build's
/// schema and snapshot format, for `sources_fingerprint`, and valid.
pub fn decode_snapshot(bytes: &[u8], sources_fingerprint: u64) -> Option<Config> {
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return None;
    }
    let rest = bytes.strip_prefix(&SNAPSHOT_MAGIC)?;
    let (header, rest) = postcard::take_from_bytes::<Header>(rest).ok()?;
    let mut wanted = Header::current(sources_fingerprint);
    let (config, rest) = if header == wanted {
        postcard::take_from_bytes::<Config>(rest).ok()?
    } else {
        // Any other difference than an older snapshot version this build
        // migrates means "no snapshot".
        wanted.snapshot_version = header.snapshot_version;
        if header != wanted {
            return None;
        }
        match header.snapshot_version {
            v27::SNAPSHOT_VERSION => {
                let (old, rest) = postcard::take_from_bytes::<v27::Config>(rest).ok()?;
                (old.into(), rest)
            }
            v6::SNAPSHOT_VERSION => {
                let (old, rest) = postcard::take_from_bytes::<v6::Config>(rest).ok()?;
                (old.into(), rest)
            }
            v5::SNAPSHOT_VERSION => {
                let (old, rest) = postcard::take_from_bytes::<v5::Config>(rest).ok()?;
                (old.into(), rest)
            }
            _ => return None,
        }
    };
    if !rest.is_empty() || crate::validate(&config).is_err() {
        return None;
    }
    Some(config)
}

impl Sources {
    /// A fingerprint of everything the loaded config depends on: each
    /// source file's path, existence, size and modification time, the
    /// overrides, the system appearance, and the state of each theme file
    /// in the user theme directory. Reads file metadata and that one
    /// directory listing only. Stable across runs of the same
    /// build (FNV-1a, not the randomised std hasher).
    pub fn fingerprint(&self) -> u64 {
        let mut h = Fnv::new();
        h.u64(u64::from(SCHEMA_VERSION));
        for (tag, path) in [(1u8, &self.system), (2, &self.user)] {
            h.bytes(&[tag]);
            if let Some(path) = path {
                h.bytes(&[1]);
                file_state(&mut h, path);
            } else {
                h.bytes(&[0]);
            }
        }
        // `local.toml` (Phase 6) counts only once it exists in any form,
        // so a snapshot written before the `Local` layer keeps its
        // fingerprint (and is migrated) while there is no such file.
        if let Some(local) = self.local_file()
            && !matches!(std::fs::symlink_metadata(&local), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            h.bytes(&[3]);
            file_state(&mut h, &local);
        }
        h.u64(self.overrides.len() as u64);
        for o in &self.overrides {
            h.u64(o.len() as u64);
            h.bytes(o.as_bytes());
        }
        // Themes (daily-driver spec 9.2): the appearance, whether the user
        // theme directory exists, and the state of each theme file in it
        // (metadata only; no theme is read or parsed). Which theme is
        // active is decided by the files above, so every candidate counts.
        h.bytes(&[match self.prefers_dark {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        }]);
        let dir_exists = self.theme_dir().as_deref().is_some_and(Path::is_dir);
        h.bytes(&[u8::from(dir_exists)]);
        let themes = if dir_exists {
            self.theme_files()
        } else {
            Vec::new()
        };
        h.u64(themes.len() as u64);
        for t in &themes {
            file_state(&mut h, t);
        }
        h.0
    }
}

/// The snapshot form of version 5 (before Phase 5), decoded and migrated:
/// the new keys take their defaults. Only `Config`, `Colors` and `Profile`
/// changed shape then; every other section is the same type, except those
/// that changed later and have a frozen form of their own (`Mouse25` and
/// the others below). Postcard is not self-describing, so these mirror the
/// version 5 field order exactly.
mod v5 {
    use std::collections::BTreeMap;

    use serde::Deserialize;

    use crate::model as m;
    use crate::{ActionRef, ColorValue};

    pub(super) const SNAPSHOT_VERSION: u32 = 5;

    #[derive(Deserialize)]
    pub(super) struct Config {
        version: u32,
        theme: m::ThemeSetting,
        default_profile: Option<String>,
        profile: BTreeMap<String, Profile>,
        profile_detection: m::ProfileDetection,
        font: m::Font,
        colors: Colors,
        cursor: m::Cursor,
        window: super::Window9,
        shell: m::Shell,
        scrollback: super::Scrollback7,
        clipboard: m::Clipboard,
        mouse: super::Mouse25,
        selection: m::Selection,
        tabs: super::Tabs8,
        splits: m::Splits,
        search: m::Search,
        shell_integration: m::ShellIntegration,
        notifications: m::Notifications,
        links: m::Links,
        instance: m::Instance,
        parking: super::Parking26,
        jobs: m::Jobs,
        plugins: super::Plugins24,
        plugin: BTreeMap<String, crate::plugin::PluginTable>,
        keybinds: BTreeMap<String, ActionRef>,
    }

    #[derive(Deserialize)]
    struct Colors {
        foreground: ColorValue,
        background: ColorValue,
        cursor: Option<ColorValue>,
        cursor_text: Option<ColorValue>,
        selection_background: ColorValue,
        selection_foreground: Option<ColorValue>,
        palette: Vec<ColorValue>,
        bold_is_bright: bool,
        accent: Option<ColorValue>,
        divider: Option<ColorValue>,
        tab_bar_background: Option<ColorValue>,
        tab_active_background: Option<ColorValue>,
        tab_active_foreground: Option<ColorValue>,
        tab_inactive_foreground: Option<ColorValue>,
        search_match_background: Option<ColorValue>,
        search_match_foreground: Option<ColorValue>,
        search_current_background: Option<ColorValue>,
        search_current_foreground: Option<ColorValue>,
    }

    #[derive(Deserialize)]
    struct Profile {
        title: Option<String>,
        hidden: bool,
        program: Option<String>,
        args: Option<Vec<String>>,
        login: Option<bool>,
        working_directory: Option<String>,
        env: Option<BTreeMap<String, String>>,
        term: Option<String>,
        theme: Option<m::ThemeSetting>,
        font_family: Option<Vec<String>>,
        font_size: Option<f32>,
        opacity: Option<f32>,
        cursor_shape: Option<m::CursorShape>,
        scrollback_lines: Option<u32>,
        shell_integration: Option<bool>,
    }

    impl From<Colors> for m::Colors {
        fn from(c: Colors) -> Self {
            Self {
                foreground: c.foreground,
                background: c.background,
                cursor: c.cursor,
                cursor_text: c.cursor_text,
                selection_background: c.selection_background,
                selection_foreground: c.selection_foreground,
                palette: c.palette,
                bold_is_bright: c.bold_is_bright,
                accent: c.accent,
                divider: c.divider,
                tab_bar_background: c.tab_bar_background,
                tab_active_background: c.tab_active_background,
                tab_active_foreground: c.tab_active_foreground,
                tab_inactive_foreground: c.tab_inactive_foreground,
                search_match_background: c.search_match_background,
                search_match_foreground: c.search_match_foreground,
                search_current_background: c.search_current_background,
                search_current_foreground: c.search_current_foreground,
                ..Self::default()
            }
        }
    }

    impl From<Profile> for m::Profile {
        fn from(p: Profile) -> Self {
            Self {
                title: p.title,
                hidden: p.hidden,
                program: p.program,
                args: p.args,
                login: p.login,
                working_directory: p.working_directory,
                env: p.env,
                term: p.term,
                theme: p.theme,
                font_family: p.font_family,
                font_size: p.font_size,
                opacity: p.opacity,
                cursor_shape: p.cursor_shape,
                scrollback_lines: p.scrollback_lines.map(Into::into),
                shell_integration: p.shell_integration,
                persistent: false,
                monitor: m::ProfileMonitor::default(),
            }
        }
    }

    impl From<Config> for m::Config {
        fn from(c: Config) -> Self {
            Self {
                version: c.version,
                theme: c.theme,
                default_profile: c.default_profile,
                profile: c.profile.into_iter().map(|(k, p)| (k, p.into())).collect(),
                profile_detection: c.profile_detection,
                font: c.font,
                colors: c.colors.into(),
                cursor: c.cursor,
                window: c.window.into(),
                shell: c.shell,
                scrollback: c.scrollback.into(),
                clipboard: c.clipboard,
                mouse: c.mouse.into(),
                selection: c.selection,
                tabs: c.tabs.into(),
                splits: c.splits,
                search: c.search,
                shell_integration: c.shell_integration,
                notifications: c.notifications,
                links: c.links,
                instance: c.instance,
                parking: c.parking.into(),
                jobs: c.jobs,
                restore: m::Restore::default(),
                layouts: m::Layouts::default(),
                overview: m::Overview::default(),
                status_bar: m::StatusBar::default(),
                plugins: c.plugins.into(),
                plugin: c.plugin,
                keybinds: c.keybinds,
                session: m::Session::default(),
                sessions: m::Sessions::default(),
                sessiond: m::Sessiond::default(),
                client: m::Client::default(),
                notify: m::Notify::default(),
                relay: m::Relay::default(),
                tmux: m::Tmux::default(),
                broker: m::Broker::default(),
                services: m::Services::default(),
                sync: m::SettingsSync::default(),
                sharing: m::Sharing::default(),
            }
        }
    }
}

/// The snapshot form of version 6 (Phase 5, before the Phase 6 keys),
/// decoded and migrated: the new keys take their defaults. Only `Config`,
/// `Sessiond` (`listen`, and later `control`, two limits and
/// `status_command`), `Notify` (`accept_managed`) and, later, `Mouse`
/// (`right_click`) changed shape. Postcard is not self-describing, so
/// these mirror the version 6 field order exactly.
mod v6 {
    use std::collections::BTreeMap;

    use serde::Deserialize;

    use crate::ActionRef;
    use crate::model as m;
    use crate::remote as r;
    use crate::units::{ByteSize, Duration};

    pub(super) const SNAPSHOT_VERSION: u32 = 6;

    #[derive(Deserialize)]
    pub(super) struct Config {
        version: u32,
        theme: m::ThemeSetting,
        default_profile: Option<String>,
        profile: BTreeMap<String, m::Profile>,
        profile_detection: m::ProfileDetection,
        font: m::Font,
        colors: super::Colors11,
        cursor: m::Cursor,
        window: super::Window9,
        shell: m::Shell,
        scrollback: super::Scrollback7,
        clipboard: m::Clipboard,
        mouse: super::Mouse25,
        selection: m::Selection,
        tabs: super::Tabs8,
        splits: m::Splits,
        search: m::Search,
        shell_integration: m::ShellIntegration,
        notifications: m::Notifications,
        links: m::Links,
        instance: m::Instance,
        parking: super::Parking26,
        jobs: m::Jobs,
        plugins: super::Plugins24,
        plugin: BTreeMap<String, crate::plugin::PluginTable>,
        keybinds: BTreeMap<String, ActionRef>,
        session: m::Session,
        sessiond: Sessiond,
        client: m::Client,
        notify: Notify,
        relay: m::Relay,
        tmux: m::Tmux,
    }

    #[derive(Deserialize)]
    struct Sessiond {
        size_policy: r::SizePolicy,
        exit_when_idle: Duration,
        output_ring: ByteSize,
        persist_scrollback: bool,
        resurrect: r::Resurrect,
        dormant_days: u32,
        default_persistent: bool,
        host_label: String,
        host_tags: Vec<String>,
        plugins: bool,
        limits: super::SessiondLimits15,
    }

    #[derive(Deserialize)]
    struct Notify {
        long_command: Duration,
        default_rules: bool,
        log_text: bool,
        rule: r::RawTables,
        channel: r::RawTables,
        trigger: r::RawTables,
    }

    impl From<Sessiond> for m::Sessiond {
        fn from(s: Sessiond) -> Self {
            Self {
                size_policy: s.size_policy,
                exit_when_idle: s.exit_when_idle,
                output_ring: s.output_ring,
                persist_scrollback: s.persist_scrollback,
                resurrect: s.resurrect,
                dormant_days: s.dormant_days,
                default_persistent: s.default_persistent,
                host_label: s.host_label,
                host_tags: s.host_tags,
                plugins: s.plugins,
                start_at_login: false,
                status_command: BTreeMap::new(),
                limits: s.limits.into(),
                control: m::SessiondControl::default(),
                listen: m::SessiondListen::default(),
            }
        }
    }

    impl From<Notify> for m::Notify {
        fn from(n: Notify) -> Self {
            Self {
                long_command: n.long_command,
                default_rules: n.default_rules,
                log_text: n.log_text,
                accept_managed: true,
                rule: n.rule,
                channel: n.channel,
                trigger: n.trigger,
            }
        }
    }

    impl From<Config> for m::Config {
        fn from(c: Config) -> Self {
            Self {
                version: c.version,
                theme: c.theme,
                default_profile: c.default_profile,
                profile: c.profile,
                profile_detection: c.profile_detection,
                font: c.font,
                colors: c.colors.into(),
                cursor: c.cursor,
                window: c.window.into(),
                shell: c.shell,
                scrollback: c.scrollback.into(),
                clipboard: c.clipboard,
                mouse: c.mouse.into(),
                selection: c.selection,
                tabs: c.tabs.into(),
                splits: c.splits,
                search: c.search,
                shell_integration: c.shell_integration,
                notifications: c.notifications,
                links: c.links,
                instance: c.instance,
                parking: c.parking.into(),
                jobs: c.jobs,
                restore: m::Restore::default(),
                layouts: m::Layouts::default(),
                overview: m::Overview::default(),
                status_bar: m::StatusBar::default(),
                plugins: c.plugins.into(),
                plugin: c.plugin,
                keybinds: c.keybinds,
                session: c.session,
                sessions: m::Sessions::default(),
                sessiond: c.sessiond.into(),
                client: c.client,
                notify: c.notify.into(),
                relay: c.relay,
                tmux: c.tmux,
                broker: m::Broker::default(),
                services: m::Services::default(),
                sync: m::SettingsSync::default(),
                sharing: m::Sharing::default(),
            }
        }
    }
}

/// The snapshot form of version 27 (before the three scrolling keys of
/// `[mouse]`), decoded and migrated: those keys take their defaults. Only
/// `Mouse` changed shape; every other section is today's type. Postcard is
/// not self-describing, so this mirrors the version 27 field order exactly.
mod v27 {
    use std::collections::BTreeMap;

    use serde::Deserialize;

    use crate::ActionRef;
    use crate::model as m;

    pub(super) const SNAPSHOT_VERSION: u32 = 27;

    #[derive(Deserialize)]
    pub(super) struct Config {
        version: u32,
        theme: m::ThemeSetting,
        default_profile: Option<String>,
        profile: BTreeMap<String, m::Profile>,
        profile_detection: m::ProfileDetection,
        font: m::Font,
        colors: m::Colors,
        cursor: m::Cursor,
        window: m::Window,
        shell: m::Shell,
        scrollback: m::Scrollback,
        clipboard: m::Clipboard,
        mouse: super::Mouse27,
        selection: m::Selection,
        tabs: m::Tabs,
        splits: m::Splits,
        search: m::Search,
        shell_integration: m::ShellIntegration,
        notifications: m::Notifications,
        links: m::Links,
        instance: m::Instance,
        parking: m::Parking,
        jobs: m::Jobs,
        restore: m::Restore,
        layouts: m::Layouts,
        overview: m::Overview,
        status_bar: m::StatusBar,
        plugins: m::Plugins,
        plugin: BTreeMap<String, crate::plugin::PluginTable>,
        keybinds: BTreeMap<String, ActionRef>,
        session: m::Session,
        sessions: m::Sessions,
        sessiond: m::Sessiond,
        client: m::Client,
        notify: m::Notify,
        relay: m::Relay,
        tmux: m::Tmux,
        broker: m::Broker,
        services: m::Services,
        sync: m::SettingsSync,
        sharing: m::Sharing,
    }

    impl From<Config> for m::Config {
        fn from(c: Config) -> Self {
            Self {
                version: c.version,
                theme: c.theme,
                default_profile: c.default_profile,
                profile: c.profile,
                profile_detection: c.profile_detection,
                font: c.font,
                colors: c.colors,
                cursor: c.cursor,
                window: c.window,
                shell: c.shell,
                scrollback: c.scrollback,
                clipboard: c.clipboard,
                mouse: c.mouse.into(),
                selection: c.selection,
                tabs: c.tabs,
                splits: c.splits,
                search: c.search,
                shell_integration: c.shell_integration,
                notifications: c.notifications,
                links: c.links,
                instance: c.instance,
                parking: c.parking,
                jobs: c.jobs,
                restore: c.restore,
                layouts: c.layouts,
                overview: c.overview,
                status_bar: c.status_bar,
                plugins: c.plugins,
                plugin: c.plugin,
                keybinds: c.keybinds,
                session: c.session,
                sessions: c.sessions,
                sessiond: c.sessiond,
                client: c.client,
                notify: c.notify,
                relay: c.relay,
                tmux: c.tmux,
                broker: c.broker,
                services: c.services,
                sync: c.sync,
                sharing: c.sharing,
            }
        }
    }
}

/// `[parking]` up to snapshot version 26: with `restore_replaces`, which
/// nothing read and which is gone.
#[derive(Deserialize)]
struct Parking26 {
    preview: bool,
    preview_rows: u16,
    // Read past: its two values, `close_idle` and `park`, as postcard
    // writes them.
    _restore_replaces: RestoreReplaces26,
    notify: bool,
    ctrl_z: bool,
}

/// The values `parking.restore_replaces` had.
#[derive(Deserialize)]
enum RestoreReplaces26 {
    CloseIdle,
    Park,
}

impl From<Parking26> for crate::model::Parking {
    fn from(p: Parking26) -> Self {
        Self {
            preview: p.preview,
            preview_rows: p.preview_rows,
            notify: p.notify,
            ctrl_z: p.ctrl_z,
        }
    }
}

/// `[mouse]` up to snapshot version 25: without `right_click`.
#[derive(Deserialize)]
struct Mouse25 {
    hide_while_typing: bool,
    scroll_lines: u16,
}

impl From<Mouse25> for crate::model::Mouse {
    fn from(m: Mouse25) -> Self {
        Self {
            hide_while_typing: m.hide_while_typing,
            scroll_lines: m.scroll_lines,
            ..Self::default()
        }
    }
}

/// `[mouse]` of snapshot versions 26 and 27: without the three scrolling
/// keys (`program_scroll_steps`, `touchpad_scroll_speed`,
/// `scroll_acceleration`).
#[derive(Deserialize)]
struct Mouse27 {
    hide_while_typing: bool,
    scroll_lines: u16,
    right_click: crate::model::RightClick,
}

impl From<Mouse27> for crate::model::Mouse {
    fn from(m: Mouse27) -> Self {
        Self {
            hide_while_typing: m.hide_while_typing,
            scroll_lines: m.scroll_lines,
            right_click: m.right_click,
            ..Self::default()
        }
    }
}

/// `[scrollback]` up to snapshot version 7: the line count only.
#[derive(Deserialize)]
struct Scrollback7 {
    lines: u32,
}

impl From<Scrollback7> for crate::model::Scrollback {
    fn from(s: Scrollback7) -> Self {
        Self {
            lines: s.lines.into(),
            ..Self::default()
        }
    }
}

/// `[sessiond.limits]` up to snapshot version 15: without
/// `control_per_session` and `control`.
#[derive(Deserialize)]
struct SessiondLimits15 {
    sessions: u32,
    panes_per_session: u32,
    panes: u32,
    tabs_per_session: u32,
    clients_per_session: u32,
    clients: u32,
    pending_connections: u32,
    image_budget: crate::units::ByteSize,
    event_rate: u32,
}

impl From<SessiondLimits15> for crate::model::SessiondLimits {
    fn from(l: SessiondLimits15) -> Self {
        Self {
            sessions: l.sessions,
            panes_per_session: l.panes_per_session,
            panes: l.panes,
            tabs_per_session: l.tabs_per_session,
            clients_per_session: l.clients_per_session,
            clients: l.clients,
            pending_connections: l.pending_connections,
            image_budget: l.image_budget,
            event_rate: l.event_rate,
            ..Self::default()
        }
    }
}

/// `[plugins]` up to snapshot version 24: without `hide_typed_echo`.
#[derive(Deserialize)]
struct Plugins24 {
    enabled: bool,
    allow_untrusted: bool,
    disabled: Vec<String>,
    developer_mode: bool,
    registry_url: String,
    memory_limit_mb: u32,
    call_timeout_ms: u32,
}

impl From<Plugins24> for crate::model::Plugins {
    fn from(p: Plugins24) -> Self {
        Self {
            enabled: p.enabled,
            allow_untrusted: p.allow_untrusted,
            disabled: p.disabled,
            developer_mode: p.developer_mode,
            registry_url: p.registry_url,
            memory_limit_mb: p.memory_limit_mb,
            call_timeout_ms: p.call_timeout_ms,
            ..Self::default()
        }
    }
}

/// `[tabs]` up to snapshot version 8: without `title`.
#[derive(Deserialize)]
struct Tabs8 {
    show: crate::model::TabBarMode,
    new_tab_position: crate::model::NewTabPosition,
    working_directory: crate::model::NewWorkingDirectory,
    confirm_close: crate::model::ConfirmClose,
}

impl From<Tabs8> for crate::model::Tabs {
    fn from(t: Tabs8) -> Self {
        Self {
            show: t.show,
            new_tab_position: t.new_tab_position,
            working_directory: t.working_directory,
            confirm_close: t.confirm_close,
            ..Self::default()
        }
    }
}

/// `[colors]` of snapshot versions 6 to 11: without `minimum_contrast`.
#[derive(Deserialize)]
struct Colors11 {
    foreground: crate::ColorValue,
    background: crate::ColorValue,
    cursor: Option<crate::ColorValue>,
    cursor_text: Option<crate::ColorValue>,
    selection_background: crate::ColorValue,
    selection_foreground: Option<crate::ColorValue>,
    palette: Vec<crate::ColorValue>,
    bold_is_bright: bool,
    accent: Option<crate::ColorValue>,
    divider: Option<crate::ColorValue>,
    tab_bar_background: Option<crate::ColorValue>,
    tab_active_background: Option<crate::ColorValue>,
    tab_active_foreground: Option<crate::ColorValue>,
    tab_inactive_foreground: Option<crate::ColorValue>,
    search_match_background: Option<crate::ColorValue>,
    search_match_foreground: Option<crate::ColorValue>,
    search_current_background: Option<crate::ColorValue>,
    search_current_foreground: Option<crate::ColorValue>,
    letterbox: Option<crate::ColorValue>,
}

impl From<Colors11> for crate::model::Colors {
    fn from(c: Colors11) -> Self {
        Self {
            foreground: c.foreground,
            background: c.background,
            cursor: c.cursor,
            cursor_text: c.cursor_text,
            selection_background: c.selection_background,
            selection_foreground: c.selection_foreground,
            palette: c.palette,
            bold_is_bright: c.bold_is_bright,
            accent: c.accent,
            divider: c.divider,
            tab_bar_background: c.tab_bar_background,
            tab_active_background: c.tab_active_background,
            tab_active_foreground: c.tab_active_foreground,
            tab_inactive_foreground: c.tab_inactive_foreground,
            search_match_background: c.search_match_background,
            search_match_foreground: c.search_match_foreground,
            search_current_background: c.search_current_background,
            search_current_foreground: c.search_current_foreground,
            letterbox: c.letterbox,
            ..Self::default()
        }
    }
}

/// `[window]` up to snapshot version 9: without `style` and `toasts`.
#[derive(Deserialize)]
struct Window9 {
    columns: u16,
    rows: u16,
    padding: u16,
    decorations: crate::model::Decorations,
    opacity: f32,
    blur: bool,
    backdrop: crate::model::Backdrop,
}

impl From<Window9> for crate::model::Window {
    fn from(w: Window9) -> Self {
        Self {
            columns: w.columns,
            rows: w.rows,
            padding: w.padding,
            decorations: w.decorations,
            opacity: w.opacity,
            blur: w.blur,
            backdrop: w.backdrop,
            ..Self::default()
        }
    }
}

fn file_state(h: &mut Fnv, path: &Path) {
    let raw = path.as_os_str().as_encoded_bytes();
    h.u64(raw.len() as u64);
    h.bytes(raw);
    match std::fs::metadata(path) {
        Ok(m) => {
            h.bytes(&[1]);
            h.u64(m.len());
            let mtime = m
                .modified()
                .ok()
                .map(|t| match t.duration_since(UNIX_EPOCH) {
                    Ok(d) => d.as_nanos() as i128,
                    Err(e) => -(e.duration().as_nanos() as i128),
                });
            match mtime {
                Some(ns) => {
                    h.bytes(&[1]);
                    h.bytes(&ns.to_le_bytes());
                }
                None => h.bytes(&[0]),
            }
        }
        Err(e) => {
            h.bytes(&[0]);
            // "Missing" and "unreadable" fingerprint differently.
            h.bytes(&[u8::from(e.kind() == std::io::ErrorKind::NotFound)]);
        }
    }
}

/// 64-bit FNV-1a.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_header(header: &Header, config: &Config) -> Vec<u8> {
        let mut out = SNAPSHOT_MAGIC.to_vec();
        out.extend(postcard::to_allocvec(header).unwrap());
        out.extend(postcard::to_allocvec(config).unwrap());
        out
    }

    #[test]
    fn layout_is_magic_header_config() {
        let c = Config::default();
        assert_eq!(encode_snapshot(9, &c), with_header(&Header::current(9), &c));
    }

    #[test]
    fn other_schema_version_is_ignored() {
        let c = Config::default();
        let mut h = Header::current(5);
        h.schema_version = SCHEMA_VERSION + 1;
        assert_eq!(decode_snapshot(&with_header(&h, &c), 5), None);
        let mut h = Header::current(5);
        h.snapshot_version = SNAPSHOT_VERSION + 1;
        assert_eq!(decode_snapshot(&with_header(&h, &c), 5), None);
        let mut h = Header::current(5);
        h.snapshot_version = 4;
        assert_eq!(decode_snapshot(&with_header(&h, &c), 5), None);
        // Version 7 (before `scrollback.max_memory`) is not migrated.
        let mut h = Header::current(5);
        h.snapshot_version = 7;
        assert_eq!(decode_snapshot(&with_header(&h, &c), 5), None);
        // Nor is version 8 (before `tabs.title`).
        let mut h = Header::current(5);
        h.snapshot_version = 8;
        assert_eq!(decode_snapshot(&with_header(&h, &c), 5), None);
        // A version 9 body behind a version 5 or 6 header is not read as
        // that version (it does not decode exactly).
        let mut h = Header::current(5);
        h.snapshot_version = 5;
        assert_eq!(decode_snapshot(&with_header(&h, &c), 5), None);
        let mut h = Header::current(5);
        h.snapshot_version = 6;
        assert_eq!(decode_snapshot(&with_header(&h, &c), 5), None);
        // Version 5 with another fingerprint or schema is not migrated.
        let mut h = Header::current(6);
        h.snapshot_version = 5;
        assert_eq!(decode_snapshot(&with_header(&h, &c), 5), None);
        let mut h = Header::current(5);
        h.app_version = "0.0.0-other".into();
        assert_eq!(decode_snapshot(&with_header(&h, &c), 5), None);
        assert_eq!(
            decode_snapshot(&with_header(&Header::current(5), &c), 5),
            Some(c)
        );
    }

    #[test]
    fn wrong_magic_is_ignored() {
        let mut b = encode_snapshot(1, &Config::default());
        b[0] ^= 1;
        assert_eq!(decode_snapshot(&b, 1), None);
    }

    #[test]
    fn fnv_known_values() {
        // Published FNV-1a 64 test vectors.
        let mut h = Fnv::new();
        h.bytes(b"");
        assert_eq!(h.0, 0xcbf29ce484222325);
        let mut h = Fnv::new();
        h.bytes(b"a");
        assert_eq!(h.0, 0xaf63dc4c8601ec8c);
        let mut h = Fnv::new();
        h.bytes(b"foobar");
        assert_eq!(h.0, 0x85944171f73967e8);
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut rng = crate::fuzz::Rng(0x5eed);
        let good = encode_snapshot(3, &Config::default());
        for _ in 0..20_000 {
            let len = (rng.next() % 300) as usize;
            let mut b: Vec<u8> = if rng.next().is_multiple_of(2) {
                SNAPSHOT_MAGIC.to_vec()
            } else {
                Vec::new()
            };
            b.extend((0..len).map(|_| rng.next() as u8));
            if let Some(c) = decode_snapshot(&b, 3) {
                assert!(crate::validate(&c).is_ok());
            }
            let mut m = good.clone();
            let i = (rng.next() as usize) % m.len();
            m[i] = rng.next() as u8;
            if let Some(c) = decode_snapshot(&m, 3) {
                assert!(crate::validate(&c).is_ok());
            }
        }
    }
}
