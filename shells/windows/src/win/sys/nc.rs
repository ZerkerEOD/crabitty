//! Non-client area, DWM attributes and window commands for the drawn
//! caption (daily-driver spec 4.5, 16). Logic is in `crate::caption` and
//! `crate::appearance`; these are the calls.

use std::ffi::c_void;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWINDOWATTRIBUTE, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetSystemMetricsForDpi;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, DefWindowProcW, EnableMenuItem, GWL_STYLE, GetSystemMenu, GetWindowLongPtrW,
    GetWindowPlacement, HWND_TOP, IsIconic, IsZoomed, MF_BYCOMMAND, MF_ENABLED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, MINMAXINFO, NCCALCSIZE_PARAMS, PostMessageW, SC_CLOSE, SC_MAXIMIZE,
    SC_MINIMIZE, SC_MOVE, SC_RESTORE, SC_SIZE, SM_CXPADDEDBORDER, SM_CYFRAME, SW_MAXIMIZE,
    SW_MINIMIZE, SW_RESTORE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
    SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, ShowWindow,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, WINDOWPLACEMENT, WM_SYSCOMMAND,
    WS_OVERLAPPEDWINDOW,
};
use windows::core::PCWSTR;

/// Frame thickness at `dpi` (`SM_CYFRAME + SM_CXPADDEDBORDER`, spec 4.5).
pub(crate) fn frame_thickness(dpi: u32) -> i32 {
    // SAFETY: no pointers.
    unsafe {
        GetSystemMetricsForDpi(SM_CYFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    }
}

/// `WM_NCCALCSIZE` with `wParam` TRUE: `DefWindowProc` computes the
/// standard client rectangle (keeping the left, right and bottom resize
/// borders), then the top is replaced by `top(original window top)`.
/// Full screen (`top` is `None`) keeps the whole window as client.
pub(crate) fn nccalcsize(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    top: Option<&dyn Fn(i32) -> i32>,
) -> LRESULT {
    // SAFETY: for WM_NCCALCSIZE with wParam TRUE, lParam points to an
    // NCCALCSIZE_PARAMS valid for the duration of the message (Microsoft
    // Learn, "WM_NCCALCSIZE"); only called from that handler.
    let params = unsafe { &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS) };
    let original = params.rgrc[0];
    let Some(top) = top else {
        return LRESULT(0);
    };
    // SAFETY: default processing of the same message with the same
    // parameters; it writes the client rectangle into rgrc[0].
    let r = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    // SAFETY: as above; DefWindowProc returned, the structure is ours.
    let params = unsafe { &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS) };
    params.rgrc[0].top = top(original.top);
    r
}

/// Writes the minimum track size into `WM_GETMINMAXINFO`'s structure.
pub(crate) fn set_min_track(lparam: LPARAM, w: i32, h: i32) {
    // SAFETY: for WM_GETMINMAXINFO lParam points to a MINMAXINFO valid
    // during the message; only called from that handler.
    let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
    mmi.ptMinTrackSize = POINT { x: w, y: h };
}

/// `DwmExtendFrameIntoClientArea` with `[left, right, top, bottom]`.
pub(crate) fn extend_frame(hwnd: HWND, m: [i32; 4]) -> bool {
    let margins = MARGINS {
        cxLeftWidth: m[0],
        cxRightWidth: m[1],
        cyTopHeight: m[2],
        cyBottomHeight: m[3],
    };
    // SAFETY: valid MARGINS for a live window of this thread.
    unsafe { DwmExtendFrameIntoClientArea(hwnd, &margins) }.is_ok()
}

/// `DWMWA_SYSTEMBACKDROP_TYPE` (38, build 22621+). False when DWM rejects
/// it (older builds).
pub(crate) fn set_backdrop(hwnd: HWND, value: u32) -> bool {
    let v = value as i32;
    // SAFETY: a live i32 of the size passed.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(38),
            std::ptr::from_ref(&v).cast::<c_void>(),
            size_of::<i32>() as u32,
        )
    }
    .is_ok()
}

/// Recomputes the non-client area (`SWP_FRAMECHANGED`). Sends messages.
pub(crate) fn frame_changed(hwnd: HWND) {
    // SAFETY: scalar arguments; the window belongs to this thread.
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
}

/// Minimise. Sends messages.
pub(crate) fn minimize(hwnd: HWND) {
    // SAFETY: scalar arguments.
    let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
}

/// Maximise or restore. Sends messages.
pub(crate) fn toggle_maximize(hwnd: HWND) {
    // SAFETY: scalar arguments.
    unsafe {
        let cmd = if IsZoomed(hwnd).as_bool() {
            SW_RESTORE
        } else {
            SW_MAXIMIZE
        };
        let _ = ShowWindow(hwnd, cmd);
    }
}

/// The placement and style saved when entering full screen.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Windowed {
    placement: WINDOWPLACEMENT,
    style: isize,
}

/// Enters full screen: removes the overlapped-window styles and covers the
/// monitor. Returns what [`leave_fullscreen`] restores. Sends messages.
pub(crate) fn enter_fullscreen(hwnd: HWND) -> Option<Windowed> {
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: valid out-structures with their size fields set; the window
    // belongs to this thread.
    unsafe {
        GetWindowPlacement(hwnd, &mut placement).ok()?;
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return None;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        SetWindowLongPtrW(hwnd, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW.0 as isize));
        let r = mi.rcMonitor;
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
        );
        Some(Windowed { placement, style })
    }
}

/// Leaves full screen. Sends messages.
pub(crate) fn leave_fullscreen(hwnd: HWND, w: Windowed) {
    // SAFETY: restores values read from this window by `enter_fullscreen`.
    unsafe {
        SetWindowLongPtrW(hwnd, GWL_STYLE, w.style);
        let _ = SetWindowPlacement(hwnd, &w.placement);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
        );
    }
}

/// Client point to screen.
pub(crate) fn client_to_screen(hwnd: HWND, x: i32, y: i32) -> (i32, i32) {
    let mut p = POINT { x, y };
    // SAFETY: valid in/out POINT.
    let _ = unsafe { ClientToScreen(hwnd, &mut p) };
    (p.x, p.y)
}

/// Appends a separator and the entry `text` with command `id` to the
/// window's system menu (Microsoft Learn, "GetSystemMenu" with `bRevert`
/// FALSE returns the copy the window owns; "AppendMenuW"). Choosing it
/// sends `WM_SYSCOMMAND` with `id` (Alt+Space, the caption's secondary
/// click and [`window_menu`] alike). Call once per window.
pub(crate) fn append_system_menu_item(hwnd: HWND, id: usize, text: &str) -> bool {
    let text = super::wide(text);
    // SAFETY: the system menu of a live window of this thread, owned by
    // the window; `text` is NUL-terminated and outlives the calls
    // (AppendMenuW copies the string).
    unsafe {
        let menu = GetSystemMenu(hwnd, false);
        if menu.is_invalid() {
            return false;
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()).is_ok()
            && AppendMenuW(menu, MF_STRING, id, PCWSTR(text.as_ptr())).is_ok()
    }
}

/// Shows the system window menu at a client point (the strip's secondary
/// click, `Host::show_window_menu`) and runs the chosen command with
/// `WM_SYSCOMMAND`. The item states are set first as Windows does for its
/// own caption (restore only when maximised or minimised; move, size and
/// maximise not when maximised). Runs a modal loop: no borrow may be held.
pub(crate) fn window_menu(hwnd: HWND, x: i32, y: i32) {
    let (sx, sy) = client_to_screen(hwnd, x, y);
    // SAFETY: the system menu of a live window of this thread; the menu
    // handle is owned by the window. TrackPopupMenuEx runs a modal loop.
    unsafe {
        let menu = GetSystemMenu(hwnd, false);
        if menu.is_invalid() {
            return;
        }
        let zoomed = IsZoomed(hwnd).as_bool();
        let iconic = IsIconic(hwnd).as_bool();
        let flag = |on: bool| if on { MF_ENABLED } else { MF_GRAYED };
        for (cmd, on) in [
            (SC_RESTORE, zoomed || iconic),
            (SC_MOVE, !zoomed),
            (SC_SIZE, !zoomed && !iconic),
            (SC_MINIMIZE, !iconic),
            (SC_MAXIMIZE, !zoomed),
            (SC_CLOSE, true),
        ] {
            let _ = EnableMenuItem(menu, cmd, MF_BYCOMMAND | flag(on));
        }
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
            sx,
            sy,
            hwnd,
            None,
        );
        if cmd.0 != 0 {
            let _ = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(cmd.0 as usize), LPARAM(0));
        }
    }
}
