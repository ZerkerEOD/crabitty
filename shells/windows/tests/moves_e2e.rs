//! Moving tabs between windows on Windows, end to end with the real
//! program: one process opens a second window, and a tab moves from one
//! window to the other by the action (a key of the person's own
//! settings) and by dragging it with the pointer, onto the other window's
//! strip, outside every window (it becomes a window of its own) and
//! cancelled with Escape; and between two session windows of a session
//! daemon by the action.
//!
//! The program is the launcher the workspace built next to this test
//! (`target/<profile>/<binary>.exe`). It runs with private folders: the
//! profile's folders (`APPDATA`, `LOCALAPPDATA`, `USERPROFILE`), the home
//! folder and every XDG folder point into a folder of this test, so it
//! reads none of the account's settings and leaves nothing behind. The
//! session windows' daemon is a test daemon of this process with scripted
//! panes, reached through `<P>_SESSIOND_SOCKET`.
//!
//! Keys reach a window as window messages, `WM_KEYDOWN` and `WM_KEYUP`
//! with their scan codes. The drag is the pointer messages the window
//! handles, posted to it: `WM_LBUTTONDOWN` on a tab (the window takes the
//! mouse capture as it does for a person's press), `WM_MOUSEMOVE` out of
//! the strip and on to the other window, `WM_LBUTTONUP` there; the
//! system's pointer is put on the same points first (`SetCursorPos`), so
//! a move the system makes up itself agrees with the posted ones. The
//! window finds the window under the pointer on the screen as it does in
//! a person's drag. What each window holds (its tabs, where it draws them,
//! its panes, the focused pane's rows) is read from the report it writes
//! while `<P>_TEST_WINDOW_REPORT` names a folder (the shell's
//! `window_report`); the program must be a build with debug assertions
//! (the one `cargo test` builds), the only kind that writes it.
//!
//! Every step prints what it observed (`OBSERVED:`); without the program,
//! or in a session without a desktop, the test prints `SKIPPED:` and
//! passes.

#![cfg(windows)]
// The test finds the program's windows, places them and posts them keys
// and pointer messages from outside, which takes a few raw Win32 calls;
// each block says why it is sound.
#![allow(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crabitty_session_proto::msg::{ControlMsg, SessionInfo};
use crabitty_sessiond::testing::{TestDaemon, TestOptions};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
    PostMessageW, SM_CMONITORS, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE, SWP_NOZORDER,
    SetCursorPos, SetWindowPos, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE,
};
use windows::core::PCWSTR;

/// How long a window may take to show, or a step to show its result.
const WAIT: Duration = Duration::from_secs(60);

/// Keys of the person's own settings (virtual key, scan code).
const NEW_WINDOW: (u16, u16) = (0x74, 0x3F); // F5
const NEW_TAB: (u16, u16) = (0x75, 0x40); // F6
const MOVE_TAB: (u16, u16) = (0x76, 0x41); // F7
const ESC: (u16, u16) = (0x1B, 0x01);
const ENTER: (u16, u16) = (0x0D, 0x1C);

/// `MK_LBUTTON` in a pointer message's `wParam`.
const MK_LBUTTON: usize = 0x0001;

/// Where the two windows go and their size: side by side, inside a 1024
/// by 768 screen, room below them for a drop outside every window.
const PLACE_A: (i32, i32) = (10, 10);
const PLACE_B: (i32, i32) = (510, 10);
const SIZE: (i32, i32) = (480, 330);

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

/// The settings: windows that are sessions or not, panes that run
/// `cmd.exe`, no plugins, no windows brought back from an earlier run, and
/// the keys of this test.
fn settings(sessions: bool) -> String {
    format!(
        "[sessiond]\ndefault_persistent = {sessions}\n\n[plugins]\nenabled = false\n\n\
         [restore]\nafter_crash = \"off\"\nafter_quit = \"off\"\n\n\
         [shell]\nprogram = '{}'\n\n\
         [keybinds]\n\"f5\" = \"new_window\"\n\"f6\" = \"new_tab\"\n\"f7\" = \"move_tab_to_window\"\n",
        cmd().display()
    )
}

/// The folders the program is given instead of the account's.
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(tag: &str, sessions: bool) -> Self {
        let root = std::env::temp_dir().join(format!("moves-e2e-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["roaming", "local", "home", "xdg", "reports"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let config = root.join("roaming").join(crabitty_brand::DIR_NAME);
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("config.toml"), settings(sessions)).unwrap();
        Self { root }
    }

    fn reports(&self) -> PathBuf {
        self.root.join("reports")
    }

    /// Starts the program in the private folders, as a process of its own,
    /// with the window reports on and, for session windows, the daemon at
    /// `socket`.
    fn start(&self, socket: Option<&Path>) -> Child {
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
            .current_dir(self.root.join("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let pipe = match socket {
            Some(s) => s.as_os_str().to_owned(),
            // A daemon nobody runs: plain windows never reach one.
            None => format!(
                r"\\.\pipe\{}-moves-e2e-{}",
                crabitty_brand::DIR_NAME,
                std::process::id()
            )
            .into(),
        };
        c.env(
            format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX),
            pipe,
        );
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
            // The whole tree: the program starts its window process, and a
            // window that is a session starts a session daemon. One left
            // running keeps its executable open, and the next build on
            // this machine cannot replace it.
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

/// The visible terminal windows of process `pid`.
fn terminal_windows(pid: u32) -> Vec<HWND> {
    let class = wide(&format!("{}.Terminal", crabitty_brand::APP_ID));
    let mut out = Vec::new();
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
            out.push(hwnd);
        }
    }
    out
}

/// What a window's report says (`window_report` in the shell).
#[derive(Clone, Debug, Default)]
struct Report {
    id: u64,
    session: bool,
    tabs: usize,
    active: Option<usize>,
    strip: [i32; 4],
    /// (place among the tabs, id, box).
    shown: Vec<(usize, u64, [i32; 4])>,
    panes: Vec<u64>,
    rows: Vec<String>,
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
                "window" => r.id = v.parse().unwrap_or(0),
                "session" => r.session = v == "true",
                "tabs" => r.tabs = v.parse().unwrap_or(0),
                "active" => r.active = v.parse().ok(),
                "strip" => r.strip = four(&f).unwrap_or_default(),
                "tab" if f.len() == 6 => {
                    if let (Ok(i), Ok(id), Some(b)) = (f[0].parse(), f[1].parse(), four(&f[2..])) {
                        r.shown.push((i, id, b));
                    }
                }
                "panes" => {
                    r.panes = v.split(',').filter_map(|p| p.parse().ok()).collect();
                }
                "row" => r.rows.push(v.to_owned()),
                _ => {}
            }
        }
        Some(r)
    }

    /// The selected tab's box in the strip.
    fn active_box(&self) -> Option<[i32; 4]> {
        let a = self.active?;
        self.shown.iter().find(|(i, _, _)| *i == a).map(|t| t.2)
    }

    fn line(&self) -> String {
        format!(
            "window {} session {} tabs {} active {:?} strip {:?} shown {:?} panes {:?}",
            self.id, self.session, self.tabs, self.active, self.strip, self.shown, self.panes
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
    std::thread::sleep(Duration::from_millis(100));
}

/// Types `text` into window `hwnd`, one `WM_CHAR` a character.
fn type_text(hwnd: HWND, text: &str) {
    for unit in text.encode_utf16() {
        // SAFETY: as in `press`.
        let _ = unsafe { PostMessageW(Some(hwnd), WM_CHAR, WPARAM(usize::from(unit)), LPARAM(1)) };
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Client point (`x`, `y`) of `hwnd` on the screen.
fn to_screen(hwnd: HWND, x: i32, y: i32) -> (i32, i32) {
    let mut p = POINT { x, y };
    // SAFETY: a valid in/out POINT; a window that went leaves it as is.
    let _ = unsafe { ClientToScreen(hwnd, &mut p) };
    (p.x, p.y)
}

/// Posts pointer message `msg` at client point (`x`, `y`) of `hwnd` (the
/// left button held for every message but the release), with the
/// system's pointer put on the same point of the screen first.
fn pointer(hwnd: HWND, msg: u32, x: i32, y: i32) {
    let (sx, sy) = to_screen(hwnd, x, y);
    // SAFETY: scalar arguments; on a desktop that refuses it the pointer
    // stays where it is and only the posted message counts.
    let _ = unsafe { SetCursorPos(sx, sy) };
    let lp = ((y as u32 & 0xFFFF) << 16) | (x as u32 & 0xFFFF);
    let wp = if msg == WM_LBUTTONUP { 0 } else { MK_LBUTTON };
    // SAFETY: as in `press`.
    let _ = unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wp), LPARAM(lp as i32 as isize)) };
    std::thread::sleep(Duration::from_millis(60));
}

/// Screen point (`sx`, `sy`) in the client area of `hwnd`.
fn to_client(hwnd: HWND, sx: i32, sy: i32) -> (i32, i32) {
    let (ox, oy) = to_screen(hwnd, 0, 0);
    (sx - ox, sy - oy)
}

fn centre(b: [i32; 4]) -> (i32, i32) {
    (b[0] + b[2] / 2, b[1] + b[3] / 2)
}

/// Drags the selected tab of window `from` (report `r`) to screen point
/// (`sx`, `sy`): the press on the tab, moves down out of the strip, moves
/// on to the point, Escape there when `escape`, and the release.
fn drag_tab(from: HWND, r: &Report, (sx, sy): (i32, i32), escape: bool) {
    let tab = r
        .active_box()
        .expect("the selected tab is shown in the strip");
    let (tx, ty) = centre(tab);
    pointer(from, WM_MOUSEMOVE, tx, ty);
    pointer(from, WM_LBUTTONDOWN, tx, ty);
    // Out of the strip: down by several strip heights, in steps.
    let strip_h = r.strip[3].max(20);
    for k in 1..=4 {
        pointer(from, WM_MOUSEMOVE, tx, ty + k * strip_h);
    }
    let (ex, ey) = to_client(from, sx, sy);
    let (fx, fy) = (tx, ty + 4 * strip_h);
    for k in 1..=6 {
        pointer(
            from,
            WM_MOUSEMOVE,
            fx + (ex - fx) * k / 6,
            fy + (ey - fy) * k / 6,
        );
    }
    if escape {
        press(from, ESC);
    }
    pointer(from, WM_LBUTTONUP, ex, ey);
}

/// Places window `hwnd` at `at`, `SIZE` big.
fn place(hwnd: HWND, at: (i32, i32)) {
    // SAFETY: a window of a process of this account on this desktop; a
    // window that went meanwhile makes the call fail.
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            None,
            at.0,
            at.1,
            SIZE.0,
            SIZE.1,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
}

fn corner(hwnd: HWND) -> Option<(i32, i32)> {
    let mut r = RECT::default();
    // SAFETY: a valid out-pointer.
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    Some((r.left, r.top))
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

/// The first window of process `pid` and its report, then a second
/// window opened from it with the key of the settings and a second tab in
/// the first: `(a, b)`.
fn two_windows(dir: &Path, pid: u32) -> (HWND, HWND) {
    let a = until(|| terminal_windows(pid).first().copied()).expect("the first window shows");
    let (ok, r) = until_report(dir, a, |r| r.tabs == 1);
    println!("OBSERVED: the first window: {} ({ok})", r.line());
    assert!(
        ok,
        "the first window wrote no report with one tab: the test variable did not reach it, or \
         the program was built without debug assertions ({})",
        dir.display()
    );
    press(a, NEW_TAB);
    let (ok, r) = until_report(dir, a, |r| r.tabs == 2);
    println!(
        "OBSERVED: F6 opened a second tab in the first window: {ok} {}",
        r.line()
    );
    assert!(ok, "the key of the settings opened no tab: {}", r.line());
    press(a, NEW_WINDOW);
    let b = until(|| terminal_windows(pid).into_iter().find(|w| *w != a))
        .expect("F5 opened a second window in the same process");
    let (ok, r) = until_report(dir, b, |r| r.tabs == 1);
    println!("OBSERVED: the second window: {ok} {}", r.line());
    assert!(ok, "the second window has one tab: {}", r.line());
    assert_eq!(
        terminal_windows(pid).len(),
        2,
        "one process shows both windows"
    );
    (a, b)
}

#[test]
fn a_tab_moves_between_two_windows_by_the_action_and_by_dragging_it() {
    // Broken, one of these fails with what each window held: the action
    // does not move the tab to the other window of the process (the
    // shell's hand-over, `Host::move_tab_to_window`), a pane changes its
    // id or stops running on the way, a tab dragged onto the other
    // window's strip does not move there, Escape does not cancel a drag,
    // or a tab dropped outside every window does not become a window of
    // its own near the drop.
    if !can_run() {
        return;
    }
    let sandbox = Sandbox::new("plain", false);
    let child = sandbox.start(None);
    let pid = child.id();
    let _running = Running(Some(child));
    let dir = sandbox.reports();
    let (a, b) = two_windows(&dir, pid);
    place(a, PLACE_A);
    place(b, PLACE_B);
    std::thread::sleep(Duration::from_millis(500));

    // 1. By the action: the first window's selected tab (its second) goes
    // to the only other window, with its pane.
    let before_a = Report::read(&dir, a).unwrap_or_default();
    let before_b = Report::read(&dir, b).unwrap_or_default();
    press(a, MOVE_TAB);
    let (ok_a, ra) = until_report(&dir, a, |r| r.tabs == 1);
    let (ok_b, rb) = until_report(&dir, b, |r| r.tabs == 2);
    println!(
        "OBSERVED: F7 moved a tab: first window {ok_a} {}; second window {ok_b} {}",
        ra.line(),
        rb.line()
    );
    assert!(
        ok_a && ok_b,
        "the action did not move the tab between the windows"
    );
    let moved: Vec<u64> = before_a
        .panes
        .iter()
        .filter(|p| !ra.panes.contains(p))
        .copied()
        .collect();
    println!("OBSERVED: the panes that moved: {moved:?}");
    assert!(!moved.is_empty(), "a pane left the first window");
    for p in &moved {
        assert!(
            rb.panes.contains(p),
            "pane {p} kept its id in the second window: {:?} then {:?}",
            before_b.panes,
            rb.panes
        );
    }
    // The moved pane's program still runs: what is typed in the second
    // window (its moved tab is selected) is answered.
    let marker = format!("moved{}", std::process::id());
    type_text(b, &format!("echo {marker}"));
    press(b, ENTER);
    let (alive, r) = until_report(&dir, b, |r| r.rows.iter().any(|l| l.trim() == marker));
    println!("OBSERVED: the moved pane answers: {alive} {:?}", r.rows);
    assert!(
        alive,
        "the moved pane's program does not answer: {:?}",
        r.rows
    );

    // 2. By drag: the second window's selected tab onto the first
    // window's strip.
    let rb = Report::read(&dir, b).expect("the second window's report");
    let ra = Report::read(&dir, a).expect("the first window's report");
    let strip_mid = to_screen(a, ra.strip[2] / 2, ra.strip[1] + ra.strip[3] / 2);
    drag_tab(b, &rb, strip_mid, false);
    let (ok_a, ra) = until_report(&dir, a, |r| r.tabs == 2);
    let (ok_b, rb) = until_report(&dir, b, |r| r.tabs == 1);
    println!(
        "OBSERVED: dragged onto the first window's strip: first {ok_a} {}; second {ok_b} {}",
        ra.line(),
        rb.line()
    );
    assert!(
        ok_a && ok_b,
        "a tab dragged onto the other window's strip did not move there"
    );

    // 3. Escape cancels: nothing moves.
    let rb_before = rb.clone();
    let strip_b = to_screen(b, rb.strip[2] / 2, rb.strip[1] + rb.strip[3] / 2);
    drag_tab(a, &ra, strip_b, true);
    std::thread::sleep(Duration::from_secs(2));
    let ra2 = Report::read(&dir, a).unwrap_or_default();
    let rb2 = Report::read(&dir, b).unwrap_or_default();
    println!(
        "OBSERVED: a drag cancelled with Escape: first {}; second {}",
        ra2.line(),
        rb2.line()
    );
    assert_eq!(
        ra2.tabs, 2,
        "Escape left the first window's tabs as they were"
    );
    assert_eq!(
        rb2.tabs, rb_before.tabs,
        "Escape moved nothing to the second window"
    );
    assert_eq!(terminal_windows(pid).len(), 2, "Escape opened no window");

    // 4. Outside every window: below both, the tab becomes a window of
    // its own there.
    // SAFETY: scalar arguments.
    let (sw, sh) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let outside = (
        (PLACE_B.0 - 10).min(sw - 200),
        (PLACE_A.1 + SIZE.1 + 120).min(sh - 120),
    );
    let ra = Report::read(&dir, a).expect("the first window's report");
    drag_tab(a, &ra, outside, false);
    let c = until(|| {
        terminal_windows(pid)
            .into_iter()
            .find(|w| *w != a && *w != b)
    });
    let (ok_a, ra) = until_report(&dir, a, |r| r.tabs == 1);
    println!(
        "OBSERVED: dropped outside at {outside:?}: a new window {:?} at {:?}; first window {ok_a} {}",
        c,
        c.and_then(corner),
        ra.line()
    );
    let c = c.expect("a tab dropped outside every window became a window");
    assert!(ok_a, "the tab left the first window: {}", ra.line());
    let (ok_c, rc) = until_report(&dir, c, |r| r.tabs == 1);
    assert!(ok_c, "the new window holds the tab: {}", rc.line());
    if let Some((x, y)) = corner(c) {
        assert!(
            (x - outside.0).abs() < 300 && (y - outside.1).abs() < 200,
            "the new window opened near the drop ({x}, {y}) for {outside:?}"
        );
    }
}

/// The sessions of the daemon, as `ls` lists them.
fn sessions(daemon: &TestDaemon) -> Vec<SessionInfo> {
    let c = daemon.connect();
    c.send(ControlMsg::ListSessions { dormant: false });
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        match c.recv_control(left) {
            Some(ControlMsg::SessionList { sessions }) => return sessions,
            Some(_) => {}
            None => return Vec::new(),
        }
    }
}

fn tab_counts(list: &[SessionInfo]) -> Vec<u32> {
    let mut t: Vec<u32> = list.iter().map(|s| s.tabs).collect();
    t.sort_unstable();
    t
}

#[test]
fn a_tab_moves_between_two_session_windows_by_the_action() {
    // Broken, the daemon would still hold the tab in the first window's
    // session after the action (the move between two session windows of
    // one daemon), a window would not show what its session holds, or a
    // pane's program would be ended on the way.
    if !can_run() {
        return;
    }
    let daemon = TestDaemon::start_with(TestOptions {
        scripted: true,
        ..TestOptions::default()
    })
    .expect("the test daemon starts");
    let sandbox = Sandbox::new("sessions", true);
    let child = sandbox.start(Some(&daemon.socket));
    let pid = child.id();
    let _running = Running(Some(child));
    let dir = sandbox.reports();
    let (a, b) = two_windows(&dir, pid);
    let ra = Report::read(&dir, a).unwrap_or_default();
    let rb = Report::read(&dir, b).unwrap_or_default();
    assert!(ra.session && rb.session, "both windows are session windows");
    let listed = until(|| {
        let l = sessions(&daemon);
        (l.len() == 2 && tab_counts(&l) == [1, 2]).then_some(l)
    });
    println!(
        "OBSERVED: the daemon's sessions before the move: {:?}",
        listed.as_deref().map(|l| l
            .iter()
            .map(|s| (s.name.clone(), s.tabs, s.panes))
            .collect::<Vec<_>>())
    );
    let listed = listed.expect("two sessions, of one and two tabs");
    // The first window's session is the one with two tabs.
    let first = listed
        .iter()
        .find(|s| s.tabs == 2)
        .map(|s| s.name.clone())
        .unwrap_or_default();

    press(a, MOVE_TAB);
    let listed = until(|| {
        let l = sessions(&daemon);
        let moved = l.len() == 2
            && l.iter()
                .all(|s| s.tabs == if s.name == first { 1 } else { 2 });
        let a_now = Report::read(&dir, a).is_some_and(|r| r.tabs == 1);
        let b_now = Report::read(&dir, b).is_some_and(|r| r.tabs == 2);
        (moved && a_now && b_now).then_some(l)
    });
    let ra = Report::read(&dir, a).unwrap_or_default();
    let rb = Report::read(&dir, b).unwrap_or_default();
    println!(
        "OBSERVED: after F7: first window {}; second window {}; sessions {:?}",
        ra.line(),
        rb.line(),
        sessions(&daemon)
            .iter()
            .map(|s| (s.name.clone(), s.tabs, s.panes))
            .collect::<Vec<_>>()
    );
    assert!(
        listed.is_some(),
        "the tab did not move to the other session window"
    );
    let started = daemon.scripts().started();
    let ended: Vec<_> = started
        .iter()
        .filter(|p| daemon.scripts().terminated(**p))
        .collect();
    println!("OBSERVED: panes started {started:?}, ended {ended:?}");
    assert!(ended.is_empty(), "no program ended on the way: {ended:?}");
}
