//! A session daemon from an older build on Windows, end to end with the
//! real program: a window opens as a session of a daemon whose greeting
//! says a version without a build stamp (as a daemon that an install left
//! running does), the window shows the bar that offers to update the
//! daemon, and after the bar showed the window still does its work: given
//! another size from outside, it tells the daemon, which gives the
//! session's pane that size.
//!
//! The daemon is a test daemon of this process with scripted panes (no
//! program is started), reached by the program through
//! `<P>_SESSIOND_SOCKET`. The program is the launcher the workspace built
//! next to this test (`target/<profile>/<binary>.exe`). It runs with
//! private folders: the profile's folders (`APPDATA`, `LOCALAPPDATA`,
//! `USERPROFILE`), the home folder and every XDG folder point into a
//! folder of this test, so it reads none of the account's settings and
//! leaves nothing behind. Every step prints what it observed
//! (`OBSERVED:`); without the program, or in a session without a desktop,
//! the test prints `SKIPPED:` and passes.
//!
//! If the notice of the older daemon were broken, no bar would show. If a
//! window stopped working once the bar showed (on another system the
//! whole process once stood still at that moment, waiting for the desktop
//! to answer for the bar), the pane at the daemon would keep its first
//! size, and the test fails with the sizes it saw.

#![cfg(windows)]
// The test reads and sizes the program's windows from outside, which
// takes a few raw Win32 calls; each block says why it is sound.
#![allow(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crabitty_sessiond::testing::{TestDaemon, TestOptions};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
    SM_CMONITORS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetWindowPos,
};
use windows::core::PCWSTR;

/// How long a window may take to show, or the daemon to hear of a size.
const WAIT: Duration = Duration::from_secs(60);

/// The settings: windows are sessions of the session daemon; no plugins.
const CONFIG: &str = "[sessiond]\ndefault_persistent = true\n\n[plugins]\nenabled = false\n";

/// How much smaller the window is made, in pixels: several cells each
/// way, whatever the font.
const SHRINK: (i32, i32) = (200, 160);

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

/// The folders the program is given instead of the account's.
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("older-daemon-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["roaming", "local", "home", "xdg"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let config = root.join("roaming").join(crabitty_brand::DIR_NAME);
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("config.toml"), CONFIG).unwrap();
        Self { root }
    }

    /// Starts the program in the private folders, as a process of its
    /// own, with the session daemon at `socket`.
    fn start(&self, socket: &Path) -> Child {
        let xdg = self.root.join("xdg");
        Command::new(launcher())
            .arg("--new-instance")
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
                format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX),
                socket,
            )
            .current_dir(self.root.join("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the program starts")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Ends the program when the test stops, whatever happened.
struct Running(Option<Child>);

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// The visible top-level windows of class `<application id>.<kind>` that
/// belong to process `pid` (`Terminal`: a terminal window; `Offer`: a
/// bar, which is a popup its terminal window owns).
fn windows_of(kind: &str, pid: u32) -> Vec<HWND> {
    let class = wide(&format!("{}.{kind}", crabitty_brand::APP_ID));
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

/// A window's width and height.
fn size(hwnd: HWND) -> Option<(i32, i32)> {
    let mut r = RECT::default();
    // SAFETY: a valid out-pointer.
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    Some((r.right - r.left, r.bottom - r.top))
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

#[test]
fn a_window_offers_to_update_an_older_daemon_and_goes_on_working() {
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

    let daemon = TestDaemon::start_with(TestOptions {
        scripted: true,
        app_version: Some("0.0.0".into()),
        ..TestOptions::default()
    })
    .expect("the test daemon starts");
    let sandbox = Sandbox::new();
    let child = sandbox.start(&daemon.socket);
    let pid = child.id();
    let _running = Running(Some(child));

    let terminal = wait_for("the terminal window", || {
        windows_of("Terminal", pid).first().copied()
    });
    println!("OBSERVED: the program shows its terminal window");
    let pane = wait_for("the session's pane at the daemon", || {
        daemon.scripts().started().first().copied()
    });
    println!("OBSERVED: the window is a session of the test daemon (pane {pane:?})");

    // The bar that offers to update the daemon.
    wait_for("the bar that offers the update", || {
        windows_of("Offer", pid).first().copied()
    });
    println!("OBSERVED: the bar shows over the terminal window");

    // After the bar showed: the window is given another size from
    // outside, and the daemon hears of it.
    let before = daemon.scripts().sizes(pane);
    let (w, h) = size(terminal).expect("the terminal window has a size");
    // SAFETY: a window of a process of this account on this desktop; a
    // window that went meanwhile makes the call fail.
    let sized = unsafe {
        SetWindowPos(
            terminal,
            None,
            0,
            0,
            w - SHRINK.0,
            h - SHRINK.1,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
    println!(
        "OBSERVED: the window was {w} by {h}, sized smaller: {sized:?}, now {:?}; the pane's \
         sizes at the daemon before: {before:?}",
        size(terminal)
    );
    let start = Instant::now();
    let after = loop {
        let sizes = daemon.scripts().sizes(pane);
        if sizes.len() > before.len() && sizes.last() != before.last() {
            break sizes;
        }
        assert!(
            start.elapsed() < WAIT,
            "the window stopped working once the bar showed: sized smaller from outside, it \
             never told the daemon (the pane's sizes before {before:?}, now {sizes:?})"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    println!("OBSERVED: the pane's sizes at the daemon after: {after:?}");
    assert!(
        !windows_of("Offer", pid).is_empty(),
        "the bar stays until it is answered"
    );
    assert!(
        !windows_of("Terminal", pid).is_empty(),
        "the terminal window is still there"
    );
}
