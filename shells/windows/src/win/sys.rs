//! The only module of this crate allowed to use `unsafe` (renderer spec
//! section 15). Win32 and COM calls through `windows` 0.62.2 are unsafe
//! functions; each wrapper here states in a `// SAFETY:` comment which
//! handle validity, thread (UI thread) and buffer-length conditions it
//! relies on. Keeping all FFI in one module also confines the later
//! `windows` 0.100 migration to one file (ADR 0110).
//!
//! Two invariants carry most of the arguments below:
//! - **UI thread.** Every function taking an `HWND` is called on the
//!   thread that created the window (the shell has one UI thread; spec
//!   section 4.1). Win32 handles passed in are either live windows of this
//!   thread or are validated by the API itself (it fails with
//!   `ERROR_INVALID_WINDOW_HANDLE`, which is not undefined behaviour).
//! - **Window state ownership.** The per-window state is an
//!   `Rc<RefCell<H>>` whose raw pointer is stored in `GWLP_USERDATA` from
//!   `WM_NCCREATE` until `WM_NCDESTROY`, holding one strong count. The
//!   window procedure takes its own strong count for the duration of each
//!   call, so the state outlives every frame that uses it, even when
//!   `WM_NCDESTROY` arrives re-entrantly. Re-entrant messages that find the
//!   state borrowed go to `DefWindowProcW`; the handler defers every call
//!   that sends messages back to the window (`SetWindowPos`,
//!   `DestroyWindow`, dialogs) until its borrow is released.

#![allow(unsafe_code)]

// Phase 3 calls, grouped by concern (all still in this module, daily-driver
// spec 18).
pub(crate) mod dialogs;
pub(crate) mod nc;
pub(crate) mod place;
pub(crate) mod shell;
/// Win32 calls only the tests make: the ComCtl32 6 activation context,
/// the watchdog, pumping and reading controls back.
#[cfg(test)]
pub(crate) mod testing;
pub(crate) mod toast;
pub(crate) mod ui;

use std::cell::RefCell;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::rc::Rc;

use windows::Win32::Foundation::{
    GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice2, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{InvalidateRect, ScreenToClient, ValidateRect};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
    GetSystemMetricsForDpi, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::Ime::{
    CANDIDATEFORM, CFS_EXCLUDE, CFS_POINT, COMPOSITIONFORM, IME_COMPOSITION_STRING,
    ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, ImmSetCandidateWindow,
    ImmSetCompositionWindow,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetDoubleClickTime, GetKeyState, GetKeyboardLayout, GetKeyboardState, HKL, MAPVK_VK_TO_CHAR,
    MapVirtualKeyExW, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, ToUnicodeEx,
    TrackMouseEvent,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    FLASHW_TIMERNOFG, FLASHW_TRAY, FLASHWINFO, FlashWindowEx, GWLP_USERDATA, GetClientRect,
    GetMessageTime, GetMessageW, HCURSOR, IDC_ARROW, IDC_HAND, IDC_IBEAM, IsZoomed, KillTimer,
    LoadCursorW, LoadIconW, MB_ICONERROR, MB_OK, MSG, MessageBoxW, PM_NOREMOVE, PeekMessageW,
    PostMessageW, PostQuitMessage, RegisterClassExW, SET_WINDOW_POS_FLAGS, SM_CXDOUBLECLK,
    SM_CYDOUBLECLK, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetCursor, SetTimer,
    SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage, UnregisterClassW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_KEYFIRST, WM_KEYLAST, WM_NCCREATE, WM_NCDESTROY, WNDCLASSEXW,
};
use windows::core::{BOOL, Interface, PCWSTR};

#[cfg(target_pointer_width = "64")]
use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW};
#[cfg(target_pointer_width = "32")]
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongW as GetWindowLongPtrW, SetWindowLongW as SetWindowLongPtrW,
};

/// A NUL-terminated UTF-16 copy of `s`.
pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Per-window message handling, implemented by the shell's window state.
pub(crate) trait WindowProc: Sized + 'static {
    /// Work that must run after the state's borrow is released because it
    /// sends messages back to the window.
    type Deferred;

    /// Handles a message. `None` passes it to `DefWindowProcW`.
    fn message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        deferred: &mut Vec<Self::Deferred>,
    ) -> Option<LRESULT>;

    /// Runs one deferred operation. `state` is not borrowed on entry.
    fn run_deferred(state: &RefCell<Self>, hwnd: HWND, op: Self::Deferred);
}

extern "system" fn wndproc<H: WindowProc>(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        // SAFETY: for WM_NCCREATE, lParam points to the CREATESTRUCTW of
        // the CreateWindowExW call in progress (Microsoft Learn,
        // WM_NCCREATE); `create_window` passed `Rc::into_raw` of the
        // state as lpCreateParams. Storing it in GWLP_USERDATA transfers
        // that strong count to the window.
        unsafe {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
    }
    // SAFETY: GWLP_USERDATA of a window of our class holds either 0 or the
    // pointer stored at WM_NCCREATE (module docs); the window's strong
    // count keeps it alive until WM_NCDESTROY below clears it.
    let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<H>;
    if raw.is_null() {
        // SAFETY: plain default processing of a message for a live window.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: `raw` came from `Rc::into_raw` and its strong count is still
    // held by the window (it is released only after the pointer is cleared
    // from GWLP_USERDATA), so incrementing and re-materialising one count
    // for this frame is sound.
    let state: Rc<RefCell<H>> = unsafe {
        Rc::increment_strong_count(raw);
        Rc::from_raw(raw)
    };
    let mut deferred = Vec::new();
    let result = match state.try_borrow_mut() {
        Ok(mut h) => h.message(hwnd, msg, wparam, lparam, &mut deferred),
        Err(_) => None,
    };
    for op in deferred {
        H::run_deferred(&state, hwnd, op);
    }
    if msg == WM_NCDESTROY {
        // SAFETY: last message to the window: clear the slot first so no
        // later message can see the pointer, then release the window's
        // strong count. Frames further up hold their own counts.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Rc::from_raw(raw));
        }
    }
    // SAFETY: default processing for a live window.
    result.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

fn instance() -> HINSTANCE {
    // SAFETY: a null module name returns the handle of the executable,
    // which is valid for the process lifetime.
    unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map(Into::into)
        .unwrap_or_default()
}

/// A registered window class for state type `H`; unregistered on drop.
#[derive(Debug)]
pub(crate) struct WindowClass<H> {
    name: Vec<u16>,
    _state: PhantomData<fn() -> H>,
}

impl<H: WindowProc> WindowClass<H> {
    /// Registers a class named `name` whose window procedure dispatches to
    /// `H`. No `CS_DBLCLKS` (the shell counts clicks itself), no background
    /// brush (DirectComposition draws everything), no class cursor (set
    /// per `WM_SETCURSOR`).
    pub(crate) fn register(name: &str) -> windows::core::Result<Self> {
        let name = wide(name);
        // The program's icon: resource 1 of every program that ships. A
        // program built without it (a test) gets the system's default.
        // The id travels in the pointer's value and is never read through
        // (MAKEINTRESOURCE): an address without provenance says exactly that.
        let id = PCWSTR(std::ptr::without_provenance(1));
        // SAFETY: `instance()` is this executable's handle; an integer
        // resource id is passed in the pointer as documented ("LoadIconW",
        // MAKEINTRESOURCE); the icon is shared and needs no release.
        let icon = unsafe { LoadIconW(Some(instance()), id) };
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc::<H>),
            hInstance: instance(),
            hIcon: icon.unwrap_or_default(),
            lpszClassName: PCWSTR(name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: `class` is fully initialised with cbSize set; the name
        // buffer outlives the call (the system copies it).
        let atom = unsafe { RegisterClassExW(&class) };
        if atom == 0 {
            return Err(windows::core::Error::from_thread());
        }
        Ok(Self {
            name,
            _state: PhantomData,
        })
    }

    /// Creates a hidden top-level window owning `state`.
    pub(crate) fn create(
        &self,
        title: &str,
        style: WINDOW_STYLE,
        ex_style: WINDOW_EX_STYLE,
        state: H,
    ) -> windows::core::Result<Window<H>> {
        self.create_in(title, style, ex_style, state, None)
    }

    /// A hidden window owned by `owner` (a popup: the owner is its
    /// `hWndParent`, Microsoft Learn, "CreateWindowExW"), owning `state`.
    pub(crate) fn create_owned(
        &self,
        owner: HWND,
        style: WINDOW_STYLE,
        ex_style: WINDOW_EX_STYLE,
        state: H,
    ) -> windows::core::Result<Window<H>> {
        self.create_in("", style, ex_style, state, Some(owner))
    }

    /// A message-only window (`HWND_MESSAGE` parent; Microsoft Learn,
    /// "Message-Only Windows"): receives posted messages, never shown,
    /// not enumerated, no broadcasts.
    pub(crate) fn create_message_only(&self, state: H) -> windows::core::Result<Window<H>> {
        use windows::Win32::UI::WindowsAndMessaging::HWND_MESSAGE;
        self.create_in(
            "",
            WINDOW_STYLE(0),
            WINDOW_EX_STYLE(0),
            state,
            Some(HWND_MESSAGE),
        )
    }

    fn create_in(
        &self,
        title: &str,
        style: WINDOW_STYLE,
        ex_style: WINDOW_EX_STYLE,
        state: H,
        parent: Option<HWND>,
    ) -> windows::core::Result<Window<H>> {
        let state = Rc::new(RefCell::new(state));
        let param = Rc::into_raw(Rc::clone(&state));
        let title = wide(title);
        // SAFETY: class and title are NUL-terminated buffers alive for the
        // call; `param` is handed to WM_NCCREATE (see `wndproc`). If the
        // window procedure never received WM_NCCREATE the count leaks,
        // which is safe.
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(self.name.as_ptr()),
                PCWSTR(title.as_ptr()),
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                parent,
                None,
                Some(instance()),
                Some(param.cast::<c_void>()),
            )
        }?;
        Ok(Window { hwnd, state })
    }
}

impl<H> Drop for WindowClass<H> {
    fn drop(&mut self) {
        // SAFETY: the name buffer is NUL-terminated; failure (windows of
        // the class still exist) is reported, not undefined.
        let _ = unsafe { UnregisterClassW(PCWSTR(self.name.as_ptr()), Some(instance())) };
    }
}

/// A window and a strong reference to its state.
#[derive(Debug)]
pub(crate) struct Window<H> {
    /// The handle.
    pub hwnd: HWND,
    state: Rc<RefCell<H>>,
}

impl<H> Clone for Window<H> {
    fn clone(&self) -> Self {
        Self {
            hwnd: self.hwnd,
            state: Rc::clone(&self.state),
        }
    }
}

impl<H> Window<H> {
    /// A handle on the window that does not keep its state alive (a list
    /// the windows themselves can read without a cycle of strong counts).
    pub(crate) fn downgrade(&self) -> WeakWindow<H> {
        WeakWindow {
            hwnd: self.hwnd,
            state: Rc::downgrade(&self.state),
        }
    }
}

/// A window and a weak reference to its state ([`Window::downgrade`]).
pub(crate) struct WeakWindow<H> {
    /// The handle.
    pub hwnd: HWND,
    state: std::rc::Weak<RefCell<H>>,
}

impl<H> Clone for WeakWindow<H> {
    fn clone(&self) -> Self {
        Self {
            hwnd: self.hwnd,
            state: std::rc::Weak::clone(&self.state),
        }
    }
}

impl<H> WeakWindow<H> {
    /// The window, while its state lives.
    pub(crate) fn upgrade(&self) -> Option<Window<H>> {
        Some(Window {
            hwnd: self.hwnd,
            state: self.state.upgrade()?,
        })
    }
}

impl<H: WindowProc> Window<H> {
    /// Runs `f` on the state outside of any message, then any deferred work
    /// it queued. `None` if the state is borrowed (never at top level).
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut H, &mut Vec<H::Deferred>) -> R) -> Option<R> {
        let mut deferred = Vec::new();
        let r = {
            let mut h = self.state.try_borrow_mut().ok()?;
            f(&mut h, &mut deferred)
        };
        for op in deferred {
            H::run_deferred(&self.state, self.hwnd, op);
        }
        Some(r)
    }
}

/// `GetMessageW`/`TranslateMessage`/`DispatchMessageW` until `WM_QUIT`;
/// returns its exit code. `translate` decides which messages go through
/// `TranslateMessage` (the shell translates keys itself, section 9.1).
#[cfg(test)]
pub(crate) fn message_loop(translate: impl Fn(&MSG) -> bool) -> i32 {
    message_loop_filtered(|_| false, translate)
}

/// [`message_loop`], where `take` sees each message first and keeps the
/// ones it returns `true` for from being translated and dispatched (the
/// help window's Escape, which goes to the control that has the keyboard).
pub(crate) fn message_loop_filtered(
    take: impl Fn(&MSG) -> bool,
    translate: impl Fn(&MSG) -> bool,
) -> i32 {
    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` is a valid out-buffer; a null HWND filter receives
        // every message of this thread.
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        match r.0 {
            0 => return msg.wParam.0 as i32,
            -1 => return 1,
            _ => {}
        }
        if take(&msg) {
            continue;
        }
        if translate(&msg) {
            // SAFETY: `msg` was filled by GetMessageW.
            let _ = unsafe { TranslateMessage(&msg) };
        }
        // SAFETY: as above.
        unsafe { DispatchMessageW(&msg) };
    }
}

/// Posts a message to a window by raw handle, from any thread. False if
/// the handle is no longer valid or the queue is full.
pub(crate) fn post_message(hwnd: isize, msg: u32) -> bool {
    // SAFETY: PostMessageW validates the handle and fails for an invalid
    // or destroyed window; it only copies the scalar parameters.
    unsafe { PostMessageW(Some(HWND(hwnd as *mut c_void)), msg, WPARAM(0), LPARAM(0)) }.is_ok()
}

/// The string a message's `lParam` points to (`WM_SETTINGCHANGE`: the
/// area that changed; may be null). At most 256 units are read.
pub(crate) fn lparam_str(lparam: LPARAM) -> Option<String> {
    let p = lparam.0 as *const u16;
    if p.is_null() {
        return None;
    }
    let mut n = 0usize;
    // SAFETY: for WM_SETTINGCHANGE a non-null lParam points to a
    // NUL-terminated UTF-16 string valid during the message (Microsoft
    // Learn, "WM_SETTINGCHANGE"); reading stops at the terminator or 256.
    while n < 256 && unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `n` units were read above.
    Some(String::from_utf16_lossy(unsafe {
        std::slice::from_raw_parts(p, n)
    }))
}

/// Starts a system move or resize as if frame part `code` (`HT*`) were
/// pressed with the left button (the core's `begin_move`/`begin_resize`
/// from a client press). Sends messages; runs the move loop.
pub(crate) fn nc_drag(hwnd: HWND, code: u32) {
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_NCLBUTTONDOWN};
    let (x, y) = dialogs::cursor_pos();
    let packed = ((y as u32 & 0xFFFF) << 16) | (x as u32 & 0xFFFF);
    // SAFETY: capture released first so the system loop gets the mouse;
    // scalar parameters to our own window.
    unsafe {
        let _ = ReleaseCapture();
        SendMessageW(
            hwnd,
            WM_NCLBUTTONDOWN,
            Some(WPARAM(code as usize)),
            Some(LPARAM(packed as i32 as isize)),
        );
    }
}

/// Whether `hwnd` is still a window.
pub(crate) fn is_window(hwnd: HWND) -> bool {
    // SAFETY: IsWindow validates any handle value.
    unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(hwnd)) }.as_bool()
}

/// Whether `hwnd` is a child window (`WS_CHILD`): a control of the
/// settings, help or plugin windows, never a terminal window. A null or
/// stale handle is not one.
pub(crate) fn is_child(hwnd: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GWL_STYLE, WS_CHILD};
    if hwnd.is_invalid() {
        return false;
    }
    // SAFETY: GetWindowLongPtrW validates the handle (0 for a bad one) and
    // reads no memory of ours.
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    style & WS_CHILD.0 != 0
}

/// The top-level window `hwnd` belongs to (`GetAncestor` with
/// `GA_ROOT`); `hwnd` itself for a top-level window, `None` for a null or
/// stale handle.
pub(crate) fn root_of(hwnd: HWND) -> Option<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor};
    if hwnd.is_invalid() {
        return None;
    }
    // SAFETY: GetAncestor validates the handle (null for a bad one).
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    (!root.is_invalid()).then_some(root)
}

/// The top-level window of this desktop at screen point (`x`, `y`)
/// (`WindowFromPoint`, Microsoft Learn: hidden and disabled windows are
/// not found; a window that answers `HTTRANSPARENT`, and a layered window
/// with `WS_EX_TRANSPARENT`, lets the point through), taken up to the
/// top-level window that owns it (`GetAncestor` with `GA_ROOTOWNER`: a
/// child control gives its window, an owned popup such as an offer bar
/// or a tooltip gives the terminal window that owns it). `None` over no
/// window.
pub(crate) fn top_window_at(x: i32, y: i32) -> Option<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{GA_ROOTOWNER, GetAncestor, WindowFromPoint};
    // SAFETY: a POINT passed by value; the result is a handle or null.
    let hit = unsafe { WindowFromPoint(POINT { x, y }) };
    if hit.is_invalid() {
        return None;
    }
    // SAFETY: GetAncestor validates the handle (null for a bad one).
    let root = unsafe { GetAncestor(hit, GA_ROOTOWNER) };
    Some(if root.is_invalid() { hit } else { root })
}

/// Whether `hwnd` holds the mouse capture of this thread (`GetCapture`).
pub(crate) fn has_capture(hwnd: HWND) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetCapture;
    // SAFETY: no arguments; returns this thread's capture window or null.
    let c = unsafe { GetCapture() };
    !c.is_invalid() && c == hwnd
}

/// Asks DWM for small rounded corners (`DWMWA_WINDOW_CORNER_PREFERENCE`
/// with `DWMWCP_ROUNDSMALL`, build 22000 and later; earlier builds refuse
/// the attribute and keep square corners). Returns whether DWM took it.
pub(crate) fn round_small_corners(hwnd: HWND) -> bool {
    use windows::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUNDSMALL};
    dwm_set(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_ROUNDSMALL)
}

/// The handle for a raw value stored by [`hwnd_raw`].
pub(crate) fn hwnd_from_raw(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

/// The raw value of a handle, for `Send` storage (the waker).
pub(crate) fn hwnd_raw(hwnd: HWND) -> isize {
    hwnd.0 as isize
}

/// `PostQuitMessage`.
pub(crate) fn post_quit(code: i32) {
    // SAFETY: no pointers; posts WM_QUIT to this thread.
    unsafe { PostQuitMessage(code) }
}

/// The next keystroke message for `hwnd`, peeked without removing it:
/// `(message, wParam, lParam, time)`.
pub(crate) fn peek_key_message(hwnd: HWND) -> Option<(u32, usize, isize, u32)> {
    let mut msg = MSG::default();
    // SAFETY: valid out-buffer; PM_NOREMOVE leaves the queue unchanged.
    // PeekMessageW may dispatch sent messages; those re-enter the window
    // procedure, which handles a borrowed state (module docs).
    let found = unsafe { PeekMessageW(&mut msg, Some(hwnd), WM_KEYFIRST, WM_KEYLAST, PM_NOREMOVE) };
    found
        .as_bool()
        .then_some((msg.message, msg.wParam.0, msg.lParam.0, msg.time))
}

/// `TranslateMessage` for one keystroke message being handled (Alt+Numpad
/// character entry; see `keys::AltNumpad`). The character message it
/// generates is posted to this thread's queue and arrives after the
/// current message.
pub(crate) fn translate(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) {
    let m = MSG {
        hwnd,
        message: msg,
        wParam: wparam,
        lParam: lparam,
        time: message_time(),
        ..MSG::default()
    };
    // SAFETY: `m` is a fully initialised MSG for a keystroke message of
    // our window; TranslateMessage only reads it.
    let _ = unsafe { TranslateMessage(&m) };
}

/// Opens the window menu as Alt+Space does (`WM_SYSCOMMAND` with
/// `SC_KEYMENU` and the space character; Microsoft Learn, "WM_SYSCOMMAND":
/// "If the wParam is SC_KEYMENU, lParam contains the character code of
/// the key that is used with the ALT key to display the popup menu").
/// Posted, so it runs after the current message.
pub(crate) fn post_window_menu(hwnd: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{SC_KEYMENU, WM_SYSCOMMAND};
    // SAFETY: PostMessageW validates the handle and copies the scalars.
    let _ = unsafe {
        PostMessageW(
            Some(hwnd),
            WM_SYSCOMMAND,
            WPARAM(SC_KEYMENU as usize),
            LPARAM(isize::from(b' ')),
        )
    };
}

/// `QueryPerformanceCounter` in nanoseconds: the trace clock on Windows
/// (`crabitty_core::trace` module docs). 0 if the counter is unavailable
/// (it never is on Windows XP and later, Microsoft Learn).
pub(crate) fn qpc_ns() -> u64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let (mut count, mut freq) = (0i64, 0i64);
    // SAFETY: valid out-pointers to i64.
    let ok = unsafe {
        QueryPerformanceCounter(&mut count).is_ok() && QueryPerformanceFrequency(&mut freq).is_ok()
    };
    if !ok || freq <= 0 || count < 0 {
        return 0;
    }
    crate::geometry::ticks_to_ns(count.unsigned_abs(), freq.unsigned_abs())
}

/// `GetMessageTime` as the unsigned millisecond tick it is.
pub(crate) fn message_time() -> u32 {
    // SAFETY: no arguments.
    unsafe { GetMessageTime() as u32 }
}

/// `GetKeyState`: (down, toggled) for a virtual key, as of the message
/// being processed.
pub(crate) fn key_state(vk: u16) -> (bool, bool) {
    // SAFETY: no pointers.
    let s = unsafe { GetKeyState(i32::from(vk)) } as u16;
    (s & 0x8000 != 0, s & 0x0001 != 0)
}

/// The keyboard layout of the UI thread.
pub(crate) struct Keyboard {
    hkl: HKL,
}

impl Keyboard {
    /// The current thread's active layout (`GetKeyboardLayout(0)`).
    pub(crate) fn current() -> Self {
        // SAFETY: 0 means the calling thread.
        Self {
            hkl: unsafe { GetKeyboardLayout(0) },
        }
    }

    /// `ToUnicodeEx` with the real key state (`consume`) or with a state
    /// built from `shift` only and `wFlags` bit 2 (no state change).
    /// Returns the raw result and the UTF-16 output.
    pub(crate) fn to_unicode(
        &self,
        vk: u16,
        scancode: u16,
        consume: bool,
        shift: bool,
    ) -> (i32, Vec<u16>) {
        let mut state = [0u8; 256];
        if consume {
            // SAFETY: the buffer is exactly 256 bytes as required.
            if unsafe { GetKeyboardState(&mut state) }.is_err() {
                return (0, Vec::new());
            }
        } else if shift {
            state[0x10] = 0x80;
            state[0xA0] = 0x80;
        }
        let mut buf = [0u16; 16];
        let flags = if consume { 0 } else { 0x4 };
        // SAFETY: state is 256 bytes, buf is a writable slice whose length
        // the binding passes as cchBuff; the layout handle came from
        // GetKeyboardLayout.
        let n = unsafe {
            ToUnicodeEx(
                u32::from(vk),
                u32::from(scancode & 0xFF),
                &state,
                &mut buf,
                flags,
                Some(self.hkl),
            )
        };
        let len = n.unsigned_abs().min(buf.len() as u32) as usize;
        (n, buf[..len].to_vec())
    }

    /// `MapVirtualKeyExW(vk, MAPVK_VK_TO_CHAR)`.
    pub(crate) fn map_char(&self, vk: u16) -> u32 {
        // SAFETY: no pointers; the layout handle came from GetKeyboardLayout.
        unsafe { MapVirtualKeyExW(u32::from(vk), MAPVK_VK_TO_CHAR, Some(self.hkl)) }
    }
}

/// Opts the process into Per-Monitor v2 DPI awareness (the manifest does
/// this for the product; test binaries have no manifest). Fails harmlessly
/// when already set.
pub(crate) fn enable_per_monitor_dpi() {
    // SAFETY: a predefined pseudo-handle constant.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// `GetDpiForWindow` (0 on an invalid handle).
pub(crate) fn dpi_for_window(hwnd: HWND) -> u32 {
    // SAFETY: invalid handles return 0.
    unsafe { GetDpiForWindow(hwnd) }
}

/// Client area size in physical pixels.
pub(crate) fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut r = RECT::default();
    // SAFETY: valid out-pointer to a RECT.
    if unsafe { GetClientRect(hwnd, &mut r) }.is_err() {
        return (0, 0);
    }
    crate::geometry::rect_size(r.left, r.top, r.right, r.bottom)
}

/// The window size for a client area at `dpi` with the given styles.
pub(crate) fn window_size_for_client(
    width: u32,
    height: u32,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    dpi: u32,
) -> (i32, i32) {
    let c = |v: u32| i32::try_from(v).unwrap_or(i32::MAX / 2);
    let mut r = RECT {
        left: 0,
        top: 0,
        right: c(width),
        bottom: c(height),
    };
    // SAFETY: valid in/out RECT pointer.
    let _ = unsafe { AdjustWindowRectExForDpi(&mut r, style, false, ex_style, dpi) };
    (r.right - r.left, r.bottom - r.top)
}

/// The window size for a client area with the drawn caption: the resize
/// frame on the left, right and bottom only (the top frame and caption are
/// removed in `WM_NCCALCSIZE`).
pub(crate) fn window_size_for_client_drawn(width: u32, height: u32, dpi: u32) -> (i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::WS_THICKFRAME;
    let c = |v: u32| i32::try_from(v).unwrap_or(i32::MAX / 2);
    let mut r = RECT {
        left: 0,
        top: 0,
        right: c(width),
        bottom: c(height),
    };
    // SAFETY: valid in/out RECT pointer.
    let _ =
        unsafe { AdjustWindowRectExForDpi(&mut r, WS_THICKFRAME, false, WINDOW_EX_STYLE(0), dpi) };
    (r.right - r.left, r.bottom)
}

/// `SetWindowPos` without moving or activating (`x`, `y` used only when
/// `moving`). May send messages to the window.
pub(crate) fn set_window_rect(hwnd: HWND, x: i32, y: i32, w: i32, h: i32, moving: bool) {
    let mut flags: SET_WINDOW_POS_FLAGS = SWP_NOZORDER | SWP_NOACTIVATE;
    if !moving {
        flags |= SWP_NOMOVE;
    }
    // SAFETY: scalar arguments; the window belongs to this thread.
    let _ = unsafe { SetWindowPos(hwnd, None, x, y, w, h, flags) };
}

/// Reads the suggested rectangle of `WM_DPICHANGED`.
pub(crate) fn dpi_changed_rect(lparam: LPARAM) -> RECT {
    // SAFETY: for WM_DPICHANGED, lParam points to a RECT with the
    // suggested window rectangle, valid during the message (Microsoft
    // Learn, WM_DPICHANGED). Only called from that message's handler.
    unsafe { *(lparam.0 as *const RECT) }
}

/// Whether the window is maximised.
pub(crate) fn is_zoomed(hwnd: HWND) -> bool {
    // SAFETY: scalar argument.
    unsafe { IsZoomed(hwnd) }.as_bool()
}

/// `ShowWindow(SW_SHOW)`. Sends messages to the window.
pub(crate) fn show(hwnd: HWND) {
    // SAFETY: scalar arguments.
    let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
}

/// `DestroyWindow`. Sends `WM_DESTROY` and `WM_NCDESTROY` to the window.
pub(crate) fn destroy(hwnd: HWND) {
    // SAFETY: scalar argument; destroying an already destroyed window
    // fails without effect.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// `SetWindowTextW`.
pub(crate) fn set_title(hwnd: HWND, title: &str) {
    let w = wide(title);
    // SAFETY: NUL-terminated buffer alive for the call.
    let _ = unsafe { SetWindowTextW(hwnd, PCWSTR(w.as_ptr())) };
}

/// Marks the client area for repainting (`WM_PAINT` later).
pub(crate) fn invalidate(hwnd: HWND) {
    // SAFETY: null rect means the whole client area.
    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
}

/// Validates the client area so `WM_PAINT` stops (drawing goes through
/// DirectComposition, not GDI).
pub(crate) fn validate(hwnd: HWND) {
    // SAFETY: null rect means the whole client area.
    let _ = unsafe { ValidateRect(Some(hwnd), None) };
}

/// `SetTimer` with an id (replaces a timer with the same id).
pub(crate) fn set_timer(hwnd: HWND, id: usize, ms: u32) {
    // SAFETY: no callback; WM_TIMER goes to the window.
    let _ = unsafe { SetTimer(Some(hwnd), id, ms.max(1), None) };
}

/// `KillTimer`.
pub(crate) fn kill_timer(hwnd: HWND, id: usize) {
    // SAFETY: scalar arguments.
    let _ = unsafe { KillTimer(Some(hwnd), id) };
}

/// Captures the mouse to the window (drag outside keeps reporting).
pub(crate) fn capture(hwnd: HWND) {
    // SAFETY: scalar argument.
    let _ = unsafe { SetCapture(hwnd) };
}

/// Releases the mouse capture.
pub(crate) fn release_capture() {
    // SAFETY: no arguments.
    let _ = unsafe { ReleaseCapture() };
}

/// Requests `WM_MOUSELEAVE`.
pub(crate) fn track_leave(hwnd: HWND) -> bool {
    let mut t = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    // SAFETY: valid, initialised TRACKMOUSEEVENT.
    unsafe { TrackMouseEvent(&mut t) }.is_ok()
}

/// Screen to client coordinates.
pub(crate) fn screen_to_client(hwnd: HWND, x: i32, y: i32) -> (i32, i32) {
    let mut p = POINT { x, y };
    // SAFETY: valid in/out POINT.
    let _ = unsafe { ScreenToClient(hwnd, &mut p) };
    (p.x, p.y)
}

/// Double-click time (ms) and rectangle (pixels at `dpi`).
pub(crate) fn double_click(dpi: u32) -> (u32, (i32, i32)) {
    // SAFETY: no pointers.
    unsafe {
        (
            GetDoubleClickTime(),
            (
                GetSystemMetricsForDpi(SM_CXDOUBLECLK, dpi),
                GetSystemMetricsForDpi(SM_CYDOUBLECLK, dpi),
            ),
        )
    }
}

/// `SetCursor` with the system cursor for a shape (`None` hides the
/// pointer). Each `IDC_*` is loaded on demand: system cursors are shared
/// and need no release (Microsoft Learn, "LoadCursorW").
pub(crate) fn set_cursor(c: Option<crabitty_core::Win32Cursor>) {
    use crabitty_core::Win32Cursor as C;
    use windows::Win32::UI::WindowsAndMessaging::{
        IDC_APPSTARTING, IDC_CROSS, IDC_HELP, IDC_NO, IDC_SIZEALL, IDC_SIZENS, IDC_SIZEWE, IDC_WAIT,
    };
    let Some(c) = c else {
        // SAFETY: a null cursor hides the pointer over the window.
        unsafe { SetCursor(None) };
        return;
    };
    let id = match c {
        C::Arrow => IDC_ARROW,
        C::IBeam => IDC_IBEAM,
        C::Hand => IDC_HAND,
        C::Cross => IDC_CROSS,
        C::SizeAll => IDC_SIZEALL,
        C::No => IDC_NO,
        C::Wait => IDC_WAIT,
        C::AppStarting => IDC_APPSTARTING,
        C::Help => IDC_HELP,
        C::SizeWe => IDC_SIZEWE,
        C::SizeNs => IDC_SIZENS,
    };
    // SAFETY: predefined system cursor ids with a null instance; the
    // shared cursor handle needs no release.
    let h: Option<HCURSOR> = unsafe { LoadCursorW(None, id) }.ok();
    // SAFETY: a valid shared cursor handle or none.
    unsafe { SetCursor(h) };
}

/// Requests `WM_NCMOUSELEAVE` (`TME_NONCLIENT | TME_LEAVE`) for the drawn
/// caption buttons' hover state.
pub(crate) fn track_leave_nc(hwnd: HWND) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::TME_NONCLIENT;
    let mut t = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE | TME_NONCLIENT,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    // SAFETY: valid, initialised TRACKMOUSEEVENT.
    unsafe { TrackMouseEvent(&mut t) }.is_ok()
}

/// Flashes the taskbar button until the window is focused (bell while
/// unfocused).
pub(crate) fn flash(hwnd: HWND) {
    let f = FLASHWINFO {
        cbSize: size_of::<FLASHWINFO>() as u32,
        hwnd,
        dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
        uCount: 0,
        dwTimeout: 0,
    };
    // SAFETY: valid, initialised FLASHWINFO.
    let _ = unsafe { FlashWindowEx(&f) };
}

fn dwm_set<T>(
    hwnd: HWND,
    attr: windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE,
    value: &T,
) -> bool {
    // SAFETY: `value` points to a live value of the size passed; DWM
    // rejects attributes it does not know (older builds) with an error.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            attr,
            std::ptr::from_ref(value).cast::<c_void>(),
            size_of::<T>() as u32,
        )
    }
    .is_ok()
}

/// Title bar colours: dark mode (`DWMWA_USE_IMMERSIVE_DARK_MODE`, build
/// 22000 documented, 19041+ in practice), caption and caption text colours
/// (`COLORREF`s, build 22000+). Returns which attributes were accepted.
pub(crate) fn dwm_title_colors(hwnd: HWND, dark: bool, caption: u32, text: u32) -> [bool; 3] {
    [
        dwm_set(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &BOOL::from(dark)),
        dwm_set(hwnd, DWMWA_CAPTION_COLOR, &caption),
        dwm_set(hwnd, DWMWA_TEXT_COLOR, &text),
    ]
}

/// `OpenClipboard` with the bounded retry of [`crate::clipboard::retry`]
/// (another process may hold the clipboard for a moment). The caller must
/// call `CloseClipboard` after a success.
fn open_clipboard(hwnd: HWND) -> bool {
    crate::clipboard::retry(
        crate::clipboard::OPEN_ATTEMPTS,
        || std::thread::sleep(crate::clipboard::OPEN_PAUSE),
        // SAFETY: OpenClipboard associates the clipboard with our live
        // window; on success the caller closes it.
        || unsafe { OpenClipboard(Some(hwnd)) }.ok(),
    )
    .is_some()
}

/// Puts NUL-terminated UTF-16 text on the clipboard.
pub(crate) fn clipboard_set(hwnd: HWND, text: &[u16]) -> bool {
    if text.last() != Some(&0) {
        return false;
    }
    // Closed on every path below.
    if !open_clipboard(hwnd) {
        return false;
    }
    let ok = (|| {
        // SAFETY: the clipboard is open.
        unsafe { EmptyClipboard() }.ok()?;
        let bytes = std::mem::size_of_val(text);
        // SAFETY: a movable global block of `bytes` bytes.
        let mem: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) }.ok()?;
        // SAFETY: `mem` is a live global block; GlobalLock returns null on
        // failure.
        let dst = unsafe { GlobalLock(mem) }.cast::<u16>();
        if dst.is_null() {
            // SAFETY: we own `mem` and nobody else references it.
            let _ = unsafe { GlobalFree(Some(mem)) };
            return None;
        }
        // SAFETY: `dst` points to at least `bytes` writable bytes (the
        // block size), `text` is `bytes` long, and they do not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(text.as_ptr(), dst, text.len());
            let _ = GlobalUnlock(mem);
        }
        // SAFETY: on success the system owns `mem` (Microsoft Learn,
        // SetClipboardData); on failure we still own it and free it.
        match unsafe { SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(mem.0))) } {
            Ok(_) => Some(()),
            Err(_) => {
                // SAFETY: still ours after a failed SetClipboardData.
                let _ = unsafe { GlobalFree(Some(mem)) };
                None
            }
        }
    })()
    .is_some();
    // SAFETY: we opened it above.
    let _ = unsafe { CloseClipboard() };
    ok
}

/// Reads `CF_UNICODETEXT` (without the terminator search, done by the
/// caller); `None` if the clipboard holds no text or is busy.
pub(crate) fn clipboard_get(hwnd: HWND) -> Option<Vec<u16>> {
    // SAFETY: scalar argument.
    unsafe { IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT.0)) }.ok()?;
    // Closed on every path below.
    if !open_clipboard(hwnd) {
        return None;
    }
    let out = (|| {
        // SAFETY: the clipboard is open; the handle stays owned by the
        // clipboard and is valid until CloseClipboard.
        let h = unsafe { GetClipboardData(u32::from(CF_UNICODETEXT.0)) }.ok()?;
        let mem = HGLOBAL(h.0);
        // SAFETY: a clipboard text handle is a global memory block.
        let size = unsafe { GlobalSize(mem) };
        // SAFETY: as above; null on failure.
        let src = unsafe { GlobalLock(mem) }.cast::<u16>();
        if src.is_null() {
            return None;
        }
        // SAFETY: the block is `size` bytes long and locked; we copy
        // `size / 2` whole units and unlock before returning.
        let v = unsafe { std::slice::from_raw_parts(src, size / 2) }.to_vec();
        // SAFETY: locked above.
        let _ = unsafe { GlobalUnlock(mem) };
        Some(v)
    })();
    // SAFETY: opened above.
    let _ = unsafe { CloseClipboard() };
    out
}

/// One of the composition strings or attributes of the window's input
/// context (`GCS_*`), as bytes; the cursor position for `GCS_CURSORPOS`
/// comes back as the return value and is reported in `Err`.
fn ime_get(hwnd: HWND, index: u32) -> Result<Vec<u8>, i32> {
    // SAFETY: the window belongs to this thread; the context is released
    // below.
    let himc = unsafe { ImmGetContext(hwnd) };
    if himc.is_invalid() {
        return Ok(Vec::new());
    }
    let kind = IME_COMPOSITION_STRING(index);
    // SAFETY: a null buffer with length 0 queries the size in bytes.
    let n = unsafe { ImmGetCompositionStringW(himc, kind, None, 0) };
    let out = if index == crate::ime::GCS_CURSORPOS {
        Err(n)
    } else if n <= 0 {
        Ok(Vec::new())
    } else {
        let mut buf = vec![0u8; n as usize];
        // SAFETY: `buf` has exactly the queried length in bytes.
        let got = unsafe {
            ImmGetCompositionStringW(himc, kind, Some(buf.as_mut_ptr().cast()), buf.len() as u32)
        };
        buf.truncate(got.max(0) as usize);
        Ok(buf)
    };
    // SAFETY: obtained from ImmGetContext for this window.
    let _ = unsafe { ImmReleaseContext(hwnd, himc) };
    out
}

/// A composition string (`GCS_COMPSTR`, `GCS_RESULTSTR`) as UTF-16 units.
pub(crate) fn ime_string(hwnd: HWND, index: u32) -> Vec<u16> {
    crate::ime::units_from_bytes(&ime_get(hwnd, index).unwrap_or_default())
}

/// The composition attributes (`GCS_COMPATTR`), one byte per unit.
pub(crate) fn ime_attrs(hwnd: HWND) -> Vec<u8> {
    ime_get(hwnd, crate::ime::GCS_COMPATTR).unwrap_or_default()
}

/// The composition caret (`GCS_CURSORPOS`) as a UTF-16 index.
pub(crate) fn ime_caret(hwnd: HWND) -> Option<usize> {
    match ime_get(hwnd, crate::ime::GCS_CURSORPOS) {
        Err(n) => usize::try_from(n).ok(),
        Ok(_) => None,
    }
}

/// Places the composition window at the cell's top-left and the candidate
/// window next to it, excluding the cell (`rect` = left, top, right,
/// bottom in client pixels).
pub(crate) fn ime_place(hwnd: HWND, rect: [i32; 4]) {
    // SAFETY: as in `ime_get`.
    let himc = unsafe { ImmGetContext(hwnd) };
    if himc.is_invalid() {
        return;
    }
    let [l, t, r, b] = rect;
    let comp = COMPOSITIONFORM {
        dwStyle: CFS_POINT,
        ptCurrentPos: POINT { x: l, y: t },
        rcArea: RECT::default(),
    };
    let cand = CANDIDATEFORM {
        dwIndex: 0,
        dwStyle: CFS_EXCLUDE,
        ptCurrentPos: POINT { x: l, y: b },
        rcArea: RECT {
            left: l,
            top: t,
            right: r,
            bottom: b,
        },
    };
    // SAFETY: valid, initialised structures; the context is released below.
    unsafe {
        let _ = ImmSetCompositionWindow(himc, &comp);
        let _ = ImmSetCandidateWindow(himc, &cand);
        let _ = ImmReleaseContext(hwnd, himc);
    }
}

/// `DefWindowProcW`, for handlers that alter parameters before default
/// processing (`WM_IME_SETCONTEXT`).
pub(crate) fn def_window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: default processing for a live window of this thread.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// A modal error message (startup failures; there is no console in a
/// release build).
pub(crate) fn error_box(title: &str, text: &str) {
    let (t, x) = (wide(title), wide(text));
    // SAFETY: NUL-terminated buffers alive for the call.
    let _ = unsafe {
        MessageBoxW(
            None,
            PCWSTR(x.as_ptr()),
            PCWSTR(t.as_ptr()),
            MB_OK | MB_ICONERROR,
        )
    };
}

/// The DirectComposition device, target and visual for a window (ADR 0110:
/// the wgpu swapchain is created for composition on this visual, which
/// supports per-pixel alpha). Mirrors what wgpu-hal 30.0.2 does for its
/// own `DxgiFromVisual` mode (`dx12/dcomp.rs`): `DCompositionCreateDevice2`
/// without a rendering device, `CreateTargetForHwnd(hwnd, false)`,
/// `CreateVisual`, `SetRoot`. wgpu calls `SetContent` with the swapchain
/// when the surface is configured but does **not** commit for a
/// caller-supplied visual (wgpu-hal 30.0.2 `dx12/mod.rs`,
/// `SurfaceTarget::Visual`), so the shell calls [`Composition::commit`]
/// after creating the backend.
#[derive(Debug)]
pub(crate) struct Composition {
    // Field order is drop order: visual, then target, then device.
    visual: IDCompositionVisual,
    _target: IDCompositionTarget,
    device: IDCompositionDevice,
}

impl Composition {
    /// Creates the composition tree for `hwnd` (created with
    /// `WS_EX_NOREDIRECTIONBITMAP`).
    pub(crate) fn new(hwnd: HWND) -> windows::core::Result<Self> {
        // SAFETY: a null rendering device is allowed (Microsoft Learn,
        // DCompositionCreateDevice2: "can be NULL"; wgpu-hal does the same).
        let device: IDCompositionDevice = unsafe { DCompositionCreateDevice2(None) }?;
        // SAFETY: `hwnd` is a live top-level window of this thread.
        let target = unsafe { device.CreateTargetForHwnd(hwnd, false) }?;
        // SAFETY: COM calls on interfaces we own.
        let visual = unsafe { device.CreateVisual() }?;
        // SAFETY: as above.
        unsafe { target.SetRoot(&visual) }?;
        Ok(Self {
            visual,
            _target: target,
            device,
        })
    }

    /// The visual as the raw pointer wgpu's `CompositionVisual` takes. It
    /// stays valid while `self` lives; wgpu adds its own reference.
    pub(crate) fn visual_ptr(&self) -> Option<NonNull<c_void>> {
        NonNull::new(self.visual.as_raw())
    }

    /// Commits pending composition changes (the swapchain set as content).
    pub(crate) fn commit(&self) -> windows::core::Result<()> {
        // SAFETY: COM call on a live device.
        unsafe { self.device.Commit() }
    }
}

/// Connects standard output and error to the console of the parent
/// process (a release build uses the GUI subsystem and starts without a
/// console; spec 10.2). Handles that are already valid (redirected to a
/// file or pipe, or a console-subsystem build) are kept. Returns false if
/// there is no parent console.
pub(crate) fn attach_parent_console() -> bool {
    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE,
        STD_OUTPUT_HANDLE, SetStdHandle,
    };
    let valid = |id: STD_HANDLE| {
        // SAFETY: no pointers; returns the process's current handle.
        unsafe { GetStdHandle(id) }.is_ok_and(|h| !h.is_invalid() && !h.0.is_null())
    };
    if valid(STD_OUTPUT_HANDLE) && valid(STD_ERROR_HANDLE) {
        return true;
    }
    // SAFETY: no pointers; fails if there is no parent console or we
    // already have one.
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_err() {
        return false;
    }
    let name = wide("CONOUT$");
    // SAFETY: NUL-terminated name alive for the call; the handle is kept
    // for the process lifetime as a standard handle.
    let Ok(conout) = (unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }) else {
        return false;
    };
    for id in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        if !valid(id) {
            // SAFETY: a live console handle owned by the process. Rust's
            // standard streams look the handle up on every write.
            let _ = unsafe { SetStdHandle(id, conout) };
        }
    }
    true
}
