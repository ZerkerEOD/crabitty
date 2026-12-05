//! The key-binding page's model: every action with the keys that run it,
//! recording a key for an action, and the config edits that make it so.
//!
//! Two lists:
//! - [`KeyList::Window`]: every built-in action (one row per runnable
//!   invocation, as the command palette lists them), then other bound
//!   invocations (`goto_tab:3`), then plugin actions that have keys. The
//!   keys are the window's keymap: the defaults overlaid with `[keybinds]`
//!   and the plugins' default keys.
//! - [`KeyList::Client`]: the terminal client's keys after the prefix key,
//!   [`DEFAULT_PREFIX_KEYS`] overlaid with `[client.prefix_keys]`, merged
//!   as the client merges them (a one-character key is the character
//!   typed, so `j` and `J` differ).
//!
//! Each change returns [`Edit`]s for the user file, written with
//! `instance::apply_edits_to` (or `Instance::apply_setting`): a key set for
//! an action, `"none"` to take a default key away, a removed line to go
//! back to the default. The model built again from the written file is the
//! model the change asked for; the page rebuilds it after every write
//! (the config watcher reloads the file anyway).
//!
//! The person's lines are the merged configuration's: a line from the
//! system file shows as the person's, and resetting it from the user file
//! leaves it in force.

use std::collections::BTreeMap;

use crabitty_config::edit::{Edit, Value};
use crabitty_config::remote::{CLIENT_ACTION_IDS, ClientAction, DEFAULT_PREFIX_KEYS};
use crabitty_config::{ActionRef, Config};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

use crate::action::{ActionRegistry, builtin};
use crate::keybind::{
    Chord, Keymap, System, TYPES_A_CHARACTER, chord_from_event, is_modifier_key, reserved,
    us_shifted,
};

/// Which list a row is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyList {
    /// The window's key bindings (`[keybinds]`).
    Window,
    /// The terminal client's keys after the prefix (`[client.prefix_keys]`).
    Client,
}

impl KeyList {
    /// The list a settings row edits: `keybinds` and `client.prefix_keys`.
    pub fn of_path(path: &str) -> Option<Self> {
        match path {
            "keybinds" => Some(Self::Window),
            "client.prefix_keys" => Some(Self::Client),
            _ => None,
        }
    }

    /// The table the list's lines are in.
    fn table(self) -> &'static [&'static str] {
        match self {
            Self::Window => &["keybinds"],
            Self::Client => &["client", "prefix_keys"],
        }
    }
}

/// A key as a list holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Press {
    /// A chord (both lists).
    Chord(Chord),
    /// A character as typed, case kept (`J`, `%`): only the terminal
    /// client's list, which matches such a key by the character a press
    /// produces.
    Typed(char),
}

impl Press {
    /// What the file holds: the chord's config form, or the character.
    /// `None` for a chord the config cannot name.
    pub fn config(&self) -> Option<String> {
        match self {
            Self::Chord(c) => c.to_config(),
            Self::Typed(c) => Some(c.to_string()),
        }
    }

    /// What a person reads on `system` ([`Chord::label`]).
    pub fn label(&self, system: System) -> String {
        match self {
            Self::Chord(c) => c.label(system),
            Self::Typed(c) => c.to_string(),
        }
    }

    /// A `[keybinds]` key as typed in the "Type it" field.
    pub fn parse_window(text: &str) -> Result<Self, &'static str> {
        Chord::parse(text)
            .map(Self::Chord)
            .map_err(|_| BAD_WINDOW_KEY)
    }

    /// A `[client.prefix_keys]` key: one printable character other than a
    /// space is that character as typed; anything else is a chord. The
    /// client reads its keys the same way.
    pub fn parse_client(text: &str) -> Result<Self, &'static str> {
        let mut it = text.chars();
        if let (Some(c), None) = (it.next(), it.next())
            && !c.is_control()
            && c != ' '
        {
            return Ok(Self::Typed(c));
        }
        Chord::parse(text)
            .map(Self::Chord)
            .map_err(|_| BAD_CLIENT_KEY)
    }

    /// Whether two keys are the same key: [`Chord::same_key`] for chords; a
    /// typed character and a chord of that key with no modifier, or with
    /// Shift where Shift gives the character.
    pub fn same(&self, other: &Press) -> bool {
        match (self, other) {
            (Self::Chord(a), Self::Chord(b)) => a.same_key(b),
            (Self::Typed(a), Self::Typed(b)) => a == b,
            (Self::Typed(t), Self::Chord(c)) | (Self::Chord(c), Self::Typed(t)) => {
                typed_as(c) == Some(*t)
            }
        }
    }
}

/// The character a chord types, when it has no modifier but Shift.
fn typed_as(c: &Chord) -> Option<char> {
    let Key::Char(k) = c.key else {
        return None;
    };
    if c.mods == Modifiers::NONE {
        Some(k)
    } else if c.mods == Modifiers::SHIFT {
        us_shifted(k).or_else(|| {
            let mut up = k.to_uppercase();
            match (up.next(), up.next()) {
                (Some(u), None) if u != k => Some(u),
                _ => None,
            }
        })
    } else {
        None
    }
}

/// The key a press after the prefix names in the terminal client's list:
/// the character it types when no Ctrl, Alt or Super is held, else the
/// chord ([`chord_from_event`]).
fn client_press_from_event(ev: &KeyEvent) -> Option<Press> {
    if ev.kind == KeyEventKind::Release || is_modifier_key(ev.key) {
        return None;
    }
    let extra = ev.mods.0 & (Modifiers::CTRL.0 | Modifiers::ALT.0 | Modifiers::SUPER.0);
    if extra == 0 {
        let printable = |c: char| !c.is_control() && c != ' ';
        let mut text = ev.text.chars();
        if let (Some(c), None) = (text.next(), text.next())
            && printable(c)
        {
            return Some(Press::Typed(c));
        }
        if ev.text.is_empty()
            && let Key::Char(k) = ev.key
        {
            let c = if ev.mods.contains(Modifiers::SHIFT) {
                ev.shifted.or_else(|| {
                    typed_as(&Chord {
                        mods: Modifiers::SHIFT,
                        key: Key::Char(k),
                    })
                })
            } else {
                Some(k)
            };
            if let Some(c) = c
                && printable(c)
            {
                return Some(Press::Typed(c));
            }
        }
    }
    chord_from_event(ev).map(Press::Chord)
}

/// One key in force for a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyBinding {
    /// The key.
    pub press: Press,
    /// What a person reads (`Ctrl+Shift+C`, `Cmd+T`, `J`).
    pub label: String,
    /// What the file holds (`ctrl+shift+c`, `J`).
    pub config: String,
    /// A default key (built in, or a plugin's); `false`: the person's line.
    pub default: bool,
}

/// One action of a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRow {
    /// The list.
    pub list: KeyList,
    /// The invocation as the file writes it (`copy`, `goto_tab:3`,
    /// `publisher.plugin.verb`).
    pub action: String,
    /// Its id (`goto_tab`).
    pub id: String,
    /// The title (the palette's; a plugin's own, cleaned).
    pub title: String,
    /// A plugin's action.
    pub plugin: bool,
    /// The keys in force, defaults first.
    pub keys: Vec<KeyBinding>,
    /// The person's lines change this row: "Reset" has something to do.
    pub changed: bool,
}

/// What recording a key for a row would do ([`KeysModel::record`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recorded {
    /// The key can be used for the row.
    Ok,
    /// The key runs another action of the same list now: the caller asks
    /// "Replace?" ([`replace_question`]) and then calls
    /// [`KeysModel::apply`] with `replace`.
    Conflict {
        /// The other row.
        with: usize,
        /// Its title.
        title: String,
    },
    /// The key cannot be used: why, as a sentence.
    Reserved {
        /// Why.
        why: &'static str,
    },
}

/// What a key press does while the page records ([`KeysModel::press_from_event`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordStep {
    /// A modifier or lock key alone, or a release: keep waiting.
    Wait,
    /// Escape alone: stop recording and change nothing. Escape is bound
    /// through the "Type it" field ([`KeysModel::press_from_text`]).
    Cancel,
    /// A key the config file has no name for: say [`UNNAMED_KEY`] and keep
    /// waiting.
    Unnamed,
    /// The key pressed: pass it to [`KeysModel::record`].
    Got(Press),
}

/// The list a settings row shows ([`super::view::Control::Keys`]).
#[derive(Clone, Debug, PartialEq)]
pub struct KeysView {
    /// Which list the row edits.
    pub list: KeyList,
    /// The model (both lists; the row shows `list`).
    pub model: KeysModel,
}

impl KeysView {
    /// The indices of the rows to draw, in order.
    pub fn rows(&self) -> Vec<usize> {
        self.model.rows_of(self.list)
    }

    /// The keys in force as text ([`KeysModel::text`]).
    pub fn text(&self) -> String {
        self.model.text(self.list)
    }
}

/// The heading of the window's list.
pub const WINDOW_HEADING: &str = "Keys in the window";
/// The heading of the terminal client's list.
pub const CLIENT_HEADING: &str = "Keys after the prefix key in the terminal client";
/// The button that records a key for a row.
pub const RECORD_LABEL: &str = "Add a key";
/// Shown while recording.
pub const RECORDING_HINT: &str = "Press the keys, or Escape to stop.";
/// The field where a key is written instead of pressed (how Escape is
/// bound).
pub const TYPE_IT_LABEL: &str = "Type it";
/// The placeholder of the "Type it" field.
pub const TYPE_IT_PLACEHOLDER: &str = "ctrl+shift+t";
/// The button that removes one key from a row.
pub const REMOVE_LABEL: &str = "Remove";
/// The button that resets one row.
pub const RESET_LABEL: &str = "Reset";
/// The button that resets a whole list.
pub const RESET_ALL_LABEL: &str = "Reset all";
/// The filter field's placeholder.
pub const FILTER_PLACEHOLDER: &str = "Search actions and keys";
/// The mark beside a default key.
pub const DEFAULT_MARK: &str = "default";
/// The mark beside a key from the person's file.
pub const YOURS_MARK: &str = "yours";
/// The line before the keys in force where a shell shows them as text.
pub const KEYS_IN_FORCE: &str = "Keys in force:";
/// Recording a key the config file has no name for.
pub const UNNAMED_KEY: &str = "This key has no name in the config file, so it cannot be bound.";
/// The "Type it" field holds no key.
pub const BAD_WINDOW_KEY: &str =
    "Write a key such as ctrl+shift+t, alt+page_up or f5: modifiers and one key joined by +.";
/// The "Type it" field of the client's list holds no key.
pub const BAD_CLIENT_KEY: &str = "Write one character, such as d or %, or a key such as ctrl+left.";
/// The prefix key cannot be bound after itself.
pub const PREFIX_TWICE: &str =
    "The prefix key pressed twice sends it to the program, so it cannot run an action.";
/// A row that is no longer on the page.
pub const NO_SUCH_ROW: &str = "That action is no longer on the list.";

/// The question before a key moves from one action to another.
pub fn replace_question(key: &str, other: &str, this: &str) -> String {
    format!("{key} runs {other} now. Use it for {this} instead?")
}

/// Titles of the terminal client's own actions
/// ([`CLIENT_ACTION_IDS`]).
const CLIENT_TITLES: &[(&str, &str)] = &[
    ("detach", "Detach"),
    ("rename_session", "Rename Session"),
    ("session_picker", "Switch Session"),
    ("copy_mode", "Copy Mode"),
    ("redraw", "Redraw the Screen"),
    ("key_help", "Key Help"),
    ("monitor_activity", "Watch for Activity"),
    ("monitor_silence", "Watch for Silence"),
    ("open_as_window", "Open in a Window"),
    ("session_programs", "Programs in Control"),
    ("bring_here", "Bring Here\u{2026}"),
];

/// Window actions the terminal client runs that have no default key after
/// the prefix; listed so a key can be given to them.
const CLIENT_WINDOW_IDS: &[&str] = &[
    "move_tab_left",
    "move_tab_right",
    "duplicate_tab",
    "previous_pane",
    "equalize_panes",
    "restore_parked_here",
    "restore_parked_tab",
    "dismiss_parked",
    "job_background",
    "detach_pane",
    "session_end_all",
];

/// Longest title shown, in characters (a plugin's title is its own text).
const MAX_TITLE_CHARS: usize = 80;

/// `text` without control and direction-changing characters, white space
/// joined, cut to [`MAX_TITLE_CHARS`].
fn clean_title(text: &str) -> String {
    let bidi = |c: char| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let kept: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| !bidi(*c))
        .collect();
    kept.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_TITLE_CHARS)
        .collect()
}

/// The title of `action`: the palette's, a plugin's, the client's own, or
/// the built-in's title with the argument.
fn title_of(action: &str, palette: &[crate::action::Entry], registry: &ActionRegistry) -> String {
    if let Some(e) = palette.iter().find(|e| e.action.as_str() == action) {
        return e.title.to_string();
    }
    if let Some(e) = registry
        .dynamic()
        .iter()
        .chain(registry.plugin_entries())
        .find(|e| e.action.as_str() == action)
    {
        let t = clean_title(&e.title);
        if !t.is_empty() {
            return t;
        }
    }
    let (id, arg) = match action.split_once(':') {
        Some((i, a)) => (i, Some(a)),
        None => (action, None),
    };
    if let Some((_, t)) = CLIENT_TITLES.iter().find(|(i, _)| *i == id) {
        return (*t).to_owned();
    }
    match (builtin(id), arg) {
        (Some(spec), None) => spec.title.to_owned(),
        (Some(_), Some(n)) if id == "goto_tab" => format!("Go to Tab {}", clean_title(n)),
        (Some(spec), Some(a)) => format!("{}: {}", spec.title, clean_title(a)),
        (None, _) => clean_title(action),
    }
}

/// One line of the person's table.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Line {
    /// The key as written.
    raw: String,
    /// The key read as the list reads it (`None`: it does not parse).
    press: Option<Press>,
    /// The action as written (`none` included).
    action: String,
}

/// The page's model ([`KeysModel::build`]).
#[derive(Clone, Debug, PartialEq)]
pub struct KeysModel {
    rows: Vec<KeyRow>,
    system: System,
    /// The person's `[keybinds]` lines.
    window_lines: Vec<Line>,
    /// The person's `[client.prefix_keys]` lines.
    client_lines: Vec<Line>,
    /// Which action each chord runs with no `[keybinds]` at all.
    window_defaults: Vec<(Chord, String)>,
    /// [`DEFAULT_PREFIX_KEYS`], read.
    client_defaults: Vec<(Press, String)>,
    /// The client's prefix chord (`None`: turned off).
    prefix: Option<Chord>,
}

impl KeysModel {
    /// The model for `config`, with the plugins' actions (`registry`'s
    /// plugin entries, for titles and checks) and default keys
    /// (`plugin_defaults`), as the window builds its keymap
    /// ([`Keymap::build_with_plugins`]).
    pub fn build(
        config: &Config,
        registry: &ActionRegistry,
        plugin_defaults: &[(String, ActionRef)],
        plugins_known: bool,
    ) -> Self {
        let system = System::current();
        let (keymap, _, _) =
            Keymap::build_with_plugins(&config.keybinds, registry, plugin_defaults, plugins_known);
        let (base, _, _) =
            Keymap::build_with_plugins(&BTreeMap::new(), registry, plugin_defaults, plugins_known);
        let window_lines: Vec<Line> = config
            .keybinds
            .iter()
            .map(|(k, a)| Line {
                raw: k.clone(),
                press: Chord::parse(k).ok().map(Press::Chord),
                action: a.as_str().to_owned(),
            })
            .collect();
        let window_defaults: Vec<(Chord, String)> = base
            .bindings()
            .iter()
            .map(|(c, a)| (*c, a.as_str().to_owned()))
            .collect();
        let client_defaults: Vec<(Press, String)> = DEFAULT_PREFIX_KEYS
            .iter()
            .filter_map(|(k, a)| Some((Press::parse_client(k).ok()?, (*a).to_owned())))
            .collect();
        let client_lines: Vec<Line> = config
            .client
            .prefix_keys
            .iter()
            .map(|(k, a)| Line {
                raw: k.clone(),
                press: Press::parse_client(k).ok(),
                action: a.as_str().to_owned(),
            })
            .collect();
        let prefix = if config.client.prefix_disabled() {
            None
        } else {
            Chord::parse(&config.client.prefix).ok()
        };
        let mut model = Self {
            rows: Vec::new(),
            system,
            window_lines,
            client_lines,
            window_defaults,
            client_defaults,
            prefix,
        };
        let window: Vec<(Press, String)> = keymap
            .bindings()
            .iter()
            .map(|(c, a)| (Press::Chord(*c), a.as_str().to_owned()))
            .collect();
        model.rows = model.window_rows(&window, registry);
        let client = model.client_in_force();
        let client_rows = model.client_rows(&client, registry);
        model.rows.extend(client_rows);
        model
    }

    /// The model for `config` without plugins: bindings to plugin actions
    /// are listed as written.
    pub fn from_config(config: &Config) -> Self {
        Self::build(config, &ActionRegistry::new(), &[], false)
    }

    /// The model for the process's configuration in force and its enabled
    /// plugins, as the settings window opens it. `None` before the
    /// configuration is known.
    pub fn for_process(state: &crate::instance::ProcessState) -> Option<Self> {
        let config = state.config().current()?;
        let contributions = state.with_plugin_bridge(|b| b.contributions());
        let mut registry = ActionRegistry::new();
        let (defaults, known) = match &contributions {
            Some(c) => {
                registry.set_plugin_entries(c.palette.clone());
                (c.keybinds.clone(), c.generation > 0)
            }
            None => (Vec::new(), false),
        };
        Some(Self::build(&config, &registry, &defaults, known))
    }

    fn binding(&self, press: Press, lines: &[Line]) -> KeyBinding {
        KeyBinding {
            press,
            label: press.label(self.system),
            config: press.config().unwrap_or_else(|| press.label(self.system)),
            default: !lines.iter().any(|l| l.press == Some(press)),
        }
    }

    fn window_rows(&self, in_force: &[(Press, String)], registry: &ActionRegistry) -> Vec<KeyRow> {
        let palette = ActionRegistry::builtin_entries();
        let mut actions: Vec<(String, bool)> = palette
            .iter()
            .map(|e| (e.action.as_str().to_owned(), false))
            .collect();
        // Other bound invocations, then plugin actions with keys (or with
        // a default key the person took away, so the row can reset it).
        let bound: Vec<&String> = in_force
            .iter()
            .map(|(_, a)| a)
            .chain(self.window_defaults.iter().map(|(_, a)| a))
            .collect();
        for plugin in [false, true] {
            for a in &bound {
                let namespaced = ActionRef::parse(a).is_ok_and(|r| r.is_namespaced());
                if namespaced == plugin && !actions.iter().any(|(x, _)| x == *a) {
                    actions.push(((*a).clone(), plugin));
                }
            }
        }
        actions
            .into_iter()
            .map(|(action, plugin)| {
                let keys = in_force
                    .iter()
                    .filter(|(_, a)| *a == action)
                    .map(|(p, _)| self.binding(*p, &self.window_lines))
                    .collect();
                self.row(KeyList::Window, action, plugin, keys, &palette, registry)
            })
            .collect()
    }

    /// The client's keys in force, merged as the client merges them.
    fn client_in_force(&self) -> Vec<(Press, String)> {
        let mut out = self.client_defaults.clone();
        for l in &self.client_lines {
            let Some(p) = l.press else {
                continue;
            };
            out.retain(|(q, _)| *q != p);
            if l.action != "none" {
                out.push((p, l.action.clone()));
            }
        }
        out
    }

    fn client_rows(&self, in_force: &[(Press, String)], registry: &ActionRegistry) -> Vec<KeyRow> {
        let palette = ActionRegistry::builtin_entries();
        let mut actions: Vec<String> = Vec::new();
        let mut add = |a: &str| {
            if !actions.iter().any(|x| x == a) {
                actions.push(a.to_owned());
            }
        };
        for (_, a) in DEFAULT_PREFIX_KEYS {
            add(a);
        }
        for a in CLIENT_ACTION_IDS.iter().chain(CLIENT_WINDOW_IDS) {
            add(a);
        }
        for (_, a) in in_force {
            add(a.as_str());
        }
        actions
            .into_iter()
            .map(|action| {
                let keys = in_force
                    .iter()
                    .filter(|(_, a)| *a == action)
                    .map(|(p, _)| self.binding(*p, &self.client_lines))
                    .collect();
                let plugin = ClientAction::parse(&action).is_ok_and(|a| a.id().contains('.'));
                self.row(KeyList::Client, action, plugin, keys, &palette, registry)
            })
            .collect()
    }

    fn row(
        &self,
        list: KeyList,
        action: String,
        plugin: bool,
        keys: Vec<KeyBinding>,
        palette: &[crate::action::Entry],
        registry: &ActionRegistry,
    ) -> KeyRow {
        let changed = self.lines(list).iter().any(|l| {
            l.action == action
                || l.press
                    .and_then(|p| self.default_owner(list, p))
                    .is_some_and(|owner| owner == action)
        });
        KeyRow {
            list,
            id: action
                .split_once(':')
                .map_or(action.as_str(), |(i, _)| i)
                .to_owned(),
            title: title_of(&action, palette, registry),
            action,
            plugin,
            keys,
            changed,
        }
    }

    fn lines(&self, list: KeyList) -> &[Line] {
        match list {
            KeyList::Window => &self.window_lines,
            KeyList::Client => &self.client_lines,
        }
    }

    /// The action `press` runs when the person's file has no line for it.
    fn default_owner(&self, list: KeyList, press: Press) -> Option<&str> {
        match (list, press) {
            (KeyList::Window, Press::Chord(c)) => self
                .window_defaults
                .iter()
                .find(|(d, _)| *d == c)
                .map(|(_, a)| a.as_str()),
            (KeyList::Window, Press::Typed(_)) => None,
            (KeyList::Client, p) => self
                .client_defaults
                .iter()
                .find(|(d, _)| *d == p)
                .map(|(_, a)| a.as_str()),
        }
    }

    /// Every row: the window's list, then the client's.
    pub fn rows(&self) -> &[KeyRow] {
        &self.rows
    }

    /// One row.
    pub fn row_at(&self, row: usize) -> Option<&KeyRow> {
        self.rows.get(row)
    }

    /// The indices of the rows of `list`, in order.
    pub fn rows_of(&self, list: KeyList) -> Vec<usize> {
        (0..self.rows.len())
            .filter(|i| self.rows[*i].list == list)
            .collect()
    }

    /// The row of `action` (as the file writes it) in `list`.
    pub fn find(&self, list: KeyList, action: &str) -> Option<usize> {
        self.rows
            .iter()
            .position(|r| r.list == list && r.action == action)
    }

    /// The system whose rules and key names the model uses.
    pub fn system(&self) -> System {
        self.system
    }

    /// The rows whose title, action or keys contain `text` (case folded),
    /// in order; every row for empty text.
    pub fn filter(&self, text: &str) -> Vec<usize> {
        let q = text.trim().to_lowercase();
        let has = |s: &str| s.to_lowercase().contains(&q);
        (0..self.rows.len())
            .filter(|i| {
                let r = &self.rows[*i];
                q.is_empty()
                    || has(&r.title)
                    || has(&r.action)
                    || r.keys.iter().any(|k| has(&k.label) || has(&k.config))
            })
            .collect()
    }

    /// The keys in force of `list` as text, one action a line
    /// (`Copy: Ctrl+Shift+C, Ctrl+Insert`), for a shell that does not draw
    /// the list yet.
    pub fn text(&self, list: KeyList) -> String {
        self.rows
            .iter()
            .filter(|r| r.list == list && !r.keys.is_empty())
            .map(|r| {
                let keys: Vec<&str> = r.keys.iter().map(|k| k.label.as_str()).collect();
                format!("{}: {}", r.title, keys.join(", "))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// What a key pressed while row `row` records does.
    pub fn press_from_event(&self, row: usize, ev: &KeyEvent) -> RecordStep {
        if ev.kind == KeyEventKind::Release || is_modifier_key(ev.key) {
            return RecordStep::Wait;
        }
        let bound = Modifiers::CTRL.0 | Modifiers::SHIFT.0 | Modifiers::ALT.0 | Modifiers::SUPER.0;
        if ev.key == Key::Named(NamedKey::Escape) && ev.mods.0 & bound == 0 {
            return RecordStep::Cancel;
        }
        let list = self.rows.get(row).map_or(KeyList::Window, |r| r.list);
        let press = match list {
            KeyList::Window => chord_from_event(ev).map(Press::Chord),
            KeyList::Client => client_press_from_event(ev),
        };
        press.map_or(RecordStep::Unnamed, RecordStep::Got)
    }

    /// The key written in row `row`'s "Type it" field.
    pub fn press_from_text(&self, row: usize, text: &str) -> Result<Press, &'static str> {
        match self.rows.get(row).map(|r| r.list) {
            Some(KeyList::Client) => Press::parse_client(text),
            _ => Press::parse_window(text),
        }
    }

    /// Whether `press` can be used for row `row`.
    pub fn record(&self, row: usize, press: Press) -> Recorded {
        let Some(r) = self.rows.get(row) else {
            return Recorded::Reserved { why: NO_SUCH_ROW };
        };
        match (r.list, press) {
            (KeyList::Window, Press::Typed(_)) => {
                return Recorded::Reserved {
                    why: TYPES_A_CHARACTER,
                };
            }
            (KeyList::Window, Press::Chord(c)) => {
                if c.to_config().and_then(|t| Chord::parse(&t).ok()) != Some(c) {
                    return Recorded::Reserved { why: UNNAMED_KEY };
                }
                if let Some(why) = reserved(self.system, &c) {
                    return Recorded::Reserved { why };
                }
            }
            (KeyList::Client, p) => {
                if p.config().and_then(|t| Press::parse_client(&t).ok()) != Some(p) {
                    return Recorded::Reserved { why: UNNAMED_KEY };
                }
                if let (Press::Chord(c), Some(prefix)) = (p, self.prefix)
                    && c.same_key(&prefix)
                {
                    return Recorded::Reserved { why: PREFIX_TWICE };
                }
            }
        }
        for (i, other) in self.rows.iter().enumerate() {
            if i != row && other.list == r.list && other.keys.iter().any(|k| k.press.same(&press)) {
                return Recorded::Conflict {
                    with: i,
                    title: other.title.clone(),
                };
            }
        }
        Recorded::Ok
    }

    /// The edits that give `press` to row `row`. With a conflict, `replace`
    /// takes the key from the other action (every spelling of it);
    /// without, the conflict is returned. A reserved key is returned as
    /// it is. A key the row has already changes nothing.
    pub fn apply(&self, row: usize, press: Press, replace: bool) -> Result<Vec<Edit>, Recorded> {
        match self.record(row, press) {
            Recorded::Ok => {}
            Recorded::Conflict { .. } if replace => {}
            other => return Err(other),
        }
        let r = &self.rows[row];
        if r.keys.iter().any(|k| k.press == press) {
            return Ok(Vec::new());
        }
        let mut edits = Vec::new();
        // Another spelling of the same key keeps running the other action
        // (and on macOS the menu would take it first): it goes too.
        for (i, other) in self.rows.iter().enumerate() {
            if i != row && other.list == r.list {
                for k in &other.keys {
                    if k.press != press && k.press.same(&press) {
                        edits.extend(self.unbind(i, k.press));
                    }
                }
            }
        }
        edits.extend(self.set_edits(r.list, press, &r.action));
        Ok(edits)
    }

    /// The edits that make `press` run `action` in `list`.
    fn set_edits(&self, list: KeyList, press: Press, action: &str) -> Vec<Edit> {
        let raws: Vec<&str> = self
            .lines(list)
            .iter()
            .filter(|l| l.press == Some(press))
            .map(|l| l.raw.as_str())
            .collect();
        if self.default_owner(list, press) == Some(action) {
            // The default gives it: the person's lines go.
            return raws.iter().map(|raw| unset(list, raw)).collect();
        }
        let Some(key) = raws
            .first()
            .map(|s| (*s).to_owned())
            .or_else(|| press.config())
        else {
            return Vec::new();
        };
        let mut edits = vec![set(list, &key, action)];
        edits.extend(raws.iter().skip(1).map(|raw| unset(list, raw)));
        edits
    }

    /// The edits that take `press` away from row `row`: `"none"` where a
    /// default would give the key to an action again, else the person's
    /// lines removed. Nothing for a key the row does not have.
    pub fn unbind(&self, row: usize, press: Press) -> Vec<Edit> {
        let Some(r) = self.rows.get(row) else {
            return Vec::new();
        };
        if !r.keys.iter().any(|k| k.press == press) {
            return Vec::new();
        }
        if self.default_owner(r.list, press).is_some() {
            self.set_edits(r.list, press, "none")
        } else {
            self.lines(r.list)
                .iter()
                .filter(|l| l.press == Some(press))
                .map(|l| unset(r.list, &l.raw))
                .collect()
        }
    }

    /// The edits that give row `row` its default keys again: the person's
    /// lines for its action, and their lines for its default keys
    /// (`"none"` or another action), are removed. Nothing else in the file
    /// changes.
    pub fn reset(&self, row: usize) -> Vec<Edit> {
        let Some(r) = self.rows.get(row) else {
            return Vec::new();
        };
        self.lines(r.list)
            .iter()
            .filter(|l| {
                l.action == r.action
                    || l.press
                        .and_then(|p| self.default_owner(r.list, p))
                        .is_some_and(|owner| owner == r.action)
            })
            .map(|l| unset(r.list, &l.raw))
            .collect()
    }

    /// The edits that remove every line of the person's table for `list`
    /// (and nothing else in the file).
    pub fn reset_all(&self, list: KeyList) -> Vec<Edit> {
        self.lines(list)
            .iter()
            .map(|l| unset(list, &l.raw))
            .collect()
    }
}

fn set(list: KeyList, key: &str, action: &str) -> Edit {
    let mut path: Vec<&str> = list.table().to_vec();
    path.push(key);
    Edit::set_in(&path, Value::String(action.to_owned()))
}

fn unset(list: KeyList, key: &str) -> Edit {
    let mut path: Vec<&str> = list.table().to_vec();
    path.push(key);
    Edit::unset_in(&path)
}

/// The keys in force that a settings row of key bindings shows as text
/// where the shell has no editor yet: the window's list for `keybinds`, the
/// client's for `client.prefix_keys`, built from the row's value (the
/// person's table). `None` for any other row.
pub fn fallback_text(row: &super::SettingRow) -> Option<String> {
    let list = KeyList::of_path(row.path)?;
    let mut config = Config::default();
    if let Some(Value::Table(t)) = &row.current {
        for (k, v) in t {
            let Some(s) = v.as_str() else {
                continue;
            };
            match list {
                KeyList::Window => {
                    if let Ok(a) = ActionRef::parse(s) {
                        config.keybinds.insert(k.clone(), a);
                    }
                }
                KeyList::Client => {
                    if let Ok(a) = ClientAction::parse(s) {
                        config.client.prefix_keys.insert(k.clone(), a);
                    }
                }
            }
        }
    }
    Some(KeysModel::from_config(&config).text(list))
}

/// The first line of the configuration file the program creates when a
/// person opens one that does not exist yet ([`new_config_text`]).
pub const NEW_CONFIG_FIRST_LINE: &str = "# Every line of this file is a comment, so it changes \
     nothing yet. To use a setting, remove the # at the start of its line and of the [section] \
     line above it.";

/// The text of a new configuration file: [`NEW_CONFIG_FIRST_LINE`], a
/// blank line, then the shipped example (`crabitty_config::EXAMPLE_CONFIG`:
/// every key with its default and what it does, and every default key
/// binding) with every line commented out. It loads as an empty file.
pub fn new_config_text() -> String {
    let example = crabitty_config::EXAMPLE_CONFIG;
    let mut out = String::with_capacity(example.len() + 4096);
    out.push_str(NEW_CONFIG_FIRST_LINE);
    out.push_str("\n\n");
    for line in example.lines() {
        let t = line.trim_start();
        if !t.is_empty() && !t.starts_with('#') {
            out.push_str("# ");
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
#[path = "keys_tests.rs"]
mod tests;
