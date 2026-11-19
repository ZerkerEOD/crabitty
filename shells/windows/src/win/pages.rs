//! The Phase 6 pages on Windows (`docs/specs/supporter-services.md` 15,
//! 18; WP-GUI6): one window per page, Win32 standard controls laid out by
//! `crate::page_layout` from the shared model's view, requests run by the
//! GUI's executor (`crates/gui/src/manage.rs`, compiled here as the
//! connector is). The QR square is painted with GDI rectangles, dark on
//! light. Type-checked from Linux only (the owner's Windows checklist).

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    WINDOW_EX_STYLE, WM_COMMAND, WM_DESTROY, WM_ERASEBKGND, WM_PAINT, WM_TIMER, WS_CAPTION,
    WS_MINIMIZEBOX, WS_SYSMENU,
};

use super::connector::Connector;
use super::manage::{Context, Executor};
use super::sys::ui::{self, Font, Kind};
use super::sys::{self, Window, WindowClass, WindowProc};
use crate::models::pairing_ui::{self, Page, PageKind, PageOpener, PageView};
use crate::page_layout::{self, Ctl, CtlKind, Metrics};

const PUMP_TIMER: usize = 1;
const PUMP_MS: u32 = 100;
const TICK: Duration = Duration::from_secs(1);
const WIDTH: i32 = 520;
const MAX_HEIGHT: i32 = 900;
const LIGHT: u32 = 0x00F0_F0F0;
const QR_LIGHT: u32 = 0x00FF_FFFF;
const QR_DARK: u32 = 0x0000_0000;

// Notification codes (Microsoft Learn: EN_CHANGE, BN_CLICKED, CBN_SELCHANGE).
const EN_CHANGE: u16 = 0x0300;
const BN_CLICKED: u16 = 0;
const CBN_SELCHANGE: u16 = 1;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Work that runs outside the state's borrow.
pub(crate) enum Deferred {
    /// Ask the page's question (a modal task dialog).
    Confirm {
        /// Question.
        text: String,
        /// Accept label.
        accept: String,
    },
    /// Close the window.
    Close,
}

/// A page window's state.
pub(crate) struct PageWin {
    page: Box<dyn Page>,
    exec: Executor,
    ctls: Vec<(Ctl, Option<HWND>)>,
    shown: Option<PageView>,
    asking: bool,
    last_tick: Instant,
    font: Option<Font>,
    bold: Option<Font>,
    mono: Option<Font>,
    metrics: Metrics,
    title: String,
    sized: bool,
}

thread_local! {
    static CLASS: RefCell<Option<WindowClass<PageWin>>> = const { RefCell::new(None) };
}

/// The process's opener on Windows (installed at start; opens on the UI
/// thread, where the core's window calls it).
pub(crate) struct WinOpener {
    connector: Arc<Connector>,
}

impl PageOpener for WinOpener {
    fn open(&self, kind: PageKind, host: Option<String>) {
        let _ = open(kind, host, self.connector.clone());
    }
}

/// Installs the opener over a connector loaded as `launch` loads it.
pub(crate) fn install(launch: &crabitty_core::LaunchOptions) {
    let _ = pairing_ui::install_opener(Arc::new(WinOpener {
        connector: Arc::new(Connector::lazy(launch)),
    }));
}

/// Opens `kind` for `host` (`None`: the local daemon).
pub(crate) fn open(
    kind: PageKind,
    host: Option<String>,
    connector: Arc<Connector>,
) -> Option<Window<PageWin>> {
    let host = if kind == PageKind::PairHost {
        None
    } else {
        host
    };
    let label = host.clone().unwrap_or_else(|| "this computer".to_owned());
    let mut page = pairing_ui::page(kind, &label);
    let exec = Executor::start(
        Box::new(move || connector.admin_connection(host.as_deref())),
        Context::this_device(),
        None,
    );
    exec.send_all(page.start(now_ms()));
    let title = page.view(now_ms()).title;
    let state = PageWin {
        page,
        exec,
        ctls: Vec::new(),
        shown: None,
        asking: false,
        last_tick: Instant::now(),
        font: None,
        bold: None,
        mono: None,
        metrics: Metrics {
            width: WIDTH,
            line: 16,
            char_w: 8,
        },
        title: title.clone(),
        sized: false,
    };
    let win = CLASS.with(|c| {
        let mut c = c.borrow_mut();
        if c.is_none() {
            *c = WindowClass::register(&format!("{}.Page", crabitty_brand::APP_ID)).ok();
        }
        c.as_ref()?
            .create(
                &title,
                WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
                WINDOW_EX_STYLE(0),
                state,
            )
            .ok()
    })?;
    let hwnd = win.hwnd;
    win.with(|s, d| {
        s.setup(hwnd);
        s.render(hwnd, d);
    });
    sys::show(hwnd);
    sys::shell::foreground(hwnd);
    sys::set_timer(hwnd, PUMP_TIMER, PUMP_MS);
    Some(win)
}

impl PageWin {
    fn setup(&mut self, hwnd: HWND) {
        let dpi = sys::dpi_for_window(hwnd);
        self.font = ui::message_font(dpi, 1.0, false);
        self.bold = ui::message_font(dpi, 1.0, true);
        self.mono = ui::mono_font(dpi);
        if let Some(f) = &self.font {
            self.metrics.line = ui::line_height(hwnd, f).max(8);
            self.metrics.char_w = ui::avg_char_width(hwnd, f).max(4);
        }
        let scale = dpi.max(96) as i32;
        self.metrics.width = WIDTH * scale / 96;
    }

    /// Rebuilds the controls when the view's shape changed.
    fn render(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>) {
        let view = self.page.view(now_ms());
        let sh = view.without_values();
        if self.shown.as_ref() == Some(&sh) {
            return;
        }
        self.shown = Some(sh);
        if view.title != self.title {
            self.title = view.title.clone();
            sys::set_title(hwnd, &self.title);
        }
        for (_, h) in self.ctls.drain(..) {
            if let Some(h) = h {
                ui::destroy(h);
            }
        }
        let (ctls, height) = page_layout::layout(&view, &self.metrics);
        for c in ctls {
            let h = self.create(hwnd, &c);
            self.ctls.push((c, h));
        }
        let dpi = sys::dpi_for_window(hwnd);
        let (ww, wh) = sys::window_size_for_client(
            u32::try_from(self.metrics.width).unwrap_or(520),
            u32::try_from(height.min(MAX_HEIGHT)).unwrap_or(600),
            WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            WINDOW_EX_STYLE(0),
            dpi,
        );
        if !self.sized {
            // Sized once, to the first content; later pages keep the
            // user's placement.
            self.sized = true;
            sys::set_window_rect(hwnd, 120, 120, ww, wh, false);
        }
        sys::invalidate(hwnd);
        if let Some(c) = view.confirm
            && !self.asking
        {
            self.asking = true;
            deferred.push(Deferred::Confirm {
                text: c.text,
                accept: c.accept,
            });
        }
    }

    fn create(&self, hwnd: HWND, c: &Ctl) -> Option<HWND> {
        let (kind, font) = match &c.kind {
            CtlKind::Label | CtlKind::Error => (Kind::Label, &self.font),
            CtlKind::Heading => (Kind::Label, &self.bold),
            CtlKind::Value => (Kind::ReadOnly, &self.mono),
            CtlKind::Edit { secret: true } => (Kind::Password, &self.font),
            CtlKind::Edit { secret: false } => (Kind::Edit, &self.font),
            CtlKind::Combo { .. } => (Kind::Combo, &self.font),
            CtlKind::Button { default: true, .. } => (Kind::DefaultButton, &self.font),
            CtlKind::Button { .. } | CtlKind::Copy { .. } => (Kind::Button, &self.font),
            CtlKind::Qr(_) => return None,
        };
        let h = ui::child(hwnd, kind, c.id, &c.text, c.rect)?;
        if let Some(f) = font {
            ui::set_font(h, f.0);
        }
        match &c.kind {
            CtlKind::Combo { options, selected } => ui::combo_fill(h, options, Some(*selected)),
            CtlKind::Button { enabled, .. } => ui::enable(h, *enabled),
            _ => {}
        }
        Some(h)
    }

    fn find(&self, id: u16) -> Option<usize> {
        self.ctls.iter().position(|(c, _)| c.id == id)
    }

    /// After a field edit: the buttons' enabled states follow the model
    /// without rebuilding (the edit keeps its caret).
    fn refresh_buttons(&mut self) {
        let view = self.page.view(now_ms());
        let buttons = view.buttons();
        for (c, h) in &self.ctls {
            if let (CtlKind::Button { .. }, Some(h), Some(item)) = (&c.kind, h, c.item)
                && let Some(b) = buttons.iter().find(|b| b.id == item)
            {
                ui::enable(*h, b.enabled);
            }
        }
        self.shown = Some(view.without_values());
    }

    fn command(&mut self, hwnd: HWND, id: u16, code: u16, deferred: &mut Vec<Deferred>) {
        let Some(i) = self.find(id) else {
            return;
        };
        let (c, h) = &self.ctls[i];
        let now = now_ms();
        let reqs = match (&c.kind, code, c.item, h) {
            (CtlKind::Edit { .. }, EN_CHANGE, Some(item), Some(h)) => {
                let t = pairing_ui::SecretString::new(ui::text(*h));
                self.page.edit(item, t.expose());
                self.refresh_buttons();
                return;
            }
            (CtlKind::Combo { .. }, CBN_SELCHANGE, Some(item), Some(h)) => {
                let n = ui::combo_selected(*h).unwrap_or(0);
                self.page.choose(item, n)
            }
            (CtlKind::Button { .. }, BN_CLICKED, Some(item), _) => self.page.activate(item, now),
            (CtlKind::Copy { of }, BN_CLICKED, _, _) => {
                if let Some((v, _)) = self.ctls.get(*of) {
                    let mut w: Vec<u16> = v.text.encode_utf16().collect();
                    w.push(0);
                    let _ = sys::clipboard_set(hwnd, &w);
                    w.fill(0);
                }
                return;
            }
            _ => return,
        };
        self.exec.send_all(reqs);
        self.render(hwnd, deferred);
    }

    fn pump(&mut self, hwnd: HWND, deferred: &mut Vec<Deferred>) {
        let now = now_ms();
        for a in self.exec.answers() {
            let r = self.page.answer(a, now);
            self.exec.send_all(r);
        }
        if self.last_tick.elapsed() >= TICK {
            self.last_tick = Instant::now();
            let r = self.page.tick(now);
            self.exec.send_all(r);
        }
        if self.page.done() {
            deferred.push(Deferred::Close);
        } else {
            self.render(hwnd, deferred);
        }
    }

    fn paint(&self, hwnd: HWND) {
        let p = ui::Paint::begin(hwnd);
        p.fill([0, 0, self.metrics.width, MAX_HEIGHT * 2], LIGHT);
        for (c, _) in &self.ctls {
            if let CtlKind::Qr(q) = &c.kind {
                p.fill(c.rect, QR_LIGHT);
                for r in page_layout::qr_rects(q, c.rect) {
                    p.fill(r, QR_DARK);
                }
            }
        }
    }
}

impl WindowProc for PageWin {
    type Deferred = Deferred;

    fn message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        _lparam: LPARAM,
        deferred: &mut Vec<Deferred>,
    ) -> Option<LRESULT> {
        match msg {
            WM_PAINT => {
                self.paint(hwnd);
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_TIMER if wparam.0 == PUMP_TIMER => {
                self.pump(hwnd, deferred);
                Some(LRESULT(0))
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xffff) as u16;
                let code = ((wparam.0 >> 16) & 0xffff) as u16;
                self.command(hwnd, id, code, deferred);
                Some(LRESULT(0))
            }
            WM_DESTROY => {
                sys::kill_timer(hwnd, PUMP_TIMER);
                // An open invitation is cancelled; the executor's thread
                // runs what is queued after the window is gone.
                let r = self.page.close();
                self.exec.send_all(r);
                for (c, _) in &mut self.ctls {
                    c.text.clear();
                }
                None
            }
            _ => None,
        }
    }

    fn run_deferred(state: &RefCell<Self>, hwnd: HWND, op: Deferred) {
        match op {
            Deferred::Close => sys::destroy(hwnd),
            Deferred::Confirm { text, accept } => {
                let title = state
                    .try_borrow()
                    .map(|s| s.title.clone())
                    .unwrap_or_default();
                let ok = super::sys::dialogs::confirm(hwnd, &title, &text, "", &accept);
                let mut more = Vec::new();
                if let Ok(mut s) = state.try_borrow_mut() {
                    s.asking = false;
                    let r = s.page.confirm(ok, now_ms());
                    s.exec.send_all(r);
                    s.render(hwnd, &mut more);
                }
                for d in more {
                    Self::run_deferred(state, hwnd, d);
                }
            }
        }
    }
}
