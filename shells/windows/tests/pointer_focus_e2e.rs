//! Focus that follows the pointer, and the first press in a pane without
//! the focus, on Windows, end to end with the real program: a window split
//! into a left and a right pane, each showing a known line, driven with
//! the pointer and key messages the window handles.
//!
//! 1. two pointer moves into the left pane: it takes the focus;
//! 2. F8 (`focus_pane:right` in the settings): the right pane has it;
//! 3. a pointer move to the same place: the right pane keeps it;
//! 4. a move of two pixels: the right pane keeps it;
//! 5. a move of 40 pixels inside the left pane: the left pane takes it;
//! 6. with `splits.focus_follows_mouse` switched off in the settings file,
//!    one press over the right pane's line, a move and the release: the
//!    right pane has the focus and its line is the selection.
//!
//! The program is the launcher the workspace built next to this test, run
//! with private folders as in `tests/moves_e2e.rs`. Keys are posted
//! `WM_KEYDOWN` and `WM_KEYUP` with their scan codes; the pointer is posted
//! `WM_MOUSEMOVE`, `WM_LBUTTONDOWN` and `WM_LBUTTONUP`, with the system's
//! pointer put on the same point first (`SetCursorPos`), so the window's
//! leave tracking sees the pointer over it and a move the system makes up
//! itself agrees with the posted one. What the window holds (which pane
//! has the focus, where each pane and its first cell are, the selected
//! text, whether it has the keyboard) is read from the report it writes
//! while `<P>_TEST_WINDOW_REPORT` names a folder (the shell's
//! `window_report`; only builds with debug assertions write it).
//!
//! Every step prints what it observed (`OBSERVED:`); without the program,
//! or in a session without a desktop, the test prints `SKIPPED:` and
//! passes.

#![cfg(windows)]
// The test finds the program's window, places it and posts it keys and
// pointer messages from outside, which takes a few raw Win32 calls; each
// block says why it is sound.
#![allow(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetSystemMetrics, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
    SM_CMONITORS, SWP_NOZORDER, SetCursorPos, SetForegroundWindow, SetWindowPos, WM_CHAR,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
};
use windows::core::PCWSTR;

/// How long the window may take to show, or a step to show its result.
const WAIT: Duration = Duration::from_secs(60);

/// How long a step where nothing is to change is given before it is read.
const STILL: Duration = Duration::from_millis(600);

/// Keys of the settings (virtual key, scan code).
const FOCUS_RIGHT: (u16, u16) = (0x77, 0x42); // F8
const SPLIT_RIGHT: (u16, u16) = (0x78, 0x43); // F9
const ENTER: (u16, u16) = (0x0D, 0x1C);

/// `MK_LBUTTON` in a pointer message's `wParam`.
const MK_LBUTTON: usize = 0x0001;

/// The lines `echo` prints in the left and the right pane.
const LEFT_TEXT: &str = "pfleft";
const RIGHT_TEXT: &str = "pfright";

/// Where the window goes and its size.
const PLACE: (i32, i32) = (20, 20);
const SIZE: (i32, i32) = (900, 480);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn launcher() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary");
    exe.parent()
        .and_then(Path::parent)
        .expect("target folder")
        .join(format!("{}.exe", crabitty_brand::BINARY_NAME))
}

fn cmd() -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
        .join("System32")
        .join("cmd.exe")
}

/// The settings: an ordinary window whose panes run `cmd.exe`, no
/// plugins, nothing brought back from an earlier run, focus following the
/// pointer (set here, not left to the default), and the keys of this test
/// (`focus_pane` has no default key).
fn settings(follows: bool) -> String {
    format!(
        "[sessiond]\ndefault_persistent = false\n\n[plugins]\nenabled = false\n\n\
         [restore]\nafter_crash = \"off\"\nafter_quit = \"off\"\n\n\
         [shell]\nprogram = '{}'\n\n\
         [splits]\nfocus_follows_mouse = {follows}\n\n\
         [keybinds]\n\"f8\" = \"focus_pane:right\"\n\"f9\" = \"split_right\"\n",
        cmd().display()
    )
}

/// The folders the program is given instead of the account's.
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("pointer-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["roaming", "local", "home", "xdg", "reports"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let s = Self { root };
        std::fs::create_dir_all(s.config().parent().expect("config folder")).unwrap();
        s.write_settings(true);
        s
    }

    fn config(&self) -> PathBuf {
        self.root
            .join("roaming")
            .join(crabitty_brand::DIR_NAME)
            .join("config.toml")
    }

    fn write_settings(&self, follows: bool) {
        std::fs::write(self.config(), settings(follows)).unwrap();
    }

    fn reports(&self) -> PathBuf {
        self.root.join("reports")
    }

    /// Starts the program in the private folders, as a process of its own,
    /// with the window reports on and a session daemon nobody runs (the
    /// window is an ordinary one).
    fn start(&self) -> Child {
        let xdg = self.root.join("xdg");
        let mut c = Command::new(launcher());
        c.arg("--new-instance")
            .env("APPDATA", self.root.join("roaming"))
            .env("LOCALAPPDATA", self.root.join("local"))
            .env("USERPROFILE", self.root.join("home"))
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", xdg.join("config"))
            .env("XDG_DATA_HOME", xdg.join("data"))
            .env("XDG_STATE_HOME", xdg.join("state"))
            .env("XDG_CACHE_HOME", xdg.join("cache"))
            .env("XDG_RUNTIME_DIR", xdg.join("run"))
            .env(
                format!("{}_TEST_WINDOW_REPORT", crabitty_brand::ENV_PREFIX),
                self.reports(),
            )
            .env(
                format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX),
                format!(
                    r"\\.\pipe\{}-pointer-e2e-{}",
                    crabitty_brand::DIR_NAME,
                    std::process::id()
                ),
            )
            .current_dir(self.root.join("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c.spawn().expect("the program starts")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // The program's processes may hold files a moment longer.
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.root).is_ok() || !self.root.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

/// Ends the program when the test stops, whatever happened.
struct Running(Option<Child>);

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            // The whole tree: the program starts its window process.
            let _ = Command::new("taskkill")
                .args(["/T", "/F", "/PID", &c.id().to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// The first visible terminal window of process `pid`.
fn terminal_window(pid: u32) -> Option<HWND> {
    let class = wide(&format!("{}.Terminal", crabitty_brand::APP_ID));
    let mut after: Option<HWND> = None;
    for _ in 0..256 {
        // SAFETY: a NUL-terminated class name alive for the call; a null
        // parent walks the top-level windows; `after` is a window the
        // previous call returned (or none).
        let found = unsafe { FindWindowExW(None, after, PCWSTR(class.as_ptr()), PCWSTR::null()) };
        let Ok(hwnd) = found else { break };
        if hwnd.is_invalid() {
            break;
        }
        after = Some(hwnd);
        let mut owner = 0u32;
        // SAFETY: a valid out-pointer; a window that went meanwhile gives 0.
        unsafe { GetWindowThreadProcessId(hwnd, Some(std::ptr::from_mut(&mut owner))) };
        // SAFETY: scalar argument.
        let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
        if visible && owner == pid {
            return Some(hwnd);
        }
    }
    None
}

/// What the window's report says (`window_report` in the shell), the
/// parts this test reads.
#[derive(Clone, Debug, Default)]
struct Report {
    panes: Vec<u64>,
    rows: Vec<String>,
    keyboard: bool,
    scale: f64,
    follows: bool,
    focused: Option<u64>,
    /// (pane, box, box of its first cell).
    shown: Vec<(u64, [i32; 4], [i32; 4])>,
    selection: Option<String>,
}

fn four(v: &[&str]) -> Option<[i32; 4]> {
    let n: Vec<i32> = v.iter().filter_map(|s| s.parse().ok()).collect();
    (n.len() == 4).then(|| [n[0], n[1], n[2], n[3]])
}

impl Report {
    /// The report of window `hwnd` in `dir`, when it is whole.
    fn read(dir: &Path, hwnd: HWND) -> Option<Self> {
        let path = dir.join(format!("{:x}.txt", hwnd.0 as usize));
        let text = std::fs::read_to_string(path).ok()?;
        if text.lines().last() != Some("end") {
            return None;
        }
        let mut r = Self::default();
        for l in text.lines() {
            let (k, v) = l.split_once(' ').unwrap_or((l, ""));
            let f: Vec<&str> = v.split(' ').collect();
            match k {
                "panes" => {
                    r.panes = v.split(',').filter_map(|p| p.parse().ok()).collect();
                }
                "row" => r.rows.push(v.to_owned()),
                "keyboard" => r.keyboard = v == "true",
                "scale" => r.scale = v.parse().unwrap_or(1.0),
                "follows" => r.follows = v == "true",
                "focused" => r.focused = v.parse().ok(),
                "pane" if f.len() == 9 => {
                    if let (Ok(id), Some(b), Some(c)) =
                        (f[0].parse(), four(&f[1..5]), four(&f[5..]))
                    {
                        r.shown.push((id, b, c));
                    }
                }
                "selection" => r.selection = Some(v.to_owned()),
                _ => {}
            }
        }
        Some(r)
    }

    fn line(&self) -> String {
        format!(
            "keyboard {} scale {} follows {} focused {:?} panes {:?} shown {:?} selection {:?}",
            self.keyboard,
            self.scale,
            self.follows,
            self.focused,
            self.panes,
            self.shown,
            self.selection
        )
    }
}

/// Waits until `cond` holds or `WAIT` passed: the value, or `None`.
fn until<T>(mut cond: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + WAIT;
    loop {
        if let Some(v) = cond() {
            return Some(v);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Waits until the report of `hwnd` holds `cond`; the last report read.
fn until_report(dir: &Path, hwnd: HWND, cond: impl Fn(&Report) -> bool) -> (bool, Report) {
    let mut last = Report::default();
    let ok = until(|| {
        let r = Report::read(dir, hwnd)?;
        let hit = cond(&r);
        last = r;
        hit.then_some(())
    })
    .is_some();
    (ok, last)
}

/// Presses and releases a key in window `hwnd`, with the `lParam` a
/// keyboard gives.
fn press(hwnd: HWND, (vk, scan): (u16, u16)) {
    let down: isize = 1 | ((scan as isize) << 16);
    let up = down | (1 << 30) | (1 << 31);
    for (msg, lp) in [(WM_KEYDOWN, down), (WM_KEYUP, up)] {
        // SAFETY: a window of a process of this account on this desktop;
        // scalar arguments; a window that went meanwhile makes it fail.
        let _ = unsafe { PostMessageW(Some(hwnd), msg, WPARAM(usize::from(vk)), LPARAM(lp)) };
    }
    std::thread::sleep(Duration::from_millis(150));
}

/// Types `text` and Enter into window `hwnd`.
fn type_line(hwnd: HWND, text: &str) {
    for unit in text.encode_utf16() {
        // SAFETY: as in `press`.
        let _ = unsafe { PostMessageW(Some(hwnd), WM_CHAR, WPARAM(usize::from(unit)), LPARAM(1)) };
        std::thread::sleep(Duration::from_millis(15));
    }
    press(hwnd, ENTER);
}

/// Posts pointer message `msg` at client point (`x`, `y`) of `hwnd`, the
/// left button held when `held`, with the system's pointer put on the same
/// point of the screen first.
fn pointer(hwnd: HWND, msg: u32, (x, y): (i32, i32), held: bool) {
    let mut p = POINT { x, y };
    // SAFETY: a valid in/out POINT; a window that went leaves it as is.
    let _ = unsafe { ClientToScreen(hwnd, &mut p) };
    // SAFETY: scalar arguments; on a desktop that refuses it the pointer
    // stays where it is and only the posted message counts.
    let _ = unsafe { SetCursorPos(p.x, p.y) };
    let lp = ((y as u32 & 0xFFFF) << 16) | (x as u32 & 0xFFFF);
    let wp = if held { MK_LBUTTON } else { 0 };
    // SAFETY: as in `press`.
    let _ = unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wp), LPARAM(lp as i32 as isize)) };
    std::thread::sleep(Duration::from_millis(150));
}

/// A pointer move with no button held.
fn hover(hwnd: HWND, at: (i32, i32)) {
    pointer(hwnd, WM_MOUSEMOVE, at, false);
}

/// Whether the test can run here; prints why not.
fn can_run() -> bool {
    let exe = launcher();
    if !exe.is_file() {
        println!(
            "SKIPPED: the program was not built next to this test ({})",
            exe.display()
        );
        return false;
    }
    // SAFETY: scalar argument.
    if unsafe { GetSystemMetrics(SM_CMONITORS) } < 1 {
        println!("SKIPPED: this session has no desktop with a monitor");
        return false;
    }
    // Coordinates in physical pixels, as the program's. A second call in
    // the same process fails, which is fine.
    // SAFETY: a predefined context.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    true
}

/// The name of pane `p` in the report's terms.
fn name(p: Option<u64>, left: u64, right: u64) -> String {
    match p {
        Some(p) if p == left => "left".into(),
        Some(p) if p == right => "right".into(),
        other => format!("{other:?}"),
    }
}

/// Reads step `n`: once `want` has the focus (or the wait is over), or
/// after a pause when nothing is to change (`want` = `None`). The pane
/// that has the focus, by name, and the report.
fn step(dir: &Path, hwnd: HWND, n: u8, want: Option<u64>, panes: (u64, u64)) -> String {
    let r = match want {
        Some(p) => until_report(dir, hwnd, |r| r.focused == Some(p)).1,
        None => {
            std::thread::sleep(STILL);
            Report::read(dir, hwnd).unwrap_or_default()
        }
    };
    let got = name(r.focused, panes.0, panes.1);
    println!("OBSERVED: step {n}: focused {got}; {}", r.line());
    got
}

#[test]
fn the_pane_under_the_pointer_takes_the_focus_and_the_first_press_selects() {
    // Broken, this shows the pane under the pointer not taking the focus
    // when the pointer moves, a still pointer (a move to the same place,
    // a move of two pixels) undoing a focus change made by a key, or the
    // first press in a pane without the focus only focusing it, with
    // nothing selected.
    if !can_run() {
        return;
    }
    let sandbox = Sandbox::new();
    let child = sandbox.start();
    let pid = child.id();
    let _running = Running(Some(child));
    let dir = sandbox.reports();
    let hwnd = until(|| terminal_window(pid)).expect("the window shows");
    let (ok, r) = until_report(&dir, hwnd, |r| r.panes.len() == 1 && r.follows);
    println!("OBSERVED: the window: {ok} {}", r.line());
    assert!(
        ok,
        "the window wrote no report with one pane and focus following the pointer: the test \
         variable did not reach it, the program was built without debug assertions, or the \
         settings were not read ({})",
        dir.display()
    );
    // SAFETY: a window of a process of this account on this desktop; a
    // window that went meanwhile makes the calls fail. The system may
    // refuse to bring it to the front; the report says whether the window
    // has the keyboard.
    unsafe {
        let _ = SetWindowPos(hwnd, None, PLACE.0, PLACE.1, SIZE.0, SIZE.1, SWP_NOZORDER);
        let _ = SetForegroundWindow(hwnd);
    }
    std::thread::sleep(Duration::from_millis(500));

    // A left and a right pane, each with its line.
    type_line(hwnd, "cls");
    type_line(hwnd, &format!("echo {LEFT_TEXT}"));
    let (ok, r) = until_report(&dir, hwnd, |r| r.rows.iter().any(|l| l.trim() == LEFT_TEXT));
    println!("OBSERVED: the left pane's line: {ok} {:?}", r.rows);
    assert!(ok, "the first pane shows its line: {:?}", r.rows);
    press(hwnd, SPLIT_RIGHT);
    let (ok, r) = until_report(&dir, hwnd, |r| r.shown.len() == 2);
    println!("OBSERVED: F9 split the window: {ok} {}", r.line());
    assert!(ok, "the key of the settings split the window: {}", r.line());
    std::thread::sleep(Duration::from_millis(500));
    type_line(hwnd, "cls");
    type_line(hwnd, &format!("echo {RIGHT_TEXT}"));
    let (ok, r) = until_report(&dir, hwnd, |r| {
        r.rows.iter().any(|l| l.trim() == RIGHT_TEXT)
    });
    println!("OBSERVED: the right pane's line: {ok} {:?}", r.rows);
    assert!(ok, "the new pane shows its line: {:?}", r.rows);
    let text_row = r
        .rows
        .iter()
        .position(|l| l.trim() == RIGHT_TEXT)
        .expect("the right pane's line");
    let mut shown = r.shown.clone();
    shown.sort_by_key(|(_, b, _)| b[0]);
    let [(left, lb, _), (right, _, rc)] = [shown[0], shown[1]];
    assert_eq!(
        r.focused,
        Some(right),
        "the split focuses the new pane, on the right: {}",
        r.line()
    );
    println!(
        "OBSERVED: keyboard {} (the window has the keyboard)",
        r.keyboard
    );

    // Client pixels; the distances are logical pixels times the scale.
    let s = if r.scale > 0.0 { r.scale } else { 1.0 };
    let px = |v: f64| (v * s).round() as i32;
    let p1 = (lb[0] + lb[2] / 5, lb[1] + lb[3] / 2);
    let p2 = (p1.0 + px(30.0), p1.1);
    let p4 = (p2.0 + px(2.0), p2.1 + px(2.0));
    let p5 = (p2.0 + px(40.0), p2.1);
    let inside =
        |p: (i32, i32)| p.0 > lb[0] && p.0 < lb[0] + lb[2] && p.1 > lb[1] && p.1 < lb[1] + lb[3];
    assert!(
        [p1, p2, p4, p5].into_iter().all(inside),
        "every place of steps 1 to 5 is in the left pane {lb:?}: {:?}",
        [p1, p2, p4, p5]
    );
    let panes = (left, right);

    // 1. Two moves into the left pane.
    hover(hwnd, p1);
    hover(hwnd, p2);
    assert_eq!(
        step(&dir, hwnd, 1, Some(left), panes),
        "left",
        "two moves into the left pane give it the focus"
    );
    // 2. The key of `focus_pane:right`.
    press(hwnd, FOCUS_RIGHT);
    assert_eq!(
        step(&dir, hwnd, 2, Some(right), panes),
        "right",
        "the key of focus_pane:right moves the focus"
    );
    // 3. A move to the very same place.
    hover(hwnd, p2);
    assert_eq!(
        step(&dir, hwnd, 3, None, panes),
        "right",
        "a pointer move to the same place is not a move"
    );
    // 4. Two pixels across and two down.
    hover(hwnd, p4);
    assert_eq!(
        step(&dir, hwnd, 4, None, panes),
        "right",
        "a move of two pixels does not undo the key's focus"
    );
    // 5. 40 pixels inside the left pane.
    hover(hwnd, p5);
    assert_eq!(
        step(&dir, hwnd, 5, Some(left), panes),
        "left",
        "a move of 40 pixels gives the left pane the focus"
    );

    // 6. The setting off; one press over the right pane's line, a move,
    // the release.
    sandbox.write_settings(false);
    let (ok, r) = until_report(&dir, hwnd, |r| !r.follows);
    println!("OBSERVED: the setting switched off: {ok} {}", r.line());
    assert!(ok, "the window applied the changed settings: {}", r.line());
    let row = i32::try_from(text_row).expect("a row");
    let last = i32::try_from(RIGHT_TEXT.len() - 1).expect("a column");
    let y = rc[1] + row * rc[3] + rc[3] / 2;
    let from = (rc[0] + 1, y);
    let to = (rc[0] + last * rc[2] + rc[2] - 1, y);
    let mid = ((from.0 + to.0) / 2, y);
    hover(hwnd, from);
    pointer(hwnd, WM_LBUTTONDOWN, from, true);
    pointer(hwnd, WM_MOUSEMOVE, mid, true);
    pointer(hwnd, WM_MOUSEMOVE, to, true);
    pointer(hwnd, WM_LBUTTONUP, to, false);
    let (ok, r) = until_report(&dir, hwnd, |r| {
        r.focused == Some(right) && r.selection.as_deref() == Some(RIGHT_TEXT)
    });
    println!(
        "OBSERVED: step 6: one press and drag from {from:?} to {to:?}: {ok} focused {}; {}",
        name(r.focused, left, right),
        r.line()
    );
    assert!(
        ok,
        "one press and drag in the pane without the focus focuses it and selects its line: {}",
        r.line()
    );
}
