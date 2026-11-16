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
//! Phase 3 attaches here: `theme`, `[[profile]]`, tab and split settings,
//! `[window] opacity` and `blur`, more key actions. Phase 4 adds
//! `[plugins]`.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ColorValue;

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
    /// Key chords to actions, for example `"ctrl+shift+c" = "copy"`. Merged
    /// over the built-in defaults; `"none"` removes a default binding.
    pub keybinds: BTreeMap<String, Action>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            font: Font::default(),
            colors: Colors::default(),
            cursor: Cursor::default(),
            window: Window::default(),
            shell: Shell::default(),
            scrollback: Scrollback::default(),
            clipboard: Clipboard::default(),
            mouse: Mouse::default(),
            keybinds: BTreeMap::new(),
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
}

impl Default for Colors {
    fn default() -> Self {
        Self {
            foreground: ColorValue::new(0xe5, 0xe5, 0xe5),
            background: ColorValue::new(0x00, 0x00, 0x00),
            cursor: None,
            cursor_text: None,
            selection_background: ColorValue::new(0x44, 0x44, 0x66),
            selection_foreground: None,
            palette: Vec::new(),
            bold_is_bright: false,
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
}

impl Default for Window {
    fn default() -> Self {
        Self {
            columns: 80,
            rows: 24,
            padding: 2,
            decorations: Decorations::Auto,
        }
    }
}

/// `window.decorations`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Decorations {
    /// Linux: server-side when the compositor offers them, else a GTK
    /// header bar (ADR 0106). Windows: our drawn caption (ADR 0110).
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
    /// `TERM` for the child; unset uses `xterm-256color` (spec 5.5) until
    /// our terminfo entry ships (Phase 3).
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
}

impl Default for Clipboard {
    fn default() -> Self {
        Self {
            osc52_write: Osc52Write::Allow,
            osc52_read: Osc52Read::Ask,
            copy_on_select: false,
            trim_trailing_spaces: true,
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

/// Key actions (Phase 2 set; Phase 3 adds tabs, splits, search, palette).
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
