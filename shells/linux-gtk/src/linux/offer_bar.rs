//! A bar that offers something at the top of a window's terminal: a few
//! lines of plain text and up to three buttons. It never takes the
//! keyboard, so typing goes on while it shows.
//!
//! The question about the windows of an earlier run (`restore`), the
//! offer of a project's layout file (`project`) and the questions the
//! core asks through `Host::show_offer` (the older session daemon's
//! notice among them) are built with it. What they say and what their
//! buttons do is theirs; this module only shows the bar and calls a
//! button's action from a fresh turn of the main loop, because the action
//! usually takes the bar away.
//!
//! The bar is a widget of the window itself, laid over the terminal
//! ([`Shell::overlay`]). It is **not** a popover: a popover is a surface
//! of its own, and on Wayland GTK waits, without running the main loop,
//! until the compositor has answered for it. A bar may show within
//! moments of the window's first frame (the session daemon's greeting
//! comes that early), and a compositor that is still placing the window
//! then may never answer: the whole process stood still that way (seen
//! with Hyprland 0.57 and GTK 4.24). A widget of the window needs no
//! answer from anybody.

use std::rc::{Rc, Weak};

use gtk4::glib;
use gtk4::prelude::*;

use super::app::App;
use super::window::Shell;

/// What a button does: called with the process and the window that showed
/// the bar, if it is still there.
pub(crate) type Act = Rc<dyn Fn(&Rc<App>, Option<Rc<Shell>>)>;

/// Buttons one bar holds.
const MAX_BUTTONS: usize = 3;

/// The gap between the top of the terminal area and the bar, in logical
/// pixels.
const TOP_GAP: i32 = 8;

/// A bar on screen.
pub(crate) struct OfferBar {
    bar: gtk4::Box,
    shell: Weak<Shell>,
}

impl OfferBar {
    /// Shows `lines` (the first is the title) and `buttons` over the
    /// terminal of `shell`. Every line is plain text: no markup is read.
    pub(crate) fn show(
        app: &Rc<App>,
        shell: &Rc<Shell>,
        lines: &[String],
        buttons: Vec<(&str, Act)>,
    ) -> Self {
        super::window_style::ensure_for(app);
        let bar = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        bar.add_css_class(super::window_style::OFFER_CLASS);
        bar.set_halign(gtk4::Align::Center);
        bar.set_valign(gtk4::Align::Start);
        bar.set_margin_top(TOP_GAP);
        // Room for the shadow, and never edge to edge in a narrow window.
        bar.set_margin_start(TOP_GAP);
        bar.set_margin_end(TOP_GAP);
        bar.set_focusable(false);
        // The terminal's text cursor ends at the bar's edge.
        bar.set_cursor_from_name(Some("default"));

        for line in lines {
            // Plain text: a label of ours reads no markup.
            let label = gtk4::Label::new(Some(line));
            label.set_xalign(0.0);
            label.set_wrap(true);
            label.set_max_width_chars(56);
            label.set_selectable(false);
            bar.append(&label);
        }
        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        row.set_halign(gtk4::Align::End);
        for (text, act) in buttons.into_iter().take(MAX_BUTTONS) {
            let b = gtk4::Button::with_label(text);
            b.set_focusable(false);
            b.set_focus_on_click(false);
            let (app, shell) = (Rc::downgrade(app), Rc::downgrade(shell));
            b.connect_clicked(move |_| {
                let (app, shell, act) = (app.clone(), shell.clone(), act.clone());
                // From a fresh turn: the bar is closed by what follows.
                glib::idle_add_local_once(move || {
                    if let Some(app) = app.upgrade() {
                        act(&app, shell.upgrade());
                    }
                });
            });
            row.append(&b);
        }
        bar.append(&row);
        shell.overlay.add_overlay(&bar);
        // The terminal keeps the keyboard.
        shell.area.grab_focus();
        Self {
            bar,
            shell: Rc::downgrade(shell),
        }
    }

    /// Whether the bar is shown in `shell`.
    pub(crate) fn is_in(&self, shell: &Rc<Shell>) -> bool {
        self.shell.upgrade().is_some_and(|s| Rc::ptr_eq(&s, shell))
    }

    /// Takes the bar away.
    pub(crate) fn dismiss(self) {
        if let Some(overlay) = self.bar.parent().and_downcast::<gtk4::Overlay>() {
            overlay.remove_overlay(&self.bar);
        }
    }
}

/// The bars on screen in `shell` (the smoke driver looks for their
/// buttons).
pub(crate) fn bars_in(shell: &Shell) -> Vec<gtk4::Widget> {
    let mut out = Vec::new();
    let mut child = shell.overlay.first_child();
    while let Some(w) = child {
        if w.has_css_class(super::window_style::OFFER_CLASS) && w.is_visible() && w.is_mapped() {
            out.push(w.clone());
        }
        child = w.next_sibling();
    }
    out
}
