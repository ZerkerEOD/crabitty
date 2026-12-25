//! The value kind and bounds of every schema v1 key, used by the validator.
//! A test checks this table against [`SETTINGS`](crate::SETTINGS) and the
//! generated JSON Schema, so the three cannot drift apart.

use crate::SCHEMA_VERSION;

/// What a key accepts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Kind {
    Bool,
    /// A number (TOML float or integer) in `min..=max`.
    Float {
        min: f64,
        max: f64,
    },
    /// A TOML integer in `min..=max`.
    Int {
        min: i64,
        max: i64,
    },
    /// A string without NUL.
    Str,
    /// An array of strings without NUL.
    StrList,
    /// `#rrggbb`.
    Color,
    /// An array of at most `max_len` colours.
    ColorList {
        max_len: usize,
    },
    /// One of these strings.
    Enum(&'static [&'static str]),
    /// Environment variables: names non-empty without `=` or NUL, values
    /// without NUL.
    EnvMap,
    /// Chord strings to action references
    /// ([`ActionRef`](crate::ActionRef)).
    Keybinds,
    /// `theme`: a name, or a table with `dark` and `light` names.
    Theme,
    /// `profile`: a table of profile tables (daily-driver spec section 8).
    Profiles,
    /// `plugin`: a table of plugin setting tables (plugins spec 9.3).
    PluginTables,
    /// A duration string (`"15s"`) in `min_ms..=max_ms` milliseconds.
    Duration {
        min_ms: u64,
        max_ms: u64,
    },
    /// A size string (`"4MiB"`) in `min..=max` bytes.
    Size {
        min: u64,
        max: u64,
    },
    /// `"auto"`, `true` or `false` (`[client.caps]`).
    Cap,
    /// `client.prefix`: a key chord or `"none"`.
    Prefix,
    /// `sessiond.host_label`.
    HostLabel,
    /// `sessiond.host_tags`.
    HostTags,
    /// `sessiond.control.default_rights`: an array of the rights' names,
    /// each at most once.
    ControlRights,
    /// `session.host`: SSH aliases to host tables.
    Hosts,
    /// `client.prefix_keys`: key chords to client actions.
    PrefixKeys,
    /// An array of tables kept raw (`[[notify.rule]]`), at most
    /// `max_items`.
    RawArray {
        max_items: usize,
    },
    /// `relay.url`.
    RelayUrl,
    /// `tmux.path`.
    Program,
    /// `tmux.adopt`.
    Adopt,
    /// A profile's `monitor` table.
    Monitor,
    /// `sessiond.listen.address`: empty, or an IP address and a port.
    ListenAddress,
    /// `services.sync` and `services.tunnel`: an address without a
    /// credential.
    ServiceUrl,
    /// `scrollback.lines`: an integer from 0 to `u32::MAX`, or
    /// `"unlimited"`.
    LineLimit,
    /// `scrollback.max_memory`: a size string, or `"unlimited"`.
    MemoryLimit,
    /// `tabs.title`: `"auto"`, `"program"` or a template whose fields are
    /// known and whose braces pair up
    /// ([`tab_title_error`](crate::model::tab_title_error)).
    TabTitle,
    /// `sharing.accounts`: an array of account tables
    /// ([`SharedAccount`](crate::sharing::SharedAccount)).
    SharedAccounts,
    /// `status_bar.left`, `center` and `right`: an array of item names
    /// ([`BarItem`](crate::status_bar::BarItem)).
    BarItems,
    /// `status_bar.separator` and the keys of `[status_bar.format]`: a
    /// string checked by [`string_error`](crate::status_bar::string_error).
    BarText,
    /// `status_bar.command`: an array of command tables
    /// ([`BarCommand`](crate::status_bar::BarCommand)).
    BarCommands,
    /// `sessiond.status_command`: command names to tables
    /// ([`StatusCommandDef`](crate::status_bar::StatusCommandDef)).
    StatusCommands,
}

impl Kind {
    /// "a number", "one of ...": for messages.
    pub(crate) fn expected(self) -> String {
        match self {
            Self::Bool => "true or false".into(),
            Self::Float { .. } => "a number".into(),
            Self::Int { .. } => "an integer".into(),
            Self::Str => "a string".into(),
            Self::StrList => "an array of strings".into(),
            Self::Color => "a colour string like \"#1e1e2e\"".into(),
            Self::ColorList { .. } => "an array of colour strings".into(),
            Self::Enum(names) => format!("one of {}", quoted_list(names)),
            Self::EnvMap => "a table of strings".into(),
            Self::Keybinds => "a table of key chords to actions".into(),
            Self::Theme => "a theme name or { dark = \"...\", light = \"...\" }".into(),
            Self::Profiles => "a table of profile tables".into(),
            Self::PluginTables => "a table of plugin setting tables".into(),
            Self::Duration { .. } => "a duration string like \"15s\"".into(),
            Self::Size { .. } => "a size string like \"4MiB\"".into(),
            Self::Cap => "\"auto\", true or false".into(),
            Self::Prefix => "a key chord like \"ctrl+b\", or \"none\"".into(),
            Self::HostLabel | Self::RelayUrl | Self::Program | Self::ServiceUrl => {
                "a string".into()
            }
            Self::ListenAddress => "a string like \"192.168.1.5:7443\"".into(),
            Self::LineLimit => "a number of lines or \"unlimited\"".into(),
            Self::MemoryLimit => "a size like \"128MiB\" or \"unlimited\"".into(),
            Self::TabTitle => "\"auto\", \"program\" or a pattern like \"{program} {dir}\"".into(),
            Self::HostTags | Self::Adopt | Self::ControlRights => "an array of strings".into(),
            Self::Hosts => "a table of SSH host tables".into(),
            Self::PrefixKeys => "a table of keys to actions".into(),
            Self::RawArray { .. } => "an array of tables".into(),
            Self::SharedAccounts => {
                "an array of tables like { user = \"dana\", role = \"read-only\" }".into()
            }
            Self::Monitor => "a table like { activity = true, silence = 300 }".into(),
            Self::BarItems => "an array of status bar items like [\"session\", \"time\"]".into(),
            Self::BarText => "a string".into(),
            Self::BarCommands => {
                "an array of tables like { name = \"w\", argv = [\"date\"] }".into()
            }
            Self::StatusCommands => {
                "a table of command tables like { w = { argv = [\"date\"] } }".into()
            }
        }
    }
}

/// `` `a`, `b` or `c` ``.
pub(crate) fn quoted_list(names: &[&str]) -> String {
    let quoted: Vec<_> = names.iter().map(|n| format!("\"{n}\"")).collect();
    match quoted.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        Some((last, _)) => last.clone(),
        None => String::new(),
    }
}

/// The Phase 2 [`Action`](crate::Action) names, snake_case. Phase 3
/// accepts every [`BUILTIN_ACTION_IDS`](crate::BUILTIN_ACTION_IDS) entry
/// and namespaced ids ([`ActionRef`](crate::ActionRef)).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const ACTIONS: &[&str] = &[
    "none",
    "copy",
    "paste",
    "paste_selection",
    "increase_font_size",
    "decrease_font_size",
    "reset_font_size",
    "scroll_line_up",
    "scroll_line_down",
    "scroll_page_up",
    "scroll_page_down",
    "scroll_to_top",
    "scroll_to_bottom",
];

/// Longest accepted key chord, in bytes.
pub(crate) const MAX_CHORD_BYTES: usize = 128;

/// Palette entries (indexed colours 0..=255).
pub(crate) const MAX_PALETTE: usize = 256;

use Kind::{Bool, Color, ColorList, EnvMap, Float, Int, Keybinds, Str, StrList};

const SEC: u64 = 1000;
const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;

/// `min..=max` seconds.
const fn secs(min: u64, max: u64) -> Kind {
    Kind::Duration {
        min_ms: min * SEC,
        max_ms: max * SEC,
    }
}

/// Every key, in [`SETTINGS`](crate::SETTINGS) order.
pub(crate) const KINDS: &[(&str, Kind)] = &[
    (
        "version",
        Int {
            min: 1,
            max: SCHEMA_VERSION as i64,
        },
    ),
    ("theme", Kind::Theme),
    ("default_profile", Str),
    ("profile", Kind::Profiles),
    ("profile_detection.enabled", Bool),
    ("profile_detection.hidden", StrList),
    ("font.family", StrList),
    (
        "font.size",
        Float {
            min: 4.0,
            max: 200.0,
        },
    ),
    ("font.features", StrList),
    ("font.ligatures", Bool),
    (
        "font.hinting",
        Kind::Enum(&["auto", "none", "light", "full"]),
    ),
    ("font.builtin_box_drawing", Bool),
    ("colors.foreground", Color),
    ("colors.background", Color),
    ("colors.cursor", Color),
    ("colors.cursor_text", Color),
    ("colors.selection_background", Color),
    ("colors.selection_foreground", Color),
    (
        "colors.palette",
        ColorList {
            max_len: MAX_PALETTE,
        },
    ),
    ("colors.bold_is_bright", Bool),
    (
        "colors.minimum_contrast",
        Float {
            min: 1.0,
            max: 21.0,
        },
    ),
    ("colors.accent", Color),
    ("colors.divider", Color),
    ("colors.tab_bar_background", Color),
    ("colors.tab_active_background", Color),
    ("colors.tab_active_foreground", Color),
    ("colors.tab_inactive_foreground", Color),
    ("colors.search_match_background", Color),
    ("colors.search_match_foreground", Color),
    ("colors.search_current_background", Color),
    ("colors.search_current_foreground", Color),
    ("colors.letterbox", Color),
    ("cursor.shape", Kind::Enum(&["block", "bar", "underline"])),
    ("cursor.blink", Bool),
    (
        "cursor.blink_interval_ms",
        Int {
            min: 100,
            max: 5000,
        },
    ),
    ("window.columns", Int { min: 2, max: 4096 }),
    ("window.rows", Int { min: 1, max: 4096 }),
    ("window.padding", Int { min: 0, max: 200 }),
    ("window.decorations", Kind::Enum(&["auto", "none"])),
    (
        "window.opacity",
        Float {
            min: 0.05,
            max: 1.0,
        },
    ),
    ("window.blur", Bool),
    (
        "window.backdrop",
        Kind::Enum(&["auto", "mica", "mica_alt", "acrylic", "none"]),
    ),
    ("window.style", Kind::Enum(&["solid", "glass"])),
    ("window.toasts", Bool),
    (
        "window.option_as_meta",
        Kind::Enum(&["none", "left", "right", "both"]),
    ),
    ("shell.program", Str),
    ("shell.args", StrList),
    ("shell.login", Bool),
    ("shell.working_directory", Str),
    ("shell.env", EnvMap),
    ("shell.term", Str),
    (
        "shell.on_exit",
        Kind::Enum(&["close", "hold", "hold_on_error"]),
    ),
    ("scrollback.lines", Kind::LineLimit),
    ("scrollback.max_memory", Kind::MemoryLimit),
    ("clipboard.osc52_write", Kind::Enum(&["allow", "deny"])),
    (
        "clipboard.osc52_read",
        Kind::Enum(&["ask", "allow", "deny"]),
    ),
    ("clipboard.copy_on_select", Bool),
    ("clipboard.trim_trailing_spaces", Bool),
    ("clipboard.confirm_multiline_paste", Bool),
    ("mouse.hide_while_typing", Bool),
    ("mouse.scroll_lines", Int { min: 1, max: 100 }),
    ("mouse.program_scroll_steps", Int { min: 1, max: 20 }),
    (
        "mouse.touchpad_scroll_speed",
        Float {
            min: 0.1,
            max: 10.0,
        },
    ),
    (
        "mouse.scroll_acceleration",
        Float {
            min: 1.0,
            max: 10.0,
        },
    ),
    ("mouse.right_click", Kind::Enum(&["ask", "menu", "program"])),
    ("selection.word_separators", Str),
    ("tabs.show", Kind::Enum(&["auto", "always", "never"])),
    (
        "tabs.new_tab_position",
        Kind::Enum(&["end", "after_current"]),
    ),
    (
        "tabs.working_directory",
        Kind::Enum(&["inherit", "home", "profile"]),
    ),
    (
        "tabs.confirm_close",
        Kind::Enum(&["running", "always", "never"]),
    ),
    ("tabs.title", Kind::TabTitle),
    ("tabs.status_pills", Kind::Enum(&["icons", "words"])),
    ("splits.divider_width", Int { min: 1, max: 20 }),
    ("splits.inactive_dim", Float { min: 0.0, max: 0.8 }),
    ("splits.focus_follows_mouse", Bool),
    (
        "splits.working_directory",
        Kind::Enum(&["inherit", "home", "profile"]),
    ),
    (
        "search.case",
        Kind::Enum(&["smart", "sensitive", "insensitive"]),
    ),
    ("search.regex", Bool),
    ("search.wrap", Bool),
    (
        "search.max_matches",
        Int {
            min: 1,
            max: 1_000_000,
        },
    ),
    ("shell_integration.enabled", Bool),
    ("notifications.enabled", Bool),
    ("notifications.when", Kind::Enum(&["unfocused", "always"])),
    ("notifications.osc", Bool),
    ("notifications.bell", Bool),
    (
        "notifications.command_finished_seconds",
        Int {
            min: 0,
            max: 86_400,
        },
    ),
    ("links.detect_urls", Bool),
    (
        "links.modifier",
        Kind::Enum(&["ctrl", "shift", "alt", "none"]),
    ),
    ("links.confirm", Kind::Enum(&["non_web", "always", "never"])),
    ("instance.mode", Kind::Enum(&["single", "multiple"])),
    ("instance.open", Kind::Enum(&["window", "tab"])),
    ("parking.preview", Bool),
    ("parking.preview_rows", Int { min: 1, max: 20 }),
    ("parking.notify", Bool),
    ("parking.ctrl_z", Bool),
    ("jobs.enabled", Bool),
    ("jobs.notify", Bool),
    (
        "restore.after_crash",
        Kind::Enum(&["restore", "ask", "off"]),
    ),
    ("restore.after_quit", Kind::Enum(&["restore", "ask", "off"])),
    ("restore.placement", Kind::Enum(&["full", "state", "off"])),
    ("restore.max_windows", Int { min: 1, max: 64 }),
    ("restore.persist_scrollback", Bool),
    ("layouts.offer_project", Bool),
    // The overview and the status bar.
    ("overview.expand", Kind::Enum(&["all", "sessions", "none"])),
    ("overview.enter", Kind::Enum(&["window", "here"])),
    ("status_bar.show", Kind::Enum(&["off", "top", "bottom"])),
    ("status_bar.left", Kind::BarItems),
    ("status_bar.center", Kind::BarItems),
    ("status_bar.right", Kind::BarItems),
    ("status_bar.interval", secs(1, 60)),
    ("status_bar.separator", Kind::BarText),
    ("status_bar.format.time", Kind::BarText),
    ("status_bar.format.date", Kind::BarText),
    ("status_bar.format.cpu", Kind::BarText),
    ("status_bar.format.load", Kind::BarText),
    ("status_bar.format.memory", Kind::BarText),
    ("status_bar.format.disk", Kind::BarText),
    ("status_bar.format.battery", Kind::BarText),
    ("status_bar.format.uptime", Kind::BarText),
    ("status_bar.command", Kind::BarCommands),
    ("plugins.enabled", Bool),
    ("plugins.allow_untrusted", Bool),
    ("plugins.disabled", StrList),
    ("plugins.developer_mode", Bool),
    ("plugins.registry_url", Str),
    ("plugins.memory_limit_mb", Int { min: 8, max: 1024 }),
    (
        "plugins.call_timeout_ms",
        Int {
            min: 50,
            max: 10_000,
        },
    ),
    ("plugins.hide_typed_echo", Bool),
    ("plugin", Kind::PluginTables),
    ("keybinds", Keybinds),
    // Phase 5 (remote-sessions spec section 21; bounds are ours where the
    // spec gives none, hard maxima from section 4.5).
    ("session.lost_after", secs(5, 300)),
    (
        "session.snapshot_history_rows",
        Int {
            min: 0,
            max: 10_000,
        },
    ),
    ("session.subscribe", Kind::Enum(&["all", "visible"])),
    ("session.reattach_banner", Bool),
    ("session.host", Kind::Hosts),
    ("sessions.on_close", Kind::Enum(&["ask", "detach", "close"])),
    (
        "sessions.on_idle_close",
        Kind::Enum(&["end", "keep", "ask"]),
    ),
    (
        "sessiond.size_policy",
        Kind::Enum(&["smallest", "active", "largest"]),
    ),
    ("sessiond.exit_when_idle", secs(0, 86_400)),
    (
        "sessiond.output_ring",
        Kind::Size {
            min: 64 * KIB,
            max: 64 * MIB,
        },
    ),
    ("sessiond.persist_scrollback", Bool),
    (
        "sessiond.resurrect",
        Kind::Enum(&["shells", "ask", "never"]),
    ),
    ("sessiond.dormant_days", Int { min: 0, max: 365 }),
    ("sessiond.default_persistent", Bool),
    ("sessiond.host_label", Kind::HostLabel),
    ("sessiond.host_tags", Kind::HostTags),
    ("sessiond.plugins", Bool),
    ("sessiond.start_at_login", Bool),
    ("sessiond.status_command", Kind::StatusCommands),
    ("sessiond.limits.sessions", Int { min: 1, max: 1024 }),
    (
        "sessiond.limits.panes_per_session",
        Int { min: 1, max: 1024 },
    ),
    ("sessiond.limits.panes", Int { min: 1, max: 4096 }),
    ("sessiond.limits.tabs_per_session", Int { min: 1, max: 512 }),
    (
        "sessiond.limits.clients_per_session",
        Int { min: 1, max: 64 },
    ),
    ("sessiond.limits.clients", Int { min: 1, max: 256 }),
    (
        "sessiond.limits.pending_connections",
        Int { min: 1, max: 64 },
    ),
    (
        "sessiond.limits.image_budget",
        Kind::Size {
            min: 16 * MIB,
            max: 4 * GIB,
        },
    ),
    ("sessiond.limits.event_rate", Int { min: 1, max: 1000 }),
    (
        "sessiond.limits.control_per_session",
        Int { min: 1, max: 32 },
    ),
    ("sessiond.limits.control", Int { min: 1, max: 64 }),
    (
        "sessiond.limits.screen_watch.connections",
        Int { min: 1, max: 16 },
    ),
    (
        "sessiond.limits.screen_watch.panes",
        Int { min: 1, max: 256 },
    ),
    ("sessiond.control.enabled", Bool),
    ("sessiond.control.default_rights", Kind::ControlRights),
    ("sessiond.control.log_text", Bool),
    // Phase 6 (supporter-services spec section 19).
    ("sessiond.listen.enabled", Bool),
    ("sessiond.listen.address", Kind::ListenAddress),
    (
        "sessiond.listen.allow_public_bind",
        Kind::Enum(&["", "i-understand"]),
    ),
    ("client.prefix", Kind::Prefix),
    ("client.status", Kind::Enum(&["top", "bottom", "off"])),
    ("client.direct_bindings", Bool),
    ("client.copy_on_select", Bool),
    ("client.focus_follows_mouse", Bool),
    ("client.bell", Kind::Enum(&["forward", "ignore"])),
    ("client.desktop_notifications", Bool),
    ("client.prefix_keys", Kind::PrefixKeys),
    ("client.caps.truecolor", Kind::Cap),
    ("client.caps.kitty_keyboard", Kind::Cap),
    ("client.caps.kitty_graphics", Kind::Cap),
    ("client.caps.hyperlinks", Kind::Cap),
    ("client.caps.osc52", Kind::Cap),
    ("notify.long_command", secs(0, 86_400)),
    ("notify.default_rules", Bool),
    ("notify.log_text", Bool),
    ("notify.accept_managed", Bool),
    (
        "notify.rule",
        Kind::RawArray {
            max_items: crate::remote::MAX_RULES,
        },
    ),
    (
        "notify.channel",
        Kind::RawArray {
            max_items: crate::remote::MAX_CHANNELS,
        },
    ),
    (
        "notify.trigger",
        Kind::RawArray {
            max_items: crate::remote::MAX_TRIGGERS,
        },
    ),
    ("relay.url", Kind::RelayUrl),
    ("relay.interval", secs(1, 3600)),
    ("relay.deadline", secs(2, 86_400)),
    ("relay.alert_on_clean_stop", Bool),
    ("relay.allow_http_private", Bool),
    ("tmux.path", Kind::Program),
    ("tmux.adopt", Kind::Adopt),
    ("tmux.pause_after", secs(1, 3600)),
    // Phase 6 (supporter-services spec section 19).
    ("broker.enabled", Bool),
    ("broker.allow_plain_private", Bool),
    ("services.sync", Kind::ServiceUrl),
    ("services.tunnel", Kind::ServiceUrl),
    ("sync.enabled", Bool),
    ("sync.interval", secs(60, 86_400)),
    // Session sharing.
    ("sharing.accounts", Kind::SharedAccounts),
];

/// The kind of a leaf key.
pub(crate) fn kind_of(path: &str) -> Option<Kind> {
    KINDS.iter().find(|(p, _)| *p == path).map(|(_, k)| *k)
}

/// Whether `path` is a table that contains keys (`font`, `colors`, ...).
pub(crate) fn is_section(path: &str) -> bool {
    KINDS.iter().any(|(p, _)| {
        p.len() > path.len() && p.starts_with(path) && p.as_bytes()[path.len()] == b'.'
    })
}

/// The `min..=max` of an integer key (for checks on a decoded snapshot).
pub(crate) fn int_range(path: &str) -> (i64, i64) {
    match kind_of(path) {
        Some(Int { min, max }) => (min, max),
        _ => (i64::MIN, i64::MAX),
    }
}

/// The `min..=max` milliseconds of a duration key.
pub(crate) fn duration_range(path: &str) -> (u64, u64) {
    match kind_of(path) {
        Some(Kind::Duration { min_ms, max_ms }) => (min_ms, max_ms),
        _ => (0, u64::MAX),
    }
}

/// The `min..=max` bytes of a size key.
pub(crate) fn size_range(path: &str) -> (u64, u64) {
    match kind_of(path) {
        Some(Kind::Size { min, max }) => (min, max),
        _ => (0, u64::MAX),
    }
}

/// The `min..=max` of a number key.
pub(crate) fn float_range(path: &str) -> (f64, f64) {
    match kind_of(path) {
        Some(Float { min, max }) => (min, max),
        _ => (f64::MIN, f64::MAX),
    }
}

/// Keys this version no longer has, with the keys that took their place,
/// for the warning on an unknown key.
const REPLACED: &[(&str, &str)] = &[(
    "restore.windows",
    "`restore.after_crash` and `restore.after_quit`",
)];

/// The keys that took the place of `path`, a key this version no longer
/// has.
pub(crate) fn replaced_by(path: &str) -> Option<&'static str> {
    REPLACED
        .iter()
        .find(|(old, _)| *old == path)
        .map(|(_, new)| *new)
}

/// The known key closest to `path` (edit distance at most 2), for "did you
/// mean" hints on unknown keys.
pub(crate) fn suggest(path: &str) -> Option<&'static str> {
    if path.len() > 64 {
        return None;
    }
    let sections = KINDS
        .iter()
        .filter_map(|(p, _)| p.split_once('.').map(|(s, _)| s));
    KINDS
        .iter()
        .map(|(p, _)| *p)
        .chain(sections)
        .map(|p| (distance(path, p), p))
        .filter(|(d, _)| *d <= 2)
        .min_by_key(|(d, _)| *d)
        .map(|(_, p)| p)
}

/// Levenshtein distance over chars (both inputs are short).
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != *cb);
            cur[j + 1] = sub.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SETTINGS;
    use serde_json::Value;

    #[test]
    fn kinds_follow_settings() {
        let kinds: Vec<_> = KINDS.iter().map(|(p, _)| *p).collect();
        let settings: Vec<_> = SETTINGS.iter().map(|s| s.path).collect();
        assert_eq!(kinds, settings);
    }

    fn resolve<'a>(root: &'a Value, mut v: &'a Value) -> &'a Value {
        loop {
            if let Some(r) = v.get("$ref").and_then(Value::as_str) {
                v = &root["$defs"][r.trim_start_matches("#/$defs/")];
            } else if let Some(a) = v.get("allOf").and_then(Value::as_array) {
                v = &a[0];
            } else {
                return v;
            }
        }
    }

    /// The schema node of a dotted path.
    fn node<'a>(root: &'a Value, path: &str) -> &'a Value {
        let mut v = root;
        for part in path.split('.') {
            v = resolve(root, &resolve(root, v)["properties"][part]);
        }
        v
    }

    /// String values an enum schema allows, in either schemars style.
    fn enum_values(root: &Value, v: &Value) -> Vec<String> {
        let v = resolve(root, v);
        if let Some(e) = v.get("enum").and_then(Value::as_array) {
            return e
                .iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect();
        }
        let mut out = Vec::new();
        for key in ["oneOf", "anyOf"] {
            for alt in v.get(key).and_then(Value::as_array).into_iter().flatten() {
                let alt = resolve(root, alt);
                if let Some(c) = alt.get("const").and_then(Value::as_str) {
                    out.push(c.to_owned());
                } else {
                    out.extend(enum_values(root, alt));
                }
            }
        }
        out
    }

    #[test]
    fn kinds_match_the_json_schema() {
        let schema = crate::json_schema();
        let root = schema.as_value();
        for (path, kind) in KINDS {
            let n = node(root, path);
            assert!(!n.is_null(), "{path} missing from the schema");
            match kind {
                Int { min, max } => {
                    assert_eq!(n["minimum"].as_i64(), Some(*min), "{path} minimum");
                    assert_eq!(n["maximum"].as_i64(), Some(*max), "{path} maximum");
                }
                Float { min, max } => {
                    assert_eq!(n["minimum"].as_f64(), Some(*min), "{path} minimum");
                    assert_eq!(n["maximum"].as_f64(), Some(*max), "{path} maximum");
                }
                ColorList { max_len } => {
                    assert_eq!(n["maxItems"].as_u64(), Some(*max_len as u64), "{path}");
                }
                Kind::RawArray { max_items } => {
                    assert_eq!(n["maxItems"].as_u64(), Some(*max_items as u64), "{path}");
                }
                Kind::SharedAccounts => {
                    use crate::sharing::{MAX_SHARED_ACCOUNTS, MAX_SHARED_SESSIONS, ShareRole};
                    assert_eq!(
                        n["maxItems"].as_u64(),
                        Some(MAX_SHARED_ACCOUNTS as u64),
                        "{path}"
                    );
                    let entry = resolve(root, &n["items"]);
                    assert_eq!(
                        entry["additionalProperties"].as_bool(),
                        Some(false),
                        "{path}"
                    );
                    assert_eq!(entry["required"][0].as_str(), Some("user"), "{path}");
                    assert_eq!(
                        enum_values(root, &entry["properties"]["role"]),
                        ShareRole::WORDS,
                        "{path}.role"
                    );
                    let sessions = &entry["properties"]["sessions"];
                    assert_eq!(sessions["minItems"].as_u64(), Some(1), "{path}.sessions");
                    assert_eq!(
                        sessions["maxItems"].as_u64(),
                        Some(MAX_SHARED_SESSIONS as u64),
                        "{path}.sessions"
                    );
                }
                Kind::Duration { .. } => {
                    assert_eq!(
                        n["pattern"].as_str(),
                        Some("^[0-9]{1,12}(ms|s|m|h)$"),
                        "{path}"
                    );
                }
                Kind::Size { .. } => {
                    assert_eq!(
                        n["pattern"].as_str(),
                        Some("^[0-9]{1,12}(B|KiB|MiB|GiB)$"),
                        "{path}"
                    );
                }
                Kind::LineLimit => {
                    let alts = n["anyOf"].as_array().expect("anyOf");
                    assert_eq!(alts[0]["minimum"].as_u64(), Some(0), "{path}");
                    assert_eq!(
                        alts[0]["maximum"].as_u64(),
                        Some(u64::from(u32::MAX)),
                        "{path}"
                    );
                    assert_eq!(alts[1]["const"].as_str(), Some("unlimited"), "{path}");
                }
                Kind::MemoryLimit => {
                    let alts = n["anyOf"].as_array().expect("anyOf");
                    assert_eq!(
                        alts[0]["pattern"].as_str(),
                        Some("^[0-9]{1,12}(B|KiB|MiB|GiB)$"),
                        "{path}"
                    );
                    assert_eq!(alts[1]["const"].as_str(), Some("unlimited"), "{path}");
                }
                Kind::Cap => {
                    assert_eq!(enum_values(root, n), ["auto", "true", "false"], "{path}");
                }
                Kind::Enum(names) => {
                    assert_eq!(enum_values(root, n), *names, "{path}");
                }
                Kind::BarItems => {
                    use crate::status_bar::{ITEM_NAMES, MAX_BAR_ITEMS};
                    assert_eq!(n["maxItems"].as_u64(), Some(MAX_BAR_ITEMS as u64), "{path}");
                    let item = resolve(root, &n["items"]);
                    let names: Vec<&str> = item["x-status-bar-items"]
                        .as_array()
                        .expect("x-status-bar-items")
                        .iter()
                        .filter_map(Value::as_str)
                        .collect();
                    assert_eq!(names, ITEM_NAMES, "{path}");
                }
                Kind::BarCommands => {
                    use crate::status_bar::MAX_BAR_COMMANDS;
                    assert_eq!(
                        n["maxItems"].as_u64(),
                        Some(MAX_BAR_COMMANDS as u64),
                        "{path}"
                    );
                    let entry = resolve(root, &n["items"]);
                    assert_eq!(entry["additionalProperties"].as_bool(), Some(false));
                    assert_eq!(entry["required"][0].as_str(), Some("name"), "{path}");
                }
                Kind::StatusCommands => {
                    let entry = resolve(root, &n["additionalProperties"]);
                    assert_eq!(entry["additionalProperties"].as_bool(), Some(false));
                    assert_eq!(entry["required"][0].as_str(), Some("argv"), "{path}");
                }
                Keybinds => {
                    let value = resolve(root, &n["additionalProperties"]);
                    let ids: Vec<&str> = value["x-builtin-actions"]
                        .as_array()
                        .expect("x-builtin-actions")
                        .iter()
                        .filter_map(Value::as_str)
                        .collect();
                    assert_eq!(ids, crate::BUILTIN_ACTION_IDS, "{path}");
                    assert!(value["pattern"].is_string(), "{path} pattern");
                }
                _ => {}
            }
        }
    }

    #[test]
    fn sections_and_suggestions() {
        assert!(is_section("font"));
        assert!(!is_section("font.size"));
        assert!(!is_section("fon"));
        assert!(!is_section("keybinds"));
        assert_eq!(suggest("font.szie"), Some("font.size"));
        assert_eq!(suggest("colours"), Some("colors"));
        assert_eq!(suggest("zzzzzzzz"), None);
        assert_eq!(quoted_list(&["a", "b", "c"]), "\"a\", \"b\" or \"c\"");
    }
}
