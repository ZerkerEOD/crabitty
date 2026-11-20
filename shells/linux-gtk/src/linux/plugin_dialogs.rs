//! Plugin dialogs (`docs/specs/plugins.md` 6.6, 7.1, 7.2): the file
//! chooser a plugin asks for, and the install and first-use consent
//! dialogs from the shared plugin UI models (`crates/plugin-ui`).
//!
//! - **File chooser**: `GtkFileDialog` (it uses the file-chooser portal
//!   when one runs, GTK's own dialog otherwise), titled with the plugin's
//!   attribution. The chosen path goes back as `UiEvent::FileChosen`; the
//!   host turns it into a handle for that one file, this session only (WIT
//!   `choose-file`). Dismissing sends `Cancelled`.
//! - **Consent**: a modal window of ours, not an `AlertDialog`, because
//!   it needs one check box per individually confirmed capability. Cancel
//!   is the default widget (Enter cancels); the accept button is
//!   insensitive for [`ARM_DELAY`] after the dialog appears and while the
//!   install is blocked; individual capabilities start unticked. Nothing a
//!   plugin does reaches these windows: its text goes to a terminal's PTY,
//!   never to a GTK window.

use std::cell::Cell;
use std::rc::Rc;

use crabitty_core::plugins::UiEvent;
use crabitty_plugin_api::{Capability, Risk};
use crabitty_plugin_package::grants::GrantHow;
use crabitty_plugin_ui::consent::ARM_DELAY;
use crabitty_plugin_ui::{FirstUse, InstallConsent, wording};
use gtk4::prelude::*;
use gtk4::{gio, glib};

use super::plugin_panel::{EventSink, attribution_bar};
use super::window_style;

/// Asks for a file on a plugin's behalf.
pub(crate) fn choose_file(
    parent: &gtk4::Window,
    plugin: &str,
    who: &str,
    prompt: u64,
    (save, suggested): (bool, Option<&str>),
    title: &str,
    sink: EventSink,
) {
    let title = crabitty_core::plugin_ui::sanitize_line(title, 80);
    let full = if title.is_empty() {
        who.to_owned()
    } else {
        format!("{who}: {title}")
    };
    let dialog = gtk4::FileDialog::builder().title(full).modal(true).build();
    let plugin = plugin.to_owned();
    let answer = move |res: Result<gio::File, glib::Error>| {
        let event = match res.ok().and_then(|f| f.path()) {
            Some(p) => UiEvent::FileChosen(prompt, p),
            None => UiEvent::Cancelled(prompt),
        };
        sink(&plugin, event);
    };
    if save {
        if let Some(n) = suggested {
            dialog.set_initial_name(Some(n));
        }
        dialog.save(Some(parent), None::<&gio::Cancellable>, answer);
    } else {
        dialog.open(Some(parent), None::<&gio::Cancellable>, answer);
    }
}

/// An open consent dialog (tests reach its parts through it).
pub(crate) struct Consent {
    pub(crate) window: gtk4::Window,
    pub(crate) accept: gtk4::Button,
    pub(crate) cancel: gtk4::Button,
    pub(crate) checks: Vec<gtk4::CheckButton>,
    answered: Rc<Cell<bool>>,
}

impl Consent {
    /// Whether an answer was given.
    pub(crate) fn answered(&self) -> bool {
        self.answered.get()
    }
}

/// The answer of an install consent: what to grant, or `None`.
pub(crate) type InstallAnswer = Box<dyn FnOnce(Option<Vec<(Capability, GrantHow)>>)>;

fn dialog_window(parent: Option<&gtk4::Window>, title: &str) -> gtk4::Window {
    let w = gtk4::Window::builder()
        .title(title)
        .modal(true)
        .resizable(false)
        .default_width(520)
        .build();
    w.set_widget_name("plugin-consent");
    window_style::adopt(None, &w);
    if let Some(p) = parent {
        w.set_transient_for(Some(p));
    }
    w
}

fn wrap_label(text: &str, classes: &[&str]) -> gtk4::Label {
    let l = gtk4::Label::new(Some(text));
    l.set_xalign(0.0);
    l.set_wrap(true);
    l.set_max_width_chars(60);
    for c in classes {
        l.add_css_class(c);
    }
    l
}

/// Arms `accept` after [`ARM_DELAY`] unless `blocked`.
fn arm(accept: &gtk4::Button, blocked: bool) {
    accept.set_sensitive(false);
    if blocked {
        return;
    }
    let b = accept.clone();
    glib::timeout_add_local_once(ARM_DELAY, move || b.set_sensitive(true));
}

/// Shows the install (or update) consent dialog; `answer` gets the grants
/// on accept, `None` on cancel or close.
pub(crate) fn install_consent(
    parent: Option<&gtk4::Window>,
    consent: &InstallConsent,
    answer: InstallAnswer,
) -> Consent {
    let window = dialog_window(parent, &consent.title);
    let col = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    col.set_margin_top(20);
    col.set_margin_bottom(14);
    col.set_margin_start(20);
    col.set_margin_end(20);
    let heading = wrap_label(&consent.heading, &["title-3"]);
    heading.set_widget_name("consent-heading");
    col.append(&heading);
    col.append(&attribution_bar(
        &consent.identity,
        consent.badge.as_deref(),
    ));
    if let Some(d) = &consent.description {
        col.append(&wrap_label(d, &["dim-label"]));
    }
    if let Some(w) = &consent.warning {
        let l = wrap_label(w, &["warning"]);
        l.set_widget_name("consent-warning");
        col.append(&l);
    }
    let mut checks = Vec::new();
    for (group, rows) in &consent.groups {
        let h = wrap_label(group.title(), &["heading"]);
        h.set_margin_top(8);
        col.append(&h);
        // One card per group.
        let card = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        card.add_css_class(window_style::CARD_CLASS);
        card.add_css_class(window_style::PADDED_CLASS);
        col.append(&card);
        for row in rows {
            let line = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
            let text = format!("{} ({})", row.text, wording::risk_label(row.risk));
            if *group == crabitty_plugin_ui::ConsentGroup::Individual {
                let c = gtk4::CheckButton::with_label(&text);
                c.set_widget_name(&format!("consent-check:{}", row.code));
                c.set_active(false);
                line.append(&c);
                checks.push(c);
            } else {
                let classes: &[&str] = if *group == crabitty_plugin_ui::ConsentGroup::Never {
                    &["dim-label"]
                } else {
                    &[]
                };
                line.append(&wrap_label(&format!("\u{2022} {text}"), classes));
            }
            let mut small = row.code.clone();
            if let Some(w) = &row.warning {
                small = format!("{small} \u{b7} {w}");
            }
            let l = wrap_label(
                &small,
                if row.risk == Risk::High {
                    &["caption", "warning"]
                } else {
                    &["caption", "dim-label"]
                },
            );
            l.set_margin_start(if *group == crabitty_plugin_ui::ConsentGroup::Individual {
                24
            } else {
                12
            });
            line.append(&l);
            card.append(&line);
        }
    }
    if let Some(b) = &consent.blocked {
        let l = wrap_label(b, &["error"]);
        l.set_widget_name("consent-blocked");
        col.append(&l);
    }
    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    buttons.set_margin_top(14);
    let cancel = gtk4::Button::with_label("Cancel");
    cancel.set_widget_name("consent-cancel");
    let accept = gtk4::Button::with_label(&consent.accept);
    accept.set_widget_name("consent-accept");
    buttons.append(&cancel);
    buttons.append(&accept);
    // The buttons stay visible however long the list is.
    buttons.set_margin_start(20);
    buttons.set_margin_end(20);
    buttons.set_margin_bottom(14);
    let scroll = gtk4::ScrolledWindow::builder()
        .child(&col)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(560)
        .build();
    let outer = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    outer.append(&scroll);
    // A line marks where the list ends and scrolls under.
    let line = gtk4::Separator::new(gtk4::Orientation::Horizontal);
    line.set_widget_name("consent-divider");
    outer.append(&line);
    outer.append(&buttons);
    window.set_child(Some(&outer));
    window.set_default_widget(Some(&cancel));
    arm(&accept, consent.blocked.is_some());
    let answered = Rc::new(Cell::new(false));
    let slot: Rc<Cell<Option<InstallAnswer>>> = Rc::new(Cell::new(Some(answer)));
    let model = consent.clone();
    let finish = {
        let slot = slot.clone();
        let answered = answered.clone();
        let window = window.clone();
        move |result: Option<Vec<(Capability, GrantHow)>>| {
            if let Some(f) = slot.take() {
                answered.set(true);
                f(result);
            }
            window.close();
        }
    };
    let f = finish.clone();
    cancel.connect_clicked(move |_| f(None));
    let f = finish.clone();
    let boxes = checks.clone();
    accept.connect_clicked(move |b| {
        // A click that arrives while the button is not armed is refused
        // here too (activation paths that bypass sensitivity).
        if !b.is_sensitive() {
            return;
        }
        let ticked: Vec<bool> = boxes.iter().map(|c| c.is_active()).collect();
        f(Some(model.granted(&ticked)));
    });
    let slot2 = slot.clone();
    let answered2 = answered.clone();
    window.connect_close_request(move |_| {
        if let Some(f) = slot2.take() {
            answered2.set(true);
            f(None);
        }
        glib::Propagation::Proceed
    });
    window.present();
    cancel.grab_focus();
    Consent {
        window,
        accept,
        cancel,
        checks,
        answered,
    }
}

/// The answer of a first-use question.
type YesNo = Box<dyn FnOnce(bool)>;

/// Shows the first-use question; `answer(true)` allows for this session.
pub(crate) fn first_use(
    parent: Option<&gtk4::Window>,
    question: &FirstUse,
    answer: YesNo,
) -> Consent {
    let window = dialog_window(parent, &question.heading);
    let col = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
    col.set_margin_top(20);
    col.set_margin_bottom(18);
    col.set_margin_start(20);
    col.set_margin_end(20);
    col.append(&attribution_bar(
        &question.heading,
        question.badge.as_deref(),
    ));
    col.append(&wrap_label(&question.body, &[]));
    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    buttons.set_margin_top(8);
    let cancel = gtk4::Button::with_label(&question.deny);
    cancel.set_widget_name("consent-cancel");
    let accept = gtk4::Button::with_label(&question.allow);
    accept.set_widget_name("consent-accept");
    buttons.append(&cancel);
    buttons.append(&accept);
    col.append(&buttons);
    window.set_child(Some(&col));
    window.set_default_widget(Some(&cancel));
    arm(&accept, false);
    let answered = Rc::new(Cell::new(false));
    let slot: Rc<Cell<Option<YesNo>>> = Rc::new(Cell::new(Some(answer)));
    let finish = {
        let slot = slot.clone();
        let answered = answered.clone();
        let window = window.clone();
        move |yes: bool| {
            if let Some(f) = slot.take() {
                answered.set(true);
                f(yes);
            }
            window.close();
        }
    };
    let f = finish.clone();
    cancel.connect_clicked(move |_| f(false));
    let f = finish;
    accept.connect_clicked(move |b| {
        if b.is_sensitive() {
            f(true);
        }
    });
    let answered2 = answered.clone();
    window.connect_close_request(move |_| {
        if let Some(f) = slot.take() {
            answered2.set(true);
            f(false);
        }
        glib::Propagation::Proceed
    });
    window.present();
    cancel.grab_focus();
    Consent {
        window,
        accept,
        cancel,
        checks: Vec::new(),
        answered,
    }
}
