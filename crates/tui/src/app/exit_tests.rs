//! Exit paths on a private pseudoterminal (spec 9.1; 26.3's TUIC row):
//! the client runs as a real process (this test binary, re-run as a helper)
//! on a pseudoterminal whose other end is an outer vt-core engine (a core
//! `Pane`, which also answers the capability probe). After each way of
//! ending (detach, session end, a panic, `SIGTERM`, `SIGHUP` and `SIGINT`
//! to the client, `SIGTERM` to its guardian) the test checks the outer
//! engine's modes (alternate screen, mouse, bracketed paste, focus
//! events, Kitty keyboard flags, cursor, autowrap) and the terminal's
//! settings (`stty -a` run on the same terminal afterwards).
//!
//! Only private pseudoterminals are used, never the terminal the tests run
//! in. Without `/bin/sh`, `stty`, `kill` or `sleep` the tests skip with a
//! message.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_core::layout::PaneId;
use hermitty_core::{Pane, PaneOptions, Waker};
use hermitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseTracking};
use hermitty_vt_core::{Config, Mode, Screen, Terminal};

use super::Exit;
use super::fake;
use super::link::Update;
use super::prompt::{AskKind, AskRequest};
use super::run::{RunOptions, run};
use super::term;

/// The helper's role, scenario and scratch directory.
const HELPER_VAR: &str = "TUIC_EXIT_HELPER";
const HELPER_TEST: &str = "app::exit_tests::exit_helper";

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
}

fn tools_present() -> bool {
    std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "command -v stty && command -v kill && command -v sleep",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Not a test of its own: the entry point of the helper processes (it
/// returns at once unless [`HELPER_VAR`] is set).
#[test]
fn exit_helper() {
    let Ok(v) = std::env::var(HELPER_VAR) else {
        return;
    };
    let mut parts = v.splitn(3, ':');
    let (role, scenario, dir) = (
        parts.next().unwrap_or_default().to_owned(),
        parts.next().unwrap_or_default().to_owned(),
        PathBuf::from(parts.next().unwrap_or_default()),
    );
    if role == "guardian" {
        let mut cmd = std::process::Command::new(std::env::current_exe().expect("exe"));
        cmd.args([
            HELPER_TEST,
            "--exact",
            "--nocapture",
            "--test-threads=1",
            "-q",
        ])
        .env(HELPER_VAR, format!("ui:{scenario}:{}", dir.display()));
        let status = term::guard(cmd).expect("guard");
        std::process::exit(i32::from(term::passed_on(&status)));
    }
    ui(&scenario, &dir);
}

fn ui(scenario: &str, dir: &Path) {
    #[cfg(unix)]
    let parent = std::os::unix::process::parent_id();
    #[cfg(not(unix))]
    let parent = 0;
    std::fs::write(
        dir.join("ui.pid"),
        format!("{} {parent}", std::process::id()),
    )
    .expect("pid file");
    let scenario = scenario.to_owned();
    let connect: super::run::Connect = Box::new(move |broker, waker| {
        if scenario == "askpass" {
            let a = broker.ask(AskRequest {
                text: "tester@host's password: ".into(),
                kind: AskKind::Text,
            });
            if a.as_deref() != Some("s3cret") {
                return Err(format!("wrong answer {a:?}"));
            }
        }
        let (link, script) = fake::link();
        let (p, _h) = fake::pane(80, 23);
        {
            let mut s = script.lock().unwrap();
            s.push(Update::Size { cols: 80, rows: 23 });
            s.push(Update::PaneAdded {
                pane: PaneId(1),
                handle: p,
            });
            s.push(fake::layout("work", vec![fake::tab(1, 1)], 0));
        }
        if scenario == "ended" || scenario == "panic" {
            let script = script.clone();
            let waker = waker.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1500));
                {
                    let mut s = script.lock().unwrap();
                    if scenario == "ended" {
                        s.push(Update::Ended(Some(4)));
                    } else {
                        s.panic_on_take = true;
                    }
                }
                waker.wake();
            });
        }
        waker.wake();
        Ok(link)
    });
    let exit = run(
        RunOptions {
            guarded: true,
            ..RunOptions::default()
        },
        connect,
    );
    if let Some(m) = exit.message() {
        eprintln!("{m}");
    }
    std::process::exit(i32::from(exit.code()));
}

/// The outer terminal: a pane running the guardian through `sh`, which
/// prints the status and the terminal's settings afterwards.
struct Outer {
    pane: Pane,
    dir: PathBuf,
}

fn start(scenario: &str) -> Outer {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "tuic-exit-{}-{scenario}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let exe = std::env::current_exe().expect("exe");
    // The pause before printing lets a client whose guardian died restore
    // first (it notices within 100 ms).
    let script = format!(
        "'{}' {HELPER_TEST} --exact --nocapture --test-threads=1 -q; s=$?; \
         sleep 1; echo \"EXITED $s\"; stty -a; echo DONE; sleep 3",
        exe.display()
    );
    let mut shell = hermitty_config::model::Shell {
        program: Some("/bin/sh".into()),
        args: vec!["-c".into(), script],
        ..hermitty_config::model::Shell::default()
    };
    shell.env.insert(
        HELPER_VAR.into(),
        format!("guardian:{scenario}:{}", dir.display()),
    );
    shell.term = Some("xterm-256color".into());
    let mut command =
        hermitty_core::env::child_command(&shell, &hermitty_core::LaunchOptions::default(), &[]);
    command.cwd = Some(dir.clone());
    let mut opts = PaneOptions {
        command,
        size: Default::default(),
        engine: Config::default(),
    };
    opts.size.cols = 80;
    opts.size.rows = 24;
    let pane = Pane::spawn_local(opts, Arc::new(NoWake)).expect("spawn on a pty");
    Outer { pane, dir }
}

impl Outer {
    fn wait(&self, what: &str, f: impl Fn(&Terminal) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if f(&self.pane.lock()) {
                return;
            }
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}; screen:\n{}",
                text(&self.pane.lock())
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn attached(&self) {
        self.wait("the client's alternate screen", |t| {
            t.active_screen() == Screen::Alternate && text(t).contains("work")
        });
    }

    fn key(&self, c: char, mods: Modifiers) {
        let ev = KeyEvent {
            key: Key::Char(c),
            mods,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: if mods == Modifiers::NONE {
                c.to_string()
            } else {
                String::new()
            },
        };
        let mut b = Vec::new();
        self.pane.lock().encode_key(&ev, &mut b);
        self.pane.write(b);
    }

    fn pids(&self) -> (u32, u32) {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(s) = std::fs::read_to_string(self.dir.join("ui.pid"))
                && let Some((a, b)) = s.split_once(' ')
                && let (Ok(a), Ok(b)) = (a.parse(), b.parse())
            {
                return (a, b);
            }
            assert!(Instant::now() < end, "no pid file");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn kill(&self, sig: &str, pid: u32) {
        let ok = std::process::Command::new("kill")
            .args([format!("-{sig}"), pid.to_string()])
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "kill -{sig} {pid}");
    }

    /// Waits for the end and checks that everything is restored; returns
    /// the exit status `sh` printed.
    fn restored(&self) -> i32 {
        self.wait("the settings after the exit", |t| text(t).contains("DONE"));
        let t = self.pane.lock();
        let screen = text(&t);
        assert_eq!(
            t.active_screen(),
            Screen::Primary,
            "alternate screen left\n{screen}"
        );
        let m = t.input_modes();
        assert_eq!(m.mouse_tracking, MouseTracking::Off, "mouse\n{screen}");
        assert!(!m.bracketed_paste, "bracketed paste\n{screen}");
        assert!(!m.focus_reporting, "focus events\n{screen}");
        assert_eq!(m.kitty.0, 0, "Kitty keyboard flags\n{screen}");
        assert_eq!(
            t.mode(Mode::Dec(25)),
            hermitty_vt_core::term::ModeState::Set,
            "cursor shown"
        );
        assert_eq!(
            t.mode(Mode::Dec(7)),
            hermitty_vt_core::term::ModeState::Set,
            "autowrap"
        );
        let words: Vec<&str> = screen.split_whitespace().collect();
        for flag in ["icanon", "echo", "isig", "icrnl", "opost"] {
            assert!(words.contains(&flag), "{flag} not restored\n{screen}");
            assert!(!words.contains(&&*format!("-{flag}")), "-{flag}\n{screen}");
        }
        let code = screen
            .lines()
            .find_map(|l| l.trim().strip_prefix("EXITED "))
            .and_then(|c| c.trim().parse().ok())
            .unwrap_or(-1);
        let _ = std::fs::remove_dir_all(&self.dir);
        code
    }
}

fn text(t: &Terminal) -> String {
    let g = t.grid();
    let mut s = String::new();
    for i in 0..g.history_len() {
        if let Some(r) = g.history_row(i) {
            s.push_str(r.text().trim_end());
            s.push('\n');
        }
    }
    for r in 0..t.size().rows {
        if let Some(row) = g.active_row(r) {
            s.push_str(row.text().trim_end());
            s.push('\n');
        }
    }
    s
}

macro_rules! needs_tools {
    () => {
        if !tools_present() {
            eprintln!("skipped: /bin/sh, stty, kill or sleep missing");
            return;
        }
    };
}

#[test]
fn detach_restores_the_terminal() {
    needs_tools!();
    let o = start("detach");
    o.attached();
    {
        let t = o.pane.lock();
        // The client really changed the outer terminal.
        assert_ne!(t.input_modes().mouse_tracking, MouseTracking::Off);
    }
    o.key('b', Modifiers::CTRL);
    o.key('d', Modifiers::NONE);
    assert_eq!(o.restored(), 0);
}

#[test]
fn session_end_restores_the_terminal_and_passes_the_exit_code() {
    needs_tools!();
    let o = start("ended");
    o.attached();
    assert_eq!(o.restored(), 4);
}

#[test]
fn a_panic_restores_the_terminal() {
    needs_tools!();
    let o = start("panic");
    o.attached();
    assert_eq!(o.restored(), 101);
}

#[test]
fn signals_to_the_client_restore_the_terminal() {
    needs_tools!();
    for (sig, n) in [("TERM", 15), ("HUP", 1), ("INT", 2)] {
        let o = start(&format!("signal-{sig}"));
        o.attached();
        let (ui, _) = o.pids();
        o.kill(sig, ui);
        assert_eq!(o.restored(), 128 + n, "SIG{sig}");
    }
}

#[test]
fn a_signal_to_the_guardian_restores_the_terminal() {
    needs_tools!();
    let o = start("guardian-term");
    o.attached();
    let (_, guardian) = o.pids();
    o.kill("TERM", guardian);
    assert_eq!(o.restored(), 143);
}

#[test]
fn askpass_before_the_alternate_screen_hides_the_secret() {
    needs_tools!();
    let o = start("askpass");
    o.wait("the askpass prompt", |t| {
        text(t).contains("ssh: tester@host's password:")
    });
    for c in "s3cret".chars() {
        o.key(c, Modifiers::NONE);
    }
    {
        let t = o.pane.lock();
        assert!(!text(&t).contains("s3cret"), "the secret was echoed");
    }
    let mut b = Vec::new();
    o.pane.lock().encode_key(
        &KeyEvent {
            key: Key::Named(hermitty_vt_core::input::NamedKey::Enter),
            mods: Modifiers::NONE,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: String::new(),
        },
        &mut b,
    );
    o.pane.write(b);
    o.attached();
    o.key('b', Modifiers::CTRL);
    o.key('d', Modifiers::NONE);
    assert_eq!(o.restored(), 0);
}

#[test]
fn exit_codes() {
    assert_eq!(Exit::Detached.code(), 0);
    assert_eq!(Exit::SessionEnded(None).code(), 0);
    assert_eq!(Exit::SessionEnded(Some(258)).code(), 2);
    assert_eq!(Exit::Failed("x".into()).code(), 1);
    assert!(Exit::Closed("y".into()).message().unwrap().contains('y'));
}
