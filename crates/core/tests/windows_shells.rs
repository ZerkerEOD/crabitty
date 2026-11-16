//! Shell integration on Windows through a real ConPTY into the engine
//! (daily-driver spec 7, 21, 22.1 item 8): PowerShell 7 when present,
//! Windows PowerShell and cmd, with the scripts injected exactly as
//! `env::pane_command_with` plans; plus an observation of profile
//! detection (spec 8.3). Every test prints `OBSERVED:` lines (CI runs with
//! `--nocapture`) and `SKIPPED:` for what the machine lacks.

#![cfg(windows)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use hermitty_config::Config;
use hermitty_core::LaunchOptions;
use hermitty_core::env::{SpawnEnv, pane_command_with};
use hermitty_vt_core::grid::PromptKind;
use hermitty_vt_core::{Event, Terminal};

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

struct Session {
    writer: hermitty_pty::PtyWriter,
    _control: hermitty_pty::PtyControl,
    _child: hermitty_pty::Child,
    rx: Receiver<Vec<u8>>,
    term: Terminal,
    marks: Vec<(PromptKind, Option<i32>)>,
    raw: Vec<u8>,
    integrated: bool,
}

impl Session {
    fn start(program: &Path, integration: bool, dir: &Path) -> Self {
        let mut config = Config::default();
        config.shell.program = Some(program.display().to_string());
        config.shell.working_directory = Some(dir.display().to_string());
        config.shell_integration.enabled = integration;
        let var = |k: &str| std::env::var_os(k);
        let pane = pane_command_with(
            &config,
            &LaunchOptions::default(),
            &[],
            &SpawnEnv {
                windows: true,
                var: &var,
                scripts_dir: Some(dir.join("shell-integration")),
            },
        );
        println!(
            "OBSERVED: {} integration={integration} planned={} error={:?} args={:?}",
            program.display(),
            pane.integrated,
            pane.error,
            pane.command.args
        );
        let pty = hermitty_pty::spawn(&hermitty_pty::SpawnOptions {
            command: pane.command,
            size: hermitty_pty::WinSize {
                cols: 120,
                rows: 30,
                pixel_width: 0,
                pixel_height: 0,
            },
            ..Default::default()
        })
        .expect("spawn");
        let (tx, rx) = channel();
        let mut reader = pty.reader;
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let cfg = hermitty_vt_core::config::Config {
            size: hermitty_vt_core::Size::new(120, 30),
            ..Default::default()
        };
        Self {
            writer: pty.writer,
            _control: pty.control,
            _child: pty.child,
            rx,
            term: Terminal::new(cfg),
            marks: Vec::new(),
            raw: Vec::new(),
            integrated: pane.integrated,
        }
    }

    fn pump(&mut self, wait: Duration) {
        if let Ok(bytes) = self.rx.recv_timeout(wait) {
            self.term.advance(&bytes);
            self.raw.extend_from_slice(&bytes);
            let mut replies = Vec::new();
            self.term.take_replies(&mut replies);
            if !replies.is_empty() {
                let _ = self.writer.write_all(&replies);
            }
            let events: Vec<Event> = self.term.drain_events().collect();
            for e in events {
                if let Event::PromptMark {
                    kind, exit_code, ..
                } = e
                {
                    self.marks.push((kind, exit_code));
                }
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
            "OBSERVED: timed out waiting for {what}; marks {:?}; output {}",
            self.marks,
            String::from_utf8_lossy(&self.raw).escape_debug()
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
        self.writer.write_all(format!("{s}\r").as_bytes()).unwrap();
    }

    fn output(&self) -> String {
        String::from_utf8_lossy(&self.raw).into_owned()
    }

    fn cwd(&self) -> Option<String> {
        self.term.working_directory().map(|w| w.path.clone())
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
    let prefix = hermitty_brand::ENV_PREFIX;
    s.line(&format!(
        "Write-Output (\"leaked=\" + @(Get-ChildItem env: | Where-Object {{ $_.Name -like '{prefix}_*' }}).Count)"
    ));
    assert!(s.wait_for("the leak count", |s| s.output().contains("leaked=")));
    s.settle(300);
    println!(
        "OBSERVED: {tag} leaked line present: {}",
        s.output().contains("leaked=0")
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
        assert!(s.marks.is_empty(), "no prompt marks");
        assert!(!out.contains("]133;"), "no OSC 133 in the output");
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
    let found = hermitty_core::profile::detect();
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
