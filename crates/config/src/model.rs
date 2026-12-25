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
//! `notify.accept_managed`. Window restore adds `[restore]`. Session
//! sharing adds `[sharing]` (the types live in [`crate::sharing`]). A
//! project's layout file adds `[layouts]`. The overview adds `[overview]`,
//! the status bar `[status_bar]` (the types live in
//! [`crate::status_bar`]) and `sessiond.status_command`, and the mouse
//! `mouse.right_click`.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use crate::remote::{
    Bell, Client, ClientAction, ClientCaps, ControlRight, Notify, ProfileMonitor, RawTables, Relay,
    Resurrect, ScreenWatchLimits, Session, SessionHost, Sessiond, SessiondControl, SessiondLimits,
    SizePolicy, StatusPosition, Subscribe, Tmux,
};
pub use crate::services::{Broker, PublicBind, Services, SessiondListen, SettingsSync};
pub use crate::sharing::{ShareRole, SharedAccount, Sharing};
pub use crate::status_bar::{
    BarCommand, BarFormats, BarItem, BarShow, CommandPlace, StatusBar, StatusCommandDef,
};
pub use crate::units::{ByteSize, Cap, Duration, LineLimit, MemoryLimit};
use crate::{ActionRef, ColorValue};

/// The schema version this build reads and writes.
pub const SCHEMA_VERSION: u32 = 1;

/// The whole configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Config {
    /// The version of the config file format. A file without it is read as
    /// version 1; a file from a newer version of the application is refused
    /// with an explanation.
    #[schemars(range(min = 1, max = 1))]
    pub version: u32,
    /// The colour theme. To follow the system's light or dark mode, name a
    /// dark and a light theme in the config file. Colours you set one by
    /// one override the theme's.
    pub theme: ThemeSetting,
    /// The profile new tabs and windows use when you do not choose one.
    /// When not set, the shell settings on this page are used.
    pub default_profile: Option<String>,
    /// Named sets of shell, font, colour, cursor and scrollback settings
    /// that you can open new tabs with.
    pub profile: BTreeMap<String, Profile>,
    /// Detected shells offered as profiles.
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
    /// Selection.
    pub selection: Selection,
    /// Tabs.
    pub tabs: Tabs,
    /// Splits.
    pub splits: Splits,
    /// Search in scrollback.
    pub search: Search,
    /// Shell integration scripts.
    pub shell_integration: ShellIntegration,
    /// Local desktop notifications.
    pub notifications: Notifications,
    /// Hyperlinks (OSC 8) and detected URLs.
    pub links: Links,
    /// Single-instance mode.
    pub instance: Instance,
    /// Parked panes and their tray (`docs/specs/background-tasks.md`).
    pub parking: Parking,
    /// The shell jobs list (`docs/specs/background-tasks.md` section 7).
    pub jobs: Jobs,
    /// Bringing back the windows of the last run.
    pub restore: Restore,
    /// Layout files of projects.
    pub layouts: Layouts,
    /// The overview of windows, sessions, tabs and panes.
    pub overview: Overview,
    /// The status bar of the window and the items of the terminal
    /// client's status line.
    pub status_bar: StatusBar,
    /// Plugins (`docs/specs/plugins.md` section 9.3).
    pub plugins: Plugins,
    /// Each plugin's settings, `[plugin."<plugin id>"]`: the keys its
    /// manifest declares, edited on the plugin's settings page. Tables of
    /// plugins that are not installed are kept.
    pub plugin: BTreeMap<String, crate::plugin::PluginTable>,
    /// Key combinations and the actions they run, such as "ctrl+shift+c" =
    /// "copy". Your entries add to or replace the built-in ones; "none"
    /// removes one.
    pub keybinds: BTreeMap<String, ActionRef>,
    /// Attaching to sessions: session windows and the in-terminal client.
    pub session: Session,
    /// What closing a window does with its programs.
    pub sessions: Sessions,
    /// The session daemon on this host.
    pub sessiond: Sessiond,
    /// The in-terminal client.
    pub client: Client,
    /// Events and notification rules.
    pub notify: Notify,
    /// The self-hosted relay (alerts when this host goes silent).
    pub relay: Relay,
    /// tmux control mode.
    pub tmux: Tmux,
    /// This daemon's link to a hosted channel.
    pub broker: Broker,
    /// Addresses of the sync and tunnel services (never a credential).
    pub services: Services,
    /// Encrypted settings sync on this device.
    pub sync: SettingsSync,
    /// Other accounts of this machine that may attach to your sessions.
    pub sharing: Sharing,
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
            restore: Restore::default(),
            layouts: Layouts::default(),
            overview: Overview::default(),
            status_bar: StatusBar::default(),
            plugins: Plugins::default(),
            plugin: BTreeMap::new(),
            keybinds: BTreeMap::new(),
            session: Session::default(),
            sessions: Sessions::default(),
            sessiond: Sessiond::default(),
            client: Client::default(),
            notify: Notify::default(),
            relay: Relay::default(),
            tmux: Tmux::default(),
            broker: Broker::default(),
            services: Services::default(),
            sync: SettingsSync::default(),
            sharing: Sharing::default(),
        }
    }
}

/// `[font]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Font {
    /// Fonts to use, in order of preference. When empty, the system's
    /// monospace font is used.
    pub family: Vec<String>,
    /// Text size in points, from 4 to 200.
    #[schemars(range(min = 4.0, max = 200.0))]
    pub size: f32,
    /// Extra OpenType features to turn on or off, such as "ss01" for a
    /// stylistic set, "-calt" to turn off contextual alternates, or
    /// "cv05=2".
    pub features: Vec<String>,
    /// Join character sequences such as -> and >= into single symbols when
    /// the font provides them.
    pub ligatures: bool,
    /// How letter outlines are fitted to screen pixels. Automatic uses
    /// light hinting on standard screens and none on high-resolution
    /// screens.
    pub hinting: Hinting,
    /// Draw line and block characters, such as borders and progress bars,
    /// with built-in shapes that join without gaps, instead of taking them
    /// from the font.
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
    /// Colour of ordinary text.
    pub foreground: ColorValue,
    /// Colour behind ordinary text.
    pub background: ColorValue,
    /// Colour of the cursor. When not set, it takes the colour of the text
    /// under it.
    pub cursor: Option<ColorValue>,
    /// Colour of the character under a block cursor. When not set, it takes
    /// the background colour.
    pub cursor_text: Option<ColorValue>,
    /// Background of selected text.
    pub selection_background: ColorValue,
    /// Colour of selected text. When not set, selected text keeps its own
    /// colour.
    pub selection_foreground: Option<ColorValue>,
    /// The numbered colours programs choose from, starting at colour 0, up
    /// to 256. Colours you leave out keep their standard values.
    #[schemars(length(max = 256))]
    pub palette: Vec<ColorValue>,
    /// Show bold text in the bright version of the first eight palette
    /// colours, as many older programs expect.
    pub bold_is_bright: bool,
    /// Lightens or darkens text that a program draws too close to its
    /// background. 1 leaves every colour as the program asked.
    // A contrast ratio as WCAG 2 defines it, from 1 (no difference) to 21
    // (black on white).
    #[schemars(range(min = 1.0, max = 21.0))]
    pub minimum_contrast: f32,
    /// Colour of the active tab marker, the focused pane's border and the
    /// highlighted entry in the command palette. When not set, the theme's
    /// colour is used.
    pub accent: Option<ColorValue>,
    /// Colour of the lines between split panes. When not set, the theme's
    /// colour is used.
    pub divider: Option<ColorValue>,
    /// Background of the tab bar. When not set, the theme's colour is used.
    pub tab_bar_background: Option<ColorValue>,
    /// Background of the selected tab. When not set, the theme's colour is
    /// used.
    pub tab_active_background: Option<ColorValue>,
    /// Text colour of the selected tab. When not set, the theme's colour is
    /// used.
    pub tab_active_foreground: Option<ColorValue>,
    /// Text colour of the other tabs. When not set, the theme's colour is
    /// used.
    pub tab_inactive_foreground: Option<ColorValue>,
    /// Background of text that matches a search. When not set, the theme's
    /// colour is used.
    pub search_match_background: Option<ColorValue>,
    /// Colour of text that matches a search. When not set, matched text
    /// keeps its own colour.
    pub search_match_foreground: Option<ColorValue>,
    /// Background of the search match you are on. When not set, the theme's
    /// colour is used.
    pub search_current_background: Option<ColorValue>,
    /// Colour of the search match you are on. When not set, it keeps its
    /// own colour.
    pub search_current_foreground: Option<ColorValue>,
    /// Colour of the part of a window that a session does not fill, which
    /// happens when a smaller screen shows the same session. When not set,
    /// a shade between the background and text colours is used.
    pub letterbox: Option<ColorValue>,
}

/// The default of `colors.minimum_contrast`: the ratio WCAG asks of body
/// text, so that text a program draws dark on a dark background reads
/// without effort, also behind a see-through window.
pub const DEFAULT_MINIMUM_CONTRAST: f32 = 4.5;

/// The default colours are the default theme, `crab-crimson`, as the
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
                c(0x5a, 0x5a, 0x5a),
                c(0xff, 0x4d, 0x5e),
                c(0x87, 0xd7, 0x87),
                c(0xf0, 0xd5, 0x8c),
                c(0x87, 0xaf, 0xff),
                c(0xd7, 0x87, 0xaf),
                c(0x87, 0xd7, 0xd7),
                c(0xed, 0xed, 0xed),
            ],
            bold_is_bright: false,
            minimum_contrast: DEFAULT_MINIMUM_CONTRAST,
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
    /// The cursor's shape until a program asks for another.
    pub shape: CursorShape,
    /// Let the cursor blink unless a program asks for a steady one. When
    /// off, the cursor never blinks, whatever a program asks.
    pub blink: bool,
    /// How long the cursor stays on, and then off, when it blinks, in
    /// milliseconds, from 100 to 5000.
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
    /// Width of a new window in characters, from 2 to 4096.
    #[schemars(range(min = 2, max = 4096))]
    pub columns: u16,
    /// Height of a new window in lines, from 1 to 4096.
    #[schemars(range(min = 1, max = 4096))]
    pub rows: u16,
    /// Space between the window's edge and the text, in pixels before
    /// display scaling, from 0 to 200.
    #[schemars(range(min = 0, max = 200))]
    pub padding: u16,
    /// Show the window's title bar and frame. Hiding them suits tiling
    /// window managers.
    pub decorations: Decorations,
    /// How opaque the window's background is, from 0.05 (almost clear) to 1
    /// (opaque). Text and coloured areas stay opaque.
    #[schemars(range(min = 0.05, max = 1.0))]
    pub opacity: f32,
    /// Blur what shows through a see-through background. On Linux this
    /// needs a compositor that supports it.
    pub blur: bool,
    /// The Windows 11 material behind the title bar and see-through areas.
    /// Automatic uses Mica Alt, or Acrylic when blur is on. Has no effect
    /// on other systems.
    pub backdrop: Backdrop,
    /// How the window is drawn. Glass shows what is behind the window
    /// through the background, the tab bar and the panels. It needs a
    /// compositor that blurs what is behind a window to look right.
    pub style: WindowStyle,
    /// A short note in the window when something like a copy has happened.
    pub toasts: bool,
    /// Which Option keys send Escape before the key (Meta), as Alt does
    /// on other systems, instead of typing the other characters of the
    /// keyboard layout. macOS only.
    pub option_as_meta: OptionAsMeta,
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
            style: WindowStyle::Solid,
            toasts: true,
            option_as_meta: OptionAsMeta::None,
        }
    }
}

/// `window.style`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WindowStyle {
    /// An opaque window. Only the background opacity makes it see-through.
    #[default]
    Solid,
    /// A see-through window with translucent bars and panels.
    Glass,
}

/// `window.option_as_meta` (macOS).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OptionAsMeta {
    /// Neither: Option types the other characters of the layout.
    #[default]
    None,
    /// The left Option key.
    Left,
    /// The right Option key.
    Right,
    /// Both Option keys.
    Both,
}

impl OptionAsMeta {
    /// Whether the left (`right` false) or right Option key sends Meta.
    #[must_use]
    pub fn applies(self, right: bool) -> bool {
        match self {
            Self::None => false,
            Self::Left => !right,
            Self::Right => right,
            Self::Both => true,
        }
    }
}

/// `window.decorations`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Decorations {
    /// A title bar and frame: the system's where it offers them,
    /// otherwise the terminal's own.
    // Linux: server-side when the compositor offers them, else the
    // renderer-drawn caption (ADR 0126). Windows: the drawn caption (ADR
    // 0110).
    #[default]
    Auto,
    /// No title bar or frame, for tiling window managers.
    // Spec 5.3.
    None,
}

/// `[shell]`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Shell {
    /// The program new terminals run. When not set: on Linux the SHELL
    /// environment variable, then /bin/sh; on Windows PowerShell 7, then
    /// Windows PowerShell, then Command Prompt.
    pub program: Option<String>,
    /// Arguments passed to the shell program.
    pub args: Vec<String>,
    /// Start the shell as a login shell, so it reads your login files.
    /// Linux only.
    pub login: bool,
    /// The directory new terminals start in. When not set, your home
    /// directory.
    pub working_directory: Option<String>,
    /// Extra environment variables for programs started in new terminals.
    pub env: BTreeMap<String, String>,
    /// The TERM environment variable programs see. When not set, the
    /// terminal's own name is used if its terminfo entry is installed,
    /// otherwise xterm-256color.
    // `crabitty_brand::TERM_NAME` when its terminfo entry is installed where
    // the child can find it (spec 5.5; daily-driver spec 14.1).
    pub term: Option<String>,
    /// What happens to a terminal when its program ends. Keeping it open
    /// shows how the program ended until you press a key.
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
    /// How many lines each terminal keeps for scrolling back: a number, or
    /// "unlimited". History is kept in memory; when it reaches this limit
    /// or the memory limit, whichever comes first, the oldest lines are
    /// removed. Default 10,000.
    // The engine's row limit (`Limits::scrollback_rows`), fixed when a
    // terminal is created; any `u32` is honoured, `u32::MAX` is none.
    pub lines: LineLimit,
    /// How much memory each terminal may use for its history, such as
    /// "128MiB" or "2GiB", or "unlimited". When history reaches this limit
    /// or the line limit, whichever comes first, the oldest lines are
    /// removed. Default 128 MiB.
    // The engine's byte limit (`Limits::scrollback_max_bytes`), fixed when
    // a terminal is created; `u64::MAX` is none.
    pub max_memory: MemoryLimit,
}

impl Default for Scrollback {
    fn default() -> Self {
        Self {
            lines: LineLimit::lines(10_000),
            max_memory: MemoryLimit::size(ByteSize::mib(128)),
        }
    }
}

/// `[clipboard]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Clipboard {
    /// Whether programs in the terminal, including programs on other
    /// computers over SSH, may put text on your clipboard.
    pub osc52_write: Osc52Write,
    /// Whether programs in the terminal may read your clipboard. Copied
    /// text can include passwords, so the default is to ask each time.
    pub osc52_read: Osc52Read,
    /// Copy text to the clipboard as soon as you finish selecting it. On
    /// Linux the primary selection is always set.
    pub copy_on_select: bool,
    /// Remove spaces from the end of each copied line.
    pub trim_trailing_spaces: bool,
    /// Ask before pasting text that contains a line break into a program
    /// that would run each line at once.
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
    /// Hide the mouse pointer while you type.
    pub hide_while_typing: bool,
    /// How many lines one step of the mouse wheel scrolls, from 1 to 100.
    #[schemars(range(min = 1, max = 100))]
    pub scroll_lines: u16,
    /// How many wheel steps a program that uses the mouse, such as an
    /// editor, receives for one step of the mouse wheel, from 1 to 20.
    /// Every such program then scrolls that many times farther.
    #[schemars(range(min = 1, max = 20))]
    pub program_scroll_steps: u16,
    /// Multiplies how far a touchpad scrolls, from 0.1 to 10. At 1 the text
    /// follows your fingers; at 2 it moves twice as far.
    #[schemars(range(min = 0.1, max = 10.0))]
    pub touchpad_scroll_speed: f32,
    /// Makes the mouse wheel scroll farther when you turn it quickly, from 1
    /// to 10: the most one wheel step is multiplied by. 1 turns it off. A
    /// touchpad is not changed.
    #[schemars(range(min = 1.0, max = 10.0))]
    pub scroll_acceleration: f32,
    /// What a right-click does while a program in the pane uses the mouse,
    /// as editors and coding assistants do. "ask" opens the menu and asks
    /// once which you want, then keeps your answer here; "menu" always
    /// opens the menu; "program" passes the click to the program. Holding
    /// Shift while you right-click does the other one. Where no program
    /// uses the mouse, a right-click always opens the menu.
    pub right_click: RightClick,
}

impl Default for Mouse {
    fn default() -> Self {
        Self {
            hide_while_typing: true,
            scroll_lines: 3,
            program_scroll_steps: 1,
            touchpad_scroll_speed: 1.0,
            scroll_acceleration: 1.0,
            right_click: RightClick::Ask,
        }
    }
}

/// `mouse.right_click`: what a right-click does while a program in the
/// pane uses the mouse.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RightClick {
    /// Open the menu and ask once which to keep.
    #[default]
    Ask,
    /// Open the menu.
    Menu,
    /// Pass the click to the program.
    Program,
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
    /// One theme, for example `"crab-crimson"`.
    Name(String),
    /// Follow the system: `{ dark = "crab-crimson", light = "sand-dollar" }`.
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
pub const DEFAULT_THEME: &str = "crab-crimson";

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
    /// `scrollback.lines`: a number, or "unlimited".
    pub scrollback_lines: Option<LineLimit>,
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
    /// List the shells found on this computer as profiles: on Linux those
    /// in /etc/shells and your login shell; on Windows PowerShell, Command
    /// Prompt, Git Bash and WSL distributions.
    pub enabled: bool,
    /// Found shells to leave out of that list, by profile id, such as
    /// "auto:cmd".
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
    /// Mica Alt where available, Acrylic when blur is on, otherwise
    /// opaque.
    // ADR 0110.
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
    /// Characters that end a word when you double-click to select, in
    /// addition to spaces.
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Tabs {
    /// When the tab bar is shown. Where the tab bar is also the title bar,
    /// as on Windows, it is always shown. Without it, switch tabs with keys
    /// or the command palette.
    pub show: TabBarMode,
    /// Where a new tab is placed.
    pub new_tab_position: NewTabPosition,
    /// The directory a new tab starts in. When the current pane's directory
    /// is not known, the profile's start directory is used.
    pub working_directory: NewWorkingDirectory,
    /// When to ask before closing a tab, pane or window. A program counts
    /// as running when something other than the shell is running in it.
    pub confirm_close: ConfirmClose,
    /// What each tab shows as its title. "auto" shows the program that is
    /// running and the folder it is in, such as "vim · notes", unless the
    /// program's own title says more. "program" shows exactly the title
    /// the program sets. Anything else is a pattern that can use {title}
    /// (the program's own title), {program}, {shell}, {dir} (the folder),
    /// {cwd} (the full path) and {host}, such as "{program} in {dir}". A
    /// tab you renamed keeps its name.
    // Read by `window::title::TitleMode::parse` in the core crate: "" also
    // means auto, a template is anything with a `{`, and other text means
    // auto. Checked by `tab_title_error`.
    pub title: String,
    /// What the status pills in the tab bar show: "icons" shows a small
    /// picture while all is well and a few words when something needs you,
    /// and "words" shows each picture with its full words.
    // Read by the core crate's window at each frame (`chrome_model`) and by
    // the window's status bar row; the in-terminal client always shows
    // words.
    pub status_pills: StatusPills,
}

impl Default for Tabs {
    fn default() -> Self {
        Self {
            show: TabBarMode::default(),
            new_tab_position: NewTabPosition::default(),
            working_directory: NewWorkingDirectory::default(),
            confirm_close: ConfirmClose::default(),
            title: DEFAULT_TAB_TITLE.to_owned(),
            status_pills: StatusPills::default(),
        }
    }
}

/// `tabs.status_pills`: what the status pills in the tab bar show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StatusPills {
    /// A small picture while all is well, and a few words when something
    /// needs you.
    #[default]
    Icons,
    /// Each picture with its full words.
    Words,
}

/// `sessions.on_close`: what closing a window does with its programs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OnClose {
    /// Ask: detach, close, close all or cancel. A session window always
    /// asks; an ordinary window asks when something runs.
    #[default]
    Ask,
    /// Keep the programs running in a session, without asking.
    Detach,
    /// End the programs, without asking.
    Close,
}

/// `sessions.on_idle_close`: what closing a window does with a session that
/// the window got only because new windows are kept running, when nothing
/// runs in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OnIdleClose {
    /// End the session, as closing an ordinary window ends its shells.
    End,
    /// Keep the session running in the background.
    Keep,
    /// Ask: detach, close, close all or cancel.
    #[default]
    Ask,
}

/// `[sessions]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Sessions {
    /// What happens to a window's programs when you close the window.
    /// "ask" asks each time you close a session window: Detach keeps its
    /// session running so that you can attach to it again, Close ends it,
    /// and Close all ends every session and window after a second
    /// question. An ordinary window asks only when a program or a parked
    /// task runs; otherwise it closes and its shells end. "detach" and
    /// "close" are the answers kept by "Do not ask again": either one then
    /// applies to every close of a session window, whether something runs
    /// or not, without asking. An ordinary window where nothing runs
    /// closes and its shells end. Where an ordinary window cannot be
    /// handed to the session daemon, closing it ends its programs.
    /// Closing a tab or a pane is not affected.
    pub on_close: OnClose,
    /// What closing a window does with its session when nothing runs in
    /// it and the window is a session only because new windows are kept
    /// running ("Keep new windows running"). "ask" asks, as closing any
    /// session window does; "end" ends the session without asking, as
    /// closing an ordinary window ends its shells; "keep" leaves it
    /// running in the background. This applies only while "When a window
    /// closes" asks: an answer kept there applies to every close. A
    /// session you named, renamed, detached yourself or attached to by
    /// name, and a session another window or program is attached to, is
    /// never ended this way: closing the window only leaves it.
    pub on_idle_close: OnIdleClose,
}

/// The default `tabs.title`.
pub const DEFAULT_TAB_TITLE: &str = "auto";

/// The fields a `tabs.title` template can use, without their braces.
pub const TAB_TITLE_FIELDS: &[&str] = &["title", "program", "shell", "dir", "cwd", "host"];

/// Why `title` is not a usable `tabs.title`: a `{` without its `}` (or
/// with another `{` before it), a `}` without its `{`, or a field that is
/// not one of [`TAB_TITLE_FIELDS`]. `None` for `"auto"`, `"program"`,
/// text without braces and a well-formed template.
pub fn tab_title_error(title: &str) -> Option<String> {
    const UNOPENED: &str = "a \"}\" has no \"{\" before it";
    const UNCLOSED: &str = "a \"{\" is not closed with \"}\"";
    let mut rest = title;
    loop {
        match (rest.find('{'), rest.find('}')) {
            (None, None) => return None,
            (None, Some(_)) => return Some(UNOPENED.into()),
            (Some(o), Some(c)) if c < o => return Some(UNOPENED.into()),
            (Some(_), None) => return Some(UNCLOSED.into()),
            (Some(o), Some(c)) => {
                let name = &rest[o + 1..c];
                if name.contains('{') {
                    return Some(UNCLOSED.into());
                }
                if !TAB_TITLE_FIELDS.contains(&name) {
                    let shown: String = name.chars().take(32).collect();
                    let known: Vec<String> = TAB_TITLE_FIELDS
                        .iter()
                        .map(|f| format!("{{{f}}}"))
                        .collect();
                    return Some(format!(
                        "{{{shown}}} is not a field; the fields are {}",
                        known.join(", ")
                    ));
                }
                rest = &rest[c + 1..];
            }
        }
    }
}

/// `[splits]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Splits {
    /// Width of the line between split panes, in pixels before display
    /// scaling, from 1 to 20.
    #[schemars(range(min = 1, max = 20))]
    pub divider_width: u16,
    /// How much to darken panes that do not have focus, from 0 (not at all)
    /// to 0.8.
    #[schemars(range(min = 0.0, max = 0.8))]
    pub inactive_dim: f32,
    /// Give the focus to the pane under the pointer when the pointer moves.
    /// After the focus moved by a key or a command, the pane under a pointer
    /// that did not move does not take it back.
    pub focus_follows_mouse: bool,
    /// The directory a new split pane starts in. When the current pane's
    /// directory is not known, the profile's start directory is used.
    pub working_directory: NewWorkingDirectory,
}

impl Default for Splits {
    fn default() -> Self {
        Self {
            divider_width: 1,
            inactive_dim: 0.0,
            focus_follows_mouse: true,
            working_directory: NewWorkingDirectory::Inherit,
        }
    }
}

/// `[parking]`: parked panes and the tray.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Parking {
    /// Show the last lines of each parked pane in the tray, updated as
    /// output arrives. Parked panes keep running out of view.
    pub preview: bool,
    /// How many lines each preview in the tray shows, from 1 to 20.
    #[schemars(range(min = 1, max = 20))]
    pub preview_rows: u16,
    /// Notify when a command in a parked pane finishes or its program ends.
    pub notify: bool,
    /// Ctrl+Z while a command runs parks the pane: the command keeps
    /// running in the tray, and the other panes of the tab take its space
    /// (a fresh shell when it was the only one). A second Ctrl+Z within a
    /// second brings it back and gives the program its usual suspend.
    /// Full-screen programs always get Ctrl+Z. Needs shell integration.
    pub ctrl_z: bool,
}

impl Default for Parking {
    fn default() -> Self {
        Self {
            preview: true,
            preview_rows: 3,
            notify: true,
            ctrl_z: true,
        }
    }
}

/// `[jobs]`: the shell jobs list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Jobs {
    /// Let shell integration report background jobs in bash, zsh and fish,
    /// for the jobs indicator and the actions that move a job to the
    /// foreground or background.
    pub enabled: bool,
    /// Notify when a background job finishes while another command runs, or
    /// while its pane or window does not have focus.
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

/// `[restore]`: bringing back the windows that were open when the program
/// last closed. Its keys describe this machine's desktop and are
/// never synced ([`crate::placement::HOST_ONLY`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Restore {
    /// What happens at the next start to the windows that were open when
    /// the program ended without being quit: after a crash, a kill, a
    /// logout, a restart of the computer or a power cut.
    pub after_crash: RestoreWhen,
    /// What happens at the next start to the windows that were open when
    /// you chose Quit; closing the last window yourself keeps nothing.
    pub after_quit: RestoreWhen,
    /// How much of a window's place is put back: its workspace, monitor,
    /// position and size, only its size and state, or nothing.
    pub placement: RestorePlacement,
    /// Bring back at most this many windows at one start, from 1 to 64.
    #[schemars(range(min = 1, max = 64))]
    pub max_windows: u32,
    /// Keep the text of plain windows on disk so that a restored window
    /// shows it above the new prompt. The text of your terminals, which can
    /// include passwords and keys shown on screen, is written to disk
    /// unencrypted, readable by your account only. Session windows use
    /// "Save scrollback to disk" instead.
    pub persist_scrollback: bool,
}

impl Default for Restore {
    fn default() -> Self {
        Self {
            after_crash: RestoreWhen::Restore,
            after_quit: RestoreWhen::Ask,
            placement: RestorePlacement::default(),
            max_windows: 16,
            persist_scrollback: false,
        }
    }
}

/// `[layouts]`: layout files of projects.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Layouts {
    /// When a new window opens inside a project that has its own layout
    /// file, or a shell in a window changes into one, offer to open it;
    /// nothing in the file runs before you choose Open.
    pub offer_project: bool,
}

impl Default for Layouts {
    fn default() -> Self {
        Self {
            offer_project: true,
        }
    }
}

/// `[overview]`: the overview of windows, sessions, tabs and panes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Overview {
    /// Which rows of the overview are open when it opens: "all" opens
    /// every session and tab to show their panes; "sessions" opens each
    /// session to show its tabs; "none" shows each session closed. Rows
    /// you open or close stay that way while the program runs.
    pub expand: OverviewExpand,
    /// What Enter does on a session, tab or pane of the overview: "window"
    /// goes to the window where it is open, or opens a window for it;
    /// "here" brings it into the window you opened the overview from.
    /// Shift and Enter does the other one.
    pub enter: OverviewEnter,
}

/// `overview.expand`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OverviewExpand {
    /// Every session and tab open.
    #[default]
    All,
    /// Sessions open to show their tabs; tabs closed.
    Sessions,
    /// Every session closed.
    None,
}

/// `overview.enter`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OverviewEnter {
    /// Go to the window where it is open, or open a window for it.
    #[default]
    Window,
    /// Bring it into the current window.
    Here,
}

/// `restore.after_crash` and `restore.after_quit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RestoreWhen {
    /// Bring the windows back at a plain start; a start that names a
    /// window of its own asks instead.
    Restore,
    /// Offer to bring the windows back after the first window is shown.
    Ask,
    /// Bring nothing back. With both keys off no record of open windows
    /// is kept.
    Off,
}

/// `restore.placement`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RestorePlacement {
    /// Workspace, monitor, position and size, where the desktop allows it.
    #[default]
    Full,
    /// Size, maximized and full screen only.
    State,
    /// The default size, wherever the desktop puts the window.
    Off,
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
    /// Whether searches tell upper and lower case apart.
    pub case: SearchCase,
    /// Treat the search text as a regular expression. A line that wraps on
    /// screen counts as one line.
    pub regex: bool,
    /// After the last match, continue from the first, and the other way
    /// round.
    pub wrap: bool,
    /// Stop counting matches after this many, from 1 to 1,000,000. Each
    /// match found uses a little memory.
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
    /// Load the terminal's helper scripts into bash, zsh, fish, PowerShell
    /// and nushell, and mark prompts in Command Prompt, without changing
    /// your own files. Notifications for long commands, parking with Ctrl+Z
    /// and the jobs list need it.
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
    /// Show desktop notifications. When off, none are shown, whatever the
    /// other notification settings say.
    pub enabled: bool,
    /// Whether to notify about every pane, or only about panes you are not
    /// looking at: in another tab, or in a window without focus.
    pub when: NotifyWhen,
    /// Let programs show desktop notifications through the terminal, with
    /// the OSC 9, 99 and 777 escape sequences.
    pub osc: bool,
    /// Notify when a pane you are not looking at rings the bell.
    pub bell: bool,
    /// Notify when a command that ran for at least this many seconds
    /// finishes, from 0 to 86400. 0 turns this off. Needs shell
    /// integration.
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
    /// Make web addresses in plain text clickable, as well as links that
    /// programs mark.
    pub detect_urls: bool,
    /// How you click to open a link. A plain click does not open links
    /// while a program uses the mouse.
    pub modifier: LinkModifier,
    /// When to ask before opening a link. A link whose visible text shows a
    /// different address than it opens always asks.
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
    /// Whether launching the application again uses the copy that is
    /// already running or starts another one. One copy for all windows uses
    /// less memory.
    pub mode: InstanceMode,
    /// What launching the application again opens while a copy is running.
    /// Applies when one copy serves all windows.
    pub open: InstanceOpen,
}

/// `[plugins]` (`docs/specs/plugins.md` section 9.3). Every key is live:
/// enabling, disabling and the trust switch apply at once; the limits apply
/// the next time a plugin activates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Plugins {
    /// Load plugins. When off, no plugin code runs, including the bundled
    /// plugins, and everything they add disappears.
    pub enabled: bool,
    /// Allow plugins that are unsigned or signed by a key the project has
    /// not endorsed. When off, they cannot be installed and installed ones
    /// are turned off.
    pub allow_untrusted: bool,
    /// Ids of installed plugins that are turned off.
    pub disabled: Vec<String>,
    /// Load unpacked plugins from directories added with "+plugin dev", and
    /// reload them when their files change.
    pub developer_mode: bool,
    /// Address of the plugin registry, starting with "https://". When
    /// empty, there is no registry and no network request is made for
    /// plugins.
    pub registry_url: String,
    /// Memory each plugin may use, in MiB, from 8 to 1024.
    #[schemars(range(min = 8, max = 1024))]
    pub memory_limit_mb: u32,
    /// The longest a plugin may run for one call before it is stopped, in
    /// milliseconds, from 50 to 10000.
    #[schemars(range(min = 50, max = 10000))]
    pub call_timeout_ms: u32,
    /// Leave the terminal's echo of typed and pasted keys out of what
    /// plugins record (recordings and stored command output); the screen
    /// still shows it. Linux and macOS.
    pub hide_typed_echo: bool,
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
            hide_typed_echo: true,
        }
    }
}
