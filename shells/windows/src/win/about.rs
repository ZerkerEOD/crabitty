//! The About dialog (daily-driver spec 17): a small window of our own
//! drawn with GDI in the fixed crimson-on-black palette; the animation is
//! decoded with WIC when the dialog opens, and only when the approved
//! asset was embedded at build time (`crate::about::AVATAR`). Links open
//! on click through the URI check of spec 14.2.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    WINDOW_EX_STYLE, WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONUP, WM_PAINT, WM_SETCURSOR, WM_TIMER,
    WS_CAPTION, WS_SYSMENU,
};

use super::sys::ui::{self, Font};
use super::sys::{self, Window, WindowClass, WindowProc};
use crate::about::{self as content, Content, Layout, colors};
use crate::{geometry, mouse, shellexec};

const FRAME_TIMER: usize = 1;

/// The dialog state.
pub(crate) struct About {
    content: Content,
    layout: Layout,
    font: Option<Font>,
    big: Option<Font>,
    frames: Option<ui::Frames>,
    frame: usize,
}

/// Registers the window class.
pub(crate) fn register() -> windows::core::Result<WindowClass<About>> {
    WindowClass::register(&format!("{}.About", crabitty_brand::APP_ID))
}

/// Creates and shows the dialog; the animation (if embedded) is decoded now.
pub(crate) fn open(class: &WindowClass<About>) -> Option<Window<About>> {
    let frames = content::AVATAR.and_then(ui::decode_frames);
    let state = About {
        content: content::content(env!("CARGO_PKG_VERSION")),
        layout: content::layout(1.0, 16, frames.is_some(), 2),
        font: None,
        big: None,
        frames,
        frame: 0,
    };
    let title = format!("About {}", crabitty_brand::PRODUCT_NAME);
    let win = class
        .create(&title, WS_CAPTION | WS_SYSMENU, WINDOW_EX_STYLE(0), state)
        .ok()?;
    let hwnd = win.hwnd;
    win.with(|s, _| s.setup(hwnd));
    sys::show(hwnd);
    sys::shell::foreground(hwnd);
    Some(win)
}

impl About {
    fn setup(&mut self, hwnd: HWND) {
        let dpi = sys::dpi_for_window(hwnd);
        let scale = geometry::scale_for_dpi(dpi).0;
        self.font = ui::message_font(dpi, 1.0, false);
        self.big = ui::message_font(dpi, 1.8, true);
        let line = self.font.as_ref().map_or(16, |f| ui::line_height(hwnd, f));
        self.layout = content::layout(scale, line, self.frames.is_some(), self.content.links.len());
        let (w, h) = self.layout.size;
        let (ww, wh) = sys::window_size_for_client(
            w.max(1) as u32,
            h.max(1) as u32,
            WS_CAPTION | WS_SYSMENU,
            WINDOW_EX_STYLE(0),
            dpi,
        );
        sys::set_window_rect(hwnd, 0, 0, ww, wh, false);
        if let Some((_, _, f)) = &self.frames
            && f.len() > 1
        {
            sys::set_timer(hwnd, FRAME_TIMER, f[0].1);
        }
    }

    fn paint(&self, hwnd: HWND) {
        let p = ui::Paint::begin(hwnd);
        let (w, h) = self.layout.size;
        p.fill([0, 0, w, h], colors::BACKGROUND);
        if let (Some(r), Some((fw, fh, frames))) = (self.layout.avatar, &self.frames)
            && let Some((px, _)) = frames.get(self.frame)
        {
            p.image_circle(px, *fw, *fh, r);
        }
        let (Some(font), Some(big)) = (&self.font, &self.big) else {
            return;
        };
        let c = &self.content;
        p.text(&c.name, self.layout.lines[0], big, colors::ACCENT);
        p.text(&c.version, self.layout.lines[1], font, colors::TEXT);
        p.text(&c.credit, self.layout.lines[2], font, colors::TEXT);
        p.text(&c.licence, self.layout.lines[3], font, colors::TEXT);
        for (l, r) in c.links.iter().zip(&self.layout.links) {
            p.text(&l.text, *r, font, colors::ACCENT);
        }
    }
}

impl WindowProc for About {
    type Deferred = String;

    fn message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        deferred: &mut Vec<String>,
    ) -> Option<LRESULT> {
        match msg {
            WM_PAINT => {
                self.paint(hwnd);
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_TIMER if wparam.0 == FRAME_TIMER => {
                if let Some((_, _, f)) = &self.frames {
                    self.frame = (self.frame + 1) % f.len().max(1);
                    sys::set_timer(hwnd, FRAME_TIMER, f[self.frame].1);
                    sys::invalidate(hwnd);
                }
                Some(LRESULT(0))
            }
            WM_SETCURSOR => {
                let (sx, sy) = sys::dialogs::cursor_pos();
                let (x, y) = sys::screen_to_client(hwnd, sx, sy);
                if content::link_at(&self.layout, x, y).is_some() {
                    sys::set_cursor(Some(crabitty_core::Win32Cursor::Hand));
                    return Some(LRESULT(1));
                }
                None
            }
            WM_LBUTTONUP => {
                let (x, y) = mouse::point_from_lparam(lparam.0);
                if let Some(i) = content::link_at(&self.layout, x, y)
                    && let Some(l) = self.content.links.get(i)
                    && shellexec::uri_allowed(&l.uri)
                {
                    deferred.push(l.uri.clone());
                }
                Some(LRESULT(0))
            }
            WM_DESTROY => {
                sys::kill_timer(hwnd, FRAME_TIMER);
                // The decoded frames go with the window.
                self.frames = None;
                None
            }
            _ => None,
        }
    }

    fn run_deferred(_state: &RefCell<Self>, hwnd: HWND, uri: String) {
        let _ = sys::shell::open_uri(hwnd, &uri);
    }
}
