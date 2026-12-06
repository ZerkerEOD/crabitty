//! Win32 calls that only the tests make: a ComCtl32 version 6 activation
//! context (the test binary has no manifest, so `TaskDialogIndirect` is
//! found only inside one), a watchdog for a modal dialog nobody answers,
//! pumping this thread's messages, and reading controls back.

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::System::ApplicationInstallationAndServicing::{
    ACTCTXW, ActivateActCtx, CreateActCtxW, DeactivateActCtx, ReleaseActCtx,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EnumThreadWindows, GetClassNameW, GetWindowThreadProcessId, MSG, PM_REMOVE,
    PeekMessageW, PostMessageW, SendMessageW, TranslateMessage, WM_CLOSE, WM_COMMAND,
};
use windows::core::{BOOL, PCWSTR};

use super::wide;

/// The manifest of the activation context: the common controls of
/// version 6, as the release executable's own manifest asks for them.
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
</assembly>
"#;

/// An activated ComCtl32 6 context on this thread (`CreateActCtxW`,
/// `ActivateActCtx`; Microsoft Learn, "Activation Contexts"): while it
/// is active, `LoadLibraryW("comctl32.dll")` gives version 6, which has
/// `TaskDialogIndirect`. Deactivated and released on drop, on the thread
/// that activated it.
pub(crate) struct ComCtl6 {
    handle: HANDLE,
    cookie: usize,
}

impl ComCtl6 {
    /// Writes the manifest into `dir` and activates a context from it.
    pub(crate) fn activate(dir: &Path) -> Result<Self, String> {
        let path = dir.join("comctl6.manifest");
        std::fs::write(&path, MANIFEST).map_err(|e| format!("manifest not written: {e}"))?;
        let source = wide(&path.to_string_lossy());
        let ctx = ACTCTXW {
            cbSize: size_of::<ACTCTXW>() as u32,
            lpSource: PCWSTR(source.as_ptr()),
            ..Default::default()
        };
        // SAFETY: `ctx` has its size set and points to a NUL-terminated
        // path alive for the call; the handle is released in Drop.
        let handle = unsafe { CreateActCtxW(&ctx) }.map_err(|e| format!("CreateActCtxW: {e}"))?;
        let mut cookie = 0usize;
        // SAFETY: a context made above; the cookie is a valid out-pointer.
        if let Err(e) = unsafe { ActivateActCtx(Some(handle), &mut cookie) } {
            // SAFETY: the handle made above, released once.
            unsafe { ReleaseActCtx(handle) };
            return Err(format!("ActivateActCtx: {e}"));
        }
        Ok(Self { handle, cookie })
    }
}

impl Drop for ComCtl6 {
    fn drop(&mut self) {
        // SAFETY: the cookie and handle of the activation above, on the
        // same thread (the struct is not Send: it holds a HANDLE).
        unsafe {
            let _ = DeactivateActCtx(0, self.cookie);
            ReleaseActCtx(self.handle);
        }
    }
}

/// Ends a test whose modal dialog nobody answered: after `limit` it says
/// so and posts `WM_CLOSE` to every dialog (`#32770`) of the thread that
/// owns `owner`; when that does not end it within five seconds more, it
/// ends the process with exit code 3 (the log holds what was said so
/// far). Dropping it in time stops it.
pub(crate) struct Watchdog {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

unsafe extern "system" fn close_dialog(h: HWND, _l: LPARAM) -> BOOL {
    let mut buf = [0u16; 16];
    // SAFETY: the buffer's length is passed.
    let n = unsafe { GetClassNameW(h, &mut buf) }.max(0) as usize;
    if String::from_utf16_lossy(&buf[..n.min(buf.len())]) == "#32770" {
        // SAFETY: posting to a window of this process with scalar
        // parameters; a stale handle fails without harm.
        let _ = unsafe { PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
    BOOL(1)
}

impl Watchdog {
    /// Starts watching `what` for `limit`.
    pub(crate) fn start(what: &str, owner: HWND, limit: Duration) -> Self {
        // SAFETY: a window handle; no memory is passed (the process id is
        // not asked for).
        let thread_id = unsafe { GetWindowThreadProcessId(owner, None) };
        let (tx, rx) = mpsc::channel::<()>();
        let what = what.to_owned();
        let thread = std::thread::spawn(move || {
            if !matches!(rx.recv_timeout(limit), Err(mpsc::RecvTimeoutError::Timeout)) {
                return;
            }
            eprintln!(
                "OBSERVED: TIMEOUT {what}: nothing answered within {} s; closing the \
                 dialogs of the test's thread",
                limit.as_secs()
            );
            // SAFETY: the callback only posts messages; the thread id
            // came from a window of this process.
            let _ = unsafe { EnumThreadWindows(thread_id, Some(close_dialog), LPARAM(0)) };
            if matches!(
                rx.recv_timeout(Duration::from_secs(5)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                eprintln!("OBSERVED: TIMEOUT {what}: the dialog did not close; ending the run");
                std::process::exit(3);
            }
        });
        Self {
            stop: Some(tx),
            thread: Some(thread),
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Dispatches this thread's messages for `time` (posted rebuilds, timers).
pub(crate) fn pump(time: Duration) {
    let end = Instant::now() + time;
    let mut msg = MSG::default();
    while Instant::now() < end {
        // SAFETY: a valid out-buffer; messages of this thread only.
        let got = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool();
        if got {
            // SAFETY: `msg` was filled by PeekMessageW.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Sends `WM_COMMAND` with `id` and notification `code` from control
/// `ctl` to `hwnd`, as the control itself does.
pub(crate) fn command(hwnd: HWND, id: u16, code: u16, ctl: HWND) {
    let w = usize::from(id) | (usize::from(code) << 16);
    // SAFETY: a window of this thread; scalar parameters.
    unsafe {
        SendMessageW(
            hwnd,
            WM_COMMAND,
            Some(WPARAM(w)),
            Some(LPARAM(ctl.0 as isize)),
        );
    }
}

/// Sends a message with scalar parameters to a window of this thread.
pub(crate) fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    // SAFETY: a window of this thread; scalar parameters.
    unsafe { SendMessageW(hwnd, msg, Some(WPARAM(w)), Some(LPARAM(l))) }.0
}

/// A list box's entries (`LB_GETCOUNT`, `LB_GETTEXTLEN`, `LB_GETTEXT`).
pub(crate) fn list_items(list: HWND) -> Vec<String> {
    use windows::Win32::UI::WindowsAndMessaging::{LB_GETCOUNT, LB_GETTEXT, LB_GETTEXTLEN};
    let n = send(list, LB_GETCOUNT, 0, 0).max(0) as usize;
    (0..n)
        .map(|i| {
            let len = send(list, LB_GETTEXTLEN, i, 0).max(0) as usize;
            let mut buf = vec![0u16; len + 1];
            // SAFETY: the buffer has room for the entry and its
            // terminator (LB_GETTEXTLEN), alive for the synchronous call.
            let got = unsafe {
                SendMessageW(
                    list,
                    LB_GETTEXT,
                    Some(WPARAM(i)),
                    Some(LPARAM(buf.as_mut_ptr() as isize)),
                )
            }
            .0
            .max(0) as usize;
            String::from_utf16_lossy(&buf[..got.min(len)])
        })
        .collect()
}

/// A child of `parent` by its control id (`GetDlgItem`).
pub(crate) fn child_by_id(parent: HWND, id: u16) -> Option<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::GetDlgItem;
    // SAFETY: GetDlgItem validates the handle and the id.
    unsafe { GetDlgItem(Some(parent), i32::from(id)) }.ok()
}

/// Sets this thread's keyboard state: the keys in `down` held, every
/// other key up (`SetKeyboardState`; `GetKeyState` then reads it).
pub(crate) fn hold_keys(down: &[u16]) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::SetKeyboardState;
    let mut state = [0u8; 256];
    for k in down {
        state[usize::from(*k) & 0xFF] = 0x80;
    }
    // SAFETY: a 256-byte state array, read by the call.
    unsafe { SetKeyboardState(&state) }.is_ok()
}
