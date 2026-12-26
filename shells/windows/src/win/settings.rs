//! The settings window (daily-driver spec 12): Win32 standard controls
//! generated from the core's [`SettingsModel`] through
//! `crate::settings_ui`. Built when first opened, never at start-up;
//! Per-Monitor v2 aware (fonts and layout follow `WM_DPICHANGED`); writes
//! through the lossless editor. The common controls follow the system
//! light theme only (spec 12.1: dark controls need undocumented APIs).
//!
//! The rows are the core's for this system (a setting that does nothing
//! on Windows has none). Each shows the core's hint line (where the value
//! comes from, when a change applies), wrapped beside the control, and
//! under its help a note (`settings_ui::note_text`): the value in use
//! where it differs from the stored one, why the setting has no effect
//! now, and why Reset is off (Reset is then there and greyed). The
//! process builds the notes from what it knows ([`Input::model`]) and
//! builds them again when this window becomes active and they changed.
//!
//! The **Plugins** page (plugins spec 9.5) starts with the installed
//! plugins in the same row layout (`crate::plugin_view::plugin_rows`): a
//! row per plugin with its trust badge, state, problems and last log lines
//! and an enable check box (writing `plugins.disabled` and telling the
//! bridge), then a row per grant with how and when it was given and
//! **Revoke** (through the process's `PluginAdmin`; the plugin is
//! reloaded with the smaller set). Type-checked from Linux only (the owner's Phase 4 Windows
//! checklist).
//!
//! The two key-binding lists and the status bar's ordered lists are drawn
//! under their row's help. A key list has a filter, "Reset all" after a
//! question, and per action its keys (a key's button removes it), "Add a
//! key", "Type it…" (a small dialog with a field) and "Reset". While "Add
//! a key" records, the window itself has the keyboard, so its key
//! messages come here and go to the recorder; Escape stops it. An ordered
//! list has its items with "Up", "Down" and "Remove", and an "Add" choice
//! with a field for the part after a colon (greyed for an item without
//! one).
//!
//! The questions of the key lists ("Type it…", "Reset all", the question
//! when a key is taken) run after the state's borrow is released ([`Op`]):
//! during their modal loop the window's own messages, the posted rebuild
//! among them, reach it as usual.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use crabitty_config::edit::Edit;
use crabitty_core::settings::editor::{self, AddChoice, KeyRecorder, Step};
use crabitty_core::settings::keys::{self as keys_words, KeyList, KeysModel, KeysView, Press};
use crabitty_core::settings::{OrderedOp, SettingsModel, ValueKind};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::UI::WindowsAndMessaging::{
    WM_ACTIVATE, WM_COMMAND, WM_DESTROY, WM_DPICHANGED, WM_KEYDOWN, WM_KEYUP, WM_MOUSEWHEEL,
    WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WS_OVERLAPPEDWINDOW,
};

use super::sys::ui::{self, Font, Kind};
use super::sys::{self, Window, WindowClass, WindowProc};
use crate::plugin_view::{self, PluginRowKind};
use crate::settings_ui::{self, Control};

/// The process's grants and logs for the Plugins page.
pub(crate) type Admin = Rc<RefCell<Box<dyn crabitty_plugin_ui::PluginAdmin>>>;
use crate::{geometry, mouse, shellexec};

/// What the window is built from (the process's `Instance`).
#[derive(Clone, Debug)]
pub(crate) struct Input {
    /// `Instance::settings_model_with`: the rows of this system for the
    /// configuration in force, each value's source read from the files,
    /// with the notes of the facts the process gathered.
    pub model: SettingsModel,
    /// `Instance::user_config_path`: the file the window writes and the
    /// "Open config file" button opens.
    pub user_config: Option<PathBuf>,
    /// Theme names for the picker.
    pub themes: Vec<String>,
    /// The process's shared state: saving `theme` here drops the session's
    /// theme choice (the palette's `set_theme`).
    pub process: crabitty_core::instance::ProcessState,
    /// Grants and logs (the Plugins page).
    pub admin: Admin,
    /// `plugins.disabled` in force.
    pub disabled: Vec<String>,
}

pub(crate) const ID_SEARCH: u16 = 10;
pub(crate) const ID_PAGES: u16 = 11;
pub(crate) const ID_OPEN: u16 = 12;
const ID_STATUS: u16 = 13;
const ID_INSTALL: u16 = 14;
const ID_ROWS: u16 = 1000;
/// The first id of the key lists' and ordered lists' controls.
const ID_EXTRA: u16 = 30000;
/// Posted to the window to build its rows again (`rebuild_later`).
const WM_REBUILD: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 0x31;
/// An ordered list's buttons.
const ORDERED_UP: &str = "Up";
const ORDERED_DOWN: &str = "Down";
const ORDERED_REMOVE: &str = "Remove";
const ORDERED_ADD: &str = "Add";

// Notification codes (Microsoft Learn: EN_CHANGE, EN_KILLFOCUS,
// LBN_SELCHANGE, CBN_SELCHANGE, BN_CLICKED).
const EN_CHANGE: u16 = 0x0300;
const EN_KILLFOCUS: u16 = 0x0200;
const LBN_SELCHANGE: u16 = 1;
const CBN_SELCHANGE: u16 = 1;
const BN_CLICKED: u16 = 0;

struct RowCtl {
    path: &'static str,
    kind: ValueKind,
    options: Vec<String>,
    text: String,
    title: Option<HWND>,
    hint: Option<HWND>,
    /// The hint line's text (`view::hint`), wrapped by `layout`.
    hint_text: String,
    control: Option<HWND>,
    reset: Option<HWND>,
    help: Option<HWND>,
    help_lines: Vec<String>,
    /// The note under the help (`settings_ui::note_text`): the value in
    /// use, why the setting has no effect now, why Reset is off.
    note: Option<HWND>,
    /// Its text, wrapped by `layout`.
    note_text: String,
    /// A Plugins-page row (plugin or grant), not a settings key.
    plugin: Option<PluginRowKind>,
    /// A key list or an ordered list under the help.
    below: Below,
}

/// One action of a key list: its title, its three buttons ("Add a key",
/// "Type it…", "Reset"), and its keys' buttons (or the "No key" text)
/// with their text's length in characters.
struct KeyRowCtl {
    title: Option<HWND>,
    buttons: [Option<HWND>; 3],
    keys: Vec<(Option<HWND>, usize)>,
}

/// The controls of a key list or an ordered list under a row's help.
#[derive(Default)]
enum Below {
    #[default]
    None,
    Keys {
        list: KeyList,
        heading: Option<HWND>,
        filter: Option<HWND>,
        reset_all: Option<HWND>,
        open_file: Option<HWND>,
        note: Option<HWND>,
        /// The actions.
        rows: Vec<KeyRowCtl>,
    },
    Ordered {
        items: Vec<[Option<HWND>; 4]>,
        add: Option<[Option<HWND>; 3]>,
    },
}

impl Below {
    /// Every control, for destroying and fonts.
    fn controls(&self) -> Vec<HWND> {
        let mut out = Vec::new();
        match self {
            Self::None => {}
            Self::Keys {
                heading,
                filter,
                reset_all,
                open_file,
                note,
                rows,
                ..
            } => {
                out.extend([*heading, *filter, *reset_all, *open_file, *note]);
                for r in rows {
                    out.push(r.title);
                    out.extend(r.buttons.iter().copied());
                    out.extend(r.keys.iter().map(|(k, _)| *k));
                }
            }
            Self::Ordered { items, add } => {
                for i in items {
                    out.extend(i.iter().copied());
                }
                if let Some(a) = add {
                    out.extend(a.iter().copied());
                }
            }
        }
        out.into_iter().flatten().collect()
    }
}

/// What a control of a key list or an ordered list does.
#[derive(Clone, Debug)]
enum Extra {
    Record(KeyList, String),
    Type(KeyList, String),
    Remove(KeyList, String, Press),
    Reset(KeyList, String),
    ResetAll(KeyList),
    Filter(KeyList),
    OpenFile,
    Ordered(&'static str, OrderedOp),
    /// The choice of what to add changed: the field shows or hides.
    AddChoice(&'static str),
    Add(&'static str),
}

/// The control of a settings row that has the keyboard, kept while the rows
/// are built again: the configuration is read again shortly after every
/// saved change, when the person may be typing in the next field already.
struct Typing {
    path: &'static str,
    /// In the "Add" field of the row's list, with the entry chosen beside
    /// it; else in the row's own control.
    adding: Option<Option<usize>>,
    /// What was typed and is not saved yet.
    text: Option<String>,
    selection: (usize, usize),
}

/// A question asked after the state's borrow is released.
pub(crate) enum Op {
    /// "Type it…" for row `at` of `list`, with the field's label.
    TypeIt(KeyList, usize, String),
    /// "Reset all" of a key list.
    ResetAll(KeyList),
    /// The key is taken: replace it? (`list`: the list recorded for.)
    Ask(Option<KeyList>, String),
}

/// The window state.
pub(crate) struct Settings {
    user_config: Option<PathBuf>,
    themes: Vec<String>,
    process: crabitty_core::instance::ProcessState,
    admin: Admin,
    disabled: Vec<String>,
    model: SettingsModel,
    pages: Vec<(&'static str, String)>,
    page: usize,
    query: String,
    dpi: u32,
    font: Option<Font>,
    bold: Option<Font>,
    search: Option<HWND>,
    page_list: Option<HWND>,
    open: Option<HWND>,
    status: Option<HWND>,
    rows: Vec<RowCtl>,
    scroll: i32,
    content: i32,
    /// The key lists' model (`None` before the configuration is known).
    keys: Option<KeysModel>,
    /// "Add a key" in progress, or its question.
    recorder: KeyRecorder,
    /// Translates the window's key messages while "Add a key" records.
    key_translator: crate::keys::KeyTranslator,
    /// Each key list's filter text.
    key_filters: HashMap<KeyList, String>,
    /// A sentence under a key list, until the next recording.
    key_note: Option<(KeyList, String)>,
    /// What each key list's and ordered list's control does, by id.
    extra: HashMap<u16, Extra>,
    /// Each ordered list's choice, field and what the choice offers.
    adds: HashMap<&'static str, (HWND, HWND, Vec<AddChoice>)>,
    /// The filter that had the keyboard before a rebuild.
    refocus: Option<KeyList>,
    /// A rebuild was posted and has not run yet.
    rebuild_posted: bool,
    /// Told when the window becomes the active window again (the process
    /// builds the rows' notes again from the facts then).
    on_activate: Option<Box<dyn Fn()>>,
}

/// Registers the window class.
pub(crate) fn register() -> windows::core::Result<WindowClass<Settings>> {
    WindowClass::register(&format!("{}.Settings", crabitty_brand::APP_ID))
}

/// Creates and shows the window.
pub(crate) fn open(class: &WindowClass<Settings>, input: Input) -> Option<Window<Settings>> {
    let Input {
        model,
        user_config,
        themes,
        process,
        admin,
        disabled,
    } = input;
    let mut pages: Vec<(&'static str, String)> = model
        .pages_with_plugins()
        .into_iter()
        .map(|p| (p.id, p.title))
        .collect();
    if !pages.iter().any(|(id, _)| *id == "plugins") {
        pages.push(("plugins", "Plugins".to_owned()));
    }
    let state = Settings {
        user_config,
        themes,
        process,
        admin,
        disabled,
        model,
        pages,
        page: 0,
        query: String::new(),
        dpi: geometry::BASE_DPI,
        font: None,
        bold: None,
        search: None,
        page_list: None,
        open: None,
        status: None,
        rows: Vec::new(),
        scroll: 0,
        content: 0,
        keys: None,
        recorder: KeyRecorder::new(),
        key_translator: crate::keys::KeyTranslator::default(),
        key_filters: HashMap::new(),
        key_note: None,
        extra: HashMap::new(),
        adds: HashMap::new(),
        refocus: None,
        rebuild_posted: false,
        on_activate: None,
    };
    let title = format!("{} Settings", crabitty_brand::PRODUCT_NAME);
    let win = class
        .create(
            &title,
            WS_OVERLAPPEDWINDOW,
            windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE(0),
            state,
        )
        .ok()?;
    let hwnd = win.hwnd;
    let dpi = sys::dpi_for_window(hwnd);
    let s = geometry::scale_for_dpi(dpi).0;
    sys::set_window_rect(hwnd, 0, 0, (860.0 * s) as i32, (640.0 * s) as i32, false);
    win.with(|st, _| st.build(hwnd));
    sys::show(hwnd);
    sys::shell::foreground(hwnd);
    Some(win)
}

impl Settings {
    fn scale(&self) -> f32 {
        geometry::scale_for_dpi(self.dpi).0
    }

    /// Creates the fixed controls.
    fn build(&mut self, hwnd: HWND) {
        self.dpi = sys::dpi_for_window(hwnd);
        self.fonts();
        self.search = ui::child(hwnd, Kind::Edit, ID_SEARCH, "", [0; 4]);
        self.page_list = ui::child(hwnd, Kind::List, ID_PAGES, "", [0; 4]);
        self.open = ui::child(hwnd, Kind::Button, ID_OPEN, "Open config file", [0; 4]);
        self.status = ui::child(hwnd, Kind::Label, ID_STATUS, "", [0; 4]);
        if let Some(l) = self.page_list {
            let titles: Vec<String> = self.pages.iter().map(|(_, t)| t.clone()).collect();
            ui::list_fill(l, &titles, Some(self.page));
        }
        self.apply_fonts();
        self.rebuild(hwnd);
    }

    fn fonts(&mut self) {
        self.font = ui::message_font(self.dpi, 1.0, false);
        self.bold = ui::message_font(self.dpi, 1.0, true);
    }

    fn apply_fonts(&self) {
        let Some(f) = &self.font else { return };
        for h in [self.search, self.page_list, self.open, self.status]
            .into_iter()
            .flatten()
        {
            ui::set_font(h, f.0);
        }
    }

    /// Calls `f` whenever the window becomes the active window again.
    pub(crate) fn set_on_activate(&mut self, f: Box<dyn Fn()>) {
        self.on_activate = Some(f);
    }

    /// [`refresh`](Self::refresh) when `input` shows something else than
    /// the window does; nothing while "Add a key" records (its keys go to
    /// this window) or when all is as shown, so that coming back to the
    /// window does not rebuild the control under the pointer for nothing.
    pub(crate) fn refresh_if_changed(&mut self, hwnd: HWND, input: Input) {
        let same = input.model == self.model
            && input.user_config == self.user_config
            && input.themes == self.themes
            && input.disabled == self.disabled;
        if same || self.recorder.recording() {
            return;
        }
        self.refresh(hwnd, input);
    }

    /// The model was rebuilt (a reload): rows again with current values.
    pub(crate) fn refresh(&mut self, hwnd: HWND, input: Input) {
        self.model = input.model;
        self.user_config = input.user_config;
        self.themes = input.themes;
        self.disabled = input.disabled;
        self.rebuild(hwnd);
    }

    fn clear_rows(&mut self) {
        for r in self.rows.drain(..) {
            for h in [r.title, r.hint, r.control, r.reset, r.help, r.note]
                .into_iter()
                .flatten()
                .chain(r.below.controls())
            {
                ui::destroy(h);
            }
        }
        self.extra.clear();
        self.adds.clear();
    }

    /// A new id for a control of a key list or an ordered list, doing
    /// `what`.
    fn extra_id(&mut self, what: Extra) -> u16 {
        let id = ID_EXTRA.saturating_add(u16::try_from(self.extra.len()).unwrap_or(u16::MAX));
        self.extra.insert(id, what);
        id
    }

    /// The controls of key list `kv` (placed by `layout`).
    fn key_list(&mut self, hwnd: HWND, kv: &KeysView) -> Below {
        let list = kv.list;
        let m = &kv.model;
        let filter_text = self.key_filters.get(&list).cloned().unwrap_or_default();
        let heading = ui::child(hwnd, Kind::Label, 0, editor::list_heading(list), [0; 4]);
        let id = self.extra_id(Extra::Filter(list));
        let filter = ui::child(hwnd, Kind::Edit, id, &filter_text, [0; 4]);
        let id = self.extra_id(Extra::ResetAll(list));
        let reset_all = ui::child(hwnd, Kind::Button, id, keys_words::RESET_ALL_LABEL, [0; 4]);
        let id = self.extra_id(Extra::OpenFile);
        let open_file = ui::child(hwnd, Kind::Button, id, "Open config file", [0; 4]);
        let recording = self
            .recorder
            .recording()
            .then(|| self.recorder.row())
            .flatten();
        let recording_here = recording
            .and_then(|i| m.row_at(i))
            .is_some_and(|r| r.list == list);
        let note_text = if recording_here {
            keys_words::RECORDING_HINT.to_owned()
        } else {
            match &self.key_note {
                Some((l, t)) if *l == list => t.clone(),
                _ => String::new(),
            }
        };
        let note = ui::child(hwnd, Kind::Label, 0, &note_text, [0; 4]);
        let hits = m.filter(&filter_text);
        let mut rows = Vec::new();
        for i in kv.rows().into_iter().filter(|i| hits.contains(i)) {
            let Some(row) = m.row_at(i) else { continue };
            let title = ui::child(hwnd, Kind::Label, 0, &row.title, [0; 4]);
            let record_text = if recording == Some(i) {
                keys_words::RECORDING_HINT
            } else {
                keys_words::RECORD_LABEL
            };
            let id = self.extra_id(Extra::Record(list, row.action.clone()));
            let record = ui::child(hwnd, Kind::Button, id, record_text, [0; 4]);
            let id = self.extra_id(Extra::Type(list, row.action.clone()));
            let typed = ui::child(
                hwnd,
                Kind::Button,
                id,
                &format!("{}\u{2026}", keys_words::TYPE_IT_LABEL),
                [0; 4],
            );
            let id = self.extra_id(Extra::Reset(list, row.action.clone()));
            let reset = ui::child(hwnd, Kind::Button, id, keys_words::RESET_LABEL, [0; 4]);
            if let Some(b) = reset {
                ui::enable(b, row.changed);
            }
            let mut keys = Vec::new();
            if row.keys.is_empty() {
                let none = ui::child(hwnd, Kind::Label, 0, editor::NO_KEY, [0; 4]);
                keys.push((none, editor::NO_KEY.chars().count()));
            }
            for k in &row.keys {
                let mark = if k.default {
                    keys_words::DEFAULT_MARK
                } else {
                    keys_words::YOURS_MARK
                };
                // The button removes the key: it says so with its cross.
                let text = format!("{} ({mark}) \u{d7}", k.label);
                let id = self.extra_id(Extra::Remove(list, row.action.clone(), k.press));
                let b = ui::child(hwnd, Kind::Button, id, &text, [0; 4]);
                keys.push((b, text.chars().count()));
            }
            rows.push(KeyRowCtl {
                title,
                buttons: [record, typed, reset],
                keys,
            });
        }
        Below::Keys {
            list,
            heading,
            filter,
            reset_all,
            open_file,
            note,
            rows,
        }
    }

    /// The controls of the ordered list `path` (placed by `layout`).
    fn ordered_list(
        &mut self,
        hwnd: HWND,
        path: &'static str,
        items: &[String],
        options: &[String],
    ) -> Below {
        let last = items.len().saturating_sub(1);
        let mut rows = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            let label = ui::child(hwnd, Kind::Label, 0, item, [0; 4]);
            let mut buttons = [None; 3];
            for (slot, (text, op, enabled)) in buttons.iter_mut().zip([
                (ORDERED_UP, OrderedOp::Up(i), i > 0),
                (ORDERED_DOWN, OrderedOp::Down(i), i < last),
                (ORDERED_REMOVE, OrderedOp::Remove(i), true),
            ]) {
                let id = self.extra_id(Extra::Ordered(path, op));
                *slot = ui::child(hwnd, Kind::Button, id, text, [0; 4]);
                if let Some(b) = *slot {
                    ui::enable(b, enabled);
                }
            }
            rows.push([label, buttons[0], buttons[1], buttons[2]]);
        }
        let choices = editor::add_choices(items, options);
        let add = (!choices.is_empty()).then(|| {
            let id = self.extra_id(Extra::AddChoice(path));
            let pick = ui::child(hwnd, Kind::Combo, id, "", [0; 4]);
            let labels: Vec<String> = choices.iter().map(|c| c.label.clone()).collect();
            if let Some(p) = pick {
                ui::combo_fill(p, &labels, Some(0));
            }
            let field = ui::child(hwnd, Kind::Edit, 0, "", [0; 4]);
            let id = self.extra_id(Extra::Add(path));
            let button = ui::child(hwnd, Kind::Button, id, ORDERED_ADD, [0; 4]);
            if let (Some(p), Some(f)) = (pick, field) {
                self.adds.insert(path, (p, f, choices.clone()));
            }
            [pick, field, button]
        });
        self.show_add_field(path);
        Below::Ordered { items: rows, add }
    }

    /// Creates the controls of the rows shown (page or search).
    fn rebuild(&mut self, hwnd: HWND) {
        // A rebuild now serves any one that was asked for; a later ask
        // posts again (a posted rebuild that a modal loop of another
        // window dropped must not stop every later one).
        self.rebuild_posted = false;
        let typing = self.typing();
        self.clear_rows();
        let page = self
            .pages
            .get(self.page)
            .map_or("appearance", |(id, _)| *id);
        let rows: Vec<_> = settings_ui::visible_rows(&self.model, page, &self.query)
            .into_iter()
            .cloned()
            .collect();
        let (font, bold) = (
            self.font.as_ref().map(|f| f.0),
            self.bold.as_ref().map(|f| f.0),
        );
        if page == "plugins" && self.query.trim().is_empty() {
            self.plugin_rows(hwnd, font, bold);
        }
        let first = self.rows.len();
        self.keys = KeysModel::for_process(&self.process);
        for (i, row) in rows.iter().enumerate() {
            let i = first + i;
            let view = match &self.keys {
                Some(k) => settings_ui::row_view_keys(row, k, &self.themes),
                None => settings_ui::row_view_ordered(row, &self.themes),
            };
            let id = ID_ROWS + (i as u16) * 2;
            let title = ui::child(hwnd, Kind::Label, 0, &view.title, [0; 4]);
            let hint = ui::child(hwnd, Kind::Label, 0, &view.hint, [0; 4]);
            let below = match &view.control {
                Control::Keys(kv) => self.key_list(hwnd, kv),
                Control::Ordered { items, options } => {
                    self.ordered_list(hwnd, row.path, items, options)
                }
                _ => Below::None,
            };
            let (control, options, text) = match &view.control {
                Control::Toggle(on) => {
                    let h = ui::child(hwnd, Kind::Check, id, "", [0; 4]);
                    if let Some(h) = h {
                        ui::set_checked(h, *on);
                    }
                    (h, Vec::new(), String::new())
                }
                Control::Choice {
                    options,
                    labels,
                    selected,
                } => {
                    let h = ui::child(hwnd, Kind::Combo, id, "", [0; 4]);
                    if let Some(h) = h {
                        // Labels shown; `options` (the values) written.
                        ui::combo_fill(h, labels, *selected);
                    }
                    (h, options.clone(), String::new())
                }
                Control::Edit(t) => (
                    ui::child(hwnd, Kind::Edit, id, t, [0; 4]),
                    Vec::new(),
                    t.clone(),
                ),
                // Drawn under the help (`ordered_list`): no control here.
                Control::Ordered { .. } => (None, Vec::new(), String::new()),
                Control::ReadOnly(t) => (
                    ui::child(hwnd, Kind::ReadOnly, 0, t, [0; 4]),
                    Vec::new(),
                    t.clone(),
                ),
                // Drawn under the help (`key_list`): no control here.
                Control::Keys(_) => (None, Vec::new(), String::new()),
                // No editor here: the button opens the file (the help
                // text says why).
                Control::OpenConfig => (
                    ui::child(hwnd, Kind::Button, id, "Open config file", [0; 4]),
                    Vec::new(),
                    String::new(),
                ),
            };
            // Reset is there, greyed, where the row says why it is off
            // (the note line beside it says so).
            let reset = (view.can_reset || view.reset_reason.is_some())
                .then(|| ui::child(hwnd, Kind::Button, id + 1, "Reset", [0; 4]))
                .flatten();
            if let Some(b) = reset {
                ui::enable(b, view.can_reset);
            }
            let help = (!view.help.is_empty())
                .then(|| ui::child(hwnd, Kind::Label, 0, "", [0; 4]))
                .flatten();
            // Readable under the help, not a tooltip: the value in use,
            // why the setting has no effect now, why Reset is off.
            let note_text = settings_ui::note_text(&view);
            let note = (!note_text.is_empty())
                .then(|| ui::child(hwnd, Kind::Label, 0, "", [0; 4]))
                .flatten();
            for h in [hint, control, reset, help, note]
                .into_iter()
                .flatten()
                .chain(below.controls())
            {
                if let Some(f) = font {
                    ui::set_font(h, f);
                }
            }
            if let (Some(t), Some(b)) = (title, bold) {
                ui::set_font(t, b);
            }
            if let (
                Below::Keys {
                    heading: Some(h), ..
                },
                Some(b),
            ) = (&below, bold)
            {
                ui::set_font(*h, b);
            }
            self.rows.push(RowCtl {
                path: row.path,
                kind: row.kind.clone(),
                options,
                text,
                title,
                hint,
                hint_text: view.hint.clone(),
                control,
                reset,
                help,
                help_lines: vec![view.help.clone()],
                note,
                note_text,
                plugin: None,
                below,
            });
        }
        // The place stays across a rebuild after a change (layout keeps it
        // in range); a new page or search starts at the top.
        self.layout(hwnd);
        self.after_rebuild(hwnd, typing);
    }

    /// The control of a settings row that has the keyboard now.
    fn typing(&self) -> Option<Typing> {
        let h = ui::focused()?;
        if let Some((path, (pick, field, _))) = self.adds.iter().find(|(_, (_, f, _))| *f == h) {
            return Some(Typing {
                path,
                adding: Some(ui::combo_selected(*pick)),
                text: Some(ui::text(*field)),
                selection: ui::selection(*field),
            });
        }
        let r = self
            .rows
            .iter()
            .find(|r| r.plugin.is_none() && r.control == Some(h))?;
        let text = ui::text(h);
        Some(Typing {
            path: r.path,
            adding: None,
            // A drop-down's text is its entry, not something typed.
            text: (r.options.is_empty() && text != r.text).then_some(text),
            selection: ui::selection(h),
        })
    }

    /// Gives the keyboard back to the control of the same setting, with
    /// what was typed and is not saved yet. A page that does not show the
    /// setting keeps nothing.
    fn go_on_typing(&self, t: Typing) {
        let field = if let Some(chosen) = t.adding {
            let Some((pick, field, _)) = self.adds.get(t.path) else {
                return;
            };
            if let Some(at) = chosen {
                ui::combo_select(*pick, at);
                self.show_add_field(t.path);
            }
            *field
        } else {
            let row = self
                .rows
                .iter()
                .find(|r| r.plugin.is_none() && r.path == t.path);
            let Some(h) = row.and_then(|r| r.control) else {
                return;
            };
            h
        };
        if let Some(text) = &t.text {
            ui::set_text(field, text);
        }
        ui::focus(field);
        ui::select(field, t.selection);
    }

    /// Gives the keyboard back after a rebuild: to the window itself while
    /// "Add a key" records (its key messages come here), else to the
    /// filter that had it, else to the setting that had it.
    fn after_rebuild(&mut self, hwnd: HWND, typing: Option<Typing>) {
        if self.recorder.recording() {
            ui::focus(hwnd);
            return;
        }
        let Some(list) = self.refocus.take() else {
            if let Some(t) = typing {
                self.go_on_typing(t);
            }
            return;
        };
        let field = self.rows.iter().find_map(|r| match &r.below {
            Below::Keys {
                list: l,
                filter: Some(f),
                ..
            } if *l == list => Some(*f),
            _ => None,
        });
        if let Some(f) = field {
            ui::focus(f);
            ui::set_caret_end(f);
        }
    }

    /// The installed plugins' rows at the top of the Plugins page.
    fn plugin_rows(&mut self, hwnd: HWND, font: Option<HFONT>, bold: Option<HFONT>) {
        let Some(c) = self.process.with_plugin_bridge(|b| b.contributions()) else {
            return;
        };
        let entries = {
            let admin = self.admin.borrow();
            let process = &self.process;
            let logs = |id: &str| {
                process
                    .with_plugin_bridge(|b| b.log_tail(id))
                    .unwrap_or_default()
            };
            let view = crabitty_plugin_ui::WithLogs {
                inner: admin.as_ref(),
                logs: &logs,
            };
            crabitty_plugin_ui::page::entries(&c.plugins, &self.disabled, &view)
        };
        // Spec 9.5: Install from file… (the same installer path as
        // `+plugin install FILE`).
        let install = ui::child(
            hwnd,
            Kind::Button,
            ID_INSTALL,
            "Install from file\u{2026}",
            [0; 4],
        );
        let label = ui::child(hwnd, Kind::Label, 0, "Install a plugin", [0; 4]);
        for h in [install].into_iter().flatten() {
            if let Some(f) = font {
                ui::set_font(h, f);
            }
        }
        if let (Some(t), Some(b)) = (label, bold) {
            ui::set_font(t, b);
        }
        self.rows.push(RowCtl {
            path: "",
            kind: ValueKind::Bool,
            options: Vec::new(),
            text: String::new(),
            title: label,
            hint: None,
            hint_text: String::new(),
            control: install,
            reset: None,
            help: None,
            help_lines: Vec::new(),
            note: None,
            note_text: String::new(),
            plugin: None,
            below: Below::None,
        });
        for row in plugin_view::plugin_rows(&entries) {
            let id = ID_ROWS + (self.rows.len() as u16) * 2;
            let title = ui::child(hwnd, Kind::Label, 0, &row.title, [0; 4]);
            let hint = ui::child(hwnd, Kind::Label, 0, &row.hint, [0; 4]);
            let (control, reset) = match &row.kind {
                PluginRowKind::Plugin {
                    enabled,
                    restartable,
                    ..
                } => {
                    let h = ui::child(hwnd, Kind::Check, id, "Enabled", [0; 4]);
                    if let Some(h) = h {
                        ui::set_checked(h, *enabled);
                    }
                    let restart = restartable
                        .then(|| ui::child(hwnd, Kind::Button, id + 1, "Restart", [0; 4]))
                        .flatten();
                    (h, restart)
                }
                PluginRowKind::Grant { revocable, .. } => {
                    let b = ui::child(hwnd, Kind::Button, id + 1, "Revoke", [0; 4]);
                    if let Some(b) = b {
                        ui::enable(b, *revocable);
                    }
                    (None, b)
                }
            };
            let help = (!row.help.is_empty())
                .then(|| ui::child(hwnd, Kind::Label, 0, "", [0; 4]))
                .flatten();
            for h in [hint, control, reset, help].into_iter().flatten() {
                if let Some(f) = font {
                    ui::set_font(h, f);
                }
            }
            if let (Some(t), Some(b)) = (title, bold) {
                ui::set_font(t, b);
            }
            self.rows.push(RowCtl {
                path: "",
                kind: ValueKind::Bool,
                options: Vec::new(),
                text: String::new(),
                title,
                hint,
                hint_text: row.hint.clone(),
                control,
                reset,
                help,
                help_lines: vec![row.help.clone()],
                note: None,
                note_text: String::new(),
                plugin: Some(row.kind.clone()),
                below: Below::None,
            });
        }
    }

    /// A Plugins-page row was used.
    fn plugin_command(&mut self, hwnd: HWND, kind: PluginRowKind, reset: bool, ctl: HWND) {
        match kind {
            PluginRowKind::Plugin { id, .. } if !reset => {
                let on = ui::checked(ctl);
                let list = crabitty_plugin_ui::page::disabled_after(&self.disabled, &id, on);
                let value = crabitty_config::edit::Value::Array(
                    list.iter()
                        .cloned()
                        .map(crabitty_config::edit::Value::String)
                        .collect(),
                );
                self.apply(Edit::set("plugins.disabled", value));
                self.disabled = list;
                self.process.with_plugin_bridge(|b| b.set_enabled(&id, on));
            }
            PluginRowKind::Plugin {
                id,
                restartable: true,
                ..
            } if reset => {
                // Spec 4.7: Restart (or "Enable again" after repeated
                // failures).
                self.process.with_plugin_bridge(|b| b.resume(&id));
                self.status("Restarting");
                self.rebuild(hwnd);
            }
            PluginRowKind::Grant {
                id,
                capability,
                revocable: true,
            } if reset => {
                let result = self.admin.borrow_mut().revoke(&id, &capability);
                match result {
                    Ok(true) if !self.disabled.contains(&id) => {
                        // The host restarts it with the smaller set (spec 7.2).
                        self.process.with_plugin_bridge(|b| b.grants_changed());
                        self.status("Revoked");
                    }
                    Ok(_) => self.status("Revoked"),
                    Err(e) => self.status(&format!("Not revoked: {e}")),
                }
                self.rebuild(hwnd);
            }
            _ => {}
        }
    }

    /// "Install from file…": pick a package, stage it with the installer's
    /// checks (signature, key pinning), ask the downgrade and key-change
    /// questions, then the install consent (plugins spec 7.2, 7.5, 9.5).
    fn install_from_file(&mut self, hwnd: HWND) {
        let Some(path) = sys::dialogs::pick_package(hwnd) else {
            return;
        };
        let Some(layout) = crabitty_plugin_package::store::Layout::platform() else {
            self.status("Not installed: there is no plugin store (no home directory)");
            return;
        };
        let allow = self
            .model
            .row("plugins.allow_untrusted")
            .and_then(|r| r.current.clone().or_else(|| r.default.clone()))
            .is_some_and(|v| matches!(v, crabitty_config::edit::Value::Boolean(true)));
        let mut f = match crabitty_plugin_ui::install::FileInstall::stage(layout, &path, allow) {
            Ok(f) => f,
            Err(e) => {
                self.status(&format!("Not installed: {e}"));
                return;
            }
        };
        use crabitty_plugin_ui::install::Step;
        loop {
            match f.next() {
                Step::AlreadyInstalled => {
                    self.status("This version is installed already.");
                    return;
                }
                Step::Confirm(c) => {
                    let (heading, detail, accept) = c.text();
                    if sys::dialogs::confirm(hwnd, "Install a plugin", heading, detail, accept) {
                        f.confirm(c);
                    } else {
                        self.status("Not installed");
                        return;
                    }
                }
                Step::Consent(consent) => {
                    let Some(class) = super::plugin_dialogs::consent_class() else {
                        self.status("Not installed: the consent window could not be created");
                        return;
                    };
                    let process = self.process.clone();
                    let status = self.status;
                    let model = consent.clone();
                    let say = move |text: &str| {
                        if let Some(s) = status {
                            ui::set_text(s, text);
                        }
                    };
                    let answer: super::plugin_dialogs::Answer = Box::new(move |ticked| {
                        let Some(ticked) = ticked else {
                            say("Not installed");
                            return;
                        };
                        let caps: Vec<_> =
                            model.granted(&ticked).into_iter().map(|(c, _)| c).collect();
                        match f.commit(&caps) {
                            Ok(what) => {
                                process.with_plugin_bridge(|b| b.grants_changed());
                                say(&format!("Installed {what}"));
                            }
                            Err(e) => say(&format!("Not installed: {e}")),
                        }
                    });
                    if super::plugin_dialogs::open_install(&class, &consent, answer).is_none() {
                        self.status("Not installed: the consent window could not be created");
                    }
                    return;
                }
            }
        }
    }

    /// Places every control for the client size and DPI.
    fn layout(&mut self, hwnd: HWND) {
        let (w, h) = sys::client_size(hwnd);
        let scale = self.scale();
        let f = settings_ui::frame(w as i32, h as i32, scale);
        for (c, r) in [
            (self.search, f.search),
            (self.page_list, f.pages),
            (self.open, f.open_file),
            (self.status, f.status),
        ] {
            if let Some(c) = c {
                ui::place(c, r);
            }
        }
        let (line, avg) = match &self.font {
            Some(font) => (ui::line_height(hwnd, font), ui::avg_char_width(hwnd, font)),
            None => (16, 7),
        };
        let chars = ((f.panel[2] - 24) / avg.max(1)).max(20) as usize;
        // The hint wraps in the left column, beside the control.
        let hint_chars = (settings_ui::hint_width(f.panel[2], scale) / avg.max(1)).max(10) as usize;
        let wrapped = |text: &str, n: usize| {
            if text.is_empty() {
                Vec::new()
            } else {
                settings_ui::wrap(text, n)
            }
        };
        let mut counts = Vec::with_capacity(self.rows.len());
        for r in &mut self.rows {
            let help = wrapped(&r.help_lines.join(" "), chars);
            if let Some(h) = r.help {
                ui::set_text(h, &help.join("\r\n"));
            }
            let hint = wrapped(&r.hint_text, hint_chars);
            if let Some(h) = r.hint {
                ui::set_text(h, &hint.join("\r\n"));
            }
            let note = wrapped(&r.note_text, chars);
            if let Some(h) = r.note {
                ui::set_text(h, &note.join("\r\n"));
            }
            counts.push((hint.len(), help.len(), note.len()));
        }
        // The key lists and ordered lists, laid out first for their
        // heights.
        let below_w = settings_ui::below_width(f.panel[2], scale);
        let pad = (settings_ui::keys_metrics::KEY_PAD as f32 * scale).round() as i32;
        let blocks: Vec<Vec<(HWND, [i32; 4])>> = self
            .rows
            .iter()
            .map(|r| below_places(&r.below, below_w, line, avg, pad, scale))
            .collect();
        let heights: Vec<i32> = self
            .rows
            .iter()
            .map(|r| below_height(&r.below, below_w, line, avg, pad, scale))
            .collect();
        let lines: Vec<settings_ui::RowLines> = counts
            .iter()
            .zip(&heights)
            .map(|(&(hint, help, note), &below)| settings_ui::RowLines {
                hint,
                help,
                note,
                below,
            })
            .collect();
        let (rects, total) = settings_ui::rows_of(f.panel[2], line, &lines, scale);
        self.content = total;
        self.scroll = self.scroll.clamp(0, (total - f.panel[3]).max(0));
        let (px, py, pb) = (
            f.panel[0],
            f.panel[1] - self.scroll,
            f.panel[1] + f.panel[3],
        );
        for ((r, rr), block) in self.rows.iter().zip(rects).zip(blocks) {
            let inner = block.into_iter().map(|(c, b)| {
                (
                    Some(c),
                    [b[0] + rr.below[0], b[1] + rr.below[1], b[2], b[3]],
                )
            });
            for (c, mut rect) in [
                (r.title, rr.title),
                (r.hint, rr.hint),
                (r.control, rr.control),
                (r.reset, rr.reset),
                (r.help, rr.help),
                (r.note, rr.note),
            ]
            .into_iter()
            .chain(inner)
            {
                let Some(c) = c else { continue };
                rect[0] += px;
                rect[1] += py;
                let visible = rect[1] >= f.panel[1] && rect[1] + rect[3] <= pb;
                ui::place(
                    c,
                    if visible {
                        rect
                    } else {
                        [-10_000, -10_000, rect[2], rect[3]]
                    },
                );
            }
        }
    }

    fn status(&self, text: &str) {
        if let Some(s) = self.status {
            ui::set_text(s, text);
        }
    }

    /// Writes one edit to the user file and reports the outcome in the
    /// status line (spec 12.4): the core's `apply_edits_to`, which
    /// `Instance::apply_setting` runs for `Instance::user_config_path`
    /// (lossless, atomic, validated, one retry when another writer saved
    /// in between). The config watcher delivers the reload.
    fn apply(&mut self, e: Edit) {
        let Some(path) = self.user_config.clone() else {
            self.status("The config file location is not known");
            return;
        };
        let theme = e.path == ["theme"];
        match crabitty_core::instance::apply_edits_to(&path, &[e]) {
            Ok(()) => {
                // The saved theme replaces the session's choice (as
                // `Instance::apply_setting` does).
                if theme {
                    self.process.config().set_theme(None);
                }
                self.status("Saved");
            }
            Err(err) => self.status(&err.to_string()),
        }
    }

    /// Writes `edits` to the user file at once (as [`apply`](Self::apply)
    /// does one); nothing to write changes nothing.
    fn apply_all(&mut self, edits: Vec<Edit>) {
        if edits.is_empty() {
            return;
        }
        let Some(path) = self.user_config.clone() else {
            self.status("The config file location is not known");
            return;
        };
        match crabitty_core::instance::apply_edits_to(&path, &edits) {
            Ok(()) => self.status("Saved"),
            Err(err) => self.status(&err.to_string()),
        }
    }

    /// "Open config file": the core brings the user file up to date first
    /// (`prepare_config_file`: made from this system's reference when
    /// missing; the settings and default keys it does not mention yet
    /// added as comments, every line that is there kept as it is), then
    /// it opens with its default application. When that fails, its
    /// sentence goes to the status line and the file is opened anyway.
    fn open_config(&self, hwnd: HWND) {
        match self.user_config.clone() {
            Some(p) if shellexec::open_file_allowed(&p) => {
                if let Err(e) = crabitty_core::settings::reference::prepare_config_file(&p) {
                    self.status(&e.to_string());
                }
                open_in_editor(hwnd, &p);
            }
            _ => self.status("The config file location is not known"),
        }
    }

    fn command(&mut self, hwnd: HWND, id: u16, code: u16, ctl: HWND, deferred: &mut Vec<Op>) {
        match (id, code) {
            (ID_SEARCH, EN_CHANGE) => {
                self.query = ui::text(ctl);
                self.scroll = 0;
                self.rebuild(hwnd);
            }
            (ID_PAGES, LBN_SELCHANGE) => {
                if let Some(i) = ui::list_selected(ctl) {
                    self.page = i;
                    self.scroll = 0;
                    self.recorder.cancel();
                    self.key_note = None;
                    self.query.clear();
                    if let Some(s) = self.search {
                        ui::set_text(s, "");
                    }
                    self.rebuild(hwnd);
                }
            }
            (ID_OPEN, BN_CLICKED) => self.open_config(hwnd),
            (ID_INSTALL, BN_CLICKED) => self.install_from_file(hwnd),
            (id, code) if id >= ID_EXTRA => {
                if let Some(what) = self.extra.get(&id).cloned() {
                    self.extra_command(hwnd, what, code, ctl, deferred);
                }
            }
            (id, code) if id >= ID_ROWS => {
                let i = usize::from((id - ID_ROWS) / 2);
                let reset = (id - ID_ROWS) % 2 == 1;
                let Some(r) = self.rows.get(i) else { return };
                if let Some(kind) = r.plugin.clone() {
                    if code == BN_CLICKED {
                        self.plugin_command(hwnd, kind, reset, ctl);
                    }
                    return;
                }
                let Some(row) = self.model.row(r.path).cloned() else {
                    return;
                };
                if !reset && code == BN_CLICKED && row.read_only_reason().is_some() {
                    self.open_config(hwnd);
                    return;
                }
                let edit = if reset && code == BN_CLICKED {
                    Some(row.reset())
                } else if reset {
                    None
                } else {
                    match (&r.kind, code) {
                        (ValueKind::Bool, BN_CLICKED) => {
                            Some(row.set(crabitty_config::edit::Value::Boolean(ui::checked(ctl))))
                        }
                        (_, CBN_SELCHANGE) if !r.options.is_empty() => ui::combo_selected(ctl)
                            .and_then(|i| r.options.get(i))
                            .map(|v| row.set(crabitty_config::edit::Value::String(v.clone()))),
                        (_, EN_KILLFOCUS) => {
                            let t = ui::text(ctl);
                            if t == r.text {
                                None
                            } else {
                                match settings_ui::parse_input(&r.kind, &t) {
                                    Ok(Some(v)) => Some(row.set(v)),
                                    Ok(None) => Some(row.reset()),
                                    Err(m) => {
                                        self.status(&format!("{}: {m}", r.path));
                                        None
                                    }
                                }
                            }
                        }
                        _ => None,
                    }
                };
                if let Some(e) = edit {
                    if let Some(r) = self.rows.get_mut(i) {
                        r.text = ui::text(ctl);
                    }
                    self.apply(e);
                }
            }
            _ => {}
        }
    }
}

impl Settings {
    /// A control of a key list or an ordered list was used.
    fn extra_command(
        &mut self,
        hwnd: HWND,
        what: Extra,
        code: u16,
        ctl: HWND,
        deferred: &mut Vec<Op>,
    ) {
        match what {
            Extra::Filter(list) => {
                if code == EN_CHANGE {
                    self.key_filters.insert(list, ui::text(ctl));
                    self.refocus = Some(list);
                    self.rebuild_later(hwnd);
                }
            }
            Extra::AddChoice(path) => {
                if code == CBN_SELCHANGE {
                    self.show_add_field(path);
                }
            }
            _ if code != BN_CLICKED => {}
            Extra::OpenFile => self.open_config(hwnd),
            Extra::Record(list, action) => {
                let Some(at) = self.key_row(list, &action) else {
                    return;
                };
                self.key_note = None;
                if self.recorder.recording() && self.recorder.row() == Some(at) {
                    self.recorder.cancel();
                } else {
                    self.recorder.start(at);
                    self.key_translator.reset();
                }
                self.rebuild_later(hwnd);
            }
            Extra::Type(list, action) => {
                let Some(at) = self.key_row(list, &action) else {
                    return;
                };
                let title = self
                    .keys
                    .as_ref()
                    .and_then(|m| m.row_at(at))
                    .map(|r| r.title.clone())
                    .unwrap_or_default();
                let label = format!("{title}: {}", keys_words::TYPE_IT_PLACEHOLDER);
                deferred.push(Op::TypeIt(list, at, label));
            }
            Extra::Remove(list, action, press) => {
                let edits = self
                    .keys
                    .as_ref()
                    .and_then(|m| Some(m.unbind(m.find(list, &action)?, press)))
                    .unwrap_or_default();
                self.apply_all(edits);
            }
            Extra::Reset(list, action) => {
                let edits = self
                    .keys
                    .as_ref()
                    .and_then(|m| Some(m.reset(m.find(list, &action)?)))
                    .unwrap_or_default();
                self.apply_all(edits);
            }
            Extra::ResetAll(list) => deferred.push(Op::ResetAll(list)),
            Extra::Ordered(path, op) => self.write_ordered(path, &op),
            Extra::Add(path) => {
                let Some((pick, field, choices)) = self.adds.get(path).cloned() else {
                    return;
                };
                let Some(choice) = ui::combo_selected(pick).and_then(|i| choices.get(i)) else {
                    return;
                };
                match editor::add_value(choice, &ui::text(field)) {
                    Ok(v) => self.write_ordered(path, &OrderedOp::Add(v)),
                    Err(why) => self.status(&why),
                }
            }
        }
    }

    /// Shows the field for the part after the colon when the chosen item
    /// of ordered list `path` has one, with what it asks for.
    fn show_add_field(&self, path: &'static str) {
        let Some((pick, field, choices)) = self.adds.get(path) else {
            return;
        };
        let what = ui::combo_selected(*pick)
            .and_then(|i| choices.get(i))
            .and_then(|c| c.field);
        ui::enable(*field, what.is_some());
        ui::set_text(*field, "");
    }

    /// Builds the rows again from a later turn of the loop: a control
    /// whose notification is being handled must not be destroyed under
    /// it.
    fn rebuild_later(&mut self, hwnd: HWND) {
        // One at a time: typing in a filter asks for a rebuild per key,
        // and the one that runs reads the filter as it is then.
        if !self.rebuild_posted {
            self.rebuild_posted = sys::post_message(sys::hwnd_raw(hwnd), WM_REBUILD);
        }
    }

    /// The row of `action` in `list` of the model in force.
    fn key_row(&self, list: KeyList, action: &str) -> Option<usize> {
        self.keys.as_ref()?.find(list, action)
    }

    /// Writes `op` on the ordered list `path`.
    fn write_ordered(&mut self, path: &str, op: &OrderedOp) {
        let edit = self.model.row(path).map(|r| r.ordered_edit(op));
        match edit {
            Some(Ok(e)) => self.apply_all(vec![e]),
            Some(Err(why)) => self.status(why),
            None => {}
        }
    }

    /// A key message while "Add a key" records: to the recorder, and no
    /// further.
    fn recorded_key(&mut self, hwnd: HWND, wparam: WPARAM, lparam: LPARAM, deferred: &mut Vec<Op>) {
        let events = super::window::translate_key_message(&mut self.key_translator, wparam, lparam);
        for k in events {
            let Some(m) = self.keys.as_ref() else { return };
            let list = self
                .recorder
                .row()
                .and_then(|i| m.row_at(i))
                .map(|r| r.list);
            let step = self.recorder.key(m, &k.event);
            self.key_step(hwnd, list, step, deferred);
            if !self.recorder.recording() {
                return;
            }
        }
    }

    /// Does what the recorder said; `list` is the list of the action it
    /// was recording for.
    fn key_step(&mut self, hwnd: HWND, list: Option<KeyList>, step: Step, deferred: &mut Vec<Op>) {
        match step {
            Step::Ignored | Step::Wait => {}
            Step::Note(text) => {
                if let Some(list) = list {
                    self.key_note = Some((list, text.to_owned()));
                }
                self.rebuild_later(hwnd);
            }
            Step::Stopped => {
                self.key_note = None;
                self.rebuild_later(hwnd);
            }
            Step::Ask(question) => deferred.push(Op::Ask(list, question)),
            Step::Write(edits) => {
                self.key_note = None;
                self.apply_all(edits);
                self.rebuild_later(hwnd);
            }
            Step::Refused(why) => {
                if let Some(list) = list {
                    self.key_note = Some((list, why.to_owned()));
                }
                self.rebuild_later(hwnd);
            }
        }
    }
}

/// The text width of a key button of `chars` characters, with room
/// around it.
fn key_width(chars: usize, avg: i32, pad: i32) -> i32 {
    i32::try_from(chars)
        .unwrap_or(i32::MAX / 2)
        .saturating_mul(avg.max(1))
        .saturating_add(pad)
}

/// Where the controls of `below` go, inside its part of the row.
fn below_places(
    below: &Below,
    width: i32,
    line: i32,
    avg: i32,
    pad: i32,
    scale: f32,
) -> Vec<(HWND, [i32; 4])> {
    let mut out = Vec::new();
    let mut put = |c: &Option<HWND>, r: [i32; 4]| {
        if let Some(c) = c {
            out.push((*c, r));
        }
    };
    match below {
        Below::None => {}
        Below::Keys {
            heading,
            filter,
            reset_all,
            open_file,
            note,
            rows,
            ..
        } => {
            let widths: Vec<Vec<i32>> = rows
                .iter()
                .map(|r| {
                    r.keys
                        .iter()
                        .map(|(_, n)| key_width(*n, avg, pad))
                        .collect()
                })
                .collect();
            let (b, _) = settings_ui::key_block(width, line, &widths, scale);
            put(heading, b.heading);
            put(filter, b.filter);
            put(reset_all, b.reset_all);
            put(open_file, b.open_file);
            put(note, b.note);
            for (row, rr) in rows.iter().zip(&b.rows) {
                put(&row.title, rr.title);
                for (c, r) in row.buttons.iter().zip(rr.buttons) {
                    put(c, r);
                }
                for ((c, _), r) in row.keys.iter().zip(&rr.keys) {
                    put(c, *r);
                }
            }
        }
        Below::Ordered { items, add } => {
            let (b, _) = settings_ui::ordered_block(width, items.len(), add.is_some(), scale);
            for (cs, rs) in items.iter().zip(&b.items) {
                for (c, r) in cs.iter().zip(rs) {
                    put(c, *r);
                }
            }
            if let (Some(cs), Some(rs)) = (add, b.add) {
                for (c, r) in cs.iter().zip(rs) {
                    put(c, r);
                }
            }
        }
    }
    out
}

/// The height of `below`'s part of the row.
fn below_height(below: &Below, width: i32, line: i32, avg: i32, pad: i32, scale: f32) -> i32 {
    match below {
        Below::None => 0,
        Below::Keys { rows, .. } => {
            let widths: Vec<Vec<i32>> = rows
                .iter()
                .map(|r| {
                    r.keys
                        .iter()
                        .map(|(_, n)| key_width(*n, avg, pad))
                        .collect()
                })
                .collect();
            settings_ui::key_block(width, line, &widths, scale).1
        }
        Below::Ordered { items, add } => {
            settings_ui::ordered_block(width, items.len(), add.is_some(), scale).1
        }
    }
}

/// Opens the config file in its default application.
#[cfg(not(test))]
fn open_in_editor(hwnd: HWND, path: &std::path::Path) {
    let _ = sys::shell::open_file(hwnd, path);
}

/// The tests run on a desktop nobody watches: what would open is noted
/// for them to read ([`take_opened`]), and no editor starts.
#[cfg(test)]
fn open_in_editor(_hwnd: HWND, path: &std::path::Path) {
    OPENED.with(|o| o.borrow_mut().push(path.to_path_buf()));
}

#[cfg(test)]
thread_local! {
    static OPENED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

/// The files "Open config file" opened on this thread since the last call.
#[cfg(test)]
pub(crate) fn take_opened() -> Vec<PathBuf> {
    OPENED.with(|o| std::mem::take(&mut *o.borrow_mut()))
}

impl WindowProc for Settings {
    type Deferred = Op;

    fn message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        deferred: &mut Vec<Op>,
    ) -> Option<LRESULT> {
        match msg {
            WM_SIZE => {
                self.layout(hwnd);
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                self.dpi = geometry::dpi_from_wparam(wparam.0);
                self.fonts();
                self.apply_fonts();
                let r = sys::dpi_changed_rect(lparam);
                sys::set_window_rect(
                    hwnd,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    true,
                );
                self.rebuild(hwnd);
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let delta = mouse::wheel_delta(wparam.0);
                let step = (48.0 * self.scale()) as i32;
                self.scroll -= i32::from(delta.signum()) * step;
                self.layout(hwnd);
                Some(LRESULT(0))
            }
            WM_REBUILD => {
                self.rebuild_posted = false;
                self.rebuild(hwnd);
                Some(LRESULT(0))
            }
            // The low word is WA_INACTIVE (0) when another window takes
            // over; the default handling (focus) runs either way.
            WM_ACTIVATE => {
                if wparam.0 & 0xFFFF != 0
                    && let Some(f) = &self.on_activate
                {
                    f();
                }
                None
            }
            // "Add a key": the window has the keyboard while it records.
            WM_KEYDOWN | WM_SYSKEYDOWN if self.recorder.recording() => {
                self.recorded_key(hwnd, wparam, lparam, deferred);
                Some(LRESULT(0))
            }
            WM_KEYUP | WM_SYSKEYUP if self.recorder.recording() => {
                let _ =
                    super::window::translate_key_message(&mut self.key_translator, wparam, lparam);
                Some(LRESULT(0))
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as u16;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
                let ctl = sys::hwnd_from_raw(lparam.0);
                if !ctl.is_invalid() {
                    self.command(hwnd, id, code, ctl, deferred);
                }
                Some(LRESULT(0))
            }
            WM_DESTROY => {
                self.clear_rows();
                None
            }
            _ => None,
        }
    }

    /// The key lists' questions, with the state not borrowed while they
    /// are open; what the answer starts may ask the next one.
    fn run_deferred(state: &RefCell<Self>, hwnd: HWND, op: Op) {
        let mut queue = vec![op];
        while let Some(op) = queue.pop() {
            match op {
                Op::TypeIt(list, at, label) => {
                    let Some(text) =
                        sys::dialogs::ask_text(hwnd, keys_words::TYPE_IT_LABEL, &label, "")
                    else {
                        continue;
                    };
                    let Ok(mut s) = state.try_borrow_mut() else {
                        continue;
                    };
                    let s = &mut *s;
                    let Some(m) = s.keys.as_ref() else { continue };
                    let step = s.recorder.typed(m, at, &text);
                    s.key_step(hwnd, Some(list), step, &mut queue);
                }
                Op::ResetAll(list) => {
                    let yes = sys::dialogs::confirm(
                        hwnd,
                        editor::KEYS_QUESTION_TITLE,
                        keys_words::RESET_ALL_LABEL,
                        editor::reset_all_question(list),
                        keys_words::RESET_ALL_LABEL,
                    );
                    let Ok(mut s) = state.try_borrow_mut() else {
                        continue;
                    };
                    if yes {
                        s.recorder.cancel();
                        let edits = s
                            .keys
                            .as_ref()
                            .map(|m| m.reset_all(list))
                            .unwrap_or_default();
                        s.apply_all(edits);
                        s.rebuild_later(hwnd);
                    }
                }
                Op::Ask(list, question) => {
                    let replace = sys::dialogs::confirm(
                        hwnd,
                        editor::KEYS_QUESTION_TITLE,
                        editor::KEYS_QUESTION_TITLE,
                        &question,
                        editor::REPLACE_LABEL,
                    );
                    let Ok(mut s) = state.try_borrow_mut() else {
                        continue;
                    };
                    let s = &mut *s;
                    let next = match s.keys.as_ref() {
                        Some(m) => s.recorder.answer(m, replace),
                        None => {
                            s.recorder.cancel();
                            Step::Stopped
                        }
                    };
                    s.key_step(hwnd, list, next, &mut queue);
                }
            }
        }
    }
}

/// One settings row as the window shows it, read back from its controls
/// (a wrapped text joined again with spaces).
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct RowShown {
    /// The title.
    pub title: String,
    /// The hint line.
    pub hint: String,
    /// The note under the help (empty when there is none).
    pub note: String,
    /// The control and its id.
    pub control: Option<HWND>,
    /// The control's id (`WM_COMMAND`).
    pub id: u16,
    /// What each entry of a drop-down writes, in its order.
    pub options: Vec<String>,
    /// Reset: `None` when absent, else whether it takes input.
    pub reset: Option<bool>,
}

/// What the tests read back from a settings window and the ids they press.
#[cfg(test)]
impl Settings {
    /// The settings row `path` as shown on the page or search in force.
    pub(crate) fn row_shown(&self, path: &str) -> Option<RowShown> {
        let at = self
            .rows
            .iter()
            .position(|r| r.plugin.is_none() && !r.path.is_empty() && r.path == path)?;
        let r = &self.rows[at];
        let read = |h: Option<HWND>| {
            h.map(ui::text)
                .unwrap_or_default()
                .replace("\r\n", " ")
                .trim()
                .to_owned()
        };
        Some(RowShown {
            title: read(r.title),
            hint: read(r.hint),
            note: read(r.note),
            control: r.control,
            id: ID_ROWS + (at as u16) * 2,
            options: r.options.clone(),
            reset: r.reset.map(ui::enabled),
        })
    }

    /// The settings rows shown (page or search), by key.
    pub(crate) fn paths_shown(&self) -> Vec<&'static str> {
        self.rows
            .iter()
            .filter(|r| r.plugin.is_none() && !r.path.is_empty())
            .map(|r| r.path)
            .collect()
    }

    /// The search field.
    pub(crate) fn search_field(&self) -> Option<HWND> {
        self.search
    }

    /// The pages, by id, in the list's order.
    pub(crate) fn page_ids(&self) -> Vec<&'static str> {
        self.pages.iter().map(|(id, _)| *id).collect()
    }

    /// The "Open config file" button at the foot of the window.
    pub(crate) fn open_button(&self) -> Option<HWND> {
        self.open
    }
    /// The index of page `id` in the page list.
    pub(crate) fn page_of(&self, id: &str) -> Option<usize> {
        self.pages.iter().position(|(p, _)| *p == id)
    }

    /// The page list box.
    pub(crate) fn page_list(&self) -> Option<HWND> {
        self.page_list
    }

    /// The status line's text.
    pub(crate) fn status_text(&self) -> String {
        self.status.map(ui::text).unwrap_or_default()
    }

    /// Whether "Add a key" records.
    pub(crate) fn recording(&self) -> bool {
        self.recorder.recording()
    }

    /// The id of the key list's control doing `what` ("record", "type",
    /// "reset") for `action` of the window's list.
    pub(crate) fn key_control(&self, what: &str, action: &str) -> Option<u16> {
        self.extra.iter().find_map(|(id, x)| {
            let hit = match (what, x) {
                ("record", Extra::Record(KeyList::Window, a))
                | ("type", Extra::Type(KeyList::Window, a))
                | ("reset", Extra::Reset(KeyList::Window, a)) => a == action,
                _ => false,
            };
            hit.then_some(*id)
        })
    }

    /// The texts shown for `action` of the window's key list: its title,
    /// its three buttons and its keys (or "No key"), as read back.
    pub(crate) fn key_row_texts(&self, action: &str) -> Vec<String> {
        let Some(title) = self
            .keys
            .as_ref()
            .and_then(|m| m.find(KeyList::Window, action).and_then(|i| m.row_at(i)))
            .map(|r| r.title.clone())
        else {
            return Vec::new();
        };
        for r in &self.rows {
            if let Below::Keys {
                list: KeyList::Window,
                rows,
                ..
            } = &r.below
            {
                for k in rows {
                    if k.title.map(ui::text).as_deref() == Some(title.as_str()) {
                        let mut out = vec![title.clone()];
                        out.extend(k.buttons.iter().flatten().map(|b| ui::text(*b)));
                        out.extend(k.keys.iter().filter_map(|(b, _)| b.map(ui::text)));
                        return out;
                    }
                }
            }
        }
        Vec::new()
    }

    /// The number of actions the window's key list shows.
    pub(crate) fn key_rows_shown(&self) -> usize {
        self.rows
            .iter()
            .map(|r| match &r.below {
                Below::Keys {
                    list: KeyList::Window,
                    rows,
                    ..
                } => rows.len(),
                _ => 0,
            })
            .sum()
    }

    /// The ordered list `path` as shown: each item's text with whether
    /// "Up", "Down" and "Remove" take input, and the id of each button.
    pub(crate) fn ordered_rows(&self, path: &str) -> Vec<(String, [bool; 3], [u16; 3])> {
        let mut ids: Vec<(u16, OrderedOp)> = self
            .extra
            .iter()
            .filter_map(|(id, x)| match x {
                Extra::Ordered(p, op) if *p == path => Some((*id, op.clone())),
                _ => None,
            })
            .collect();
        ids.sort_by_key(|(id, _)| *id);
        let Some(r) = self.rows.iter().find(|r| r.path == path) else {
            return Vec::new();
        };
        let Below::Ordered { items, .. } = &r.below else {
            return Vec::new();
        };
        items
            .iter()
            .enumerate()
            .map(|(i, cs)| {
                let text = cs[0].map(ui::text).unwrap_or_default();
                let on = [cs[1], cs[2], cs[3]].map(|b| b.is_some_and(ui::enabled));
                let mut found = [0u16; 3];
                for (id, op) in &ids {
                    match op {
                        OrderedOp::Up(n) if *n == i => found[0] = *id,
                        OrderedOp::Down(n) if *n == i => found[1] = *id,
                        OrderedOp::Remove(n) if *n == i => found[2] = *id,
                        _ => {}
                    }
                }
                (text, on, found)
            })
            .collect()
    }
}
