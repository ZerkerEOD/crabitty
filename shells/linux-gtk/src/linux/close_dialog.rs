//! The question a window asks before it closes: keep its programs
//! running in a session (Detach, the default button), end them (Close) or
//! do nothing (Cancel), with a tick box that keeps the answer.
//!
//! A modal window of ours, not an `AlertDialog`, because of the tick box.
//! What it says and what each answer does is the core's
//! (`crabitty_core::ClosePrompt`, `TerminalWindow::answer_close`,
//! `quit_plan`); this module only shows it. Escape and the dialog's own
//! close button cancel. The answer is given once, from a main-loop turn in
//! which the core is not running.
//!
//! When the question carries a session name (`ClosePrompt::name`: one
//! ordinary window), an editable field under the text holds it. While its
//! text breaks the name rule Detach is disabled and the rule shows; Enter
//! in the field is Detach when the name is valid. The focus starts on
//! Detach, as without the field.

use std::cell::Cell;
use std::rc::Rc;

use crabitty_core::{CloseAnswer, CloseChoice, ClosePrompt};
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::window_style;

/// Gets the answer.
pub(crate) type Answer = Box<dyn FnOnce(CloseAnswer)>;

/// The label of the button that changes nothing.
const CANCEL: &str = "Cancel";

/// Shows the question over `parent` and returns its window.
pub(crate) fn show(parent: &gtk4::Window, prompt: &ClosePrompt, answer: Answer) -> gtk4::Window {
    let window = gtk4::Window::builder()
        .title(prompt.title.as_str())
        .modal(true)
        .resizable(false)
        .default_width(480)
        .transient_for(parent)
        .destroy_with_parent(true)
        .build();
    window.set_widget_name("close-question");
    window_style::adopt(None, &window);

    let col = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
    col.set_margin_top(20);
    col.set_margin_bottom(18);
    col.set_margin_start(20);
    col.set_margin_end(20);
    let heading = wrap_label(&prompt.title);
    heading.add_css_class("title-3");
    col.append(&heading);
    col.append(&wrap_label(&prompt.detail));
    let field = prompt.name.as_deref().map(|name| {
        let label = gtk4::Label::new(Some(&prompt.name_label));
        label.set_xalign(0.0);
        label.set_margin_top(4);
        let entry = gtk4::Entry::new();
        entry.set_widget_name("close-session-name");
        entry.set_text(name);
        label.set_mnemonic_widget(Some(&entry));
        let rule = wrap_label(&prompt.name_rule);
        rule.set_widget_name("close-name-rule");
        rule.add_css_class("error");
        rule.set_visible(false);
        col.append(&label);
        col.append(&entry);
        col.append(&rule);
        (entry, rule)
    });
    let remember = gtk4::CheckButton::with_label(&prompt.remember);
    remember.set_widget_name("close-remember");
    remember.set_margin_top(4);
    col.append(&remember);

    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    buttons.set_margin_top(8);
    let cancel = gtk4::Button::with_label(CANCEL);
    cancel.set_widget_name("close-cancel");
    let close = gtk4::Button::with_label(&prompt.close);
    close.set_widget_name("close-end");
    close.add_css_class("destructive-action");
    let detach = gtk4::Button::with_label(&prompt.detach);
    detach.set_widget_name("close-detach");
    detach.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&close);
    buttons.append(&detach);
    col.append(&buttons);
    window.set_child(Some(&col));
    window.set_default_widget(Some(&detach));

    let slot: Rc<Cell<Option<Answer>>> = Rc::new(Cell::new(Some(answer)));
    let entry = field.as_ref().map(|(e, _)| e.clone());
    let finish = {
        let (slot, window, remember) = (slot.clone(), window.clone(), remember.clone());
        let entry = entry.clone();
        move |choice: CloseChoice| {
            if let Some(f) = slot.take() {
                let answer = CloseAnswer {
                    choice,
                    remember: choice != CloseChoice::Cancel && remember.is_active(),
                    name: entry.as_ref().map(|e| e.text().trim().to_owned()),
                };
                // From a fresh turn: a click can arrive while the core is
                // in a host call.
                glib::idle_add_local_once(move || f(answer));
            }
            window.close();
        }
    };
    for (button, choice) in [
        (&cancel, CloseChoice::Cancel),
        (&close, CloseChoice::Close),
        (&detach, CloseChoice::Detach),
    ] {
        let f = finish.clone();
        button.connect_clicked(move |_| f(choice));
    }
    if let Some((entry, rule)) = &field {
        let (detach, rule) = (detach.clone(), rule.clone());
        entry.connect_changed(move |e| {
            let ok = ClosePrompt::name_ok(e.text().trim());
            detach.set_sensitive(ok);
            rule.set_visible(!ok);
        });
        let f = finish.clone();
        entry.connect_activate(move |e| {
            if ClosePrompt::name_ok(e.text().trim()) {
                f(CloseChoice::Detach);
            }
        });
    }
    let keys = gtk4::EventControllerKey::new();
    let f = finish.clone();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape {
            f(CloseChoice::Cancel);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(keys);
    // The dialog's own close button, and a parent that goes away.
    window.connect_close_request(move |_| {
        if let Some(f) = slot.take() {
            glib::idle_add_local_once(move || {
                f(CloseAnswer {
                    choice: CloseChoice::Cancel,
                    remember: false,
                    name: None,
                });
            });
        }
        glib::Propagation::Proceed
    });
    window.present();
    detach.grab_focus();
    window
}

fn wrap_label(text: &str) -> gtk4::Label {
    let l = gtk4::Label::new(Some(text));
    l.set_xalign(0.0);
    l.set_wrap(true);
    l.set_max_width_chars(60);
    l
}
