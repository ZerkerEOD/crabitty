//! Consent dialogs on Windows (`docs/specs/plugins.md` 7.1, 7.2): the
//! install consent and the first-use question from the shared plugin UI
//! models (`crates/plugin-ui`), as a small window of standard controls laid
//! out from `crate::plugin_view::consent_lines`.
//!
//! Cancel is the default push button (Enter cancels); the accept button
//! is disabled until [`ARM_DELAY`] after the window appears (a `WM_TIMER`)
//! and stays disabled while the install is blocked; individual
//! capabilities are unticked check boxes. A plugin cannot reach the
//! window: its text goes to a terminal's input, never to a window.
//!
//! The Plugins page's "Install from file…" opens the install consent
//! ([`open_install`] with the class from [`consent_class`]); the
//! first-use question has no caller yet (no `PluginRequest` asks for it).
//! Type-checked from Linux only (the owner's Phase 4 Windows checklist).

use std::cell::RefCell;
use std::rc::Rc;

use crabitty_plugin_ui::consent::ARM_DELAY;
use crabitty_plugin_ui::{FirstUse, InstallConsent};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    WINDOW_EX_STYLE, WM_CLOSE, WM_COMMAND, WM_PAINT, WM_TIMER, WS_CAPTION, WS_SYSMENU,
};

use super::plugin_panel::FACE;
use super::sys::ui::{self, Font, Kind};
use super::sys::{self, Window, WindowClass, WindowProc};
use crate::geometry;
use crate::plugin_view::{self, ConsentLine};
use crate::settings_ui::wrap;

const ID_CANCEL: u16 = 1;
const ID_ACCEPT: u16 = 2;
const ID_CHECK: u16 = 100;
const ARM_TIMER: usize = 1;
const BN_CLICKED: u16 = 0;

/// The answer: the ticked individual rows on accept (empty for a
/// first-use question), `None` on cancel or close.
pub(crate) type Answer = Box<dyn FnOnce(Option<Vec<bool>>)>;

/// Work after the state's borrow is released.
pub(crate) enum Op {
    Destroy,
}

/// The dialog state.
pub(crate) struct ConsentWin {
    /// Read by the tests.
    pub(crate) accept_hwnd: Option<HWND>,
    lines: Vec<ConsentLine>,
    accept_label: String,
    cancel_label: String,
    blocked: bool,
    answer: Option<Answer>,
    labels: Vec<(HWND, ConsentLine)>,
    checks: Vec<HWND>,
    cancel: Option<HWND>,
    accept: Option<HWND>,
    font: Option<Font>,
    bold: Option<Font>,
    big: Option<Font>,
    dpi: u32,
}

/// Registers the window class.
pub(crate) fn register() -> windows::core::Result<WindowClass<ConsentWin>> {
    WindowClass::register(&format!("{}.PluginConsent", crabitty_brand::APP_ID))
}

thread_local! {
    /// The class, registered on first use by the UI thread and kept for
    /// the life of the process.
    static CLASS: RefCell<Option<Rc<WindowClass<ConsentWin>>>> = const { RefCell::new(None) };
}

/// The consent window class of this (UI) thread, registered on first use.
pub(crate) fn consent_class() -> Option<Rc<WindowClass<ConsentWin>>> {
    CLASS.with(|c| {
        let mut c = c.borrow_mut();
        if c.is_none() {
            *c = register().ok().map(Rc::new);
        }
        c.clone()
    })
}

fn open(
    class: &WindowClass<ConsentWin>,
    title: &str,
    lines: Vec<ConsentLine>,
    accept: &str,
    cancel: &str,
    blocked: bool,
    answer: Answer,
) -> Option<Window<ConsentWin>> {
    let state = ConsentWin {
        lines,
        accept_label: accept.to_owned(),
        cancel_label: cancel.to_owned(),
        blocked,
        answer: Some(answer),
        accept_hwnd: None,
        labels: Vec::new(),
        checks: Vec::new(),
        cancel: None,
        accept: None,
        font: None,
        bold: None,
        big: None,
        dpi: geometry::BASE_DPI,
    };
    let win = class
        .create(title, WS_CAPTION | WS_SYSMENU, WINDOW_EX_STYLE(0), state)
        .ok()?;
    let hwnd = win.hwnd;
    win.with(|s, _| s.build(hwnd));
    sys::show(hwnd);
    sys::shell::foreground(hwnd);
    if !blocked {
        sys::set_timer(hwnd, ARM_TIMER, ARM_DELAY.as_millis() as u32);
    }
    Some(win)
}

/// The install (or update) consent.
pub(crate) fn open_install(
    class: &WindowClass<ConsentWin>,
    consent: &InstallConsent,
    answer: Answer,
) -> Option<Window<ConsentWin>> {
    open(
        class,
        &consent.title,
        plugin_view::consent_lines(consent),
        &consent.accept,
        "Cancel",
        consent.blocked.is_some(),
        answer,
    )
}

/// The first-use question. No `PluginRequest` asks for it yet (only the
/// window tests open it).
#[allow(dead_code)]
pub(crate) fn open_first_use(
    class: &WindowClass<ConsentWin>,
    question: &FirstUse,
    answer: Answer,
) -> Option<Window<ConsentWin>> {
    open(
        class,
        &question.heading,
        plugin_view::first_use_lines(question),
        &question.allow,
        &question.deny,
        false,
        answer,
    )
}

impl ConsentWin {
    fn scale(&self) -> f32 {
        geometry::scale_for_dpi(self.dpi).0
    }

    fn build(&mut self, hwnd: HWND) {
        self.dpi = sys::dpi_for_window(hwnd);
        self.font = ui::message_font(self.dpi, 1.0, false);
        self.bold = ui::message_font(self.dpi, 1.0, true);
        self.big = ui::message_font(self.dpi, 1.3, true);
        for line in self.lines.clone() {
            let (kind, text, id) = match &line {
                ConsentLine::Check(i, t) => (Kind::Check, t.clone(), ID_CHECK + *i as u16),
                ConsentLine::Heading(t)
                | ConsentLine::Group(t)
                | ConsentLine::Text(t)
                | ConsentLine::Small(t) => (Kind::Label, t.clone(), 0),
            };
            let Some(h) = ui::child(hwnd, kind, id, &text, [0; 4]) else {
                continue;
            };
            let font = match &line {
                ConsentLine::Heading(_) => self.big.as_ref(),
                ConsentLine::Group(_) => self.bold.as_ref(),
                _ => self.font.as_ref(),
            };
            if let Some(f) = font {
                ui::set_font(h, f.0);
            }
            if kind == Kind::Check {
                ui::set_checked(h, false);
                self.checks.push(h);
            }
            self.labels.push((h, line));
        }
        self.cancel = ui::child(
            hwnd,
            Kind::DefaultButton,
            ID_CANCEL,
            &self.cancel_label,
            [0; 4],
        );
        self.accept = ui::child(hwnd, Kind::Button, ID_ACCEPT, &self.accept_label, [0; 4]);
        for b in [self.cancel, self.accept].into_iter().flatten() {
            if let Some(f) = &self.font {
                ui::set_font(b, f.0);
            }
        }
        if let Some(a) = self.accept {
            ui::enable(a, false);
        }
        self.accept_hwnd = self.accept;
        self.layout(hwnd);
        if let Some(c) = self.cancel {
            ui::focus(c);
        }
    }

    /// Stacks the lines, wraps them, sizes the window to fit.
    fn layout(&mut self, hwnd: HWND) {
        let scale = self.scale();
        let px = |v: i32| (v as f32 * scale).round() as i32;
        let width = px(520);
        let m = px(14);
        let (line, avg) = match &self.font {
            Some(f) => (ui::line_height(hwnd, f), ui::avg_char_width(hwnd, f)),
            None => (16, 7),
        };
        let chars = ((width - 2 * m) / avg.max(1)).max(20) as usize;
        let mut y = m;
        for (h, l) in &self.labels {
            let (indent, text, gap, factor) = match l {
                ConsentLine::Heading(t) => (0, t, px(8), 1.4),
                ConsentLine::Group(t) => (0, t, px(4), 1.0),
                ConsentLine::Text(t) => (px(8), t, px(4), 1.0),
                ConsentLine::Check(_, t) => (px(8), t, 0, 1.0),
                ConsentLine::Small(t) => (px(28), t, px(4), 1.0),
            };
            let lines = wrap(
                text,
                chars.saturating_sub(indent as usize / avg.max(1) as usize),
            )
            .len()
            .max(1);
            let hh = ((line as f32 * factor).round() as i32) * lines as i32 + px(2);
            ui::place(*h, [m + indent, y, width - 2 * m - indent, hh]);
            y += hh + gap;
        }
        let bh = px(26);
        let bw = px(110);
        y += px(8);
        if let Some(a) = self.accept {
            ui::place(a, [width - m - bw, y, bw, bh]);
        }
        if let Some(c) = self.cancel {
            ui::place(c, [width - m - 2 * bw - px(8), y, bw, bh]);
        }
        let height = y + bh + m;
        let (cw, ch) = sys::window_size_for_client(
            width as u32,
            height as u32,
            WS_CAPTION | WS_SYSMENU,
            WINDOW_EX_STYLE(0),
            self.dpi,
        );
        sys::set_window_rect(hwnd, 160, 120, cw, ch, false);
    }

    fn finish(&mut self, result: Option<Vec<bool>>, deferred: &mut Vec<Op>) {
        if let Some(f) = self.answer.take() {
            f(result);
        }
        deferred.push(Op::Destroy);
    }
}

impl WindowProc for ConsentWin {
    type Deferred = Op;

    fn message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        _lparam: LPARAM,
        deferred: &mut Vec<Op>,
    ) -> Option<LRESULT> {
        match msg {
            WM_PAINT => {
                let p = ui::Paint::begin(hwnd);
                let (w, h) = sys::client_size(hwnd);
                p.fill([0, 0, w as i32, h as i32], FACE);
                Some(LRESULT(0))
            }
            WM_TIMER if wparam.0 == ARM_TIMER => {
                sys::kill_timer(hwnd, ARM_TIMER);
                if let Some(a) = self.accept
                    && !self.blocked
                {
                    ui::enable(a, true);
                }
                Some(LRESULT(0))
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as u16;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
                match (id, code) {
                    (ID_CANCEL, BN_CLICKED) => self.finish(None, deferred),
                    // A disabled button sends nothing; checked again in
                    // case a message was posted while it was disabled.
                    (ID_ACCEPT, BN_CLICKED)
                        if self.accept.is_some_and(ui::enabled) && !self.blocked =>
                    {
                        let ticked = self.checks.iter().map(|c| ui::checked(*c)).collect();
                        self.finish(Some(ticked), deferred);
                    }
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                self.finish(None, deferred);
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    fn run_deferred(_state: &RefCell<Self>, hwnd: HWND, op: Op) {
        match op {
            Op::Destroy => sys::destroy(hwnd),
        }
    }
}
