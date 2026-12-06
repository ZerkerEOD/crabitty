//! The help window: the parts on the left (the key sheet, then the short
//! pages), the part on the right, and above the key sheet a field that
//! filters it. Drawn from the core's `help::HelpModel` like the settings
//! window from its model, in the same style (`window_style.rs`).
//!
//! One help window per process: a second `open_help` brings it forward at
//! the part asked for (`help::HelpWindow`). It is built when first opened,
//! never before. The model is made again each time the window is opened
//! or becomes the active window, so a key changed in Settings shows
//! changed. Escape closes it.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use crabitty_core::help::{self, Block, HelpModel, HelpWindow, Inline, KeySection, Page};
use gtk4::glib;
use gtk4::prelude::*;

use super::app::App;
use super::window_style;

/// The window's widget name (tests find it by it).
pub(crate) const WIDGET_NAME: &str = "help";
/// The widget name of each line of the key sheet.
const KEY_LINE: &str = "help-key-line";

struct Help {
    window: gtk4::Window,
    app: Weak<App>,
    parts: gtk4::ListBox,
    heading: gtk4::Label,
    filter: gtk4::SearchEntry,
    content: gtk4::Box,
    scroll: gtk4::ScrolledWindow,
    model: RefCell<HelpModel>,
    /// The window changes its own list or field: their handlers do not
    /// fill it again.
    quiet: Cell<bool>,
    /// Lines of the key sheet shown now.
    key_lines: Cell<usize>,
}

thread_local! {
    /// Which part the window shows and whether it is open; kept while the
    /// window is closed, so it opens again where it was.
    static STATE: RefCell<HelpWindow> = RefCell::new(HelpWindow::default());
    /// The open window.
    static OPEN: RefCell<Option<Rc<Help>>> = const { RefCell::new(None) };
}

/// The model of the configuration and plugins in force now.
fn model_of(app: &App) -> HelpModel {
    match app.instance.try_borrow() {
        Ok(i) => HelpModel::for_process(i.process_state()),
        Err(_) => HelpModel::from_config(&crabitty_config::Config::default()),
    }
}

/// Opens the help window at `page` (a part name), or brings the open one
/// forward there. From a fresh main-loop turn (`Host::open_help`).
pub(crate) fn open(app: &Rc<App>, page: Option<&str>) {
    let model = model_of(app);
    STATE.with(|s| s.borrow_mut().open(&model, page));
    let existing = OPEN.with(|o| o.borrow().clone());
    let help = match existing {
        Some(h) => {
            *h.model.borrow_mut() = model;
            h
        }
        None => {
            let h = build(app, model);
            OPEN.with(|o| *o.borrow_mut() = Some(Rc::clone(&h)));
            h
        }
    };
    help.show_part();
    help.window.present();
}

/// Closes the help window, if it is open (tests).
pub(crate) fn close() {
    let open = OPEN.with(|o| o.borrow().clone());
    if let Some(h) = open {
        h.window.close();
    }
}

/// What a test reads: the part shown, the key sheet's lines shown, and how
/// many help windows are on screen.
pub(crate) fn facts() -> Option<(String, usize, usize)> {
    let h = OPEN.with(|o| o.borrow().clone())?;
    let part = STATE.with(|s| s.borrow().part_name(&h.model.borrow()).to_owned());
    let windows = gtk4::Window::list_toplevels()
        .into_iter()
        .filter(|w| w.widget_name() == WIDGET_NAME && w.is_visible())
        .count();
    Some((part, h.key_lines.get(), windows))
}

/// Sets the key sheet's filter as if typed (tests).
pub(crate) fn set_filter(text: &str) {
    let open = OPEN.with(|o| o.borrow().clone());
    if let Some(h) = open {
        STATE.with(|s| s.borrow_mut().set_filter(text));
        h.quiet.set(true);
        h.filter.set_text(text);
        h.quiet.set(false);
        h.fill();
    }
}

fn build(app: &Rc<App>, model: HelpModel) -> Rc<Help> {
    let window = gtk4::Window::builder()
        .title(format!(
            "{} {}",
            crabitty_brand::PRODUCT_NAME,
            help::WINDOW_TITLE
        ))
        .default_width(860)
        .default_height(620)
        .build();
    window.set_widget_name(WIDGET_NAME);
    window_style::adopt(Some(app), &window);
    let parts = gtk4::ListBox::new();
    parts.set_selection_mode(gtk4::SelectionMode::Single);
    parts.set_widget_name("help-parts");
    for p in model.parts() {
        let label = gtk4::Label::new(Some(p.title));
        label.set_xalign(0.0);
        label.set_wrap(true);
        let row = gtk4::ListBoxRow::new();
        row.set_child(Some(&label));
        row.set_widget_name(p.name);
        parts.append(&row);
    }
    let side = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
    side.add_css_class(window_style::SIDEBAR_CLASS);
    let side_scroll = gtk4::ScrolledWindow::builder()
        .child(&parts)
        .vexpand(true)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .build();
    side.append(&side_scroll);
    let heading = gtk4::Label::new(None);
    heading.set_widget_name("help-title");
    heading.set_xalign(0.0);
    heading.set_wrap(true);
    heading.set_margin_top(18);
    heading.set_margin_bottom(10);
    heading.set_margin_start(22);
    heading.set_margin_end(22);
    heading.add_css_class(window_style::PAGE_TITLE_CLASS);
    let filter = gtk4::SearchEntry::new();
    filter.set_placeholder_text(Some(help::FILTER_PLACEHOLDER));
    filter.set_widget_name("help-filter");
    filter.set_margin_start(22);
    filter.set_margin_end(22);
    filter.set_margin_bottom(8);
    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    content.set_margin_top(4);
    content.set_margin_bottom(18);
    content.set_margin_start(22);
    content.set_margin_end(22);
    let scroll = gtk4::ScrolledWindow::builder()
        .child(&content)
        .hexpand(true)
        .vexpand(true)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .build();
    let right = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    right.append(&heading);
    right.append(&filter);
    right.append(&scroll);
    let pane = gtk4::Paned::new(gtk4::Orientation::Horizontal);
    pane.set_start_child(Some(&side));
    pane.set_end_child(Some(&right));
    pane.set_position(230);
    pane.set_shrink_start_child(false);
    window.set_child(Some(&pane));

    let help = Rc::new(Help {
        window: window.clone(),
        app: Rc::downgrade(app),
        parts,
        heading,
        filter,
        content,
        scroll,
        model: RefCell::new(model),
        quiet: Cell::new(false),
        key_lines: Cell::new(0),
    });
    let weak = Rc::downgrade(&help);
    help.parts.connect_row_selected(move |_, row| {
        let (Some(h), Some(row)) = (weak.upgrade(), row) else {
            return;
        };
        if h.quiet.get() {
            return;
        }
        let i = usize::try_from(row.index()).unwrap_or_default();
        STATE.with(|s| s.borrow_mut().choose(i));
        h.fill();
    });
    let weak = Rc::downgrade(&help);
    help.filter.connect_search_changed(move |f| {
        let Some(h) = weak.upgrade() else { return };
        if h.quiet.get() {
            return;
        }
        let text = f.text().to_string();
        STATE.with(|s| s.borrow_mut().set_filter(&text));
        h.fill();
    });
    // Back in front: the keys may have changed in the meantime.
    let weak = Rc::downgrade(&help);
    window.connect_is_active_notify(move |w| {
        if !w.is_active() {
            return;
        }
        let Some(h) = weak.upgrade() else { return };
        let Some(app) = h.app.upgrade() else { return };
        let model = model_of(&app);
        if *h.model.borrow() != model {
            *h.model.borrow_mut() = model;
            h.fill();
        }
    });
    // Escape closes, even from the filter field (which would take it to
    // clear itself).
    let w = window.downgrade();
    let esc = gtk4::EventControllerKey::new();
    esc.set_propagation_phase(gtk4::PropagationPhase::Capture);
    esc.connect_key_pressed(move |_, key, _, _| {
        if key == gtk4::gdk::Key::Escape
            && let Some(w) = w.upgrade()
        {
            w.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(esc);
    window.connect_close_request(|_| {
        STATE.with(|s| s.borrow_mut().closed());
        OPEN.with(|o| o.borrow_mut().take());
        glib::Propagation::Proceed
    });
    help
}

impl Help {
    /// Selects the part the state names, puts its filter in the field and
    /// fills the window.
    fn show_part(&self) {
        let (part, filter) = STATE.with(|s| {
            let s = s.borrow();
            (s.part(), s.filter().to_owned())
        });
        self.quiet.set(true);
        if let Some(row) = self
            .parts
            .row_at_index(i32::try_from(part).unwrap_or_default())
        {
            self.parts.select_row(Some(&row));
        }
        if self.filter.text() != filter {
            self.filter.set_text(&filter);
        }
        self.quiet.set(false);
        self.fill();
    }

    /// Shows the part the state names, from the top.
    fn fill(&self) {
        while let Some(c) = self.content.first_child() {
            self.content.remove(&c);
        }
        self.key_lines.set(0);
        let model = self.model.borrow();
        let (name, filter) = STATE.with(|s| {
            let s = s.borrow();
            (s.part_name(&model), s.filter().to_owned())
        });
        let title = model
            .parts()
            .iter()
            .find(|p| p.name == name)
            .map_or(help::KEYS_TITLE, |p| p.title);
        self.heading.set_text(title);
        let keys = name == help::KEYS;
        self.filter.set_visible(keys);
        if keys {
            self.fill_keys(&model.filtered(&filter));
        } else if let Some(page) = model.page(name) {
            self.fill_page(page);
        }
        self.scroll.vadjustment().set_value(0.0);
    }

    fn fill_keys(&self, sections: &[KeySection]) {
        let intro = wrapped(help::KEYS_INTRO);
        intro.add_css_class("dim-label");
        self.content.append(&intro);
        if sections.is_empty() {
            let none = wrapped(help::NO_MATCH);
            none.set_widget_name("help-no-match");
            none.set_margin_top(12);
            self.content.append(&none);
            return;
        }
        let mut shown = 0;
        for s in sections {
            let head = wrapped(&s.title);
            head.add_css_class("heading");
            head.set_margin_top(14);
            self.content.append(&head);
            if let Some(n) = &s.note {
                let note = wrapped(n);
                note.add_css_class("dim-label");
                self.content.append(&note);
            }
            let grid = gtk4::Grid::new();
            grid.set_column_spacing(18);
            grid.set_row_spacing(4);
            for (row, l) in (0i32..).zip(&s.lines) {
                let what = wrapped(&l.title);
                what.set_hexpand(true);
                what.set_widget_name(KEY_LINE);
                let keys = wrapped(&l.keys_text());
                keys.add_css_class("monospace");
                keys.set_selectable(true);
                grid.attach(&what, 0, row, 1, 1);
                grid.attach(&keys, 1, row, 1, 1);
                shown += 1;
            }
            self.content.append(&grid);
        }
        self.key_lines.set(shown);
    }

    fn fill_page(&self, page: &Page) {
        for b in &page.blocks {
            match b {
                Block::Heading(pieces) => {
                    let l = marked_up(pieces);
                    l.add_css_class("heading");
                    l.set_margin_top(12);
                    self.content.append(&l);
                }
                Block::Paragraph(pieces) => {
                    let l = marked_up(pieces);
                    l.set_margin_top(6);
                    self.content.append(&l);
                }
                Block::Item(pieces) => {
                    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
                    row.set_margin_start(12);
                    let mark = gtk4::Label::new(Some("\u{2022}"));
                    mark.set_valign(gtk4::Align::Start);
                    row.append(&mark);
                    let l = marked_up(pieces);
                    l.set_hexpand(true);
                    row.append(&l);
                    self.content.append(&row);
                }
            }
        }
    }
}

/// A label that wraps at the window's width.
fn wrapped(text: &str) -> gtk4::Label {
    let l = gtk4::Label::new(Some(text));
    l.set_xalign(0.0);
    l.set_wrap(true);
    l.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    l
}

/// The Pango markup of a line's pieces: code in a fixed-width font, an
/// action's title in bold. Every text is escaped.
fn markup(pieces: &[Inline]) -> String {
    let mut out = String::new();
    for p in pieces {
        match p {
            Inline::Text(t) => out.push_str(&glib::markup_escape_text(t)),
            Inline::Code(t) => {
                out.push_str("<tt>");
                out.push_str(&glib::markup_escape_text(t));
                out.push_str("</tt>");
            }
            Inline::Action { id, title, keys } => {
                let name = if title.is_empty() { id } else { title };
                out.push_str("<b>");
                out.push_str(&glib::markup_escape_text(name));
                out.push_str("</b>");
                if !keys.is_empty() {
                    out.push_str(" (<tt>");
                    out.push_str(&glib::markup_escape_text(&keys.join(", ")));
                    out.push_str("</tt>)");
                }
            }
        }
    }
    out
}

/// A wrapping label showing `pieces`, its text selectable.
fn marked_up(pieces: &[Inline]) -> gtk4::Label {
    let l = wrapped("");
    l.set_markup(&markup(pieces));
    l.set_selectable(true);
    l
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows text from a page reaching Pango as markup (a
    /// `<` or `&` in a page would break the label or style it), or code
    /// and actions losing their form.
    #[test]
    fn markup_escapes_and_marks() {
        let pieces = vec![
            Inline::Text("a <b> & c ".into()),
            Inline::Code("x < y".into()),
            Inline::Action {
                id: "copy".into(),
                title: "Copy & Paste".into(),
                keys: vec!["Ctrl+<".into()],
            },
            Inline::Action {
                id: "quit".into(),
                title: "Quit".into(),
                keys: Vec::new(),
            },
        ];
        assert_eq!(
            markup(&pieces),
            "a &lt;b&gt; &amp; c <tt>x &lt; y</tt><b>Copy &amp; Paste</b> (<tt>Ctrl+&lt;</tt>)<b>Quit</b>"
        );
    }
}
