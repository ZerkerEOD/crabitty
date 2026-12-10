//! Shell integration on Windows through a real ConPTY into the engine
//! (daily-driver spec 7, 21, 22.1 item 8): PowerShell 7 when present,
//! Windows PowerShell and cmd, each started through the core's own pane
//! spawn path (`instance::spawn_request_with`, which injects the scripts
//! as `env::pane_command_with` plans); plus an observation of profile
//! detection (spec 8.3). Every test prints `OBSERVED:` lines (CI runs with
//! `--nocapture`) and `SKIPPED:` for what the machine lacks.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_core::env::SpawnEnv;
use crabitty_core::instance::{PaneRequest, spawn_request_with};
use crabitty_core::{Pane, PaneEvent, Waker};
use crabitty_vt_core::Event;
use crabitty_vt_core::grid::PromptKind;

const TIMEOUT: Duration = Duration::from_secs(40);

fn scratch(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("core-win-shells-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn system_root() -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
}

fn pwsh7() -> Option<PathBuf> {
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from)?;
    let p = pf.join("PowerShell").join("7").join("pwsh.exe");
    p.is_file().then_some(p)
}

fn windows_powershell() -> PathBuf {
    system_root()
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe")
}

fn cmd() -> PathBuf {
    std::env::var_os("ComSpec")
        .map(PathBuf::from)
        .unwrap_or_else(|| system_root().join("System32").join("cmd.exe"))
}

/// Nothing to wake: the test polls the pane.
struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

/// One pane started the way the core starts every pane
/// (`instance::spawn_request_with`: the profile's command with the
/// integration scripts injected, a ConPTY, the pane's own reader and
/// engine threads), observed through its engine events and grid.
struct Session {
    pane: Pane,
    marks: Vec<(PromptKind, Option<i32>)>,
    /// Whether each of `marks` carried the pane's secret.
    signed: Vec<bool>,
    integrated: bool,
}

impl Session {
    fn start(program: &Path, integration: bool, dir: &Path) -> Self {
        let mut config = Config::default();
        config.shell.program = Some(program.display().to_string());
        config.shell.working_directory = Some(dir.display().to_string());
        config.shell_integration.enabled = integration;
        let size = crabitty_pty::WinSize {
            cols: 120,
            rows: 30,
            pixel_width: 0,
            pixel_height: 0,
        };
        let req = PaneRequest {
            profile: None,
            config,
            command: Vec::new(),
            working_directory: None,
            size,
            notes: Vec::new(),
            restored_text: Vec::new(),
            remote: None,
        };
        let var = |k: &str| std::env::var_os(k);
        let pane = spawn_request_with(
            &req,
            &[],
            Arc::new(NoWake),
            &SpawnEnv {
                windows: true,
                var: &var,
                scripts_dir: Some(dir.join("shell-integration")),
            },
        )
        .expect("spawn");
        let launch = pane.launch().clone();
        println!(
            "OBSERVED: {} integration={integration} planned={} error={:?}",
            program.display(),
            launch.integrated,
            launch.integration_error,
        );
        Self {
            integrated: launch.integrated,
            pane,
            marks: Vec::new(),
            signed: Vec::new(),
        }
    }

    fn pump(&mut self, wait: Duration) {
        std::thread::sleep(wait);
        while let Some(e) = self.pane.try_event() {
            if let PaneEvent::Engine(Event::PromptMark {
                kind,
                exit_code,
                signed,
                ..
            }) = e
            {
                self.marks.push((kind, exit_code));
                self.signed.push(signed);
            }
        }
    }

    fn wait_for(&mut self, what: &str, mut cond: impl FnMut(&Self) -> bool) -> bool {
        let end = Instant::now() + TIMEOUT;
        while Instant::now() < end {
            if cond(self) {
                return true;
            }
            self.pump(Duration::from_millis(25));
        }
        println!(
            "OBSERVED: timed out waiting for {what}; marks {:?}; screen {}",
            self.marks,
            self.output().escape_debug()
        );
        false
    }

    fn settle(&mut self, ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            self.pump(Duration::from_millis(10));
        }
    }

    fn count(&self, k: PromptKind) -> usize {
        self.marks.iter().filter(|(m, _)| *m == k).count()
    }

    fn line(&mut self, s: &str) {
        self.pane.write(format!("{s}\r").into_bytes());
    }

    /// The scrollback and the screen as text.
    fn output(&self) -> String {
        let t = self.pane.lock();
        let g = t.grid();
        let mut out = String::new();
        for i in 0..g.history_len() {
            if let Some(r) = g.history_row(i) {
                out.push_str(&r.text());
                out.push('\n');
            }
        }
        for r in 0..t.size().rows {
            if let Some(r) = g.active_row(r) {
                out.push_str(&r.text());
                out.push('\n');
            }
        }
        out
    }

    fn cwd(&self) -> Option<String> {
        self.pane.lock().working_directory().map(|w| w.path.clone())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.pane.terminate();
    }
}

/// PowerShell (7 or 5.1): A/B/C/D with the exit status, OSC 7 after `cd`.
fn powershell_marks(program: &Path, tag: &str) {
    let dir = scratch(tag);
    let mut s = Session::start(program, true, &dir);
    assert!(
        s.integrated,
        "integration planned for {}",
        program.display()
    );
    assert!(
        s.wait_for("the first prompt", |s| s.count(PromptKind::CommandStart)
            >= 1),
        "no prompt mark from {}",
        program.display()
    );
    s.settle(300);
    let ends = s.count(PromptKind::CommandEnd);
    s.line("cmd /c exit 3");
    assert!(s.wait_for(
        "the end of a failing command",
        |s| s.count(PromptKind::CommandEnd) > ends
    ));
    s.settle(300);
    println!("OBSERVED: {tag} marks {:?}", s.marks);
    assert!(s.count(PromptKind::OutputStart) >= 1, "C mark");
    assert!(
        s.marks
            .iter()
            .any(|(k, c)| *k == PromptKind::CommandEnd && *c == Some(3)),
        "D;3 mark: {:?}",
        s.marks
    );
    // Broken, this shows PowerShell's marks without the pane's secret: the
    // terminal could not tell them from those of a program it runs (a
    // remote shell's own marks would end the local `ssh` command).
    assert!(s.pane.lock().has_mark_key(), "the pane has its secret");
    assert!(
        s.signed.iter().all(|x| *x),
        "{tag}: every mark is signed: {:?} {:?}",
        s.marks,
        s.signed
    );
    let sub = dir.join("osc7-target");
    std::fs::create_dir_all(&sub).unwrap();
    s.line(&format!("Set-Location '{}'", sub.display()));
    let ok = s.wait_for("the OSC 7 directory", |s| {
        s.cwd()
            .is_some_and(|c| c.to_ascii_lowercase().contains("osc7-target"))
    });
    println!("OBSERVED: {tag} OSC 7 cwd {:?}", s.cwd());
    assert!(ok, "OSC 7 after Set-Location");
    // Our variables are gone before the first prompt (spec 7.2).
    let prefix = crabitty_brand::ENV_PREFIX;
    s.line(&format!(
        "Write-Output (\"leaked=\" + @(Get-ChildItem env: | Where-Object {{ $_.Name -like '{prefix}_*' }}).Count)"
    ));
    assert!(s.wait_for("the leak count", |s| !leak_counts(&s.output()).is_empty()));
    s.settle(300);
    let counts = leak_counts(&s.output());
    println!("OBSERVED: {tag} leak counts {counts:?}");
    assert!(
        counts.iter().all(|&n| n == 0),
        "{tag}: our variables leaked into the shell: {counts:?}"
    );
    s.line("exit");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn powershell_7_integration() {
    match pwsh7() {
        Some(p) => powershell_marks(&p, "pwsh7"),
        None => println!("SKIPPED: PowerShell 7 is not installed"),
    }
}

#[test]
fn windows_powershell_integration() {
    let p = windows_powershell();
    if !p.is_file() {
        println!("SKIPPED: Windows PowerShell not found");
        return;
    }
    powershell_marks(&p, "powershell");
}

#[test]
fn cmd_integration_prompt_marks() {
    let dir = scratch("cmd");
    let mut s = Session::start(&cmd(), true, &dir);
    assert!(s.integrated, "cmd: PROMPT injected when unset");
    assert!(
        s.wait_for("the first prompt", |s| s.count(PromptKind::CommandStart)
            >= 1)
    );
    let starts = s.count(PromptKind::PromptStart);
    s.line("ver");
    assert!(
        s.wait_for("the next prompt", |s| s.count(PromptKind::PromptStart)
            > starts)
    );
    s.settle(200);
    println!("OBSERVED: cmd marks {:?}", s.marks);
    // cmd reports A, B and D without a status (spec 7.1).
    assert!(s.count(PromptKind::CommandEnd) >= 1);
    s.line("exit");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn disabled_integration_injects_nothing() {
    let shells: Vec<PathBuf> = [Some(windows_powershell()), Some(cmd()), pwsh7()]
        .into_iter()
        .flatten()
        .filter(|p| p.is_file())
        .collect();
    for program in shells {
        let dir = scratch("off");
        let mut s = Session::start(&program, false, &dir);
        assert!(!s.integrated);
        s.settle(3000);
        s.line("echo done-marker");
        assert!(s.wait_for("output", |s| s.output().contains("done-marker")));
        s.settle(500);
        let out = s.output();
        println!(
            "OBSERVED: {} without integration: marks {:?}",
            program.display(),
            s.marks
        );
        // Every OSC 133 the engine parses is a prompt-mark event.
        assert!(s.marks.is_empty(), "no prompt marks");
        assert!(!out.contains("]133;"), "no OSC 133 shown as text");
        assert!(
            !dir.join("shell-integration").exists(),
            "no scripts written"
        );
        s.line("exit");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The user's PowerShell profile still runs with integration on (spec
/// 7.2: `-NoExit -Command` keeps profile loading). Only on CI (`CI` set),
/// where the runner's profile may be written and is restored after.
#[test]
fn powershell_profile_still_runs() {
    if std::env::var_os("CI").is_none() {
        println!("SKIPPED: writes the user's PowerShell profile; runs on CI only");
        return;
    }
    let program = windows_powershell();
    if !program.is_file() {
        println!("SKIPPED: Windows PowerShell not found");
        return;
    }
    let out = std::process::Command::new(&program)
        .args(["-NoProfile", "-NonInteractive", "-Command", "$PROFILE"])
        .output()
        .expect("powershell");
    let profile = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim().to_owned());
    println!("OBSERVED: profile path {}", profile.display());
    let backup = std::fs::read(&profile).ok();
    std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
    std::fs::write(&profile, "$global:ProfileProbe = 'profile-ran'\r\n").unwrap();
    let dir = scratch("profile");
    let mut s = Session::start(&program, true, &dir);
    let prompt = s.wait_for("the first prompt", |s| {
        s.count(PromptKind::CommandStart) >= 1
    });
    s.line("Write-Output (\"probe=\" + $global:ProfileProbe)");
    let ran = s.wait_for("the probe", |s| s.output().contains("probe=profile-ran"));
    s.line("exit");
    match backup {
        Some(b) => std::fs::write(&profile, b).unwrap(),
        None => {
            let _ = std::fs::remove_file(&profile);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    println!("OBSERVED: prompt marks {prompt}, profile ran {ran}");
    assert!(prompt && ran);
}

/// Spec 8.3: prints what detection finds (PowerShell 7, Windows
/// PowerShell, cmd, Git Bash, WSL distributions). Asserts only what every
/// Windows has.
#[test]
fn profile_detection_observation() {
    let t = Instant::now();
    let found = crabitty_core::profile::detect();
    println!("OBSERVED: detection took {:?}", t.elapsed());
    for d in &found {
        println!(
            "OBSERVED: detected {} ({:?}): {:?} {:?}",
            d.id, d.kind, d.profile.program, d.profile.args
        );
    }
    assert!(
        found.iter().any(|d| d.id == "auto:cmd"),
        "cmd is always there"
    );
    assert!(
        found.iter().any(|d| d.id == "auto:powershell"),
        "Windows PowerShell is inbox"
    );
}

/// Every `leaked=<n>` the shell printed (the echoed command line has
/// `leaked="`, which is not a number and is skipped).
fn leak_counts(output: &str) -> Vec<u64> {
    output
        .match_indices("leaked=")
        .filter_map(|(i, m)| {
            let rest = &output[i + m.len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}
