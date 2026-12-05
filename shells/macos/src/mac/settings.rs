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
//! theme chooser, as the GTK window does. Rows without an editor here (key
//! bindings, profiles, the environment, a theme pair) show what the file
//! says and open the file. The Plugins page shows the configuration rows
//! of that page; the plugin cards are not built here.

use std::cell::RefCell;

use crabitty_config::edit::{Edit, Value};
use crabitty_core::settings::view::{self, Control};
use crabitty_core::settings::{Page, SettingsModel, Widget};
use crabitty_core::theme_choice;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;

use super::controls::{self, HEIGHT_SIZABLE, MIN_X_MARGIN, MIN_Y_MARGIN, Tone, WIDTH_SIZABLE};
use super::{app, sys};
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

/// One row's facts the handlers need.
#[derive(Clone, Debug)]
struct RowFacts {
    path: &'static str,
    /// The text the edit showed when it was made.
    text: String,
}

struct Settings {
    window: Retained<AnyObject>,
    search: Retained<AnyObject>,
    pages_doc: Retained<AnyObject>,
    page_buttons: Vec<Retained<AnyObject>>,
    scroll: Retained<AnyObject>,
    doc: Retained<AnyObject>,
    status: Retained<AnyObject>,
    model: SettingsModel,
    pages: Vec<Page>,
    page: usize,
    query: String,
    /// Tags of the row controls (forgotten when the rows are made again).
    row_tags: Vec<isize>,
    /// Tags of the page buttons.
    page_tags: Vec<isize>,
}

thread_local! {
    static SETTINGS: RefCell<Option<Settings>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Settings) -> R) -> Option<R> {
    SETTINGS.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

/// The model of the configuration in force.
fn model() -> SettingsModel {
    app::with_app(|a| a.instance().settings_model())
        .unwrap_or_else(|| SettingsModel::build(&crabitty_config::Config::default()))
}

/// Opens the window, or brings it to the front with fresh values.
/// From a fresh turn of the main queue (`Host::open_settings`).
pub(crate) fn open() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let exists = SETTINGS.with(|s| s.borrow().is_some());
    if exists {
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

/// A configuration reload: an open window shows the new values.
pub(crate) fn config_reloaded() {
    let open = with(|s| controls::is_visible(&s.window)).unwrap_or(false);
    if open {
        controls::defer(|| refresh(false));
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

    let model = model();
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
            model,
            pages,
            page: 0,
            query: String::new(),
            row_tags: Vec::new(),
            page_tags: Vec::new(),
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
        for (j, b) in s.page_buttons.iter().enumerate() {
            controls::set_on(b, j == i);
        }
        s.search.clone()
    });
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
    let model = model();
    let pages = model.pages();
    let pages_changed = with(|s| {
        let changed = s.pages.iter().map(|p| p.id).ne(pages.iter().map(|p| p.id));
        s.model = model;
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
    let Some((doc, scroll, views, facts, old)) = with(|s| {
        let page = s.pages.get(s.page).map(|p| p.id).unwrap_or_default();
        let rows = view::visible_rows(&s.model, page, &s.query);
        let mut views = Vec::with_capacity(rows.len());
        let mut facts = Vec::with_capacity(rows.len());
        for r in rows {
            let v = view::row_view(r, &[]);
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
        (s.doc.clone(), s.scroll.clone(), views, facts, old)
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
    let mut tags = Vec::new();
    let mut made = Vec::with_capacity(views.len());
    let mut heights = Vec::with_capacity(views.len());
    for (v, _) in &views {
        let help = controls::wrapping_label(&v.help, Tone::Hint);
        controls::set_frame(&help, controls::rect(0.0, 0.0, help_w, 10.0));
        heights.push(if v.help.is_empty() {
            0.0
        } else {
            controls::fitting_height(&help, help_w)
        });
        made.push(help);
    }
    let (rects, total) = layout::rows(width, &heights);
    for (((v, shown), fact), (help, r)) in views
        .iter()
        .zip(facts)
        .zip(made.into_iter().zip(rects.iter()))
    {
        let title = controls::label(&v.title, Tone::Heading);
        place(&title, r.title, 0);
        controls::add(&doc, &title);
        let hint = controls::label(&v.hint, Tone::Hint);
        place(&hint, r.hint, 0);
        controls::add(&doc, &hint);
        place(&help, r.help, WIDTH_SIZABLE);
        controls::add(&doc, &help);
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
            continue;
        }
        let control = make_control(mtm, &v.control, fact.clone(), &mut tags);
        place(&control, r.control, WIDTH_SIZABLE);
        controls::add(&doc, &control);
        if v.can_reset {
            let b = controls::button(mtm, RESET);
            place(&b, r.reset, MIN_X_MARGIN);
            controls::add(&doc, &b);
            let path = fact.path;
            tags.push(controls::on_action(mtm, &b, move |_| {
                controls::defer(move || write(path, Change::Reset));
            }));
        }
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
    with(|s| s.row_tags = tags);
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

fn make_control(
    mtm: MainThreadMarker,
    control: &Control,
    fact: RowFacts,
    tags: &mut Vec<isize>,
) -> Retained<AnyObject> {
    let path = fact.path;
    match control {
        Control::Toggle(on) => {
            let b = controls::checkbox(mtm, "", *on);
            tags.push(controls::on_action(mtm, &b, move |sender| {
                let on = controls::is_on(sender);
                controls::defer(move || write(path, Change::Toggle(on)));
            }));
            b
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
            p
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
            f
        }
        Control::ReadOnly(text) => controls::label(text, Tone::Plain),
        // `row_view` never gives it; shown as text until this shell has
        // the list control.
        Control::Ordered { items, .. } => controls::label(&items.join(", "), Tone::Plain),
        // `row_view` never gives it; shown as text until this shell has
        // the key list.
        Control::Keys(keys) => controls::label(&keys.text(), Tone::Plain),
        Control::OpenConfig => {
            let b = controls::button(mtm, OPEN_FILE_ROW);
            tags.push(controls::on_action(mtm, &b, |_| {
                controls::defer(open_config_file);
            }));
            b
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

/// "Open Config File": made when missing, then opened in its handler.
fn open_config_file() {
    let path = app::with_app(|a| a.instance().user_config_path()).flatten();
    match path {
        Some(p) if crate::open::open_file_allowed(&p) => {
            if !p.exists() {
                if let Some(parent) = p.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&p);
            }
            let _ = sys::open_file(&p);
        }
        _ => status(NO_FILE),
    }
}
