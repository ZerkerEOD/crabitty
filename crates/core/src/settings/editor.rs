//! What the three settings windows share when they draw the key-binding
//! list ([`super::view::Control::Keys`]) and the ordered lists
//! ([`super::view::Control::Ordered`]), so that GTK, AppKit and Win32 only
//! make controls and pass events on:
//!
//! - [`KeyRecorder`]: recording a key for one action. "Add a key" starts
//!   it; every key press of the settings window goes to
//!   [`KeyRecorder::key`] until it says the recording is over; a key that
//!   another action has asks first ([`Step::Ask`], answered with
//!   [`KeyRecorder::answer`]). "Type it" goes through
//!   [`KeyRecorder::typed`] and the same checks.
//! - [`keys_text`]: one row's keys as a person reads them, each marked
//!   default or the person's own.
//! - [`add_choices`] and [`add_value`]: what the "Add" menu of an ordered
//!   list offers, and the item an entry with a field after the colon
//!   (`disk:`, `cmd:`, `plugin:`, `text:`) becomes.
//!
//! Every change is a list of [`Edit`]s, written by the window with
//! `Instance::apply_setting`; the window then builds the model again from
//! the file and draws the list from it.

use crabitty_config::edit::Edit;
use crabitty_vt_core::input::KeyEvent;

use super::keys::{
    DEFAULT_MARK, KeyList, KeyRow, KeysModel, Press, RecordStep, Recorded, UNNAMED_KEY, YOURS_MARK,
    replace_question,
};

/// What the window does after an event of the recorder.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Not recording: the key is the window's as usual.
    Ignored,
    /// Recording goes on (a modifier alone, a release): the key is
    /// swallowed.
    Wait,
    /// Recording goes on, and the window shows this sentence (a key the
    /// file has no name for).
    Note(&'static str),
    /// Recording ended without a change (Escape, "No" to the question).
    Stopped,
    /// The key runs another action: the window asks this question with
    /// "Replace" and "Cancel" and passes the answer to
    /// [`KeyRecorder::answer`]. Keys are swallowed meanwhile.
    Ask(String),
    /// Recording ended: write these edits (none when the action has the
    /// key already).
    Write(Vec<Edit>),
    /// Recording ended: the key cannot be used, for this reason.
    Refused(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    Idle,
    Recording { row: usize },
    Asking { row: usize, press: Press },
}

/// Recording a key for one row of a [`KeysModel`] (see the module
/// documentation). The model is passed to every call: the window rebuilds
/// it after each write, and the row numbers stay those of the model the
/// recording started with until it ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRecorder {
    state: State,
}

impl Default for KeyRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyRecorder {
    /// A recorder that records nothing.
    pub fn new() -> Self {
        Self { state: State::Idle }
    }

    /// The row being recorded for, or asked about.
    pub fn row(&self) -> Option<usize> {
        match self.state {
            State::Idle => None,
            State::Recording { row } | State::Asking { row, .. } => Some(row),
        }
    }

    /// Whether key presses go to the recorder ([`Self::key`]).
    pub fn recording(&self) -> bool {
        matches!(self.state, State::Recording { .. })
    }

    /// Whether a question waits for [`Self::answer`].
    pub fn asking(&self) -> bool {
        matches!(self.state, State::Asking { .. })
    }

    /// "Add a key" on row `row`: the next key pressed is the key. A
    /// recording or a question of another row is dropped.
    pub fn start(&mut self, row: usize) {
        self.state = State::Recording { row };
    }

    /// Stops without a change (the window closed, the page changed).
    pub fn cancel(&mut self) {
        self.state = State::Idle;
    }

    /// A key pressed in the settings window.
    pub fn key(&mut self, model: &KeysModel, ev: &KeyEvent) -> Step {
        match self.state {
            State::Idle => Step::Ignored,
            // The question is open: keys do nothing until it is answered.
            State::Asking { .. } => Step::Wait,
            State::Recording { row } => match model.press_from_event(row, ev) {
                RecordStep::Wait => Step::Wait,
                RecordStep::Cancel => {
                    self.state = State::Idle;
                    Step::Stopped
                }
                RecordStep::Unnamed => Step::Note(UNNAMED_KEY),
                RecordStep::Got(press) => self.offer(model, row, press),
            },
        }
    }

    /// The text of row `row`'s "Type it" field. A recording of another
    /// row ends.
    pub fn typed(&mut self, model: &KeysModel, row: usize, text: &str) -> Step {
        match model.press_from_text(row, text.trim()) {
            Ok(press) => self.offer(model, row, press),
            Err(why) => {
                self.state = State::Idle;
                Step::Refused(why)
            }
        }
    }

    /// The answer to [`Step::Ask`]: `replace` takes the key from the other
    /// action.
    pub fn answer(&mut self, model: &KeysModel, replace: bool) -> Step {
        let State::Asking { row, press } = self.state else {
            return Step::Ignored;
        };
        self.state = State::Idle;
        if !replace {
            return Step::Stopped;
        }
        match model.apply(row, press, true) {
            Ok(edits) => Step::Write(edits),
            Err(Recorded::Reserved { why }) => Step::Refused(why),
            // The list changed under the question: ask again.
            Err(Recorded::Conflict { .. } | Recorded::Ok) => self.offer(model, row, press),
        }
    }

    /// What `press` does for row `row`.
    fn offer(&mut self, model: &KeysModel, row: usize, press: Press) -> Step {
        match model.apply(row, press, false) {
            Ok(edits) => {
                self.state = State::Idle;
                Step::Write(edits)
            }
            Err(Recorded::Reserved { why }) => {
                self.state = State::Idle;
                Step::Refused(why)
            }
            Err(Recorded::Conflict { title, .. }) => {
                let this = model.row_at(row).map_or("", |r| r.title.as_str());
                let key = press.label(model.system());
                self.state = State::Asking { row, press };
                Step::Ask(replace_question(&key, &title, this))
            }
            // `apply` gives `Ok` for a key it accepts.
            Err(Recorded::Ok) => {
                self.state = State::Idle;
                Step::Stopped
            }
        }
    }
}

/// Row `row`'s keys as a person reads them: `Ctrl+Shift+C (default),
/// Ctrl+Insert (yours)`; the word for no key at all when it has none.
pub fn keys_text(row: &KeyRow) -> String {
    if row.keys.is_empty() {
        return NO_KEY.to_owned();
    }
    row.keys
        .iter()
        .map(|k| {
            let mark = if k.default { DEFAULT_MARK } else { YOURS_MARK };
            format!("{} ({mark})", k.label)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// What a row without a key shows.
pub const NO_KEY: &str = "No key";

/// The question before "Reset all" of the window's list.
pub const RESET_ALL_WINDOW_QUESTION: &str =
    "Remove every key you set for the window and go back to the default keys?";
/// The question before "Reset all" of the terminal client's list.
pub const RESET_ALL_CLIENT_QUESTION: &str = "Remove every key you set after the prefix key in \
     the terminal client and go back to the default keys?";
/// The button that answers the "Replace?" question with yes.
pub const REPLACE_LABEL: &str = "Replace";
/// The button that answers a question with no.
pub const CANCEL_LABEL: &str = "Cancel";
/// The title of the window's questions about keys.
pub const KEYS_QUESTION_TITLE: &str = "Key bindings";

/// The question before "Reset all" of `list`.
pub fn reset_all_question(list: KeyList) -> &'static str {
    match list {
        KeyList::Window => RESET_ALL_WINDOW_QUESTION,
        KeyList::Client => RESET_ALL_CLIENT_QUESTION,
    }
}

/// The heading above `list`.
pub fn list_heading(list: KeyList) -> &'static str {
    match list {
        KeyList::Window => super::keys::WINDOW_HEADING,
        KeyList::Client => super::keys::CLIENT_HEADING,
    }
}

/// One entry of an ordered list's "Add" menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddChoice {
    /// What the menu shows: the item's name, or the name with a colon for
    /// an item that takes a part after it (`disk:`).
    pub label: String,
    /// The item as written (`cpu`), or the part before the colon with the
    /// colon (`disk:`) when [`Self::field`] is set.
    pub value: String,
    /// What the small field for the part after the colon asks for
    /// (`Folder`); `None` for an item without one.
    pub field: Option<&'static str>,
}

/// What a field after the colon of `prefix` asks for.
fn field_label(prefix: &str) -> &'static str {
    match prefix {
        "disk:" => "Folder",
        "cmd:" => "Command name",
        "plugin:" => "Plugin id",
        "text:" => "Text",
        _ => "Value",
    }
}

/// `disk:` for the option `disk:PATH` (a colon, then capitals only).
fn option_prefix(option: &str) -> Option<&str> {
    let (kind, arg) = option.split_once(':')?;
    (!arg.is_empty() && arg.bytes().all(|b| b.is_ascii_uppercase()))
        .then_some(&option[..=kind.len()])
}

/// The "Add" menu of an ordered list holding `items`, whose `options` are
/// [`Control::Ordered`](super::view::Control::Ordered)'s: every plain
/// option not on the list yet, in the options' order, and every option
/// that takes a part after its colon (such an item may be there more than
/// once, with other parts).
pub fn add_choices(items: &[String], options: &[String]) -> Vec<AddChoice> {
    options
        .iter()
        .filter_map(|o| match option_prefix(o) {
            Some(prefix) => Some(AddChoice {
                label: prefix.to_owned(),
                value: prefix.to_owned(),
                field: Some(field_label(prefix)),
            }),
            None if items.iter().any(|i| i == o) => None,
            None => Some(AddChoice {
                label: o.clone(),
                value: o.clone(),
                field: None,
            }),
        })
        .collect()
}

/// The item `choice` adds, with `arg` as the part after its colon (cut of
/// spaces at both ends); or the sentence that says what is wrong with it,
/// as the configuration would say it when the file is read.
pub fn add_value(choice: &AddChoice, arg: &str) -> Result<String, String> {
    let value = match choice.field {
        None => choice.value.clone(),
        Some(what) => {
            let arg = arg.trim();
            if arg.is_empty() {
                return Err(format!(
                    "{what}: write the part after \"{}\".",
                    choice.value
                ));
            }
            format!("{}{arg}", choice.value)
        }
    };
    crabitty_config::status_bar::BarItem::parse(&value).map(|_| value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::edit::apply_edits;
    use crabitty_config::{Config, Layer, parse_str};
    use crabitty_vt_core::input::{Key, KeyEventKind, Modifiers, NamedKey};

    fn config(text: &str) -> Config {
        parse_str(text, Layer::User)
            .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
            .config
    }

    fn model() -> KeysModel {
        KeysModel::from_config(&config(""))
    }

    fn press(key: Key, mods: Modifiers) -> KeyEvent {
        KeyEvent {
            key,
            mods,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: String::new(),
        }
    }

    /// The window's row of `action`.
    fn row(m: &KeysModel, action: &str) -> usize {
        m.find(KeyList::Window, action).expect("row")
    }

    /// A key no default binds on any system: Ctrl+Alt+Shift+F9.
    fn free_key() -> KeyEvent {
        press(
            Key::Named(NamedKey::F(9)),
            Modifiers(Modifiers::CTRL.0 | Modifiers::ALT.0 | Modifiers::SHIFT.0),
        )
    }

    // Broken, this shows keys reaching the recorder (and being swallowed)
    // while no "Add a key" was pressed.
    #[test]
    fn an_idle_recorder_lets_every_key_through() {
        let m = model();
        let mut r = KeyRecorder::new();
        assert_eq!(r.key(&m, &free_key()), Step::Ignored);
        assert_eq!(r.row(), None);
        assert!(!r.recording());
    }

    // Broken, this shows a modifier pressed on its way to a chord ending
    // the recording, or Escape binding itself instead of stopping.
    #[test]
    fn modifiers_wait_and_escape_stops() {
        let m = model();
        let at = row(&m, "copy");
        let mut r = KeyRecorder::new();
        r.start(at);
        assert!(r.recording());
        assert_eq!(r.row(), Some(at));
        let shift = press(Key::Named(NamedKey::LeftShift), Modifiers::SHIFT);
        assert_eq!(r.key(&m, &shift), Step::Wait);
        assert!(r.recording());
        let esc = press(Key::Named(NamedKey::Escape), Modifiers::NONE);
        assert_eq!(r.key(&m, &esc), Step::Stopped);
        assert!(!r.recording());
        assert_eq!(r.key(&m, &free_key()), Step::Ignored);
    }

    // Broken, this shows a free chord not written for the action, or the
    // recorder still taking keys after it wrote one.
    #[test]
    fn a_free_chord_is_written_at_once() {
        let m = model();
        let at = row(&m, "copy");
        let mut r = KeyRecorder::new();
        r.start(at);
        let Step::Write(edits) = r.key(&m, &free_key()) else {
            panic!("a write");
        };
        assert!(!edits.is_empty());
        assert!(!r.recording() && !r.asking());
        // The written file binds the key to the action.
        let text = apply_edits("", &edits).unwrap_or_else(|e| panic!("{e}"));
        let after = KeysModel::from_config(&config(&text));
        let keys = &after.rows()[row(&after, "copy")].keys;
        assert!(keys.iter().any(|k| !k.default), "{keys:?}");
    }

    // Broken, this shows a key of another action silently moved without
    // the question, or "Cancel" changing the file.
    #[test]
    fn a_used_key_asks_and_cancel_changes_nothing() {
        let m = model();
        let paste = row(&m, "paste");
        let copy = row(&m, "copy");
        let Some(key) = m.rows()[paste].keys.first().map(|k| k.config.clone()) else {
            panic!("paste has a default key");
        };
        let mut r = KeyRecorder::new();
        let Step::Ask(q) = r.typed(&m, copy, &key) else {
            panic!("a question");
        };
        assert!(q.contains(&m.rows()[paste].title), "{q}");
        assert!(r.asking());
        // Keys are held while the question is open.
        assert_eq!(r.key(&m, &free_key()), Step::Wait);
        assert_eq!(r.answer(&m, false), Step::Stopped);
        assert!(!r.asking() && r.row().is_none());
        // Yes moves it.
        let _ = r.typed(&m, copy, &key);
        let Step::Write(edits) = r.answer(&m, true) else {
            panic!("a write");
        };
        assert!(!edits.is_empty());
    }

    // Broken, this shows a key the file cannot name, or nonsense typed in
    // "Type it", being written anyway.
    #[test]
    fn bad_text_is_refused_with_a_sentence() {
        let m = model();
        let at = row(&m, "copy");
        let mut r = KeyRecorder::new();
        let Step::Refused(why) = r.typed(&m, at, "ctrl+nonsense+") else {
            panic!("refused");
        };
        assert!(!why.is_empty());
        assert!(r.row().is_none());
    }

    // Broken, this shows a row's keys without their marks, or an empty
    // text for an action without a key.
    #[test]
    fn keys_are_marked_default_or_yours() {
        let m = KeysModel::from_config(&config("[keybinds]\n\"ctrl+alt+shift+f9\" = \"copy\"\n"));
        let text = keys_text(&m.rows()[row(&m, "copy")]);
        assert!(text.contains(&format!("({DEFAULT_MARK})")), "{text}");
        assert!(text.contains(&format!("({YOURS_MARK})")), "{text}");
        let none = m
            .rows()
            .iter()
            .find(|r| r.keys.is_empty())
            .expect("a row without a key");
        assert_eq!(keys_text(none), NO_KEY);
    }

    fn options() -> Vec<String> {
        crabitty_config::status_bar::ITEM_NAMES
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    }

    // Broken, this shows an item offered twice, or the items that take a
    // part after the colon missing from the menu once one is listed.
    #[test]
    fn the_add_menu_offers_what_is_not_there_yet() {
        let items = vec!["cpu".to_owned(), "disk:/".to_owned()];
        let c = add_choices(&items, &options());
        assert!(!c.iter().any(|c| c.value == "cpu"));
        assert!(c.iter().any(|c| c.value == "memory" && c.field.is_none()));
        let disk = c.iter().find(|c| c.value == "disk:").expect("disk");
        assert_eq!(disk.field, Some("Folder"));
        for prefix in ["cmd:", "plugin:", "text:"] {
            assert!(
                c.iter().any(|c| c.value == prefix && c.field.is_some()),
                "{prefix}"
            );
        }
    }

    // Broken, this shows an empty part after the colon, or one the file
    // refuses, reaching the file.
    #[test]
    fn a_field_after_the_colon_is_checked() {
        let c = add_choices(&[], &options());
        let disk = c.iter().find(|c| c.value == "disk:").expect("disk");
        assert!(add_value(disk, "  ").is_err());
        assert_eq!(add_value(disk, " / ").as_deref(), Ok("disk:/"));
        let cmd = c.iter().find(|c| c.value == "cmd:").expect("cmd");
        assert!(add_value(cmd, "has space").is_err());
        let cpu = c.iter().find(|c| c.value == "cpu").expect("cpu");
        assert_eq!(add_value(cpu, "ignored").as_deref(), Ok("cpu"));
    }
}
