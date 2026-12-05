//! The windows from last time on Windows, end to end with the real
//! program: two processes each open a window with two tabs from a layout
//! file of the user's own, the windows are moved, both processes are
//! ended without a quit (as a crash ends them), and a plain start brings
//! both windows back with their tabs and at their place.
//!
//! The program is the launcher the workspace built next to this test
//! (`target/<profile>/<binary>.exe`). It runs with private folders: the
//! profile's folders (`APPDATA`, `LOCALAPPDATA`, `USERPROFILE`), the home
//! folder and every XDG folder point into a folder of this test, so it
//! reads none of the account's settings and leaves nothing behind. Every
//! step prints what it observed (`OBSERVED:`); without the program, or in
//! a session without a desktop, the test prints `SKIPPED:` and passes.
//!
//! If the record of the windows, their restore or the Windows form of a
//! window's place were broken, the restarted program would show fewer than
//! two windows, windows with one tab, or windows away from where they were
//! moved, and the test fails with what it saw.

#![cfg(windows)]
// The test reads and moves the program's windows from outside, which
// takes a few raw Win32 calls; each block says why it is sound.
#![allow(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crabitty_core::window_registry::{self, Desktop, Document, WindowKind};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
    SM_CMONITORS, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
};
use windows::core::PCWSTR;

/// How long a window may take to show, or a record to be written.
const WAIT: Duration = Duration::from_secs(60);
/// Where the two windows are moved (inside a 1024 by 768 screen with
/// windows of the default size).
const PLACES: [(i32, i32); 2] = [(40, 60), (160, 120)];

/// A layout of one window with two tabs, each with one pane that starts
/// the profile's own program.
const LAYOUT: &str = "version = 1\n\n[[window]]\n\n  [[window.tab]]\n\n    [[window.tab.pane]]\n\n  \
                      [[window.tab]]\n\n    [[window.tab.pane]]\n";

/// The settings: restore after a crash without a question, at the
/// recorded place; plain windows (no session service); no plugins.
const CONFIG: &str = "[restore]\nafter_crash = \"restore\"\nafter_quit = \"restore\"\n\
                      placement = \"full\"\n\n[sessiond]\ndefault_persistent = false\n\n\
                      [plugins]\nenabled = false\n";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The launcher next to this test's folder of executables.
fn launcher() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary");
    exe.parent()
        .and_then(Path::parent)
        .expect("target folder")
        .join(format!("{}.exe", crabitty_brand::BINARY_NAME))
}

/// The folders the program is given instead of the account's.
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("restore-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["roaming", "local", "home", "xdg"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let config = root.join("roaming").join(crabitty_brand::DIR_NAME);
        std::fs::create_dir_all(config.join("layouts")).unwrap();
        std::fs::write(config.join("config.toml"), CONFIG).unwrap();
        std::fs::write(config.join("layouts").join("two-tabs.toml"), LAYOUT).unwrap();
        Self { root }
    }

    fn layout(&self) -> PathBuf {
        self.root
            .join("roaming")
            .join(crabitty_brand::DIR_NAME)
            .join("layouts")
            .join("two-tabs.toml")
    }

    /// The folder of the record files.
    fn records(&self) -> PathBuf {
        self.root
            .join("local")
            .join(crabitty_brand::DIR_NAME)
            .join("state")
            .join(window_registry::store::FOLDER)
    }

    /// Starts the program with `args` in the private folders.
    fn start(&self, args: &[&std::ffi::OsStr]) -> Child {
        let xdg = self.root.join("xdg");
        Command::new(launcher())
            .args(args)
            .env("APPDATA", self.root.join("roaming"))
            .env("LOCALAPPDATA", self.root.join("local"))
            .env("USERPROFILE", self.root.join("home"))
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", xdg.join("config"))
            .env("XDG_DATA_HOME", xdg.join("data"))
            .env("XDG_STATE_HOME", xdg.join("state"))
            .env("XDG_CACHE_HOME", xdg.join("cache"))
            .env("XDG_RUNTIME_DIR", xdg.join("run"))
            .current_dir(self.root.join("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the program starts")
    }

    /// The records in the folder, decoded; files that do not decode are
    /// left out.
    fn read_records(&self) -> Vec<Document> {
        let Ok(dir) = std::fs::read_dir(self.records()) else {
            return Vec::new();
        };
        dir.filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".reg"))
            .filter_map(|e| std::fs::read(e.path()).ok())
            .filter_map(|b| window_registry::decode(&b).ok())
            .collect()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Ends a process that still runs when the test stops, whatever happened.
struct Running(Vec<Child>);

impl Running {
    fn end_all(&mut self) {
        for c in &mut self.0 {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.0.clear();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.end_all();
    }
}

/// The visible terminal windows of the processes `pids`.
fn windows_of(pids: &[u32]) -> Vec<HWND> {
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
        let mut pid = 0u32;
        // SAFETY: a valid out-pointer; a window that went meanwhile gives 0.
        unsafe { GetWindowThreadProcessId(hwnd, Some(std::ptr::from_mut(&mut pid))) };
        // SAFETY: scalar argument.
        let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
        if visible && pids.contains(&pid) {
            out.push(hwnd);
        }
    }
    out
}

fn corner(hwnd: HWND) -> Option<(i32, i32)> {
    let mut r = RECT::default();
    // SAFETY: a valid out-pointer.
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    Some((r.left, r.top))
}

/// Waits until `cond` holds or [`WAIT`] passed.
fn wait_for<T>(what: &str, mut cond: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = cond() {
            return v;
        }
        assert!(start.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The places and tab counts the plain windows of `docs` hold.
fn recorded(docs: &[Document]) -> Vec<(Option<(i32, i32)>, usize)> {
    docs.iter()
        .flat_map(|d| d.windows.iter())
        .filter_map(|w| match &w.kind {
            WindowKind::Plain { layout, .. } => Some((
                w.position.filter(|_| w.desktop == Some(Desktop::Windows)),
                layout.tabs.len(),
            )),
            _ => None,
        })
        .collect()
}

#[test]
fn two_windows_come_back_with_their_tabs_and_at_their_place() {
    let exe = launcher();
    if !exe.is_file() {
        println!(
            "SKIPPED: the program was not built next to this test ({})",
            exe.display()
        );
        return;
    }
    // SAFETY: scalar argument.
    if unsafe { GetSystemMetrics(SM_CMONITORS) } < 1 {
        println!("SKIPPED: this session has no desktop with a monitor");
        return;
    }
    // Coordinates in physical pixels, as the program's (it is Per-Monitor
    // v2 aware). A second call in the same process fails, which is fine.
    // SAFETY: a predefined context.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    let sandbox = Sandbox::new();
    let layout = sandbox.layout();
    let bytes = std::fs::read(&layout).unwrap();
    let hash = crabitty_config::layout_trust::hex(&crabitty_config::layout_trust::sha256(&bytes));
    let args: Vec<std::ffi::OsString> = vec![
        "--new-instance".into(),
        "--layout-file".into(),
        layout.clone().into(),
        "--layout-hash".into(),
        hash.into(),
        "--layout-own".into(),
    ];
    let args: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_os_str()).collect();

    // Two processes, one window each, two tabs each.
    let mut running = Running(Vec::new());
    for (n, place) in PLACES.iter().enumerate() {
        let child = sandbox.start(&args);
        let pid = child.id();
        running.0.push(child);
        // The start's own first window closes once the file's window is
        // open: wait until this process's record holds that one window
        // with its two tabs and the process shows one window, then move
        // it.
        let hwnd = wait_for("the window of the layout, recorded", || {
            let docs = sandbox.read_records();
            let ready = docs
                .iter()
                .filter(|d| {
                    let r = recorded(std::slice::from_ref(d));
                    d.windows.len() == 1 && r.len() == 1 && r[0].1 == 2
                })
                .count();
            let w = windows_of(&[pid]);
            w.first()
                .copied()
                .filter(|_| ready == n + 1 && w.len() == 1)
        });
        println!("OBSERVED: process {n} shows its one window with two tabs");
        // SAFETY: a window of a process of this account on this desktop;
        // a window that went meanwhile makes the call fail.
        let moved = unsafe {
            SetWindowPos(
                hwnd,
                None,
                place.0,
                place.1,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
        println!(
            "OBSERVED: window of process {n} moved to {place:?}: {moved:?}, now at {:?}",
            corner(hwnd)
        );
    }

    // The records hold both windows, two tabs each, at their place.
    let before = wait_for("two records with the moved windows", || {
        let docs = sandbox.read_records();
        let r = recorded(&docs);
        let placed = r.iter().filter(|(p, _)| p.is_some()).count();
        (docs.len() == 2 && r.len() == 2 && placed == 2).then_some(r)
    });
    println!("OBSERVED: recorded before the end: {before:?}");
    for (_, tabs) in &before {
        assert_eq!(*tabs, 2, "a recorded window lost a tab: {before:?}");
    }

    // Both processes end without a quit, as a crash ends them.
    running.end_all();
    println!("OBSERVED: both processes ended");

    // A plain start brings both windows back.
    let child = sandbox.start(&[std::ffi::OsStr::new("--new-instance")]);
    let pid = child.id();
    running.0.push(child);
    let restored = wait_for("two restored windows", || {
        let w = windows_of(&[pid]);
        (w.len() == 2).then_some(w)
    });
    // Placed and maximised a moment after they show.
    std::thread::sleep(Duration::from_secs(2));
    let corners: Vec<Option<(i32, i32)>> = restored.iter().map(|h| corner(*h)).collect();
    println!("OBSERVED: restored windows at {corners:?}");
    for (place, _) in &before {
        assert!(
            corners.contains(place),
            "a window is not back at {place:?}: restored at {corners:?}, recorded {before:?}"
        );
    }

    // The new process took the windows over: one record, both windows
    // with two tabs; the old records are gone.
    let after = wait_for("the new process's record of both windows", || {
        let docs = sandbox.read_records();
        let r = recorded(&docs);
        (docs.len() == 1 && r.len() == 2).then_some(r)
    });
    println!("OBSERVED: recorded after the restore: {after:?}");
    for (_, tabs) in &after {
        assert_eq!(*tabs, 2, "a restored window lost a tab: {after:?}");
    }
    running.end_all();
}
