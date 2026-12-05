//! `[status_bar]`: the status bar of the window and the items of the
//! terminal client's status line, and the daemon's own table of commands
//! a bar may run on the session's machine (`[sessiond.status_command]`).
//!
//! One segment model serves both: `show` places the window's bar (off by
//! default); the terminal client keeps `client.status` for its line's
//! position and takes the three item lists from here. The default lists
//! reproduce the terminal client's line as it was before this table
//! existed: session and host on the left, tabs in the middle, mode, tray,
//! jobs, marks and the prefix on the right.
//!
//! Item names are parsed into [`BarItem`] when the file is read; an unknown
//! name is an error that names it and lists the known ones ([`ITEM_NAMES`]).
//!
//! Commands. `[[status_bar.command]]` entries run on this machine
//! (`on = "here"`) with an argument vector and no shell unless `shell =
//! true` and `command` are given. An entry with `on = "session"` carries no
//! program at all: the client sends only its name, and the session's
//! daemon runs it only when its host's own `[sessiond.status_command.NAME]`
//! defines that name ([`StatusCommandDef`]). Both tables are host-only
//! ([`crate::placement::HOST_ONLY`]): synced, a command would run on every
//! device.
//!
//! Every limit is checked twice, as elsewhere in this crate: by the TOML
//! validator (with line and column) and by [`validate`] for decoded
//! snapshots, both through the `*_error` functions of this module.

use std::borrow::Cow;
use std::collections::BTreeMap;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

use crate::units::Duration;

/// Most items in one of the three lists.
pub const MAX_BAR_ITEMS: usize = 16;

/// Most `disk:PATH` items in the three lists together.
pub const MAX_DISK_ITEMS: usize = 4;

/// Most `[[status_bar.command]]` entries.
pub const MAX_BAR_COMMANDS: usize = 8;

/// Most `[sessiond.status_command.NAME]` tables.
pub const MAX_STATUS_COMMANDS: usize = 8;

/// Longest command name, in bytes.
pub const MAX_COMMAND_NAME_BYTES: usize = 32;

/// Longest `text:TEXT` argument, in characters.
pub const MAX_TEXT_ITEM_CHARS: usize = 64;

/// Longest `disk:PATH` argument, in bytes.
pub const MAX_DISK_PATH_BYTES: usize = crate::remote::MAX_PATH_BYTES;

/// Longest item name with its argument, in bytes (`disk:` and the longest
/// path).
pub const MAX_ITEM_BYTES: usize = MAX_DISK_PATH_BYTES + 8;

/// Longest `separator`, in characters.
pub const MAX_SEPARATOR_CHARS: usize = 16;

/// Longest format string, in bytes.
pub const MAX_FORMAT_BYTES: usize = 128;

/// Most words of a command's argument vector.
pub const MAX_ARGV: usize = 64;

/// Longest word of an argument vector, or `command`, in bytes.
pub const MAX_ARG_BYTES: usize = 4096;

/// `status_bar.interval`: the shortest and the longest, in milliseconds.
pub const BAR_INTERVAL_MS: (u64, u64) = (1_000, 60_000);

/// A command's `interval`: the shortest and the longest, in milliseconds.
pub const COMMAND_INTERVAL_MS: (u64, u64) = (1_000, 86_400_000);

/// A command's `timeout`: the shortest and the longest, in milliseconds.
pub const COMMAND_TIMEOUT_MS: (u64, u64) = (100, 10_000);

/// Default `status_bar.interval`.
pub const DEFAULT_BAR_INTERVAL: Duration = Duration::from_secs(2);

/// Default `interval` of a command.
pub const DEFAULT_COMMAND_INTERVAL: Duration = Duration::from_secs(10);

/// Default `timeout` of a command.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(2);

/// Default `status_bar.separator`.
pub const DEFAULT_SEPARATOR: &str = " ";

/// Every item name, as messages, the settings screen and the schema list
/// them; an argument is written after the colon in place of the capitals.
pub const ITEM_NAMES: &[&str] = &[
    "session",
    "host",
    "tabs",
    "time",
    "date",
    "cpu",
    "load",
    "memory",
    "disk:PATH",
    "battery",
    "folder",
    "program",
    "uptime",
    "plugins",
    "plugin:ID",
    "cmd:NAME",
    "tray",
    "jobs",
    "marks",
    "prefix",
    "mode",
    "text:TEXT",
];

/// The `%` codes a time or date format may use.
pub const TIME_CODES: &[char] = &[
    'H', 'M', 'S', 'I', 'p', 'a', 'A', 'd', 'e', 'b', 'B', 'm', 'y', 'Y', 'j', '%',
];

/// The `{field}`s each figure's format may use, by key of
/// `[status_bar.format]`. `time` and `date` use [`TIME_CODES`] instead.
pub const FORMAT_FIELDS: &[(&str, &[&str])] = &[
    ("cpu", &["percent"]),
    ("load", &["1m", "5m", "15m"]),
    ("memory", &["used", "free", "total", "percent"]),
    ("disk", &["path", "free", "used", "total", "percent"]),
    ("battery", &["percent", "state"]),
    ("uptime", &["uptime"]),
];

// ============================================================ [status_bar]

/// `[status_bar]`: the window's status bar and the items of the terminal
/// client's status line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct StatusBar {
    /// Where the window shows the status bar: hidden, at the top under the
    /// tab bar, or at the bottom. The terminal client keeps its own line,
    /// placed by its status line setting.
    pub show: BarShow,
    /// Items on the left of the bar, in order: session, host, tabs, time,
    /// date, cpu, load, memory, battery, uptime, folder, program, plugins,
    /// tray, jobs, marks, prefix and mode, or disk:PATH for the free space
    /// of a disk, plugin:ID for one plugin's item, cmd:NAME for one of your
    /// commands and text:TEXT for words of your own. At most 16.
    #[schemars(length(max = 16))]
    pub left: Vec<BarItem>,
    /// Items in the middle of the bar, in order, from the same names as
    /// the left side. At most 16.
    #[schemars(length(max = 16))]
    pub center: Vec<BarItem>,
    /// Items on the right of the bar, in order, from the same names as the
    /// left side. The terminal client always shows its marks and the
    /// prefix, even when this list leaves them out. At most 16.
    #[schemars(length(max = 16))]
    pub right: Vec<BarItem>,
    /// How often the figures of the bar are brought up to date, from "1s"
    /// to "60s".
    pub interval: Duration,
    /// What goes between two items, up to 16 characters.
    pub separator: String,
    /// How each figure is written.
    pub format: BarFormats,
    /// Your own commands whose first line of output a cmd:NAME item shows,
    /// at most 8.
    #[schemars(length(max = 8))]
    pub command: Vec<BarCommand>,
}

impl Default for StatusBar {
    fn default() -> Self {
        Self {
            show: BarShow::Off,
            left: vec![BarItem::Session, BarItem::Host],
            center: vec![BarItem::Tabs],
            right: vec![
                BarItem::Mode,
                BarItem::Tray,
                BarItem::Jobs,
                BarItem::Marks,
                BarItem::Prefix,
            ],
            interval: DEFAULT_BAR_INTERVAL,
            separator: DEFAULT_SEPARATOR.to_owned(),
            format: BarFormats::default(),
            command: Vec::new(),
        }
    }
}

impl StatusBar {
    /// Every item of the three lists, left first.
    pub fn items(&self) -> impl Iterator<Item = &BarItem> {
        self.left.iter().chain(&self.center).chain(&self.right)
    }

    /// The command `name` of `[[status_bar.command]]`, if there is one.
    pub fn command(&self, name: &str) -> Option<&BarCommand> {
        self.command.iter().find(|c| c.name == name)
    }
}

/// `status_bar.show`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BarShow {
    /// No status bar.
    #[default]
    Off,
    /// Under the tab bar.
    Top,
    /// At the bottom of the window.
    Bottom,
}

/// `[status_bar.format]`: how each figure is written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct BarFormats {
    /// How the time is written: %H hours, %M minutes, %S seconds, %I hours
    /// from 1 to 12 and %p AM or PM. The time is your computer's own.
    pub time: String,
    /// How the date is written: %a and %A the name of the day, %d and %e
    /// the day, %b and %B the name of the month, %m the month, %y and %Y
    /// the year, %j the day of the year.
    pub date: String,
    /// How the processor figure is written; {percent} is the share in use.
    pub cpu: String,
    /// How the load average is written; {1m}, {5m} and {15m} are the
    /// averages over one, five and fifteen minutes. Windows has no load
    /// average, so the item shows a dash there.
    pub load: String,
    /// How the memory figure is written; {used}, {free} and {total} are
    /// amounts and {percent} is the share in use.
    pub memory: String,
    /// How the figure of a disk is written; {path} is its folder, {free},
    /// {used} and {total} are amounts and {percent} is the share in use.
    pub disk: String,
    /// How the battery is written; {percent} is its charge and {state} says
    /// whether it is charging.
    pub battery: String,
    /// How the time since the computer started is written; {uptime} is
    /// that time, such as 3d 4h.
    pub uptime: String,
}

impl Default for BarFormats {
    fn default() -> Self {
        Self {
            time: "%H:%M".into(),
            date: "%a %d %b".into(),
            cpu: "cpu {percent}%".into(),
            load: "load {1m}".into(),
            memory: "mem {percent}%".into(),
            disk: "{path} {free}".into(),
            battery: "bat {percent}%".into(),
            uptime: "up {uptime}".into(),
        }
    }
}

impl BarFormats {
    /// Each format with its key, in declaration order.
    pub fn each(&self) -> [(&'static str, &str); 8] {
        [
            ("time", &self.time),
            ("date", &self.date),
            ("cpu", &self.cpu),
            ("load", &self.load),
            ("memory", &self.memory),
            ("disk", &self.disk),
            ("battery", &self.battery),
            ("uptime", &self.uptime),
        ]
    }
}

/// One `[[status_bar.command]]` entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BarCommand {
    /// The name a `cmd:NAME` item uses: 1 to 32 of a-z, 0-9, `_` and `-`.
    pub name: String,
    /// The program and its arguments, run without a shell. Leave it out
    /// when `command` is set, and with `on = "session"`.
    #[serde(default)]
    #[schemars(length(max = 64))]
    pub argv: Vec<String>,
    /// A command line for the shell (`sh -c`, on Windows `cmd /C`); needs
    /// `shell = true`.
    #[serde(default)]
    pub command: Option<String>,
    /// Run `command` through the shell.
    #[serde(default)]
    pub shell: bool,
    /// How often the command runs, from "1s" to "24h".
    #[serde(default = "default_command_interval")]
    pub interval: Duration,
    /// How long one run may take before it is stopped, from "100ms" to
    /// "10s".
    #[serde(default = "default_command_timeout")]
    pub timeout: Duration,
    /// Where it runs: `"here"`, this computer, or `"session"`, the computer
    /// the session runs on, which runs it only when its own configuration
    /// defines a command of this name in `[sessiond.status_command]`.
    #[serde(default)]
    pub on: CommandPlace,
}

fn default_command_interval() -> Duration {
    DEFAULT_COMMAND_INTERVAL
}

fn default_command_timeout() -> Duration {
    DEFAULT_COMMAND_TIMEOUT
}

/// A command's `on`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommandPlace {
    /// This computer.
    #[default]
    Here,
    /// The computer the session runs on, from its own list of commands.
    Session,
}

/// One `[sessiond.status_command.NAME]` table: a command the daemon runs
/// for a status bar that names it. Read on the daemon's own host only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatusCommandDef {
    /// The program and its arguments, run without a shell.
    #[schemars(length(min = 1, max = 64))]
    pub argv: Vec<String>,
    /// How long one run may take before it is stopped, from "100ms" to
    /// "10s".
    #[serde(default = "default_command_timeout")]
    pub timeout: Duration,
}

// ================================================================ BarItem

/// One item of a status bar list, parsed from its name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum BarItem {
    /// `session`: the session's name (the label of a session window).
    Session,
    /// `host`: the name of the computer the session runs on.
    Host,
    /// `tabs`: the tabs.
    Tabs,
    /// `time`: the time, on the person's own clock.
    Time,
    /// `date`: the date, on the person's own clock.
    Date,
    /// `cpu`: the share of the processor in use.
    Cpu,
    /// `load`: the load average (none on Windows).
    Load,
    /// `memory`: memory in use.
    Memory,
    /// `disk:PATH`: the free space of the disk that holds PATH.
    Disk(String),
    /// `battery`: the battery's charge.
    Battery,
    /// `folder`: the focused pane's folder.
    Folder,
    /// `program`: the focused pane's program.
    Program,
    /// `uptime`: the time since the computer started.
    Uptime,
    /// `plugins`: every plugin's status item.
    Plugins,
    /// `plugin:ID`: the status item of one plugin.
    Plugin(String),
    /// `cmd:NAME`: the first line of a command of `[[status_bar.command]]`.
    Cmd(String),
    /// `tray`: the parked tasks.
    Tray,
    /// `jobs`: the shell jobs of the focused pane.
    Jobs,
    /// `marks`: read-only, shared, controlled, viewport and connection
    /// marks.
    Marks,
    /// `prefix`: the terminal client's prefix while it is armed.
    Prefix,
    /// `mode`: a mode such as copy or search.
    Mode,
    /// `text:TEXT`: words of the person's own.
    Text(String),
}

impl BarItem {
    /// The items without an argument, with their names.
    const PLAIN: &'static [(&'static str, BarItem)] = &[
        ("session", BarItem::Session),
        ("host", BarItem::Host),
        ("tabs", BarItem::Tabs),
        ("time", BarItem::Time),
        ("date", BarItem::Date),
        ("cpu", BarItem::Cpu),
        ("load", BarItem::Load),
        ("memory", BarItem::Memory),
        ("battery", BarItem::Battery),
        ("folder", BarItem::Folder),
        ("program", BarItem::Program),
        ("uptime", BarItem::Uptime),
        ("plugins", BarItem::Plugins),
        ("tray", BarItem::Tray),
        ("jobs", BarItem::Jobs),
        ("marks", BarItem::Marks),
        ("prefix", BarItem::Prefix),
        ("mode", BarItem::Mode),
    ];

    /// Parses an item name, with its argument where it takes one. The
    /// error names the item and lists the known ones.
    pub fn parse(s: &str) -> Result<Self, String> {
        if s.len() > MAX_ITEM_BYTES {
            return Err(format!(
                "a status bar item is at most {MAX_ITEM_BYTES} bytes"
            ));
        }
        if let Some((_, item)) = Self::PLAIN.iter().find(|(n, _)| *n == s) {
            return Ok(item.clone());
        }
        let unknown = || {
            Err(format!(
                "\"{}\" is not a status bar item; the items are {}",
                clip(s),
                crate::keys::quoted_list(ITEM_NAMES)
            ))
        };
        let Some((kind, arg)) = s.split_once(':') else {
            return unknown();
        };
        match kind {
            "disk" => disk_path_error(arg).map_or_else(|| Ok(Self::Disk(arg.to_owned())), Err),
            "plugin" => {
                if crate::plugin::is_plugin_id(arg) {
                    Ok(Self::Plugin(arg.to_owned()))
                } else {
                    Err(format!(
                        "\"{}\": a plugin item names the plugin by its id, such as \
                         \"plugin:com.example.tool\"",
                        clip(s)
                    ))
                }
            }
            "cmd" => command_name_error(arg).map_or_else(
                || Ok(Self::Cmd(arg.to_owned())),
                |e| Err(format!("\"{}\": {e}", clip(s))),
            ),
            "text" => text_item_error(arg).map_or_else(|| Ok(Self::Text(arg.to_owned())), Err),
            _ => unknown(),
        }
    }

    /// The item's kind as written before any colon (`"disk"` for
    /// `disk:/home`).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Disk(_) => "disk",
            Self::Plugin(_) => "plugin",
            Self::Cmd(_) => "cmd",
            Self::Text(_) => "text",
            plain => Self::PLAIN
                .iter()
                .find(|(_, i)| i == plain)
                .map_or("", |(n, _)| *n),
        }
    }

    /// The argument after the colon, for the items that take one.
    pub fn arg(&self) -> Option<&str> {
        match self {
            Self::Disk(a) | Self::Plugin(a) | Self::Cmd(a) | Self::Text(a) => Some(a),
            _ => None,
        }
    }

    /// Whether the item shows a figure of the computer the session runs on
    /// (sampled by its daemon for a session, locally for a plain window).
    pub fn is_host_figure(&self) -> bool {
        matches!(
            self,
            Self::Cpu | Self::Load | Self::Memory | Self::Disk(_) | Self::Battery | Self::Uptime
        )
    }
}

impl std::fmt::Display for BarItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.arg() {
            Some(a) => write!(f, "{}:{a}", self.kind()),
            None => f.write_str(self.kind()),
        }
    }
}

impl TryFrom<String> for BarItem {
    type Error = String;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
    }
}

impl From<BarItem> for String {
    fn from(i: BarItem) -> Self {
        i.to_string()
    }
}

impl JsonSchema for BarItem {
    fn schema_name() -> Cow<'static, str> {
        "BarItem".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "A status bar item: one of `x-status-bar-items`; `disk:PATH`, `plugin:ID`, `cmd:NAME` and `text:TEXT` take their argument after the colon.",
            "maxLength": MAX_ITEM_BYTES,
            "x-status-bar-items": ITEM_NAMES,
        })
    }
}

// ================================================================ checks

/// Text in messages is clipped: a hostile file can hold huge strings.
fn clip(s: &str) -> String {
    const MAX: usize = 80;
    let s: String = s
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    if s.chars().count() <= MAX {
        return s;
    }
    let mut out: String = s.chars().take(MAX).collect();
    out.push('…');
    out
}

/// Why `path` cannot be the argument of `disk:PATH`.
pub fn disk_path_error(path: &str) -> Option<String> {
    if path.is_empty() || path.len() > MAX_DISK_PATH_BYTES {
        Some(format!(
            "a disk item names a folder of 1 to {MAX_DISK_PATH_BYTES} bytes, such as \"disk:/\""
        ))
    } else if path.chars().any(char::is_control) {
        Some("the folder of a disk item must not contain control characters".into())
    } else {
        None
    }
}

/// Why `text` cannot be the argument of `text:TEXT`.
pub fn text_item_error(text: &str) -> Option<String> {
    let n = text.chars().count();
    if n == 0 || n > MAX_TEXT_ITEM_CHARS {
        Some(format!(
            "a text item holds 1 to {MAX_TEXT_ITEM_CHARS} characters, such as \"text:work\""
        ))
    } else if text.chars().any(char::is_control) {
        Some("a text item must not contain control characters".into())
    } else {
        None
    }
}

/// Why `name` cannot name a command: 1 to 32 of `a-z`, `0-9`, `_`, `-`.
pub fn command_name_error(name: &str) -> Option<String> {
    let ok = (1..=MAX_COMMAND_NAME_BYTES).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    (!ok).then(|| {
        format!("a command name is 1 to {MAX_COMMAND_NAME_BYTES} of a-z, 0-9, \"_\" and \"-\"")
    })
}

/// Why `separator` cannot separate items.
pub fn separator_error(separator: &str) -> Option<String> {
    if separator.chars().count() > MAX_SEPARATOR_CHARS {
        Some(format!(
            "the separator is at most {MAX_SEPARATOR_CHARS} characters"
        ))
    } else if separator.chars().any(char::is_control) {
        Some("the separator must not contain control characters".into())
    } else {
        None
    }
}

/// Why `format` cannot be the format of `key` (a key of
/// `[status_bar.format]`): too long, a control character, a `%` code a
/// time or date does not know, or in a figure's format a `{field}` it does
/// not have or a brace without its pair.
pub fn format_error(key: &str, format: &str) -> Option<String> {
    if format.len() > MAX_FORMAT_BYTES {
        return Some(format!("a format is at most {MAX_FORMAT_BYTES} bytes"));
    }
    if format.chars().any(char::is_control) {
        return Some("a format must not contain control characters".into());
    }
    if key == "time" || key == "date" {
        let mut chars = format.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                continue;
            }
            match chars.next() {
                Some(code) if TIME_CODES.contains(&code) => {}
                Some(code) => {
                    let known: Vec<String> = TIME_CODES.iter().map(|c| format!("%{c}")).collect();
                    return Some(format!(
                        "%{} is not a code of a time or date; the codes are {}",
                        clip(&code.to_string()),
                        known.join(", ")
                    ));
                }
                None => return Some("a format ends with a lone %; write %% for %".into()),
            }
        }
        return None;
    }
    let fields = FORMAT_FIELDS
        .iter()
        .find(|(k, _)| *k == key)
        .map_or(&[][..], |(_, f)| *f);
    let mut rest = format;
    loop {
        match (rest.find('{'), rest.find('}')) {
            (None, None) => return None,
            (None, Some(_)) => return Some("a \"}\" has no \"{\" before it".into()),
            (Some(o), Some(c)) if c < o => return Some("a \"}\" has no \"{\" before it".into()),
            (Some(_), None) => return Some("a \"{\" is not closed with \"}\"".into()),
            (Some(o), Some(c)) => {
                let name = &rest[o + 1..c];
                if name.contains('{') {
                    return Some("a \"{\" is not closed with \"}\"".into());
                }
                if !fields.contains(&name) {
                    let known: Vec<String> = fields.iter().map(|f| format!("{{{f}}}")).collect();
                    return Some(format!(
                        "{{{}}} is not a field of this format; its fields are {}",
                        clip(name),
                        known.join(", ")
                    ));
                }
                rest = &rest[c + 1..];
            }
        }
    }
}

/// Why `value` cannot be the string key `path` of `[status_bar]`
/// (`separator`, or a key of `[status_bar.format]`).
pub fn string_error(path: &str, value: &str) -> Option<String> {
    match path.strip_prefix("status_bar.format.") {
        Some(key) => format_error(key, value),
        None => separator_error(value),
    }
}

/// Why an argument vector cannot run: empty, too many words, a word too
/// long, or NUL.
fn argv_error(argv: &[String]) -> Option<String> {
    if argv.is_empty() || argv[0].is_empty() {
        Some("`argv` needs at least the program".into())
    } else if argv.len() > MAX_ARGV {
        Some(format!("`argv` has at most {MAX_ARGV} words"))
    } else if argv
        .iter()
        .any(|a| a.len() > MAX_ARG_BYTES || a.contains('\0'))
    {
        Some(format!(
            "each word of `argv` is at most {MAX_ARG_BYTES} bytes without NUL"
        ))
    } else {
        None
    }
}

/// Why `d` is not a timeout of a command (from 100 ms to 10 s).
fn timeout_error(d: Duration) -> Option<String> {
    let (lo, hi) = COMMAND_TIMEOUT_MS;
    (!(lo..=hi).contains(&d.as_millis())).then(|| {
        format!(
            "`timeout` must be between \"{}\" and \"{}\", found \"{d}\"",
            Duration::from_millis(lo),
            Duration::from_millis(hi)
        )
    })
}

/// Why a `[[status_bar.command]]` entry cannot run.
pub fn command_error(c: &BarCommand) -> Option<String> {
    if let Some(e) = command_name_error(&c.name) {
        return Some(format!("`name`: {e}"));
    }
    let (lo, hi) = COMMAND_INTERVAL_MS;
    if !(lo..=hi).contains(&c.interval.as_millis()) {
        return Some(format!(
            "`interval` must be between \"{}\" and \"{}\", found \"{}\"",
            Duration::from_millis(lo),
            Duration::from_millis(hi),
            c.interval
        ));
    }
    if let Some(e) = timeout_error(c.timeout) {
        return Some(e);
    }
    match (c.on, c.argv.is_empty(), &c.command, c.shell) {
        (CommandPlace::Session, true, None, false) => None,
        (CommandPlace::Session, ..) => Some(
            "a command with `on = \"session\"` has no `argv`, `command` or `shell`: the \
             session's computer runs the command of this name from its own configuration"
                .into(),
        ),
        (CommandPlace::Here, false, None, false) => argv_error(&c.argv),
        (CommandPlace::Here, true, Some(cmd), true) => {
            if cmd.trim().is_empty() || cmd.len() > MAX_ARG_BYTES || cmd.contains('\0') {
                Some(format!(
                    "`command` is 1 to {MAX_ARG_BYTES} bytes without NUL"
                ))
            } else {
                None
            }
        }
        (CommandPlace::Here, true, Some(_), false) => {
            Some("`command` runs through the shell: add `shell = true`, or use `argv`".into())
        }
        (CommandPlace::Here, false, Some(_), _) => {
            Some("a command has either `argv` or `command`, not both".into())
        }
        (CommandPlace::Here, false, None, true) => {
            Some("`shell = true` goes with `command`; `argv` runs without a shell".into())
        }
        (CommandPlace::Here, true, None, _) => Some("a command needs `argv` or `command`".into()),
    }
}

/// Why a `[sessiond.status_command.NAME]` table cannot run.
pub fn status_command_error(name: &str, c: &StatusCommandDef) -> Option<String> {
    command_name_error(name)
        .or_else(|| argv_error(&c.argv))
        .or_else(|| timeout_error(c.timeout))
}

/// Why the items of one list cannot be shown: too many, or too many disks.
pub fn item_list_error(items: &[BarItem]) -> Option<String> {
    if items.len() > MAX_BAR_ITEMS {
        return Some(format!(
            "a list of status bar items has at most {MAX_BAR_ITEMS} items"
        ));
    }
    if items
        .iter()
        .filter(|i| matches!(i, BarItem::Disk(_)))
        .count()
        > MAX_DISK_ITEMS
    {
        return Some(format!(
            "the status bar shows at most {MAX_DISK_ITEMS} disk items"
        ));
    }
    None
}

/// The rules across the keys of `[status_bar]`, checked on the merged
/// layers: at most [`MAX_DISK_ITEMS`] disk items in the three lists
/// together, and every `cmd:NAME` names a `[[status_bar.command]]`.
pub fn cross_error(bar: &StatusBar) -> Option<String> {
    let disks = bar
        .items()
        .filter(|i| matches!(i, BarItem::Disk(_)))
        .count();
    if disks > MAX_DISK_ITEMS {
        return Some(format!(
            "`status_bar` shows at most {MAX_DISK_ITEMS} disk items in its three lists, found {disks}"
        ));
    }
    for item in bar.items() {
        if let BarItem::Cmd(name) = item
            && bar.command(name).is_none()
        {
            return Some(format!(
                "`status_bar`: the item \"cmd:{name}\" names no `[[status_bar.command]]` entry"
            ));
        }
    }
    None
}

/// The checks of `[status_bar]` and `[sessiond.status_command]` on a
/// resolved configuration (for [`crate::validate`]).
pub(crate) fn validate(c: &crate::Config) -> Result<(), String> {
    let bar = &c.status_bar;
    for (key, list) in [
        ("left", &bar.left),
        ("center", &bar.center),
        ("right", &bar.right),
    ] {
        if let Some(e) = item_list_error(list) {
            return Err(format!("`status_bar.{key}`: {e}"));
        }
        // Each item was parsed when it was read; a decoded snapshot is
        // checked again.
        for item in list {
            BarItem::parse(&item.to_string()).map_err(|e| format!("`status_bar.{key}`: {e}"))?;
        }
    }
    let (lo, hi) = BAR_INTERVAL_MS;
    if !(lo..=hi).contains(&bar.interval.as_millis()) {
        return Err("`status_bar.interval` is out of range".into());
    }
    if let Some(e) = separator_error(&bar.separator) {
        return Err(format!("`status_bar.separator`: {e}"));
    }
    for (key, f) in bar.format.each() {
        if let Some(e) = format_error(key, f) {
            return Err(format!("`status_bar.format.{key}`: {e}"));
        }
    }
    if bar.command.len() > MAX_BAR_COMMANDS {
        return Err(format!(
            "`status_bar.command` has at most {MAX_BAR_COMMANDS} entries"
        ));
    }
    for (i, cmd) in bar.command.iter().enumerate() {
        if let Some(e) = command_error(cmd) {
            return Err(format!("`status_bar.command` entry {}: {e}", i + 1));
        }
        if bar.command[..i].iter().any(|o| o.name == cmd.name) {
            return Err(format!(
                "`status_bar.command`: the name \"{}\" is used twice",
                cmd.name
            ));
        }
    }
    if let Some(e) = cross_error(bar) {
        return Err(e);
    }
    status_commands_error(&c.sessiond.status_command).map_or(Ok(()), Err)
}

/// Why the daemon's `[sessiond.status_command]` tables cannot run.
pub fn status_commands_error(table: &BTreeMap<String, StatusCommandDef>) -> Option<String> {
    if table.len() > MAX_STATUS_COMMANDS {
        return Some(format!(
            "`sessiond.status_command` has at most {MAX_STATUS_COMMANDS} commands"
        ));
    }
    table.iter().find_map(|(name, def)| {
        status_command_error(name, def)
            .map(|e| format!("`sessiond.status_command.{}`: {e}", clip(name)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows an item name that does not come back as it was
    /// written (the file would change on a save), or a known name refused.
    #[test]
    fn every_item_name_parses_and_writes_back_the_same() {
        for name in [
            "session",
            "host",
            "tabs",
            "time",
            "date",
            "cpu",
            "load",
            "memory",
            "disk:/",
            "disk:/home/me",
            "disk:C:\\",
            "battery",
            "folder",
            "program",
            "uptime",
            "plugins",
            "plugin:com.example.tool",
            "cmd:weather",
            "cmd:a_b-1",
            "tray",
            "jobs",
            "marks",
            "prefix",
            "mode",
            "text:on call",
            "text:a:b",
        ] {
            let item = BarItem::parse(name).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(item.to_string(), name);
            assert_eq!(String::from(item.clone()), name);
            assert_eq!(BarItem::try_from(name.to_owned()), Ok(item));
        }
        // Every listed name parses once its placeholder is filled.
        for name in ITEM_NAMES {
            let filled = name
                .replace("PATH", "/")
                .replace("ID", "com.example.tool")
                .replace("NAME", "w")
                .replace("TEXT", "hi");
            assert!(BarItem::parse(&filled).is_ok(), "{name}");
        }
    }

    /// Broken, this shows an unknown or malformed name accepted, or the
    /// error not naming the item and the known ones.
    #[test]
    fn unknown_and_malformed_items_are_refused_with_the_list() {
        let e = BarItem::parse("clock").unwrap_err();
        assert!(e.contains("\"clock\""), "{e}");
        assert!(
            e.contains("\"disk:PATH\"") && e.contains("\"session\""),
            "{e}"
        );
        for bad in [
            "",
            "Session",
            "disk",
            "disk:",
            "disk:a\u{7}b",
            "plugin:x",
            "plugin:",
            "cmd:",
            "cmd:Weather",
            "cmd:a b",
            "text:",
            "text:\u{1b}[31m",
            "nope:x",
        ] {
            assert!(BarItem::parse(bad).is_err(), "{bad:?}");
        }
        assert!(BarItem::parse(&format!("text:{}", "x".repeat(65))).is_err());
        assert!(BarItem::parse(&format!("disk:/{}", "x".repeat(5000))).is_err());
    }

    /// Broken, this shows the default lists no longer reproducing the
    /// terminal client's line (session and host, tabs, then mode, tray,
    /// jobs, marks and prefix), or the window bar on by default.
    #[test]
    fn the_defaults_are_the_terminal_line_and_the_bar_is_off() {
        let b = StatusBar::default();
        assert_eq!(b.show, BarShow::Off);
        let names = |l: &[BarItem]| l.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(names(&b.left), ["session", "host"]);
        assert_eq!(names(&b.center), ["tabs"]);
        assert_eq!(names(&b.right), ["mode", "tray", "jobs", "marks", "prefix"]);
        assert_eq!(b.interval, Duration::from_secs(2));
        assert_eq!(b.separator, " ");
        assert!(b.command.is_empty());
        for (key, f) in b.format.each() {
            assert_eq!(format_error(key, f), None, "{key}: {f}");
        }
        let c = crate::Config::default();
        assert_eq!(validate(&c), Ok(()));
    }

    /// Broken, this shows a format with an unknown field or code, or an
    /// unpaired brace, accepted; or a good one refused.
    #[test]
    fn formats() {
        assert_eq!(format_error("time", "%H:%M:%S %p"), None);
        assert_eq!(format_error("date", "%A %e %B %Y (%j) 100%%"), None);
        assert!(format_error("time", "%Q").is_some());
        assert!(format_error("time", "50%").is_some());
        assert_eq!(format_error("cpu", "{percent}% busy"), None);
        assert_eq!(format_error("load", "{1m} {5m} {15m}"), None);
        assert!(format_error("cpu", "{used}").is_some());
        assert!(format_error("memory", "{used").is_some());
        assert!(format_error("memory", "used}").is_some());
        assert!(format_error("disk", "{{path}}").is_some());
        assert!(format_error("battery", &"x".repeat(129)).is_some());
        assert!(format_error("uptime", "up\n{uptime}").is_some());
        assert_eq!(separator_error(" | "), None);
        assert!(separator_error(&"-".repeat(17)).is_some());
        assert!(separator_error("\t").is_some());
        assert_eq!(string_error("status_bar.separator", " · "), None);
        assert!(string_error("status_bar.format.cpu", "{nope}").is_some());
    }

    fn here(argv: &[&str]) -> BarCommand {
        BarCommand {
            name: "w".into(),
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            command: None,
            shell: false,
            interval: DEFAULT_COMMAND_INTERVAL,
            timeout: DEFAULT_COMMAND_TIMEOUT,
            on: CommandPlace::Here,
        }
    }

    /// Broken, this shows a command that would run with a shell nobody
    /// asked for, a program sent to the session's computer, a timeout over
    /// ten seconds or an interval under a second accepted.
    #[test]
    fn command_rules() {
        assert_eq!(command_error(&here(&["date", "+%H"])), None);
        assert!(command_error(&here(&[])).is_some());
        assert!(command_error(&here(&[""])).is_some());
        let shell = BarCommand {
            argv: Vec::new(),
            command: Some("uptime | cut -d, -f1".into()),
            shell: true,
            ..here(&[])
        };
        assert_eq!(command_error(&shell), None);
        assert!(
            command_error(&BarCommand {
                shell: false,
                ..shell.clone()
            })
            .is_some()
        );
        assert!(
            command_error(&BarCommand {
                shell: true,
                ..here(&["date"])
            })
            .is_some()
        );
        assert!(
            command_error(&BarCommand {
                command: Some("x".into()),
                ..here(&["date"])
            })
            .is_some()
        );
        let session = BarCommand {
            on: CommandPlace::Session,
            ..here(&[])
        };
        assert_eq!(command_error(&session), None);
        assert!(
            command_error(&BarCommand {
                on: CommandPlace::Session,
                ..here(&["date"])
            })
            .is_some()
        );
        for (timeout, ok) in [(100, true), (10_000, true), (10_001, false), (99, false)] {
            let c = BarCommand {
                timeout: Duration::from_millis(timeout),
                ..here(&["date"])
            };
            assert_eq!(command_error(&c).is_none(), ok, "{timeout}");
        }
        for (interval, ok) in [
            (1_000, true),
            (999, false),
            (86_400_000, true),
            (86_400_001, false),
        ] {
            let c = BarCommand {
                interval: Duration::from_millis(interval),
                ..here(&["date"])
            };
            assert_eq!(command_error(&c).is_none(), ok, "{interval}");
        }
        assert!(
            command_error(&BarCommand {
                name: "Bad Name".into(),
                ..here(&["date"])
            })
            .is_some()
        );
    }

    /// Broken, this shows more than four disks, more than eight commands,
    /// a duplicate name or a `cmd:` item without its command accepted.
    #[test]
    fn rules_across_the_table() {
        let mut c = crate::Config::default();
        c.status_bar.left = (0..3).map(|i| BarItem::Disk(format!("/d{i}"))).collect();
        c.status_bar.right = vec![BarItem::Disk("/".into())];
        assert_eq!(validate(&c), Ok(()));
        c.status_bar.center = vec![BarItem::Disk("/x".into())];
        assert!(validate(&c).is_err());
        assert!(cross_error(&c.status_bar).is_some());

        let mut c = crate::Config::default();
        c.status_bar.right.push(BarItem::Cmd("w".into()));
        assert!(validate(&c).is_err());
        c.status_bar.command.push(here(&["date"]));
        assert_eq!(validate(&c), Ok(()));
        c.status_bar.command.push(here(&["true"]));
        assert!(validate(&c).unwrap_err().contains("twice"));

        let mut c = crate::Config::default();
        c.status_bar.command = (0..9)
            .map(|i| BarCommand {
                name: format!("c{i}"),
                ..here(&["date"])
            })
            .collect();
        assert!(validate(&c).is_err());

        let mut c = crate::Config::default();
        c.status_bar.left = vec![BarItem::Time; 17];
        assert!(validate(&c).is_err());

        let mut c = crate::Config::default();
        c.status_bar.interval = Duration::from_millis(999);
        assert!(validate(&c).is_err());
        c.status_bar.interval = Duration::from_secs(61);
        assert!(validate(&c).is_err());
    }

    /// Broken, this shows the daemon's own table accepting a command it
    /// could not run safely: no program, a long timeout, a bad name, or
    /// more than eight.
    #[test]
    fn the_daemons_table() {
        let def = |argv: &[&str], ms: u64| StatusCommandDef {
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            timeout: Duration::from_millis(ms),
        };
        let mut t = BTreeMap::new();
        t.insert("load".to_owned(), def(&["cat", "/proc/loadavg"], 2000));
        assert_eq!(status_commands_error(&t), None);
        t.insert("slow".to_owned(), def(&["sleep", "60"], 10_001));
        assert!(status_commands_error(&t).is_some());
        t.remove("slow");
        t.insert("empty".to_owned(), def(&[], 2000));
        assert!(status_commands_error(&t).is_some());
        t.remove("empty");
        t.insert("Bad".to_owned(), def(&["x"], 2000));
        assert!(status_commands_error(&t).is_some());
        t.remove("Bad");
        for i in 0..8 {
            t.insert(format!("c{i}"), def(&["x"], 2000));
        }
        assert!(status_commands_error(&t).is_some(), "nine commands");
    }
}
