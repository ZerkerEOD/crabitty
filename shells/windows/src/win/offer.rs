//! A bar that offers something at the top of a terminal window: a few
//! lines of plain text and up to three buttons, as the GTK and macOS
//! shells' offer bars. Where its parts go is `crate::offer_bar`'s.
//!
//! The bar is a popup owned by its terminal window: it stays above that
//! window, is hidden while the window is minimised, and follows it when it
//! moves or changes size. It is never activated (`WS_EX_NOACTIVATE`,
//! `MA_NOACTIVATE`) and has no controls that take the keyboard, so typing
//! goes on in the terminal while it shows. A click on a button queues the
//! button's action for the process, which usually takes the bar away.
//!
//! The question about the windows of an earlier run (`restore`) and the
//! offer of a project's layout file (`project`) are built with it.

use std::cell::RefCell;
use std::rc::Rc;

use crabitty_core::layout::WindowId;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    WM_ERASEBKGND, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_PAINT, WM_SETCURSOR,
};

use super::app::{App, AppEvent, AppLink};
use super::sys::{self, Window, WindowClass, WindowProc, place as sp, ui};
use crate::offer_bar;

/// What a button does: called with the window that showed the bar, when
/// it is still open.
pub(crate) type Act = Rc<dyn Fn(&mut App, Option<WindowId>)>;

/// `MA_NOACTIVATE` (Microsoft Learn, "WM_MOUSEACTIVATE").
const MA_NOACTIVATE: isize = 3;
/// The bar's colours (`COLORREF`, 0x00BBGGRR).
const BACK: u32 = 0x0030_2C2A;
const BUTTON: u32 = 0x0050_4A46;
const TEXT: u32 = 0x00F0_F0F0;

/// A bar's window state.
pub(crate) struct BarWin {
    link: Rc<AppLink>,
    id: u64,
    /// Each line after wrapping, with the paragraph it came from.
    lines: Vec<(usize, String)>,
    labels: Vec<String>,
    layout: offer_bar::Layout,
    fonts: Option<(ui::Font, ui::Font)>,
    char_width: i32,
}

impl WindowProc for BarWin {
    type Deferred = ();

    fn message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        _wparam: WPARAM,
        lparam: LPARAM,
        _deferred: &mut Vec<()>,
    ) -> Option<LRESULT> {
        match msg {
            WM_PAINT => {
                self.paint(hwnd);
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE)),
            // The class has no cursor of its own: the arrow over the bar.
            WM_SETCURSOR => {
                sys::set_cursor(Some(crabitty_core::Win32Cursor::Arrow));
                Some(LRESULT(1))
            }
            WM_LBUTTONUP => {
                let (x, y) = crate::mouse::point_from_lparam(lparam.0);
                if let Some(i) = offer_bar::hit(&self.layout, x, y) {
                    self.link.send(AppEvent::OfferButton(self.id, i));
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    fn run_deferred(_state: &RefCell<Self>, _hwnd: HWND, _op: ()) {}
}

impl BarWin {
    fn paint(&self, hwnd: HWND) {
        let p = ui::Paint::begin(hwnd);
        let (w, h) = self.layout.size;
        p.fill([0, 0, w, h], BACK);
        let Some((title, plain)) = &self.fonts else {
            return;
        };
        for ((para, line), r) in self.lines.iter().zip(&self.layout.lines) {
            let font = if *para == 0 { title } else { plain };
            p.text(line, *r, font, TEXT);
        }
        for (label, b) in self.labels.iter().zip(&self.layout.buttons) {
            p.fill(*b, BUTTON);
            let text_w = label_width(label, self.char_width);
            let x = b[0] + ((b[2] - text_w) / 2).max(0);
            p.text(label, [x, b[1], b[2] - (x - b[0]), b[3]], plain, TEXT);
        }
    }
}

fn label_width(label: &str, char_width: i32) -> i32 {
    i32::try_from(label.chars().count())
        .unwrap_or(i32::MAX / 2)
        .saturating_mul(char_width)
}

/// A bar on screen.
pub(crate) struct Bar {
    id: u64,
    owner: WindowId,
    owner_hwnd: HWND,
    win: Window<BarWin>,
    acts: Vec<Act>,
    text: Vec<String>,
}

/// Shows `lines` (the first is the title) and `buttons` over the terminal
/// of window `owner`. Returns the bar's id; `None` when the window is gone
/// or the bar cannot be made.
pub(crate) fn show(
    app: &mut App,
    owner: WindowId,
    lines: &[String],
    buttons: Vec<(String, Act)>,
) -> Option<u64> {
    let owner_hwnd = app.hwnd_of(owner)?;
    let id = app.next_bar_id();
    let link = app.link();
    let class = app.bar_class()?;
    let (labels, acts): (Vec<String>, Vec<Act>) =
        buttons.into_iter().take(offer_bar::MAX_BUTTONS).unzip();
    let state = BarWin {
        link,
        id,
        lines: Vec::new(),
        labels: labels.clone(),
        layout: offer_bar::Layout::default(),
        fonts: None,
        char_width: 8,
    };
    let win = class
        .create_owned(owner_hwnd, sp::BAR_STYLE, sp::BAR_EX_STYLE, state)
        .ok()?;
    let paragraphs = lines.to_vec();
    let bar = Bar {
        id,
        owner,
        owner_hwnd,
        win,
        acts,
        text: paragraphs.clone(),
    };
    measure(&bar, &paragraphs, &labels);
    place_bar(&bar);
    app.offers_mut().push(bar);
    Some(id)
}

/// Measures the text at the owner's DPI and lays the bar out for the
/// owner's width.
fn measure(bar: &Bar, paragraphs: &[String], labels: &[String]) {
    let dpi = sys::dpi_for_window(bar.owner_hwnd);
    let scale = dpi as f32 / 96.0;
    let (cw, _) = sys::client_size(bar.owner_hwnd);
    let width = offer_bar::width_for(i32::try_from(cw).unwrap_or(i32::MAX), scale);
    let hwnd = bar.win.hwnd;
    let fonts = ui::message_font(dpi, 1.0, true).zip(ui::message_font(dpi, 1.0, false));
    let _ = bar.win.with(|s, _| {
        let (char_width, title_h, plain_h) = match &fonts {
            Some((t, p)) => (
                ui::avg_char_width(hwnd, p),
                ui::line_height(hwnd, t),
                ui::line_height(hwnd, p),
            ),
            None => (
                offer_bar::px(8, scale),
                offer_bar::px(18, scale),
                offer_bar::px(16, scale),
            ),
        };
        let text_w = width - 2 * offer_bar::px(offer_bar::PAD, scale);
        // A bold title is wider: wrapped a little shorter.
        s.lines = offer_bar::wrapped(paragraphs, text_w, char_width + char_width / 8);
        let heights: Vec<i32> = s
            .lines
            .iter()
            .map(|(p, _)| if *p == 0 { title_h } else { plain_h })
            .collect();
        let widths: Vec<i32> = labels.iter().map(|l| label_width(l, char_width)).collect();
        s.layout = offer_bar::layout(width, &heights, &widths, scale);
        s.char_width = char_width;
        s.fonts = fonts;
    });
}

/// Puts the bar over its window's client area, or hides it while the
/// window is minimised.
fn place_bar(bar: &Bar) {
    let hwnd = bar.win.hwnd;
    if sp::is_iconic(bar.owner_hwnd) {
        sp::hide_bar(hwnd);
        return;
    }
    let Some((w, h)) = bar.win.with(|s, _| s.layout.size) else {
        return;
    };
    let scale = sys::dpi_for_window(bar.owner_hwnd) as f32 / 96.0;
    let (cw, _) = sys::client_size(bar.owner_hwnd);
    let (x, y) = offer_bar::origin(i32::try_from(cw).unwrap_or(i32::MAX), w, scale);
    let (sx, sy) = sp::to_screen(bar.owner_hwnd, x, y);
    sp::show_bar(hwnd, sx, sy, w, h);
    sys::invalidate(hwnd);
}

/// Window `owner` moved or changed size: its bars follow (and are laid out
/// again for its width).
pub(crate) fn moved(app: &App, owner: WindowId) {
    for bar in app.offers().iter().filter(|b| b.owner == owner) {
        let labels = bar.win.with(|s, _| s.labels.clone()).unwrap_or_default();
        measure(bar, &bar.text, &labels);
        place_bar(bar);
    }
}

/// Takes bar `id` away.
pub(crate) fn dismiss(app: &mut App, id: u64) {
    let offers = app.offers_mut();
    if let Some(i) = offers.iter().position(|b| b.id == id) {
        let bar = offers.swap_remove(i);
        if sys::is_window(bar.win.hwnd) {
            sys::destroy(bar.win.hwnd);
        }
    }
}

/// The window bar `id` is over, while the bar shows.
pub(crate) fn owner(app: &App, id: u64) -> Option<WindowId> {
    app.offers().iter().find(|b| b.id == id).map(|b| b.owner)
}

/// Button `index` of bar `id` was clicked: its action, with the window
/// that showed the bar.
pub(crate) fn clicked(app: &mut App, id: u64, index: usize) {
    let Some((act, owner)) = app
        .offers()
        .iter()
        .find(|b| b.id == id)
        .and_then(|b| Some((Rc::clone(b.acts.get(index)?), b.owner)))
    else {
        return;
    };
    let shown = app.window_ids().contains(&owner).then_some(owner);
    act(app, shown);
}

/// Window `owner` closed: its bars go (the system destroys owned windows
/// with their owner; one still there is destroyed here, and the entries
/// are dropped).
pub(crate) fn window_closed(app: &mut App, owner: WindowId) {
    app.offers_mut().retain(|b| {
        if b.owner == owner {
            if sys::is_window(b.win.hwnd) {
                sys::destroy(b.win.hwnd);
            }
            false
        } else {
            true
        }
    });
}

/// Registers the bar's window class.
pub(crate) fn register() -> windows::core::Result<WindowClass<BarWin>> {
    WindowClass::register(&format!("{}.Offer", crabitty_brand::APP_ID))
}
