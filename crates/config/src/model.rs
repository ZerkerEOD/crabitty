//! Config schema v1: the Rust types are the schema (spec 5.4: "a JSON
//! Schema generated from the Rust types").
//!
//! Rules for every later change (renderer spec section 11.1):
//! - Additive changes (a new key with a default, a new enum value, a new
//!   section) keep `version = 1`.
//! - Removing or renaming a key, or changing its meaning or type, bumps
//!   [`SCHEMA_VERSION`] and ships a migration.
//! - Every key declares an apply scope in [`crate::SETTINGS`]; a test
//!   checks that the table and these types list the same keys.
//!
//! Phase 3 (`docs/specs/daily-driver.md` section 15) extends v1
//! compatibly: `theme`, `default_profile`, `[profile.NAME]`,
//! `[profile_detection]`, `[tabs]`, `[splits]`, `[search]`,
//! `[shell_integration]`, `[notifications]`, `[links]`, `[instance]`,
//! `[selection]`, new `[window]`, `[colors]` and `[clipboard]` keys, and
//! [`ActionRef`] values in `[keybinds]` (every Phase 2 value keeps its
//! meaning). Phase 4 adds `[plugins]`. Phase 5
//! (`docs/specs/remote-sessions.md` section 21) adds `[session]`,
//! `[sessiond]`, `[client]`, `[notify]`, `[relay]` and `[tmux]` (the types
//! live in [`crate::remote`]), `colors.letterbox`, and the profile keys
//! `persistent` and `monitor`. Phase 6 (`docs/specs/supporter-services.md`
//! section 19) adds `[sessiond.listen]`, `[broker]`, `[services]`,
//! `[sync]` (the types live in [`crate::services`]) and
//! `notify.accept_managed`.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use crate::remote::{
    Bell, Client, ClientAction, ClientCaps, Notify, ProfileMonitor, RawTables, Relay, Resurrect,
    Session, SessionHost, Sessiond, SessiondLimits, SizePolicy, StatusPosition, Subscribe, Tmux,
};
pub use crate::services::{Broker, PublicBind, Services, SessiondListen, SettingsSync};
pub use crate::units::{ByteSize, Cap, Duration};
use crate::{ActionRef, ColorValue};

/// The schema version this build reads and writes.
pub const SCHEMA_VERSION: u32 = 1;

/// The whole configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Config {
    /// Schema version of the file. Missing means 1. A file with a larger
    /// version than this build understands is rejected with a diagnostic.
    #[schemars(range(min = 1, max = 1))]
    pub version: u32,
    /// Colour theme: a theme name, or `{ dark = "...", light = "..." }` to
    /// follow the system's light or dark preference. Explicit `[colors]`
    /// keys override the theme. Phase 3.
    pub theme: ThemeSetting,
    /// The profile new tabs and windows use when none is named; unset uses
    /// `[shell]`. Phase 3.
    pub default_profile: Option<String>,
    /// Named profiles: each overrides `[shell]`, `[font]`, `[colors]`,
    /// `[cursor]`, `[scrollback]`, `theme` and shell integration for the
    /// tabs it opens. Phase 3.
    pub profile: BTreeMap<String, Profile>,
    /// Detected shells offered as profiles. Phase 3.
    pub profile_detection: ProfileDetection,
    /// Fonts.
    pub font: Font,
    /// Colours.
    pub colors: Colors,
    /// Cursor.
    pub cursor: Cursor,
    /// Window.
    pub window: Window,
    /// The program started in a new window.
    pub shell: Shell,
    /// Scrollback.
    pub scrollback: Scrollback,
    /// Clipboard and OSC 52.
    pub clipboard: Clipboard,
    /// Mouse.
    pub mouse: Mouse,
    /// Selection. Phase 3.
    pub selection: Selection,
    /// Tabs. Phase 3.
    pub tabs: Tabs,
    /// Splits. Phase 3.
    pub splits: Splits,
    /// Search in scrollback. Phase 3.
    pub search: Search,
    /// Shell integration scripts. Phase 3.
    pub shell_integration: ShellIntegration,
    /// Local desktop notifications. Phase 3.
    pub notifications: Notifications,
    /// Hyperlinks (OSC 8) and detected URLs. Phase 3.
    pub links: Links,
    /// Single-instance mode. Phase 3.
    pub instance: Instance,
    /// Parked panes and their tray (`docs/specs/background-tasks.md`).
    /// Phase 4.
    pub parking: Parking,
    /// The shell jobs list (`docs/specs/background-tasks.md` section 7).
    /// Phase 4.
    pub jobs: Jobs,
    /// Plugins (`docs/specs/plugins.md` section 9.3). Phase 4.
    pub plugins: Plugins,
    /// Each plugin's settings, `[plugin."<plugin id>"]`: the keys its
    /// manifest declares, edited on the plugin's settings page. Tables of
    /// plugins that are not installed are kept. Phase 4.
    pub plugin: BTreeMap<String, crate::plugin::PluginTable>,
    /// Key chords to actions, for example `"ctrl+shift+c" = "copy"` or
    /// `"ctrl+alt+1" = "new_tab:Ubuntu"`. Merged over the built-in defaults;
    /// `"none"` removes a default binding.
    pub keybinds: BTreeMap<String, ActionRef>,
    /// Attaching to sessions: session windows and the in-terminal client.
    /// Phase 5.
    pub session: Session,
    /// The session daemon on this host. Phase 5.
    pub sessiond: Sessiond,
    /// The in-terminal client. Phase 5.
    pub client: Client,
    /// Events and notification rules. Phase 5.
    pub notify: Notify,
    /// The self-hosted relay (alerts when this host goes silent). Phase 5.
    pub relay: Relay,
    /// tmux control mode. Phase 5.
    pub tmux: Tmux,
    /// This daemon's link to a hosted channel. Phase 6.
    pub broker: Broker,
    /// Addresses of the sync and tunnel services (never a credential).
    /// Phase 6.
    pub services: Services,
    /// Encrypted settings sync on this device. Phase 6.
    pub sync: SettingsSync,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            theme: ThemeSetting::default(),
            default_profile: None,
            profile: BTreeMap::new(),
            profile_detection: ProfileDetection::default(),
            font: Font::default(),
            colors: Colors::default(),
            cursor: Cursor::default(),
            window: Window::default(),
            shell: Shell::default(),
            scrollback: Scrollback::default(),
            clipboard: Clipboard::default(),
            mouse: Mouse::default(),
            selection: Selection::default(),
            tabs: Tabs::default(),
            splits: Splits::default(),
            search: Search::default(),
            shell_integration: ShellIntegration::default(),
            notifications: Notifications::default(),
            links: Links::default(),
            instance: Instance::default(),
            parking: Parking::default(),
            jobs: Jobs::default(),
            plugins: Plugins::default(),
            plugin: BTreeMap::new(),
            keybinds: BTreeMap::new(),
            session: Session::default(),
            sessiond: Sessiond::default(),
            client: Client::default(),
            notify: Notify::default(),
            relay: Relay::default(),
            tmux: Tmux::default(),
            broker: Broker::default(),
            services: Services::default(),
            sync: SettingsSync::default(),
        }
    }
}

/// `[font]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Font {
    /// Families in preference order. Empty means the platform's default
    /// monospace face.
    pub family: Vec<String>,
    /// Size in points (1 pt = 96/72 logical pixels). 4..=200.
    #[schemars(range(min = 4.0, max = 200.0))]
    pub size: f32,
    /// Extra OpenType features: `"ss01"`, `"-calt"`, `"cv05=2"`.
    pub features: Vec<String>,
    /// Programming ligatures (`calt`, `liga`).
    pub ligatures: bool,
    /// Outline hinting.
    pub hinting: Hinting,
    /// Draw box-drawing and block characters procedurally.
    pub builtin_box_drawing: bool,
}

impl Default for Font {
    fn default() -> Self {
        Self {
            family: Vec::new(),
            size: 11.0,
            features: Vec::new(),
            ligatures: true,
            hinting: Hinting::Auto,
            builtin_box_drawing: true,
        }
    }
}

/// `font.hinting`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Hinting {
    /// None at scale ≥ 2, light below.
    #[default]
    Auto,
    /// Unhinted.
    None,
    /// Vertical only.
    Light,
    /// The font's instructions.
    Full,
}

/// `[colors]`. Phase 3's `theme` key resolves to these values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Colors {
    /// Default foreground.
    pub foreground: ColorValue,
    /// Default background.
    pub background: ColorValue,
    /// Cursor colour; unset uses the foreground of the cell under it.
    pub cursor: Option<ColorValue>,
    /// Text colour under a block cursor; unset uses the cell background.
    pub cursor_text: Option<ColorValue>,
    /// Selection background.
    pub selection_background: ColorValue,
    /// Selection foreground; unset keeps each cell's colour.
    pub selection_foreground: Option<ColorValue>,
    /// Palette entries 0 upwards (at most 256). Missing entries keep the
    /// xterm defaults.
    #[schemars(length(max = 256))]
    pub palette: Vec<ColorValue>,
    /// Draw bold text in the bright variant of palette colours 0-7.
    pub bold_is_bright: bool,
    /// Accent: active tab marker, focused-pane border, palette selection.
    /// Unset takes the theme's. Phase 3.
    pub accent: Option<ColorValue>,
    /// Split dividers. Unset takes the theme's. Phase 3.
    pub divider: Option<ColorValue>,
    /// Tab strip background. Unset takes the theme's. Phase 3.
    pub tab_bar_background: Option<ColorValue>,
    /// Active tab background. Unset takes the theme's. Phase 3.
    pub tab_active_background: Option<ColorValue>,
    /// Active tab text. Unset takes the theme's. Phase 3.
    pub tab_active_foreground: Option<ColorValue>,
    /// Inactive tab text. Unset takes the theme's. Phase 3.
    pub tab_inactive_foreground: Option<ColorValue>,
    /// Search match background. Unset takes the theme's. Phase 3.
    pub search_match_background: Option<ColorValue>,
    /// Search match text. Unset keeps each cell's colour. Phase 3.
    pub search_match_foreground: Option<ColorValue>,
    /// Current search match background. Unset takes the theme's. Phase 3.
    pub search_current_background: Option<ColorValue>,
    /// Current search match text. Unset keeps each cell's colour. Phase 3.
    pub search_current_foreground: Option<ColorValue>,
    /// Area of a session window beyond the session's size. Unset: the
    /// background mixed 8 % towards the foreground. Phase 5.
    pub letterbox: Option<ColorValue>,
}

/// The default colours are the default theme, `hermit-crimson`, as the
/// loader resolves it (daily-driver spec 9.3; ADR 0001), so that
/// `Config::default()` equals loading no file. A test in
/// `tests/theme_resolution.rs` keeps the two in step.
impl Default for Colors {
    fn default() -> Self {
        let c = ColorValue::new;
        Self {
            foreground: c(0xed, 0xed, 0xed),
            background: c(0x00, 0x00, 0x00),
            cursor: Some(c(0xe5, 0x24, 0x3b)),
            cursor_text: Some(c(0x00, 0x00, 0x00)),
            selection_background: c(0x7a, 0x00, 0x12),
            selection_foreground: Some(c(0xed, 0xed, 0xed)),
            palette: vec![
                c(0x1c, 0x1c, 0x1c),
                c(0xd7, 0x26, 0x3d),
                c(0x5f, 0xaf, 0x5f),
                c(0xd7, 0xaf, 0x5f),
                c(0x5f, 0x87, 0xd7),
                c(0xaf, 0x5f, 0x87),
                c(0x5f, 0xaf, 0xaf),
                c(0xa3, 0xa3, 0xa3),
                c(0x4a, 0x4a, 0x4a),
                c(0xff, 0x4d, 0x5e),
                c(0x87, 0xd7, 0x87),
                c(0xf0, 0xd5, 0x8c),
                c(0x87, 0xaf, 0xff),
                c(0xd7, 0x87, 0xaf),
                c(0x87, 0xd7, 0xd7),
                c(0xed, 0xed, 0xed),
            ],
            bold_is_bright: false,
            accent: Some(c(0xb3, 0x00, 0x1b)),
            divider: Some(c(0x22, 0x22, 0x22)),
            tab_bar_background: Some(c(0x0a, 0x0a, 0x0a)),
            tab_active_background: Some(c(0x18, 0x18, 0x18)),
            tab_active_foreground: Some(c(0xed, 0xed, 0xed)),
            tab_inactive_foreground: Some(c(0xa3, 0xa3, 0xa3)),
            search_match_background: Some(c(0x7a, 0x00, 0x12)),
            search_match_foreground: Some(c(0xed, 0xed, 0xed)),
            search_current_background: Some(c(0xe5, 0x24, 0x3b)),
            search_current_foreground: Some(c(0x00, 0x00, 0x00)),
            letterbox: None,
        }
    }
}

/// `[cursor]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Cursor {
    /// The shape used until the program chooses one with DECSCUSR 1-6
    /// (and again after DECSCUSR 0 or a full reset).
    pub shape: CursorShape,
    /// The cursor blinks unless the program chose a steady shape; false
    /// never blinks, whatever the program asks.
    pub blink: bool,
    /// Half period of the blink, in milliseconds. 100..=5000.
    #[schemars(range(min = 100, max = 5000))]
    pub blink_interval_ms: u32,
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            shape: CursorShape::Block,
            blink: true,
            blink_interval_ms: 600,
        }
    }
}

/// `cursor.shape`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CursorShape {
    /// Block.
    #[default]
    Block,
    /// Vertical bar.
    Bar,
    /// Underline.
    Underline,
}

/// `[window]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Window {
    /// Initial columns. 2..=4096.
    #[schemars(range(min = 2, max = 4096))]
    pub columns: u16,
    /// Initial rows. 1..=4096.
    #[schemars(range(min = 1, max = 4096))]
    pub rows: u16,
    /// Padding around the grid in logical pixels. 0..=200.
    #[schemars(range(min = 0, max = 200))]
    pub padding: u16,
    /// Window decorations.
    pub decorations: Decorations,
    /// Opacity of the default background, 0.05..=1. Text and coloured
    /// cells stay opaque. Phase 3.
    #[schemars(range(min = 0.05, max = 1.0))]
    pub opacity: f32,
    /// Ask the compositor to blur what is behind a translucent window
    /// (Wayland `ext-background-effect` through GTK; Windows Acrylic).
    /// Phase 3.
    pub blur: bool,
    /// Windows 11 system backdrop behind the caption and translucent
    /// areas. Ignored elsewhere. Phase 3.
    pub backdrop: Backdrop,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            columns: 80,
            rows: 24,
            padding: 2,
            decorations: Decorations::Auto,
            opacity: 1.0,
            blur: false,
            backdrop: Backdrop::Auto,
        }
    }
}

/// `window.decorations`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Decorations {
    /// Linux: server-side when the compositor offers them, else our
    /// renderer-drawn caption (ADR 0126; Phase 2 used GTK's header bar).
    /// Windows: our drawn caption (ADR 0110).
    #[default]
    Auto,
    /// No title bar or frame (tiling users, spec 5.3).
    None,
}

/// `[shell]`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Shell {
    /// Program; unset uses `$SHELL` then `/bin/sh` on Unix, and `pwsh.exe`,
    /// `powershell.exe`, then `%COMSPEC%` on Windows.
    pub program: Option<String>,
    /// Arguments.
    pub args: Vec<String>,
    /// Unix: start as a login shell (`argv[0]` prefixed with `-`).
    pub login: bool,
    /// Working directory; unset uses the home directory.
    pub working_directory: Option<String>,
    /// Extra environment variables for the child.
    pub env: BTreeMap<String, String>,
    /// `TERM` for the child; unset uses our own terminfo name (`hermitty_brand::TERM_NAME`) when that terminfo
    /// entry is installed where the child can find it, else
    /// `xterm-256color` (spec 5.5; daily-driver spec section 14.1).
    pub term: Option<String>,
    /// What happens when the program exits.
    pub on_exit: OnExit,
}

/// `shell.on_exit`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OnExit {
    /// Close the window.
    #[default]
    Close,
    /// Keep the window with a status line until a key is pressed.
    Hold,
    /// Close on exit code 0, hold otherwise.
    HoldOnError,
}

/// `[scrollback]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Scrollback {
    /// Lines kept per terminal. 0..=1000000 (vt-core's hard cap).
    #[schemars(range(min = 0, max = 1_000_000))]
    pub lines: u32,
}

impl Default for Scrollback {
    fn default() -> Self {
        Self { lines: 10_000 }
    }
}

/// `[clipboard]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Clipboard {
    /// OSC 52 writes from programs (spec 5.5: allowed by default).
    pub osc52_write: Osc52Write,
    /// OSC 52 reads from programs (spec 5.5, 7: prompt by default).
    pub osc52_read: Osc52Read,
    /// Copy to the clipboard when a selection ends. The primary selection
    /// (Linux) is always set.
    pub copy_on_select: bool,
    /// Strip trailing spaces from copied lines.
    pub trim_trailing_spaces: bool,
    /// Ask before pasting text with a line break while the program has not
    /// enabled bracketed paste. Phase 3.
    pub confirm_multiline_paste: bool,
}

impl Default for Clipboard {
    fn default() -> Self {
        Self {
            osc52_write: Osc52Write::Allow,
            osc52_read: Osc52Read::Ask,
            copy_on_select: false,
            trim_trailing_spaces: true,
            confirm_multiline_paste: true,
        }
    }
}

/// `clipboard.osc52_write`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Osc52Write {
    /// Programs may set the clipboard.
    #[default]
    Allow,
    /// Ignored.
    Deny,
}

/// `clipboard.osc52_read`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Osc52Read {
    /// A native prompt per request.
    #[default]
    Ask,
    /// Answered without asking.
    Allow,
    /// Refused silently.
    Deny,
}

/// `[mouse]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Mouse {
    /// Hide the pointer while typing.
    pub hide_while_typing: bool,
    /// Lines scrolled per wheel notch. 1..=100.
    #[schemars(range(min = 1, max = 100))]
    pub scroll_lines: u16,
}

impl Default for Mouse {
    fn default() -> Self {
        Self {
            hide_while_typing: true,
            scroll_lines: 3,
        }
    }
}

/// The Phase 2 key actions. Phase 3 names actions by [`ActionRef`]; this
/// enum stays as the typed form of the Phase 2 ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Remove the binding.
    None,
    /// Copy the selection to the clipboard.
    Copy,
    /// Paste from the clipboard.
    Paste,
    /// Paste the primary selection (Linux).
    PasteSelection,
    /// Font size +1 pt (this window).
    IncreaseFontSize,
    /// Font size -1 pt.
    DecreaseFontSize,
    /// Back to `font.size`.
    ResetFontSize,
    /// Scroll up one line.
    ScrollLineUp,
    /// Scroll down one line.
    ScrollLineDown,
    /// Scroll up one page.
    ScrollPageUp,
    /// Scroll down one page.
    ScrollPageDown,
    /// Scroll to the oldest line.
    ScrollToTop,
    /// Scroll to the active area.
    ScrollToBottom,
}

impl Action {
    /// Every Phase 2 action, in declaration order.
    pub const ALL: [Action; 13] = [
        Action::None,
        Action::Copy,
        Action::Paste,
        Action::PasteSelection,
        Action::IncreaseFontSize,
        Action::DecreaseFontSize,
        Action::ResetFontSize,
        Action::ScrollLineUp,
        Action::ScrollLineDown,
        Action::ScrollPageUp,
        Action::ScrollPageDown,
        Action::ScrollToTop,
        Action::ScrollToBottom,
    ];

    /// The id written in `[keybinds]`.
    pub const fn id(self) -> &'static str {
        match self {
            Action::None => "none",
            Action::Copy => "copy",
            Action::Paste => "paste",
            Action::PasteSelection => "paste_selection",
            Action::IncreaseFontSize => "increase_font_size",
            Action::DecreaseFontSize => "decrease_font_size",
            Action::ResetFontSize => "reset_font_size",
            Action::ScrollLineUp => "scroll_line_up",
            Action::ScrollLineDown => "scroll_line_down",
            Action::ScrollPageUp => "scroll_page_up",
            Action::ScrollPageDown => "scroll_page_down",
            Action::ScrollToTop => "scroll_to_top",
            Action::ScrollToBottom => "scroll_to_bottom",
        }
    }

    /// The action with this id.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.id() == id)
    }
}

// ------------------------------------------------------------- Phase 3

/// `theme`: one name, or a pair that follows the system preference.
///
/// In TOML (human-readable formats) it is untagged: a string or a table.
/// The startup snapshot uses postcard, which cannot drive an untagged enum,
/// so non-human-readable formats get the externally tagged form.
#[derive(Clone, Debug, PartialEq, Eq, JsonSchema)]
#[schemars(untagged)]
pub enum ThemeSetting {
    /// One theme, for example `"hermit-crimson"`.
    Name(String),
    /// Follow the system: `{ dark = "hermit-crimson", light = "sand-dollar" }`.
    FollowSystem {
        /// Used when the system prefers dark, or says nothing.
        dark: String,
        /// Used when the system prefers light.
        light: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum ThemeUntagged {
    Name(String),
    FollowSystem { dark: String, light: String },
}

#[derive(Serialize, Deserialize)]
enum ThemeTagged {
    Name(String),
    FollowSystem { dark: String, light: String },
}

impl Serialize for ThemeSetting {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let (name, pair) = match self {
            Self::Name(n) => (Some(n.clone()), None),
            Self::FollowSystem { dark, light } => (None, Some((dark.clone(), light.clone()))),
        };
        match (s.is_human_readable(), name, pair) {
            (true, Some(n), _) => ThemeUntagged::Name(n).serialize(s),
            (true, None, Some((dark, light))) => {
                ThemeUntagged::FollowSystem { dark, light }.serialize(s)
            }
            (false, Some(n), _) => ThemeTagged::Name(n).serialize(s),
            (false, None, Some((dark, light))) => {
                ThemeTagged::FollowSystem { dark, light }.serialize(s)
            }
            (_, None, None) => unreachable!("ThemeSetting has two variants"),
        }
    }
}

impl<'de> Deserialize<'de> for ThemeSetting {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(if d.is_human_readable() {
            match ThemeUntagged::deserialize(d)? {
                ThemeUntagged::Name(n) => Self::Name(n),
                ThemeUntagged::FollowSystem { dark, light } => Self::FollowSystem { dark, light },
            }
        } else {
            match ThemeTagged::deserialize(d)? {
                ThemeTagged::Name(n) => Self::Name(n),
                ThemeTagged::FollowSystem { dark, light } => Self::FollowSystem { dark, light },
            }
        })
    }
}

/// The default theme (ADR 0001: crimson on black).
pub const DEFAULT_THEME: &str = "hermit-crimson";

impl Default for ThemeSetting {
    fn default() -> Self {
        Self::Name(DEFAULT_THEME.to_owned())
    }
}

/// `[profile.NAME]`: overrides applied, as one more config layer, to the
/// tabs and windows the profile opens (spec 5.4 "profile" layer;
/// daily-driver spec section 8). Every field is optional and flat, so a
/// profile changes exactly the keys it sets and nothing falls back to a
/// default ([`crate::profile::resolve`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Profile {
    /// Shown in menus and the palette; unset uses the table name.
    pub title: Option<String>,
    /// Not shown in menus or the palette (still usable by name).
    pub hidden: bool,
    /// `shell.program`.
    pub program: Option<String>,
    /// `shell.args`.
    pub args: Option<Vec<String>>,
    /// `shell.login`.
    pub login: Option<bool>,
    /// `shell.working_directory`.
    pub working_directory: Option<String>,
    /// Added to `shell.env` (a profile cannot remove a variable).
    pub env: Option<BTreeMap<String, String>>,
    /// `shell.term`.
    pub term: Option<String>,
    /// `theme`.
    pub theme: Option<ThemeSetting>,
    /// `font.family`.
    pub font_family: Option<Vec<String>>,
    /// `font.size`, 4..=200.
    #[schemars(range(min = 4.0, max = 200.0))]
    pub font_size: Option<f32>,
    /// `window.opacity`, 0.05..=1.
    #[schemars(range(min = 0.05, max = 1.0))]
    pub opacity: Option<f32>,
    /// `cursor.shape`.
    pub cursor_shape: Option<CursorShape>,
    /// `scrollback.lines`, 0..=1000000.
    #[schemars(range(min = 0, max = 1_000_000))]
    pub scrollback_lines: Option<u32>,
    /// `shell_integration.enabled`.
    pub shell_integration: Option<bool>,
    /// New windows of this profile are sessions of the local daemon, which
    /// survive the application closing. Phase 5.
    pub persistent: bool,
    /// Activity and silence monitoring for the panes this profile opens,
    /// `{ activity = true, silence = 300 }`. Phase 5.
    pub monitor: ProfileMonitor,
}

/// `[profile_detection]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ProfileDetection {
    /// Offer detected shells (Linux: `/etc/shells` and the login shell;
    /// Windows: PowerShell 7, Windows PowerShell, cmd, Git Bash, WSL
    /// distributions) as profiles.
    pub enabled: bool,
    /// Detected profile ids to leave out, for example `["auto:cmd"]`.
    pub hidden: Vec<String>,
}

impl Default for ProfileDetection {
    fn default() -> Self {
        Self {
            enabled: true,
            hidden: Vec::new(),
        }
    }
}

/// `window.backdrop` (Windows 11 22H2 and later).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Backdrop {
    /// Mica Alt where available (ADR 0110), Acrylic when `window.blur` is
    /// set, otherwise opaque.
    #[default]
    Auto,
    /// Mica.
    Mica,
    /// Mica Alt.
    MicaAlt,
    /// Acrylic.
    Acrylic,
    /// No system backdrop.
    None,
}

/// `[selection]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Selection {
    /// Characters that end a word for double-click selection, besides
    /// white space.
    pub word_separators: String,
}

/// Default `selection.word_separators`.
pub const DEFAULT_WORD_SEPARATORS: &str = "'\"`()[]{}<>|;,";

impl Default for Selection {
    fn default() -> Self {
        Self {
            word_separators: DEFAULT_WORD_SEPARATORS.to_owned(),
        }
    }
}

/// `tabs.show`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TabBarMode {
    /// When the window has two or more tabs (always where the strip is the
    /// title bar: Windows, and Linux with our drawn caption).
    #[default]
    Auto,
    /// Always.
    Always,
    /// Never (tabs are switched with keys and the palette).
    Never,
}

/// Where a new tab goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NewTabPosition {
    /// After the last tab.
    #[default]
    End,
    /// After the current tab.
    AfterCurrent,
}

/// The working directory of a new tab or split.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NewWorkingDirectory {
    /// The focused pane's directory (OSC 7 from the local host; on Linux the
    /// shell's own directory as a fallback), else as `profile`.
    #[default]
    Inherit,
    /// The home directory.
    Home,
    /// The profile's `shell.working_directory`, else home.
    Profile,
}

/// When closing asks first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmClose {
    /// When a program other than the shell is running (Unix: the PTY's
    /// foreground process group is not the shell's; Windows: more than the
    /// shell is attached to the pseudoconsole).
    #[default]
    Running,
    /// Always.
    Always,
    /// Never.
    Never,
}

/// `[tabs]`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Tabs {
    /// When the tab strip is shown.
    pub show: TabBarMode,
    /// Where new tabs go.
    pub new_tab_position: NewTabPosition,
    /// Working directory of a new tab.
    pub working_directory: NewWorkingDirectory,
    /// When closing a tab, pane or window asks first.
    pub confirm_close: ConfirmClose,
}

/// `[splits]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Splits {
    /// Divider width in logical pixels, 1..=20.
    #[schemars(range(min = 1, max = 20))]
    pub divider_width: u16,
    /// Dim inactive panes by this much, 0..=0.8 (0 = off).
    #[schemars(range(min = 0.0, max = 0.8))]
    pub inactive_dim: f32,
    /// Focus the pane under the pointer.
    pub focus_follows_mouse: bool,
    /// Working directory of a new split.
    pub working_directory: NewWorkingDirectory,
}

impl Default for Splits {
    fn default() -> Self {
        Self {
            divider_width: 1,
            inactive_dim: 0.0,
            focus_follows_mouse: false,
            working_directory: NewWorkingDirectory::Inherit,
        }
    }
}

/// `parking.restore_replaces`: what happens to the focused pane when a
/// parked pane is restored into its place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RestoreReplaces {
    /// Close it when it is an idle shell at a prompt, else park it.
    #[default]
    CloseIdle,
    /// Always park it (the two panes swap places).
    Park,
}

/// `[parking]`: parked panes and the tray.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Parking {
    /// Show a live preview of each parked pane's last lines in the tray.
    pub preview: bool,
    /// Lines of preview per parked pane, 1..=20.
    #[schemars(range(min = 1, max = 20))]
    pub preview_rows: u16,
    /// What restoring into the focused pane's place does with that pane:
    /// "close_idle" closes it when it is an idle shell, else parks it;
    /// "park" always parks it.
    pub restore_replaces: RestoreReplaces,
    /// Notify when a parked task finishes or its program ends.
    pub notify: bool,
    /// Ctrl+Z on a running command parks the pane instead of suspending
    /// the program (needs shell integration; full-screen programs always
    /// get the key; a second Ctrl+Z within a second suspends as usual).
    pub ctrl_z: bool,
}

impl Default for Parking {
    fn default() -> Self {
        Self {
            preview: true,
            preview_rows: 3,
            restore_replaces: RestoreReplaces::CloseIdle,
            notify: true,
            ctrl_z: false,
        }
    }
}

/// `[jobs]`: the shell jobs list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Jobs {
    /// Let the shell integration report the shell's job table (bash, zsh,
    /// fish) for the jobs indicator and the foreground/background actions.
    pub enabled: bool,
    /// Notify when a background job finishes while another command runs,
    /// the pane is not focused or the window is unfocused.
    pub notify: bool,
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            enabled: true,
            notify: true,
        }
    }
}

/// `search.case`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchCase {
    /// Case-insensitive unless the query has an upper-case letter.
    #[default]
    Smart,
    /// Exact case.
    Sensitive,
    /// Ignore case.
    Insensitive,
}

/// `[search]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Search {
    /// Case rule.
    pub case: SearchCase,
    /// Treat the query as a regular expression (per logical line).
    pub regex: bool,
    /// Wrap around at the oldest and newest match.
    pub wrap: bool,
    /// Stop counting after this many matches, 1..=1000000.
    #[schemars(range(min = 1, max = 1_000_000))]
    pub max_matches: u32,
}

impl Default for Search {
    fn default() -> Self {
        Self {
            case: SearchCase::Smart,
            regex: false,
            wrap: true,
            max_matches: 100_000,
        }
    }
}

/// `[shell_integration]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ShellIntegration {
    /// Inject our scripts into bash, zsh, fish, PowerShell and nushell (and
    /// set prompt marks for cmd) when the program is one of them, without
    /// editing the user's files.
    pub enabled: bool,
}

impl Default for ShellIntegration {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// `notifications.when`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotifyWhen {
    /// Only for panes the user is not looking at (window unfocused, or the
    /// pane's tab not selected).
    #[default]
    Unfocused,
    /// Always.
    Always,
}

/// `[notifications]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Notifications {
    /// Show local desktop notifications at all.
    pub enabled: bool,
    /// When.
    pub when: NotifyWhen,
    /// Programs may notify with OSC 9, OSC 99 and OSC 777.
    pub osc: bool,
    /// A bell in a pane the user is not looking at notifies.
    pub bell: bool,
    /// Notify when a command that ran at least this many seconds finishes
    /// (needs shell integration), 0..=86400; 0 turns it off.
    #[schemars(range(min = 0, max = 86_400))]
    pub command_finished_seconds: u32,
}

impl Default for Notifications {
    fn default() -> Self {
        Self {
            enabled: true,
            when: NotifyWhen::Unfocused,
            osc: true,
            bell: false,
            command_finished_seconds: 10,
        }
    }
}

/// `links.modifier`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LinkModifier {
    /// Ctrl+click opens.
    #[default]
    Ctrl,
    /// Shift+click opens.
    Shift,
    /// Alt+click opens.
    Alt,
    /// A plain click opens (not while the program tracks the mouse).
    None,
}

/// `links.confirm`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LinkConfirm {
    /// `http` and `https` open directly; everything else asks; a link
    /// whose visible text names a different host always asks.
    #[default]
    NonWeb,
    /// Always ask.
    Always,
    /// Never ask (the mismatched-host rule still applies).
    Never,
}

/// `[links]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Links {
    /// Also treat URLs in plain text as links.
    pub detect_urls: bool,
    /// Modifier for opening a link with the mouse.
    pub modifier: LinkModifier,
    /// When opening asks first.
    pub confirm: LinkConfirm,
}

impl Default for Links {
    fn default() -> Self {
        Self {
            detect_urls: true,
            modifier: LinkModifier::Ctrl,
            confirm: LinkConfirm::NonWeb,
        }
    }
}

/// `instance.mode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InstanceMode {
    /// A second launch opens its window in the running process.
    #[default]
    Single,
    /// Every launch is its own process.
    Multiple,
}

/// `instance.open`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InstanceOpen {
    /// A new window.
    #[default]
    Window,
    /// A new tab in the most recently focused window.
    Tab,
}

/// `[instance]`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Instance {
    /// Single-instance mode.
    pub mode: InstanceMode,
    /// What a second launch opens.
    pub open: InstanceOpen,
}

/// `[plugins]` (`docs/specs/plugins.md` section 9.3). Every key is live:
/// enabling, disabling and the trust switch apply at once; the limits apply
/// the next time a plugin activates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Plugins {
    /// Load plugins at all. `false` runs no plugin code, bundled ones
    /// included; their contributions disappear.
    pub enabled: bool,
    /// Allow plugins without an endorsed signature ("untrusted": unsigned
    /// or signed by a key the project has not endorsed). `false` blocks
    /// installing them and disables installed ones.
    pub allow_untrusted: bool,
    /// Ids of installed plugins that are switched off.
    pub disabled: Vec<String>,
    /// Developer mode: load unpacked plugins from directories added with
    /// `+plugin dev`, and reload them when their files change.
    pub developer_mode: bool,
    /// Base URL of the plugin registry (`https://...`). Empty: no registry,
    /// and no network request is ever made for plugins.
    pub registry_url: String,
    /// Memory limit per plugin, in MiB.
    #[schemars(range(min = 8, max = 1024))]
    pub memory_limit_mb: u32,
    /// Longest a plugin may run for one call before it is stopped, in
    /// milliseconds.
    #[schemars(range(min = 50, max = 10000))]
    pub call_timeout_ms: u32,
}

impl Default for Plugins {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_untrusted: true,
            disabled: Vec::new(),
            developer_mode: false,
            registry_url: String::new(),
            memory_limit_mb: 64,
            call_timeout_ms: 1000,
        }
    }
}
