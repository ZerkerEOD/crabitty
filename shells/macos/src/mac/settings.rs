//! The settings window (daily-driver spec 12), from the core's settings
//! model: AppKit controls made from `crabitty_core::settings::view` and laid
//! out by `crate::settings_layout`. One window per process, built the first
//! time it is opened (Settings…, Command+comma, the palette), never at
//! start-up; closing it hides it.
//!
//! Every change is written to the user's configuration file through
//! `Instance::apply_setting` (the lossless editor, as on Linux and
//! Windows); the configuration watcher then brings it to every window, and
//! the window shows the reloaded values ([`config_reloaded`]). The line at
//! the bottom says what the last change did.
//!
//! The theme's row shows the theme in force and "Choose…", which opens the
//! theme chooser, as the GTK window does. Rows without an editor here
//! (profiles, the environment, a theme pair) show what the file says and
//! open the file. The Plugins page shows the configuration rows of that
//! page; the plugin cards are not built here.
//!
//! The two key-binding lists (the window's and the terminal client's) and
//! the status bar's ordered lists are drawn under their row's help, as
//! wide as the row. A key list has a filter (applied with Return), "Reset
//! all" after a question, and per action its keys (a key's button removes
//! it), "Add a key", "Type it…" and "Reset". "Add a key" watches the key
//! presses of this window through a local event monitor while it records
//! (also those with Command, which the menu bar would take otherwise);
//! Escape stops it. An ordered list has its items with "Up", "Down" and
//! "Remove", and an "Add" choice with a field for the part after a colon.
//!
//! The rows are those of this system (the core leaves out a setting that
//! does nothing on macOS), built with what this window knows
//! ([`facts`]): blur is always there on macOS, and the terminal window in
//! front says whether it is glass, whether the program in its focused
//! pane chose its own cursor, and what its session daemon said. Each row
//! shows the hint line the core gives (where the value comes from, when a
//! change applies), under its help the note that says why the setting has
//! no effect now, the value in force where it differs from the stored one
//! (in the field; the stored one is what is written), and on a "Reset"
//! that is off, why. The rows are made again when those facts change:
//! the settings window or another terminal window comes to the front, or
//! the configuration is reloaded.
//!
//! "Open Config File" first brings the file up to date with every setting
//! of this system (`settings::reference::prepare_config_file`; a reason it
//! could not is shown in the line at the bottom), then opens it.

use std::cell::RefCell;
use std::collections::HashMap;

use block2::RcBlock;
use crabitty_config::edit::{Edit, Value};
use crabitty_core::settings::editor::{self, KeyRecorder, Step};
use crabitty_core::settings::effect::{BlurSupport, Facts};
use crabitty_core::settings::keys::{self as keys_words, KeyList, KeysModel, KeysView, Press};
use crabitty_core::settings::view::{self, Control};
use crabitty_core::settings::{OrderedOp, Page, SettingsModel, Widget};
use crabitty_core::theme_choice;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, class, msg_send};

use super::controls::{self, HEIGHT_SIZABLE, MIN_X_MARGIN, MIN_Y_MARGIN, Tone, WIDTH_SIZABLE};
use super::testing_windows::SettingsRowShown;
use super::{app, sys, window as windows};
use crate::dialog::{AlertSpec, FIRST_BUTTON};
use crate::settings_layout::{self as layout, Rect, metrics};

/// The search field's placeholder.
const SEARCH_PLACEHOLDER: &str = "Search settings";
/// The window's title.
const TITLE: &str = "Settings";
/// The button that opens the configuration file.
const OPEN_FILE: &str = "Open Config File";
/// The button of a row without an editor here.
const OPEN_FILE_ROW: &str = "Open File";
/// "Reset".
const RESET: &str = "Reset";
/// The theme row's button.
const CHOOSE: &str = "Choose\u{2026}";
/// The line after a change was written.
const SAVED: &str = "Saved.";
/// The line when the file's place is not known.
const NO_FILE: &str = "The configuration file's location is not known.";
/// The page when a search finds nothing.
const NO_MATCH: &str = "No settings match your search.";
/// An ordered list's buttons.
const ORDERED_UP: &str = "Up";
const ORDERED_DOWN: &str = "Down";
const ORDERED_REMOVE: &str = "Remove";
const ORDERED_ADD: &str = "Add";
/// `NSEventMaskKeyDown` (1 << `NSEventTypeKeyDown`).
const KEY_DOWN_MASK: u64 = 1 << 10;

/// The value in force, as the tooltip of a control that cannot show it
/// itself (a field shows it as its text).
fn in_use_tip(value: &str) -> String {
    format!("In use now: {value}.")
}

/// One row's facts the handlers need.
#[derive(Clone, Debug)]
struct RowFacts {
    path: &'static str,
    /// The text the edit showed when it was made.
    text: String,
}

/// What a shown row's control is, to read it back (tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Toggle,
    Choice,
    Text,
    Button,
    List,
}

/// A shown row's views (tests read them back).
struct RowViews {
    path: &'static str,
    title: String,
    hint: Retained<AnyObject>,
    help: Retained<AnyObject>,
    note: Option<Retained<AnyObject>>,
    control: Option<(Kind, Retained<AnyObject>)>,
    reset: Option<Retained<AnyObject>>,
}

struct Settings {
    window: Retained<AnyObject>,
    search: Retained<AnyObject>,
    pages_doc: Retained<AnyObject>,
    page_buttons: Vec<Retained<AnyObject>>,
    scroll: Retained<AnyObject>,
    doc: Retained<AnyObject>,
    status: Retained<AnyObject>,
    /// "Open Config File" at the bottom.
    open_file: Retained<AnyObject>,
    /// What the rows were built with.
    facts: Facts,
    /// The rows shown now (tests).
    shown: Vec<RowViews>,
    /// The observer of the window becoming the key window; kept for the
    /// process, as the window is.
    _observer: Option<Retained<AnyObject>>,
    model: SettingsModel,
    pages: Vec<Page>,
    page: usize,
    query: String,
    /// Tags of the row controls (forgotten when the rows are made again).
    row_tags: Vec<isize>,
    /// Tags of the page buttons.
    page_tags: Vec<isize>,
    /// The key lists' model (`None` before the configuration is known).
    keys: Option<KeysModel>,
    /// "Add a key" in progress, or its question.
    recorder: KeyRecorder,
    /// Each key list's filter text.
    key_filters: HashMap<KeyList, String>,
    /// A sentence under a key list, until the next recording.
    key_note: Option<(KeyList, String)>,
    /// The local event monitor while "Add a key" records.
    monitor: Option<Retained<AnyObject>>,
}

thread_local! {
    static SETTINGS: RefCell<Option<Settings>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Settings) -> R) -> Option<R> {
    SETTINGS.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

/// What the rows are built with: this system, blur (always there on
/// macOS: the window server blurs behind a see-through window), and what
/// the terminal window in front knows (glass, the focused pane's cursor,
/// its session daemon, the notification rules).
fn facts() -> Facts {
    let mut facts = Facts::unknown(crabitty_config::System::current());
    facts.blur = BlurSupport::Available;
    // Outside the process's borrow: the window's state is its own.
    if let Some(k) = app::with_app(|a| a.front_terminal()).flatten() {
        let _ = windows::with_shell(k, |s| {
            if let Some(t) = s.terminal() {
                t.fill_settings_facts(&mut facts);
            }
        });
    }
    facts
}

/// The model of the configuration in force, with the notes `facts` give.
fn model(facts: &Facts) -> SettingsModel {
    app::with_app(|a| a.instance().settings_model_with(facts))
        .unwrap_or_else(|| SettingsModel::build(&crabitty_config::Config::default()))
}

/// The key lists' model of the configuration in force.
fn keys_model() -> Option<KeysModel> {
    app::with_app(|a| KeysModel::for_process(a.instance().process_state())).flatten()
}

/// Opens the window, or brings it to the front with fresh values.
/// From a fresh turn of the main queue (`Host::open_settings`).
pub(crate) fn open() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let exists = SETTINGS.with(|s| s.borrow().is_some());
    if exists {
        // A recording left behind when the window was closed ends.
        with(|s| s.recorder.cancel());
        stop_monitor();
        refresh(true);
    } else {
        build(mtm);
    }
    if let Some(w) = with(|s| s.window.clone()) {
        controls::show(&w);
    }
}

/// Whether the window is open (tests).
pub(crate) fn is_open() -> bool {
    with(|s| controls::is_visible(&s.window)).unwrap_or(false)
}

/// The titles of the rows shown now (tests).
pub(crate) fn shown_paths() -> Vec<String> {
    with(|s| {
        let page = s.pages.get(s.page).map(|p| p.id).unwrap_or_default();
        view::visible_rows(&s.model, page, &s.query)
            .iter()
            .map(|r| r.path.to_owned())
            .collect()
    })
    .unwrap_or_default()
}

/// The settings window, once it was built (tests).
pub(crate) fn window() -> Option<Retained<AnyObject>> {
    with(|s| s.window.clone())
}

/// Shows page `id` as a click on its button does (tests); `false` when
/// there is no such page.
pub(crate) fn choose_page_named(id: &str) -> bool {
    let button = with(|s| {
        let i = s.pages.iter().position(|p| p.id == id)?;
        s.page_buttons.get(i).cloned()
    })
    .flatten();
    match button {
        Some(b) => {
            controls::click(&b);
            true
        }
        None => false,
    }
}

/// What the page's controls show, in order (tests; see
/// `controls::texts_in`), and the line at the bottom.
pub(crate) fn shown_texts() -> (Vec<String>, String) {
    with(|s| (controls::texts_in(&s.doc), controls::text(&s.status))).unwrap_or_default()
}

/// Clicks the `nth` button (from 0) of the page titled `title` (tests).
pub(crate) fn click_titled(title: &str, nth: usize) -> bool {
    let Some(b) = with(|s| controls::button_in(&s.doc, title, nth)).flatten() else {
        return false;
    };
    controls::click(&b);
    true
}

/// A configuration reload: an open window shows the new values.
pub(crate) fn config_reloaded() {
    let open = with(|s| controls::is_visible(&s.window)).unwrap_or(false);
    if open {
        controls::defer(|| refresh(false));
    }
}

/// The settings window or a terminal window became the key window: an
/// open settings window makes its rows again when what it knows changed
/// (another terminal window in front, its cursor, its session daemon).
/// Only then: making the rows again ends an edit in progress, and a click
/// into a field of this window makes it the key window first.
pub(crate) fn front_changed() {
    let open = with(|s| controls::is_visible(&s.window)).unwrap_or(false);
    if !open {
        return;
    }
    controls::defer(|| {
        let now = facts();
        if with(|s| s.facts != now) == Some(true) {
            refresh(false);
        }
    });
}

/// Calls [`front_changed`] each time `window` becomes the key window.
fn observe_key(window: &AnyObject) -> Option<Retained<AnyObject>> {
    let block = RcBlock::new(|_note: *mut AnyObject| front_changed());
    // SAFETY: NSNotification.h `+[NSNotificationCenter defaultCenter]`;
    // `-addObserverForName:object:queue:usingBlock:` takes the name (an
    // NSString; NSWindow.h's `NSWindowDidBecomeKeyNotification` is the
    // string of its own name), the object whose notices are wanted, a
    // queue (nil: the posting thread, here the main thread) and a block
    // `void (^)(NSNotification *)`, which it copies; it returns the
    // observer object, retained by the centre until it is removed.
    unsafe {
        let center: Retained<AnyObject> = msg_send![class!(NSNotificationCenter), defaultCenter];
        let name = sys::ns_string("NSWindowDidBecomeKeyNotification");
        msg_send![
            &*center,
            addObserverForName: &*name,
            object: window,
            queue: Option::<&AnyObject>::None,
            usingBlock: &*block
        ]
    }
}

fn build(mtm: MainThreadMarker) {
    let (w, h) = metrics::WINDOW;
    let window = controls::window(mtm, TITLE, w, h);
    let root = controls::flipped_view(mtm, w, h);
    controls::set_content_view(&window, &root);
    let f = layout::frame(w, h);

    let search = controls::search_field(SEARCH_PLACEHOLDER);
    place(&search, f.search, WIDTH_SIZABLE);
    controls::add(&root, &search);
    controls::on_action(mtm, &search, |sender| {
        let text = controls::text(sender);
        controls::defer(move || {
            let changed = with(|s| {
                let changed = s.query != text;
                s.query = text;
                changed
            });
            if changed == Some(true) {
                rows(false);
            }
        });
    });

    let pages_doc = controls::flipped_view(mtm, f.pages[2], f.pages[3]);
    let pages_scroll = controls::scroll_view(rect(f.pages), &pages_doc);
    controls::set_autoresizing(&pages_scroll, HEIGHT_SIZABLE);
    controls::add(&root, &pages_scroll);

    let doc = controls::flipped_view(mtm, f.panel[2], f.panel[3]);
    controls::set_autoresizing(&doc, WIDTH_SIZABLE);
    let scroll = controls::scroll_view(rect(f.panel), &doc);
    controls::set_autoresizing(&scroll, WIDTH_SIZABLE | HEIGHT_SIZABLE);
    controls::add(&root, &scroll);

    let status = controls::label("", Tone::Hint);
    // The footer keeps to the bottom of a flipped view: its distance to the
    // top grows with the window.
    place(&status, f.status, WIDTH_SIZABLE | MIN_Y_MARGIN);
    controls::add(&root, &status);

    let open_file = controls::button(mtm, OPEN_FILE);
    place(&open_file, f.open_file, MIN_X_MARGIN | MIN_Y_MARGIN);
    controls::add(&root, &open_file);
    controls::on_action(mtm, &open_file, |_| controls::defer(open_config_file));

    let observer = observe_key(&window);
    let facts = facts();
    let model = model(&facts);
    let pages = model.pages();
    SETTINGS.with(|s| {
        *s.borrow_mut() = Some(Settings {
            window,
            search,
            pages_doc,
            page_buttons: Vec::new(),
            scroll,
            doc,
            status,
            open_file,
            facts,
            shown: Vec::new(),
            _observer: observer,
            model,
            pages,
            page: 0,
            query: String::new(),
            row_tags: Vec::new(),
            page_tags: Vec::new(),
            keys: keys_model(),
            recorder: KeyRecorder::new(),
            key_filters: HashMap::new(),
            key_note: None,
            monitor: None,
        });
    });
    page_buttons(mtm);
    rows(true);
}

/// Sets a view's frame and how it follows the window's size.
fn place(view: &AnyObject, r: Rect, mask: usize) {
    controls::set_frame(view, rect(r));
    controls::set_autoresizing(view, mask);
}

fn rect(r: Rect) -> objc2_foundation::NSRect {
    controls::rect(r[0], r[1], r[2], r[3])
}

/// Makes the page buttons again (the pages may change with plugins).
fn page_buttons(mtm: MainThreadMarker) {
    let Some((doc, titles, current, old)) = with(|s| {
        let old = std::mem::take(&mut s.page_tags);
        s.page_buttons.clear();
        (
            s.pages_doc.clone(),
            s.pages.iter().map(|p| p.title.clone()).collect::<Vec<_>>(),
            s.page,
            old,
        )
    }) else {
        return;
    };
    controls::forget(&old);
    controls::clear(&doc);
    let width = controls::frame(&doc).size.width;
    let mut buttons = Vec::with_capacity(titles.len());
    let mut tags = Vec::with_capacity(titles.len());
    for (i, t) in titles.iter().enumerate() {
        let b = controls::toggle_button(mtm, t);
        place(&b, layout::page_button(i, width), WIDTH_SIZABLE);
        controls::set_on(&b, i == current);
        controls::add(&doc, &b);
        tags.push(controls::on_action(mtm, &b, move |_| {
            controls::defer(move || choose_page(i));
        }));
        buttons.push(b);
    }
    let r = controls::frame(&doc);
    controls::set_frame(
        &doc,
        controls::rect(0.0, 0.0, r.size.width, layout::pages_height(titles.len())),
    );
    with(|s| {
        s.page_buttons = buttons;
        s.page_tags = tags;
    });
}

fn choose_page(i: usize) {
    let search = with(|s| {
        s.page = i;
        s.query.clear();
        s.recorder.cancel();
        s.key_note = None;
        for (j, b) in s.page_buttons.iter().enumerate() {
            controls::set_on(b, j == i);
        }
        s.search.clone()
    });
    // The recording ended with the page: its key monitor goes too.
    stop_monitor();
    if let Some(f) = search {
        controls::set_text(&f, "");
    }
    rows(true);
}

/// Reads the model again; with `top`, the rows start at the top.
fn refresh(top: bool) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let facts = facts();
    let model = model(&facts);
    let keys = keys_model();
    let pages = model.pages();
    let pages_changed = with(|s| {
        let changed = s.pages.iter().map(|p| p.id).ne(pages.iter().map(|p| p.id));
        s.facts = facts;
        s.model = model;
        s.keys = keys;
        if changed {
            let id = s.pages.get(s.page).map(|p| p.id);
            s.page = id
                .and_then(|id| pages.iter().position(|p| p.id == id))
                .unwrap_or(0);
            s.pages = pages;
        }
        changed
    });
    if pages_changed == Some(true) {
        page_buttons(mtm);
    }
    rows(top);
}

/// The rows of the page or the search, made again.
fn rows(top: bool) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    // Ends an edit in progress first, so its action runs before its field
    // goes (and outside the window's state).
    if let Some(w) = with(|s| s.window.clone()) {
        controls::focus(&w, None);
    }
    let Some((doc, scroll, views, facts, old, lists)) = with(|s| {
        let page = s.pages.get(s.page).map(|p| p.id).unwrap_or_default();
        let rows = view::visible_rows(&s.model, page, &s.query);
        let mut views = Vec::with_capacity(rows.len());
        let mut facts = Vec::with_capacity(rows.len());
        for r in rows {
            let mut v = match &s.keys {
                Some(k) => view::row_view_keys(r, k, &[]),
                None => view::row_view_ordered(r, &[]),
            };
            // The value in force where it differs from the stored one is
            // what the field shows; the field writes only when its text
            // changes from that, so the stored value stays as it is.
            if let (Control::Edit(t), Some(f)) = (&mut v.control, v.in_force.as_ref()) {
                t.clone_from(f);
            }
            let text = match &v.control {
                Control::Edit(t) => t.clone(),
                _ => String::new(),
            };
            let theme = matches!(r.widget, Widget::Theme);
            let shown = theme.then(|| {
                let themes = app::with_app(|a| a.instance().process_state().themes())
                    .flatten()
                    .unwrap_or_default();
                theme_choice::setting_text(&themes, &theme_choice::setting_of(r.current.as_ref()))
            });
            facts.push(RowFacts { path: r.path, text });
            views.push((v, shown));
        }
        let old = std::mem::take(&mut s.row_tags);
        s.shown.clear();
        let lists = ListState::of(s);
        (s.doc.clone(), s.scroll.clone(), views, facts, old, lists)
    }) else {
        return;
    };
    controls::forget(&old);
    let keep = if top {
        None
    } else {
        Some(controls::scroll_offset(&scroll))
    };
    controls::clear(&doc);
    let (width, height) = controls::scroll_content_size(&scroll);
    let help_w = layout::help_width(width);
    let hint_w = layout::hint_width(width);
    let mut tags = Vec::new();
    // The texts that wrap, made first to know their heights.
    let mut texts = Vec::with_capacity(views.len());
    let mut heights = Vec::with_capacity(views.len());
    for (v, _) in &views {
        let hint = controls::wrapping_label(&v.hint, Tone::Hint);
        let hint_h = if v.hint.is_empty() {
            0.0
        } else {
            controls::fitting_height(&hint, hint_w)
        };
        let help = controls::wrapping_label(&v.help, Tone::Hint);
        controls::set_frame(&help, controls::rect(0.0, 0.0, help_w, 10.0));
        let help_h = if v.help.is_empty() {
            0.0
        } else {
            controls::fitting_height(&help, help_w)
        };
        // The note is read where it stands, in the size of the controls'
        // text: never only a tooltip.
        let note = v
            .note
            .as_deref()
            .filter(|n| !n.is_empty())
            .map(|n| controls::wrapping_label(n, Tone::Plain));
        let note_h = note
            .as_ref()
            .map_or(0.0, |n| controls::fitting_height(n, help_w));
        heights.push(layout::RowHeights {
            hint: hint_h,
            help: help_h,
            note: note_h,
            below: 0.0,
        });
        texts.push((hint, help, note));
    }
    // The key lists and ordered lists, made now to know their heights.
    let below_w = layout::below_width(width);
    let mut blocks: Vec<Option<Retained<AnyObject>>> = Vec::with_capacity(views.len());
    for (((v, _), fact), h) in views.iter().zip(&facts).zip(heights.iter_mut()) {
        let made = match &v.control {
            Control::Keys(kv) => Some(key_list(mtm, kv, &lists, below_w, &mut tags)),
            Control::Ordered { items, options } => Some(ordered_list(
                mtm, fact.path, items, options, below_w, &mut tags,
            )),
            _ => None,
        };
        h.below = made.as_ref().map_or(0.0, |(_, height)| *height);
        blocks.push(made.map(|(b, _)| b));
    }
    let (rects, total) = layout::rows_with(width, &heights);
    let mut shown_rows = Vec::with_capacity(views.len());
    for ((((v, shown), fact), ((hint, help, note), r)), block) in views
        .iter()
        .zip(facts)
        .zip(texts.into_iter().zip(rects.iter()))
        .zip(blocks)
    {
        let title = controls::label(&v.title, Tone::Heading);
        place(&title, r.title, 0);
        controls::add(&doc, &title);
        place(&hint, r.hint, 0);
        controls::add(&doc, &hint);
        place(&help, r.help, WIDTH_SIZABLE);
        controls::add(&doc, &help);
        if let Some(n) = &note {
            place(n, r.note, WIDTH_SIZABLE);
            controls::add(&doc, n);
        }
        let mut row = RowViews {
            path: fact.path,
            title: v.title.clone(),
            hint,
            help,
            note,
            control: None,
            reset: None,
        };
        if let Some(text) = shown {
            // The theme: what is in force, and the chooser.
            let l = controls::label(text, Tone::Plain);
            place(&l, r.control, WIDTH_SIZABLE);
            controls::add(&doc, &l);
            let b = controls::button(mtm, CHOOSE);
            place(&b, r.reset, MIN_X_MARGIN);
            controls::add(&doc, &b);
            tags.push(controls::on_action(mtm, &b, |_| {
                controls::defer(super::themes::open);
            }));
            row.control = Some((Kind::Text, l));
            shown_rows.push(row);
            continue;
        }
        if let Some(block) = block {
            // As wide as the row, under its help and its note.
            controls::set_frame(&block, rect(r.below));
            controls::add(&doc, &block);
            row.control = Some((Kind::List, block));
        } else {
            let (kind, control) = make_control(mtm, &v.control, fact.clone(), &mut tags);
            place(&control, r.control, WIDTH_SIZABLE);
            controls::add(&doc, &control);
            if let Some(f) = v.in_force.as_deref()
                && !matches!(v.control, Control::Edit(_))
            {
                controls::set_tooltip(&control, &in_use_tip(f));
            }
            row.control = Some((kind, control));
        }
        if v.can_reset {
            let b = controls::button(mtm, RESET);
            place(&b, r.reset, MIN_X_MARGIN);
            controls::add(&doc, &b);
            let path = fact.path;
            tags.push(controls::on_action(mtm, &b, move |_| {
                controls::defer(move || write(path, Change::Reset));
            }));
            row.reset = Some(b);
        } else if let Some(why) = v.reset_reason.as_deref() {
            // Greyed, and its tooltip says why.
            let b = controls::button(mtm, RESET);
            place(&b, r.reset, MIN_X_MARGIN);
            controls::set_enabled(&b, false);
            controls::set_tooltip(&b, why);
            controls::add(&doc, &b);
            row.reset = Some(b);
        }
        shown_rows.push(row);
    }
    if views.is_empty() {
        let l = controls::label(NO_MATCH, Tone::Hint);
        place(
            &l,
            [metrics::MARGIN, metrics::MARGIN, width, metrics::LINE],
            0,
        );
        controls::add(&doc, &l);
    }
    controls::set_frame(&doc, controls::rect(0.0, 0.0, width, total.max(height)));
    match keep {
        Some(y) => controls::scroll_to(&scroll, y),
        None => controls::scroll_to_top(&scroll),
    }
    with(|s| {
        s.row_tags = tags;
        s.shown = shown_rows;
    });
}

// ------------------------------------------------------------ key lists

/// What the key lists show besides the model: the filters, the note and
/// the action that records, read once per rebuild.
#[derive(Clone, Debug, Default)]
struct ListState {
    filters: HashMap<KeyList, String>,
    note: Option<(KeyList, String)>,
    recording: Option<usize>,
}

impl ListState {
    fn of(s: &Settings) -> Self {
        Self {
            filters: s.key_filters.clone(),
            note: s.key_note.clone(),
            recording: s.recorder.recording().then(|| s.recorder.row()).flatten(),
        }
    }
}

/// What a key list's control asks for.
#[derive(Clone, Debug)]
enum KeyAct {
    Record(KeyList, String),
    Type(KeyList, String),
    Remove(KeyList, String, Press),
    Reset(KeyList, String),
    ResetAll(KeyList),
    Filter(KeyList, String),
}

/// The key list `kv` in a view `width` wide, and its height.
fn key_list(
    mtm: MainThreadMarker,
    kv: &KeysView,
    state: &ListState,
    width: f64,
    tags: &mut Vec<isize>,
) -> (Retained<AnyObject>, f64) {
    let list = kv.list;
    let m = &kv.model;
    let filter = state.filters.get(&list).cloned().unwrap_or_default();
    let shown: Vec<usize> = {
        let hits = m.filter(&filter);
        kv.rows().into_iter().filter(|i| hits.contains(i)).collect()
    };
    // The keys' buttons first, to know their widths.
    let mut key_buttons = Vec::with_capacity(shown.len());
    let mut widths = Vec::with_capacity(shown.len());
    for &i in &shown {
        let Some(row) = m.row_at(i) else {
            key_buttons.push(Vec::new());
            widths.push(Vec::new());
            continue;
        };
        let mut bs = Vec::new();
        let mut ws = Vec::new();
        for k in &row.keys {
            let mark = if k.default {
                keys_words::DEFAULT_MARK
            } else {
                keys_words::YOURS_MARK
            };
            let b = controls::button(mtm, &format!("{} ({mark}) \u{d7}", k.label));
            controls::set_tooltip(&b, &format!("{} {}", keys_words::REMOVE_LABEL, k.label));
            ws.push(controls::fitting_width(&b) + 16.0);
            let act = KeyAct::Remove(list, row.action.clone(), k.press);
            tags.push(controls::on_action(mtm, &b, move |_| {
                let act = act.clone();
                controls::defer(move || key_act(act));
            }));
            bs.push(b);
        }
        key_buttons.push(bs);
        widths.push(ws);
    }
    let (b, height) = layout::key_block(width, &widths);
    let view = controls::flipped_view(mtm, width, height);
    let heading = controls::label(editor::list_heading(list), Tone::Heading);
    controls::set_frame(&heading, rect(b.heading));
    controls::add(&view, &heading);
    let field = controls::text_field(&filter);
    controls::set_placeholder(&field, keys_words::FILTER_PLACEHOLDER);
    controls::set_frame(&field, rect(b.filter));
    controls::add(&view, &field);
    tags.push(controls::on_action(mtm, &field, move |sender| {
        let text = controls::text(sender);
        controls::defer(move || key_act(KeyAct::Filter(list, text)));
    }));
    let reset_all = controls::button(mtm, keys_words::RESET_ALL_LABEL);
    controls::set_frame(&reset_all, rect(b.reset_all));
    controls::add(&view, &reset_all);
    tags.push(controls::on_action(mtm, &reset_all, move |_| {
        controls::defer(move || key_act(KeyAct::ResetAll(list)));
    }));
    let open = controls::button(mtm, OPEN_FILE_ROW);
    controls::set_frame(&open, rect(b.open_file));
    controls::add(&view, &open);
    tags.push(controls::on_action(mtm, &open, |_| {
        controls::defer(open_config_file);
    }));
    let recording_here = state
        .recording
        .and_then(|i| m.row_at(i))
        .is_some_and(|r| r.list == list);
    let note_text = if recording_here {
        keys_words::RECORDING_HINT.to_owned()
    } else {
        match &state.note {
            Some((l, t)) if *l == list => t.clone(),
            _ => String::new(),
        }
    };
    let note = controls::label(&note_text, Tone::Hint);
    controls::set_frame(&note, rect(b.note));
    controls::add(&view, &note);
    for ((&i, rr), bs) in shown.iter().zip(&b.rows).zip(key_buttons) {
        let Some(row) = m.row_at(i) else { continue };
        let title = controls::label(&row.title, Tone::Plain);
        controls::set_frame(&title, rect(rr.title));
        controls::add(&view, &title);
        let recording = state.recording == Some(i);
        let record = controls::button(
            mtm,
            if recording {
                keys_words::RECORDING_HINT
            } else {
                keys_words::RECORD_LABEL
            },
        );
        let typed = controls::button(mtm, &format!("{}\u{2026}", keys_words::TYPE_IT_LABEL));
        let reset = controls::button(mtm, keys_words::RESET_LABEL);
        controls::set_enabled(&reset, row.changed);
        for (button, r, act) in [
            (
                &record,
                rr.buttons[0],
                KeyAct::Record(list, row.action.clone()),
            ),
            (
                &typed,
                rr.buttons[1],
                KeyAct::Type(list, row.action.clone()),
            ),
            (
                &reset,
                rr.buttons[2],
                KeyAct::Reset(list, row.action.clone()),
            ),
        ] {
            controls::set_frame(button, rect(r));
            controls::add(&view, button);
            tags.push(controls::on_action(mtm, button, move |_| {
                let act = act.clone();
                controls::defer(move || key_act(act));
            }));
        }
        if row.keys.is_empty() {
            let none = controls::label(editor::NO_KEY, Tone::Hint);
            controls::set_frame(
                &none,
                rect([16.0, rr.title[1] + rr.title[3] + 4.0, 200.0, metrics::LINE]),
            );
            controls::add(&view, &none);
        }
        for (k, r) in bs.iter().zip(&rr.keys) {
            controls::set_frame(k, rect(*r));
            controls::add(&view, k);
        }
    }
    (view, height)
}

/// The row of `action` in `list` of the model in force.
fn key_row(list: KeyList, action: &str) -> Option<usize> {
    with(|s| s.keys.as_ref()?.find(list, action)).flatten()
}

/// Runs what a key list's control asked for (from a fresh turn of the
/// main queue: alerts run modal loops).
fn key_act(act: KeyAct) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    match act {
        KeyAct::Filter(list, text) => {
            with(|s| s.key_filters.insert(list, text));
            rows(false);
        }
        KeyAct::Record(list, action) => {
            let Some(at) = key_row(list, &action) else {
                return;
            };
            let recording = with(|s| {
                s.key_note = None;
                if s.recorder.recording() && s.recorder.row() == Some(at) {
                    s.recorder.cancel();
                    false
                } else {
                    s.recorder.start(at);
                    true
                }
            });
            if recording == Some(true) {
                start_monitor();
            } else {
                stop_monitor();
            }
            rows(false);
        }
        KeyAct::Type(list, action) => {
            let Some(at) = key_row(list, &action) else {
                return;
            };
            let title = with(|s| s.keys.as_ref()?.row_at(at).map(|r| r.title.clone()))
                .flatten()
                .unwrap_or_default();
            let a = sys::run_alert(
                mtm,
                &AlertSpec {
                    message: title,
                    informative: String::new(),
                    buttons: vec![
                        keys_words::RECORD_LABEL.to_owned(),
                        editor::CANCEL_LABEL.to_owned(),
                    ],
                    destructive: None,
                    tick: None,
                    field: Some((keys_words::TYPE_IT_PLACEHOLDER.to_owned(), String::new())),
                },
            );
            if a.response != FIRST_BUTTON {
                return;
            }
            let text = a.field.unwrap_or_default();
            let step = with(|s| {
                let m = s.keys.as_ref()?;
                Some(s.recorder.typed(m, at, &text))
            })
            .flatten();
            if let Some(step) = step {
                key_step(Some(list), step);
            }
        }
        KeyAct::Remove(list, action, press) => {
            let edits = with(|s| {
                let m = s.keys.as_ref()?;
                Some(m.unbind(m.find(list, &action)?, press))
            })
            .flatten()
            .unwrap_or_default();
            write_edits(edits);
        }
        KeyAct::Reset(list, action) => {
            let edits = with(|s| {
                let m = s.keys.as_ref()?;
                Some(m.reset(m.find(list, &action)?))
            })
            .flatten()
            .unwrap_or_default();
            write_edits(edits);
        }
        KeyAct::ResetAll(list) => {
            let a = sys::run_alert(
                mtm,
                &AlertSpec {
                    message: editor::KEYS_QUESTION_TITLE.to_owned(),
                    informative: editor::reset_all_question(list).to_owned(),
                    buttons: vec![
                        editor::CANCEL_LABEL.to_owned(),
                        keys_words::RESET_ALL_LABEL.to_owned(),
                    ],
                    destructive: Some(1),
                    tick: None,
                    field: None,
                },
            );
            if a.response != FIRST_BUTTON + 1 {
                return;
            }
            let edits = with(|s| {
                s.recorder.cancel();
                s.keys.as_ref().map(|m| m.reset_all(list))
            })
            .flatten()
            .unwrap_or_default();
            stop_monitor();
            write_edits(edits);
        }
    }
}

/// Does what the recorder said; `list` is the list of the action it was
/// recording for.
fn key_step(list: Option<KeyList>, step: Step) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let note = |text: &str| {
        if let Some(list) = list {
            with(|s| s.key_note = Some((list, text.to_owned())));
        }
    };
    match step {
        Step::Ignored | Step::Wait => {}
        Step::Note(text) => {
            note(text);
            rows(false);
        }
        Step::Stopped => {
            with(|s| s.key_note = None);
            stop_monitor();
            rows(false);
        }
        Step::Ask(question) => {
            stop_monitor();
            let a = sys::run_alert(
                mtm,
                &AlertSpec {
                    message: editor::KEYS_QUESTION_TITLE.to_owned(),
                    informative: question,
                    buttons: vec![
                        editor::REPLACE_LABEL.to_owned(),
                        editor::CANCEL_LABEL.to_owned(),
                    ],
                    destructive: None,
                    tick: None,
                    field: None,
                },
            );
            let replace = a.response == FIRST_BUTTON;
            let next = with(|s| match s.keys.as_ref() {
                Some(m) => s.recorder.answer(m, replace),
                None => {
                    s.recorder.cancel();
                    Step::Stopped
                }
            });
            if let Some(next) = next {
                key_step(list, next);
            }
        }
        Step::Write(edits) => {
            with(|s| s.key_note = None);
            stop_monitor();
            write_edits(edits);
            rows(false);
        }
        Step::Refused(why) => {
            note(why);
            stop_monitor();
            rows(false);
        }
    }
}

/// Starts watching this window's key presses for "Add a key".
fn start_monitor() {
    if with(|s| s.monitor.is_some()).unwrap_or(true) {
        return;
    }
    let block = RcBlock::new(|event: *mut AnyObject| -> *mut AnyObject { recorded(event) });
    // SAFETY: NSEvent.h `+addLocalMonitorForEventsMatchingMask:handler:`
    // takes NSEventMask (unsigned long long) and a block `NSEvent *
    // (^)(NSEvent *)`, which it copies; it returns the monitor object, to
    // be passed to `+removeMonitor:`.
    let monitor: Option<Retained<AnyObject>> = unsafe {
        msg_send![
            class!(NSEvent),
            addLocalMonitorForEventsMatchingMask: KEY_DOWN_MASK,
            handler: &*block
        ]
    };
    with(|s| s.monitor = monitor);
}

/// Stops watching key presses.
fn stop_monitor() {
    let Some(monitor) = with(|s| s.monitor.take()).flatten() else {
        return;
    };
    // SAFETY: NSEvent.h `+removeMonitor:` takes the object
    // `+addLocalMonitorForEventsMatchingMask:handler:` returned.
    unsafe {
        let _: () = msg_send![class!(NSEvent), removeMonitor: &*monitor];
    }
}

/// A key press of the process while the monitor is on: one in this window
/// while "Add a key" records goes to the recorder and no further; any
/// other goes on as usual.
fn recorded(event: *mut AnyObject) -> *mut AnyObject {
    // SAFETY: AppKit passes a live NSEvent (or nil) for the call.
    let Some(e) = (unsafe { event.as_ref() }) else {
        return event;
    };
    // SAFETY: NSEvent.h `window` is a nullable NSWindow property.
    let window: Option<Retained<AnyObject>> = unsafe { msg_send![e, window] };
    let ours = with(|s| {
        s.recorder.recording()
            && window
                .as_ref()
                .is_some_and(|w| Retained::as_ptr(w) == Retained::as_ptr(&s.window))
    })
    .unwrap_or(false);
    if !ours {
        return event;
    }
    let raw = sys::raw_key(e);
    let Some(k) = crate::keys::key_input(&raw, false, "") else {
        return std::ptr::null_mut();
    };
    let step = with(|s| {
        let m = s.keys.as_ref()?;
        let list = s.recorder.row().and_then(|i| m.row_at(i)).map(|r| r.list);
        Some((list, s.recorder.key(m, &k.event)))
    })
    .flatten();
    if let Some((list, step)) = step {
        controls::defer(move || key_step(list, step));
    }
    std::ptr::null_mut()
}

// ------------------------------------------------------------ ordered lists

/// An ordered list in a view `width` wide, and its height.
fn ordered_list(
    mtm: MainThreadMarker,
    path: &'static str,
    items: &[String],
    options: &[String],
    width: f64,
    tags: &mut Vec<isize>,
) -> (Retained<AnyObject>, f64) {
    let choices = editor::add_choices(items, options);
    let (b, height) = layout::ordered_block(width, items.len(), !choices.is_empty());
    let view = controls::flipped_view(mtm, width, height);
    let last = items.len().saturating_sub(1);
    for (i, (item, r)) in items.iter().zip(&b.items).enumerate() {
        let l = controls::label(item, Tone::Plain);
        controls::set_frame(&l, rect(r[0]));
        controls::add(&view, &l);
        for (title, place, op, enabled) in [
            (ORDERED_UP, r[1], OrderedOp::Up(i), i > 0),
            (ORDERED_DOWN, r[2], OrderedOp::Down(i), i < last),
            (ORDERED_REMOVE, r[3], OrderedOp::Remove(i), true),
        ] {
            let button = controls::button(mtm, title);
            controls::set_frame(&button, rect(place));
            controls::set_enabled(&button, enabled);
            controls::add(&view, &button);
            tags.push(controls::on_action(mtm, &button, move |_| {
                let op = op.clone();
                controls::defer(move || write_ordered(path, op));
            }));
        }
    }
    if let Some(add) = b.add {
        let labels: Vec<String> = choices.iter().map(|c| c.label.clone()).collect();
        let pick = controls::popup(&labels, Some(0));
        controls::set_frame(&pick, rect(add[0]));
        controls::add(&view, &pick);
        let field = controls::text_field("");
        controls::set_frame(&field, rect(add[1]));
        controls::add(&view, &field);
        let show_field = {
            let choices = choices.clone();
            move |f: &AnyObject, i: Option<usize>| {
                let what = i.and_then(|i| choices.get(i)).and_then(|c| c.field);
                controls::set_hidden(f, what.is_none());
                controls::set_placeholder(f, what.unwrap_or(""));
            }
        };
        show_field(&field, Some(0));
        let f = field.clone();
        tags.push(controls::on_action(mtm, &pick, move |sender| {
            show_field(&f, controls::popup_index(sender));
        }));
        let button = controls::button(mtm, ORDERED_ADD);
        controls::set_frame(&button, rect(add[2]));
        controls::add(&view, &button);
        let (p, f) = (pick.clone(), field.clone());
        tags.push(controls::on_action(mtm, &button, move |_| {
            let Some(choice) = controls::popup_index(&p).and_then(|i| choices.get(i)) else {
                return;
            };
            match editor::add_value(choice, &controls::text(&f)) {
                Ok(v) => controls::defer(move || write_ordered(path, OrderedOp::Add(v))),
                Err(why) => status(&why),
            }
        }));
    }
    (view, height)
}

/// Writes `op` on the ordered list `path`.
fn write_ordered(path: &'static str, op: OrderedOp) {
    let edit = with(|s| s.model.row(path).map(|r| r.ordered_edit(&op))).flatten();
    match edit {
        Some(Ok(e)) => write_edits(vec![e]),
        Some(Err(why)) => status(why),
        None => {}
    }
}

/// Writes `edits` to the user file; the line at the bottom says how it
/// went. Nothing to write leaves the line as it is.
fn write_edits(edits: Vec<Edit>) {
    if edits.is_empty() {
        return;
    }
    let line = match app::with_app(|a| a.instance_mut().apply_setting(&edits)) {
        Some(Ok(())) => SAVED.to_owned(),
        Some(Err(e)) => e.to_string(),
        None => return,
    };
    status(&line);
}

/// What a control asks to write.
#[derive(Debug)]
enum Change {
    /// Remove the key from the file.
    Reset,
    /// A switch.
    Toggle(bool),
    /// A choice by index.
    Choice(usize),
    /// Typed text.
    Text(String),
}

/// The control of a row, and what it is.
fn make_control(
    mtm: MainThreadMarker,
    control: &Control,
    fact: RowFacts,
    tags: &mut Vec<isize>,
) -> (Kind, Retained<AnyObject>) {
    let path = fact.path;
    match control {
        Control::Toggle(on) => {
            let b = controls::checkbox(mtm, "", *on);
            tags.push(controls::on_action(mtm, &b, move |sender| {
                let on = controls::is_on(sender);
                controls::defer(move || write(path, Change::Toggle(on)));
            }));
            (Kind::Toggle, b)
        }
        Control::Choice {
            labels, selected, ..
        } => {
            let p = controls::popup(labels, *selected);
            tags.push(controls::on_action(mtm, &p, move |sender| {
                if let Some(i) = controls::popup_index(sender) {
                    controls::defer(move || write(path, Change::Choice(i)));
                }
            }));
            (Kind::Choice, p)
        }
        Control::Edit(text) => {
            let f = controls::text_field(text);
            let shown = fact.text.clone();
            tags.push(controls::on_action(mtm, &f, move |sender| {
                let t = controls::text(sender);
                if t != shown {
                    controls::defer(move || write(path, Change::Text(t)));
                }
            }));
            (Kind::Text, f)
        }
        Control::ReadOnly(text) => (Kind::Text, controls::label(text, Tone::Plain)),
        // Drawn under the row's help (`ordered_list`, `key_list`), never
        // here; text should one reach this place.
        Control::Ordered { items, .. } => {
            (Kind::Text, controls::label(&items.join(", "), Tone::Plain))
        }
        Control::Keys(keys) => (Kind::Text, controls::label(&keys.text(), Tone::Plain)),
        Control::OpenConfig => {
            let b = controls::button(mtm, OPEN_FILE_ROW);
            tags.push(controls::on_action(mtm, &b, |_| {
                controls::defer(open_config_file);
            }));
            (Kind::Button, b)
        }
    }
}

/// The edit for `change` of row `path`, or what is wrong with it.
fn edit_for(path: &str, change: Change) -> Option<Result<Edit, String>> {
    with(|s| {
        let row = s.model.row(path)?;
        Some(match change {
            Change::Reset => Ok(row.reset()),
            Change::Toggle(on) => Ok(row.set(Value::Boolean(on))),
            Change::Choice(i) => {
                let v = view::row_view(row, &[]);
                match v.control {
                    Control::Choice { options, .. } => options
                        .get(i)
                        .map(|o| row.set(Value::String(o.clone())))
                        .ok_or_else(|| format!("{}: choose one of the listed values", row.title)),
                    _ => Err(format!("{}: choose one of the listed values", row.title)),
                }
            }
            Change::Text(t) => match view::parse_input(&row.kind, &t) {
                Ok(Some(v)) => Ok(row.set(v)),
                Ok(None) => Ok(row.reset()),
                Err(m) => Err(format!("{}: {m}", row.title)),
            },
        })
    })
    .flatten()
}

/// Writes one change to the user file; the line at the bottom says how
/// it went.
fn write(path: &'static str, change: Change) {
    let line = match edit_for(path, change) {
        None => return,
        Some(Err(why)) => why,
        Some(Ok(edit)) => match app::with_app(|a| a.instance_mut().apply_setting(&[edit])) {
            Some(Ok(())) => SAVED.to_owned(),
            Some(Err(e)) => e.to_string(),
            None => return,
        },
    };
    status(&line);
}

fn status(line: &str) {
    if let Some(l) = with(|s| s.status.clone()) {
        let error = line != SAVED;
        controls::set_text(&l, line);
        controls::set_tone(&l, if error { Tone::Error } else { Tone::Hint });
    }
}

/// "Open Config File": the file made or brought up to date with every
/// setting and default key of this system (as comments; nothing it says
/// changes), then opened in its handler. When it could not be, the line
/// at the bottom says why and the file is opened all the same.
fn open_config_file() {
    let path = app::with_app(|a| a.instance().user_config_path()).flatten();
    match path {
        Some(p) if crate::open::open_file_allowed(&p) => {
            if let Err(e) = crabitty_core::settings::reference::prepare_config_file(&p) {
                status(&e.to_string());
            }
            let _ = sys::open_file(&p);
        }
        _ => status(NO_FILE),
    }
}

// ------------------------------------------------------------ tests

/// The keys of every row the window has for this system, on any page
/// (tests).
pub(crate) fn all_paths() -> Vec<String> {
    with(|s| s.model.rows.iter().map(|r| r.path.to_owned()).collect()).unwrap_or_default()
}

/// Types `text` into the search field, as a person does (tests).
pub(crate) fn search_for(text: &str) {
    if let Some(f) = with(|s| s.search.clone()) {
        controls::set_text(&f, text);
        controls::send_action(&f);
    }
}

/// What the row of `path` shows now, read from its views (tests); `None`
/// when the row is not on the page.
pub(crate) fn row_shown(path: &str) -> Option<SettingsRowShown> {
    with(|s| {
        let r = s.shown.iter().find(|r| r.path == path)?;
        let (kind, value, enabled, tip) = match &r.control {
            Some((kind, c)) => {
                let value = match kind {
                    Kind::Toggle => String::from(if controls::is_on(c) { "on" } else { "off" }),
                    Kind::Choice => controls::popup_title(c),
                    Kind::Button => controls::title(c),
                    Kind::Text => controls::text(c),
                    Kind::List => String::new(),
                };
                let enabled = !matches!(kind, Kind::List) && controls::is_enabled(c);
                (format!("{kind:?}"), value, enabled, controls::tooltip(c))
            }
            None => (String::new(), String::new(), false, String::new()),
        };
        Some(SettingsRowShown {
            path: r.path.to_owned(),
            title: r.title.clone(),
            hint: controls::text(&r.hint),
            help: controls::text(&r.help),
            note: r.note.as_ref().map(|n| controls::text(n)),
            kind,
            value,
            enabled,
            control_tip: tip,
            reset: r
                .reset
                .as_ref()
                .map(|b| (controls::is_enabled(b), controls::tooltip(b))),
        })
    })
    .flatten()
}

/// Chooses the item titled `label` in the pop-up menu of row `path`, as a
/// person does (the choice sends the control's action); `false` without
/// such a row or item (tests).
pub(crate) fn choose_in_row(path: &str, label: &str) -> bool {
    let popup = with(|s| {
        s.shown.iter().find(|r| r.path == path).and_then(|r| {
            r.control
                .as_ref()
                .filter(|(k, _)| *k == Kind::Choice)
                .map(|(_, c)| c.clone())
        })
    })
    .flatten();
    let Some(p) = popup else {
        return false;
    };
    let Some(i) = controls::popup_index_of(&p, label) else {
        return false;
    };
    controls::select_popup(&p, i);
    controls::send_action(&p);
    true
}

/// Clicks "Open Config File" at the bottom of the window (tests).
pub(crate) fn click_open_config_file() -> bool {
    match with(|s| s.open_file.clone()) {
        Some(b) => {
            controls::click(&b);
            true
        }
        None => false,
    }
}
