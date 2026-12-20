//! Monitors, a window's frame and state, the strip's tooltip and the offer
//! bar's popup: the calls behind plugins' window calls, the monitor and the
//! place a window reports, layouts, restored windows and the offer bar
//! (`win::place`, `win::plugin_windows`, `win::layouts`, `win::restore`,
//! `win::offer`).
//! Decisions are in `crate::plugin_place`; these are the calls.
//!
//! Coordinates are physical pixels of the virtual screen: the process is
//! Per-Monitor v2 aware (`enable_per_monitor_dpi`), so `GetWindowRect`,
//! `GetMonitorInfoW` and `SetWindowPos` all speak them (Microsoft Learn,
//! "High DPI Desktop Application Development on Windows").

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MONITORINFOEXW, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::UI::Controls::{
    TOOLTIPS_CLASSW, TTF_ABSOLUTE, TTF_TRACK, TTM_ADDTOOLW, TTM_SETMAXTIPWIDTH, TTM_TRACKACTIVATE,
    TTM_TRACKPOSITION, TTM_UPDATETIPTEXTW, TTS_ALWAYSTIP, TTS_NOPREFIX, TTTOOLINFOW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DestroyWindow, GetWindowRect, HWND_TOPMOST, IsIconic,
    LWA_ALPHA, MONITORINFOF_PRIMARY, SW_HIDE, SW_MAXIMIZE, SW_RESTORE, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageW, SetLayeredWindowAttributes, SetWindowPos,
    ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use crate::plugin_place::{self, Frame};

/// One monitor as the shell names and measures it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Monitor {
    /// Its name (`crate::plugin_place::monitor_name`).
    pub name: String,
    /// The whole monitor (read by the desktop tests and the trace).
    #[allow(dead_code)]
    pub full: Frame,
    /// Its work area (without the taskbar and docked bars).
    pub work: Frame,
    /// Its effective DPI (read by the desktop tests and the trace).
    #[allow(dead_code)]
    pub dpi: u32,
    /// The primary monitor.
    pub primary: bool,
    handle: isize,
}

fn frame(r: RECT) -> Frame {
    [r.left, r.top, r.right - r.left, r.bottom - r.top]
}

fn read_monitor(handle: HMONITOR, index: usize) -> Option<Monitor> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: a MONITORINFOEXW with cbSize set to its own size, which
    // GetMonitorInfoW accepts through its MONITORINFO pointer (Microsoft
    // Learn, "GetMonitorInfoW"); the handle came from the system.
    let ok =
        unsafe { GetMonitorInfoW(handle, std::ptr::from_mut(&mut info).cast::<MONITORINFO>()) }
            .as_bool();
    if !ok {
        return None;
    }
    let end = info
        .szDevice
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(info.szDevice.len());
    let device = String::from_utf16_lossy(&info.szDevice[..end]);
    let (mut dx, mut dy) = (96u32, 96u32);
    // SAFETY: valid out-pointers; a failure leaves 96.
    let _ = unsafe { GetDpiForMonitor(handle, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) };
    Some(Monitor {
        name: plugin_place::monitor_name(&device, index),
        full: frame(info.monitorInfo.rcMonitor),
        work: frame(info.monitorInfo.rcWork),
        dpi: dx.max(1),
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        handle: handle.0 as isize,
    })
}

unsafe extern "system" fn collect(
    monitor: HMONITOR,
    _dc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    // SAFETY: `data` is the address of the Vec `monitors` passes, alive and
    // borrowed by nobody else for the whole EnumDisplayMonitors call,
    // which calls back on this thread before it returns.
    let list = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
    if list.len() < 64 {
        list.push(monitor);
    }
    true.into()
}

/// The monitors there now, in the system's order.
pub(crate) fn monitors() -> Vec<Monitor> {
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: the callback only pushes into `handles`, which outlives the
    // call (see `collect`).
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(std::ptr::from_mut(&mut handles) as isize),
        )
    };
    handles
        .into_iter()
        .enumerate()
        .filter_map(|(i, h)| read_monitor(h, i))
        .collect()
}

/// The index in `list` of the monitor `hwnd` is on (most of it).
pub(crate) fn monitor_of(hwnd: HWND, list: &[Monitor]) -> Option<usize> {
    // SAFETY: scalar arguments; a gone window gives the nearest monitor.
    let h = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    list.iter().position(|m| m.handle == h.0 as isize)
}

/// The window's frame on the screen.
pub(crate) fn window_rect(hwnd: HWND) -> Option<Frame> {
    let mut r = RECT::default();
    // SAFETY: a valid out-pointer.
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    Some(frame(r))
}

/// Moves the window's frame so that its top left corner is at `(x, y)`,
/// keeping its size; neither activates nor reorders it. Sends messages.
pub(crate) fn move_to(hwnd: HWND, x: i32, y: i32) {
    // SAFETY: scalar arguments for a window of this thread.
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
}

/// Whether the window is minimised.
pub(crate) fn is_iconic(hwnd: HWND) -> bool {
    // SAFETY: scalar argument.
    unsafe { IsIconic(hwnd) }.as_bool()
}

/// Maximises the window. Sends messages.
pub(crate) fn maximize(hwnd: HWND) {
    // SAFETY: scalar arguments.
    let _ = unsafe { ShowWindow(hwnd, SW_MAXIMIZE) };
}

/// Restores a maximised or minimised window to its normal frame. Sends
/// messages.
pub(crate) fn restore(hwnd: HWND) {
    // SAFETY: scalar arguments.
    let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
}

// ----------------------------------------------------------- offer bar

/// The offer bar's style: a popup, owned by its terminal window (an owned
/// window stays above its owner and is hidden with it; Microsoft Learn,
/// "Window Features", "Owned Windows").
pub(crate) const BAR_STYLE: WINDOW_STYLE = WS_POPUP;
/// The offer bar's extended style: never activated, so the keyboard stays
/// with the terminal, and no taskbar button.
pub(crate) const BAR_EX_STYLE: WINDOW_EX_STYLE =
    WINDOW_EX_STYLE(WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0);

/// Shows the bar at `(x, y)` on the screen, `w` by `h`, without
/// activating it. Sends messages.
pub(crate) fn show_bar(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
    // SAFETY: scalar arguments for a window of this thread.
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            w.max(1),
            h.max(1),
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    };
}

/// Hides the bar (its owner is minimised). Sends messages.
pub(crate) fn hide_bar(hwnd: HWND) {
    // SAFETY: scalar arguments.
    let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
}

// ------------------------------------------------ the tab drag's picture

/// The picture that follows the pointer while a tab is dragged: a popup
/// of its own (no owner, so it never counts as part of a terminal window).
pub(crate) const PICTURE_STYLE: WINDOW_STYLE = WS_POPUP;
/// Its extended style: layered with `WS_EX_TRANSPARENT`, so the pointer
/// goes through it to the windows below (Microsoft Learn, "Window
/// Features", "Layered Windows"); never activated, so the keyboard stays
/// where it is; no taskbar button; above every other window.
pub(crate) const PICTURE_EX_STYLE: WINDOW_EX_STYLE = WINDOW_EX_STYLE(
    WS_EX_LAYERED.0
        | WS_EX_TRANSPARENT.0
        | WS_EX_NOACTIVATE.0
        | WS_EX_TOOLWINDOW.0
        | WS_EX_TOPMOST.0,
);

/// Sets the picture's opacity, `alpha` of 255 (`SetLayeredWindowAttributes`
/// with `LWA_ALPHA`; a layered window shows nothing before it is called).
/// Returns whether the system took it.
pub(crate) fn set_opacity(hwnd: HWND, alpha: u8) -> bool {
    // SAFETY: scalar arguments for a layered window of this thread.
    unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA) }.is_ok()
}

/// Shows the picture at `(x, y)` on the screen, `w` by `h`, above every
/// window, without activating it. Sends messages to the picture only.
pub(crate) fn show_picture(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
    // SAFETY: scalar arguments for a window of this thread.
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            w.max(1),
            h.max(1),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    };
}

/// The effective DPI of the monitor at screen point `(x, y)` (the nearest
/// one when the point is on none); 96 when the system does not say.
pub(crate) fn dpi_at(x: i32, y: i32) -> u32 {
    // SAFETY: a POINT by value; the nearest monitor is always given.
    let m = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let (mut dx, mut dy) = (96u32, 96u32);
    // SAFETY: valid out-pointers; a failure leaves 96.
    let _ = unsafe { GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) };
    dx.max(1)
}

/// The point `(x, y)` of `hwnd`'s client area on the screen.
pub(crate) fn to_screen(hwnd: HWND, x: i32, y: i32) -> (i32, i32) {
    super::nc::client_to_screen(hwnd, x, y)
}

// ------------------------------------------------------------- tooltip

/// The strip's tooltip: one tracking tool of a `tooltips_class32` window
/// owned by the terminal window (Microsoft Learn, "How to Implement
/// Tracking Tooltips"). The manifest selects ComCtl32 6, which has it.
#[derive(Debug)]
pub(crate) struct Tooltip {
    tip: HWND,
    owner: HWND,
    /// The text shown, NUL-terminated; kept alive while the tool points
    /// at it.
    text: Vec<u16>,
    shown: bool,
}

impl Tooltip {
    /// Creates the tooltip window for `owner`. `None` when the system
    /// refuses (no common controls).
    pub(crate) fn new(owner: HWND) -> Option<Self> {
        // SAFETY: a system class name; the owner is a live window of this
        // thread; the tooltip window is destroyed in Drop.
        let tip = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                TOOLTIPS_CLASSW,
                PCWSTR::null(),
                WINDOW_STYLE(WS_POPUP.0 | TTS_NOPREFIX | TTS_ALWAYSTIP),
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                Some(owner),
                None,
                None,
                None,
            )
        }
        .ok()?;
        let mut t = Self {
            tip,
            owner,
            text: vec![0],
            shown: false,
        };
        let mut info = t.info();
        // SAFETY: a TTTOOLINFOW with cbSize set, alive for the call; its
        // text points into `t.text`, which lives as long as the tool.
        unsafe {
            SendMessageW(
                tip,
                TTM_ADDTOOLW,
                None,
                Some(LPARAM(std::ptr::from_mut(&mut info) as isize)),
            );
            // Long titles wrap instead of running off the screen.
            SendMessageW(tip, TTM_SETMAXTIPWIDTH, None, Some(LPARAM(600)));
        }
        Some(t)
    }

    fn info(&mut self) -> TTTOOLINFOW {
        TTTOOLINFOW {
            cbSize: size_of::<TTTOOLINFOW>() as u32,
            uFlags: TTF_TRACK | TTF_ABSOLUTE,
            hwnd: self.owner,
            uId: 1,
            lpszText: PWSTR(self.text.as_mut_ptr()),
            ..Default::default()
        }
    }

    /// Shows `text` at screen point `(x, y)` (below the pointer), or hides
    /// the tip for `None`.
    pub(crate) fn set(&mut self, text: Option<&str>, x: i32, y: i32) {
        let Some(text) = text.filter(|t| !t.is_empty()) else {
            if self.shown {
                self.shown = false;
                let mut info = self.info();
                // SAFETY: as in `new`.
                unsafe {
                    SendMessageW(
                        self.tip,
                        TTM_TRACKACTIVATE,
                        Some(WPARAM(0)),
                        Some(LPARAM(std::ptr::from_mut(&mut info) as isize)),
                    );
                }
            }
            return;
        };
        self.text = super::wide(text);
        let mut info = self.info();
        // MAKELPARAM(x, y) of 16-bit screen coordinates.
        let at = (x.clamp(-32768, 32767) & 0xFFFF) as u32
            | (((y.clamp(-32768, 32767) & 0xFFFF) as u32) << 16);
        // SAFETY: as in `new`; the text buffer was replaced before the
        // tool was pointed at it, and lives until the next change.
        unsafe {
            SendMessageW(
                self.tip,
                TTM_UPDATETIPTEXTW,
                None,
                Some(LPARAM(std::ptr::from_mut(&mut info) as isize)),
            );
            SendMessageW(self.tip, TTM_TRACKPOSITION, None, Some(LPARAM(at as isize)));
            if !self.shown {
                SendMessageW(
                    self.tip,
                    TTM_TRACKACTIVATE,
                    Some(WPARAM(1)),
                    Some(LPARAM(std::ptr::from_mut(&mut info) as isize)),
                );
            }
        }
        self.shown = true;
    }
}

impl Drop for Tooltip {
    fn drop(&mut self) {
        // SAFETY: the tooltip window this value created; destroying a
        // window already gone with its owner fails without effect.
        let _ = unsafe { DestroyWindow(self.tip) };
    }
}

/// The pointer on the screen.
pub(crate) fn cursor() -> (i32, i32) {
    let mut p = POINT::default();
    // SAFETY: a valid out-pointer.
    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p) };
    (p.x, p.y)
}
