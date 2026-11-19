//! The GTK views of the Phase 6 pages (`docs/specs/supporter-services.md`
//! 15; WP-GUI6): one window per page, drawn from the model's
//! [`PageView`] with plain GTK widgets, the model's requests run by a
//! [`crate::manage::Executor`] off the UI thread. Thin on purpose: everything a
//! page decides is in the toolkit-independent model (`models`), shared with
//! the Windows shell.
//!
//! The QR symbol is drawn with rectangles, dark on light whatever the
//! theme, with its quiet zone and whole-pixel modules (spec 7.8). Secret
//! fields are password entries; a revealed secret (the invitation's link
//! and short code, a recovery code) is a selectable label with a copy
//! button.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gtk::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;

use crate::connector::Connector;
use crate::manage::{Context, Executor};
use crate::models::pairing_ui::{
    self, Item, ItemId, Page, PageKind, PageOpener, PageView, QrModules, SecretString, Tone,
};

/// How often the window takes the executor's answers.
const PUMP: Duration = Duration::from_millis(100);
/// How often the model ticks.
const TICK: Duration = Duration::from_secs(1);
/// The QR drawing's target side in pixels (whole modules, at least 3 px
/// each).
const QR_PX: u32 = 360;

/// Wall-clock milliseconds since the Unix epoch.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

struct State {
    page: Box<dyn Page>,
    exec: Executor,
    shown: Option<PageView>,
    asking: bool,
    last_tick: Instant,
}

struct Inner {
    window: gtk::Window,
    content: gtk::Box,
    state: RefCell<State>,
}

/// One page's window.
#[derive(Clone)]
pub struct PageWindow(Rc<Inner>);

impl std::fmt::Debug for PageWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageWindow").finish_non_exhaustive()
    }
}

/// Opens `kind` for `host` (`None`: the local daemon) over `connector`.
/// "Pair with a host" always talks to the local daemon (7.9). Call on the
/// GTK main thread.
pub fn open(kind: PageKind, host: Option<String>, connector: Arc<Connector>) -> PageWindow {
    let host = if kind == PageKind::PairHost {
        None
    } else {
        host
    };
    let label = host.clone().unwrap_or_else(|| "this computer".to_owned());
    let page = pairing_ui::page(kind, &label);
    let exec = Executor::start(
        Box::new(move || connector.admin_connection(host.as_deref())),
        Context::this_device(),
        None,
    );
    PageWindow::new(page, exec)
}

/// The GUI executable's [`PageOpener`]: opens GTK page windows over its
/// connector (installed with `models::pairing_ui::install_opener`).
#[derive(Debug)]
pub struct GtkOpener {
    connector: Arc<Connector>,
}

impl GtkOpener {
    /// An opener over `connector`.
    #[must_use]
    pub fn new(connector: Arc<Connector>) -> Self {
        Self { connector }
    }
}

impl PageOpener for GtkOpener {
    fn open(&self, kind: PageKind, host: Option<String>) {
        let _ = open(kind, host, self.connector.clone());
    }
}

impl PageWindow {
    /// A window for `page`, its requests run by `exec`; shown at once.
    #[must_use]
    pub fn new(mut page: Box<dyn Page>, exec: Executor) -> Self {
        exec.send_all(page.start(now_ms()));
        let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        content.set_margin_top(16);
        content.set_margin_bottom(16);
        content.set_margin_start(16);
        content.set_margin_end(16);
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&content)
            .build();
        let window = gtk::Window::builder()
            .default_width(560)
            .default_height(720)
            .child(&scroll)
            .build();
        let inner = Rc::new(Inner {
            window,
            content,
            state: RefCell::new(State {
                page,
                exec,
                shown: None,
                asking: false,
                last_tick: Instant::now(),
            }),
        });
        let weak = Rc::downgrade(&inner);
        inner.window.connect_close_request(move |_| {
            if let Some(i) = weak.upgrade() {
                let s = &mut *i.state.borrow_mut();
                // An open invitation is cancelled; the executor's thread
                // runs what is queued after the window is gone.
                let r = s.page.close();
                s.exec.send_all(r);
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(&inner);
        glib::timeout_add_local(PUMP, move || match weak.upgrade() {
            Some(i) if i.window.is_visible() => {
                pump(&i);
                glib::ControlFlow::Continue
            }
            _ => glib::ControlFlow::Break,
        });
        render(&inner);
        inner.window.present();
        Self(inner)
    }

    /// The window.
    #[must_use]
    pub fn window(&self) -> &gtk::Window {
        &self.0.window
    }

    /// What the page shows now.
    #[must_use]
    pub fn view(&self) -> PageView {
        self.0.state.borrow().page.view(now_ms())
    }

    /// Presses the button `id` (what a click does).
    pub fn activate(&self, id: ItemId) {
        act(&self.0, |p, now| p.activate(id, now));
    }

    /// Takes the executor's answers now (the timer does it every 100 ms).
    pub fn pump(&self) {
        pump(&self.0);
    }
}

/// Runs `f` on the page, sends its requests and redraws.
fn act(inner: &Rc<Inner>, f: impl FnOnce(&mut dyn Page, u64) -> Vec<pairing_ui::Request>) {
    {
        let s = &mut *inner.state.borrow_mut();
        let r = f(s.page.as_mut(), now_ms());
        s.exec.send_all(r);
    }
    render(inner);
}

fn pump(inner: &Rc<Inner>) {
    let done = {
        let s = &mut *inner.state.borrow_mut();
        let now = now_ms();
        for a in s.exec.answers() {
            let r = s.page.answer(a, now);
            s.exec.send_all(r);
        }
        if s.last_tick.elapsed() >= TICK {
            s.last_tick = Instant::now();
            let r = s.page.tick(now);
            s.exec.send_all(r);
        }
        s.page.done()
    };
    if done {
        inner.window.close();
    } else {
        render(inner);
    }
}

fn field_name(id: ItemId) -> String {
    format!("field-{}", id.0)
}

/// Rebuilds the window's widgets when the view's shape changed, keeping
/// the focused field focused.
fn render(inner: &Rc<Inner>) {
    let (view, ask) = {
        let s = &mut *inner.state.borrow_mut();
        let view = s.page.view(now_ms());
        // Typing into a field changes no widget (the toolkit holds it).
        let sh = view.without_values();
        if s.shown.as_ref() == Some(&sh) {
            return;
        }
        s.shown = Some(sh);
        let ask = view.confirm.is_some() && !s.asking;
        if ask {
            s.asking = true;
        }
        (view, ask)
    };
    inner.window.set_title(Some(&view.title));
    let focused = gtk::prelude::GtkWindowExt::focus(&inner.window)
        .and_then(|w| {
            std::iter::successors(Some(w), gtk::Widget::parent)
                .find(|w| w.widget_name().starts_with("field-"))
        })
        .map(|w| w.widget_name().to_string());
    while let Some(c) = inner.content.first_child() {
        inner.content.remove(&c);
    }
    for item in &view.items {
        let w = build(inner, item);
        inner.content.append(&w);
    }
    if let Some(name) = focused
        && let Some(w) = find(inner.content.upcast_ref(), &name)
    {
        w.grab_focus();
        if let Some(e) = w.dynamic_cast_ref::<gtk::Editable>() {
            e.set_position(-1);
        }
    }
    if ask && let Some(c) = view.confirm {
        let dialog = gtk::AlertDialog::builder()
            .message(c.text.as_str())
            .buttons(["Cancel", c.accept.as_str()])
            .cancel_button(0)
            .default_button(if c.destructive { 0 } else { 1 })
            .modal(true)
            .build();
        let weak: Weak<Inner> = Rc::downgrade(inner);
        dialog.choose(Some(&inner.window), gio::Cancellable::NONE, move |res| {
            if let Some(i) = weak.upgrade() {
                i.state.borrow_mut().asking = false;
                let accepted = res.is_ok_and(|b| b == 1);
                act(&i, |p, now| p.confirm(accepted, now));
            }
        });
    }
}

/// The widget named `name` under `root`, depth first.
#[must_use]
pub fn find(root: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
    if root.widget_name() == name {
        return Some(root.clone());
    }
    let mut c = root.first_child();
    while let Some(w) = c {
        if let Some(f) = find(&w, name) {
            return Some(f);
        }
        c = w.next_sibling();
    }
    None
}

fn label(text: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_wrap(true);
    l.set_xalign(0.0);
    l
}

fn markup(m: &str) -> gtk::Label {
    let l = gtk::Label::new(None);
    l.set_markup(m);
    l.set_wrap(true);
    l.set_xalign(0.0);
    l
}

fn build(inner: &Rc<Inner>, item: &Item) -> gtk::Widget {
    let esc = |s: &str| glib::markup_escape_text(s).to_string();
    match item {
        Item::Heading(t) => markup(&format!("<b>{}</b>", esc(t))).upcast(),
        Item::Text(t) => label(t).upcast(),
        Item::Mono(t) => {
            let l = markup(&format!("<tt>{}</tt>", esc(t)));
            l.set_selectable(true);
            l.upcast()
        }
        Item::Error(t) => {
            let l = label(t);
            l.add_css_class("error");
            l.upcast()
        }
        Item::Reveal {
            id,
            label: cap,
            value,
        } => {
            let b = gtk::Box::new(gtk::Orientation::Vertical, 4);
            b.append(&label(cap));
            let v = markup(&format!("<tt>{}</tt>", esc(value.expose())));
            v.set_selectable(true);
            v.set_wrap_mode(gtk::pango::WrapMode::Char);
            b.append(&v);
            let copy = gtk::Button::with_label("Copy");
            copy.set_halign(gtk::Align::Start);
            copy.set_widget_name(&format!("copy-{}", id.0));
            let value = value.clone();
            copy.connect_clicked(move |w| w.clipboard().set_text(value.expose()));
            b.append(&copy);
            b.upcast()
        }
        Item::Qr(q) => qr_widget(q).upcast(),
        Item::Field {
            id,
            label: cap,
            value,
            secret,
        } => {
            let b = gtk::Box::new(gtk::Orientation::Vertical, 4);
            b.append(&label(cap));
            let e: gtk::Widget = if *secret {
                let p = gtk::PasswordEntry::new();
                p.set_show_peek_icon(true);
                p.upcast()
            } else {
                gtk::Entry::new().upcast()
            };
            e.set_widget_name(&field_name(*id));
            if let Some(ed) = e.dynamic_cast_ref::<gtk::Editable>() {
                ed.set_text(value.expose());
                let weak = Rc::downgrade(inner);
                let id = *id;
                ed.connect_changed(move |ed| {
                    if let Some(i) = weak.upgrade() {
                        // A secret field's text is copied into a
                        // SecretString at once.
                        let t = SecretString::new(ed.text().to_string());
                        i.state.borrow_mut().page.edit(id, t.expose());
                        render(&i);
                    }
                });
            }
            b.append(&e);
            b.upcast()
        }
        Item::Choice {
            id,
            label: cap,
            options,
            selected,
        } => {
            let b = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            b.append(&label(cap));
            let strs: Vec<&str> = options.iter().map(String::as_str).collect();
            let d = gtk::DropDown::from_strings(&strs);
            d.set_selected(u32::try_from(*selected).unwrap_or(0));
            d.set_widget_name(&format!("choice-{}", id.0));
            let weak = Rc::downgrade(inner);
            let id = *id;
            d.connect_selected_notify(move |d| {
                if let Some(i) = weak.upgrade() {
                    let n = usize::try_from(d.selected()).unwrap_or(0);
                    act(&i, |p, _| p.choose(id, n));
                }
            });
            b.append(&d);
            b.upcast()
        }
        Item::Buttons(bs) => {
            let b = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            for btn in bs {
                let w = gtk::Button::with_label(&btn.label);
                w.set_sensitive(btn.enabled);
                w.set_widget_name(&format!("button-{}", btn.id.0));
                match btn.tone {
                    Tone::Suggested => w.add_css_class("suggested-action"),
                    Tone::Destructive => w.add_css_class("destructive-action"),
                    Tone::Normal => {}
                }
                let weak = Rc::downgrade(inner);
                let id = btn.id;
                w.connect_clicked(move |_| {
                    if let Some(i) = weak.upgrade() {
                        act(&i, |p, now| p.activate(id, now));
                    }
                });
                b.append(&w);
            }
            b.upcast()
        }
        Item::Row {
            title,
            detail,
            controls,
        } => {
            let b = gtk::Box::new(gtk::Orientation::Vertical, 4);
            b.set_margin_top(6);
            b.append(&markup(&format!("<b>{}</b>", esc(title))));
            b.append(&label(detail));
            for c in controls {
                b.append(&build(inner, c));
            }
            let f = gtk::Frame::new(None);
            b.set_margin_start(8);
            b.set_margin_end(8);
            b.set_margin_bottom(8);
            f.set_child(Some(&b));
            f.upcast()
        }
    }
}

/// The QR symbol as a drawing area named `qr`: a light square with the
/// quiet zone, dark modules as rectangles of whole pixels.
fn qr_widget(q: &QrModules) -> gtk::DrawingArea {
    let module = q.module_px(QR_PX).max(3);
    let side = i32::try_from(u32::try_from(q.side()).unwrap_or(0) * module).unwrap_or(0);
    let area = gtk::DrawingArea::new();
    area.set_widget_name("qr");
    area.set_content_width(side);
    area.set_content_height(side);
    area.set_halign(gtk::Align::Center);
    let rects = q.dark_rects(module);
    area.set_draw_func(move |_, cr, _, _| {
        cr.set_source_rgb(1.0, 1.0, 1.0);
        cr.rectangle(0.0, 0.0, f64::from(side), f64::from(side));
        let _ = cr.fill();
        cr.set_source_rgb(0.0, 0.0, 0.0);
        for [x, y, w, h] in &rects {
            cr.rectangle(f64::from(*x), f64::from(*y), f64::from(*w), f64::from(*h));
        }
        let _ = cr.fill();
    });
    area
}

/// Installs the GTK opener over a connector loaded as `launch` loads its
/// configuration (the GUI executable, at start).
pub fn install(launch: &crabitty_core::LaunchOptions) {
    let _ = pairing_ui::install_opener(Arc::new(GtkOpener::new(Arc::new(Connector::lazy(launch)))));
}

/// Opens `kind` through the installed opener (the integration owner wires
/// the window's palette and host menu to it).
pub fn open_installed(kind: PageKind, host: Option<String>) -> bool {
    pairing_ui::open_page(kind, host)
}
