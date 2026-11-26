//! The approval prompt of a session window (session-control 6.3): a
//! program asks to type into a pane, and the person allows it or not.
//!
//! What it says and every rule of how it is answered are the core's
//! (`crabitty_core::session::approval`, `TerminalWindow::approval_click`,
//! `TerminalWindow::approval_view`); this module only draws the core's
//! `ApprovalModel` and reports back. It is drawn by GTK in an overlay above
//! the terminal area of the window the request names, never inside the
//! terminal, and never in a window of its own.
//!
//! - Every string, the program's text included, is set on a label with
//!   markup and mnemonics off ([`plain`]); the text is the program's bytes
//!   made visible by `shown_bytes`, in the terminal's font, and it is not
//!   selectable (nothing of it reaches the clipboard, a drag or the
//!   primary selection).
//! - No control of the prompt takes the keyboard focus: keys stay with the
//!   window, whose core routes them to the prompt. A button reacts to the
//!   pointer only.
//! - The confirm row appears above the row of the allow buttons, on the
//!   other side, so the control is never under the pointer that chose.
//! - Clicks and what the text's view shows go to the core from a fresh
//!   main-loop turn when the core is busy (a GTK signal can come from
//!   inside a host call).

use std::cell::Cell;
use std::rc::{Rc, Weak};

use crabitty_core::session::approval::{Allow, ApprovalModel, Button, Control, Fit};
use gtk4::prelude::*;
use gtk4::{gdk, glib, pango};

use super::window::Shell;

/// The prompt's widget name.
pub(crate) const NAME: &str = "approval-prompt";

/// The style class of the prompt's box.
const CLASS: &str = "approval-prompt";

/// The tallest the view of the program's text grows before it scrolls,
/// logical pixels.
const TEXT_MAX_HEIGHT: i32 = 260;

/// The least of that tallest, logical pixels.
const TEXT_MIN_HEIGHT: i32 = 48;

/// The prompt's style: opaque, framed in a warning colour, so that it never
/// reads as part of the terminal behind it.
const CSS: &str = ".approval-prompt { background-color: @theme_bg_color; color: @theme_fg_color; \
     border: 2px solid #e5a50a; border-radius: 8px; padding: 12px; }\n\
     .approval-prompt .approval-title { font-weight: bold; }\n\
     .approval-prompt .approval-dim { opacity: 0.8; }\n\
     .approval-prompt .approval-text { padding: 6px; }\n";

thread_local! {
    static STYLED: Cell<bool> = const { Cell::new(false) };
}

/// One open prompt's widgets.
pub(crate) struct Prompt {
    /// The whole prompt, an overlay child of the window.
    pub(crate) root: gtk4::Box,
    id: Rc<Cell<u64>>,
    title: gtk4::Label,
    origin: gtk4::Label,
    who: gtk4::Label,
    what: gtk4::Label,
    pane: gtk4::Label,
    size: gtk4::Label,
    replay: gtk4::Label,
    escapes: gtk4::Label,
    /// The program's text, escaped.
    pub(crate) text: gtk4::Label,
    pub(crate) scroller: gtk4::ScrolledWindow,
    status: gtk4::Label,
    deny: gtk4::Button,
    once: gtk4::Button,
    session: gtk4::Button,
    confirm: gtk4::Button,
    back: gtk4::Button,
    /// A report of what the view shows is waiting for a main-loop turn.
    fit_pending: Rc<Cell<bool>>,
    /// The font the text was last set in.
    font: std::cell::RefCell<Option<String>>,
}

/// A label that shows `text` as it is: no markup, no mnemonic, not
/// selectable. Every label of the prompt is one of these.
pub(crate) fn plain(text: &str) -> gtk4::Label {
    let l = gtk4::Label::new(None);
    l.set_use_markup(false);
    l.set_use_underline(false);
    l.set_selectable(false);
    l.set_text(text);
    l
}

/// A [`plain`] label that wraps, left-aligned.
fn line(text: &str) -> gtk4::Label {
    let l = plain(text);
    l.set_xalign(0.0);
    l.set_wrap(true);
    l.set_wrap_mode(pango::WrapMode::WordChar);
    l
}

/// A button the pointer presses and the keyboard never reaches.
fn button(name: &str) -> gtk4::Button {
    let b = gtk4::Button::new();
    b.set_child(Some(&plain("")));
    b.set_widget_name(name);
    b.set_focusable(false);
    b.set_focus_on_click(false);
    b
}

fn set_button(b: &gtk4::Button, m: Option<&Button>) {
    let Some(m) = m else {
        b.set_visible(false);
        return;
    };
    if let Some(l) = b.child().and_downcast::<gtk4::Label>()
        && l.text() != m.label.as_str()
    {
        l.set_text(&m.label);
    }
    b.set_visible(true);
    b.set_sensitive(m.live);
}

fn set_line(l: &gtk4::Label, text: Option<&str>) {
    match text {
        Some(t) => {
            if l.text() != t {
                l.set_text(t);
            }
            l.set_visible(true);
        }
        None => l.set_visible(false),
    }
}

fn ensure_style(display: &gdk::Display) {
    if STYLED.with(|s| s.replace(true)) {
        return;
    }
    let provider = gtk4::CssProvider::new();
    provider.load_from_string(CSS);
    gtk4::style_context_add_provider_for_display(
        display,
        &provider,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

impl Prompt {
    /// Builds the prompt for `model` in `shell`'s overlay.
    pub(crate) fn build(shell: &Rc<Shell>, model: &ApprovalModel) -> Self {
        ensure_style(&WidgetExt::display(&shell.window));
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        root.set_widget_name(NAME);
        root.add_css_class(CLASS);
        root.set_halign(gtk4::Align::Center);
        root.set_valign(gtk4::Align::End);
        root.set_margin_start(16);
        root.set_margin_end(16);
        root.set_margin_bottom(16);
        root.set_margin_top(16);
        root.set_width_request(360);
        root.set_focusable(false);
        // The terminal's pointer shape does not show over the prompt.
        root.set_cursor_from_name(Some("default"));

        let title = line("");
        title.add_css_class("approval-title");
        let origin = line("");
        origin.add_css_class("approval-dim");
        let who = line("");
        let what = line("");
        let pane = line("");
        let size = line("");
        let replay = line("");
        let escapes = line("");
        escapes.add_css_class("approval-dim");
        for l in [
            &title, &origin, &who, &what, &pane, &size, &replay, &escapes,
        ] {
            l.set_max_width_chars(72);
            root.append(l);
        }

        let text = line("");
        text.set_widget_name("approval-text");
        text.add_css_class("approval-text");
        text.add_css_class("monospace");
        text.set_wrap_mode(pango::WrapMode::Char);
        text.set_max_width_chars(80);
        text.set_valign(gtk4::Align::Start);
        let scroller = gtk4::ScrolledWindow::new();
        scroller.set_widget_name("approval-scroller");
        scroller.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        scroller.set_propagate_natural_height(true);
        scroller.set_max_content_height(TEXT_MAX_HEIGHT);
        scroller.set_min_content_height(1);
        scroller.set_has_frame(true);
        scroller.set_focusable(false);
        scroller.set_vexpand(true);
        scroller.set_child(Some(&text));
        root.append(&scroller);

        let status = line("");
        status.set_widget_name("approval-status");
        root.append(&status);

        // The confirmation, left, above the row of the allow buttons.
        let confirm_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        confirm_row.set_halign(gtk4::Align::Start);
        let confirm = button("approval-confirm");
        confirm.add_css_class("destructive-action");
        let back = button("approval-back");
        confirm_row.append(&confirm);
        confirm_row.append(&back);
        root.append(&confirm_row);

        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        row.set_halign(gtk4::Align::End);
        let session = button("approval-session");
        let once = button("approval-once");
        let deny = button("approval-deny");
        deny.add_css_class("suggested-action");
        row.append(&session);
        row.append(&once);
        row.append(&deny);
        root.append(&row);

        let p = Self {
            root,
            id: Rc::new(Cell::new(model.id)),
            title,
            origin,
            who,
            what,
            pane,
            size,
            replay,
            escapes,
            text,
            scroller,
            status,
            deny,
            once,
            session,
            confirm,
            back,
            fit_pending: Rc::new(Cell::new(false)),
            font: std::cell::RefCell::new(None),
        };
        p.connect(shell);
        p.update(model);
        p
    }

    fn connect(&self, shell: &Rc<Shell>) {
        for (b, control) in [
            (&self.deny, Control::Deny),
            (&self.once, Control::Choose(Allow::Once)),
            (&self.session, Control::Choose(Allow::Session)),
            (&self.confirm, Control::Confirm),
            (&self.back, Control::Back),
        ] {
            let (weak, id) = (Rc::downgrade(shell), self.id.clone());
            b.connect_clicked(move |_| {
                if let Some(s) = weak.upgrade() {
                    s.approval_clicked(id.get(), control);
                }
            });
        }
        // A press on any other part of the prompt is "anything else".
        let press = gtk4::GestureClick::new();
        press.set_button(0);
        let (weak, id, root) = (Rc::downgrade(shell), self.id.clone(), self.root.clone());
        press.connect_pressed(move |_, _, x, y| {
            let on_button = root
                .pick(x, y, gtk4::PickFlags::DEFAULT)
                .and_then(|w| w.ancestor(gtk4::Button::static_type()))
                .is_some();
            if !on_button && let Some(s) = weak.upgrade() {
                s.approval_clicked(id.get(), Control::Elsewhere);
            }
        });
        self.root.add_controller(press);
        // What the view of the text shows, whenever it may have changed.
        let adj = self.scroller.vadjustment();
        let (weak, pending) = (Rc::downgrade(shell), self.fit_pending.clone());
        adj.connect_changed(move |_| report_fit_later(&weak, &pending));
        let (weak, pending) = (Rc::downgrade(shell), self.fit_pending.clone());
        adj.connect_value_changed(move |_| report_fit_later(&weak, &pending));
        let (weak, pending) = (Rc::downgrade(shell), self.fit_pending.clone());
        self.scroller
            .connect_map(move |_| report_fit_later(&weak, &pending));
    }

    /// The request this prompt shows.
    pub(crate) fn id(&self) -> u64 {
        self.id.get()
    }

    /// Draws `model` (a new request replaces the old one in place).
    pub(crate) fn update(&self, model: &ApprovalModel) {
        let new_request = self.id.replace(model.id) != model.id;
        set_line(&self.title, Some(&model.title));
        set_line(&self.origin, Some(&model.origin));
        set_line(&self.who, Some(&model.who));
        set_line(&self.what, Some(&model.what));
        set_line(&self.pane, Some(&model.pane));
        set_line(&self.size, Some(&model.size));
        set_line(&self.replay, model.replay.as_deref());
        set_line(&self.escapes, Some(&model.escapes));
        set_line(&self.status, Some(&model.status));
        if *self.font.borrow() != model.font {
            let attrs = pango::AttrList::new();
            if let Some(f) = &model.font {
                attrs.insert(pango::AttrFontDesc::new(
                    &pango::FontDescription::from_string(f),
                ));
            }
            self.text.set_attributes(Some(&attrs));
            self.font.replace(model.font.clone());
        }
        if self.text.text() != model.text.as_str() {
            self.text.set_text(&model.text);
        }
        if new_request {
            self.scroller.vadjustment().set_value(0.0);
        }
        set_button(&self.deny, Some(&model.deny));
        set_button(&self.once, Some(&model.once));
        set_button(&self.session, model.session.as_ref());
        set_button(&self.confirm, model.confirm.as_ref());
        set_button(&self.back, model.back.as_ref());
        if let Some(p) = self.confirm.parent() {
            p.set_visible(model.confirm.is_some());
        }
    }

    /// Scrolls the view of the text for a key (Up, Down, Page Up, Page
    /// Down, Home, End). Returns whether the key was one of those.
    pub(crate) fn scroll_key(&self, key: gdk::Key) -> bool {
        let adj = self.scroller.vadjustment();
        let line = 16.0_f64.min(adj.page_size().max(1.0));
        let page = (adj.page_size() - line).max(line);
        let to = match key {
            gdk::Key::Up | gdk::Key::KP_Up => adj.value() - line,
            gdk::Key::Down | gdk::Key::KP_Down => adj.value() + line,
            gdk::Key::Page_Up | gdk::Key::KP_Page_Up => adj.value() - page,
            gdk::Key::Page_Down | gdk::Key::KP_Page_Down => adj.value() + page,
            gdk::Key::Home | gdk::Key::KP_Home => adj.lower(),
            gdk::Key::End | gdk::Key::KP_End => adj.upper(),
            _ => return false,
        };
        adj.set_value(to.clamp(
            adj.lower(),
            (adj.upper() - adj.page_size()).max(adj.lower()),
        ));
        true
    }

    /// What the view shows now, measured in `overlay` (the window's
    /// content). Too small: the view is not on the screen in full, or has
    /// room for less than one line of the text.
    pub(crate) fn fit(&self, overlay: &gtk4::Overlay) -> Fit {
        let adj = self.scroller.vadjustment();
        let (page, upper, value) = (adj.page_size(), adj.upper(), adj.value());
        let (w, h) = (f64::from(overlay.width()), f64::from(overlay.height()));
        // The whole prompt must be on the screen: the text's view, and
        // every sentence about it (the replay guard's among them).
        let on_screen = |widget: &gtk4::Widget| {
            widget.compute_bounds(overlay).is_some_and(|b| {
                let (x, y) = (f64::from(b.x()), f64::from(b.y()));
                let (bw, bh) = (f64::from(b.width()), f64::from(b.height()));
                x >= -0.5 && y >= -0.5 && x + bw <= w + 0.5 && y + bh <= h + 0.5 && bw >= 1.0
            })
        };
        let inside = on_screen(self.scroller.upcast_ref()) && on_screen(self.root.upcast_ref());
        let layout = self.text.layout();
        let lines = f64::from(layout.line_count().max(1));
        let one_line = (f64::from(layout.pixel_size().1) / lines).max(4.0);
        if !self.scroller.is_mapped() || !inside || page < one_line {
            return Fit::TooSmall;
        }
        if upper <= page + 1.0 {
            Fit::Whole
        } else {
            Fit::Part {
                at_end: value + page >= upper - 1.0,
            }
        }
    }

    /// Reports what the view shows, from a fresh main-loop turn.
    pub(crate) fn refit(&self, shell: &Rc<Shell>) {
        report_fit_later(&Rc::downgrade(shell), &self.fit_pending);
    }

    /// Sizes the view of the text for `overlay` (from a main-loop turn of
    /// its own, never during an allocation).
    pub(crate) fn size_view(&self, overlay: &gtk4::Overlay) {
        // The text's view takes what the rest of the prompt leaves of the
        // window's height, so that the whole prompt stays on the screen in
        // a small window and a long text scrolls instead.
        let h = overlay.height();
        if h > 0 {
            // Measured, not allocated: the sizes the prompt asks for at
            // the width it has, with the view as it is now.
            let width = |w: &gtk4::Widget| if w.width() > 0 { w.width() } else { -1 };
            let (_, root_h, _, _) = self
                .root
                .measure(gtk4::Orientation::Vertical, width(self.root.upcast_ref()));
            let (_, view_h, _, _) = self.scroller.measure(
                gtk4::Orientation::Vertical,
                width(self.scroller.upcast_ref()),
            );
            // A little room for rounding.
            let rest = root_h - view_h + 8;
            let margins = self.root.margin_top() + self.root.margin_bottom();
            let most = (h - margins - rest).clamp(TEXT_MIN_HEIGHT, TEXT_MAX_HEIGHT);
            if self.scroller.max_content_height() != most {
                self.scroller.set_max_content_height(most);
            }
        }
    }
}

/// Reports what the view shows on the next main-loop turn, once however
/// many signals asked.
fn report_fit_later(shell: &Weak<Shell>, pending: &Rc<Cell<bool>>) {
    if pending.replace(true) {
        return;
    }
    let (weak, pending) = (shell.clone(), pending.clone());
    glib::idle_add_local_once(move || {
        pending.set(false);
        if let Some(s) = weak.upgrade() {
            s.approval_report_fit();
        }
    });
}
