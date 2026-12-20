//! A tab dragged out of its strip, on Windows: no OLE drag and drop. The
//! window the drag began in holds the mouse capture already (the press
//! took it, `Shell::mouse_button`), so every move and the release reach
//! it wherever the pointer is. From the core's `Host::begin_tab_drag` on,
//! that window follows the pointer on the screen, finds the window of
//! this process under it and tells it (`TerminalWindow::tab_drag_over`,
//! `tab_drag_left`), and on the release tells itself how the drag ended
//! (`tab_drag_ended`). Which window hears what, in which order, is
//! `crate::tab_drag`'s.
//!
//! While the drag runs the pointer is the "move" arrow, and a small
//! picture with the tab's title follows it: a layered popup that the
//! pointer goes through (`WS_EX_LAYERED | WS_EX_TRANSPARENT`, and
//! `HTTRANSPARENT` from its hit test), that is never activated
//! (`WS_EX_NOACTIVATE`, `MA_NOACTIVATE`) and has no owner, placed below
//! and to the right of the pointer's tip. It never holds the keyboard or
//! the pointer: Escape and the release still reach the window that holds
//! the capture. When it cannot be made, the drag goes on without it.

use std::cell::RefCell;

use crabitty_core::layout::WindowId;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT,
};

use super::sys::{self, Window, WindowClass, WindowProc, place as sp, ui};
use crate::geometry;
use crate::tab_drag::{self, Tracker};

/// `MA_NOACTIVATE` (Microsoft Learn, "WM_MOUSEACTIVATE").
const MA_NOACTIVATE: isize = 3;
/// `HTTRANSPARENT` (Microsoft Learn, "WM_NCHITTEST").
const HTTRANSPARENT: isize = -1;
/// How opaque the picture is, of 255.
const OPACITY: u8 = 232;

/// The picture's window state.
pub(crate) struct PictureWin {
    text: String,
    font: Option<ui::Font>,
    /// The window's size.
    size: (i32, i32),
    /// The text's width.
    text_w: i32,
    /// Background, text and edge (`COLORREF`, 0x00BBGGRR).
    colors: (u32, u32, u32),
}

impl WindowProc for PictureWin {
    type Deferred = ();

    fn message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        _wparam: WPARAM,
        _lparam: LPARAM,
        _deferred: &mut Vec<()>,
    ) -> Option<LRESULT> {
        match msg {
            WM_PAINT => {
                self.paint(hwnd);
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE)),
            WM_NCHITTEST => Some(LRESULT(HTTRANSPARENT)),
            _ => None,
        }
    }

    fn run_deferred(_state: &RefCell<Self>, _hwnd: HWND, _op: ()) {}
}

impl PictureWin {
    fn paint(&self, hwnd: HWND) {
        let p = ui::Paint::begin(hwnd);
        let (w, h) = self.size;
        let (back, text, edge) = self.colors;
        p.fill([0, 0, w, h], edge);
        p.fill([1, 1, w - 2, h - 2], back);
        if let Some(font) = &self.font {
            let x = ((w - self.text_w) / 2).max(0);
            p.text(&self.text, [x, 0, w - x, h], font, text);
        }
    }
}

thread_local! {
    /// The picture's window class, registered at the first drag.
    static CLASS: RefCell<Option<WindowClass<PictureWin>>> = const { RefCell::new(None) };
}

/// The picture on screen; destroyed when dropped.
struct Picture {
    win: Window<PictureWin>,
    /// The DPI it was measured for.
    dpi: u32,
}

impl Picture {
    /// Makes the picture for `title` in `colors` (background, text, edge);
    /// `None` when the system refuses the window or its opacity.
    fn new(title: &str, colors: (u32, u32, u32)) -> Option<Self> {
        let state = PictureWin {
            text: tab_drag::picture_text(title),
            font: None,
            size: (1, 1),
            text_w: 0,
            colors,
        };
        let win = CLASS.with(|c| {
            let mut c = c.borrow_mut();
            if c.is_none() {
                *c = WindowClass::register(&format!("{}.TabDrag", crabitty_brand::APP_ID)).ok();
            }
            c.as_ref()?
                .create("", sp::PICTURE_STYLE, sp::PICTURE_EX_STYLE, state)
                .ok()
        })?;
        if !sp::set_opacity(win.hwnd, OPACITY) {
            sys::destroy(win.hwnd);
            return None;
        }
        let _ = sys::round_small_corners(win.hwnd);
        Some(Self { win, dpi: 0 })
    }

    /// Follows the pointer at screen point (`x`, `y`); measured again for
    /// the monitor's scale when it changes.
    fn follow(&mut self, x: i32, y: i32) {
        let dpi = sp::dpi_at(x, y);
        let scale = geometry::scale_for_dpi(dpi).0;
        let (ox, oy) = tab_drag::picture_origin(x, y, scale);
        let hwnd = self.win.hwnd;
        if dpi == self.dpi {
            sp::move_to(hwnd, ox, oy);
            return;
        }
        self.dpi = dpi;
        let font = ui::message_font(dpi, 1.0, false);
        let size = self.win.with(|s, _| {
            let (tw, th) = match &font {
                Some(f) => (ui::text_width(hwnd, f, &s.text), ui::line_height(hwnd, f)),
                None => (0, 0),
            };
            s.font = font;
            s.text_w = tw;
            s.size = tab_drag::picture_size(tw, th, scale);
            s.size
        });
        if let Some((w, h)) = size {
            sp::show_picture(hwnd, ox, oy, w, h);
            sys::invalidate(hwnd);
        }
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        if sys::is_window(self.win.hwnd) {
            sys::destroy(self.win.hwnd);
        }
    }
}

/// A tab drag that left its strip, kept by the window it began in.
pub(crate) struct Run {
    /// Which window shows the mark, and whether the end was given.
    pub(crate) tracker: Tracker<WindowId>,
    title: String,
    colors: (u32, u32, u32),
    picture: Option<Picture>,
    /// The picture was tried (once a drag).
    tried: bool,
}

impl Run {
    /// A drag of the tab titled `title`, its picture in the colours of
    /// the window: background and text (`COLORREF`s).
    pub(crate) fn new(title: &str, back: u32, text: u32) -> Self {
        Self {
            tracker: Tracker::default(),
            title: title.to_owned(),
            colors: (back, text, blend(back, text)),
            picture: None,
            tried: false,
        }
    }

    /// The pointer is at screen point (`x`, `y`): the picture follows it
    /// (made at the first move).
    pub(crate) fn follow(&mut self, x: i32, y: i32) {
        if !self.tried {
            self.tried = true;
            self.picture = Picture::new(&self.title, self.colors);
        }
        if let Some(p) = self.picture.as_mut() {
            p.follow(x, y);
        }
    }
}

/// The colour halfway between two `COLORREF`s (the picture's edge).
fn blend(a: u32, b: u32) -> u32 {
    let ch = |v: u32, s: u32| (v >> s) & 0xFF;
    let mid = |s: u32| ch(a, s).midpoint(ch(b, s)) << s;
    mid(0) | mid(8) | mid(16)
}
