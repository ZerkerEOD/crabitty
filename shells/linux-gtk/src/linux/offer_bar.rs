//! A bar that offers something at the top of a window's terminal: a few
//! lines of plain text and up to three buttons. It never takes the
//! keyboard, so typing goes on while it shows.
//!
//! The question about the windows of an earlier run (`restore`) and the
//! offer of a project's layout file (`project`) are built with it. What
//! they say and what their buttons do is theirs; this module only shows
//! the bar and calls a button's action from a fresh turn of the main loop,
//! because the action usually takes the bar away.

use std::rc::{Rc, Weak};

use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::app::App;
use super::window::Shell;

/// What a button does: called with the process and the window that showed
/// the bar, if it is still there.
pub(crate) type Act = Rc<dyn Fn(&Rc<App>, Option<Rc<Shell>>)>;

/// Buttons one bar holds.
const MAX_BUTTONS: usize = 3;

/// A bar on screen.
pub(crate) struct OfferBar {
    popover: gtk4::Popover,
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
        let popover = gtk4::Popover::new();
        popover.set_parent(&shell.area);
        popover.add_css_class(super::window_style::MENU_CLASS);
        popover.set_autohide(false);
        popover.set_has_arrow(false);
        popover.set_position(gtk4::PositionType::Bottom);
        popover.set_focusable(false);

        let column = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        column.set_margin_top(8);
        column.set_margin_bottom(8);
        column.set_margin_start(10);
        column.set_margin_end(10);
        for line in lines {
            // Plain text: a label of ours reads no markup.
            let label = gtk4::Label::new(Some(line));
            label.set_xalign(0.0);
            label.set_wrap(true);
            label.set_max_width_chars(56);
            label.set_selectable(false);
            column.append(&label);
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
        column.append(&row);
        popover.set_child(Some(&column));
        popover.set_pointing_to(Some(&gdk::Rectangle::new(
            (shell.area.width() / 2).max(1),
            0,
            1,
            1,
        )));
        popover.popup();
        // The terminal keeps the keyboard.
        shell.area.grab_focus();
        Self {
            popover,
            shell: Rc::downgrade(shell),
        }
    }

    /// Whether the bar is shown in `shell`.
    pub(crate) fn is_in(&self, shell: &Rc<Shell>) -> bool {
        self.shell.upgrade().is_some_and(|s| Rc::ptr_eq(&s, shell))
    }

    /// Takes the bar away.
    pub(crate) fn dismiss(self) {
        self.popover.popdown();
        self.popover.unparent();
    }
}
