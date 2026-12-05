//! Windows: a live upgrade of a private daemon, for real (the session
//! executable cargo built, its pane host program beside it, a pipe of the
//! test's own, private folders for the profile and the application data).
//!
//! A session runs a counter. First the new daemon of an upgrade is killed
//! in the middle of the hand-over (a debug-build hook makes it wait after
//! it said hello and before it took any pane): the old daemon must still
//! serve, with the same program and the counter going on. Then an upgrade
//! with the same build goes through: the program keeps its process id, the
//! counter goes on in the new daemon, and the old daemon exits.
//!
//! Broken, this shows a pane lost or restarted by the upgrade (another
//! process id, the counter starting again or stopping), an old daemon that
//! stays, or an old daemon that stops serving when its successor dies half
//! way. Every step prints what it saw on a line starting with `OBSERVED`
//! and the test goes on after a step that failed; at its end it fails with
//! the list of the steps that did not do what the product says.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

/// How long a wait lasts before the step fails.
const WAIT: Duration = Duration::from_secs(30);

/// The session executable cargo built beside this test.
fn session_binary() -> PathBuf {
    let exe = std::env::current_exe().expect("test executable");
    let dir = exe.parent().and_then(Path::parent).expect("target dir");
    dir.join(format!(
        "{}{}",
        crabitty_brand::SESSION_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ))
}

/// A command's outcome.
struct Ran {
    code: i32,
    out: String,
    err: String,
}

impl Ran {
    fn json(&self) -> Option<Value> {
        serde_json::from_str(self.out.trim_end()).ok()
    }
}

/// Reads `r` to its end on a thread; the text and whether it ended.
fn reader(mut r: Box<dyn std::io::Read + Send>) -> Arc<Mutex<(String, bool)>> {
    let text = Arc::new(Mutex::new((String::new(), false)));
    let t = Arc::clone(&text);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => t
                    .lock()
                    .unwrap()
                    .0
                    .push_str(&String::from_utf8_lossy(&buf[..n])),
            }
        }
        t.lock().unwrap().1 = true;
    });
    text
}

/// Waits for `child` (at most `wait`; a hang is a failure, code -2) and its
/// output.
fn finish(mut child: Child, wait: Duration) -> Ran {
    let (o, e) = (
        reader(Box::new(child.stdout.take().unwrap())),
        reader(Box::new(child.stderr.take().unwrap())),
    );
    let end = Instant::now() + wait;
    let mut code = loop {
        if let Some(st) = child.try_wait().expect("wait") {
            break st.code().unwrap_or(-1);
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            break -2;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let ended = Instant::now() + Duration::from_secs(5);
    while !(o.lock().unwrap().1 && e.lock().unwrap().1) && Instant::now() < ended {
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut err = e.lock().unwrap().0.clone();
    if !(o.lock().unwrap().1 && e.lock().unwrap().1) {
        err.push_str(" [the command ended, but its output stayed open: another process holds it]");
        code = -3;
    }
    Ran {
        code,
        out: o.lock().unwrap().0.clone(),
        err,
    }
}

/// The private folders, the pipe, the old daemon and what every step saw.
struct Root {
    dir: PathBuf,
    bin: PathBuf,
    pipe: String,
    old: Option<Child>,
    failed: Vec<String>,
}

impl Root {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let tag = format!(
            "{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(format!("winup-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["profile", "appdata", "local", "tmp", "work"] {
            std::fs::create_dir_all(dir.join(sub)).expect("a private folder");
        }
        let cfg = dir.join("appdata").join(crabitty_brand::DIR_NAME);
        std::fs::create_dir_all(&cfg).expect("the settings folder");
        std::fs::write(
            cfg.join("config.toml"),
            "shell.program = 'powershell.exe'\nshell.args = ['-NoLogo']\n",
        )
        .expect("the settings file");
        Self {
            dir,
            bin: session_binary(),
            pipe: format!(r"\\.\pipe\{}-winup-{tag}", crabitty_brand::DIR_NAME),
            old: None,
            failed: Vec::new(),
        }
    }

    fn fail_file(&self) -> PathBuf {
        self.dir.join("fail")
    }

    fn command(&self, args: &[&str]) -> Command {
        let p = crabitty_brand::ENV_PREFIX;
        let d = |s: &str| self.dir.join(s);
        let mut c = Command::new(&self.bin);
        c.env_clear();
        for k in [
            "SystemRoot",
            "windir",
            "ComSpec",
            "PATH",
            "PATHEXT",
            "SystemDrive",
            "ProgramData",
            "ALLUSERSPROFILE",
            "PUBLIC",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "CommonProgramFiles",
            "CommonProgramFiles(x86)",
            "CommonProgramW6432",
            "USERNAME",
            "USERDOMAIN",
            "OS",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
            "COMPUTERNAME",
        ] {
            if let Some(v) = std::env::var_os(k) {
                c.env(k, v);
            }
        }
        c.env("USERPROFILE", d("profile"))
            .env("HOME", d("profile"))
            .env("APPDATA", d("appdata"))
            .env("LOCALAPPDATA", d("local"))
            .env("TEMP", d("tmp"))
            .env("TMP", d("tmp"))
            .env(format!("{p}_SESSIOND_SOCKET"), &self.pipe)
            .env(format!("{p}_TEST_UPGRADE_FAIL_FILE"), self.fail_file())
            // The new daemon of an upgrade is detached: its standard error
            // is appended here (debug builds), so a failed take-over says
            // why.
            .env(format!("{p}_TEST_UPGRADE_LOG"), self.new_log_file())
            .args(args)
            .current_dir(d("work"))
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str], wait: Duration) -> Ran {
        let child = self
            .command(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("{args:?}: {e}"));
        finish(child, wait)
    }

    fn ctl(&self, args: &[&str]) -> Ran {
        let mut a = vec!["ctl"];
        a.extend_from_slice(args);
        self.run(&a, WAIT)
    }

    /// Starts the old daemon in the foreground as this test's child.
    fn start(&mut self) {
        let log = std::fs::File::create(self.dir.join("daemon.log")).unwrap();
        let child = self
            .command(&["daemon", "--foreground"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        self.old = Some(child);
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("daemon.log")).unwrap_or_default()
    }

    fn new_log_file(&self) -> PathBuf {
        self.dir.join("new-daemon.log")
    }

    /// What the new daemons of the upgrades wrote.
    fn new_log(&self) -> String {
        std::fs::read_to_string(self.new_log_file()).unwrap_or_default()
    }

    fn old_pid(&self) -> u32 {
        self.old.as_ref().map_or(0, Child::id)
    }

    fn old_runs(&mut self) -> bool {
        self.old
            .as_mut()
            .is_some_and(|c| c.try_wait().ok().flatten().is_none())
    }

    fn step(&mut self, name: &str, ok: bool, saw: &str) {
        let cut: String = saw.chars().take(800).collect();
        println!(
            "OBSERVED: {name}: {} {cut}",
            if ok { "ok" } else { "FAILED" }
        );
        if !ok {
            self.failed.push(name.to_owned());
        }
    }

    /// The pane's program's process id (`ls --json --panes`).
    fn pane_pid(&self, pane: u64) -> Option<u64> {
        let v = self.ctl(&["ls", "--json", "--panes"]).json()?;
        v["sessions"]
            .as_array()?
            .iter()
            .flat_map(|s| s["positions"].as_array().cloned().unwrap_or_default())
            .find(|p| p["id"].as_u64() == Some(pane))
            .and_then(|p| p["pid"].as_u64())
    }

    /// The highest counter value on the pane's screen.
    fn counter(&self, pane: u64) -> Option<u64> {
        let r = self.ctl(&["capture", "-t", &format!("%{pane}"), "--json"]);
        let v = r.json()?;
        v["rows"]
            .as_array()?
            .iter()
            .filter_map(|r| r["text"].as_str())
            .filter_map(|t| t.trim().strip_prefix("tick "))
            .filter_map(|n| n.trim().parse().ok())
            .max()
    }

    /// Waits until the counter is above `than`; the value seen.
    fn counter_above(&self, pane: u64, than: u64) -> Option<u64> {
        self.counter_above_within(pane, than, WAIT)
    }

    /// [`Root::counter_above`] with its own time limit.
    fn counter_above_within(&self, pane: u64, than: u64, limit: Duration) -> Option<u64> {
        let end = Instant::now() + limit;
        loop {
            match self.counter(pane) {
                Some(n) if n > than => return Some(n),
                _ if Instant::now() >= end => return None,
                _ => std::thread::sleep(Duration::from_millis(250)),
            }
        }
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = self.ctl(&["kill-server", "-y"]);
        if let Some(mut c) = self.old.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The process id an answer names last.
fn named_pid(text: &str) -> Option<u32> {
    text.split_whitespace()
        .rev()
        .filter_map(|w| w.trim_end_matches(['.', '\r', '\n']).parse().ok())
        .next()
}

/// Whether process `pid` runs (`tasklist`, which every Windows has).
fn alive(pid: u64) -> bool {
    let out = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .stdin(Stdio::null())
        .output();
    out.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
}

#[test]
fn an_upgrade_keeps_the_program_and_a_dead_successor_leaves_the_old_daemon_serving() {
    let mut root = Root::new();
    println!("OBSERVED: private root {}", root.dir.display());
    let pane_host = root.bin.with_file_name(format!(
        "{}{}",
        crabitty_brand::PANE_HOST_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ));
    println!(
        "OBSERVED: pane host program beside the daemon: {}",
        pane_host.is_file()
    );
    root.start();
    let old_pid = root.old_pid();
    let end = Instant::now() + WAIT;
    let mut up = root.ctl(&["ls", "--json"]);
    while up.code != 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
        up = root.ctl(&["ls", "--json"]);
    }
    let saw = format!("pid {old_pid}, ls exit {}", up.code);
    root.step("the old daemon answers", up.code == 0, &saw);

    // A session whose program counts.
    let made = root.ctl(&[
        "new",
        "-d",
        "--json",
        "-s",
        "count",
        "--",
        "powershell.exe",
        "-NoLogo",
        "-NoProfile",
        "-Command",
        "$i=0; while ($true) { $i++; Write-Output \"tick $i\"; Start-Sleep -Milliseconds 200 }",
    ]);
    let pane = made.json().and_then(|v| v["pane"].as_u64());
    let saw = format!("exit {} {} {}", made.code, made.out.trim(), made.err.trim());
    root.step("a counting session starts", pane.is_some(), &saw);
    let Some(pane) = pane else {
        panic!("no session: {:?}\nlog: {}", root.failed, root.log());
    };
    // The first start of PowerShell on a machine can take longer than every
    // later step (a run showed the first tick only after more than half a
    // minute, and five ticks a second from then on).
    let first = root
        .counter_above_within(pane, 0, Duration::from_secs(180))
        .unwrap_or(0);
    let pid = root.pane_pid(pane).unwrap_or(0);
    root.step(
        "the counter runs",
        first > 0 && pid > 0,
        &format!("tick {first}, program pid {pid}"),
    );

    // ---- The new daemon dies half way: the old one serves on.
    std::fs::write(root.fail_file(), "stall-pane").unwrap();
    let mut pid_file = root.fail_file().into_os_string();
    pid_file.push(".pid");
    let pid_file = PathBuf::from(pid_file);
    let upgrade = root
        .command(&["daemon", "--upgrade"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let end = Instant::now() + WAIT;
    let mut stalled = None;
    while stalled.is_none() && Instant::now() < end {
        stalled = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        std::thread::sleep(Duration::from_millis(100));
    }
    root.step(
        "the new daemon reaches the middle of the hand-over",
        stalled.is_some(),
        &format!("{stalled:?}"),
    );
    if let Some(p) = stalled {
        let k = Command::new("taskkill")
            .args(["/F", "/PID", &p.to_string()])
            .stdin(Stdio::null())
            .output();
        let saw = format!("{k:?}");
        root.step(
            "the new daemon is killed",
            k.is_ok_and(|o| o.status.success()),
            &saw,
        );
    }
    let r = finish(upgrade, Duration::from_secs(120));
    let saw = format!("exit {} {} {}", r.code, r.out.trim(), r.err.trim());
    root.step("the upgrade reports a failure", r.code != 0, &saw);
    let _ = std::fs::write(root.fail_file(), "");
    let _ = std::fs::remove_file(&pid_file);
    let runs = root.old_runs();
    root.step("the old daemon still runs", runs, &format!("pid {old_pid}"));
    let r = root.ctl(&["ls", "--json"]);
    let saw = format!("exit {} {}", r.code, r.out.trim());
    root.step("the old daemon still answers", r.code == 0, &saw);
    let same = root.pane_pid(pane);
    root.step(
        "the program is the same after the failed upgrade",
        same == Some(pid),
        &format!("{same:?} (was {pid})"),
    );
    let before = root.counter(pane).unwrap_or(first);
    let after_failure = root.counter_above(pane, before);
    root.step(
        "the counter goes on after the failed upgrade",
        after_failure.is_some(),
        &format!("{before} then {after_failure:?}"),
    );

    // ---- An upgrade with the same build.
    let r = root.run(&["daemon", "--upgrade"], Duration::from_secs(300));
    let new_pid = named_pid(&r.out);
    let saw = format!("exit {} {} {}", r.code, r.out.trim(), r.err.trim());
    root.step(
        "the upgrade goes through",
        r.code == 0 && new_pid.is_some_and(|p| p != old_pid),
        &saw,
    );
    let end = Instant::now() + WAIT;
    while root.old_runs() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
    }
    let gone = !root.old_runs();
    let status = root
        .old
        .as_mut()
        .and_then(|c| c.try_wait().ok().flatten())
        .map(|s| s.to_string());
    root.step(
        "the old daemon exits",
        gone,
        &format!("pid {old_pid}: {status:?}"),
    );
    let new_runs = new_pid.is_some_and(|p| alive(u64::from(p)));
    root.step("the new daemon runs", new_runs, &format!("{new_pid:?}"));
    let same = root.pane_pid(pane);
    root.step(
        "the program keeps its process id",
        same == Some(pid),
        &format!("{same:?} (was {pid})"),
    );
    let before = root.counter(pane).unwrap_or(0);
    let later = root.counter_above(pane, before);
    root.step(
        "the counter goes on in the new daemon",
        before >= first && later.is_some(),
        &format!("{before} then {later:?}"),
    );
    let failed = std::mem::take(&mut root.failed);
    assert!(
        failed.is_empty(),
        "steps that failed: {failed:?}\nold daemon's log: {}\nnew daemons' log: {}",
        root.log(),
        root.new_log()
    );
}
