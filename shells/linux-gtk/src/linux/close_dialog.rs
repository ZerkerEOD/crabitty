//! The questions before something closes, and the confirmation of Close
//! all.
//!
//! **The close question.** Keep the programs running in a session (Detach,
//! the default button), end them (Close), end every session and close
//! every window (Close all, after a confirmation of its own) or do nothing
//! (Cancel), with a tick box that keeps the answer, the list of the other
//! sessions, and a short text on the difference folded behind an expander.
//! A tab or a pane is asked with the same dialog: Detach and Close only,
//! no tick box, no list. When Detach cannot be offered, a line says why in
//! its place. The list arrives a moment after the dialog opened: the
//! window replaces it with [`update`] and everything the person did in the
//! dialog stays.
//!
//! **The confirmation of Close all** ([`show_all`]): what ends, what is
//! not touched, a tick box that must be set before "End all N sessions"
//! can be pressed, and Cancel as the default. [`update_all`] fills in the
//! list and the number when they arrive; a changed number clears the tick.
//!
//! Modal windows of ours, not `AlertDialog`s, because of the tick boxes.
//! What they say and what each answer does is the core's
//! (`crabitty_core::ClosePrompt`, `CloseAllPrompt`,
//! `TerminalWindow::answer_close`, `answer_close_all`, `quit_plan`); this
//! module only shows them. Escape and the dialog's own close button cancel.
//! The answer is given once, from a main-loop turn in which the core is not
//! running.
//!
//! When the question carries a session name (`ClosePrompt::name`: one
//! ordinary window), an editable field under the text holds it. While its
//! text breaks the name rule Detach is disabled and the rule shows; Enter
//! in the field is Detach when the name is valid. The focus starts on
//! Detach (on Close when there is no Detach).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crabitty_core::{CloseAllPrompt, CloseAnswer, CloseChoice, ClosePrompt, PromptId};
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::window_style;

/// Gets the answer.
pub(crate) type Answer = Box<dyn FnOnce(CloseAnswer)>;

/// Gets the answer to the confirmation of Close all: `true` to end.
pub(crate) type AllAnswer = Box<dyn FnOnce(bool)>;

/// The label of the button that changes nothing.
const CANCEL: &str = "Cancel";

/// An open close question that a window may still change.
struct Open {
    parent: glib::WeakRef<gtk4::Window>,
    id: PromptId,
    dialog: glib::WeakRef<gtk4::Window>,
    others: gtk4::Label,
}

/// An open confirmation of Close all.
struct OpenAll {
    parent: glib::WeakRef<gtk4::Window>,
    id: PromptId,
    dialog: glib::WeakRef<gtk4::Window>,
    body: gtk4::Label,
    tick: gtk4::CheckButton,
    accept: gtk4::Button,
    prompt: Rc<RefCell<CloseAllPrompt>>,
}

thread_local! {
    static OPEN: RefCell<Vec<Open>> = const { RefCell::new(Vec::new()) };
    static OPEN_ALL: RefCell<Vec<OpenAll>> = const { RefCell::new(Vec::new()) };
}

/// Whether `weak` names `w`.
fn is(weak: &glib::WeakRef<gtk4::Window>, w: &gtk4::Window) -> bool {
    weak.upgrade().is_some_and(|x| x == *w)
}

/// Shows the question over `parent` and returns its window. It cannot be
/// changed afterwards (a quit's question); see [`show_for`].
pub(crate) fn show(parent: &gtk4::Window, prompt: &ClosePrompt, answer: Answer) -> gtk4::Window {
    build(parent, None, prompt, answer)
}

/// [`show`] for the question `id` of the window `parent`, which the
/// window may change while it is open ([`update`]).
pub(crate) fn show_for(
    parent: &gtk4::Window,
    id: PromptId,
    prompt: &ClosePrompt,
    answer: Answer,
) -> gtk4::Window {
    build(parent, Some(id), prompt, answer)
}

/// The window changed its open question `id`: the list of other sessions
/// arrived. Nothing else in the dialog changes.
pub(crate) fn update(parent: &gtk4::Window, id: PromptId, prompt: &ClosePrompt) {
    OPEN.with(|open| {
        let mut open = open.borrow_mut();
        open.retain(|o| o.dialog.upgrade().is_some());
        for o in open.iter().filter(|o| o.id == id && is(&o.parent, parent)) {
            match &prompt.others {
                Some(list) => {
                    o.others.set_text(&list.text());
                    o.others.set_visible(true);
                }
                None => o.others.set_visible(false),
            }
        }
    });
}

fn build(
    parent: &gtk4::Window,
    id: Option<PromptId>,
    prompt: &ClosePrompt,
    answer: Answer,
) -> gtk4::Window {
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
    if let Some(why) = &prompt.no_detach {
        let l = wrap_label(why);
        l.set_widget_name("close-no-detach");
        l.add_css_class("dim-label");
        col.append(&l);
    }
    // The other sessions: "Looking…" until the window gives the list.
    let others = wrap_label(&prompt.others.as_ref().map(|l| l.text()).unwrap_or_default());
    others.set_widget_name("close-others");
    others.set_selectable(true);
    others.set_visible(prompt.others.is_some());
    col.append(&others);
    let field = prompt
        .name
        .as_deref()
        .filter(|_| prompt.no_detach.is_none())
        .map(|name| {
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
    if !prompt.difference.is_empty() {
        let expander = gtk4::Expander::new(Some(&prompt.difference_label));
        expander.set_widget_name("close-difference");
        expander.set_child(Some(&wrap_label(&prompt.difference)));
        col.append(&expander);
    }
    let remember = gtk4::CheckButton::with_label(&prompt.remember);
    remember.set_widget_name("close-remember");
    remember.set_margin_top(4);
    remember.set_visible(!prompt.remember.is_empty());
    col.append(&remember);

    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    buttons.set_margin_top(8);
    let cancel = gtk4::Button::with_label(CANCEL);
    cancel.set_widget_name("close-cancel");
    let all = prompt.close_all.as_deref().map(|label| {
        let b = gtk4::Button::with_label(label);
        b.set_widget_name("close-all");
        b.add_css_class("destructive-action");
        b
    });
    let close = gtk4::Button::with_label(&prompt.close);
    close.set_widget_name("close-end");
    close.add_css_class("destructive-action");
    let detach = gtk4::Button::with_label(&prompt.detach);
    detach.set_widget_name("close-detach");
    detach.add_css_class("suggested-action");
    detach.set_visible(prompt.no_detach.is_none());
    buttons.append(&cancel);
    if let Some(b) = &all {
        buttons.append(b);
    }
    buttons.append(&close);
    buttons.append(&detach);
    col.append(&buttons);
    window.set_child(Some(&col));
    let first = if prompt.no_detach.is_none() {
        &detach
    } else {
        &close
    };
    window.set_default_widget(Some(first));

    let slot: Rc<Cell<Option<Answer>>> = Rc::new(Cell::new(Some(answer)));
    let entry = field.as_ref().map(|(e, _)| e.clone());
    let finish = {
        let (slot, window, remember) = (slot.clone(), window.clone(), remember.clone());
        let entry = entry.clone();
        move |choice: CloseChoice| {
            if let Some(f) = slot.take() {
                let answer = CloseAnswer {
                    choice,
                    // Close all is never stored.
                    remember: matches!(choice, CloseChoice::Detach | CloseChoice::Close)
                        && remember.is_active(),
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
    if let Some(b) = &all {
        let f = finish.clone();
        b.connect_clicked(move |_| f(CloseChoice::CloseAll));
        // The tick box stores Detach or Close only: greyed while Close all
        // is the button about to be pressed.
        let motion = gtk4::EventControllerMotion::new();
        let r = remember.clone();
        motion.connect_enter(move |_, _, _| r.set_sensitive(false));
        let r = remember.clone();
        motion.connect_leave(move |_| r.set_sensitive(true));
        b.add_controller(motion);
        let r = remember.clone();
        b.connect_has_focus_notify(move |b| r.set_sensitive(!b.has_focus()));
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
    if let Some(id) = id {
        OPEN.with(|open| {
            let mut open = open.borrow_mut();
            open.retain(|o| o.dialog.upgrade().is_some());
            open.push(Open {
                parent: parent.downgrade(),
                id,
                dialog: window.downgrade(),
                others: others.clone(),
            });
        });
    }
    window.present();
    first.grab_focus();
    window
}

/// Shows the confirmation of Close all (`id` of the window `parent`) and
/// returns its window. Cancel is the default; the button that ends
/// everything is enabled only while the tick box is set and the number of
/// sessions is known.
pub(crate) fn show_all(
    parent: &gtk4::Window,
    id: PromptId,
    prompt: &CloseAllPrompt,
    answer: AllAnswer,
) -> gtk4::Window {
    let window = gtk4::Window::builder()
        .title(prompt.title.as_str())
        .modal(true)
        .resizable(false)
        .default_width(520)
        .transient_for(parent)
        .destroy_with_parent(true)
        .build();
    window.set_widget_name("close-all-question");
    window_style::adopt(None, &window);
    let col = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
    col.set_margin_top(20);
    col.set_margin_bottom(18);
    col.set_margin_start(20);
    col.set_margin_end(20);
    let heading = wrap_label(&prompt.title);
    heading.add_css_class("title-3");
    col.append(&heading);
    let body = wrap_label(&prompt.body());
    body.set_widget_name("close-all-list");
    body.set_selectable(true);
    col.append(&body);
    let tick = gtk4::CheckButton::with_label(&prompt.tick);
    tick.set_widget_name("close-all-tick");
    tick.set_margin_top(4);
    col.append(&tick);
    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    buttons.set_margin_top(8);
    let accept = gtk4::Button::with_label(&prompt.accept);
    accept.set_widget_name("close-all-end");
    accept.add_css_class("destructive-action");
    accept.set_sensitive(prompt.may_accept(false));
    let cancel = gtk4::Button::with_label(&prompt.cancel);
    cancel.set_widget_name("close-all-cancel");
    buttons.append(&accept);
    buttons.append(&cancel);
    col.append(&buttons);
    window.set_child(Some(&col));
    window.set_default_widget(Some(&cancel));

    let shared = Rc::new(RefCell::new(prompt.clone()));
    {
        let (accept, shared) = (accept.clone(), shared.clone());
        tick.connect_toggled(move |t| {
            accept.set_sensitive(shared.borrow().may_accept(t.is_active()));
        });
    }
    let slot: Rc<Cell<Option<AllAnswer>>> = Rc::new(Cell::new(Some(answer)));
    let finish = {
        let (slot, window) = (slot.clone(), window.clone());
        move |yes: bool| {
            if let Some(f) = slot.take() {
                glib::idle_add_local_once(move || f(yes));
            }
            window.close();
        }
    };
    {
        let (f, tick, shared) = (finish.clone(), tick.clone(), shared.clone());
        accept.connect_clicked(move |_| {
            // The button is disabled otherwise; this is the second guard.
            if shared.borrow().may_accept(tick.is_active()) {
                f(true);
            }
        });
    }
    let f = finish.clone();
    cancel.connect_clicked(move |_| f(false));
    let keys = gtk4::EventControllerKey::new();
    let f = finish.clone();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape {
            f(false);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(keys);
    window.connect_close_request(move |_| {
        if let Some(f) = slot.take() {
            glib::idle_add_local_once(move || f(false));
        }
        glib::Propagation::Proceed
    });
    OPEN_ALL.with(|open| {
        let mut open = open.borrow_mut();
        open.retain(|o| o.dialog.upgrade().is_some());
        open.push(OpenAll {
            parent: parent.downgrade(),
            id,
            dialog: window.downgrade(),
            body: body.clone(),
            tick: tick.clone(),
            accept: accept.clone(),
            prompt: shared,
        });
    });
    window.present();
    cancel.grab_focus();
    window
}

/// The window changed its open confirmation `id`: the list and the number
/// arrived. A number that changed clears the tick box.
pub(crate) fn update_all(parent: &gtk4::Window, id: PromptId, prompt: &CloseAllPrompt) {
    OPEN_ALL.with(|open| {
        let mut open = open.borrow_mut();
        open.retain(|o| o.dialog.upgrade().is_some());
        for o in open.iter().filter(|o| o.id == id && is(&o.parent, parent)) {
            let changed = o.prompt.borrow().count != prompt.count;
            *o.prompt.borrow_mut() = prompt.clone();
            o.body.set_text(&prompt.body());
            o.tick.set_label(Some(&prompt.tick));
            o.accept.set_label(&prompt.accept);
            if changed {
                o.tick.set_active(false);
            }
            o.accept
                .set_sensitive(prompt.may_accept(o.tick.is_active()));
        }
    });
}

fn wrap_label(text: &str) -> gtk4::Label {
    let l = gtk4::Label::new(Some(text));
    l.set_xalign(0.0);
    l.set_wrap(true);
    l.set_max_width_chars(60);
    l
}
