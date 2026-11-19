//! Plugin panels on Windows (`docs/specs/plugins.md` 6.6): a top-level
//! window of standard controls per (plugin, panel), built from the core's
//! [`PanelModel`] after `clamp_panel` bounded and sanitised it, laid out by
//! `crate::plugin_view`.
//!
//! - **Text**: a read-only multi-line `EDIT` in Consolas.
//! - **List**: a search `EDIT`, a `LISTBOX` of group headings and rows
//!   (double click: a row event without an action), and row-action buttons
//!   acting on the selected row (off while no row is selected).
//! - **Form**: `EDIT`, password `EDIT`, multi-line `EDIT`, check box,
//!   numeric `EDIT` and drop-down per the field kinds; every button
//!   submits all values.
//!
//! The first line is host text naming the plugin and the badge of an
//! untrusted plugin; the window title carries the attribution too. Closing
//! the window sends `PanelClosed`; the plugin closing it (`DestroyWindow`
//! from the process) does not. Type-checked from Linux; not run on Windows
//! in this package (the owner's Phase 4 Windows checklist).

use std::cell::RefCell;
use std::rc::Rc;

use crabitty_core::plugin_ui::clamp_panel;
use crabitty_core::plugins::{FieldKind, PanelContent, PanelModel, UiEvent};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    WINDOW_EX_STYLE, WM_CLOSE, WM_COMMAND, WM_DPICHANGED, WM_PAINT, WM_SIZE, WS_OVERLAPPEDWINDOW,
};

use super::sys::ui::{self, Font, Kind};
use super::sys::{self, Window, WindowClass, WindowProc};
use crate::geometry;
use crate::plugin_view::{self, Body, ListLine};

/// Where panel events go (the process's bridge).
pub(crate) type Sink = Rc<dyn Fn(&str, UiEvent)>;

const ID_SEARCH: u16 = 10;
const ID_CONTENT: u16 = 11;
const ID_ROW_ACTION: u16 = 100;
pub(crate) const ID_BUTTON: u16 = 200;
const ID_FIELD: u16 = 300;

// Notification codes (Microsoft Learn: EN_CHANGE, LBN_SELCHANGE,
// LBN_DBLCLK, BN_CLICKED).
const EN_CHANGE: u16 = 0x0300;
const LBN_SELCHANGE: u16 = 1;
const LBN_DBLCLK: u16 = 2;
pub(crate) const BN_CLICKED: u16 = 0;

/// The background of panels and dialogs (`COLOR_BTNFACE` on the default
/// light theme, as `0x00BBGGRR`).
pub(crate) const FACE: u32 = 0x00F0_F0F0;

struct FieldCtl {
    id: String,
    kind: FieldKind,
    label: Option<HWND>,
    control: Option<HWND>,
    help: Option<HWND>,
}

/// One panel window's state.
pub(crate) struct PanelWin {
    model: PanelModel,
    who: String,
    badge: Option<String>,
    note: Option<String>,
    sink: Sink,
    dpi: u32,
    font: Option<Font>,
    bold: Option<Font>,
    mono: Option<Font>,
    controls: Vec<HWND>,
    who_label: Option<HWND>,
    content: Option<HWND>,
    search: Option<HWND>,
    lines: Vec<ListLine>,
    row_actions: Vec<HWND>,
    fields: Vec<FieldCtl>,
    note_label: Option<HWND>,
    buttons: Vec<HWND>,
}

/// Registers the window class.
pub(crate) fn register() -> windows::core::Result<WindowClass<PanelWin>> {
    WindowClass::register(&format!("{}.PluginPanel", crabitty_brand::APP_ID))
}

fn title(model: &PanelModel, who: &str) -> String {
    if model.title.is_empty() {
        who.to_owned()
    } else {
        format!("{} \u{2014} {who}", model.title)
    }
}

/// Opens a panel window.
pub(crate) fn open(
    class: &WindowClass<PanelWin>,
    model: &PanelModel,
    who: &str,
    badge: Option<String>,
    sink: Sink,
) -> Option<Window<PanelWin>> {
    let (model, cuts) = clamp_panel(model);
    let state = PanelWin {
        who: who.to_owned(),
        badge,
        note: cuts.note(),
        sink,
        dpi: geometry::BASE_DPI,
        font: None,
        bold: None,
        mono: None,
        controls: Vec::new(),
        who_label: None,
        content: None,
        search: None,
        lines: Vec::new(),
        row_actions: Vec::new(),
        fields: Vec::new(),
        note_label: None,
        buttons: Vec::new(),
        model,
    };
    let win = class
        .create(
            &title(&state.model, who),
            WS_OVERLAPPEDWINDOW,
            WINDOW_EX_STYLE(0),
            state,
        )
        .ok()?;
    let hwnd = win.hwnd;
    let s = geometry::scale_for_dpi(sys::dpi_for_window(hwnd)).0;
    sys::set_window_rect(
        hwnd,
        120,
        120,
        (620.0 * s) as i32,
        (440.0 * s) as i32,
        false,
    );
    win.with(|p, _| p.build(hwnd));
    sys::show(hwnd);
    sys::shell::foreground(hwnd);
    Some(win)
}

impl PanelWin {
    /// Replaces the model of an open panel (the seam sends whole models).
    pub(crate) fn replace(
        &mut self,
        hwnd: HWND,
        model: &PanelModel,
        who: &str,
        badge: Option<String>,
    ) {
        let (model, cuts) = clamp_panel(model);
        self.model = model;
        self.who = who.to_owned();
        self.badge = badge;
        self.note = cuts.note();
        sys::set_title(hwnd, &title(&self.model, who));
        self.build(hwnd);
    }

    fn scale(&self) -> f32 {
        geometry::scale_for_dpi(self.dpi).0
    }

    fn clear(&mut self) {
        for h in self.controls.drain(..) {
            ui::destroy(h);
        }
        self.who_label = None;
        self.content = None;
        self.search = None;
        self.row_actions.clear();
        self.fields.clear();
        self.note_label = None;
        self.buttons.clear();
        self.lines.clear();
    }

    fn add(&mut self, hwnd: HWND, kind: Kind, id: u16, text: &str) -> Option<HWND> {
        let h = ui::child(hwnd, kind, id, text, [0; 4])?;
        if let Some(f) = &self.font {
            ui::set_font(h, f.0);
        }
        self.controls.push(h);
        Some(h)
    }

    /// Creates the controls for the model.
    fn build(&mut self, hwnd: HWND) {
        self.clear();
        self.dpi = sys::dpi_for_window(hwnd);
        self.font = ui::message_font(self.dpi, 1.0, false);
        self.bold = ui::message_font(self.dpi, 1.0, true);
        self.mono = ui::mono_font(self.dpi);
        let mut who = self.who.clone();
        if let Some(b) = &self.badge {
            who.push_str(&format!("   \u{26a0} {b}"));
        }
        self.who_label = self.add(hwnd, Kind::Label, 0, &who);
        if let (Some(l), Some(b)) = (self.who_label, &self.bold) {
            ui::set_font(l, b.0);
        }
        match self.model.content.clone() {
            PanelContent::Text(t) => {
                self.content = self.add(hwnd, Kind::TextView, ID_CONTENT, "");
                if let Some(c) = self.content {
                    ui::set_text_limit(c, crabitty_core::plugin_ui::limits::TEXT_BYTES * 2);
                    ui::set_text(c, &plugin_view::crlf(&t));
                    if let Some(m) = &self.mono {
                        ui::set_font(c, m.0);
                    }
                }
            }
            PanelContent::List { row_actions, .. } => {
                self.search = self.add(hwnd, Kind::Edit, ID_SEARCH, "");
                self.content = self.add(hwnd, Kind::List, ID_CONTENT, "");
                for (i, (_, label, _)) in row_actions.iter().enumerate() {
                    if let Some(b) = self.add(hwnd, Kind::Button, ID_ROW_ACTION + i as u16, label) {
                        ui::enable(b, false);
                        self.row_actions.push(b);
                    }
                }
                self.refilter("");
            }
            PanelContent::Form(fields) => {
                for (i, f) in fields.iter().enumerate() {
                    let id = ID_FIELD + i as u16;
                    let label = self.add(hwnd, Kind::Label, 0, &f.label);
                    let control = match &f.kind {
                        FieldKind::Text(true) => self.add(hwnd, Kind::Password, id, &f.value),
                        FieldKind::Text(false) | FieldKind::Integer(..) => {
                            self.add(hwnd, Kind::Edit, id, &f.value)
                        }
                        FieldKind::Multiline => {
                            self.add(hwnd, Kind::MultiEdit, id, &plugin_view::crlf(&f.value))
                        }
                        FieldKind::Toggle => {
                            let c = self.add(hwnd, Kind::Check, id, "");
                            if let Some(c) = c {
                                ui::set_checked(c, f.value == "true");
                            }
                            c
                        }
                        FieldKind::Choice(choices) => {
                            let c = self.add(hwnd, Kind::Combo, id, "");
                            if let Some(c) = c {
                                let labels: Vec<String> =
                                    choices.iter().map(|(_, l)| l.clone()).collect();
                                let at = choices.iter().position(|(v, _)| *v == f.value);
                                ui::combo_fill(c, &labels, at);
                            }
                            c
                        }
                    };
                    let mut help = Vec::new();
                    if let Some(h) = &f.help {
                        help.push(h.clone());
                    }
                    if let Some(e) = &f.error {
                        help.push(format!("\u{26a0} {e}"));
                    }
                    let help = (!help.is_empty())
                        .then(|| self.add(hwnd, Kind::Label, 0, &help.join("\r\n")))
                        .flatten();
                    self.fields.push(FieldCtl {
                        id: f.id.clone(),
                        kind: f.kind.clone(),
                        label,
                        control,
                        help,
                    });
                }
            }
        }
        if let Some(n) = self.note.clone() {
            self.note_label = self.add(hwnd, Kind::Label, 0, &n);
        }
        for (i, (_, label, _)) in self.model.buttons.clone().iter().enumerate() {
            if let Some(b) = self.add(hwnd, Kind::Button, ID_BUTTON + i as u16, label) {
                self.buttons.push(b);
            }
        }
        self.layout(hwnd);
    }

    /// Fills the list with the rows matching `query`.
    fn refilter(&mut self, query: &str) {
        let PanelContent::List { rows, .. } = &self.model.content else {
            return;
        };
        self.lines = plugin_view::list_lines(rows, query);
        if let Some(l) = self.content {
            let texts: Vec<String> = self.lines.iter().map(|l| l.text.clone()).collect();
            ui::set_redraw(l, false);
            ui::list_fill(l, &texts, None);
            ui::set_redraw(l, true);
        }
        for b in &self.row_actions {
            ui::enable(*b, false);
        }
    }

    fn body(&self) -> Body {
        match &self.model.content {
            PanelContent::Text(_) => Body::Text,
            PanelContent::List { row_actions, .. } => Body::List(row_actions.len()),
            PanelContent::Form(fields) => Body::Form(
                fields
                    .iter()
                    .map(|f| {
                        (
                            f.kind == FieldKind::Multiline,
                            usize::from(f.help.is_some()) + usize::from(f.error.is_some()),
                        )
                    })
                    .collect(),
            ),
        }
    }

    fn layout(&mut self, hwnd: HWND) {
        let (w, h) = sys::client_size(hwnd);
        let line = self.font.as_ref().map_or(16, |f| ui::line_height(hwnd, f));
        let r = plugin_view::panel_rects(
            &self.body(),
            self.buttons.len(),
            w as i32,
            h as i32,
            self.scale(),
            line,
        );
        let place = |c: Option<HWND>, rect: [i32; 4]| {
            if let Some(c) = c {
                ui::place(c, rect);
            }
        };
        place(self.who_label, r.who);
        if self.fields.is_empty() {
            place(self.content, r.content);
        }
        if let Some(s) = r.search {
            place(self.search, s);
        }
        for (b, rect) in self.row_actions.iter().zip(&r.row_actions) {
            ui::place(*b, *rect);
        }
        for (f, (l, c, hl)) in self.fields.iter().zip(&r.fields) {
            place(f.label, *l);
            place(f.control, *c);
            place(f.help, *hl);
        }
        place(self.note_label, r.note);
        for (b, rect) in self.buttons.iter().zip(&r.buttons) {
            ui::place(*b, *rect);
        }
    }

    /// The list's lines (tests).
    #[cfg(test)]
    pub(crate) fn list_texts(&self) -> Vec<String> {
        self.lines.iter().map(|l| l.text.clone()).collect()
    }

    fn send(&self, event: UiEvent) {
        (self.sink)(&self.model.plugin, event);
    }

    /// The selected list line's row id.
    fn selected_row(&self) -> Option<String> {
        let i = self.content.and_then(ui::list_selected)?;
        let row = self.lines.get(i)?.row?;
        match &self.model.content {
            PanelContent::List { rows, .. } => rows.get(row).map(|r| r.id.clone()),
            _ => None,
        }
    }

    fn field_values(&self) -> Vec<(String, String)> {
        self.fields
            .iter()
            .map(|f| {
                let v = match (&f.kind, f.control) {
                    (_, None) => String::new(),
                    (FieldKind::Toggle, Some(c)) => ui::checked(c).to_string(),
                    (FieldKind::Choice(choices), Some(c)) => ui::combo_selected(c)
                        .and_then(|i| choices.get(i))
                        .map(|(v, _)| v.clone())
                        .unwrap_or_default(),
                    (FieldKind::Multiline, Some(c)) => ui::text(c).replace("\r\n", "\n"),
                    (FieldKind::Integer(min, max), Some(c)) => ui::text(c)
                        .trim()
                        .parse::<i64>()
                        .map_or(*min, |v| v.clamp(*min, *max))
                        .to_string(),
                    (_, Some(c)) => ui::text(c),
                };
                (f.id.clone(), v)
            })
            .collect()
    }

    pub(crate) fn command(&mut self, id: u16, code: u16, ctl: HWND) {
        let panel = self.model.panel.clone();
        match (id, code) {
            (ID_SEARCH, EN_CHANGE) => {
                let q = ui::text(ctl);
                self.refilter(&q);
            }
            (ID_CONTENT, LBN_SELCHANGE) => {
                let on = self.selected_row().is_some();
                for b in &self.row_actions {
                    ui::enable(*b, on);
                }
            }
            (ID_CONTENT, LBN_DBLCLK) => {
                if let Some(row) = self.selected_row() {
                    self.send(UiEvent::Row {
                        panel,
                        row,
                        action: String::new(),
                    });
                }
            }
            (id, BN_CLICKED) if (ID_ROW_ACTION..ID_BUTTON).contains(&id) => {
                let action = match &self.model.content {
                    PanelContent::List { row_actions, .. } => row_actions
                        .get(usize::from(id - ID_ROW_ACTION))
                        .map(|(a, _, _)| a.clone()),
                    _ => None,
                };
                if let (Some(action), Some(row)) = (action, self.selected_row()) {
                    self.send(UiEvent::Row { panel, row, action });
                }
            }
            (id, BN_CLICKED) if (ID_BUTTON..ID_FIELD).contains(&id) => {
                let Some((button, _, _)) = self.model.buttons.get(usize::from(id - ID_BUTTON))
                else {
                    return;
                };
                let button = button.clone();
                let event = if matches!(self.model.content, PanelContent::Form(_)) {
                    UiEvent::Submitted {
                        panel,
                        button,
                        values: self.field_values(),
                    }
                } else {
                    UiEvent::Button { panel, button }
                };
                self.send(event);
            }
            _ => {}
        }
    }
}

impl WindowProc for PanelWin {
    type Deferred = ();

    fn message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _deferred: &mut Vec<()>,
    ) -> Option<LRESULT> {
        match msg {
            WM_PAINT => {
                let p = ui::Paint::begin(hwnd);
                let (w, h) = sys::client_size(hwnd);
                p.fill([0, 0, w as i32, h as i32], FACE);
                Some(LRESULT(0))
            }
            WM_SIZE => {
                self.layout(hwnd);
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                let r = sys::dpi_changed_rect(lparam);
                sys::set_window_rect(
                    hwnd,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    true,
                );
                self.build(hwnd);
                Some(LRESULT(0))
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as u16;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
                let ctl = sys::hwnd_from_raw(lparam.0);
                if !ctl.is_invalid() {
                    self.command(id, code, ctl);
                }
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                // The user closed it (the plugin's close destroys the
                // window without WM_CLOSE).
                self.send(UiEvent::PanelClosed(self.model.panel.clone()));
                None
            }
            _ => None,
        }
    }

    fn run_deferred(_state: &RefCell<Self>, _hwnd: HWND, _op: ()) {}
}
