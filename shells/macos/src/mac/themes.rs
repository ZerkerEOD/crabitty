//! The theme chooser (Choose Theme…, and "Choose…" on the settings
//! window's theme row): one window per process, built the first time it
//! is opened, never at start-up; closing it hides it. It follows the GTK
//! chooser: the themes under their group headings with a search and a
//! filter on the left; on the right sample output in the selected theme's
//! colours, the line about colours that are hard to read, the title and
//! the credit, the switch for following the system's dark and light mode
//! with the buttons that save the choice, and the window style, the
//! background opacity and the minimum contrast. Selecting a theme changes
//! the sample only; a button writes the user's configuration file through
//! `Instance::apply_setting`, and the running windows change through the
//! configuration reload.
//!
//! What it does not have next to the GTK chooser: the keyboard (arrows
//! and Return in the list) and the double click on a row; the sample is
//! drawn in the system's fixed-width font, not the terminal's.

use std::cell::RefCell;
use std::sync::Arc;

use crabitty_config::edit::{Edit, Value};
use crabitty_config::model::{ThemeSetting, WindowStyle};
use crabitty_core::instance::ThemeInfo;
use crabitty_core::theme_choice::{
    self as model, CONTRAST_RANGE, Entry, FOLLOW, Filter, LOADING, Mode, NO_MATCH, OPACITY_RANGE,
    SAMPLE_OTHER_TAB, SAMPLE_TAB, SampleColors,
};
use dispatch2::{DispatchQueue, DispatchTime};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;

use super::controls::{self, MIN_Y_MARGIN, Tone, WIDTH_SIZABLE};
use super::{app, sys};
use crate::theme_view::{self as view, ListRow, Rect, metrics};

/// The window's title.
const TITLE: &str = "Themes";
/// The search field's placeholder.
const SEARCH: &str = "Search themes";
/// The style row's title.
const STYLE_TITLE: &str = "Window style";
/// The opacity row's title.
const OPACITY_TITLE: &str = "Background opacity";
/// The contrast row's title.
const CONTRAST_TITLE: &str = "Minimum contrast";
/// The line after a change was written.
const SAVED: &str = "Saved.";
/// The sample when the theme cannot be read.
const UNREADABLE: &str = "This theme could not be read.";
/// The check mark of the theme in use.
const MARK: &str = "\u{2713} ";
/// How often the list is looked for while the themes are being listed,
/// and how many times.
const LIST_RETRY_MS: u64 = 250;
const LIST_TRIES: u32 = 80;
/// A slider is saved this long after it stopped moving.
const SLIDER_SAVE_MS: u64 = 400;

struct Row {
    name: String,
    title: String,
    button: Retained<AnyObject>,
}

struct Chooser {
    window: Retained<AnyObject>,
    list_doc: Retained<AnyObject>,
    list_scroll: Retained<AnyObject>,
    tab_bar: Retained<AnyObject>,
    tab_active: Retained<AnyObject>,
    tab_active_text: Retained<AnyObject>,
    tab_other_text: Retained<AnyObject>,
    sample_box: Retained<AnyObject>,
    sample: Retained<AnyObject>,
    note: Retained<AnyObject>,
    name: Retained<AnyObject>,
    credit: Retained<AnyObject>,
    follow: Retained<AnyObject>,
    use_first: Retained<AnyObject>,
    use_second: Retained<AnyObject>,
    named: Retained<AnyObject>,
    style: Retained<AnyObject>,
    opacity: Retained<AnyObject>,
    opacity_value: Retained<AnyObject>,
    contrast: Retained<AnyObject>,
    contrast_value: Retained<AnyObject>,
    status: Retained<AnyObject>,
    rows: Vec<Row>,
    row_tags: Vec<isize>,
    themes: Option<Arc<Vec<ThemeInfo>>>,
    setting: ThemeSetting,
    filter: Filter,
    search: String,
    selected: Option<String>,
    sample_colors: Option<SampleColors>,
    /// The selected theme's colours that are hard to read, and whether it
    /// is a light one.
    hard: (Vec<Option<usize>>, bool),
    /// Counts slider moves: only the last one is saved.
    turn: u64,
}

thread_local! {
    static CHOOSER: RefCell<Option<Chooser>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Chooser) -> R) -> Option<R> {
    CHOOSER.with(|c| c.try_borrow_mut().ok()?.as_mut().map(f))
}

fn rect(r: Rect) -> objc2_foundation::NSRect {
    controls::rect(r[0], r[1], r[2], r[3])
}

fn place(view: &AnyObject, r: Rect, mask: usize) {
    controls::set_frame(view, rect(r));
    controls::set_autoresizing(view, mask);
}

/// The configuration in force.
fn config() -> crabitty_config::Config {
    app::with_app(|a| a.config_now())
        .flatten()
        .unwrap_or_default()
}

/// Opens the chooser, or brings it to the front. From a fresh turn of the
/// main queue (`Host::open_theme_chooser`).
pub(crate) fn open() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    if CHOOSER.with(|c| c.borrow().is_none()) {
        build(mtm);
    }
    refresh();
    if let Some(w) = with(|c| c.window.clone()) {
        controls::show(&w);
    }
    load_list(0);
}

/// Whether the chooser is open (tests).
pub(crate) fn is_open() -> bool {
    with(|c| controls::is_visible(&c.window)).unwrap_or(false)
}

/// The names of the themes the list shows (tests).
pub(crate) fn shown() -> Vec<String> {
    with(|c| shown_entries(c))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| match e {
            Entry::Theme(n) => Some(n),
            Entry::Heading(_) => None,
        })
        .collect()
}

/// Selects theme `name` as a click would (tests).
pub(crate) fn select_named(name: &str) {
    select(name.to_owned());
}

/// The sample's text and the line about hard-to-read colours (tests).
pub(crate) fn sample_text() -> (String, String) {
    with(|c| (controls::text(&c.sample), controls::text(&c.note))).unwrap_or_default()
}

/// A configuration reload: the marks, the switch and the sliders follow.
pub(crate) fn config_reloaded() {
    if is_open() {
        controls::defer(refresh);
    }
}

fn build(mtm: MainThreadMarker) {
    let (w, h) = metrics::WINDOW;
    let window = controls::window(mtm, TITLE, w, h);
    let root = controls::flipped_view(mtm, w, h);
    controls::set_content_view(&window, &root);
    let f = view::frame(w, h);
    let add = |v: &AnyObject, r: Rect, mask: usize| {
        place(v, r, mask);
        controls::add(&root, v);
    };

    let search = controls::search_field(SEARCH);
    add(&search, f.search, 0);
    controls::on_action(mtm, &search, |sender| {
        let text = controls::text(sender);
        controls::defer(move || {
            if with(|c| c.search = text).is_some() {
                list();
            }
        });
    });
    let labels: Vec<&str> = Filter::EACH.iter().map(|f| f.label()).collect();
    let filter_control = controls::segments(mtm, &labels, 0);
    add(&filter_control, f.filter, 0);
    controls::on_action(mtm, &filter_control, |sender| {
        let i = controls::segment(sender);
        controls::defer(move || {
            let filter = Filter::EACH.get(i).copied().unwrap_or(Filter::All);
            if with(|c| c.filter = filter).is_some() {
                list();
            }
        });
    });
    let list_doc = controls::flipped_view(mtm, f.list[2], f.list[3]);
    let list_scroll = controls::scroll_view(rect(f.list), &list_doc);
    add(&list_scroll, f.list, controls::HEIGHT_SIZABLE);

    let tab_bar = controls::swatch(rect(f.tabs), (40, 40, 40), false);
    add(&tab_bar, f.tabs, WIDTH_SIZABLE);
    let tab_w = 150.0;
    let tab_active = controls::swatch(
        controls::rect(0.0, 0.0, tab_w, f.tabs[3]),
        (60, 60, 60),
        false,
    );
    controls::add(&tab_bar, &tab_active);
    let tab_active_text = controls::label(SAMPLE_TAB, Tone::Hint);
    controls::set_frame(
        &tab_active_text,
        controls::rect(
            f.tabs[0] + 10.0,
            f.tabs[1] + 4.0,
            tab_w - 20.0,
            metrics::LINE,
        ),
    );
    controls::add(&root, &tab_active_text);
    let tab_other_text = controls::label(SAMPLE_OTHER_TAB, Tone::Hint);
    controls::set_frame(
        &tab_other_text,
        controls::rect(
            f.tabs[0] + tab_w + 10.0,
            f.tabs[1] + 4.0,
            tab_w - 20.0,
            metrics::LINE,
        ),
    );
    controls::add(&root, &tab_other_text);
    let sample_box = controls::swatch(rect(f.sample), (0, 0, 0), true);
    add(&sample_box, f.sample, WIDTH_SIZABLE);
    let sample = controls::wrapping_label("", Tone::Plain);
    place(
        &sample,
        [
            f.sample[0] + 12.0,
            f.sample[1] + 10.0,
            f.sample[2] - 24.0,
            f.sample[3] - 20.0,
        ],
        WIDTH_SIZABLE,
    );
    controls::add(&root, &sample);
    let note = controls::wrapping_label("", Tone::Hint);
    add(&note, f.note, WIDTH_SIZABLE);
    let name = controls::label("", Tone::Title);
    add(&name, f.name, WIDTH_SIZABLE);
    let credit = controls::label("", Tone::Hint);
    add(&credit, f.credit, WIDTH_SIZABLE);

    let follow = controls::checkbox(mtm, FOLLOW, false);
    add(&follow, f.follow, 0);
    controls::on_action(mtm, &follow, |sender| {
        let on = controls::is_on(sender);
        controls::defer(move || follow_switched(on));
    });
    let use_first = controls::button(mtm, model::USE_THIS);
    add(&use_first, f.use_first, 0);
    controls::make_default(&use_first);
    controls::on_action(mtm, &use_first, |_| controls::defer(|| use_button(0)));
    let use_second = controls::button(mtm, model::USE_LIGHT);
    add(&use_second, f.use_second, 0);
    controls::on_action(mtm, &use_second, |_| controls::defer(|| use_button(1)));
    let named = controls::label("", Tone::Hint);
    add(&named, f.named, WIDTH_SIZABLE);

    let style_title = controls::label(STYLE_TITLE, Tone::Plain);
    add(&style_title, f.style.0, 0);
    let style_labels = vec![
        crabitty_core::settings::choice_label("window.style", "solid"),
        crabitty_core::settings::choice_label("window.style", "glass"),
    ];
    let style = controls::popup(&style_labels, Some(0));
    add(&style, f.style.1, 0);
    controls::on_action(mtm, &style, |sender| {
        let glass = controls::popup_index(sender) == Some(1);
        controls::defer(move || {
            let v = if glass { "glass" } else { "solid" };
            write(vec![Edit::set("window.style", Value::String(v.to_owned()))]);
        });
    });

    let opacity_title = controls::label(OPACITY_TITLE, Tone::Plain);
    add(&opacity_title, f.opacity.0, 0);
    controls::set_tooltip(&opacity_title, model::OPACITY_HELP);
    let opacity = controls::slider(mtm, 100.0, OPACITY_RANGE.0, OPACITY_RANGE.1, true);
    add(&opacity, f.opacity.1, 0);
    let opacity_value = controls::label("", Tone::Plain);
    add(&opacity_value, f.opacity.2, 0);
    controls::on_action(mtm, &opacity, |sender| {
        let v = controls::slider_value(sender).round();
        if let Some((label, turn)) = with(|c| {
            c.turn += 1;
            (c.opacity_value.clone(), c.turn)
        }) {
            controls::set_text(&label, &format!("{v}%"));
            save_later(turn, Slider::Opacity(v));
        }
    });

    let contrast_title = controls::label(CONTRAST_TITLE, Tone::Plain);
    add(&contrast_title, f.contrast.0, 0);
    controls::set_tooltip(&contrast_title, model::CONTRAST_HELP);
    let contrast = controls::slider(mtm, 4.5, CONTRAST_RANGE.0, CONTRAST_RANGE.1, true);
    add(&contrast, f.contrast.1, 0);
    let contrast_value = controls::label("", Tone::Plain);
    add(&contrast_value, f.contrast.2, 0);
    controls::on_action(mtm, &contrast, |sender| {
        let v = model::contrast_step(controls::slider_value(sender));
        if let Some((label, turn)) = with(|c| {
            c.turn += 1;
            (c.contrast_value.clone(), c.turn)
        }) {
            controls::set_text(&label, &model::contrast_label(v));
            // The sample follows the slider at once.
            draw_sample(v as f32);
            save_later(turn, Slider::Contrast(v));
        }
    });

    let status = controls::label("", Tone::Hint);
    add(&status, f.status, WIDTH_SIZABLE | MIN_Y_MARGIN);

    CHOOSER.with(|c| {
        *c.borrow_mut() = Some(Chooser {
            window,
            list_doc,
            list_scroll,
            tab_bar,
            tab_active,
            tab_active_text,
            tab_other_text,
            sample_box,
            sample,
            note,
            name,
            credit,
            follow,
            use_first,
            use_second,
            named,
            style,
            opacity,
            opacity_value,
            contrast,
            contrast_value,
            status,
            rows: Vec::new(),
            row_tags: Vec::new(),
            themes: None,
            setting: ThemeSetting::Name(crabitty_config::model::DEFAULT_THEME.to_owned()),
            filter: Filter::All,
            search: String::new(),
            selected: None,
            sample_colors: None,
            hard: (Vec::new(), false),
            turn: 0,
        });
    });
}

/// A slider's value to save.
#[derive(Clone, Copy, Debug)]
enum Slider {
    Opacity(f64),
    Contrast(f64),
}

/// Saves a slider's value once it has not moved for a moment.
fn save_later(turn: u64, value: Slider) {
    let (kind, v) = match value {
        Slider::Opacity(v) => (0u8, v),
        Slider::Contrast(v) => (1u8, v),
    };
    let d = std::time::Duration::from_millis(SLIDER_SAVE_MS);
    let run = move || {
        let last = with(|c| c.turn == turn).unwrap_or(false);
        if !last {
            return;
        }
        let edit = if kind == 0 {
            model::edit_opacity(v)
        } else {
            model::edit_contrast(v)
        };
        write(vec![edit]);
    };
    match DispatchTime::try_from(d) {
        Ok(when) => {
            let _ = DispatchQueue::main().after(when, run);
        }
        Err(()) => DispatchQueue::main().exec_async(run),
    }
}

/// The values in force, shown again: the theme setting, the marks, the
/// switch, the buttons and the three rows below.
fn refresh() {
    let config = config();
    let prefers_dark = Some(sys::prefers_dark());
    let glass = config.window.style == WindowStyle::Glass;
    let opacity =
        model::opacity_shown(Some(&Value::Float(f64::from(config.window.opacity))), glass);
    let contrast = model::contrast_shown(Some(&Value::Float(f64::from(
        config.colors.minimum_contrast,
    ))));
    let Some(parts) = with(|c| {
        c.setting = config.theme.clone();
        let follows = matches!(c.setting, ThemeSetting::FollowSystem { .. });
        if c.selected.is_none() {
            c.selected = Some(model::in_use(&c.setting, prefers_dark).to_owned());
        }
        (
            follows,
            c.follow.clone(),
            c.use_first.clone(),
            c.use_second.clone(),
            c.named.clone(),
            c.style.clone(),
            c.opacity.clone(),
            c.opacity_value.clone(),
            c.contrast.clone(),
            c.contrast_value.clone(),
            c.themes.clone(),
            c.setting.clone(),
        )
    }) else {
        return;
    };
    let (
        follows,
        follow,
        use_first,
        use_second,
        named,
        style,
        opacity_s,
        opacity_v,
        contrast_s,
        contrast_v,
        themes,
        setting,
    ) = parts;
    controls::set_on(&follow, follows);
    let (first, second) = view::use_buttons(follows);
    controls::set_text(&use_first, first);
    controls::set_hidden(&use_second, second.is_none());
    if let Some(t) = second {
        controls::set_text(&use_second, t);
    }
    let list = themes.as_deref().map_or(&[][..], |v| v.as_slice());
    controls::set_text(
        &named,
        &if follows {
            model::setting_text(list, &setting)
        } else {
            String::new()
        },
    );
    controls::select_popup(&style, usize::from(glass));
    controls::set_slider(&opacity_s, opacity.0, opacity.1);
    controls::set_text(&opacity_v, &format!("{}%", opacity.0));
    controls::set_slider(&contrast_s, contrast, CONTRAST_RANGE.1);
    controls::set_text(&contrast_v, &model::contrast_label(contrast));
    marks();
    show_sample();
}

/// The list of themes, when the process has listed them; tries again a
/// little later while it has not.
fn load_list(tries: u32) {
    let loaded = with(|c| c.themes.is_some()).unwrap_or(true);
    if loaded {
        return;
    }
    let themes = app::with_app(|a| a.instance().process_state().themes()).flatten();
    match themes {
        Some(t) => {
            with(|c| c.themes = Some(t));
            list();
            refresh();
        }
        None => {
            if tries == 0 {
                list();
            }
            if tries < LIST_TRIES {
                let d = std::time::Duration::from_millis(LIST_RETRY_MS);
                if let Ok(when) = DispatchTime::try_from(d) {
                    let _ = DispatchQueue::main().after(when, move || load_list(tries + 1));
                }
            }
        }
    }
}

fn shown_entries(c: &Chooser) -> Vec<Entry> {
    c.themes
        .as_ref()
        .map(|l| model::entries(l, c.filter, &c.search))
        .unwrap_or_default()
}

/// The list made again for the filter and the search.
fn list() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some((doc, scroll, entries, loaded, old, themes)) = with(|c| {
        (
            c.list_doc.clone(),
            c.list_scroll.clone(),
            shown_entries(c),
            c.themes.is_some(),
            std::mem::take(&mut c.row_tags),
            c.themes.clone(),
        )
    }) else {
        return;
    };
    controls::forget(&old);
    controls::clear(&doc);
    let (width, height) = controls::scroll_content_size(&scroll);
    let (laid, total) = view::list_rows(&entries, width);
    let mut rows = Vec::with_capacity(laid.len());
    let mut tags = Vec::with_capacity(laid.len());
    let all = themes.as_deref().map_or(&[][..], |v| v.as_slice());
    for r in laid {
        match r {
            ListRow::Heading { text, at } => {
                let l = controls::label(&text, Tone::Heading);
                place(&l, at, 0);
                controls::add(&doc, &l);
            }
            ListRow::Theme {
                name,
                button,
                caption,
                swatches,
            } => {
                let Some(t) = all.iter().find(|t| t.name == name) else {
                    continue;
                };
                let b = controls::toggle_button(mtm, &t.title);
                place(&b, button, 0);
                controls::add(&doc, &b);
                let n = name.clone();
                tags.push(controls::on_action(mtm, &b, move |_| {
                    let n = n.clone();
                    controls::defer(move || select(n));
                }));
                let cap = controls::label(model::caption(t.light), Tone::Hint);
                place(&cap, caption, 0);
                controls::add(&doc, &cap);
                for (s, c) in swatches.iter().zip(model::swatches(&t.preview)) {
                    let sw = controls::swatch(rect(*s), view::rgb(c), true);
                    controls::add(&doc, &sw);
                }
                rows.push(Row {
                    name,
                    title: t.title.clone(),
                    button: b,
                });
            }
        }
    }
    if entries.is_empty() {
        let l = controls::label(if loaded { NO_MATCH } else { LOADING }, Tone::Hint);
        place(&l, [8.0, 8.0, width - 16.0, metrics::LINE], 0);
        controls::add(&doc, &l);
    }
    controls::set_frame(&doc, controls::rect(0.0, 0.0, width, total.max(height)));
    controls::scroll_to_top(&scroll);
    with(|c| {
        c.rows = rows;
        c.row_tags = tags;
    });
    marks();
}

/// The check mark on the theme in use and the selection on the selected
/// one.
fn marks() {
    with(|c| {
        let in_use: Vec<String> = match &c.setting {
            ThemeSetting::Name(n) => vec![n.clone()],
            ThemeSetting::FollowSystem { dark, light } => vec![dark.clone(), light.clone()],
        };
        for r in &c.rows {
            let mark = if in_use.contains(&r.name) { MARK } else { "" };
            controls::set_text(&r.button, &format!("{mark}{}", r.title));
            controls::set_on(&r.button, c.selected.as_deref() == Some(r.name.as_str()));
        }
    });
}

/// A theme of the list was chosen: the sample shows it.
fn select(name: String) {
    if with(|c| c.selected = Some(name)).is_none() {
        return;
    }
    marks();
    show_sample();
}

/// The selected theme's colours read again and drawn.
fn show_sample() {
    let Some((name, info)) = with(|c| {
        let name = c.selected.clone()?;
        let info = c
            .themes
            .as_ref()
            .and_then(|l| l.iter().find(|t| t.name == name).cloned());
        Some((name, info))
    })
    .flatten() else {
        return;
    };
    let colors = app::with_app(|a| a.instance().process_state().theme_colors(&name));
    let parts = with(|c| {
        match colors {
            Some(Ok(cs)) => {
                let s = SampleColors::from_colors(&cs);
                let light = info.as_ref().map_or_else(|| s.light(), |t| t.light);
                c.hard = (s.hard_to_read(), light);
                c.sample_colors = Some(s);
            }
            _ => {
                c.sample_colors = None;
                c.hard.0.clear();
            }
        }
        (c.name.clone(), c.credit.clone(), c.sample.clone())
    });
    let Some((title, credit, sample)) = parts else {
        return;
    };
    controls::set_text(
        &title,
        info.as_ref().map_or(name.as_str(), |t| t.title.as_str()),
    );
    controls::set_text(
        &credit,
        &info.as_ref().and_then(model::credit).unwrap_or_default(),
    );
    let minimum = with(|c| model::contrast_step(controls::slider_value(&c.contrast)) as f32)
        .unwrap_or(crabitty_config::model::DEFAULT_MINIMUM_CONTRAST);
    if !draw_sample(minimum) {
        controls::set_text(&sample, UNREADABLE);
    }
}

/// Draws the sample with `minimum` as the minimum contrast; `false` when
/// there are no colours to draw with.
fn draw_sample(minimum: f32) -> bool {
    let Some(parts) = with(|c| {
        let s = c.sample_colors.clone()?;
        Some((
            s,
            c.hard.clone(),
            c.sample.clone(),
            c.sample_box.clone(),
            c.note.clone(),
            c.tab_bar.clone(),
            c.tab_active.clone(),
            c.tab_active_text.clone(),
            c.tab_other_text.clone(),
        ))
    })
    .flatten() else {
        return false;
    };
    let (s, hard, sample, sample_box, note, bar, active, active_text, other_text) = parts;
    controls::set_swatch(&sample_box, view::rgb(s.background));
    controls::set_swatch(&bar, view::rgb(s.tab_bar));
    controls::set_swatch(&active, view::rgb(s.tab_active_bg));
    controls::set_text_colour(&active_text, view::rgb(s.tab_active_fg));
    controls::set_text_colour(&other_text, view::rgb(s.tab_inactive_fg));
    controls::set_runs(
        &sample,
        &view::sample_runs(&s, minimum),
        metrics::SAMPLE_FONT,
    );
    let line = model::hard_to_read_note(&hard.0, hard.1, f64::from(minimum)).unwrap_or_default();
    controls::set_text(&note, &line);
    true
}

/// Writes `edits`; the line at the bottom says how it went.
fn write(edits: Vec<Edit>) {
    let line = match app::with_app(|a| a.instance_mut().apply_setting(&edits)) {
        Some(Ok(())) => SAVED.to_owned(),
        Some(Err(e)) => e.to_string(),
        None => return,
    };
    if let Some(l) = with(|c| c.status.clone()) {
        controls::set_text(&l, &line);
        controls::set_tone(
            &l,
            if line == SAVED {
                Tone::Hint
            } else {
                Tone::Error
            },
        );
    }
}

/// Saves `setting` as the theme.
fn save(setting: ThemeSetting) {
    write(vec![model::edit_setting(&setting)]);
    with(|c| c.setting = setting);
    marks();
}

/// "Use this theme", or "Use for dark mode" (0) and "Use for light mode"
/// (1) while the theme follows the system's mode.
fn use_button(which: usize) {
    let Some((selected, setting)) = with(|c| (c.selected.clone(), c.setting.clone())) else {
        return;
    };
    let Some(name) = selected else { return };
    let setting = match &setting {
        ThemeSetting::FollowSystem { dark, light } => {
            let mode = if which == 0 { Mode::Dark } else { Mode::Light };
            let (dark, light) = model::assign((dark, light), mode, &name);
            ThemeSetting::FollowSystem { dark, light }
        }
        ThemeSetting::Name(_) => ThemeSetting::Name(name),
    };
    save(setting);
}

/// The switch was flipped. On: the theme in use stays on its own side and
/// gets a partner for the other. Off: the theme shown becomes the single
/// theme.
fn follow_switched(on: bool) {
    let prefers_dark = Some(sys::prefers_dark());
    let Some(setting) = with(|c| {
        let now = model::in_use(&c.setting, prefers_dark).to_owned();
        if on {
            let list = c.themes.as_deref().map_or(&[][..], |v| v.as_slice());
            let (dark, light) = model::follow_pair(list, &now);
            ThemeSetting::FollowSystem { dark, light }
        } else {
            ThemeSetting::Name(c.selected.clone().unwrap_or(now))
        }
    }) else {
        return;
    };
    save(setting);
    refresh();
}
