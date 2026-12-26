//! Common controls and GDI for the settings window and the About dialog
//! (daily-driver spec 12, 17). Standard window classes only (`BUTTON`,
//! `EDIT`, `COMBOBOX`, `LISTBOX`, `STATIC`), which ComCtl32 version 5 and
//! 6 both provide, so nothing here needs the manifest.

use std::ffi::c_void;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AlphaBlend, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, BeginPaint,
    CreateCompatibleDC, CreateDIBSection, CreateEllipticRgn, CreateFontIndirectW, CreateSolidBrush,
    DIB_RGB_COLORS, DT_CALCRECT, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC,
    DeleteObject, DrawTextW, EndPaint, FillRect, GetTextMetricsW, HBITMAP, HDC, HFONT, HGDIOBJ,
    PAINTSTRUCT, SelectClipRgn, SelectObject, SetBkMode, SetTextColor, TEXTMETRICW, TRANSPARENT,
};
use windows::Win32::UI::Controls::{
    ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
};
use windows::Win32::UI::HiDpi::SystemParametersInfoForDpi;
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_PUSHBUTTON, CB_ADDSTRING, CB_GETCURSEL,
    CB_SETCURSEL, CBS_DROPDOWNLIST, CreateWindowExW, DestroyWindow, ES_AUTOHSCROLL,
    GetWindowTextLengthW, GetWindowTextW, HMENU, LB_ADDSTRING, LB_GETCURSEL, LB_RESETCONTENT,
    LB_SETCURSEL, LBS_NOTIFY, MoveWindow, NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS, SendMessageW,
    SetWindowTextW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_SETFONT, WS_BORDER, WS_CHILD,
    WS_EX_CLIENTEDGE, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::PCWSTR;

use super::wide;

/// Registers the standard control classes (`InitCommonControlsEx`,
/// present in every ComCtl32 version).
pub(crate) fn init_controls() {
    let icc = INITCOMMONCONTROLSEX {
        dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_STANDARD_CLASSES,
    };
    // SAFETY: a valid, initialised structure.
    let _ = unsafe { InitCommonControlsEx(&icc) };
}

/// The control kinds the settings window creates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Static text.
    Label,
    /// One-line edit.
    Edit,
    /// Read-only one-line edit (selectable text).
    ReadOnly,
    /// Check box.
    Check,
    /// Push button.
    Button,
    /// Drop-down list.
    Combo,
    /// List box with notifications.
    List,
    /// Read-only multi-line edit with scroll bars (plugin text panels).
    TextView,
    /// Editable multi-line edit (plugin forms).
    MultiEdit,
    /// One-line edit that hides its text (plugin forms, secrets).
    Password,
    /// The default push button (Enter presses it in a dialog).
    DefaultButton,
}

/// Creates a child control with id `id` at `r` (`x, y, w, h`).
pub(crate) fn child(parent: HWND, kind: Kind, id: u16, text: &str, r: [i32; 4]) -> Option<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{
        BS_DEFPUSHBUTTON, ES_AUTOVSCROLL, ES_MULTILINE, ES_PASSWORD, ES_READONLY, ES_WANTRETURN,
        WS_HSCROLL,
    };
    let (class, style, ex): (PCWSTR, u32, WINDOW_EX_STYLE) = match kind {
        Kind::Label => (windows::core::w!("STATIC"), 0, WINDOW_EX_STYLE(0)),
        Kind::Edit => (
            windows::core::w!("EDIT"),
            ES_AUTOHSCROLL as u32 | WS_TABSTOP.0,
            WS_EX_CLIENTEDGE,
        ),
        Kind::ReadOnly => (
            windows::core::w!("EDIT"),
            ES_AUTOHSCROLL as u32 | ES_READONLY as u32,
            WS_EX_CLIENTEDGE,
        ),
        Kind::Check => (
            windows::core::w!("BUTTON"),
            BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0,
            WINDOW_EX_STYLE(0),
        ),
        Kind::Button => (
            windows::core::w!("BUTTON"),
            BS_PUSHBUTTON as u32 | WS_TABSTOP.0,
            WINDOW_EX_STYLE(0),
        ),
        Kind::Combo => (
            windows::core::w!("COMBOBOX"),
            CBS_DROPDOWNLIST as u32 | WS_TABSTOP.0 | WS_VSCROLL.0,
            WINDOW_EX_STYLE(0),
        ),
        Kind::List => (
            windows::core::w!("LISTBOX"),
            LBS_NOTIFY as u32 | WS_TABSTOP.0 | WS_VSCROLL.0 | WS_BORDER.0,
            WINDOW_EX_STYLE(0),
        ),
        Kind::TextView => (
            windows::core::w!("EDIT"),
            ES_MULTILINE as u32
                | ES_READONLY as u32
                | ES_AUTOVSCROLL as u32
                | ES_AUTOHSCROLL as u32
                | WS_VSCROLL.0
                | WS_HSCROLL.0
                | WS_TABSTOP.0,
            WS_EX_CLIENTEDGE,
        ),
        Kind::MultiEdit => (
            windows::core::w!("EDIT"),
            ES_MULTILINE as u32
                | ES_WANTRETURN as u32
                | ES_AUTOVSCROLL as u32
                | WS_VSCROLL.0
                | WS_TABSTOP.0,
            WS_EX_CLIENTEDGE,
        ),
        Kind::Password => (
            windows::core::w!("EDIT"),
            ES_AUTOHSCROLL as u32 | ES_PASSWORD as u32 | WS_TABSTOP.0,
            WS_EX_CLIENTEDGE,
        ),
        Kind::DefaultButton => (
            windows::core::w!("BUTTON"),
            BS_DEFPUSHBUTTON as u32 | WS_TABSTOP.0,
            WINDOW_EX_STYLE(0),
        ),
    };
    let t = wide(text);
    // A drop-down list's height includes its list.
    let h = if kind == Kind::Combo { r[3] * 10 } else { r[3] };
    // SAFETY: class and text are NUL-terminated and alive for the call;
    // the child id travels in the menu parameter as documented for child
    // windows ("CreateWindowExW": hMenu "specifies the child-window
    // identifier").
    unsafe {
        CreateWindowExW(
            ex,
            class,
            PCWSTR(t.as_ptr()),
            WINDOW_STYLE(style | WS_CHILD.0 | WS_VISIBLE.0),
            r[0],
            r[1],
            r[2],
            h,
            Some(parent),
            Some(HMENU(usize::from(id) as *mut c_void)),
            None,
            None,
        )
    }
    .ok()
}

fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    // SAFETY: messages to a control of this thread; pointer parameters
    // (strings) are NUL-terminated and alive for the synchronous call.
    unsafe { SendMessageW(hwnd, msg, Some(WPARAM(w)), Some(LPARAM(l))) }.0
}

/// Puts an edit's caret after its last character (no selection), as
/// after typing; used when a rebuilt field gets the keyboard back.
pub(crate) fn set_caret_end(hwnd: HWND) {
    /// `EM_SETSEL` (Microsoft Learn): start and end of the selection.
    const EM_SETSEL: u32 = 0x00B1;
    let n = text(hwnd).encode_utf16().count();
    send(hwnd, EM_SETSEL, n, n as isize);
}

/// Sets the font of a control (redraws).
pub(crate) fn set_font(hwnd: HWND, font: HFONT) {
    send(hwnd, WM_SETFONT, font.0 as usize, 1);
}

/// Destroys a control.
pub(crate) fn destroy(hwnd: HWND) {
    // SAFETY: a child of this thread.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// Enables or disables a control (`EnableWindow`).
pub(crate) fn enable(hwnd: HWND, on: bool) {
    // SAFETY: a window of this thread; scalar argument.
    let _ = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(hwnd, on) };
}

/// Whether a control takes input.
pub(crate) fn enabled(hwnd: HWND) -> bool {
    // SAFETY: a window handle; no memory is passed.
    unsafe { windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(hwnd) }.as_bool()
}

/// Gives a control the keyboard focus (`SetFocus`).
pub(crate) fn focus(hwnd: HWND) {
    // SAFETY: a window of this thread.
    let _ = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(hwnd)) };
}

/// The control of this thread that has the keyboard (`GetFocus`).
pub(crate) fn focused() -> Option<HWND> {
    // SAFETY: no arguments; a plain query of this thread's state.
    let h = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() };
    (!h.is_invalid()).then_some(h)
}

/// The start and the end of an edit's selection; both are the caret when
/// nothing is selected.
pub(crate) fn selection(hwnd: HWND) -> (usize, usize) {
    /// `EM_GETSEL` (Microsoft Learn): the low and the high word of the
    /// answer, for a text of at most 65 535 characters.
    const EM_GETSEL: u32 = 0x00B0;
    let v = send(hwnd, EM_GETSEL, 0, 0).cast_unsigned();
    (v & 0xFFFF, (v >> 16) & 0xFFFF)
}

/// Selects in an edit from `start` to `end` and shows the caret.
pub(crate) fn select(hwnd: HWND, (start, end): (usize, usize)) {
    /// `EM_SETSEL` and `EM_SCROLLCARET` (Microsoft Learn).
    const EM_SETSEL: u32 = 0x00B1;
    const EM_SCROLLCARET: u32 = 0x00B7;
    send(hwnd, EM_SETSEL, start, end.cast_signed());
    send(hwnd, EM_SCROLLCARET, 0, 0);
}

/// Chooses entry `at` of a drop-down list (no notification is sent).
pub(crate) fn combo_select(hwnd: HWND, at: usize) {
    send(hwnd, CB_SETCURSEL, at, 0);
}

/// Raises an edit's text limit (`EM_SETLIMITTEXT`; the default is 32 767
/// characters for a one-line edit).
pub(crate) fn set_text_limit(hwnd: HWND, chars: usize) {
    // EM_SETLIMITTEXT (= EM_LIMITTEXT), 0x00C5 (Microsoft Learn,
    // "EM_SETLIMITTEXT message"); not bound in this `windows` module.
    const EM_SETLIMITTEXT: u32 = 0x00C5;
    send(hwnd, EM_SETLIMITTEXT, chars, 0);
}

/// Turns redrawing of a control off or on (`WM_SETREDRAW`), around a fill
/// of thousands of list entries.
pub(crate) fn set_redraw(hwnd: HWND, on: bool) {
    use windows::Win32::UI::WindowsAndMessaging::WM_SETREDRAW;
    send(hwnd, WM_SETREDRAW, usize::from(on), 0);
}

/// Moves a control.
pub(crate) fn place(hwnd: HWND, r: [i32; 4]) {
    // SAFETY: scalar arguments.
    let _ = unsafe { MoveWindow(hwnd, r[0], r[1], r[2], r[3], true) };
}

/// A control's text.
pub(crate) fn text(hwnd: HWND) -> String {
    // SAFETY: the buffer has room for the length plus the terminator.
    unsafe {
        let n = GetWindowTextLengthW(hwnd).max(0) as usize;
        let mut buf = vec![0u16; n + 1];
        let got = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..got.min(n)])
    }
}

/// Sets a control's text.
pub(crate) fn set_text(hwnd: HWND, s: &str) {
    let w = wide(s);
    // SAFETY: NUL-terminated buffer alive for the call.
    let _ = unsafe { SetWindowTextW(hwnd, PCWSTR(w.as_ptr())) };
}

/// Check box state.
pub(crate) fn checked(hwnd: HWND) -> bool {
    send(hwnd, BM_GETCHECK, 0, 0) == 1
}

/// Sets a check box.
pub(crate) fn set_checked(hwnd: HWND, on: bool) {
    send(hwnd, BM_SETCHECK, usize::from(on), 0);
}

/// Fills a drop-down list and selects one entry.
pub(crate) fn combo_fill(hwnd: HWND, items: &[String], selected: Option<usize>) {
    for it in items {
        let w = wide(it);
        send(hwnd, CB_ADDSTRING, 0, w.as_ptr() as isize);
    }
    send(hwnd, CB_SETCURSEL, selected.unwrap_or(usize::MAX), 0);
}

/// The selected drop-down entry.
pub(crate) fn combo_selected(hwnd: HWND) -> Option<usize> {
    usize::try_from(send(hwnd, CB_GETCURSEL, 0, 0)).ok()
}

/// Replaces a list box's entries and selects one.
pub(crate) fn list_fill(hwnd: HWND, items: &[String], selected: Option<usize>) {
    send(hwnd, LB_RESETCONTENT, 0, 0);
    for it in items {
        let w = wide(it);
        send(hwnd, LB_ADDSTRING, 0, w.as_ptr() as isize);
    }
    send(hwnd, LB_SETCURSEL, selected.unwrap_or(usize::MAX), 0);
}

/// The selected list box entry.
pub(crate) fn list_selected(hwnd: HWND) -> Option<usize> {
    usize::try_from(send(hwnd, LB_GETCURSEL, 0, 0)).ok()
}

/// An owned GDI font.
#[derive(Debug)]
pub(crate) struct Font(pub HFONT);

impl Drop for Font {
    fn drop(&mut self) {
        // SAFETY: created by CreateFontIndirectW, deleted once; controls
        // using it are destroyed or re-fonted first by the owner.
        let _ = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
    }
}

/// The system message font at `dpi`, scaled by `factor` (1.0 normal).
pub(crate) fn message_font(dpi: u32, factor: f32, bold: bool) -> Option<Font> {
    let mut m = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: a valid out-structure of the size given.
    unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            m.cbSize,
            Some(std::ptr::from_mut(&mut m).cast()),
            0,
            dpi,
        )
        .ok()?;
    }
    let mut lf = m.lfMessageFont;
    lf.lfHeight = (lf.lfHeight as f32 * factor).round() as i32;
    if bold {
        lf.lfWeight = 700;
    }
    // SAFETY: a valid LOGFONTW.
    let f = unsafe { CreateFontIndirectW(&lf) };
    (!f.is_invalid()).then_some(Font(f))
}

/// A monospace font (Consolas, present on every supported Windows) of the
/// message font's height at `dpi` (plugin text panels).
pub(crate) fn mono_font(dpi: u32) -> Option<Font> {
    let base = message_font(dpi, 1.0, false)?;
    let mut lf = windows::Win32::Graphics::Gdi::LOGFONTW::default();
    // SAFETY: GetObjectW fills a LOGFONTW of the size given for a font
    // handle we own.
    let got = unsafe {
        windows::Win32::Graphics::Gdi::GetObjectW(
            HGDIOBJ(base.0.0),
            size_of::<windows::Win32::Graphics::Gdi::LOGFONTW>() as i32,
            Some(std::ptr::from_mut(&mut lf).cast()),
        )
    };
    if got == 0 {
        return None;
    }
    let face: Vec<u16> = "Consolas".encode_utf16().collect();
    lf.lfFaceName = [0; 32];
    lf.lfFaceName[..face.len()].copy_from_slice(&face);
    lf.lfPitchAndFamily = 1 | (3 << 4); // FIXED_PITCH | FF_MODERN
    // SAFETY: a valid LOGFONTW.
    let f = unsafe { CreateFontIndirectW(&lf) };
    (!f.is_invalid()).then_some(Font(f))
}

/// A text line height for `font` on `hwnd`'s DC.
pub(crate) fn line_height(hwnd: HWND, font: &Font) -> i32 {
    // SAFETY: a DC of our window, released below; the old font restored.
    unsafe {
        let dc = windows::Win32::Graphics::Gdi::GetDC(Some(hwnd));
        let old = SelectObject(dc, HGDIOBJ(font.0.0));
        let mut tm = TEXTMETRICW::default();
        let _ = GetTextMetricsW(dc, &mut tm);
        SelectObject(dc, old);
        windows::Win32::Graphics::Gdi::ReleaseDC(Some(hwnd), dc);
        (tm.tmHeight + tm.tmExternalLeading).max(1)
    }
}

/// The width of `s` on one line in `font` on `hwnd`'s DC
/// (`DrawTextW` with `DT_CALCRECT`).
pub(crate) fn text_width(hwnd: HWND, font: &Font, s: &str) -> i32 {
    let mut w: Vec<u16> = s.encode_utf16().collect();
    let mut r = RECT::default();
    // SAFETY: a DC of our window, released below; the old font restored;
    // the text slice and the rect are alive for the call, and
    // DT_CALCRECT only writes the rect.
    unsafe {
        let dc = windows::Win32::Graphics::Gdi::GetDC(Some(hwnd));
        let old = SelectObject(dc, HGDIOBJ(font.0.0));
        DrawTextW(
            dc,
            &mut w,
            &mut r,
            DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
        );
        SelectObject(dc, old);
        windows::Win32::Graphics::Gdi::ReleaseDC(Some(hwnd), dc);
    }
    (r.right - r.left).max(0)
}

/// Average character width for `font` (to wrap help text).
pub(crate) fn avg_char_width(hwnd: HWND, font: &Font) -> i32 {
    // SAFETY: as in `line_height`.
    unsafe {
        let dc = windows::Win32::Graphics::Gdi::GetDC(Some(hwnd));
        let old = SelectObject(dc, HGDIOBJ(font.0.0));
        let mut tm = TEXTMETRICW::default();
        let _ = GetTextMetricsW(dc, &mut tm);
        SelectObject(dc, old);
        windows::Win32::Graphics::Gdi::ReleaseDC(Some(hwnd), dc);
        tm.tmAveCharWidth.max(1)
    }
}

/// A `WM_PAINT` drawing session.
pub(crate) struct Paint {
    hwnd: HWND,
    ps: PAINTSTRUCT,
    /// The DC.
    pub dc: HDC,
}

impl Paint {
    /// `BeginPaint`.
    pub(crate) fn begin(hwnd: HWND) -> Self {
        let mut ps = PAINTSTRUCT::default();
        // SAFETY: called from WM_PAINT of our window; ended in Drop.
        let dc = unsafe { BeginPaint(hwnd, &mut ps) };
        Self { hwnd, ps, dc }
    }

    /// Fills `r` with a colour.
    pub(crate) fn fill(&self, r: [i32; 4], color: u32) {
        let rect = RECT {
            left: r[0],
            top: r[1],
            right: r[0] + r[2],
            bottom: r[1] + r[3],
        };
        // SAFETY: a brush created and deleted here, a valid DC.
        unsafe {
            let b = CreateSolidBrush(COLORREF(color));
            FillRect(self.dc, &rect, b);
            let _ = DeleteObject(HGDIOBJ(b.0));
        }
    }

    /// One line of text in `r`.
    pub(crate) fn text(&self, s: &str, r: [i32; 4], font: &Font, color: u32) {
        let mut w: Vec<u16> = s.encode_utf16().collect();
        let mut rect = RECT {
            left: r[0],
            top: r[1],
            right: r[0] + r[2],
            bottom: r[1] + r[3],
        };
        // SAFETY: a valid DC; the text slice and rect are alive for the
        // call; the old font is restored.
        unsafe {
            let old = SelectObject(self.dc, HGDIOBJ(font.0.0));
            SetBkMode(self.dc, TRANSPARENT);
            SetTextColor(self.dc, COLORREF(color));
            DrawTextW(
                self.dc,
                &mut w,
                &mut rect,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
            SelectObject(self.dc, old);
        }
    }

    /// Draws a premultiplied BGRA image of `w` × `h` into `r`, clipped to
    /// the circle inscribed in `r` (spec 17: circular crop).
    pub(crate) fn image_circle(&self, pixels: &[u8], w: i32, h: i32, r: [i32; 4]) {
        if w <= 0 || h <= 0 || pixels.len() < (w * h * 4) as usize {
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: a DIB section of exactly w*h*4 bytes is created, filled
        // from `pixels` (checked long enough above), drawn, and deleted
        // with its memory DC; the clip region is removed and deleted.
        unsafe {
            let mut bits: *mut c_void = std::ptr::null_mut();
            let Ok(bmp): windows::core::Result<HBITMAP> =
                CreateDIBSection(Some(self.dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                return;
            };
            if bits.is_null() {
                let _ = DeleteObject(HGDIOBJ(bmp.0));
                return;
            }
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u8>(), (w * h * 4) as usize);
            let mem = CreateCompatibleDC(Some(self.dc));
            let old = SelectObject(mem, HGDIOBJ(bmp.0));
            let rgn = CreateEllipticRgn(r[0], r[1], r[0] + r[2] + 1, r[1] + r[3] + 1);
            SelectClipRgn(self.dc, Some(rgn));
            let blend = BLENDFUNCTION {
                BlendOp: 0,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: 1, // AC_SRC_ALPHA
            };
            let _ = AlphaBlend(self.dc, r[0], r[1], r[2], r[3], mem, 0, 0, w, h, blend);
            SelectClipRgn(self.dc, None);
            let _ = DeleteObject(HGDIOBJ(rgn.0));
            SelectObject(mem, old);
            let _ = DeleteDC(mem);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
        }
    }
}

impl Drop for Paint {
    fn drop(&mut self) {
        // SAFETY: pairs the BeginPaint above.
        let _ = unsafe { EndPaint(self.hwnd, &self.ps) };
    }
}

/// Decoded animation: width, height, and each frame's premultiplied BGRA
/// pixels with its delay in milliseconds.
pub(crate) type Frames = (i32, i32, Vec<(Vec<u8>, u32)>);

/// Decodes every frame of an animated image with WIC into premultiplied
/// BGRA, with each frame's delay in milliseconds (GIF `/grctlext/Delay`
/// is not read in Phase 3: frames advance every 100 ms, our choice).
/// Frames are drawn as stored (no GIF disposal compositing; an asset
/// encoded with full frames shows correctly). `None` on any failure.
pub(crate) fn decode_frames(bytes: &[u8]) -> Option<Frames> {
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
        WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    // SAFETY: COM is initialised on this thread; every interface is used
    // while alive; `bytes` outlives the stream that reads it (the stream is
    // dropped before returning); the pixel buffer is sized w*h*4 for
    // CopyPixels with stride w*4.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let stream = factory.CreateStream().ok()?;
        stream.InitializeFromMemory(bytes).ok()?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let count = decoder.GetFrameCount().ok()?.min(512);
        let mut frames = Vec::new();
        let (mut w, mut h) = (0u32, 0u32);
        for i in 0..count {
            let frame = decoder.GetFrame(i).ok()?;
            let conv = factory.CreateFormatConverter().ok()?;
            conv.Initialize(
                &frame,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
            let (mut fw, mut fh) = (0u32, 0u32);
            conv.GetSize(&mut fw, &mut fh).ok()?;
            if i == 0 {
                (w, h) = (fw, fh);
            }
            if fw != w || fh != h || w == 0 || h == 0 || w > 4096 || h > 4096 {
                continue;
            }
            let mut px = vec![0u8; (w * h * 4) as usize];
            conv.CopyPixels(std::ptr::null(), w * 4, &mut px).ok()?;
            frames.push((px, crate::about::frame_delay_ms(10)));
        }
        (!frames.is_empty()).then_some((w as i32, h as i32, frames))
    }
}
