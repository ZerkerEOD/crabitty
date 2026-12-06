//! The help window, in the style of the settings window: a filter field
//! above, the parts on the left (the key sheet, then the short pages), the
//! part on the right as read-only text, and a Close button. Built from
//! the core's `help::HelpModel` when first opened, never at start-up.
//!
//! One help window per process (`help::HelpWindow`): a second `open_help`
//! brings it forward at the part asked for. The model is read again when
//! the window is opened or activated, so a key changed in Settings shows
//! changed. Typing in the filter field shows the key sheet narrowed.
//! Escape closes the window while the keyboard is in the text or the
//! list (the multi-line text sends the window `WM_CLOSE` on Escape, and
//! the window takes the key itself); in the filter field, Escape does not.
//! Type-checked from Linux only.

use std::cell::RefCell;

use crabitty_core::help::{self, HelpModel, HelpWindow};
use crabitty_core::instance::ProcessState;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    WINDOW_EX_STYLE, WM_ACTIVATE, WM_COMMAND, WM_DESTROY, WM_DPICHANGED, WM_KEYDOWN, WM_SIZE,
    WS_OVERLAPPEDWINDOW,
};

use super::sys::ui::{self, Font, Kind};
use super::sys::{self, Window, WindowClass, WindowProc};
use crate::{geometry, settings_ui};

const ID_FILTER: u16 = 10;
const ID_PARTS: u16 = 11;
const ID_TEXT: u16 = 12;
const ID_CLOSE: u16 = 13;

// Notification codes (Microsoft Learn: EN_CHANGE, LBN_SELCHANGE,
// BN_CLICKED) and the Escape key (VK_ESCAPE).
const EN_CHANGE: u16 = 0x0300;
const LBN_SELCHANGE: u16 = 1;
const BN_CLICKED: u16 = 0;
const VK_ESCAPE: usize = 0x1B;

/// The window's state.
pub(crate) struct Help {
    process: ProcessState,
    model: HelpModel,
    dpi: u32,
    font: Option<Font>,
    filter: Option<HWND>,
    parts: Option<HWND>,
    text: Option<HWND>,
    close: Option<HWND>,
}

thread_local! {
    /// Which part the window shows and whether it is open; kept while it
    /// is closed, so it opens again where it was.
    static STATE: RefCell<HelpWindow> = RefCell::new(HelpWindow::default());
    static CLASS: RefCell<Option<WindowClass<Help>>> = const { RefCell::new(None) };
    static OPEN: RefCell<Option<Window<Help>>> = const { RefCell::new(None) };
}

/// Opens the help window at `page` (a part name), or brings the open one
/// forward there (`Host::open_help`, from the process's turn of the loop).
pub(crate) fn open(process: &ProcessState, page: Option<&str>) {
    let model = HelpModel::for_process(process);
    let existing = OPEN
        .with(|o| o.borrow().clone())
        .filter(|w| sys::is_window(w.hwnd));
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if existing.is_none() && s.is_open() {
            s.closed();
        }
        s.open(&model, page);
    });
    if let Some(w) = existing {
        let hwnd = w.hwnd;
        w.with(|h, _| {
            h.model = model;
            h.show(hwnd);
        });
        sys::shell::foreground(hwnd);
        return;
    }
    let state = Help {
        process: process.clone(),
        model,
        dpi: geometry::BASE_DPI,
        font: None,
        filter: None,
        parts: None,
        text: None,
        close: None,
    };
    let title = format!("{} {}", crabitty_brand::PRODUCT_NAME, help::WINDOW_TITLE);
    let win = CLASS.with(|c| {
        if c.borrow().is_none() {
            ui::init_controls();
            *c.borrow_mut() =
                WindowClass::register(&format!("{}.Help", crabitty_brand::APP_ID)).ok();
        }
        c.borrow().as_ref().and_then(|class| {
            class
                .create(&title, WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), state)
                .ok()
        })
    });
    let Some(win) = win else {
        STATE.with(|s| s.borrow_mut().closed());
        return;
    };
    let hwnd = win.hwnd;
    let s = geometry::scale_for_dpi(sys::dpi_for_window(hwnd)).0;
    sys::set_window_rect(hwnd, 0, 0, (860.0 * s) as i32, (640.0 * s) as i32, false);
    win.with(|st, _| st.build(hwnd));
    sys::show(hwnd);
    sys::shell::foreground(hwnd);
    win.with(|st, _| {
        if let Some(t) = st.text {
            ui::focus(t);
        }
    });
    OPEN.with(|o| *o.borrow_mut() = Some(win));
}

impl Help {
    fn scale(&self) -> f32 {
        geometry::scale_for_dpi(self.dpi).0
    }

    /// Creates the controls.
    fn build(&mut self, hwnd: HWND) {
        self.dpi = sys::dpi_for_window(hwnd);
        self.font = ui::message_font(self.dpi, 1.0, false);
        self.filter = ui::child(hwnd, Kind::Edit, ID_FILTER, "", [0; 4]);
        self.parts = ui::child(hwnd, Kind::List, ID_PARTS, "", [0; 4]);
        self.text = ui::child(hwnd, Kind::TextView, ID_TEXT, "", [0; 4]);
        self.close = ui::child(hwnd, Kind::Button, ID_CLOSE, "Close", [0; 4]);
        self.apply_font();
        self.show(hwnd);
    }

    fn apply_font(&self) {
        let Some(f) = &self.font else { return };
        for h in [self.filter, self.parts, self.text, self.close]
            .into_iter()
            .flatten()
        {
            ui::set_font(h, f.0);
        }
    }

    /// The list, the filter and the text for the part the state names.
    fn show(&mut self, hwnd: HWND) {
        let (part, filter) = STATE.with(|s| {
            let s = s.borrow();
            (s.part(), s.filter().to_owned())
        });
        if let Some(l) = self.parts {
            let titles: Vec<String> = self
                .model
                .parts()
                .iter()
                .map(|p| p.title.to_owned())
                .collect();
            ui::list_fill(l, &titles, Some(part));
        }
        if let Some(f) = self.filter
            && ui::text(f) != filter
        {
            ui::set_text(f, &filter);
        }
        self.layout(hwnd);
    }

    /// Places the controls for the client size and fills the text, wrapped
    /// to the text's width.
    fn layout(&mut self, hwnd: HWND) {
        let (w, h) = sys::client_size(hwnd);
        let f = settings_ui::frame(w as i32, h as i32, self.scale());
        for (c, r) in [
            (self.filter, f.search),
            (self.parts, f.pages),
            (self.text, f.panel),
            (self.close, f.open_file),
        ] {
            if let Some(c) = c {
                ui::place(c, r);
            }
        }
        let avg = self
            .font
            .as_ref()
            .map_or(7, |font| ui::avg_char_width(hwnd, font));
        let chars = ((f.panel[2] - 40) / avg.max(1)).max(20) as usize;
        if let Some(t) = self.text {
            ui::set_text(t, &self.text_of(chars));
        }
    }

    /// The part shown, as lines of at most `chars` characters.
    fn text_of(&self, chars: usize) -> String {
        let (name, filter) = STATE.with(|s| {
            let s = s.borrow();
            (s.part_name(&self.model), s.filter().to_owned())
        });
        let title = self
            .model
            .parts()
            .iter()
            .find(|p| p.name == name)
            .map_or(help::KEYS_TITLE, |p| p.title);
        let body = self.model.part_text(name, &filter).unwrap_or_default();
        let mut lines = vec![title.to_owned(), String::new()];
        for l in body.lines() {
            if l.trim().is_empty() {
                lines.push(String::new());
            } else {
                lines.extend(settings_ui::wrap(l, chars));
            }
        }
        lines.join("\r\n")
    }

    fn command(&mut self, hwnd: HWND, id: u16, code: u16, ctl: HWND) {
        match (id, code) {
            (ID_FILTER, EN_CHANGE) => {
                let text = ui::text(ctl);
                STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    s.set_filter(&text);
                    if !text.trim().is_empty() {
                        s.choose(0);
                    }
                });
                self.show(hwnd);
            }
            (ID_PARTS, LBN_SELCHANGE) => {
                if let Some(i) = ui::list_selected(ctl) {
                    STATE.with(|s| s.borrow_mut().choose(i));
                    self.layout(hwnd);
                }
            }
            (ID_CLOSE, BN_CLICKED) => sys::destroy(hwnd),
            _ => {}
        }
    }
}

impl WindowProc for Help {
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
            WM_SIZE => {
                self.layout(hwnd);
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                self.dpi = geometry::dpi_from_wparam(wparam.0);
                self.font = ui::message_font(self.dpi, 1.0, false);
                self.apply_font();
                let r = sys::dpi_changed_rect(lparam);
                sys::set_window_rect(
                    hwnd,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    true,
                );
                self.layout(hwnd);
                Some(LRESULT(0))
            }
            // Back in front: the keys may have changed in the meantime.
            WM_ACTIVATE if (wparam.0 & 0xFFFF) != 0 => {
                let model = HelpModel::for_process(&self.process);
                if model != self.model {
                    self.model = model;
                    self.show(hwnd);
                }
                None
            }
            WM_KEYDOWN if wparam.0 == VK_ESCAPE => {
                sys::destroy(hwnd);
                Some(LRESULT(0))
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as u16;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
                let ctl = sys::hwnd_from_raw(lparam.0);
                if !ctl.is_invalid() {
                    self.command(hwnd, id, code, ctl);
                }
                Some(LRESULT(0))
            }
            WM_DESTROY => {
                STATE.with(|s| s.borrow_mut().closed());
                None
            }
            _ => None,
        }
    }

    fn run_deferred(_state: &RefCell<Self>, _hwnd: HWND, _op: ()) {}
}
