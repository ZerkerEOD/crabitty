//! COM, the Windows shell, the registry and the taskbar (daily-driver spec
//! 3.7, 9.5, 11.4, 14.2). Policy is in `crate::shellexec`,
//! `crate::appearance` and `crate::toast`; these are the calls.

use std::cell::RefCell;
use std::path::Path;

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::UI::Shell::{
    ILCreateFromPathW, ILFree, ITaskbarList3, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
    SHOpenFolderAndSelectItems, SetCurrentProcessExplicitAppUserModelID, ShellExecuteExW, TBPFLAG,
    TaskbarList,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, FLASHW_TIMERNOFG, FLASHW_TRAY, FLASHWINFO, FlashWindowEx,
    IsIconic, RegisterWindowMessageW, SW_RESTORE, SW_SHOWNORMAL, SetForegroundWindow, ShowWindow,
};
use windows::core::{HSTRING, PCWSTR};

use super::wide;

/// Initialises COM for the UI thread as a single-threaded apartment
/// (`ShellExecuteExW`, `SHOpenFolderAndSelectItems`, `IFileOpenDialog`
/// and `ITaskbarList3` need it; Microsoft Learn, "ShellExecuteExW":
/// `COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE`). Kept for the
/// process lifetime.
pub(crate) fn init_com() -> bool {
    // SAFETY: no pointers; S_FALSE (already initialised) is a success.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok()
}

/// `SetCurrentProcessExplicitAppUserModelID` (before any window is shown).
pub(crate) fn set_app_id(aumid: &str) -> bool {
    // SAFETY: an HSTRING-backed, NUL-terminated string alive for the call.
    unsafe { SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(aumid)) }.is_ok()
}

fn shell_execute(hwnd: Option<HWND>, verb: &str, file: &str, params: Option<&str>) -> bool {
    let (v, f) = (wide(verb), wide(file));
    let p = params.map(wide);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        hwnd: hwnd.unwrap_or_default(),
        lpVerb: PCWSTR(v.as_ptr()),
        lpFile: PCWSTR(f.as_ptr()),
        lpParameters: p.as_ref().map_or(PCWSTR::null(), |p| PCWSTR(p.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: the structure and the strings it points to outlive the call;
    // COM was initialised on this thread (`init_com`).
    unsafe { ShellExecuteExW(&mut info) }.is_ok()
}

/// Opens an approved URI with the `open` verb (`crate::shellexec::uri_allowed`
/// is checked by the caller). Runs no program of the URI's choosing: the
/// shell resolves the scheme's registered handler.
pub(crate) fn open_uri(hwnd: HWND, uri: &str) -> bool {
    shell_execute(Some(hwnd), "open", uri, None)
}

/// Opens a file in its handler (`open`); when no handler is registered,
/// in Notepad from the system directory, the path as its one argument.
pub(crate) fn open_file(hwnd: HWND, path: &Path) -> bool {
    let p = path.to_string_lossy();
    if shell_execute(Some(hwnd), "open", &p, None) {
        return true;
    }
    let notepad = std::env::var_os("SystemRoot")
        .map(|r| Path::new(&r).join("System32").join("notepad.exe"))
        .filter(|n| n.is_file());
    match notepad {
        // Windows paths cannot contain `"`, so quoting is exact.
        Some(n) => shell_execute(
            Some(hwnd),
            "open",
            &n.to_string_lossy(),
            Some(&format!("\"{p}\"")),
        ),
        None => false,
    }
}

/// Selects `path` in an Explorer window without opening it.
pub(crate) fn reveal(path: &Path) -> bool {
    let w = wide(&path.to_string_lossy());
    // SAFETY: NUL-terminated path alive for the call; the returned ID list
    // is freed below. COM is initialised on this thread.
    unsafe {
        let pidl = ILCreateFromPathW(PCWSTR(w.as_ptr()));
        if pidl.is_null() {
            return false;
        }
        let ok = SHOpenFolderAndSelectItems(pidl, None, 0).is_ok();
        ILFree(Some(pidl));
        ok
    }
}

fn reg_string(root: HKEY, key: &str, value: &str) -> Option<String> {
    let (k, v) = (wide(key), wide(value));
    let mut buf = vec![0u16; 256];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: NUL-terminated names; `buf` is writable for `len` bytes.
    let r = unsafe {
        RegGetValueW(
            root,
            PCWSTR(k.as_ptr()),
            PCWSTR(v.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut len),
        )
    };
    if r.is_err() {
        return None;
    }
    let n = (len as usize / 2).min(buf.len());
    buf.truncate(n);
    while buf.last() == Some(&0) {
        buf.pop();
    }
    Some(String::from_utf16_lossy(&buf))
}

fn reg_dword(root: HKEY, key: &str, value: &str) -> Option<u32> {
    let (k, v) = (wide(key), wide(value));
    let mut data = 0u32;
    let mut len = 4u32;
    // SAFETY: NUL-terminated names; `data` is a 4-byte out-buffer.
    let r = unsafe {
        RegGetValueW(
            root,
            PCWSTR(k.as_ptr()),
            PCWSTR(v.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut data).cast()),
            Some(&mut len),
        )
    };
    r.is_ok().then_some(data)
}

/// The Windows build (`CurrentBuildNumber`).
pub(crate) fn windows_build() -> Option<u32> {
    reg_string(
        HKEY_LOCAL_MACHINE,
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
        "CurrentBuildNumber",
    )
    .and_then(|s| crate::appearance::parse_build(&s))
}

/// `AppsUseLightTheme` (spec 9.5).
pub(crate) fn apps_use_light_theme() -> Option<u32> {
    reg_dword(
        HKEY_CURRENT_USER,
        crate::appearance::PERSONALIZE_KEY,
        crate::appearance::APPS_USE_LIGHT_THEME,
    )
}

/// Writes string values under `HKEY_CURRENT_USER\<key>` (created when
/// missing), only where the value differs.
pub(crate) fn hkcu_set_strings(key: &str, values: &[(&str, &str)]) -> bool {
    if values
        .iter()
        .all(|(n, v)| reg_string(HKEY_CURRENT_USER, key, n).as_deref() == Some(*v))
    {
        return true;
    }
    let k = wide(key);
    let mut h = HKEY::default();
    // SAFETY: NUL-terminated key name; `h` receives an open key closed below.
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(k.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut h,
            None,
        )
    };
    if r.is_err() {
        return false;
    }
    let mut ok = true;
    for (name, value) in values {
        let n = wide(name);
        let data: Vec<u8> = wide(value).iter().flat_map(|u| u.to_le_bytes()).collect();
        // SAFETY: an open key, NUL-terminated name, REG_SZ data with its
        // terminator.
        ok &= unsafe { RegSetValueExW(h, PCWSTR(n.as_ptr()), None, REG_SZ, Some(&data)) }.is_ok();
    }
    // SAFETY: opened above.
    let _ = unsafe { RegCloseKey(h) };
    ok
}

/// The `TaskbarButtonCreated` message id (Microsoft Learn,
/// "ITaskbarList3": no `ITaskbarList3` call before it arrived).
pub(crate) fn taskbar_button_created_msg() -> u32 {
    // SAFETY: a NUL-terminated literal.
    unsafe { RegisterWindowMessageW(windows::core::w!("TaskbarButtonCreated")) }
}

thread_local! {
    static TASKBAR: RefCell<Option<Option<ITaskbarList3>>> = const { RefCell::new(None) };
}

/// Sets the taskbar button's progress (`crate::shellexec::taskbar_progress`).
/// The taskbar object is created on first use and kept.
pub(crate) fn taskbar_progress(hwnd: HWND, state: i32, value: Option<u64>) -> bool {
    TASKBAR.with(|t| {
        let mut t = t.borrow_mut();
        let list = t.get_or_insert_with(|| {
            // SAFETY: COM is initialised on this thread; HrInit is required
            // before other methods (Microsoft Learn, "ITaskbarList::HrInit").
            unsafe {
                let l: ITaskbarList3 =
                    CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER).ok()?;
                l.HrInit().ok()?;
                Some(l)
            }
        });
        let Some(list) = list else { return false };
        // SAFETY: COM calls on a live object for a window of this thread.
        unsafe {
            if let Some(v) = value
                && list.SetProgressValue(hwnd, v, 100).is_err()
            {
                return false;
            }
            list.SetProgressState(hwnd, TBPFLAG(state)).is_ok()
        }
    })
}

/// Restores a minimised window and brings it to the front. The calling
/// process may lack the right; Windows then flashes the button instead.
pub(crate) fn foreground(hwnd: HWND) -> bool {
    // SAFETY: scalar arguments for a live window of this thread.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd).as_bool()
    }
}

/// [`foreground`], and when Windows refuses the window the foreground,
/// its taskbar button flashes until the window comes to the front.
/// Returns whether the window came forward.
pub(crate) fn foreground_or_flash(hwnd: HWND) -> bool {
    if foreground(hwnd) {
        return true;
    }
    let info = FLASHWINFO {
        cbSize: size_of::<FLASHWINFO>() as u32,
        hwnd,
        dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
        uCount: 0,
        dwTimeout: 0,
    };
    // SAFETY: a FLASHWINFO with cbSize set, alive for the call, naming a
    // live window of this thread.
    let _ = unsafe { FlashWindowEx(&info) };
    false
}

/// Lets any process take the foreground with the next call it makes
/// (Microsoft Learn, "AllowSetForegroundWindow": only a process that may
/// set the foreground itself, as after the person's own input, can pass
/// that right on). Called right after a key press or click in our window,
/// before another window is asked to come forward.
pub(crate) fn allow_any_foreground() -> bool {
    // SAFETY: a scalar argument.
    unsafe { AllowSetForegroundWindow(ASFW_ANY) }.is_ok()
}
