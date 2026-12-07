//! Exit paths on a private pseudoterminal (spec 9.1; 26.3's TUIC row):
//! the client runs as a real process (this test binary, re-run as a helper)
//! on a pseudoterminal whose other end is an outer vt-core engine (a core
//! `Pane`, which also answers the capability probe). After each way of
//! ending (detach, session end, a panic, `SIGTERM`, `SIGHUP` and `SIGINT`
//! to the client, `SIGKILL` to the client, `SIGTERM` to its guardian,
//! `SIGTERM` and `SIGHUP` to the process group of both) the test checks
//! the outer engine's modes (alternate screen, mouse, bracketed paste,
//! focus events, Kitty keyboard flags, cursor, autowrap) and the
//! terminal's settings (`stty -a` run on the same terminal afterwards).
//!
//! For the process-group cases a third helper role ("group") starts the
//! guardian in a process group of its own and makes it the terminal's
//! foreground group, as a job-control shell does; the signal goes to that
//! group, never to the test's own.
//!
//! Only private pseudoterminals are used, never the terminal the tests run
//! in. Without `/bin/sh`, `stty`, `kill` or `sleep` the tests skip with a
//! message.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::layout::PaneId;
use crabitty_core::{Pane, PaneOptions, Waker};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseTracking};
use crabitty_vt_core::{Config, Mode, Screen, Terminal};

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
    #[cfg(unix)]
    if role == "group" {
        group(&scenario, &dir);
    }
    if role == "guardian" {
        #[cfg(unix)]
        if scenario.starts_with("group-") {
            wait_for_foreground();
        }
        let status = term::guard(helper("ui", &scenario, &dir)).expect("guard");
        std::process::exit(i32::from(term::passed_on(&status)));
    }
    ui(&scenario, &dir);
}

/// The command that re-runs this test binary as the helper with `role`.
fn helper(role: &str, scenario: &str, dir: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(std::env::current_exe().expect("exe"));
    cmd.args([
        HELPER_TEST,
        "--exact",
        "--nocapture",
        "--test-threads=1",
        "-q",
    ])
    .env(HELPER_VAR, format!("{role}:{scenario}:{}", dir.display()));
    cmd
}

/// The "group" role: runs the guardian in a new process group, makes that
/// group the terminal's foreground group (as a job-control shell does) and
/// passes the guardian's status on.
#[cfg(unix)]
fn group(scenario: &str, dir: &Path) -> ! {
    use std::os::unix::process::CommandExt;
    let mut child = helper("guardian", scenario, dir)
        .process_group(0)
        .spawn()
        .expect("spawn the guardian");
    let pid = rustix::process::Pid::from_child(&child);
    rustix::termios::tcsetpgrp(std::io::stdin(), pid).expect("foreground group");
    let status = child.wait().expect("wait");
    std::process::exit(i32::from(term::passed_on(&status)));
}

/// Waits until this process's group is the terminal's foreground group
/// (the "group" role sets it right after the spawn): changing the settings
/// from a background group would stop the process.
#[cfg(unix)]
fn wait_for_foreground() {
    let end = Instant::now() + Duration::from_secs(10);
    while rustix::termios::tcgetpgrp(std::io::stdin()).ok() != Some(rustix::process::getpgrp()) {
        assert!(Instant::now() < end, "never the foreground group");
        std::thread::sleep(Duration::from_millis(5));
    }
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
    let mut opts = RunOptions {
        guarded: true,
        ..RunOptions::default()
    };
    if scenario == "reload" {
        // A config file of its own in the scratch folder, watched while
        // the client runs; never the user's.
        let user = dir.join("config.toml");
        std::fs::write(&user, "[client.caps]\nkitty_keyboard = false\n").expect("config");
        let sources = crabitty_config::Sources {
            user: Some(user),
            ..crabitty_config::Sources::default()
        };
        opts.config = crabitty_config::load(&sources).expect("loads").config;
        opts.watch = Some(sources);
    }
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
    let exit = run(opts, connect);
    if let Some(m) = exit.message() {
        eprintln!("{m}");
    }
    std::process::exit(i32::from(exit.code()));
}

type SetSize = Box<dyn Fn(&Pane, u16, u16)>;

/// The outer terminal: a pane running the guardian through `sh`, which
/// prints the status and the terminal's settings afterwards.
struct Outer {
    pane: Pane,
    dir: PathBuf,
    /// Resizes the pseudoterminal (its type is not exported by the core).
    set_size: SetSize,
}

fn start(scenario: &str) -> Outer {
    start_as("guardian", scenario)
}

fn start_as(role: &str, scenario: &str) -> Outer {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "tuic-exit-{}-{scenario}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let exe = std::env::current_exe().expect("exe");
    // The pause before printing lets a client whose guardian was killed
    // restore first (the kernel sends it `SIGHUP`).
    let script = format!(
        "'{}' {HELPER_TEST} --exact --nocapture --test-threads=1 -q; s=$?; \
         sleep 1; echo \"EXITED $s\"; stty -a; echo DONE; sleep 3",
        exe.display()
    );
    let mut shell = crabitty_config::model::Shell {
        program: Some("/bin/sh".into()),
        args: vec!["-c".into(), script],
        ..crabitty_config::model::Shell::default()
    };
    shell.env.insert(
        HELPER_VAR.into(),
        format!("{role}:{scenario}:{}", dir.display()),
    );
    shell.term = Some("xterm-256color".into());
    let mut command =
        crabitty_core::env::child_command(&shell, &crabitty_core::LaunchOptions::default(), &[]);
    command.cwd = Some(dir.clone());
    let mut opts = PaneOptions {
        command,
        size: Default::default(),
        engine: Config::default(),
    };
    opts.size.cols = 80;
    opts.size.rows = 24;
    let size = opts.size;
    let pane = Pane::spawn_local(opts, Arc::new(NoWake)).expect("spawn on a pty");
    let set_size = Box::new(move |p: &Pane, cols: u16, rows: u16| {
        p.lock().resize(crabitty_vt_core::Size::new(cols, rows));
        let mut s = size;
        s.cols = cols;
        s.rows = rows;
        p.resize(s);
    });
    Outer {
        pane,
        dir,
        set_size,
    }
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
            crabitty_vt_core::term::ModeState::Set,
            "cursor shown"
        );
        assert_eq!(
            t.mode(Mode::Dec(7)),
            crabitty_vt_core::term::ModeState::Set,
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

/// `SIGWINCH` (sent by the pseudoterminal on a resize) makes the client
/// draw at the new size: the status line moves to the new last row.
#[test]
fn a_resize_redraws_at_the_new_size() {
    needs_tools!();
    let o = start("resize");
    o.attached();
    (o.set_size)(&o.pane, 100, 30);
    o.wait("the status line on the new last row", |t| {
        t.size().rows == 30
            && t.grid()
                .active_row(29)
                .is_some_and(|r| r.text().contains("work"))
    });
    o.key('b', Modifiers::CTRL);
    o.key('d', Modifiers::NONE);
    assert_eq!(o.restored(), 0);
}

/// Broken, this shows a running client ignoring a change of its config
/// file (the status line stays at the bottom, the Kitty keyboard flags the
/// file forces on are never set), a file that cannot be read saying
/// nothing, or flags set by a change left on the outer terminal after the
/// client leaves (the restore still using the modes of the start).
#[test]
fn a_changed_config_file_reaches_the_running_client() {
    needs_tools!();
    let o = start("reload");
    o.attached();
    assert_eq!(
        o.pane.lock().input_modes().kitty.0,
        0,
        "forced off at the start"
    );
    let write = |text: &str| {
        let new = o.dir.join("config.toml.new");
        std::fs::write(&new, text).expect("write");
        std::fs::rename(&new, o.dir.join("config.toml")).expect("rename");
    };
    write("[client]\nstatus = \"top\"\n[client.caps]\nkitty_keyboard = true\n");
    o.wait(
        "the status line on the first row, the Kitty flags set",
        |t| {
            t.grid()
                .active_row(0)
                .is_some_and(|r| r.text().starts_with("work"))
                && t.input_modes().kitty.0 != 0
        },
    );
    write("[client\nstatus = \"bottom\"\n");
    o.wait("the sentence about the error", |t| {
        text(t).contains("Your config file has an error")
    });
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

/// What no handler catches: the guardian restores.
#[test]
fn sigkill_to_the_client_restores_the_terminal() {
    needs_tools!();
    let o = start("signal-KILL");
    o.attached();
    let (ui, _) = o.pids();
    o.kill("KILL", ui);
    assert_eq!(o.restored(), 128 + 9);
}

/// A signal to the whole process group (guardian and client at once, as a
/// job-control shell's `kill %1` or a hang-up sends it) still restores.
#[cfg(unix)]
#[test]
fn signals_to_the_process_group_restore_the_terminal() {
    needs_tools!();
    for (sig, n, s) in [
        ("TERM", 15, rustix::process::Signal::TERM),
        ("HUP", 1, rustix::process::Signal::HUP),
    ] {
        let o = start_as("group", &format!("group-{sig}"));
        o.attached();
        let (_, guardian) = o.pids();
        let pgid = rustix::process::Pid::from_raw(i32::try_from(guardian).expect("pid"))
            .expect("guardian pid");
        // The guardian leads its own group; never the test's group.
        assert_eq!(
            rustix::process::getpgid(Some(pgid)).ok(),
            Some(pgid),
            "the guardian leads a group"
        );
        assert_ne!(Some(pgid), Some(rustix::process::getpgrp()));
        rustix::process::kill_process_group(pgid, s).expect("kill the group");
        assert_eq!(o.restored(), 128 + n, "SIG{sig} to the group");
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

/// `SIGKILL` of the guardian (threat model check 24): nothing of the
/// guardian runs, so the client restores the terminal itself on the
/// parent-death signal it asked for (`PR_SET_PDEATHSIG` → `SIGHUP`, Linux).
/// `sh` sees the guardian's status (137); the script's pause lets the
/// orphaned client restore before `stty -a` runs.
#[cfg(target_os = "linux")]
#[test]
fn sigkill_to_the_guardian_restores_the_terminal() {
    needs_tools!();
    let o = start("guardian-kill");
    o.attached();
    let (_, guardian) = o.pids();
    o.kill("KILL", guardian);
    assert_eq!(o.restored(), 128 + 9);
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
            key: Key::Named(crabitty_vt_core::input::NamedKey::Enter),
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
