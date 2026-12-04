//! Plugin panels on macOS: a window of
//! standard controls per (plugin, panel), built from the core's
//! [`PanelModel`] after [`clamp_panel`] bounded and sanitised it
//! (`crate::form::panel_nodes`). Followed from the GTK panels
//! (`plugin_panel.rs`), drawn as the Windows shell draws them, with plain
//! controls:
//!
//! - **Text**: a read-only text view in a fixed-width font.
//! - **List**: a search field, group headings and one button per row (at
//!   most `form::LIST_ROWS_SHOWN`; the search narrows the rest). Pressing a
//!   row selects it; pressing the selected row opens it (the row event
//!   without an action, what Enter or a double click sends on Linux); the
//!   row-action buttons act on the selected row.
//! - **Form**: text fields, secure fields, several-line fields, check
//!   boxes and pop-up buttons; every button submits all values.
//!
//! The plugin's name and trust caption head the window in host text; the
//! title names the plugin too. A new model for an open panel replaces its
//! content in the same window. Closing by the person sends `PanelClosed`;
//! closing by the plugin does not.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crabitty_core::plugin_ui::{Attribution, clamp_panel, panel_window_title};
use crabitty_core::plugins::PanelModel;
use objc2::MainThreadMarker;

use super::form::{self, Size};
use super::plugins;
use crate::form::{Event, PanelAction, panel_action, panel_nodes};

struct PanelWin {
    model: PanelModel,
    who: Attribution,
    note: Option<String>,
    query: String,
    selected: Option<usize>,
    form: u64,
}

thread_local! {
    static PANELS: RefCell<HashMap<(String, String), PanelWin>> = RefCell::new(HashMap::new());
}

fn nodes(p: &PanelWin) -> Vec<crate::form::Node> {
    panel_nodes(&p.model, &p.who, p.note.as_deref(), &p.query, p.selected)
}

/// Opens or replaces a panel (`Host::show_plugin_panel`, from a fresh turn
/// of the main queue).
pub(crate) fn show(model: &PanelModel) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let (model, cuts) = clamp_panel(model);
    let who = plugins::attribution(&model.plugin);
    let key = (model.plugin.clone(), model.panel.clone());
    let title = panel_window_title(&model.title, &who.name);
    let open = PANELS.with(|p| {
        let mut p = p.borrow_mut();
        let w = p.get_mut(&key).filter(|w| form::is_open(w.form))?;
        w.model = model.clone();
        w.who = who.clone();
        w.note = cuts.note();
        Some((w.form, nodes(w)))
    });
    if let Some((f, n)) = open {
        form::set_title(f, &title);
        form::set_nodes(f, n);
        form::present(f);
        return;
    }
    let mut w = PanelWin {
        model,
        who,
        note: cuts.note(),
        query: String::new(),
        selected: None,
        form: 0,
    };
    let k = key.clone();
    let handler: form::Handler = Rc::new(move |f, e| event(&k, f, e));
    w.form = form::open(
        mtm,
        &title,
        Size {
            width: 620.0,
            height: 440.0,
            fit: false,
        },
        nodes(&w),
        handler,
    );
    PANELS.with(|p| p.borrow_mut().insert(key, w));
}

/// Closes a panel the plugin closed (no event goes back).
pub(crate) fn close(plugin: &str, panel: &str) {
    let w = PANELS.with(|p| {
        p.borrow_mut()
            .remove(&(plugin.to_owned(), panel.to_owned()))
    });
    if let Some(w) = w {
        form::close(w.form);
    }
}

fn event(key: &(String, String), f: u64, e: Event) {
    let action = PANELS.with(|p| {
        let p = p.borrow();
        let w = p.get(key).filter(|w| w.form == f)?;
        panel_action(&w.model, &e, w.selected, &|id| {
            form::value(f, &format!("field:{id}"))
        })
    });
    let Some(action) = action else { return };
    match action {
        PanelAction::Send(ui) => {
            if e == Event::Closed {
                PANELS.with(|p| p.borrow_mut().remove(key));
            }
            plugins::send(&key.0, ui);
        }
        PanelAction::Search(q) => redraw(key, |w| w.query = q),
        PanelAction::Select(i) => redraw(key, |w| w.selected = Some(i)),
    }
}

fn redraw(key: &(String, String), change: impl FnOnce(&mut PanelWin)) {
    let n = PANELS.with(|p| {
        let mut p = p.borrow_mut();
        let w = p.get_mut(key)?;
        change(w);
        Some((w.form, nodes(w)))
    });
    if let Some((f, n)) = n {
        form::set_nodes(f, n);
    }
}

/// The open panels: (plugin, panel, form key), for the end-to-end test.
pub(crate) fn open_panels() -> Vec<(String, String, u64)> {
    PANELS.with(|p| {
        p.borrow()
            .iter()
            .map(|((a, b), w)| (a.clone(), b.clone(), w.form))
            .collect()
    })
}
