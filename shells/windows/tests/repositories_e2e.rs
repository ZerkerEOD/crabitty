//! The bundled Repositories plugin on Windows, end to end with the real
//! program: the branch of the focused pane's repository in the tab strip,
//! the screen opened from the right-click menu, from its default key and
//! from a press on the branch, the plugin and its settings in the Settings
//! window with a field typed into, and the word `repos` of the console
//! program.
//!
//! The programs the workspace built are laid out in a folder of this test
//! as an installed product is, the plugin with its manifest among the
//! bundled ones, and run with private folders (`APPDATA`, `LOCALAPPDATA`,
//! `USERPROFILE`), so nothing of the account's is read or written.
//!
//! What a window holds is read from the report it writes while
//! `<P>_TEST_WINDOW_REPORT` names a folder (`window_report` in the shell;
//! only builds with debug assertions write it). The strip is drawn by the
//! program, so the branch in it is found as a person finds it: the pointer
//! goes along the strip until the tooltip names the branch. The menu and
//! the Settings window are the system's own controls, whose texts any
//! program of the desktop may ask for.
//!
//! Every step prints what it observed (`OBSERVED:`); in a session without a
//! desktop the window's test prints `SKIPPED:`. Without the workspace's
//! programs or the plugin's manifest the tests fail and name what is
//! missing.

#![cfg(windows)]
// The test finds the program's windows and drives them from outside, which
// takes raw Win32 calls; each block says why it is sound.
#![allow(unsafe_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::{Pane, PaneOptions, Waker};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    MOUSE_EVENT_FLAGS, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT, SendInput,
    VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GW_CHILD, GW_HWNDNEXT, GetClassNameW, GetDlgCtrlID, GetForegroundWindow,
    GetMenuItemCount, GetMenuItemRect, GetMenuStringW, GetSystemMetrics, GetWindow, GetWindowRect,
    GetWindowThreadProcessId, HMENU, IsWindowVisible, LB_GETCOUNT, LB_GETTEXT, LB_GETTEXTLEN,
    LB_SETCURSEL, MF_BYPOSITION, PostMessageW, SM_CMONITORS, SMTO_ABORTIFHUNG, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOZORDER, SendMessageTimeoutW, SetCursorPos, SetForegroundWindow, SetWindowPos,
    WM_CHAR, WM_COMMAND, WM_GETTEXT, WM_GETTEXTLENGTH, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP,
};
use windows::core::PCWSTR;

/// How long a window may take to show, or a step to show its result.
const WAIT: Duration = Duration::from_secs(60);
/// The plugin starts after the first frame, in its box.
const SLOW: Duration = Duration::from_secs(150);

const ID: &str = "io.zerkersec.repositories";
/// The branch of the test's repository: nothing else on the screen says it.
const BRANCH: &str = "winmark-pill";
/// A key of the test's settings (virtual key, scan code).
const SETTINGS_KEY: (u16, u16) = (0x77, 0x42); // F8
const ESC: (u16, u16) = (0x1B, 0x01);

/// `MN_GETHMENU` (Microsoft Learn: the menu handle of a menu window).
const MN_GETHMENU: u32 = 0x01E1;
/// The Settings window's list of pages (`ID_PAGES` in `win/settings.rs`).
const PAGES: u16 = 11;
/// Notification codes: `LBN_SELCHANGE`, `EN_KILLFOCUS`.
const LBN_SELCHANGE: usize = 1;
const EN_KILLFOCUS: usize = 0x0200;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn exe(name: &str) -> String {
    format!("{name}.exe")
}

/// The folder cargo built the programs in.
fn built() -> PathBuf {
    let me = std::env::current_exe().expect("test binary");
    me.parent()
        .and_then(Path::parent)
        .expect("target folder")
        .to_path_buf()
}

fn windows_powershell() -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe")
}

/// The product with the plugin, in private folders.
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(tag: &str, more: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("repos-e2e-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["roaming", "local", "home", "bin", "reports", "other"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let real = std::fs::canonicalize(&dir).unwrap();
        let text = real.display().to_string();
        let s = Self {
            root: PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text)),
        };
        let git = s.repository().join(".git");
        for d in ["objects", "refs/heads"] {
            std::fs::create_dir_all(git.join(d)).unwrap();
        }
        std::fs::write(git.join("HEAD"), format!("ref: refs/heads/{BRANCH}\n")).unwrap();
        std::fs::write(
            git.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
        )
        .unwrap();
        s.install();
        std::fs::create_dir_all(s.config().parent().unwrap()).unwrap();
        s.write_config(more);
        s
    }

    fn repository(&self) -> PathBuf {
        self.root.join("code").join("alpha")
    }

    fn config(&self) -> PathBuf {
        self.root
            .join("roaming")
            .join(crabitty_brand::DIR_NAME)
            .join("config.toml")
    }

    /// A plain window whose panes run Windows PowerShell, no other plugin.
    fn write_config(&self, more: &str) {
        let text = format!(
            "[sessiond]\ndefault_persistent = false\n\n\
             [restore]\nafter_crash = \"off\"\nafter_quit = \"off\"\n\n\
             [shell]\nprogram = '{}'\nargs = ['-NoLogo']\n\n\
             [keybinds]\n\"f8\" = \"open_settings\"\n\n\
             {more}\n\
             [plugin.\"{ID}\"]\nfolders = ['{}']\ngithub = false\n",
            windows_powershell().display(),
            self.root.join("code").display()
        );
        std::fs::write(self.config(), text).unwrap();
    }

    fn install(&self) {
        let bin = self.root.join("bin");
        let copy = |from: PathBuf, to: PathBuf| {
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(&from, &to).unwrap_or_else(|e| {
                panic!(
                    "{}: {e} (build the workspace's programs first)",
                    from.display()
                )
            });
        };
        for name in [
            crabitty_brand::BINARY_NAME,
            crabitty_brand::SESSION_BINARY_NAME,
            crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
            crabitty_brand::PANE_HOST_BINARY_NAME,
        ] {
            copy(built().join(exe(name)), bin.join(exe(name)));
        }
        copy(
            built().join(exe(crabitty_brand::CONSOLE_BINARY_NAME)),
            self.console_program(),
        );
        let plugin = bin.join("plugins").join(ID);
        copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/repositories/plugin.toml"),
            plugin.join("plugin.toml"),
        );
        copy(
            built().join("repositories.exe"),
            plugin.join("bin").join("repositories.exe"),
        );
    }

    /// The launcher as a console finds it.
    fn console_program(&self) -> PathBuf {
        self.root
            .join("bin")
            .join(format!("{}.com", crabitty_brand::BINARY_NAME))
    }

    fn vars(&self) -> Vec<(OsString, OsString)> {
        let p = crabitty_brand::ENV_PREFIX;
        let d = |s: &str| self.root.join(s).into_os_string();
        vec![
            ("APPDATA".into(), d("roaming")),
            ("LOCALAPPDATA".into(), d("local")),
            ("USERPROFILE".into(), d("home")),
            ("HOME".into(), d("home")),
            (
                format!("{p}_SESSIOND_SOCKET").into(),
                format!(
                    r"\\.\pipe\{}-repos-e2e-{}",
                    crabitty_brand::DIR_NAME,
                    std::process::id()
                )
                .into(),
            ),
            (format!("{p}_TEST_WINDOW_REPORT").into(), d("reports")),
        ]
    }

    /// What the plugins did (their logs and the log of uses), for a
    /// failure's message.
    fn logs(&self) -> String {
        fn walk(dir: &Path, out: &mut String) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "log" || x == "jsonl") {
                    let b = std::fs::read(&p).unwrap_or_default();
                    out.push_str(&format!(
                        "{}:\n{}\n",
                        p.display(),
                        String::from_utf8_lossy(&b)
                    ));
                }
            }
        }
        let mut out = String::new();
        walk(&self.root.join("local"), &mut out);
        out
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.root).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

/// Ends the program with everything it started when the test stops.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &self.0.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn until<T>(limit: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + limit;
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

// ------------------------------------------------------- windows from outside

/// The visible top-level windows of class `class` of process `pid`.
fn windows_of(pid: u32, class: &str) -> Vec<HWND> {
    let class = wide(class);
    let mut out = Vec::new();
    let mut after: Option<HWND> = None;
    for _ in 0..256 {
        // SAFETY: a NUL-terminated class name alive for the call; `after` is
        // a window the previous call returned (or none).
        let found = unsafe { FindWindowExW(None, after, PCWSTR(class.as_ptr()), PCWSTR::null()) };
        let Ok(hwnd) = found else { break };
        if hwnd.is_invalid() {
            break;
        }
        after = Some(hwnd);
        let mut owner = 0u32;
        // SAFETY: a valid out-pointer; a window that went gives 0.
        unsafe { GetWindowThreadProcessId(hwnd, Some(std::ptr::from_mut(&mut owner))) };
        // SAFETY: scalar argument.
        if owner == pid && unsafe { IsWindowVisible(hwnd) }.as_bool() {
            out.push(hwnd);
        }
    }
    out
}

/// Sends a message and waits at most five seconds for its answer.
fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> Option<usize> {
    let mut answer = 0usize;
    // SAFETY: a window of this desktop; the callers pass scalars, or a
    // buffer that is alive for the call and as large as they say, for
    // messages the system carries between processes (below `WM_USER`).
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            WPARAM(w),
            LPARAM(l),
            SMTO_ABORTIFHUNG,
            5_000,
            Some(std::ptr::from_mut(&mut answer)),
        )
    };
    (ok != LRESULT(0)).then_some(answer)
}

/// The text of a control or a tooltip.
fn text_of(hwnd: HWND) -> String {
    let len = send(hwnd, WM_GETTEXTLENGTH, 0, 0).unwrap_or(0).min(8192);
    let mut buf = vec![0u16; len + 256];
    let n = send(hwnd, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as isize).unwrap_or(0);
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    // SAFETY: a writable buffer whose length the slice carries.
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..usize::try_from(n).unwrap_or(0)])
}

/// The child windows of `hwnd` in the order they were made.
fn children(hwnd: HWND) -> Vec<HWND> {
    let mut out = Vec::new();
    // SAFETY: scalar arguments; a window that went gives an error.
    let mut next = unsafe { GetWindow(hwnd, GW_CHILD) };
    while let Ok(h) = next {
        if h.is_invalid() || out.len() > 4096 {
            break;
        }
        out.push(h);
        // SAFETY: as above.
        next = unsafe { GetWindow(h, GW_HWNDNEXT) };
    }
    out
}

fn control_id(hwnd: HWND) -> u16 {
    // SAFETY: scalar argument.
    let id = unsafe { GetDlgCtrlID(hwnd) };
    u16::try_from(id & 0xFFFF).unwrap_or(0)
}

fn post(hwnd: HWND, msg: u32, w: usize, l: isize) {
    // SAFETY: a window of a process of this account; scalar arguments; a
    // window that went meanwhile makes it fail.
    let _ = unsafe { PostMessageW(Some(hwnd), msg, WPARAM(w), LPARAM(l)) };
}

/// Presses and releases a key in window `hwnd`.
fn press(hwnd: HWND, (vk, scan): (u16, u16)) {
    let down: isize = 1 | ((scan as isize) << 16);
    post(hwnd, WM_KEYDOWN, usize::from(vk), down);
    post(
        hwnd,
        WM_KEYUP,
        usize::from(vk),
        down | (1 << 30) | (1 << 31),
    );
    std::thread::sleep(Duration::from_millis(100));
}

fn type_text(hwnd: HWND, text: &str) {
    for unit in text.encode_utf16() {
        post(hwnd, WM_CHAR, usize::from(unit), 1);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Posts pointer message `msg` at a client point, the system's pointer put
/// there first.
fn pointer(hwnd: HWND, msg: u32, x: i32, y: i32) {
    let mut p = POINT { x, y };
    // SAFETY: a valid in/out POINT.
    let _ = unsafe { ClientToScreen(hwnd, &mut p) };
    // SAFETY: scalar arguments.
    let _ = unsafe { SetCursorPos(p.x, p.y) };
    let at = ((y as u32 & 0xFFFF) << 16) | (x as u32 & 0xFFFF);
    // MK_LBUTTON or MK_RBUTTON with the press.
    let held = match msg {
        WM_LBUTTONDOWN => 1,
        WM_RBUTTONDOWN => 2,
        _ => 0,
    };
    post(hwnd, msg, held, at as i32 as isize);
    std::thread::sleep(Duration::from_millis(60));
}

/// Input as the devices give it, for what is in front or under the pointer.
fn devices(list: &[INPUT]) -> bool {
    // SAFETY: a slice of whole INPUT structures and their size.
    let n = unsafe { SendInput(list, size_of::<INPUT>() as i32) };
    usize::try_from(n) == Ok(list.len())
}

fn key(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                ..Default::default()
            },
        },
    }
}

fn button(flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

/// The outer width and height of a window.
fn size(hwnd: HWND) -> Option<(i32, i32)> {
    let mut r = RECT::default();
    // SAFETY: a valid out-pointer.
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    Some((r.right - r.left, r.bottom - r.top))
}

/// Gives a window an outer size; it stays where it is.
fn resize(hwnd: HWND, width: i32, height: i32) {
    let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
    // SAFETY: a window of a process of this account on this desktop; one
    // that went meanwhile makes the call fail.
    let _ = unsafe { SetWindowPos(hwnd, None, 0, 0, width, height, flags) };
}

/// What a window's report says.
#[derive(Clone, Debug, Default)]
struct Report {
    tabs: usize,
    strip: [i32; 4],
    /// The right end of the last tab shown.
    tabs_end: i32,
    /// The box of the first pane shown.
    pane: [i32; 4],
    /// The strip's pills: the text drawn and the whole text.
    pills: Vec<(String, String)>,
    /// The report's own lines about the strip and what is in it.
    strip_lines: Vec<String>,
    rows: Vec<String>,
}

impl Report {
    fn read(dir: &Path, hwnd: HWND) -> Option<Self> {
        let text = std::fs::read_to_string(dir.join(format!("{:x}.txt", hwnd.0 as usize))).ok()?;
        if text.lines().last() != Some("end") {
            return None;
        }
        let four = |f: &[&str]| -> [i32; 4] {
            let n: Vec<i32> = f.iter().filter_map(|s| s.parse().ok()).collect();
            <[i32; 4]>::try_from(n).unwrap_or_default()
        };
        let mut r = Self::default();
        for l in text.lines() {
            let (k, v) = l.split_once(' ').unwrap_or((l, ""));
            let f: Vec<&str> = v.split(' ').collect();
            if matches!(k, "strip" | "tab" | "pill" | "whole") {
                r.strip_lines.push(l.to_owned());
            }
            match k {
                "tabs" => r.tabs = v.parse().unwrap_or(0),
                "strip" => r.strip = four(&f),
                "tab" if f.len() == 6 => {
                    let b = four(&f[2..]);
                    r.tabs_end = r.tabs_end.max(b[0] + b[2]);
                }
                "pane" if f.len() == 9 && r.pane == [0; 4] => r.pane = four(&f[1..5]),
                "pill" if f.len() >= 5 => r.pills.push((f[4..].join(" "), String::new())),
                "whole" => {
                    if let Some(p) = r.pills.last_mut() {
                        p.1 = v.to_owned();
                    }
                }
                "row" => r.rows.push(v.to_owned()),
                _ => {}
            }
        }
        Some(r)
    }

    fn has(&self, text: &str) -> bool {
        self.rows.iter().any(|r| r.contains(text))
    }

    /// The text the branch's pill draws, when the strip shows it.
    fn branch(&self) -> Option<&str> {
        self.pills
            .iter()
            .find(|(_, whole)| whole.starts_with(BRANCH))
            .map(|(drawn, _)| drawn.as_str())
    }

    /// The strip and the pane's rows, for the log and a failure's message.
    fn told(&self) -> String {
        let rows: Vec<&String> = self.rows.iter().filter(|r| !r.is_empty()).collect();
        format!(
            "the strip:\n  {}\nthe pane's rows: {rows:#?}",
            self.strip_lines.join("\n  ")
        )
    }
}

/// The program's window under test.
struct Desk {
    pid: u32,
    hwnd: HWND,
    reports: PathBuf,
}

impl Desk {
    fn report(&self) -> Report {
        Report::read(&self.reports, self.hwnd).unwrap_or_default()
    }

    /// Waits for a report; `Err` holds the last one.
    fn wait(&self, limit: Duration, f: impl Fn(&Report) -> bool) -> Result<Report, Report> {
        until(limit, || {
            let r = Report::read(&self.reports, self.hwnd)?;
            f(&r).then_some(r)
        })
        .ok_or_else(|| self.report())
    }

    /// Waits for one tab more than `before` that shows the screen, leaves
    /// the screen again and waits for the tab to go.
    fn screen_opened(&self, what: &str, before: usize) -> Result<(), String> {
        // The heading of the list, and the repository in it.
        let shown = self.wait(WAIT, |r| {
            r.tabs == before + 1 && r.has("NAME") && r.has(BRANCH)
        });
        match shown {
            Ok(r) => {
                println!("OBSERVED: {what} opened the screen: {:#?}", r.rows);
                type_text(self.hwnd, "q");
                match self.wait(WAIT, |r| r.tabs == before) {
                    Ok(_) => Ok(()),
                    Err(r) => Err(format!("{what}: q did not close its tab: {r:?}")),
                }
            }
            Err(r) => {
                println!("OBSERVED: {what} did not open the screen: {r:?}");
                Err(format!("{what} did not open the screen"))
            }
        }
    }

    /// Goes along the strip, right of the tabs, until a tooltip names the
    /// branch: where that was, and the tooltip.
    fn find_mark(&self) -> Option<((i32, i32), String)> {
        let r = self.report();
        let y = r.strip[1] + r.strip[3] / 2;
        let mut x = r.strip[0] + r.strip[2] - 4;
        while x > r.tabs_end {
            pointer(self.hwnd, WM_MOUSEMOVE, x, y);
            std::thread::sleep(Duration::from_millis(60));
            for tip in windows_of(self.pid, "tooltips_class32") {
                let text = text_of(tip);
                if text.contains(BRANCH) {
                    return Some(((x, y), text));
                }
            }
            x -= 8;
        }
        None
    }

    /// Opens the right-click menu over the pane: its handle and texts.
    fn menu(&self) -> Option<(HMENU, Vec<String>)> {
        let b = self.report().pane;
        let (x, y) = (b[0] + b[2] / 2, b[1] + b[3] / 2);
        pointer(self.hwnd, WM_MOUSEMOVE, x, y);
        pointer(self.hwnd, WM_RBUTTONDOWN, x, y);
        pointer(self.hwnd, WM_RBUTTONUP, x, y);
        let window = until(WAIT, || windows_of(self.pid, "#32768").first().copied())?;
        let menu = HMENU(send(window, MN_GETHMENU, 0, 0)? as *mut _);
        // SAFETY: a menu handle the system gave for an open menu.
        let n = unsafe { GetMenuItemCount(Some(menu)) }.max(0);
        let texts = (0..n)
            .map(|i| {
                let mut buf = [0u16; 256];
                // SAFETY: as above, a position in the menu, a writable
                // buffer whose length the slice carries.
                let len = unsafe { GetMenuStringW(menu, i as u32, Some(&mut buf), MF_BYPOSITION) };
                String::from_utf16_lossy(&buf[..usize::try_from(len).unwrap_or(0)])
            })
            .collect();
        Some((menu, texts))
    }
}

/// Clicks item `i` of an open menu with the pointer.
fn click_item(menu: HMENU, i: usize) -> bool {
    let mut r = RECT::default();
    // SAFETY: an open menu's handle, a position in it, a valid out-pointer.
    if unsafe { GetMenuItemRect(None, menu, i as u32, &mut r) }.is_err() {
        return false;
    }
    let (x, y) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
    for dx in [-3, 0] {
        // SAFETY: scalar arguments.
        let _ = unsafe { SetCursorPos(x + dx, y) };
        std::thread::sleep(Duration::from_millis(200));
    }
    devices(&[button(MOUSEEVENTF_LEFTDOWN), button(MOUSEEVENTF_LEFTUP)])
}

/// The pages' texts of the Settings window's list.
fn pages(list: HWND) -> Vec<String> {
    let n = send(list, LB_GETCOUNT, 0, 0).unwrap_or(0).min(500);
    (0..n)
        .map(|i| {
            let len = send(list, LB_GETTEXTLEN, i, 0).unwrap_or(0).min(4096);
            let mut buf = vec![0u16; len + 1];
            send(list, LB_GETTEXT, i, buf.as_mut_ptr() as isize);
            String::from_utf16_lossy(&buf[..len])
        })
        .collect()
}

/// Shows page `i` as a click in the list does; the page's texts, each with
/// its control.
fn show_page(settings: HWND, list: HWND, i: usize) -> Vec<(HWND, String, String)> {
    send(list, LB_SETCURSEL, i, 0);
    send(
        settings,
        WM_COMMAND,
        (LBN_SELCHANGE << 16) | usize::from(PAGES),
        list.0 as isize,
    );
    children(settings)
        .into_iter()
        .map(|h| (h, class_of(h), text_of(h)))
        .collect()
}

/// Types `text` into the field of the row titled `title`, leaves the field,
/// and says what the field then holds.
fn fill(settings: HWND, page: &[(HWND, String, String)], title: &str, text: &str) -> String {
    let field = page
        .iter()
        .skip_while(|(_, _, t)| t != title)
        .find(|(_, class, _)| class.eq_ignore_ascii_case("edit"));
    let Some((field, ..)) = field else {
        return format!("no field under {title:?}");
    };
    type_text(*field, text);
    let _ = until(Duration::from_secs(10), || {
        text_of(*field).contains(text).then_some(())
    });
    let holds = text_of(*field);
    let id = usize::from(control_id(*field));
    send(
        settings,
        WM_COMMAND,
        (EN_KILLFOCUS << 16) | id,
        field.0 as isize,
    );
    holds
}

// Broken, on Windows the plugin would load without a way in or without its
// mark: no branch in the tab strip, a menu entry, a default key or a press
// on the branch that opens nothing, or settings that cannot be typed into.
#[test]
fn the_plugin_in_a_window() {
    // SAFETY: scalar argument.
    if unsafe { GetSystemMetrics(SM_CMONITORS) } < 1 {
        println!("SKIPPED: this session has no desktop with a monitor");
        return;
    }
    // Coordinates in physical pixels, as the program's.
    // SAFETY: a predefined context.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let sandbox = Sandbox::new(
        "window",
        "[plugins]\ndisabled = [\"io.zerkersec.agents\", \"io.zerkersec.audit-log\"]\n",
    );
    let program = sandbox
        .root
        .join("bin")
        .join(exe(crabitty_brand::BINARY_NAME));
    let child = Command::new(program)
        .arg("--new-instance")
        .envs(sandbox.vars())
        .current_dir(&sandbox.root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the program starts");
    let running = Running(child);
    let pid = running.0.id();
    let class = |s: &str| format!("{}.{s}", crabitty_brand::APP_ID);
    let hwnd = until(WAIT, || {
        windows_of(pid, &class("Terminal")).first().copied()
    })
    .expect("the program's window shows");
    let desk = Desk {
        pid,
        hwnd,
        reports: sandbox.root.join("reports"),
    };
    let ready = desk.wait(WAIT, |r| {
        r.tabs == 1 && r.rows.iter().any(|l| l.starts_with("PS "))
    });
    println!("OBSERVED: the first window: {ready:?}");
    ready.expect("PowerShell's prompt in the first window");
    let mut failed: Vec<String> = Vec::new();

    // Into the repository, as a person goes there: a window's first shell
    // starts in the home folder, wherever the program was started from.
    type_text(hwnd, &format!("cd '{}'\r", sandbox.repository().display()));
    // The prompt may be longer than a row; the typed line has no `>`.
    let there = desk.wait(WAIT, |r| r.rows.concat().contains(r"code\alpha>"));
    println!(
        "OBSERVED: the prompt is in the repository: {}",
        there.is_ok()
    );
    if let Err(r) = &there {
        failed.push(format!("cd did not reach the repository\n{}", r.told()));
    }

    // The branch in the strip.
    let started = Instant::now();
    let shown = desk.wait(SLOW, |r| r.branch().is_some());
    println!(
        "OBSERVED: the strip has the branch after {:?}: {}, {}",
        started.elapsed(),
        shown.is_ok(),
        desk.report().told()
    );
    let mark = shown
        .ok()
        .and_then(|_| until(Duration::from_secs(30), || desk.find_mark()));
    println!("OBSERVED: the tooltip of the branch: {mark:?}");
    match mark {
        None => failed.push(format!(
            "no tooltip in the strip names the branch\n{}\nthe plugins' logs:\n{}",
            desk.report().told(),
            sandbox.logs()
        )),
        Some(((x, y), _)) => {
            pointer(hwnd, WM_LBUTTONDOWN, x, y);
            pointer(hwnd, WM_LBUTTONUP, x, y);
            if let Err(e) = desk.screen_opened("a press on the branch", 1) {
                failed.push(e);
            }
        }
    }

    // The window made narrower step by step from a width at which the
    // branch is whole: before it has no room at all, the strip draws it cut
    // in the middle.
    if let Some((first, height)) = size(hwnd) {
        let whole = |r: &Report| r.branch().is_some_and(|b| b.starts_with(BRANCH));
        let mut width = first;
        let mut from = desk.wait(Duration::from_secs(20), whole);
        while from.is_err() && width < first + 400 {
            width += 100;
            resize(hwnd, width, height);
            from = desk.wait(Duration::from_secs(3), whole);
        }
        println!(
            "OBSERVED: the branch is whole at {width} (the window was {first}): {}, {}",
            from.is_ok(),
            desk.report().told()
        );
        let mut at = width;
        let mut cut = None;
        while from.is_ok() && cut.is_none() && at > 200 {
            at -= 10;
            resize(hwnd, at, height);
            std::thread::sleep(Duration::from_millis(150));
            let r = desk.report();
            let Some(label) = r.branch().filter(|b| !b.starts_with(BRANCH)) else {
                continue;
            };
            let word = label.split(' ').next().unwrap_or_default();
            let of_it = word.split_once('\u{2026}').is_some_and(|(a, b)| {
                a.len() + b.len() >= 2 && BRANCH.starts_with(a) && BRANCH.ends_with(b)
            });
            if of_it {
                cut = Some((at, label.to_owned()));
            }
        }
        println!(
            "OBSERVED: narrowed to {at}, the branch is drawn as {cut:?}, {}",
            desk.report().told()
        );
        let tip = cut.as_ref().and_then(|_| desk.find_mark());
        println!("OBSERVED: the tooltip of the cut branch: {tip:?}");
        if from.is_err() {
            failed.push(format!(
                "the branch is not whole in a window {width} wide\n{}",
                desk.report().told()
            ));
        } else if cut.is_none() {
            failed.push(format!(
                "a narrow window never drew the branch cut\n{}",
                desk.report().told()
            ));
        } else if tip.is_none() {
            failed.push(format!(
                "the cut branch has no tooltip that names it\n{}",
                desk.report().told()
            ));
        }
        resize(hwnd, first, height);
        std::thread::sleep(Duration::from_millis(500));
    } else {
        failed.push("the window's size was not read".to_owned());
    }

    // The right-click menu.
    match desk.menu() {
        None => failed.push("no right-click menu opened".to_owned()),
        Some((menu, texts)) => {
            println!("OBSERVED: the right-click menu: {texts:?}");
            match texts.iter().position(|t| t.contains("Repositories")) {
                None => {
                    press(hwnd, ESC);
                    failed.push("the right-click menu has no entry of the plugin".to_owned());
                }
                Some(i) => {
                    println!("OBSERVED: the entry was clicked: {}", click_item(menu, i));
                    if let Err(e) = desk.screen_opened("the menu entry", 1) {
                        failed.push(e);
                    }
                }
            }
        }
    }

    // The default key, as a keyboard gives it: only to the window in front.
    // SAFETY: a window of this desktop.
    let _ = unsafe { SetForegroundWindow(hwnd) };
    std::thread::sleep(Duration::from_millis(500));
    // SAFETY: no arguments.
    if unsafe { GetForegroundWindow() } == hwnd {
        let (ctrl, alt, g) = (0x11, 0x12, 0x47);
        let sent = devices(&[
            key(ctrl, false),
            key(alt, false),
            key(g, false),
            key(g, true),
            key(alt, true),
            key(ctrl, true),
        ]);
        println!("OBSERVED: Ctrl+Alt+G sent: {sent}");
        if let Err(e) = desk.screen_opened("Ctrl+Alt+G", 1) {
            failed.push(e);
        }
    } else {
        println!(
            "SKIPPED: Ctrl+Alt+G: this desktop does not let the test put the window in front, \
             and a key with Ctrl and Alt held goes only to the window in front"
        );
    }

    // The plugin and its settings.
    press(hwnd, SETTINGS_KEY);
    let settings = until(WAIT, || {
        windows_of(pid, &class("Settings")).first().copied()
    });
    let list = settings.and_then(|s| children(s).into_iter().find(|h| control_id(*h) == PAGES));
    if let (Some(settings), Some(list)) = (settings, list) {
        let names = pages(list);
        println!("OBSERVED: the pages of Settings: {names:?}");
        let texts = |i: usize| -> Vec<(HWND, String, String)> { show_page(settings, list, i) };
        match names.iter().position(|n| n == "Plugins") {
            None => failed.push("Settings has no page Plugins".to_owned()),
            Some(i) => {
                let page = texts(i);
                let named: Vec<&String> = page
                    .iter()
                    .map(|(_, _, t)| t)
                    .filter(|t| t.contains("Repositories"))
                    .collect();
                println!("OBSERVED: the page Plugins says {named:?}");
                if named.is_empty() {
                    failed.push("the page Plugins does not list it".to_owned());
                }
            }
        }
        let own = names
            .iter()
            .position(|n| n.contains("Repositories") && n != "Plugins");
        match own {
            None => failed.push("Settings has no page for its settings".to_owned()),
            Some(i) => {
                let page = texts(i);
                let shown: Vec<&String> = page
                    .iter()
                    .map(|(_, _, t)| t)
                    .filter(|t| !t.is_empty())
                    .collect();
                println!("OBSERVED: its page: {shown:#?}");
                let holds = fill(settings, &page, "Editor", "my-editor");
                println!("OBSERVED: the field Editor holds {holds:?}");
                let written = |text: &str| {
                    until(Duration::from_secs(20), || {
                        let c = std::fs::read_to_string(sandbox.config()).ok()?;
                        c.contains(text).then_some(())
                    })
                    .is_some()
                };
                if !written("editor = \"my-editor\"") {
                    failed.push("the editor typed into its field was not saved".to_owned());
                }
                // Another location behind the one that is there. The page
                // is built again once more when the program has read the
                // saved change, some time after it is in the file: the
                // field is the one to type into when it stayed the same
                // for two seconds.
                let other = sandbox.root.join("other").display().to_string();
                let field_now = || -> Option<HWND> {
                    children(settings)
                        .into_iter()
                        .skip_while(|h| text_of(*h) != "Locations")
                        .find(|h| class_of(*h).eq_ignore_ascii_case("edit"))
                };
                let mut last = (None, Instant::now());
                let settled = until(Duration::from_secs(30), || {
                    let now = field_now();
                    if now != last.0 {
                        last = (now, Instant::now());
                    }
                    now.filter(|_| last.1.elapsed() > Duration::from_secs(2))
                });
                println!("OBSERVED: the field Locations stays: {}", settled.is_some());
                if let Some(h) = settled {
                    // EM_SETSEL: the caret behind what is there.
                    let end = text_of(h).encode_utf16().count();
                    send(h, 0x00B1, end, end as isize);
                }
                let page: Vec<(HWND, String, String)> = children(settings)
                    .into_iter()
                    .map(|h| (h, class_of(h), text_of(h)))
                    .collect();
                let holds = fill(settings, &page, "Locations", &format!(", {other}"));
                println!("OBSERVED: the field Locations holds {holds:?}");
                let both = until(Duration::from_secs(20), || {
                    let c = std::fs::read_to_string(sandbox.config()).ok()?;
                    let plain = c.replace("\\\\", "\\");
                    let code = sandbox.root.join("code").display().to_string();
                    (plain.contains(&other) && plain.contains(&code)).then_some(())
                });
                if both.is_none() {
                    failed.push("the location typed into its field was not saved".to_owned());
                }
            }
        }
        println!(
            "OBSERVED: the config file afterwards:\n{}",
            std::fs::read_to_string(sandbox.config()).unwrap_or_default()
        );
    } else {
        failed.push("the Settings window with its pages did not open".to_owned());
    }
    drop(running);
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
}

fn rows(p: &Pane) -> String {
    let t = p.lock();
    (0..t.size().rows)
        .filter_map(|r| t.grid().active_row(r))
        .map(|r| r.text().trim_end().to_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

// Broken, there would be no way to the screen on Windows over ssh or in the
// terminal client: the word would start the program without a console, not
// find the plugin's program, or open a plugin that is switched off.
#[test]
fn the_word_repos_of_the_console_program() {
    let sandbox = Sandbox::new("word", "");
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let mut opts = PaneOptions {
        command: Default::default(),
        size: Default::default(),
        engine: Default::default(),
    };
    // Typed at the prompt of cmd by its name alone, as a person does: cmd
    // then finds the console build and waits for it.
    opts.command.program = PathBuf::from(system)
        .join("System32")
        .join("cmd.exe")
        .into_os_string();
    opts.command.args = vec!["/d".into()];
    opts.command.cwd = Some(sandbox.repository());
    opts.command.inherit_env = true;
    let bin = sandbox.root.join("bin");
    let old = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&old)))
        .expect("a PATH");
    opts.command.env = sandbox
        .vars()
        .into_iter()
        .chain([("PATH".into(), path)])
        .map(|(k, v)| (k, Some(v)))
        .collect();
    opts.size.cols = 100;
    opts.size.rows = 30;
    let pane = Pane::spawn_local(opts, Arc::new(NoWake)).expect("a pseudoconsole");
    let shows = |what: &str, text: &str| {
        let ok = until(WAIT, || rows(&pane).contains(text).then_some(())).is_some();
        println!("OBSERVED: {what}: {ok}\n{}", rows(&pane));
        assert!(ok, "{what}: no {text:?}");
    };
    let typed = |s: &str| pane.write(s.as_bytes().to_vec());
    shows("the prompt", ">");
    typed(&format!("{} repos .\r", crabitty_brand::BINARY_NAME));
    shows("the screen from the word repos", "NAME");
    shows("the repository in it", BRANCH);
    typed("q");
    let gone = until(WAIT, || (!rows(&pane).contains("NAME")).then_some(()));
    assert!(gone.is_some(), "q did not leave: {}", rows(&pane));
    // The prompt reads a line again, and has the screen's exit status.
    typed("echo STATUS-%ERRORLEVEL%-\r");
    shows("the prompt afterwards", "STATUS-0-");

    sandbox.write_config(&format!("[plugins]\ndisabled = [\"{ID}\"]\n"));
    let out = Command::new(sandbox.console_program())
        .arg("repos")
        .envs(sandbox.vars())
        .current_dir(sandbox.repository())
        .stdin(Stdio::null())
        .output()
        .expect("the console program starts");
    let said = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    println!(
        "OBSERVED: with the plugin off: {:?}, {said:?}",
        out.status.code()
    );
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("switched off"), "{said}");
    assert!(out.stdout.is_empty());
}
