//! The history search in the window on Windows, end to end with the real
//! program: a command typed into the window's pane (Windows PowerShell
//! with the shell integration) reaches the bundled audit log; the History
//! tab, opened with a key of the person's own settings, finds it when its
//! words are typed, with the command (the first result) selected and the
//! line about what is searched above it; Up then Enter opens the page
//! about what is searched at its first line; Esc brings the search back.
//!
//! The program is the launcher the workspace built next to this test
//! (`target/<profile>/<binary>.exe`), copied with its helper programs into
//! a folder of this test beside the audit log plugin staged as a bundled
//! plugin is (`plugins/<id>/plugin.toml` and its program), so no other
//! test's program finds a plugin it did not have before. It runs with
//! private folders: the profile's folders (`APPDATA`, `LOCALAPPDATA`,
//! `USERPROFILE`), the home folder and every XDG folder point into a
//! folder of this test, so it reads none of the account's settings and
//! leaves nothing behind.
//!
//! Keys reach the window as a person's do, as window messages: typed
//! characters as `WM_CHAR` (the message the system makes for the
//! characters of a key or an on-screen keyboard), and Enter, Up, Esc and
//! F9 as `WM_KEYDOWN` and `WM_KEYUP` with their scan codes. The window
//! draws its own content, so what it shows is read from the report it
//! writes while `<P>_TEST_VIEW_REPORT` names a file (the shell's
//! `view_report`: the view tab's query, hits with the selected one, page
//! title and selected block and rows, or the pane's rows), which says
//! what the window draws from.
//!
//! Every step prints what it observed (`OBSERVED:`); without the program,
//! or in a session without a desktop, the test prints `SKIPPED:` and
//! passes. Without the audit plugin's program built next to it, it fails.

//!
//! The program must be a build with debug assertions (the one `cargo test`
//! builds): only such a build writes the report this test reads.

#![cfg(windows)]
// The test finds the program's window and posts it keys from outside,
// which takes a few raw Win32 calls; each block says why it is sound.
#![allow(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crabitty_plugin_audit_log::history::{SCOPE, SCOPE_PAGE_TITLE, line};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetSystemMetrics, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
    SM_CMONITORS, WM_CHAR, WM_KEYDOWN, WM_KEYUP,
};
use windows::core::PCWSTR;

/// How long a window may take to show, or a step to show its result.
const WAIT: Duration = Duration::from_secs(60);
/// How long the command may take to reach the audit log (the plugin
/// starts after the first frame) and a search to find it.
const SLOW: Duration = Duration::from_secs(120);

/// The audit log's plugin id.
const AUDIT: &str = "io.zerkersec.audit-log";

/// The key of the person's own settings that opens the History tab.
const OPEN_KEY: (u16, u16, bool) = (0x78, 0x43, false); // F9
const ENTER: (u16, u16, bool) = (0x0D, 0x1C, false);
const UP: (u16, u16, bool) = (0x26, 0x48, true);
const ESC: (u16, u16, bool) = (0x1B, 0x01, false);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn exe_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// The folder cargo built the programs in.
fn built() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary");
    exe.parent()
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

/// The settings: a plain window (not a session) whose pane runs Windows
/// PowerShell, and F9 bound to the History tab.
fn settings() -> String {
    format!(
        "[sessiond]\ndefault_persistent = false\n\n[shell]\nprogram = '{}'\nargs = ['-NoLogo']\n\n\
         [keybinds]\n\"f9\" = \"plugin_view.open:{AUDIT}/history\"\n",
        windows_powershell().display()
    )
}

/// The folders the program is given instead of the account's, and the
/// program's own folder.
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("history-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["roaming", "local", "home", "xdg", "bin"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let config = root.join("roaming").join(crabitty_brand::DIR_NAME);
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("config.toml"), settings()).unwrap();
        Self { root }
    }

    fn bin(&self) -> PathBuf {
        self.root.join("bin")
    }

    /// The launcher and its helpers beside it, and the audit log as a
    /// bundled plugin; `Err` names what is missing.
    fn install(&self) -> Result<PathBuf, String> {
        let from = built();
        let copy = |name: &str| -> Result<(), String> {
            let src = from.join(name);
            let dst = self.bin().join(name);
            std::fs::hard_link(&src, &dst)
                .or_else(|_| std::fs::copy(&src, &dst).map(|_| ()))
                .map_err(|e| format!("{}: {e}", src.display()))
        };
        copy(&exe_name(crabitty_brand::BINARY_NAME))?;
        for helper in [
            crabitty_brand::SESSION_BINARY_NAME,
            crabitty_brand::PLUGIN_TOOL_BINARY_NAME,
            crabitty_brand::PANE_HOST_BINARY_NAME,
            crabitty_brand::CONSOLE_BINARY_NAME,
        ] {
            let name = exe_name(helper);
            if from.join(&name).is_file() {
                copy(&name)?;
            }
        }
        let plugin = self.bin().join("plugins").join(AUDIT);
        std::fs::create_dir_all(plugin.join("bin")).map_err(|e| e.to_string())?;
        let manifest =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/audit-log/plugin.toml");
        std::fs::copy(&manifest, plugin.join("plugin.toml"))
            .map_err(|e| format!("{}: {e}", manifest.display()))?;
        let program = from.join(exe_name("audit-log"));
        std::fs::copy(&program, plugin.join("bin").join(exe_name("audit-log"))).map_err(|e| {
            format!(
                "{}: {e} (build the workspace's programs first)",
                program.display()
            )
        })?;
        Ok(self.bin().join(exe_name(crabitty_brand::BINARY_NAME)))
    }

    fn report(&self) -> PathBuf {
        self.root.join("view.txt")
    }

    /// Starts the program in the private folders, as a process of its
    /// own, with the view report on.
    fn start(&self, exe: &Path) -> Child {
        let xdg = self.root.join("xdg");
        Command::new(exe)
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
                format!(
                    r"\\.\pipe\{}-history-e2e-{}",
                    crabitty_brand::DIR_NAME,
                    std::process::id()
                ),
            )
            .env(
                format!("{}_TEST_VIEW_REPORT", crabitty_brand::ENV_PREFIX),
                self.report(),
            )
            .current_dir(self.root.join("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the program starts")
    }

    /// The audit log plugin's folder of the window's instance.
    fn audit_data(&self) -> PathBuf {
        self.root
            .join("local")
            .join(crabitty_brand::DIR_NAME)
            .join("data")
            .join("plugins")
            .join(AUDIT)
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
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// The visible terminal windows (class `<application id>.Terminal`) of
/// process `pid`.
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

/// Types `text` into window `hwnd`, one `WM_CHAR` a character.
fn type_text(hwnd: HWND, text: &str) {
    for unit in text.encode_utf16() {
        // SAFETY: a window of a process of this account on this desktop;
        // scalar arguments; a window that went meanwhile makes it fail.
        let _ = unsafe { PostMessageW(Some(hwnd), WM_CHAR, WPARAM(usize::from(unit)), LPARAM(1)) };
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Presses and releases a key (virtual key, scan code, extended) in
/// window `hwnd`, with the `lParam` a keyboard gives
/// (`WM_KEYDOWN`/`WM_KEYUP`: repeat count 1, the scan code, the extended
/// flag; on release the previous-state and transition bits).
fn press(hwnd: HWND, (vk, scan, extended): (u16, u16, bool)) {
    let down: isize = 1 | ((scan as isize) << 16) | (isize::from(u8::from(extended)) << 24);
    let up = down | (1 << 30) | (1 << 31);
    for (msg, lp) in [(WM_KEYDOWN, down), (WM_KEYUP, up)] {
        // SAFETY: as in `type_text`.
        let _ = unsafe { PostMessageW(Some(hwnd), msg, WPARAM(usize::from(vk)), LPARAM(lp)) };
    }
    std::thread::sleep(Duration::from_millis(50));
}

/// What the window's report says (`view_report` in the shell).
#[derive(Debug, Default)]
struct Report {
    shown: bool,
    query: Option<String>,
    /// (source, block, title).
    hits: Vec<(String, String, String)>,
    selected: Option<usize>,
    page: Option<String>,
    block: Option<String>,
    rows: Vec<String>,
    pane: Vec<String>,
}

impl Report {
    /// The report in `path`, when it is whole (its last line is `end`).
    fn read(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        if text.lines().last() != Some("end") {
            return None;
        }
        let mut r = Self::default();
        for l in text.lines() {
            let (k, v) = l.split_once(' ').unwrap_or((l, ""));
            match k {
                "shown" => r.shown = v == "true",
                "query" => r.query = Some(v.to_owned()),
                "hit" => {
                    let f: Vec<&str> = v.splitn(4, '\t').collect();
                    if let [_, s, b, t] = f[..] {
                        r.hits.push((s.to_owned(), b.to_owned(), t.to_owned()));
                    }
                }
                "selected" => r.selected = v.parse().ok(),
                "page" => r.page = Some(v.to_owned()),
                "block" => r.block = Some(v.to_owned()),
                "row" => r.rows.push(v.to_owned()),
                "pane" => r.pane.push(v.to_owned()),
                _ => {}
            }
        }
        Some(r)
    }

    /// On one line, for the log.
    fn line(&self) -> String {
        let rows: Vec<&str> = self
            .rows
            .iter()
            .chain(&self.pane)
            .map(String::as_str)
            .filter(|r| !r.trim().is_empty())
            .take(10)
            .collect();
        format!(
            "shown={} query={:?} hits={:?} selected={:?} page={:?} block={:?} rows={rows:?}",
            self.shown,
            self.query,
            self.hits.iter().take(4).collect::<Vec<_>>(),
            self.selected,
            self.page,
            self.block
        )
    }
}

/// Waits until the report holds `cond`, at most `limit`; the last report.
fn until(path: &Path, limit: Duration, cond: impl Fn(&Report) -> bool) -> (bool, Report) {
    let end = Instant::now() + limit;
    loop {
        let r = Report::read(path);
        if r.as_ref().is_some_and(&cond) {
            return (true, r.unwrap_or_default());
        }
        if Instant::now() >= end {
            return (false, r.unwrap_or_default());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Whether a record of a command whose line holds `marker` is under `d`.
fn command_logged(d: &Path, marker: &str) -> bool {
    let Ok(rd) = std::fs::read_dir(d) else {
        return false;
    };
    rd.flatten().any(|e| {
        let p = e.path();
        if p.is_dir() {
            command_logged(&p, marker)
        } else {
            std::fs::read(&p).is_ok_and(|b| {
                String::from_utf8_lossy(&b)
                    .lines()
                    .any(|l| l.contains("\"kind\":\"command\"") && l.contains(marker))
            })
        }
    })
}

/// Every file under `d`, for a failure's message.
fn files_under(d: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(d) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(files_under(&p));
            } else {
                out.push(p.display().to_string());
            }
        }
    }
    out
}

#[test]
fn the_history_tab_finds_a_typed_command_and_opens_what_is_searched() {
    // Broken, one of these fails with what the window showed: a command
    // typed into the pane never reaches the audit log (shell integration,
    // capture or the plugin on Windows), F9 does not open the History tab,
    // typed words do not reach its search or it does not find the
    // command, the line about what is searched is not first or is selected
    // instead of the first result, Up does not select it, Enter does not
    // open the page about what is searched at its first line, or Esc does
    // not bring the search back with its words.
    if !built()
        .join(exe_name(crabitty_brand::BINARY_NAME))
        .is_file()
    {
        println!(
            "SKIPPED: the program was not built next to this test ({})",
            built().display()
        );
        return;
    }
    // SAFETY: scalar argument.
    if unsafe { GetSystemMetrics(SM_CMONITORS) } < 1 {
        println!("SKIPPED: this session has no desktop with a monitor");
        return;
    }
    let sandbox = Sandbox::new();
    let exe = sandbox
        .install()
        .unwrap_or_else(|e| panic!("the program and the audit plugin cannot be laid out: {e}"));
    println!(
        "OBSERVED: the program and the audit log plugin laid out in {}",
        sandbox.bin().display()
    );
    let child = sandbox.start(&exe);
    let pid = child.id();
    let _running = Running(Some(child));
    let report = sandbox.report();

    let start = Instant::now();
    let hwnd = loop {
        if let Some(h) = terminal_windows(pid).first().copied() {
            break h;
        }
        assert!(
            start.elapsed() < WAIT,
            "timed out waiting for the terminal window"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    println!("OBSERVED: the program shows its terminal window");

    // The pane's prompt, then a command typed into it.
    let (prompt, r) = until(&report, WAIT, |r| {
        !r.shown
            && r.pane.iter().any(|l| {
                let l = l.trim_end();
                l.starts_with("PS ") && l.ends_with('>')
            })
    });
    println!("OBSERVED: the pane's prompt: {prompt} {}", r.line());
    assert!(
        Report::read(&report).is_some(),
        "the window wrote no report: the test variable did not reach it ({})",
        report.display()
    );
    let marker = format!("histmark{}", std::process::id());
    type_text(hwnd, &format!("echo {marker}"));
    press(hwnd, ENTER);
    let start = Instant::now();
    let logged = loop {
        if command_logged(&sandbox.audit_data(), &marker) {
            break true;
        }
        if start.elapsed() > SLOW {
            break false;
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    let r = Report::read(&report).unwrap_or_default();
    println!(
        "OBSERVED: the command reached the audit log: {logged} (pane: {:?})",
        r.pane
    );
    assert!(
        logged,
        "a command typed into the pane never reached the audit log; the pane showed {:?}; the \
         plugin's folder holds {:?}",
        r.pane,
        files_under(&sandbox.audit_data())
    );

    // The History tab, from the person's own key.
    press(hwnd, OPEN_KEY);
    let (shown, r) = until(&report, WAIT, |r| r.shown && r.query.is_some());
    println!("OBSERVED: F9 opened the History tab: {shown} {}", r.line());
    assert!(shown, "F9 did not open the History tab: {}", r.line());

    // The search: the command, the first result, selected; the line about
    // what is searched above it.
    type_text(hwnd, &marker);
    let (found, r) = until(&report, SLOW, |r| {
        r.query.as_deref() == Some(marker.as_str())
            && r.hits.iter().any(|(_, _, t)| t.contains(&marker))
    });
    println!(
        "OBSERVED: the search found the command: {found} {}",
        r.line()
    );
    assert!(found, "the search did not find the command: {}", r.line());
    let first_result = r.hits.iter().position(|(s, _, _)| s != SCOPE);
    assert_eq!(
        r.hits.first().map(|h| h.0.as_str()),
        Some(SCOPE),
        "the line about what is searched is first: {}",
        r.line()
    );
    assert_eq!(first_result, Some(1), "{}", r.line());
    assert!(r.hits[1].2.contains(&marker), "{}", r.line());
    assert_eq!(
        r.selected,
        Some(1),
        "the first result is selected, not the line above it: {}",
        r.line()
    );

    // Up: the line about what is searched.
    press(hwnd, UP);
    let (up, r) = until(&report, WAIT, |r| r.selected == Some(0));
    println!(
        "OBSERVED: Up selected the line about what is searched: {up} {}",
        r.line()
    );
    assert!(
        up,
        "Up did not select the line about what is searched: {}",
        r.line()
    );

    // Enter: the page about what is searched, at its first line.
    press(hwnd, ENTER);
    let (page, r) = until(&report, WAIT, |r| {
        r.page.as_deref() == Some(SCOPE_PAGE_TITLE)
            && r.block.as_deref() == Some(line::LOCAL)
            && r.rows
                .iter()
                .any(|l| l.contains("Search this computer: On"))
    });
    println!(
        "OBSERVED: Enter opened the page about what is searched: {page} {}",
        r.line()
    );
    assert!(
        page,
        "Enter did not open the page about what is searched at its first line: {}",
        r.line()
    );

    // Esc: back to the search, its words kept.
    press(hwnd, ESC);
    let (back, r) = until(&report, WAIT, |r| {
        r.page.is_none()
            && r.query.as_deref() == Some(marker.as_str())
            && r.hits.iter().any(|(_, _, t)| t.contains(&marker))
    });
    println!("OBSERVED: Esc went back to the search: {back} {}", r.line());
    assert!(back, "Esc did not go back to the search: {}", r.line());
}
