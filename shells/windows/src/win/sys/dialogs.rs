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

use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOG_FLAGS, TASKDIALOG_NOTIFICATIONS, TASKDIALOGCONFIG,
    TDCBF_CANCEL_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION, TDF_EXPANDED_BY_DEFAULT,
    TDF_POSITION_RELATIVE_TO_WINDOW, TDF_USE_COMMAND_LINKS,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, IDNO, IDYES, MB_DEFBUTTON2, MB_ICONWARNING,
    MB_YESNO, MB_YESNOCANCEL, MF_GRAYED, MF_SEPARATOR, MF_STRING, MessageBoxW, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenuEx,
};
use windows::core::{BOOL, HRESULT, PCWSTR, s};

use crabitty_core::{CloseAllPrompt, CloseAnswer, CloseChoice, ClosePrompt};

use super::wide;
use crate::menu::{Entry, PopupMenu};

/// Shows `menu` at a screen point and returns the chosen command id (0:
/// dismissed).
pub(crate) fn track_menu(hwnd: HWND, menu: &PopupMenu, x: i32, y: i32) -> u32 {
    let Some(h) = popup(menu) else { return 0 };
    // SAFETY: a menu made by `popup` and destroyed here; a window of this
    // thread owns the modal loop.
    unsafe {
        let r = TrackPopupMenuEx(h, (TPM_RETURNCMD | TPM_RIGHTBUTTON).0, x, y, hwnd, None);
        let _ = DestroyMenu(h);
        r.0 as u32
    }
}

/// A popup menu holding `menu`'s entries; the caller destroys it.
fn popup(menu: &PopupMenu) -> Option<windows::Win32::UI::WindowsAndMessaging::HMENU> {
    // SAFETY: a menu we create and fill here; strings are NUL-terminated
    // and alive for each AppendMenuW (the menu copies them).
    unsafe {
        let h = CreatePopupMenu().ok()?;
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
        Some(h)
    }
}

/// One entry of a built menu as Windows holds it: command id, text,
/// greyed, separator.
#[cfg(test)]
pub(crate) type BuiltEntry = (u32, String, bool, bool);

/// The menu `track_menu` would show for `menu`, read back from Windows
/// (`GetMenuItemCount`, `GetMenuStringW`, `GetMenuState`), for the tests.
#[cfg(test)]
pub(crate) fn built_menu(menu: &PopupMenu) -> Vec<BuiltEntry> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetMenuItemCount, GetMenuItemID, GetMenuState, GetMenuStringW, MF_BYPOSITION,
    };
    let Some(h) = popup(menu) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    // SAFETY: the menu made above, read by position, then destroyed; the
    // text buffer's length is passed.
    unsafe {
        let n = GetMenuItemCount(Some(h)).max(0) as u32;
        for i in 0..n {
            let state = GetMenuState(h, i, MF_BYPOSITION);
            let mut buf = [0u16; 256];
            let got = GetMenuStringW(h, i, Some(&mut buf), MF_BYPOSITION).max(0) as usize;
            let text = String::from_utf16_lossy(&buf[..got.min(buf.len())]);
            let id = GetMenuItemID(h, i as i32);
            out.push((
                id,
                text,
                state & MF_GRAYED.0 != 0,
                state & MF_SEPARATOR.0 != 0,
            ));
        }
        let _ = DestroyMenu(h);
    }
    out
}

/// The current cursor position on screen.
pub(crate) fn cursor_pos() -> (i32, i32) {
    let mut p = POINT::default();
    // SAFETY: valid out-pointer.
    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p) };
    (p.x, p.y)
}

/// Flags the tests add to every task dialog: `TDN_TIMER` about every 200
/// ms, from which the scripted answer is given (`script`). None in the
/// program.
#[cfg(test)]
const SCRIPT_FLAGS: i32 = windows::Win32::UI::Controls::TDF_CALLBACK_TIMER.0;
#[cfg(not(test))]
const SCRIPT_FLAGS: i32 = 0;

/// The callback of a task dialog that has none of its own: the tests'
/// script; none in the program.
fn plain_callback() -> windows::Win32::UI::Controls::PFTASKDIALOGCALLBACK {
    #[cfg(test)]
    {
        Some(script::task_proc)
    }
    #[cfg(not(test))]
    {
        None
    }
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
pub(crate) const ACCEPT_ID: i32 = 1000;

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
            TDF_ALLOW_DIALOG_CANCELLATION.0 | TDF_POSITION_RELATIVE_TO_WINDOW.0 | SCRIPT_FLAGS,
        ),
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR(t.as_ptr()),
        pszMainInstruction: PCWSTR(h.as_ptr()),
        pszContent: PCWSTR(d.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        // IDCANCEL: the safe choice is the default.
        nDefaultButton: 2,
        pfCallback: plain_callback(),
        ..Default::default()
    };
    #[cfg(test)]
    script::begin(script::Shown {
        kind: "confirm",
        title: title.to_owned(),
        main: heading.to_owned(),
        content: detail.to_owned(),
        default_button: 2,
        ..script::Shown::default()
    });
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
pub(crate) const DETACH_ID: i32 = 1001;
/// Command id of the button that ends the programs.
pub(crate) const CLOSE_ID: i32 = 1002;
/// Command id of the button that ends every session.
pub(crate) const CLOSE_ALL_ID: i32 = 1003;

/// The text over a question's list of other sessions, folded open.
const OTHERS_LABEL: &str = "Other sessions";

/// The question before a window, a tab or a pane closes: keep its
/// programs running (the default button), end them, end every session
/// (Close all, a third command link when the question has one), or cancel
/// (Escape and the close button cancel), with a tick box that keeps the
/// answer. The list of other sessions is the expanded information, the
/// text on the difference the footer, the reason there is no Detach the
/// first line of the content. A question with a session name asks for the
/// name in a small dialog of its own after Detach. What it says is the
/// core's. The `MessageBoxW` fallback has no tick box: Yes keeps the
/// programs, No ends them.
pub(crate) fn ask_close(hwnd: HWND, title: &str, prompt: &ClosePrompt) -> CloseAnswer {
    let cancelled = CloseAnswer {
        choice: CloseChoice::Cancel,
        remember: false,
        name: None,
    };
    let detach_offered = prompt.no_detach.is_none();
    let Some(f) = task_dialog_entry() else {
        let text = if detach_offered {
            format!(
                "{}\n\n{}\n\nYes: {}. No: {}.",
                prompt.title, prompt.detail, prompt.detach, prompt.close
            )
        } else {
            format!(
                "{}\n\n{}\n\nYes: {}.",
                prompt.title, prompt.detail, prompt.close
            )
        };
        let (t, x) = (wide(title), wide(&text));
        let style = if detach_offered {
            MB_YESNOCANCEL | MB_ICONWARNING
        } else {
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2
        };
        // SAFETY: NUL-terminated buffers alive for the call; modal loop.
        let r = unsafe { MessageBoxW(Some(hwnd), PCWSTR(x.as_ptr()), PCWSTR(t.as_ptr()), style) };
        let choice = match (r, detach_offered) {
            (r, true) if r == IDYES => CloseChoice::Detach,
            (r, true) if r == IDNO => CloseChoice::Close,
            (r, false) if r == IDYES => CloseChoice::Close,
            _ => CloseChoice::Cancel,
        };
        return CloseAnswer {
            choice,
            remember: false,
            name: None,
        };
    };
    let content = match &prompt.no_detach {
        Some(why) => format!("{why}\n\n{}", prompt.detail),
        None => prompt.detail.clone(),
    };
    let (t, h, d) = (wide(title), wide(&prompt.title), wide(&content));
    let (detach, close, tick) = (
        wide(&prompt.detach),
        wide(&prompt.close),
        wide(&prompt.remember),
    );
    let all = wide(prompt.close_all.as_deref().unwrap_or_default());
    let others = prompt.others.as_ref().map(|l| wide(&l.text()));
    let others_label = wide(OTHERS_LABEL);
    let footer = wide(&format!(
        "{} {}",
        prompt.difference_label, prompt.difference
    ));
    let mut buttons = Vec::new();
    if detach_offered {
        buttons.push(TASKDIALOG_BUTTON {
            nButtonID: DETACH_ID,
            pszButtonText: PCWSTR(detach.as_ptr()),
        });
    }
    buttons.push(TASKDIALOG_BUTTON {
        nButtonID: CLOSE_ID,
        pszButtonText: PCWSTR(close.as_ptr()),
    });
    if prompt.close_all.is_some() {
        buttons.push(TASKDIALOG_BUTTON {
            nButtonID: CLOSE_ALL_ID,
            pszButtonText: PCWSTR(all.as_ptr()),
        });
    }
    let mut flags = TDF_ALLOW_DIALOG_CANCELLATION.0
        | TDF_POSITION_RELATIVE_TO_WINDOW.0
        | TDF_USE_COMMAND_LINKS.0
        | SCRIPT_FLAGS;
    if others.is_some() {
        flags |= TDF_EXPANDED_BY_DEFAULT.0;
    }
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: hwnd,
        dwFlags: TASKDIALOG_FLAGS(flags),
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR(t.as_ptr()),
        pszMainInstruction: PCWSTR(h.as_ptr()),
        pszContent: PCWSTR(d.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        // Keeping the programs is the choice that loses nothing; without
        // it, Cancel.
        nDefaultButton: if detach_offered { DETACH_ID } else { 2 },
        pszVerificationText: if prompt.remember.is_empty() {
            PCWSTR::null()
        } else {
            PCWSTR(tick.as_ptr())
        },
        pszExpandedInformation: others
            .as_ref()
            .map_or(PCWSTR::null(), |o| PCWSTR(o.as_ptr())),
        pszExpandedControlText: PCWSTR(others_label.as_ptr()),
        pszCollapsedControlText: PCWSTR(others_label.as_ptr()),
        pszFooter: if prompt.difference.is_empty() {
            PCWSTR::null()
        } else {
            PCWSTR(footer.as_ptr())
        },
        pfCallback: plain_callback(),
        ..Default::default()
    };
    #[cfg(test)]
    script::begin(script::Shown {
        kind: "close question",
        title: title.to_owned(),
        main: prompt.title.clone(),
        content,
        expanded: prompt.others.as_ref().map(|l| l.text()).unwrap_or_default(),
        footer: if prompt.difference.is_empty() {
            String::new()
        } else {
            format!("{} {}", prompt.difference_label, prompt.difference)
        },
        tick: prompt.remember.clone(),
        default_button: if detach_offered { DETACH_ID } else { 2 },
        ..script::Shown::default()
    });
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
        CLOSE_ALL_ID => CloseChoice::CloseAll,
        _ => return cancelled,
    };
    // The session's name, in a dialog of its own (a task dialog has no
    // text field).
    let name = match (&prompt.name, choice) {
        (Some(n), CloseChoice::Detach) => match ask_name(hwnd, title, prompt, n) {
            Some(n) => Some(n),
            None => return cancelled,
        },
        _ => None,
    };
    CloseAnswer {
        choice,
        // Close all is never stored.
        remember: ticked.as_bool() && matches!(choice, CloseChoice::Detach | CloseChoice::Close),
        name,
    }
}

/// The ids of the controls of the name dialog.
const NAME_EDIT: i32 = 100;
const NAME_RULE_ID: i32 = 101;

/// What the name dialog starts with and what it returns.
struct NameState {
    start: Vec<u16>,
    out: std::cell::RefCell<Option<String>>,
}

/// Appends the UTF-16 of `s` and its terminating NUL.
fn push_text(v: &mut Vec<u16>, s: &str) {
    v.extend(s.encode_utf16());
    v.push(0);
}

/// Pads `v` to a DWORD boundary (the template starts on one).
fn align_dword(v: &mut Vec<u16>) {
    if v.len() % 2 == 1 {
        v.push(0);
    }
}

/// One control of an in-memory dialog template (`DLGITEMTEMPLATE`, then
/// the class atom, the text and no creation data).
fn push_item(v: &mut Vec<u16>, style: u32, rect: [i16; 4], id: u16, atom: u16, text: &str) {
    align_dword(v);
    v.extend([(style & 0xFFFF) as u16, (style >> 16) as u16, 0, 0]);
    v.extend(rect.map(|n| n as u16));
    v.push(id);
    v.extend([0xFFFF, atom]);
    push_text(v, text);
    v.push(0);
}

/// The in-memory template of the name dialog (Microsoft Learn,
/// "DLGTEMPLATE" and "DLGITEMTEMPLATE": a header, no menu, the default
/// class, a title, the font, then each control on a DWORD boundary).
fn name_template(title: &str, label: &str, rule: &str) -> Vec<u32> {
    use windows::Win32::UI::WindowsAndMessaging::{
        BS_DEFPUSHBUTTON, BS_PUSHBUTTON, DS_CENTER, DS_MODALFRAME, DS_SETFONT, ES_AUTOHSCROLL,
        WS_BORDER, WS_CAPTION, WS_CHILD, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
    };
    const BUTTON: u16 = 0x0080;
    const EDIT: u16 = 0x0081;
    const STATIC: u16 = 0x0082;
    let style =
        (DS_SETFONT | DS_MODALFRAME | DS_CENTER) as u32 | WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0;
    let child = WS_CHILD.0 | WS_VISIBLE.0;
    let mut v: Vec<u16> = Vec::new();
    v.extend([(style & 0xFFFF) as u16, (style >> 16) as u16, 0, 0]);
    v.push(5);
    v.extend([0u16, 0, 230, 76]);
    v.extend([0, 0]);
    push_text(&mut v, title);
    v.push(9);
    push_text(&mut v, "Segoe UI");
    push_item(&mut v, child, [7, 7, 216, 9], 0xFFFF, STATIC, label);
    push_item(
        &mut v,
        child | WS_TABSTOP.0 | WS_BORDER.0 | ES_AUTOHSCROLL as u32,
        [7, 18, 216, 13],
        NAME_EDIT as u16,
        EDIT,
        "",
    );
    // The rule starts hidden: it shows while the name breaks it.
    push_item(
        &mut v,
        WS_CHILD.0,
        [7, 35, 216, 18],
        NAME_RULE_ID as u16,
        STATIC,
        rule,
    );
    push_item(
        &mut v,
        child | WS_TABSTOP.0 | BS_DEFPUSHBUTTON as u32,
        [119, 56, 50, 14],
        1,
        BUTTON,
        "OK",
    );
    push_item(
        &mut v,
        child | WS_TABSTOP.0 | BS_PUSHBUTTON as u32,
        [173, 56, 50, 14],
        2,
        BUTTON,
        "Cancel",
    );
    align_dword(&mut v);
    v.chunks(2)
        .map(|c| u32::from(c[0]) | (u32::from(c.get(1).copied().unwrap_or(0)) << 16))
        .collect()
}

/// The name field's text.
fn name_text(dlg: HWND) -> String {
    use windows::Win32::UI::WindowsAndMessaging::GetDlgItemTextW;
    let mut buf = [0u16; 256];
    // SAFETY: a dialog of this thread; the buffer's length is passed.
    let n = unsafe { GetDlgItemTextW(dlg, NAME_EDIT, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// OK is enabled only for a valid name; the rule shows otherwise.
fn name_validate(dlg: HWND) {
    use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    use windows::Win32::UI::WindowsAndMessaging::{GetDlgItem, SW_HIDE, SW_SHOW, ShowWindow};
    let ok = ClosePrompt::name_ok(name_text(dlg).trim());
    // SAFETY: controls of a dialog of this thread; scalar arguments.
    unsafe {
        if let Ok(b) = GetDlgItem(Some(dlg), 1) {
            let _ = EnableWindow(b, ok);
        }
        if let Ok(r) = GetDlgItem(Some(dlg), NAME_RULE_ID) {
            let _ = ShowWindow(r, if ok { SW_HIDE } else { SW_SHOW });
        }
    }
}

/// The name dialog's procedure: the starting name, the rule while the
/// name breaks it, OK with a valid name, Cancel.
unsafe extern "system" fn name_proc(dlg: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
    use windows::Win32::UI::WindowsAndMessaging::{
        EN_CHANGE, EndDialog, GWLP_USERDATA, GetWindowLongPtrW, SetDlgItemTextW, SetWindowLongPtrW,
        WM_COMMAND, WM_INITDIALOG,
    };
    match msg {
        WM_INITDIALOG => {
            // SAFETY: `l` is the `NameState` that `ask_name` passed; it
            // outlives the modal loop. Kept in the dialog's user data.
            unsafe {
                SetWindowLongPtrW(dlg, GWLP_USERDATA, l.0);
                let st = &*(l.0 as *const NameState);
                let _ = SetDlgItemTextW(dlg, NAME_EDIT, PCWSTR(st.start.as_ptr()));
            }
            name_validate(dlg);
            #[cfg(test)]
            script::text_begin(dlg, "name");
            1
        }
        #[cfg(test)]
        windows::Win32::UI::WindowsAndMessaging::WM_TIMER if w.0 == script::TEXT_TIMER => {
            script::text_tick(dlg);
            1
        }
        WM_COMMAND => {
            let id = (w.0 & 0xFFFF) as i32;
            let code = ((w.0 >> 16) & 0xFFFF) as u32;
            if id == NAME_EDIT && code == EN_CHANGE {
                name_validate(dlg);
                return 1;
            }
            if id == 1 {
                let text = name_text(dlg).trim().to_owned();
                if !ClosePrompt::name_ok(&text) {
                    return 1;
                }
                // SAFETY: the user data is the `NameState` set at
                // WM_INITDIALOG, alive for the modal loop.
                unsafe {
                    let st = GetWindowLongPtrW(dlg, GWLP_USERDATA) as *const NameState;
                    if let Some(st) = st.as_ref() {
                        *st.out.borrow_mut() = Some(text);
                    }
                    let _ = EndDialog(dlg, 1);
                }
                return 1;
            }
            if id == 2 {
                // SAFETY: a dialog of this thread.
                let _ = unsafe { EndDialog(dlg, 0) };
                return 1;
            }
            0
        }
        _ => 0,
    }
}

/// Asks for the session's name, starting with `start`: OK only with a
/// name that keeps the rule (which shows while it does not). `None` when
/// cancelled or when the dialog could not be shown.
fn ask_name(hwnd: HWND, title: &str, prompt: &ClosePrompt, start: &str) -> Option<String> {
    use windows::Win32::Foundation::HINSTANCE;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{DLGTEMPLATE, DialogBoxIndirectParamW};
    let template = name_template(title, &prompt.name_label, &prompt.name_rule);
    let mut start_w: Vec<u16> = start.encode_utf16().collect();
    start_w.push(0);
    let state = NameState {
        start: start_w,
        out: std::cell::RefCell::new(None),
    };
    // SAFETY: the template is DWORD-aligned (a `u32` buffer) and laid out
    // as the documentation says; it and `state` outlive the modal loop;
    // the procedure has the documented signature.
    let r = unsafe {
        let module = GetModuleHandleW(PCWSTR::null()).ok();
        DialogBoxIndirectParamW(
            module.map(|m| HINSTANCE(m.0)),
            template.as_ptr().cast::<DLGTEMPLATE>(),
            Some(hwnd),
            Some(name_proc),
            LPARAM(std::ptr::from_ref(&state) as isize),
        )
    };
    #[cfg(test)]
    script::text_end();
    if r == 1 { state.out.into_inner() } else { None }
}

/// What the text dialog starts with and what it returns.
struct TextState {
    start: Vec<u16>,
    out: std::cell::RefCell<Option<String>>,
}

/// The text dialog's procedure: the starting text, OK and Cancel.
unsafe extern "system" fn text_proc(dlg: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
    use windows::Win32::UI::WindowsAndMessaging::{
        EndDialog, GWLP_USERDATA, GetWindowLongPtrW, SetDlgItemTextW, SetWindowLongPtrW,
        WM_COMMAND, WM_INITDIALOG,
    };
    match msg {
        WM_INITDIALOG => {
            // SAFETY: `l` is the `TextState` that `ask_text` passed; it
            // outlives the modal loop. Kept in the dialog's user data.
            unsafe {
                SetWindowLongPtrW(dlg, GWLP_USERDATA, l.0);
                let st = &*(l.0 as *const TextState);
                let _ = SetDlgItemTextW(dlg, NAME_EDIT, PCWSTR(st.start.as_ptr()));
            }
            #[cfg(test)]
            script::text_begin(dlg, "text");
            1
        }
        #[cfg(test)]
        windows::Win32::UI::WindowsAndMessaging::WM_TIMER if w.0 == script::TEXT_TIMER => {
            script::text_tick(dlg);
            1
        }
        WM_COMMAND => {
            let id = (w.0 & 0xFFFF) as i32;
            if id == 1 {
                let text = name_text(dlg);
                // SAFETY: the user data is the `TextState` set at
                // WM_INITDIALOG, alive for the modal loop.
                unsafe {
                    let st = GetWindowLongPtrW(dlg, GWLP_USERDATA) as *const TextState;
                    if let Some(st) = st.as_ref() {
                        *st.out.borrow_mut() = Some(text);
                    }
                    let _ = EndDialog(dlg, 1);
                }
                return 1;
            }
            if id == 2 {
                // SAFETY: a dialog of this thread.
                let _ = unsafe { EndDialog(dlg, 0) };
                return 1;
            }
            0
        }
        _ => 0,
    }
}

/// Asks for one line of text under `label`, starting with `start`, in a
/// small dialog of its own (the name dialog's form, without a rule).
/// `None` when cancelled or when the dialog could not be shown.
pub(crate) fn ask_text(hwnd: HWND, title: &str, label: &str, start: &str) -> Option<String> {
    use windows::Win32::Foundation::HINSTANCE;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{DLGTEMPLATE, DialogBoxIndirectParamW};
    let template = name_template(title, label, "");
    let mut start_w: Vec<u16> = start.encode_utf16().collect();
    start_w.push(0);
    let state = TextState {
        start: start_w,
        out: std::cell::RefCell::new(None),
    };
    // SAFETY: as in `ask_name`: the template is DWORD-aligned and laid out
    // as documented; it and `state` outlive the modal loop; the procedure
    // has the documented signature.
    let r = unsafe {
        let module = GetModuleHandleW(PCWSTR::null()).ok();
        DialogBoxIndirectParamW(
            module.map(|m| HINSTANCE(m.0)),
            template.as_ptr().cast::<DLGTEMPLATE>(),
            Some(hwnd),
            Some(text_proc),
            LPARAM(std::ptr::from_ref(&state) as isize),
        )
    };
    #[cfg(test)]
    script::text_end();
    if r == 1 { state.out.into_inner() } else { None }
}

/// What the callback of the confirmation of Close all needs.
struct AllState {
    prompt: CloseAllPrompt,
}

/// The confirmation of Close all's callback: the button that ends
/// everything starts disabled and follows the tick box.
unsafe extern "system" fn all_proc(
    dlg: HWND,
    msg: TASKDIALOG_NOTIFICATIONS,
    w: WPARAM,
    _l: LPARAM,
    data: isize,
) -> HRESULT {
    use windows::Win32::UI::Controls::{TDM_ENABLE_BUTTON, TDN_CREATED, TDN_VERIFICATION_CLICKED};
    use windows::Win32::UI::WindowsAndMessaging::SendMessageW;
    // SAFETY: `data` is the `AllState` that `ask_close_all` passed; it
    // outlives the modal loop.
    let st = unsafe { &*(data as *const AllState) };
    let enable = match msg {
        TDN_CREATED => Some(st.prompt.may_accept(false)),
        TDN_VERIFICATION_CLICKED => Some(st.prompt.may_accept(w.0 != 0)),
        _ => None,
    };
    if let Some(on) = enable {
        // SAFETY: a message to the task dialog of this thread; scalar
        // parameters as documented for TDM_ENABLE_BUTTON.
        unsafe {
            SendMessageW(
                dlg,
                TDM_ENABLE_BUTTON.0 as u32,
                Some(WPARAM(CLOSE_ALL_ID as usize)),
                Some(LPARAM(isize::from(on))),
            );
        }
    }
    #[cfg(test)]
    script::task_note(dlg, msg, w);
    HRESULT(0)
}

/// The confirmation of Close all: what ends and what is kept, a tick box
/// that must be set before the button that ends everything can be
/// pressed, Cancel as the default (also Escape and the close button).
/// `true` only when the person ended everything. Without the task dialog
/// (an unmanifested test program) nothing is asked and nothing ends.
pub(crate) fn ask_close_all(hwnd: HWND, title: &str, prompt: &CloseAllPrompt) -> bool {
    let Some(f) = task_dialog_entry() else {
        return false;
    };
    let (t, h, d) = (wide(title), wide(&prompt.title), wide(&prompt.body()));
    let (accept, tick) = (wide(&prompt.accept), wide(&prompt.tick));
    let buttons = [TASKDIALOG_BUTTON {
        nButtonID: CLOSE_ALL_ID,
        pszButtonText: PCWSTR(accept.as_ptr()),
    }];
    let state = AllState {
        prompt: prompt.clone(),
    };
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: hwnd,
        dwFlags: TASKDIALOG_FLAGS(
            TDF_ALLOW_DIALOG_CANCELLATION.0 | TDF_POSITION_RELATIVE_TO_WINDOW.0 | SCRIPT_FLAGS,
        ),
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR(t.as_ptr()),
        pszMainInstruction: PCWSTR(h.as_ptr()),
        pszContent: PCWSTR(d.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        // IDCANCEL: the safe choice is the default.
        nDefaultButton: 2,
        pszVerificationText: PCWSTR(tick.as_ptr()),
        pfCallback: Some(all_proc),
        lpCallbackData: std::ptr::from_ref(&state) as isize,
        ..Default::default()
    };
    #[cfg(test)]
    script::begin(script::Shown {
        kind: "close all",
        title: title.to_owned(),
        main: prompt.title.clone(),
        content: prompt.body(),
        tick: prompt.tick.clone(),
        default_button: 2,
        ..script::Shown::default()
    });
    let (mut pressed, mut ticked) = (0i32, BOOL(0));
    // SAFETY: `config`, every string and button it points to, and the
    // callback's state outlive the call; out-pointers are valid or null as
    // documented. Modal loop.
    let hr = unsafe { f(&config, &mut pressed, std::ptr::null_mut(), &mut ticked) };
    // The button is disabled without the tick; this is the second guard.
    hr.is_ok() && pressed == CLOSE_ALL_ID && prompt.may_accept(ticked.as_bool())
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

/// Scripted answers to the modal dialogs above, for the tests only: a
/// test queues answers on its own thread ([`answer`]), the dialog's own
/// callback (a task dialog's `TDN_TIMER`, about every 200 ms with
/// `TDF_CALLBACK_TIMER`) or a timer of its window (the name and text
/// dialogs) records what the dialog shows and gives the answer with the
/// system's own messages (`TDM_CLICK_VERIFICATION`, `TDM_CLICK_BUTTON`,
/// the field's text and the dialog's `WM_COMMAND`), and the test reads
/// what was shown afterwards ([`take_shown`]). A dialog with no answer
/// queued is cancelled at its first tick; one still open some ticks after
/// its scripted press is cancelled too, and says so.
#[cfg(test)]
pub(crate) mod script {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::Controls::{
        TASKDIALOG_NOTIFICATIONS, TDM_CLICK_BUTTON, TDM_CLICK_VERIFICATION, TDN_CREATED,
        TDN_DESTROYED, TDN_TIMER,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, GetClassNameW, GetDlgCtrlID, GetDlgItem, GetWindowTextLengthW,
        GetWindowTextW, IsWindowVisible, SendMessageW, SetDlgItemTextW, SetTimer, WM_COMMAND,
    };
    use windows::core::{BOOL, HRESULT, PCWSTR};

    use super::{NAME_EDIT, NAME_RULE_ID, wide};

    /// The timer of the name and text dialogs that gives their answer.
    pub(crate) const TEXT_TIMER: usize = 0x5C41;
    /// Ticks after the scripted press before a dialog still open is
    /// cancelled (about a second).
    const GRACE_TICKS: u32 = 5;
    /// IDCANCEL.
    const CANCEL: i32 = 2;

    /// One scripted answer.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Answer {
        /// The button pressed: a task dialog's button id (Cancel is 2),
        /// or 1 (OK) and 2 (Cancel) of the name and text dialogs.
        pub button: i32,
        /// A task dialog's tick box is clicked first.
        pub tick: bool,
        /// The texts typed into the field of a name or text dialog, one
        /// after the other, before the press.
        pub texts: Vec<String>,
    }

    /// A button as the open dialog had it.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct Button {
        /// Its control id.
        pub id: i32,
        /// Its text.
        pub text: String,
        /// Whether it takes input.
        pub enabled: bool,
    }

    /// What one dialog showed and what was done with it.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Shown {
        /// "close question", "close all", "confirm", "name" or "text".
        pub kind: &'static str,
        /// The title asked for.
        pub title: String,
        /// The heading asked for.
        pub main: String,
        /// The text under the heading asked for.
        pub content: String,
        /// The text folded open (the other sessions).
        pub expanded: String,
        /// The footer.
        pub footer: String,
        /// The tick box's caption.
        pub tick: String,
        /// The default button's id.
        pub default_button: i32,
        /// The open dialog's window title, read back.
        pub window_title: String,
        /// Its buttons, read back before anything was pressed.
        pub buttons: Vec<Button>,
        /// Its buttons after the tick box was clicked (empty without).
        pub after_tick: Vec<Button>,
        /// A name or text dialog: its static texts, each with whether it
        /// shows.
        pub statics: Vec<(String, bool)>,
        /// A name or text dialog: the field's text when it opened.
        pub start: String,
        /// A name or text dialog: each text typed, whether OK then took
        /// input and whether the rule showed.
        pub fields: Vec<(String, bool, bool)>,
        /// The button the script pressed; `None`: no answer was queued
        /// and the dialog was cancelled.
        pub pressed: Option<i32>,
        /// The dialog was still open after the scripted press and was
        /// cancelled.
        pub still_open: bool,
    }

    struct Active {
        dlg: HWND,
        shown: Shown,
        answer: Option<Answer>,
        ticks: u32,
        pressed_at: Option<u32>,
    }

    thread_local! {
        static ANSWERS: RefCell<VecDeque<Answer>> = const { RefCell::new(VecDeque::new()) };
        static SHOWN: RefCell<Vec<Shown>> = const { RefCell::new(Vec::new()) };
        static PENDING: RefCell<Option<Shown>> = const { RefCell::new(None) };
        static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
    }

    /// Queues the answer to the next dialog of this thread.
    pub(crate) fn answer(a: Answer) {
        ANSWERS.with(|q| q.borrow_mut().push_back(a));
    }

    /// What the dialogs of this thread showed, oldest first, since the
    /// last call.
    pub(crate) fn take_shown() -> Vec<Shown> {
        SHOWN.with(|s| std::mem::take(&mut *s.borrow_mut()))
    }

    /// Answers queued and not used.
    pub(crate) fn unused() -> usize {
        ANSWERS.with(|q| q.borrow().len())
    }

    /// What the next task dialog was asked to show.
    pub(super) fn begin(s: Shown) {
        PENDING.with(|p| *p.borrow_mut() = Some(s));
    }

    fn text_of(h: HWND) -> String {
        // SAFETY: a window of this thread; the buffer has room for the
        // length and the terminator.
        unsafe {
            let n = GetWindowTextLengthW(h).max(0) as usize;
            let mut buf = vec![0u16; n + 1];
            let got = GetWindowTextW(h, &mut buf).max(0) as usize;
            String::from_utf16_lossy(&buf[..got.min(n)])
        }
    }

    fn class_of(h: HWND) -> String {
        let mut buf = [0u16; 64];
        // SAFETY: the buffer's length is passed.
        let n = unsafe { GetClassNameW(h, &mut buf) }.max(0) as usize;
        String::from_utf16_lossy(&buf[..n.min(buf.len())])
    }

    unsafe extern "system" fn collect(h: HWND, l: LPARAM) -> BOOL {
        // SAFETY: `l` is the `Vec` that `descendants` passed, alive and
        // not otherwise borrowed during EnumChildWindows.
        let v = unsafe { &mut *(l.0 as *mut Vec<HWND>) };
        v.push(h);
        BOOL(1)
    }

    /// Every window inside `dlg`, at any depth.
    fn descendants(dlg: HWND) -> Vec<HWND> {
        let mut v: Vec<HWND> = Vec::new();
        // SAFETY: the callback writes only into `v`, which outlives the
        // synchronous enumeration.
        let _ = unsafe {
            EnumChildWindows(
                Some(dlg),
                Some(collect),
                LPARAM(std::ptr::from_mut(&mut v) as isize),
            )
        };
        v
    }

    fn enabled(h: HWND) -> bool {
        super::super::ui::enabled(h)
    }

    fn visible(h: HWND) -> bool {
        // SAFETY: a window handle; no memory is passed.
        unsafe { IsWindowVisible(h) }.as_bool()
    }

    /// The buttons inside `dlg` (class `Button`, at any depth: a task
    /// dialog hosts them under its own child windows).
    fn buttons(dlg: HWND) -> Vec<Button> {
        descendants(dlg)
            .into_iter()
            .filter(|h| class_of(*h).eq_ignore_ascii_case("Button"))
            .map(|h| Button {
                // SAFETY: a window handle; no memory is passed.
                id: unsafe { GetDlgCtrlID(h) },
                text: text_of(h),
                enabled: enabled(h),
            })
            .collect()
    }

    fn send(dlg: HWND, msg: u32, w: usize, l: isize) {
        // SAFETY: a message to a dialog of this thread with scalar
        // parameters.
        unsafe {
            SendMessageW(dlg, msg, Some(WPARAM(w)), Some(LPARAM(l)));
        }
    }

    fn finish(dlg: HWND) {
        let done = ACTIVE.with(|a| {
            let mut a = a.borrow_mut();
            if a.as_ref().is_some_and(|x| x.dlg == dlg) {
                a.take()
            } else {
                None
            }
        });
        if let Some(a) = done {
            SHOWN.with(|s| s.borrow_mut().push(a.shown));
        }
    }

    /// What to do at this tick of the active dialog `dlg`.
    enum Step {
        Answer(Option<Answer>),
        Cancel,
    }

    fn step(dlg: HWND) -> Option<Step> {
        ACTIVE.with(|a| {
            let mut a = a.borrow_mut();
            let a = a.as_mut().filter(|a| a.dlg == dlg)?;
            a.ticks += 1;
            match a.pressed_at {
                None => {
                    a.pressed_at = Some(a.ticks);
                    Some(Step::Answer(a.answer.clone()))
                }
                Some(at) if a.ticks >= at + GRACE_TICKS => {
                    a.shown.still_open = true;
                    a.pressed_at = Some(u32::MAX - GRACE_TICKS);
                    Some(Step::Cancel)
                }
                Some(_) => None,
            }
        })
    }

    fn record(dlg: HWND, f: impl FnOnce(&mut Shown)) {
        ACTIVE.with(|a| {
            if let Some(a) = a.borrow_mut().as_mut().filter(|a| a.dlg == dlg) {
                f(&mut a.shown);
            }
        });
    }

    /// The callback of a task dialog without one of its own.
    pub(super) unsafe extern "system" fn task_proc(
        dlg: HWND,
        msg: TASKDIALOG_NOTIFICATIONS,
        w: WPARAM,
        _l: LPARAM,
        _data: isize,
    ) -> HRESULT {
        task_note(dlg, msg, w);
        HRESULT(0)
    }

    /// A task dialog's notification: created, a tick of its timer, gone.
    pub(super) fn task_note(dlg: HWND, msg: TASKDIALOG_NOTIFICATIONS, _w: WPARAM) {
        match msg {
            TDN_CREATED => {
                let shown = PENDING
                    .with(|p| p.borrow_mut().take())
                    .unwrap_or_else(|| Shown {
                        kind: "task dialog",
                        ..Shown::default()
                    });
                let answer = ANSWERS.with(|q| q.borrow_mut().pop_front());
                ACTIVE.with(|a| {
                    *a.borrow_mut() = Some(Active {
                        dlg,
                        shown,
                        answer,
                        ticks: 0,
                        pressed_at: None,
                    });
                });
            }
            TDN_TIMER => match step(dlg) {
                Some(Step::Answer(answer)) => {
                    let before = buttons(dlg);
                    let title = text_of(dlg);
                    record(dlg, |s| {
                        s.buttons = before;
                        s.window_title = title;
                    });
                    let Some(a) = answer else {
                        send(dlg, TDM_CLICK_BUTTON.0 as u32, CANCEL as usize, 0);
                        return;
                    };
                    if a.tick {
                        // wParam: checked; lParam: no focus change.
                        send(dlg, TDM_CLICK_VERIFICATION.0 as u32, 1, 0);
                        let after = buttons(dlg);
                        record(dlg, |s| s.after_tick = after);
                    }
                    record(dlg, |s| s.pressed = Some(a.button));
                    send(dlg, TDM_CLICK_BUTTON.0 as u32, a.button as usize, 0);
                }
                Some(Step::Cancel) => send(dlg, TDM_CLICK_BUTTON.0 as u32, CANCEL as usize, 0),
                None => {}
            },
            TDN_DESTROYED => finish(dlg),
            _ => {}
        }
    }

    /// A name or text dialog opened: its answer is taken and its timer
    /// started.
    pub(super) fn text_begin(dlg: HWND, kind: &'static str) {
        let answer = ANSWERS.with(|q| q.borrow_mut().pop_front());
        ACTIVE.with(|a| {
            *a.borrow_mut() = Some(Active {
                dlg,
                shown: Shown {
                    kind,
                    ..Shown::default()
                },
                answer,
                ticks: 0,
                pressed_at: None,
            });
        });
        // SAFETY: a timer of a dialog of this thread; no callback (the
        // dialog procedure gets WM_TIMER).
        unsafe {
            SetTimer(Some(dlg), TEXT_TIMER, 200, None);
        }
    }

    fn item(dlg: HWND, id: i32) -> Option<HWND> {
        // SAFETY: a dialog of this thread; GetDlgItem validates the id.
        unsafe { GetDlgItem(Some(dlg), id) }.ok()
    }

    /// A tick of a name or text dialog's timer.
    pub(super) fn text_tick(dlg: HWND) {
        let press = |id: i32| {
            let ctl = item(dlg, id).map_or(0, |h| h.0 as isize);
            // BN_CLICKED is 0: wParam is the id alone.
            send(dlg, WM_COMMAND, id as usize, ctl);
        };
        match step(dlg) {
            Some(Step::Answer(answer)) => {
                let statics: Vec<(String, bool)> = descendants(dlg)
                    .into_iter()
                    .filter(|h| class_of(*h).eq_ignore_ascii_case("Static"))
                    .map(|h| (text_of(h), visible(h)))
                    .collect();
                let title = text_of(dlg);
                let start = item(dlg, NAME_EDIT).map(text_of).unwrap_or_default();
                let ok = item(dlg, 1).is_some_and(enabled);
                record(dlg, |s| {
                    s.statics = statics;
                    s.window_title = title;
                    s.start = start;
                    s.buttons = vec![Button {
                        id: 1,
                        text: "OK".into(),
                        enabled: ok,
                    }];
                });
                let Some(a) = answer else {
                    press(CANCEL);
                    return;
                };
                for t in &a.texts {
                    let w = wide(t);
                    // SAFETY: a control of a dialog of this thread; the
                    // text is NUL-terminated and alive for the call. The
                    // edit sends EN_CHANGE, which validates at once.
                    let _ = unsafe { SetDlgItemTextW(dlg, NAME_EDIT, PCWSTR(w.as_ptr())) };
                    let ok = item(dlg, 1).is_some_and(enabled);
                    let rule = item(dlg, NAME_RULE_ID).is_some_and(visible);
                    record(dlg, |s| s.fields.push((t.clone(), ok, rule)));
                }
                record(dlg, |s| s.pressed = Some(a.button));
                press(a.button);
            }
            Some(Step::Cancel) => press(CANCEL),
            None => {}
        }
    }

    /// A name or text dialog's call returned: what it showed is kept.
    pub(super) fn text_end() {
        let done = ACTIVE.with(|a| a.borrow_mut().take());
        if let Some(a) = done {
            SHOWN.with(|s| s.borrow_mut().push(a.shown));
        }
    }
}
