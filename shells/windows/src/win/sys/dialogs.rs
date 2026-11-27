//! Popup menus, prompts and the file picker (daily-driver spec 4.4, 9.4).
//! Each runs a modal loop: callers hold no borrow of window state.
//!
//! **`TaskDialogIndirect` is resolved at run time.** It exists only in
//! ComCtl32 version 6 (Microsoft Learn, "TaskDialogIndirect": "DLL:
//! Comctl32.dll (version 6)"), which a process gets only through an
//! application manifest (the release executable embeds one, `crates/cli/
//! build.rs`). The `windows` crate imports functions with `raw-dylib`, so
//! calling its `TaskDialogIndirect` binding would add a load-time import
//! that the version 5 `comctl32.dll` of an unmanifested test binary does
//! not export, and such a binary would fail to start. Instead
//! `LoadLibraryW("comctl32.dll")` (which honours the process's activation
//! context and so yields version 6 under the manifest) and `GetProcAddress`
//! find the entry point; without it the prompt falls back to `MessageBoxW`.

use std::path::PathBuf;

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOG_FLAGS, TASKDIALOGCONFIG, TDCBF_CANCEL_BUTTON,
    TDF_ALLOW_DIALOG_CANCELLATION, TDF_POSITION_RELATIVE_TO_WINDOW,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, IDNO, IDYES, MB_DEFBUTTON2, MB_ICONWARNING,
    MB_YESNO, MB_YESNOCANCEL, MF_GRAYED, MF_SEPARATOR, MF_STRING, MessageBoxW, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenuEx,
};
use windows::core::{BOOL, HRESULT, PCWSTR, s};

use crabitty_core::{CloseAnswer, CloseChoice, ClosePrompt};

use super::wide;
use crate::menu::{Entry, PopupMenu};

/// Shows `menu` at a screen point and returns the chosen command id (0:
/// dismissed).
pub(crate) fn track_menu(hwnd: HWND, menu: &PopupMenu, x: i32, y: i32) -> u32 {
    // SAFETY: a menu we create, fill and destroy here; strings are
    // NUL-terminated and alive for each AppendMenuW (the menu copies them).
    unsafe {
        let Ok(h) = CreatePopupMenu() else { return 0 };
        for e in &menu.entries {
            match e {
                Entry::Item { id, text, enabled } => {
                    let w = wide(text);
                    let mut flags = MF_STRING;
                    if !enabled {
                        flags |= MF_GRAYED;
                    }
                    let _ = AppendMenuW(h, flags, *id as usize, PCWSTR(w.as_ptr()));
                }
                Entry::Separator => {
                    let _ = AppendMenuW(h, MF_SEPARATOR, 0, PCWSTR::null());
                }
            }
        }
        let r = TrackPopupMenuEx(h, (TPM_RETURNCMD | TPM_RIGHTBUTTON).0, x, y, hwnd, None);
        let _ = DestroyMenu(h);
        r.0 as u32
    }
}

/// The current cursor position on screen.
pub(crate) fn cursor_pos() -> (i32, i32) {
    let mut p = POINT::default();
    // SAFETY: valid out-pointer.
    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p) };
    (p.x, p.y)
}

type TaskDialogIndirectFn =
    unsafe extern "system" fn(*const TASKDIALOGCONFIG, *mut i32, *mut i32, *mut BOOL) -> HRESULT;

fn task_dialog_entry() -> Option<TaskDialogIndirectFn> {
    // SAFETY: loading a system library by name (the loader searches the
    // activation context first, then System32); the handle is kept for the
    // process lifetime (never freed), so the function pointer stays valid.
    unsafe {
        let module = LoadLibraryW(windows::core::w!("comctl32.dll")).ok()?;
        let p = GetProcAddress(module, s!("TaskDialogIndirect"))?;
        // SAFETY: the documented signature of TaskDialogIndirect
        // (commctrl.h) with the `windows` crate's own types; both are
        // `extern "system"` function pointers of the same size.
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            TaskDialogIndirectFn,
        >(p))
    }
}

/// Which prompt implementation was used (logged by tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptKind {
    /// `TaskDialogIndirect` (ComCtl32 6).
    TaskDialog,
    /// The `MessageBoxW` fallback.
    MessageBox,
}

/// Whether `TaskDialogIndirect` is available in this process.
pub(crate) fn prompt_kind() -> PromptKind {
    if task_dialog_entry().is_some() {
        PromptKind::TaskDialog
    } else {
        PromptKind::MessageBox
    }
}

/// Command id of the affirmative button.
const ACCEPT_ID: i32 = 1000;

/// A yes/no question with a custom affirmative label; `true` only for an
/// explicit "yes". Cancel is the default (Escape and the close button
/// cancel).
pub(crate) fn confirm(hwnd: HWND, title: &str, heading: &str, detail: &str, accept: &str) -> bool {
    let Some(f) = task_dialog_entry() else {
        let text = format!("{heading}\n\n{detail}");
        let (t, x) = (wide(title), wide(&text));
        // SAFETY: NUL-terminated buffers alive for the call; modal loop.
        let r = unsafe {
            MessageBoxW(
                Some(hwnd),
                PCWSTR(x.as_ptr()),
                PCWSTR(t.as_ptr()),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            )
        };
        return r == IDYES;
    };
    let (t, h, d, a) = (wide(title), wide(heading), wide(detail), wide(accept));
    let buttons = [TASKDIALOG_BUTTON {
        nButtonID: ACCEPT_ID,
        pszButtonText: PCWSTR(a.as_ptr()),
    }];
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: hwnd,
        dwFlags: TASKDIALOG_FLAGS(
            TDF_ALLOW_DIALOG_CANCELLATION.0 | TDF_POSITION_RELATIVE_TO_WINDOW.0,
        ),
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR(t.as_ptr()),
        pszMainInstruction: PCWSTR(h.as_ptr()),
        pszContent: PCWSTR(d.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        // IDCANCEL: the safe choice is the default.
        nDefaultButton: 2,
        ..Default::default()
    };
    let mut pressed = 0i32;
    // SAFETY: `config` and every string and button it points to outlive
    // the call; out-pointers are valid or null as documented. Modal loop.
    let hr = unsafe {
        f(
            &config,
            &mut pressed,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    hr.is_ok() && pressed == ACCEPT_ID
}

/// Command id of the button that keeps the programs running.
const DETACH_ID: i32 = 1001;
/// Command id of the button that ends the programs.
const CLOSE_ID: i32 = 1002;

/// The question before a window closes: keep its programs running
/// (the default button), end them, or cancel (Escape and the close button
/// cancel), with a tick box that keeps the answer. What it says is the
/// core's. The `MessageBoxW` fallback has no tick box: Yes keeps the
/// programs, No ends them.
pub(crate) fn ask_close(hwnd: HWND, title: &str, prompt: &ClosePrompt) -> CloseAnswer {
    let cancelled = CloseAnswer {
        choice: CloseChoice::Cancel,
        remember: false,
        name: None,
    };
    let Some(f) = task_dialog_entry() else {
        let text = format!(
            "{}\n\n{}\n\nYes: {}. No: {}.",
            prompt.title, prompt.detail, prompt.detach, prompt.close
        );
        let (t, x) = (wide(title), wide(&text));
        // SAFETY: NUL-terminated buffers alive for the call; modal loop.
        let r = unsafe {
            MessageBoxW(
                Some(hwnd),
                PCWSTR(x.as_ptr()),
                PCWSTR(t.as_ptr()),
                MB_YESNOCANCEL | MB_ICONWARNING,
            )
        };
        let choice = if r == IDYES {
            CloseChoice::Detach
        } else if r == IDNO {
            CloseChoice::Close
        } else {
            CloseChoice::Cancel
        };
        return CloseAnswer {
            choice,
            remember: false,
            name: None,
        };
    };
    let (t, h, d) = (wide(title), wide(&prompt.title), wide(&prompt.detail));
    let (detach, close, tick) = (
        wide(&prompt.detach),
        wide(&prompt.close),
        wide(&prompt.remember),
    );
    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: DETACH_ID,
            pszButtonText: PCWSTR(detach.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: CLOSE_ID,
            pszButtonText: PCWSTR(close.as_ptr()),
        },
    ];
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: hwnd,
        dwFlags: TASKDIALOG_FLAGS(
            TDF_ALLOW_DIALOG_CANCELLATION.0 | TDF_POSITION_RELATIVE_TO_WINDOW.0,
        ),
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR(t.as_ptr()),
        pszMainInstruction: PCWSTR(h.as_ptr()),
        pszContent: PCWSTR(d.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        // Keeping the programs is the choice that loses nothing.
        nDefaultButton: DETACH_ID,
        pszVerificationText: PCWSTR(tick.as_ptr()),
        ..Default::default()
    };
    let (mut pressed, mut ticked) = (0i32, BOOL(0));
    // SAFETY: `config` and every string and button it points to outlive
    // the call; out-pointers are valid or null as documented. Modal loop.
    let hr = unsafe { f(&config, &mut pressed, std::ptr::null_mut(), &mut ticked) };
    if !hr.is_ok() {
        return cancelled;
    }
    let choice = match pressed {
        DETACH_ID => CloseChoice::Detach,
        CLOSE_ID => CloseChoice::Close,
        _ => return cancelled,
    };
    CloseAnswer {
        choice,
        remember: ticked.as_bool(),
        name: None,
    }
}

/// The file picker (`IFileOpenDialog`) for a colour scheme (spec 9.4).
/// `None` when cancelled or failed.
pub(crate) fn pick_file(hwnd: HWND, title: &str) -> Option<PathBuf> {
    let name = wide("Colour schemes");
    let spec = wide("*.itermcolors;*.yaml;*.yml;*.json;*.toml;*.conf;*");
    let all_name = wide("All files");
    let all = wide("*.*");
    let filters = [
        COMDLG_FILTERSPEC {
            pszName: PCWSTR(name.as_ptr()),
            pszSpec: PCWSTR(spec.as_ptr()),
        },
        COMDLG_FILTERSPEC {
            pszName: PCWSTR(all_name.as_ptr()),
            pszSpec: PCWSTR(all.as_ptr()),
        },
    ];
    let t = wide(title);
    // SAFETY: COM is initialised on this thread (STA); every string the
    // filter specs point to outlives the dialog; the display name is
    // freed with CoTaskMemFree as documented.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        dialog.SetFileTypes(&filters).ok()?;
        let _ = dialog.SetTitle(PCWSTR(t.as_ptr()));
        dialog.Show(Some(hwnd)).ok()?;
        let item = dialog.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// The file picker for a plugin package (the Plugins page's "Install from
/// file…", plugins spec 9.5). `None` when cancelled or failed.
pub(crate) fn pick_package(hwnd: HWND) -> Option<PathBuf> {
    let name = wide("Plugin packages");
    let spec = wide(&format!("*.{}", crabitty_brand::PLUGIN_PACKAGE_EXTENSION));
    let filters = [COMDLG_FILTERSPEC {
        pszName: PCWSTR(name.as_ptr()),
        pszSpec: PCWSTR(spec.as_ptr()),
    }];
    let t = wide("Install a plugin from a file");
    // SAFETY: as in `pick_file`: COM is initialised on this thread (STA);
    // the filter and title buffers outlive the dialog; the display name is
    // freed with CoTaskMemFree as documented. Modal loop.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        dialog.SetFileTypes(&filters).ok()?;
        let _ = dialog.SetTitle(PCWSTR(t.as_ptr()));
        dialog.Show(Some(hwnd)).ok()?;
        let item = dialog.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// The common item dialog on a plugin's behalf (`IFileOpenDialog` or
/// `IFileSaveDialog`; plugins spec 6.6), titled with the plugin's
/// attribution, with `suggested` as the file name of a save. `None` when
/// dismissed or failed.
pub(crate) fn choose_path(
    hwnd: HWND,
    title: &str,
    save: bool,
    suggested: Option<&str>,
) -> Option<PathBuf> {
    use windows::Win32::UI::Shell::{FileSaveDialog, IFileDialog, IFileSaveDialog};
    let t = wide(title);
    let name = suggested.map(wide);
    // SAFETY: COM is initialised on this thread (STA); the title and file
    // name buffers outlive the dialog; the display name is freed with
    // CoTaskMemFree as documented. Modal loop.
    unsafe {
        let dialog: IFileDialog = if save {
            let d: IFileSaveDialog =
                CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            d.into()
        } else {
            let d: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            d.into()
        };
        let _ = dialog.SetTitle(PCWSTR(t.as_ptr()));
        if let Some(n) = &name {
            let _ = dialog.SetFileName(PCWSTR(n.as_ptr()));
        }
        dialog.Show(Some(hwnd)).ok()?;
        let item = dialog.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}
