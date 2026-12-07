//! The theme chooser: a window opened on demand ("Choose Theme…" in the
//! palette, "Choose…" on the settings window's Theme row), one per
//! process, raised when it is already open. Nothing of it exists before
//! it is first opened: no widget, no list, no style sheet.
//!
//! - Left: a search field, the filter (all, dark, light) and the themes
//!   under group headings: our own first, then the families of other
//!   projects, then the user's theme files. A row has the title, "Dark" or
//!   "Light" and a strip of swatches; the theme in use has a check mark.
//! - Right: sample terminal output in the colours of the selected theme
//!   (`ProcessState::theme_colors`), in the terminal's font and size, with
//!   a line below it when some of those colours are hard to read on the
//!   background, then the title and the credit; the switch for following the
//!   system's dark and light mode with the buttons that save the choice;
//!   and the window style, the background opacity and the minimum
//!   contrast, which the sample follows while its slider moves.
//! - Selecting a row changes the sample only. A button, the switch, Enter
//!   or a double click on a row writes the user config file through
//!   `Instance::apply_setting`, as the settings window does; the running
//!   windows change through the config reload.
//!
//! The list model (grouping, filtering, the partner theme, the edits and
//! the sample with its colours) is plain data in the core
//! (`crabitty_core::theme_choice`, shared with the macOS shell) and is
//! tested there without GTK.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crabitty_config::edit::{Edit, Value};
use crabitty_config::model::{DEFAULT_MINIMUM_CONTRAST, DEFAULT_THEME, ThemeSetting};
use crabitty_core::instance::{ThemeInfo, ThemeRgb as Rgb};
use crabitty_core::settings::{SettingRow, SettingsModel, ValueSource, Widget};
use gtk4::prelude::*;
use gtk4::{gdk, glib, graphene, gsk, pango};

use super::app::App;

// The list, the edits, the sample and its colours are shared with the
// macOS shell (`crabitty_core::theme_choice`).
pub(crate) use crabitty_core::theme_choice::*;

fn escape(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
}

/// The sample as Pango markup: every stretch with its colours, drawn
/// with `minimum` as the minimum contrast.
pub(crate) fn sample_markup(colors: &SampleColors, minimum: f32) -> String {
    let mut out = String::new();
    for (i, line) in sample_lines().iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        for s in line {
            let (fg, bg) = colors.drawn(s.role, minimum);
            out.push_str("<span foreground=\"");
            out.push_str(&hex(fg));
            out.push('"');
            if let Some(bg) = bg {
                out.push_str(" background=\"");
                out.push_str(&hex(bg));
                out.push('"');
            }
            if s.bold {
                out.push_str(" weight=\"bold\"");
            }
            out.push('>');
            escape(s.text, &mut out);
            out.push_str("</span>");
        }
    }
    out
}

/// The style sheet that colours the sample's box and its tab bar.
pub(crate) fn sample_css(c: &SampleColors) -> String {
    format!(
        "window.theme-chooser .theme-sample {{ background-color: {bg}; color: {fg}; }}\n\
         window.theme-chooser .theme-sample .sample-tabs {{ background-color: {bar}; }}\n\
         window.theme-chooser .theme-sample .sample-tab {{ color: {inactive}; }}\n\
         window.theme-chooser .theme-sample .sample-tab.active {{ background-color: {active_bg}; \
         color: {active_fg}; box-shadow: inset 0 2px {accent}; }}\n",
        bg = hex(c.background),
        fg = hex(c.foreground),
        bar = hex(c.tab_bar),
        inactive = hex(c.tab_inactive_fg),
        active_bg = hex(c.tab_active_bg),
        active_fg = hex(c.tab_active_fg),
        accent = hex(c.accent),
    )
}

/// The font family list for the sample: the configured families, then
/// the system's monospace font.
pub(crate) fn sample_font_family(family: &[String]) -> String {
    let mut names: Vec<&str> = family
        .iter()
        .map(|f| f.trim())
        .filter(|f| !f.is_empty() && !f.contains(','))
        .collect();
    names.push("monospace");
    names.join(",")
}

/// What stays the same for every theme: the sample's shape and the list's
/// spacing. The colours come from [`sample_css`].
const CSS: &str = "
window.theme-chooser .theme-sample { border-radius: 8px; border: 1px solid alpha(currentColor, 0.2); }
window.theme-chooser .theme-sample .sample-tab { padding: 5px 14px; font-size: smaller; }
window.theme-chooser .theme-sample .sample-text { padding: 10px 12px 12px 12px; }
window.theme-chooser .theme-list row { padding: 5px 8px; }
window.theme-chooser .theme-list .theme-group { padding: 12px 10px 4px 10px; }
window.theme-chooser .theme-card { padding: 12px; }
";

/// Swatch size in a list row and on a card, in logical pixels.
const SWATCH: f32 = 14.0;

/// How many choosers this process built (tests: none at start-up, one
/// however often it is opened).
static BUILT: AtomicUsize = AtomicUsize::new(0);

/// How many choosers this process built.
pub(crate) fn built() -> usize {
    BUILT.load(Ordering::Relaxed)
}

/// A button of the chooser (tests press them by name).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Press {
    /// "Use this theme".
    Single,
    /// "Use for dark mode".
    Dark,
    /// "Use for light mode".
    Light,
}

/// The theme chooser window.
pub(crate) struct Chooser {
    pub(crate) window: gtk4::Window,
    inner: Rc<Inner>,
}

struct ListRow {
    name: String,
    row: gtk4::ListBoxRow,
    check: gtk4::Label,
}

struct Card {
    frame: gtk4::Frame,
    title: gtk4::Label,
    strip: gtk4::Picture,
    button: gtk4::Button,
}

struct StyleRow {
    control: gtk4::DropDown,
    values: Vec<String>,
    note: gtk4::Label,
}

struct OpacityRow {
    control: gtk4::Scale,
    value: gtk4::Label,
    note: gtk4::Label,
}

struct ContrastRow {
    control: gtk4::Scale,
    value: gtk4::Label,
    note: gtk4::Label,
}

struct State {
    themes: Option<Arc<Vec<ThemeInfo>>>,
    /// The theme setting in force.
    setting: ThemeSetting,
    prefers_dark: Option<bool>,
    filter: Filter,
    search: String,
    selected: Option<String>,
    /// What this window last saved, until the reload shows it.
    written: Option<(ThemeSetting, Instant)>,
}

struct Inner {
    app: Weak<App>,
    window: gtk4::Window,
    search: gtk4::SearchEntry,
    filters: Vec<gtk4::ToggleButton>,
    list: gtk4::ListBox,
    scroller: gtk4::ScrolledWindow,
    empty: gtk4::Label,
    sample_text: gtk4::Label,
    /// The line under the sample about colours that are hard to read.
    hard_note: gtk4::Label,
    name: gtk4::Label,
    credit: gtk4::Label,
    follow: gtk4::Switch,
    use_single: gtk4::Button,
    cards: gtk4::Box,
    dark: Card,
    light: Card,
    style: Option<StyleRow>,
    opacity: Option<OpacityRow>,
    contrast: Option<ContrastRow>,
    status: gtk4::Label,
    /// The sample's colours, reloaded for every selected theme.
    css: gtk4::CssProvider,
    /// The selected theme's colours, kept so that the contrast slider
    /// redraws the sample without reading the theme again.
    sample_colors: RefCell<Option<SampleColors>>,
    /// The selected theme's colours that are hard to read and whether it
    /// is a light theme, found when it is selected.
    hard_to_read: RefCell<(Vec<Option<usize>>, bool)>,
    rows: RefCell<Vec<ListRow>>,
    state: RefCell<State>,
    /// Controls are being filled from the configuration: no writes.
    filling: Cell<bool>,
    refresh_pending: Cell<bool>,
    /// Counts slider moves, so only the last one within a moment is saved.
    opacity_turn: Cell<u64>,
    /// The same for the contrast slider.
    contrast_turn: Cell<u64>,
}

fn rgba(c: Rgb) -> gdk::RGBA {
    gdk::RGBA::new(
        f32::from(c.0) / 255.0,
        f32::from(c.1) / 255.0,
        f32::from(c.2) / 255.0,
        1.0,
    )
}

/// The swatch strip: joined cells in a rounded outline that shows on
/// light and on dark window backgrounds.
fn strip_paintable(colors: &[Rgb]) -> Option<gdk::Paintable> {
    let width = SWATCH * colors.len() as f32;
    let snapshot = gtk4::Snapshot::new();
    let bounds = graphene::Rect::new(0.0, 0.0, width, SWATCH);
    let outline = gsk::RoundedRect::from_rect(bounds, 4.0);
    snapshot.push_rounded_clip(&outline);
    for (i, c) in colors.iter().enumerate() {
        snapshot.append_color(
            &rgba(*c),
            &graphene::Rect::new(i as f32 * SWATCH, 0.0, SWATCH, SWATCH),
        );
    }
    snapshot.pop();
    let edge = gdk::RGBA::new(0.5, 0.5, 0.5, 0.7);
    snapshot.append_border(&outline, &[1.0; 4], &[edge; 4]);
    snapshot.to_paintable(Some(&graphene::Size::new(width, SWATCH)))
}

fn strip_picture() -> gtk4::Picture {
    let p = gtk4::Picture::new();
    p.set_can_shrink(false);
    p.set_halign(gtk4::Align::End);
    p.set_valign(gtk4::Align::Center);
    p
}

fn dim(text: &str) -> gtk4::Label {
    let l = gtk4::Label::new(Some(text));
    l.set_xalign(0.0);
    l.set_wrap(true);
    l.add_css_class("dim-label");
    l
}

/// The text column of a settings row: title, help and a note that is
/// shown when the value cannot be changed here.
fn setting_text_column(r: &SettingRow) -> (gtk4::Box, gtk4::Label) {
    let text = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    text.set_hexpand(true);
    let title = gtk4::Label::new(Some(&r.title));
    title.set_xalign(0.0);
    title.add_css_class("heading");
    text.append(&title);
    if !r.help.is_empty() {
        let help = dim(&r.help);
        help.set_max_width_chars(48);
        text.append(&help);
    }
    let note = dim("");
    note.add_css_class("caption");
    note.set_visible(false);
    text.append(&note);
    (text, note)
}

fn card(caption: &str, button: &str) -> Card {
    let column = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    column.add_css_class("theme-card");
    let head = dim(caption);
    head.add_css_class("caption");
    column.append(&head);
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let title = gtk4::Label::new(None);
    title.set_xalign(0.0);
    title.set_hexpand(true);
    title.set_ellipsize(pango::EllipsizeMode::End);
    title.add_css_class("heading");
    line.append(&title);
    let strip = strip_picture();
    line.append(&strip);
    column.append(&line);
    let button = gtk4::Button::with_label(button);
    button.set_halign(gtk4::Align::Start);
    button.set_margin_top(4);
    column.append(&button);
    let frame = gtk4::Frame::new(None);
    frame.set_child(Some(&column));
    frame.set_hexpand(true);
    Card {
        frame,
        title,
        strip,
        button,
    }
}

impl Chooser {
    /// Builds the window (not shown) and starts filling it.
    pub(crate) fn new(app: &Rc<App>) -> Self {
        BUILT.fetch_add(1, Ordering::Relaxed);
        let window = gtk4::Window::builder()
            .title("Themes")
            .default_width(1100)
            .default_height(780)
            .build();
        // One of our windows: the shared style sheet draws it from the
        // theme, solid or glass.
        super::window_style::adopt(Some(app), &window);
        window.add_css_class("theme-chooser");
        // The fixed part of the style sheet once per process, when the
        // chooser first opens.
        thread_local! {
            static STYLED: Cell<bool> = const { Cell::new(false) };
        }
        let display = WidgetExt::display(&window);
        if !STYLED.with(|s| s.replace(true)) {
            let provider = gtk4::CssProvider::new();
            provider.load_from_string(CSS);
            gtk4::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
        let css = gtk4::CssProvider::new();
        gtk4::style_context_add_provider_for_display(
            &display,
            &css,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );

        // Left: search, filter, list.
        let search = gtk4::SearchEntry::new();
        search.set_placeholder_text(Some("Search themes"));
        search.set_key_capture_widget(Some(&window));
        let filter_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        filter_box.add_css_class("linked");
        filter_box.set_homogeneous(true);
        let mut filters: Vec<gtk4::ToggleButton> = Vec::new();
        for f in Filter::EACH {
            let b = gtk4::ToggleButton::with_label(f.label());
            if let Some(first) = filters.first() {
                b.set_group(Some(first));
            } else {
                b.set_active(true);
            }
            filter_box.append(&b);
            filters.push(b);
        }
        let list = gtk4::ListBox::new();
        list.set_selection_mode(gtk4::SelectionMode::Browse);
        list.set_activate_on_single_click(false);
        list.add_css_class("theme-list");
        let empty = dim(LOADING);
        empty.set_xalign(0.5);
        empty.set_margin_top(24);
        list.set_placeholder(Some(&empty));
        let scroller = gtk4::ScrolledWindow::builder()
            .child(&list)
            .vexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .build();
        let left = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        left.set_margin_top(12);
        left.set_margin_bottom(12);
        left.set_margin_start(12);
        left.set_margin_end(12);
        left.set_size_request(390, -1);
        left.append(&search);
        search.grab_focus();
        left.append(&filter_box);
        left.append(&scroller);

        // Right: the sample.
        let tabs = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        tabs.add_css_class("sample-tabs");
        let tab = gtk4::Label::new(Some(SAMPLE_TAB));
        tab.add_css_class("sample-tab");
        tab.add_css_class("active");
        tabs.append(&tab);
        let tab = gtk4::Label::new(Some(SAMPLE_OTHER_TAB));
        tab.add_css_class("sample-tab");
        tabs.append(&tab);
        let sample_text = gtk4::Label::new(None);
        sample_text.set_xalign(0.0);
        sample_text.set_yalign(0.0);
        sample_text.set_halign(gtk4::Align::Start);
        sample_text.set_selectable(false);
        sample_text.add_css_class("sample-text");
        // A sample wider than the window is cut at the edge, as a narrow
        // terminal cuts its lines; it never widens the window.
        let clip = gtk4::ScrolledWindow::builder()
            .child(&sample_text)
            .hscrollbar_policy(gtk4::PolicyType::External)
            .vscrollbar_policy(gtk4::PolicyType::Never)
            .propagate_natural_width(true)
            .build();
        let sample = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        sample.add_css_class("theme-sample");
        sample.set_overflow(gtk4::Overflow::Hidden);
        sample.append(&tabs);
        sample.append(&clip);
        let hard_note = dim("");
        hard_note.add_css_class("caption");
        hard_note.set_visible(false);

        // Title, credit and the button for a single theme.
        let name = gtk4::Label::new(None);
        name.set_xalign(0.0);
        name.add_css_class("title-3");
        let credit = dim("");
        let naming = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        naming.set_hexpand(true);
        naming.set_valign(gtk4::Align::Center);
        naming.append(&name);
        naming.append(&credit);
        let use_single = gtk4::Button::with_label(USE_THIS);
        use_single.add_css_class("suggested-action");
        use_single.set_valign(gtk4::Align::Center);
        let head = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        head.append(&naming);
        head.append(&use_single);

        // Dark and light.
        let follow = gtk4::Switch::new();
        follow.set_valign(gtk4::Align::Center);
        let follow_label = gtk4::Label::new(Some(FOLLOW));
        follow_label.set_xalign(0.0);
        follow_label.set_hexpand(true);
        follow_label.add_css_class("heading");
        let follow_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        follow_row.append(&follow_label);
        follow_row.append(&follow);
        let dark = card("Dark mode", USE_DARK);
        let light = card("Light mode", USE_LIGHT);
        let cards = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        cards.set_homogeneous(true);
        cards.append(&dark.frame);
        cards.append(&light.frame);
        cards.set_visible(false);

        // The window's look, with the settings window's wording.
        let model = app.instance.borrow().settings_model();
        let (style_box, style) = style_row(&model);
        let (opacity_box, opacity) = opacity_row(&model);
        let (contrast_box, contrast) = contrast_row(&model);

        let status = gtk4::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);

        let right = gtk4::Box::new(gtk4::Orientation::Vertical, 14);
        right.set_margin_top(12);
        right.set_margin_bottom(12);
        right.set_margin_start(16);
        right.set_margin_end(16);
        right.append(&sample);
        right.append(&hard_note);
        right.append(&head);
        right.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        right.append(&follow_row);
        right.append(&cards);
        right.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        if let Some(b) = &style_box {
            right.append(b);
        }
        if let Some(b) = &opacity_box {
            right.append(b);
        }
        if let Some(b) = &contrast_box {
            right.append(b);
        }
        right.append(&status);
        let right_scroll = gtk4::ScrolledWindow::builder()
            .child(&right)
            .hexpand(true)
            .vexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .build();
        let columns = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        columns.append(&left);
        columns.append(&gtk4::Separator::new(gtk4::Orientation::Vertical));
        columns.append(&right_scroll);
        window.set_child(Some(&columns));

        let inner = Rc::new(Inner {
            app: Rc::downgrade(app),
            window: window.clone(),
            search,
            filters,
            list,
            scroller,
            empty,
            sample_text,
            hard_note,
            name,
            credit,
            follow,
            use_single,
            cards,
            dark,
            light,
            style,
            opacity,
            contrast,
            status,
            css,
            sample_colors: RefCell::new(None),
            hard_to_read: RefCell::new((Vec::new(), false)),
            rows: RefCell::new(Vec::new()),
            state: RefCell::new(State {
                themes: None,
                setting: ThemeSetting::Name(DEFAULT_THEME.to_owned()),
                prefers_dark: None,
                filter: Filter::All,
                search: String::new(),
                selected: None,
                written: None,
            }),
            filling: Cell::new(false),
            refresh_pending: Cell::new(false),
            opacity_turn: Cell::new(0),
            contrast_turn: Cell::new(0),
        });
        inner.connect();
        inner.refresh();
        let name = {
            let st = inner.state.borrow();
            in_use(&st.setting, st.prefers_dark).to_owned()
        };
        inner.state.borrow_mut().selected = Some(name);
        inner.show_sample();
        if !inner.load_list() {
            // The list is made after the first frame: look again shortly
            // until it is there.
            let weak = Rc::downgrade(&inner);
            glib::timeout_add_local(Duration::from_millis(100), move || match weak.upgrade() {
                Some(inner) if !inner.load_list() => glib::ControlFlow::Continue,
                _ => glib::ControlFlow::Break,
            });
        }
        if inner.path_unknown() {
            inner
                .status
                .set_text("The location of your config file is not known.");
        }
        let weak_app = Rc::downgrade(app);
        let weak = Rc::downgrade(&inner);
        window.connect_close_request(move |w| {
            if let Some(inner) = weak.upgrade() {
                gtk4::style_context_remove_provider_for_display(&WidgetExt::display(w), &inner.css);
            }
            if let Some(a) = weak_app.upgrade() {
                a.theme_chooser.borrow_mut().take();
            }
            glib::Propagation::Proceed
        });
        Self { window, inner }
    }

    /// The config was reloaded: read it again (from a fresh main-loop
    /// turn).
    pub(crate) fn refresh_later(&self) {
        self.inner.refresh_later();
    }

    /// Closes the window when the process stops.
    pub(crate) fn destroy(&self) {
        gtk4::style_context_remove_provider_for_display(
            &WidgetExt::display(&self.window),
            &self.inner.css,
        );
        self.window.destroy();
    }

    /// Whether the list of themes has arrived (tests).
    pub(crate) fn loaded(&self) -> bool {
        self.inner.state.borrow().themes.is_some()
    }

    /// Selects a theme's row; `false` when the list does not show it
    /// (tests).
    pub(crate) fn select(&self, name: &str) -> bool {
        self.inner.select(name)
    }

    /// The selected theme (tests).
    pub(crate) fn selected(&self) -> Option<String> {
        self.inner.state.borrow().selected.clone()
    }

    /// The names of the rows on screen, in order (tests).
    pub(crate) fn shown(&self) -> Vec<String> {
        self.inner
            .rows
            .borrow()
            .iter()
            .filter(|r| r.row.is_mapped())
            .map(|r| r.name.clone())
            .collect()
    }

    /// The names of the rows that carry the check mark (tests).
    pub(crate) fn marked(&self) -> Vec<String> {
        self.inner
            .rows
            .borrow()
            .iter()
            .filter(|r| !r.check.text().is_empty())
            .map(|r| r.name.clone())
            .collect()
    }

    /// Types into the search field (tests).
    pub(crate) fn set_search(&self, text: &str) {
        self.inner.search.set_text(text);
    }

    /// Presses a filter button (tests).
    pub(crate) fn set_filter(&self, filter: Filter) {
        if let Some(i) = Filter::EACH.iter().position(|f| *f == filter) {
            self.inner.filters[i].set_active(true);
        }
    }

    /// Flips the switch as a click would (tests).
    pub(crate) fn set_follow(&self, on: bool) {
        self.inner.follow.set_active(on);
    }

    /// Whether the switch is on (tests).
    pub(crate) fn follows(&self) -> bool {
        self.inner.follow.is_active()
    }

    /// Presses a button as a click would (tests).
    pub(crate) fn press(&self, which: Press) {
        match which {
            Press::Single => self.inner.use_single.emit_clicked(),
            Press::Dark => self.inner.dark.button.emit_clicked(),
            Press::Light => self.inner.light.button.emit_clicked(),
        }
    }

    /// Picks a window style by its config value (tests).
    pub(crate) fn set_style(&self, value: &str) -> bool {
        let Some(s) = &self.inner.style else {
            return false;
        };
        match s.values.iter().position(|v| v == value) {
            Some(i) => {
                s.control.set_selected(i as u32);
                true
            }
            None => false,
        }
    }

    /// The opacity slider's value and its highest value, in percent (tests).
    pub(crate) fn opacity(&self) -> Option<(f64, f64)> {
        self.inner
            .opacity
            .as_ref()
            .map(|o| (o.control.value(), o.control.adjustment().upper()))
    }

    /// Moves the opacity slider (tests).
    pub(crate) fn set_opacity(&self, percent: f64) {
        if let Some(o) = &self.inner.opacity {
            o.control.set_value(percent);
        }
    }

    /// The contrast slider's value (tests).
    pub(crate) fn contrast(&self) -> Option<f64> {
        self.inner.contrast.as_ref().map(|c| c.control.value())
    }

    /// Moves the contrast slider (tests).
    pub(crate) fn set_contrast(&self, value: f64) {
        if let Some(c) = &self.inner.contrast {
            c.control.set_value(value);
        }
    }

    /// The label beside the contrast slider (tests).
    pub(crate) fn contrast_text(&self) -> Option<String> {
        self.inner
            .contrast
            .as_ref()
            .map(|c| c.value.text().to_string())
    }

    /// The sample's markup as it is shown (tests).
    pub(crate) fn sample(&self) -> String {
        self.inner.sample_text.label().to_string()
    }

    /// The line under the sample about colours that are hard to read,
    /// when it is shown (tests).
    pub(crate) fn hard_to_read(&self) -> Option<String> {
        let l = &self.inner.hard_note;
        l.is_visible().then(|| l.text().to_string())
    }

    /// The status line (last write error, if any).
    pub(crate) fn status(&self) -> String {
        self.inner.status.text().to_string()
    }

    /// The title and the credit under the sample (tests).
    pub(crate) fn named(&self) -> (String, String) {
        (
            self.inner.name.text().to_string(),
            self.inner.credit.text().to_string(),
        )
    }

    /// The text shown in place of the list, when it is (tests).
    pub(crate) fn placeholder(&self) -> Option<String> {
        let e = &self.inner.empty;
        e.is_mapped().then(|| e.text().to_string())
    }

    /// The titles on the two cards, dark then light (tests).
    pub(crate) fn cards(&self) -> (String, String) {
        (
            self.inner.dark.title.text().to_string(),
            self.inner.light.title.text().to_string(),
        )
    }
}

/// A value the command line or local.toml sets wins over what the chooser
/// writes: its control is off.
fn editable(r: &SettingRow) -> bool {
    r.editable && !super::settings_ui::locked(r)
}

/// Why a row's control is off, if it is: where the value that wins comes
/// from.
fn note_for(r: &SettingRow) -> Option<&'static str> {
    use crabitty_core::settings::view;
    if r.source == ValueSource::CommandLine {
        Some(view::source_label(r.source))
    } else if super::settings_ui::locked(r) {
        Some(view::LOCAL_FILE_LABEL)
    } else {
        None
    }
}

fn style_row(model: &SettingsModel) -> (Option<gtk4::Box>, Option<StyleRow>) {
    let Some(r) = model.row("window.style") else {
        return (None, None);
    };
    let Widget::Choice(values) = &r.widget else {
        return (None, None);
    };
    let labels = r.choice_labels();
    let names: Vec<&str> = labels.iter().map(String::as_str).collect();
    let control = gtk4::DropDown::from_strings(&names);
    control.set_valign(gtk4::Align::Center);
    let (text, note) = setting_text_column(r);
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    line.append(&text);
    line.append(&control);
    (
        Some(line),
        Some(StyleRow {
            control,
            values: values.clone(),
            note,
        }),
    )
}

fn opacity_row(model: &SettingsModel) -> (Option<gtk4::Box>, Option<OpacityRow>) {
    let Some(r) = model.row("window.opacity") else {
        return (None, None);
    };
    let control = gtk4::Scale::with_range(
        gtk4::Orientation::Horizontal,
        OPACITY_RANGE.0,
        OPACITY_RANGE.1,
        5.0,
    );
    control.set_draw_value(false);
    control.set_size_request(200, -1);
    control.set_valign(gtk4::Align::Center);
    let value = gtk4::Label::new(None);
    value.set_width_chars(5);
    value.set_xalign(1.0);
    let mut shown = r.clone();
    shown.help = OPACITY_HELP.into();
    let (text, note) = setting_text_column(&shown);
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    line.append(&text);
    line.append(&control);
    line.append(&value);
    (
        Some(line),
        Some(OpacityRow {
            control,
            value,
            note,
        }),
    )
}

fn contrast_row(model: &SettingsModel) -> (Option<gtk4::Box>, Option<ContrastRow>) {
    let Some(r) = model.row("colors.minimum_contrast") else {
        return (None, None);
    };
    let control = gtk4::Scale::with_range(
        gtk4::Orientation::Horizontal,
        CONTRAST_RANGE.0,
        CONTRAST_RANGE.1,
        CONTRAST_STEP,
    );
    control.set_draw_value(false);
    control.set_size_request(200, -1);
    control.set_valign(gtk4::Align::Center);
    let value = gtk4::Label::new(None);
    value.set_width_chars(5);
    value.set_xalign(1.0);
    let mut shown = r.clone();
    shown.help = CONTRAST_HELP.into();
    let (text, note) = setting_text_column(&shown);
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    line.append(&text);
    line.append(&control);
    line.append(&value);
    (
        Some(line),
        Some(ContrastRow {
            control,
            value,
            note,
        }),
    )
}

impl Inner {
    fn connect(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.list.set_filter_func(move |row| {
            let Some(inner) = weak.upgrade() else {
                return true;
            };
            let st = inner.state.borrow();
            let name = row.widget_name();
            st.themes
                .as_ref()
                .and_then(|l| l.iter().find(|t| t.name == name.as_str()))
                .is_some_and(|t| matches(t, st.filter, &st.search))
        });
        let weak = Rc::downgrade(self);
        self.list.set_header_func(move |row, before| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let st = inner.state.borrow();
            let group = |r: &gtk4::ListBoxRow| {
                let name = r.widget_name();
                st.themes
                    .as_ref()
                    .and_then(|l| l.iter().find(|t| t.name == name.as_str()))
                    .map(heading)
            };
            let mine = group(row);
            if mine.is_some() && mine != before.and_then(group) {
                let l = dim(mine.as_deref().unwrap_or_default());
                l.add_css_class("heading");
                l.add_css_class("theme-group");
                row.set_header(Some(&l));
            } else {
                row.set_header(gtk4::Widget::NONE);
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_row_selected(move |_, row| {
            let (Some(inner), Some(row)) = (weak.upgrade(), row) else {
                return;
            };
            let name = row.widget_name().to_string();
            let changed = inner.state.borrow().selected.as_deref() != Some(name.as_str());
            if changed {
                inner.state.borrow_mut().selected = Some(name);
                inner.show_sample();
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_row_activated(move |_, _| {
            if let Some(inner) = weak.upgrade() {
                inner.use_selected();
            }
        });
        let weak = Rc::downgrade(self);
        self.search.connect_search_changed(move |s| {
            if let Some(inner) = weak.upgrade() {
                inner.state.borrow_mut().search = s.text().to_string();
                inner.filter_changed();
            }
        });
        let weak = Rc::downgrade(self);
        self.search.connect_activate(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.use_selected();
            }
        });
        let weak = Rc::downgrade(self);
        self.search.connect_stop_search(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.escape();
            }
        });
        // Up and Down move through the list while the search field has
        // the keyboard.
        let weak = Rc::downgrade(self);
        let arrows = gtk4::EventControllerKey::new();
        arrows.set_propagation_phase(gtk4::PropagationPhase::Capture);
        arrows.connect_key_pressed(move |_, key, _, _| {
            let delta = match key {
                gdk::Key::Down | gdk::Key::KP_Down => 1,
                gdk::Key::Up | gdk::Key::KP_Up => -1,
                _ => return glib::Propagation::Proceed,
            };
            if let Some(inner) = weak.upgrade() {
                inner.step(delta);
            }
            glib::Propagation::Stop
        });
        self.search.add_controller(arrows);
        let weak = Rc::downgrade(self);
        let esc = gtk4::EventControllerKey::new();
        esc.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape
                && let Some(inner) = weak.upgrade()
            {
                inner.escape();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.window.add_controller(esc);
        for (b, f) in self.filters.iter().zip(Filter::EACH) {
            let weak = Rc::downgrade(self);
            b.connect_toggled(move |b| {
                if b.is_active()
                    && let Some(inner) = weak.upgrade()
                {
                    inner.state.borrow_mut().filter = f;
                    inner.filter_changed();
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.use_single.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.use_for(None);
            }
        });
        for (card, mode) in [(&self.dark, Mode::Dark), (&self.light, Mode::Light)] {
            let weak = Rc::downgrade(self);
            card.button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.use_for(Some(mode));
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.follow.connect_active_notify(move |s| {
            if let Some(inner) = weak.upgrade()
                && !inner.filling.get()
            {
                inner.follow_switched(s.is_active());
            }
        });
        if let Some(style) = &self.style {
            let weak = Rc::downgrade(self);
            style.control.connect_selected_notify(move |d| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.filling.get() {
                    return;
                }
                let value = inner
                    .style
                    .as_ref()
                    .and_then(|s| s.values.get(d.selected() as usize).cloned());
                if let Some(v) = value {
                    inner.write(vec![Edit::set("window.style", Value::String(v))]);
                    inner.refresh_soon();
                }
            });
        }
        if let Some(opacity) = &self.opacity {
            let weak = Rc::downgrade(self);
            opacity.control.connect_value_changed(move |scale| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let percent = scale.value().round();
                if let Some(o) = &inner.opacity {
                    o.value.set_text(&format!("{percent:.0}%"));
                }
                if inner.filling.get() {
                    return;
                }
                // Saved once the slider rests, not for every step of a drag.
                let turn = inner.opacity_turn.get() + 1;
                inner.opacity_turn.set(turn);
                let weak = Rc::downgrade(&inner);
                glib::timeout_add_local_once(Duration::from_millis(250), move || {
                    if let Some(inner) = weak.upgrade()
                        && inner.opacity_turn.get() == turn
                    {
                        inner.write(vec![edit_opacity(percent)]);
                        inner.refresh_soon();
                    }
                });
            });
        }
        if let Some(contrast) = &self.contrast {
            let weak = Rc::downgrade(self);
            contrast.control.connect_value_changed(move |scale| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let value = contrast_step(scale.value());
                if let Some(c) = &inner.contrast {
                    c.value.set_text(&contrast_label(value));
                }
                // The sample follows the slider at once, and so does the
                // line under it.
                inner.draw_sample();
                inner.show_hard_to_read();
                if inner.filling.get() {
                    return;
                }
                // Saved once the slider rests, not for every step of a drag.
                let turn = inner.contrast_turn.get() + 1;
                inner.contrast_turn.set(turn);
                let weak = Rc::downgrade(&inner);
                glib::timeout_add_local_once(Duration::from_millis(250), move || {
                    if let Some(inner) = weak.upgrade()
                        && inner.contrast_turn.get() == turn
                    {
                        inner.write(vec![edit_contrast(value)]);
                        inner.refresh_soon();
                    }
                });
            });
        }
        let weak = Rc::downgrade(self);
        self.window.connect_is_active_notify(move |w| {
            if w.is_active()
                && let Some(inner) = weak.upgrade()
            {
                inner.refresh_later();
            }
        });
    }

    fn path_unknown(&self) -> bool {
        self.app
            .upgrade()
            .is_none_or(|a| a.instance.borrow().user_config_path().is_none())
    }

    /// Escape: clears the search, then closes the window.
    fn escape(&self) {
        if self.search.text().is_empty() {
            self.window.close();
        } else {
            self.search.set_text("");
        }
    }

    fn theme(&self, name: &str) -> Option<ThemeInfo> {
        let st = self.state.borrow();
        st.themes.as_ref()?.iter().find(|t| t.name == name).cloned()
    }

    /// Takes the list when it is ready and builds the rows; `false` while
    /// it is not.
    fn load_list(self: &Rc<Self>) -> bool {
        if self.state.borrow().themes.is_some() {
            return true;
        }
        let Some(app) = self.app.upgrade() else {
            return true;
        };
        let themes = app.instance.borrow().process_state().themes();
        let Some(themes) = themes else {
            return false;
        };
        self.state.borrow_mut().themes = Some(themes.clone());
        let mut rows = Vec::with_capacity(themes.len());
        for i in order(&themes) {
            let t = &themes[i];
            let row = gtk4::ListBoxRow::new();
            row.set_widget_name(&t.name);
            let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
            let check = gtk4::Label::new(None);
            check.set_width_chars(2);
            check.set_xalign(0.5);
            line.append(&check);
            let title = gtk4::Label::new(Some(&t.title));
            title.set_xalign(0.0);
            title.set_hexpand(true);
            title.set_ellipsize(pango::EllipsizeMode::End);
            line.append(&title);
            let kind = gtk4::Label::new(Some(caption(t.light)));
            kind.add_css_class("dim-label");
            kind.add_css_class("caption");
            kind.set_width_chars(5);
            kind.set_xalign(1.0);
            line.append(&kind);
            let strip = strip_picture();
            strip.set_paintable(strip_paintable(&swatches(&t.preview)).as_ref());
            line.append(&strip);
            row.set_child(Some(&line));
            self.list.append(&row);
            rows.push(ListRow {
                name: t.name.clone(),
                row,
                check,
            });
        }
        *self.rows.borrow_mut() = rows;
        self.empty.set_text(NO_MATCH);
        self.list.invalidate_filter();
        self.list.invalidate_headers();
        self.update_marks();
        self.update_follow();
        // The sample was drawn before the list: its title and credit are
        // known now.
        self.show_sample();
        let selected = self.state.borrow().selected.clone();
        if !selected.is_some_and(|n| self.select(&n)) {
            self.select_first();
        }
        true
    }

    fn shown_entries(&self) -> Vec<Entry> {
        let st = self.state.borrow();
        st.themes
            .as_ref()
            .map(|l| entries(l, st.filter, &st.search))
            .unwrap_or_default()
    }

    /// Selects a row that the list shows.
    fn select(self: &Rc<Self>, name: &str) -> bool {
        let shown = self
            .shown_entries()
            .iter()
            .any(|e| matches!(e, Entry::Theme(n) if n == name));
        let row = self
            .rows
            .borrow()
            .iter()
            .find(|r| r.name == name)
            .map(|r| r.row.clone());
        match row {
            Some(row) if shown => {
                self.list.select_row(Some(&row));
                self.scroll_to(row, 20);
                true
            }
            _ => false,
        }
    }

    fn select_first(self: &Rc<Self>) {
        if let Some(name) = step(&self.shown_entries(), None, 0) {
            self.select(&name);
        }
    }

    /// The arrow keys from the search field.
    fn step(self: &Rc<Self>, delta: i32) {
        let selected = self.state.borrow().selected.clone();
        if let Some(name) = step(&self.shown_entries(), selected.as_deref(), delta) {
            self.select(&name);
        }
    }

    /// Brings a row into view once the list has its size.
    fn scroll_to(self: &Rc<Self>, row: gtk4::ListBoxRow, tries: u8) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let bounds = row.compute_bounds(&inner.list).filter(|b| b.height() > 0.0);
            let Some(b) = bounds else {
                if tries > 0 && row.parent().is_some() {
                    let weak = Rc::downgrade(&inner);
                    glib::timeout_add_local_once(Duration::from_millis(30), move || {
                        if let Some(inner) = weak.upgrade() {
                            inner.scroll_to(row, tries - 1);
                        }
                    });
                }
                return;
            };
            let adj = inner.scroller.vadjustment();
            let top = f64::from(b.y());
            let bottom = f64::from(b.y() + b.height());
            // Room above for the group's heading.
            let lead = 40.0;
            if top - lead < adj.value() {
                adj.set_value((top - lead).max(0.0));
            } else if bottom > adj.value() + adj.page_size() {
                adj.set_value(bottom - adj.page_size());
            }
        });
    }

    /// The filter or the search changed.
    fn filter_changed(self: &Rc<Self>) {
        self.list.invalidate_filter();
        self.list.invalidate_headers();
        let selected = self.state.borrow().selected.clone();
        if !selected.is_some_and(|n| self.select(&n)) {
            self.select_first();
        }
    }

    /// Draws the sample in the selected theme's colours.
    fn show_sample(&self) {
        let Some(name) = self.state.borrow().selected.clone() else {
            return;
        };
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let colors = app.instance.borrow().process_state().theme_colors(&name);
        let info = self.theme(&name);
        match colors {
            Ok(c) => {
                let colors = SampleColors::from_colors(&c);
                self.css.load_from_string(&sample_css(&colors));
                let light = info.as_ref().map_or_else(|| colors.light(), |t| t.light);
                *self.hard_to_read.borrow_mut() = (colors.hard_to_read(), light);
                *self.sample_colors.borrow_mut() = Some(colors);
                self.draw_sample();
            }
            Err(_) => {
                *self.sample_colors.borrow_mut() = None;
                self.hard_to_read.borrow_mut().0.clear();
                self.sample_text.set_text("This theme could not be read.");
            }
        }
        self.show_hard_to_read();
        self.name
            .set_text(info.as_ref().map_or(name.as_str(), |t| t.title.as_str()));
        let credit = info.as_ref().and_then(credit);
        self.credit.set_text(credit.as_deref().unwrap_or(""));
        self.credit.set_visible(credit.is_some());
    }

    /// The minimum contrast the sample is drawn with: the slider's value,
    /// which is the setting's until the slider moves.
    fn sample_contrast(&self) -> f32 {
        self.contrast
            .as_ref()
            .map_or(DEFAULT_MINIMUM_CONTRAST, |c| {
                contrast_step(c.control.value()) as f32
            })
    }

    /// Shows or hides the line about colours that are hard to read, for
    /// the colours last read and the contrast slider's value.
    fn show_hard_to_read(&self) {
        let note = {
            let hard = self.hard_to_read.borrow();
            hard_to_read_note(&hard.0, hard.1, f64::from(self.sample_contrast()))
        };
        self.hard_note.set_text(note.as_deref().unwrap_or(""));
        self.hard_note.set_visible(note.is_some());
    }

    /// Draws the sample text in the colours last read, with the contrast
    /// slider's value.
    fn draw_sample(&self) {
        if let Some(colors) = self.sample_colors.borrow().as_ref() {
            self.sample_text
                .set_markup(&sample_markup(colors, self.sample_contrast()));
        }
    }

    /// Reads the configuration in force: the theme setting, the system's
    /// mode, the terminal font and the window rows.
    fn refresh(&self) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let config = app.config_in_force().unwrap_or_default();
        let prefers_dark = app
            .instance
            .borrow()
            .process_state()
            .config()
            .sources()
            .and_then(|s| s.prefers_dark);
        {
            let mut st = self.state.borrow_mut();
            let mut setting = config.theme.clone();
            // A reload takes a moment after a save: until it shows what
            // this window wrote, the written value stands.
            let pending = st
                .written
                .as_ref()
                .filter(|(want, at)| *want != setting && at.elapsed() < Duration::from_secs(3))
                .map(|(want, _)| want.clone());
            match pending {
                Some(want) => setting = want,
                None => st.written = None,
            }
            st.setting = setting;
            st.prefers_dark = prefers_dark;
        }
        let mut font = pango::FontDescription::new();
        font.set_family(&sample_font_family(&config.font.family));
        font.set_size((config.font.size.clamp(4.0, 200.0) * pango::SCALE as f32).round() as i32);
        let attrs = pango::AttrList::new();
        attrs.insert(pango::AttrFontDesc::new(&font));
        self.sample_text.set_attributes(Some(&attrs));
        self.update_marks();
        self.update_follow();
        let model = app.instance.borrow().settings_model();
        self.filling.set(true);
        if let (Some(s), Some(r)) = (&self.style, model.row("window.style")) {
            let current = match &r.current {
                Some(Value::String(v)) => Some(v.as_str()),
                _ => None,
            };
            if let Some(i) = s.values.iter().position(|v| Some(v.as_str()) == current) {
                s.control.set_selected(i as u32);
            }
            s.control.set_sensitive(editable(r));
            s.note.set_text(note_for(r).unwrap_or(""));
            s.note.set_visible(note_for(r).is_some());
        }
        if let (Some(o), Some(r)) = (&self.opacity, model.row("window.opacity")) {
            let glass = model
                .row("window.style")
                .is_some_and(|s| matches!(&s.current, Some(Value::String(v)) if v == "glass"));
            let (percent, highest) = opacity_shown(r.current.as_ref(), glass);
            o.control.set_range(OPACITY_RANGE.0, highest);
            o.control.set_value(percent);
            o.value.set_text(&format!("{percent:.0}%"));
            o.control.set_sensitive(editable(r));
            o.note.set_text(note_for(r).unwrap_or(""));
            o.note.set_visible(note_for(r).is_some());
        }
        if let (Some(c), Some(r)) = (&self.contrast, model.row("colors.minimum_contrast")) {
            let value = contrast_shown(r.current.as_ref());
            c.control.set_value(value);
            c.value.set_text(&contrast_label(value));
            c.control.set_sensitive(editable(r));
            c.note.set_text(note_for(r).unwrap_or(""));
            c.note.set_visible(note_for(r).is_some());
        }
        self.filling.set(false);
    }

    fn refresh_later(self: &Rc<Self>) {
        if self.refresh_pending.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                inner.refresh_pending.set(false);
                inner.refresh();
            }
        });
    }

    /// Reads the configuration again once the reload after a save has
    /// had time to arrive.
    fn refresh_soon(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(700), move || {
            if let Some(inner) = weak.upgrade() {
                inner.refresh_later();
            }
        });
    }

    /// The check mark on the row of the theme in use.
    fn update_marks(&self) {
        let name = {
            let st = self.state.borrow();
            in_use(&st.setting, st.prefers_dark).to_owned()
        };
        for r in self.rows.borrow().iter() {
            r.check
                .set_text(if r.name == name { "\u{2713}" } else { "" });
        }
    }

    /// The switch, the single button and the two cards.
    fn update_follow(&self) {
        let setting = self.state.borrow().setting.clone();
        let pair = match &setting {
            ThemeSetting::FollowSystem { dark, light } => Some((dark.clone(), light.clone())),
            ThemeSetting::Name(_) => None,
        };
        self.filling.set(true);
        self.follow.set_active(pair.is_some());
        self.filling.set(false);
        self.use_single.set_visible(pair.is_none());
        self.cards.set_visible(pair.is_some());
        if let Some((dark, light)) = pair {
            for (card, name) in [(&self.dark, dark), (&self.light, light)] {
                let info = self.theme(&name);
                card.title
                    .set_text(info.as_ref().map_or(name.as_str(), |t| t.title.as_str()));
                let strip = info
                    .as_ref()
                    .and_then(|t| strip_paintable(&swatches(&t.preview)));
                card.strip.set_paintable(strip.as_ref());
            }
        }
    }

    /// Writes edits to the user file, as the settings window does.
    fn write(&self, edits: Vec<Edit>) -> bool {
        let Some(app) = self.app.upgrade() else {
            return false;
        };
        if app.instance.borrow().user_config_path().is_none() {
            self.status
                .set_text("The location of your config file is not known.");
            return false;
        }
        // The core reads the file with its stamp, writes it losslessly and
        // retries once when another writer saved in between; a saved
        // `theme` replaces the session's (palette) choice.
        let result = app.instance.borrow_mut().apply_setting(&edits);
        match result {
            Ok(()) => {
                self.status.set_text("");
                true
            }
            Err(e) => {
                self.status.set_text(&format!("Not saved: {e}"));
                false
            }
        }
    }

    /// Saves a theme setting and shows it as saved.
    fn save(self: &Rc<Self>, setting: ThemeSetting) {
        if self.write(vec![edit_setting(&setting)]) {
            let mut st = self.state.borrow_mut();
            st.setting = setting.clone();
            st.written = Some((setting, Instant::now()));
        }
        self.update_marks();
        self.update_follow();
        self.refresh_soon();
    }

    /// A button: the selected theme as the single theme, or for one mode
    /// of the pair.
    fn use_for(self: &Rc<Self>, mode: Option<Mode>) {
        let (selected, setting) = {
            let st = self.state.borrow();
            (st.selected.clone(), st.setting.clone())
        };
        let Some(name) = selected else {
            return;
        };
        let setting = match (mode, &setting) {
            (Some(mode), ThemeSetting::FollowSystem { dark, light }) => {
                let (dark, light) = assign((dark, light), mode, &name);
                ThemeSetting::FollowSystem { dark, light }
            }
            _ => ThemeSetting::Name(name),
        };
        self.save(setting);
    }

    /// Enter or a double click: the single button, or the button of the
    /// selected theme's own mode.
    fn use_selected(self: &Rc<Self>) {
        let (follows, light) = {
            let st = self.state.borrow();
            let light = st.selected.as_ref().is_some_and(|n| {
                st.themes
                    .as_ref()
                    .is_some_and(|l| l.iter().any(|t| &t.name == n && t.light))
            });
            (
                matches!(st.setting, ThemeSetting::FollowSystem { .. }),
                light,
            )
        };
        let mode = follows.then_some(if light { Mode::Light } else { Mode::Dark });
        self.use_for(mode);
    }

    /// The switch was flipped by hand. On: the theme in use stays on its
    /// own side and gets a partner for the other. Off: the theme shown
    /// becomes the single theme.
    fn follow_switched(self: &Rc<Self>, on: bool) {
        let setting = {
            let st = self.state.borrow();
            let now = in_use(&st.setting, st.prefers_dark).to_owned();
            if on {
                let themes = st.themes.as_ref().map_or(&[][..], |l| l.as_slice());
                let (dark, light) = follow_pair(themes, &now);
                ThemeSetting::FollowSystem { dark, light }
            } else {
                ThemeSetting::Name(st.selected.clone().unwrap_or(now))
            }
        };
        self.save(setting);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::model::Colors;

    fn colors() -> Colors {
        let v = |n: u8| crabitty_config::ColorValue::new(n, n, n);
        Colors {
            foreground: v(200),
            background: v(10),
            selection_background: v(60),
            palette: (0..16).map(|i| v(100 + i)).collect(),
            // The defaults are a whole theme: unset every optional part.
            cursor: None,
            cursor_text: None,
            selection_foreground: None,
            accent: None,
            divider: None,
            tab_bar_background: None,
            tab_active_background: None,
            tab_active_foreground: None,
            tab_inactive_foreground: None,
            search_match_background: None,
            search_match_foreground: None,
            search_current_background: None,
            search_current_foreground: None,
            ..Colors::default()
        }
    }

    #[test]
    fn markup_and_style_sheet_carry_the_colours() {
        let c = SampleColors::from_colors(&colors());
        let m = sample_markup(&c, 1.0);
        assert_eq!(m.lines().count(), sample_lines().len());
        assert!(m.contains("<span foreground=\"#666666\" weight=\"bold\">you@harbor</span>"));
        assert!(
            m.contains("<span foreground=\"#c8c8c8\" background=\"#3c3c3c\">selected text</span>")
        );
        assert!(m.contains("<span foreground=\"#0a0a0a\" background=\"#c8c8c8\"> </span>"));
        // Quotes in the sample are escaped.
        assert!(m.contains("&quot;count&quot;"));
        assert!(!m.contains("\"count\""));
        let css = sample_css(&c);
        assert!(css.contains(".theme-sample { background-color: #0a0a0a; color: #c8c8c8; }"));
        assert!(css.contains("box-shadow: inset 0 2px #656565;"));
        let mut out = String::new();
        escape("a<b>&\"c\"", &mut out);
        assert_eq!(out, "a&lt;b&gt;&amp;&quot;c&quot;");
    }

    #[test]
    fn sample_font_is_the_terminals_then_monospace() {
        assert_eq!(sample_font_family(&[]), "monospace");
        assert_eq!(
            sample_font_family(&["Fira Code".into(), " ".into(), "Hack".into()]),
            "Fira Code,Hack,monospace"
        );
    }
}
