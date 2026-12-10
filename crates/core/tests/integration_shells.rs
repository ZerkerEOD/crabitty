//! Shell integration end to end, headless (daily-driver spec sections 7
//! and 21): the scripts as injected by `env::pane_command_with`, a real
//! PTY, the shell, and vt-core recording the marks.
//!
//! Every test runs with a temporary HOME holding its own startup files and
//! a scrubbed environment, so the user's real files are never read. Shells
//! that are not installed are skipped with a visible `SKIP:` line.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_core::LaunchOptions;
use crabitty_core::capture::{MarkNest, MarkRoute};
use crabitty_core::env::{SpawnEnv, pane_command_with};
use crabitty_vt_core::grid::PromptKind;
use crabitty_vt_core::{Event, Terminal};

const TIMEOUT: Duration = Duration::from_secs(20);

fn which(prog: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_string_lossy()
        .split(':')
        .map(|d| PathBuf::from(d).join(prog))
        .find(|p| p.is_file())
}

macro_rules! require {
    ($prog:expr) => {
        match which($prog) {
            Some(p) => p,
            None => {
                eprintln!("SKIP: {} is not installed", $prog);
                return;
            }
        }
    };
}

/// A private scratch directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let i = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("core-shell-integ-{}-{tag}-{i}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join("home")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(p)
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    fn write(&self, rel: &str, text: &str) {
        let p = self.home().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Session {
    writer: crabitty_pty::PtyWriter,
    _control: crabitty_pty::PtyControl,
    rx: Receiver<Vec<u8>>,
    term: Terminal,
    /// The pane's own marks, as the window follows them: once the shell
    /// signed a mark, marks without the secret are entries under the
    /// running command or not followed (`capture::MarkNest`).
    marks: Vec<(PromptKind, Option<i32>)>,
    /// Every mark the engine reported, with whether it was signed and
    /// where the rule sent it; never cleared.
    all: Vec<(PromptKind, Option<i32>, bool, MarkRoute)>,
    nest: MarkNest,
    /// The secret the pane was given (bash, zsh and fish with jobs on).
    secret: Option<String>,
    raw: Vec<u8>,
    /// The job reports as the window would track them
    /// (background-tasks spec 7), with this pane's token.
    jobs: crabitty_core::jobs::PaneJobs,
    /// Reports seen (accepted or not).
    reports: usize,
}

struct Spec<'a> {
    program: &'a Path,
    args: &'a [&'a str],
    login: bool,
    integration: bool,
    /// Extra parent variables (beyond PATH, HOME, USER, LANG, XDG dirs).
    env: &'a [(&'a str, &'a str)],
}

impl Session {
    fn start(scratch: &Scratch, spec: Spec<'_>) -> Self {
        let home = scratch.home();
        let mut base: BTreeMap<String, String> = BTreeMap::new();
        base.insert(
            "PATH".into(),
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
        );
        base.insert("HOME".into(), home.display().to_string());
        base.insert("USER".into(), "tester".into());
        base.insert("LOGNAME".into(), "tester".into());
        base.insert("LANG".into(), "C.UTF-8".into());
        base.insert(
            "XDG_CONFIG_HOME".into(),
            home.join(".config").display().to_string(),
        );
        base.insert(
            "XDG_DATA_HOME".into(),
            home.join(".local/share").display().to_string(),
        );
        for (k, v) in spec.env {
            base.insert((*k).into(), (*v).into());
        }
        let mut config = Config::default();
        config.shell.program = Some(spec.program.display().to_string());
        config.shell.args = spec.args.iter().map(|s| (*s).to_owned()).collect();
        config.shell.login = spec.login;
        config.shell.working_directory = Some(home.display().to_string());
        config.shell_integration.enabled = spec.integration;
        let var = |k: &str| base.get(k).map(OsString::from);
        let pane = pane_command_with(
            &config,
            &LaunchOptions::default(),
            &[],
            &SpawnEnv {
                windows: false,
                var: &var,
                scripts_dir: Some(scratch.0.join("shell-integration")),
            },
        );
        assert!(pane.error.is_none(), "{:?}", pane.error);
        assert_eq!(pane.integrated, spec.integration);
        let jobs = crabitty_core::jobs::PaneJobs::with_token(pane.jobs_token.clone());
        let secret = pane.jobs_token.as_ref().map(|t| t.as_str().to_owned());
        let mut command = pane.command;
        // As a pane does at its spawn: the secret from the command's
        // environment.
        let key = crabitty_core::integration::mark_key(&command.env);
        assert_eq!(
            key.as_deref(),
            secret.as_deref().map(str::as_bytes),
            "the spawn finds the secret it gave"
        );
        command.inherit_env = false;
        let mut env: Vec<(OsString, Option<OsString>)> = base
            .iter()
            .map(|(k, v)| (OsString::from(k), Some(OsString::from(v))))
            .collect();
        env.append(&mut command.env);
        command.env = env;
        let pty = crabitty_pty::spawn(&crabitty_pty::SpawnOptions {
            command,
            size: crabitty_pty::WinSize {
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
        let cfg = crabitty_vt_core::config::Config {
            size: crabitty_vt_core::Size::new(120, 30),
            ..Default::default()
        };
        let mut term = Terminal::new(cfg);
        term.set_mark_key(key.as_deref());
        Self {
            writer: pty.writer,
            _control: pty.control,
            rx,
            term,
            marks: Vec::new(),
            all: Vec::new(),
            nest: MarkNest::default(),
            secret,
            raw: Vec::new(),
            jobs,
            reports: 0,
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
                match e {
                    Event::PromptMark {
                        kind,
                        exit_code,
                        row,
                        signed,
                    } => {
                        let route = self.nest.route(kind, signed, Instant::now());
                        self.all.push((kind, exit_code, signed, route));
                        if route != MarkRoute::Own {
                            continue;
                        }
                        self.marks.push((kind, exit_code));
                        // As the window does: a B mark's position.
                        let at = (kind == PromptKind::CommandStart)
                            .then(|| {
                                let col = self.term.grid().row_by_id(row).and_then(|r| {
                                    r.row()
                                        .prompt_marks()
                                        .iter()
                                        .rev()
                                        .find(|m| m.kind == kind)
                                        .map(|m| m.col)
                                })?;
                                Some((row.0, col))
                            })
                            .flatten();
                        self.jobs.mark(kind, at);
                    }
                    Event::ShellJobs(payload) => {
                        self.reports += 1;
                        let _ = self.jobs.report(&payload);
                    }
                    _ => {}
                }
            }
        }
    }

    fn until(&mut self, what: &str, mut cond: impl FnMut(&Self) -> bool) {
        let end = Instant::now() + TIMEOUT;
        while Instant::now() < end {
            if cond(self) {
                return;
            }
            self.pump(Duration::from_millis(20));
        }
        panic!(
            "timed out waiting for {what}; marks {:?}; output {}",
            self.marks,
            String::from_utf8_lossy(&self.raw).escape_debug()
        );
    }

    fn count(&self, kind: PromptKind) -> usize {
        self.marks.iter().filter(|(k, _)| *k == kind).count()
    }

    fn wait_prompt(&mut self) {
        // The prompt is complete when the last mark is B.
        self.until("a prompt", |s| {
            matches!(s.marks.last(), Some((PromptKind::CommandStart, _)))
        });
        // Let the line editor settle (fish answers queries first).
        self.settle();
    }

    fn settle(&mut self) {
        let end = Instant::now() + Duration::from_millis(150);
        while Instant::now() < end {
            self.pump(Duration::from_millis(10));
        }
    }

    /// Types a command line and waits for the next prompt.
    fn run(&mut self, line: &str) {
        let before = self.count(PromptKind::CommandEnd);
        self.writer
            .write_all(format!("{line}\r").as_bytes())
            .unwrap();
        self.until(&format!("the end of {line:?}"), |s| {
            s.count(PromptKind::CommandEnd) > before
                && matches!(s.marks.last(), Some((PromptKind::CommandStart, _)))
        });
        self.settle();
    }

    /// Types a line without waiting for marks (integration off).
    fn type_line(&mut self, line: &str) {
        self.writer
            .write_all(format!("{line}\r").as_bytes())
            .unwrap();
    }

    fn output_contains(&self, needle: &str) -> bool {
        String::from_utf8_lossy(&self.raw).contains(needle)
    }

    fn wait_output(&mut self, needle: &str) {
        self.until(&format!("output {needle:?}"), |s| s.output_contains(needle));
    }

    fn cwd(&self) -> Option<String> {
        self.term.working_directory().map(|w| w.path.clone())
    }

    /// What the window checks before typing `fg`/`bg` (spec 7.2).
    fn typing(&self, number: Option<u16>, background: bool) -> Result<u16, &'static str> {
        let c = self.term.cursor();
        self.jobs.check_typing(
            number,
            background,
            crabitty_core::jobs::TypingFacts {
                cursor: (self.term.grid().active_row_id(c.row).0, c.col),
                alternate_screen: self.term.active_screen() != crabitty_vt_core::Screen::Primary,
                exited: false,
            },
        )
    }

    fn table(&self) -> Vec<(u16, crabitty_core::jobs::JobState, String)> {
        self.jobs
            .table
            .iter()
            .map(|j| (j.number, j.state, j.command.clone()))
            .collect()
    }

    /// Waits until the last accepted report satisfies `cond`.
    fn wait_jobs(&mut self, what: &str, cond: impl Fn(&Self) -> bool) {
        self.until(what, |s| s.jobs.fresh && cond(s));
    }
}

/// The job table end to end with a real shell (background-tasks spec 7):
/// a background job, a job stopped with Ctrl+Z, a finished job, a forged
/// report, and `fg` typed only at an empty prompt. `text` maps the command
/// to what the shell reports for it.
fn check_jobs(s: &mut Session, running_text: &str, stopped_text: &str) {
    use crabitty_core::jobs::JobState::{Running, Stopped};
    s.wait_prompt();
    assert!(s.jobs.token.is_some(), "a token was handed out");
    assert!(s.reports > 0, "the first prompt reports");
    assert!(s.jobs.table.is_empty());
    assert_eq!(s.jobs.refused, 0);
    // A background job.
    s.run("sleep 100 &");
    s.wait_jobs("a running job", |s| s.table().len() == 1);
    assert_eq!(s.table(), [(1, Running, running_text.to_owned())]);
    // A foreground job stopped with Ctrl+Z.
    s.writer.write_all(b"sleep 101\r").unwrap();
    s.until("sleep 101 runs", |s| {
        matches!(s.marks.last(), Some((PromptKind::OutputStart, _)))
    });
    // While it runs, nothing may be typed.
    assert_eq!(
        s.typing(Some(1), false),
        Err("the shell is not at a prompt")
    );
    s.settle();
    s.writer.write_all(b"\x1a").unwrap();
    s.wait_jobs("a stopped job", |s| s.table().len() == 2);
    s.wait_prompt();
    assert_eq!(
        s.table(),
        [
            (1, Running, running_text.to_owned()),
            (2, Stopped, stopped_text.to_owned())
        ]
    );
    // A forged report (wrong token) printed by a program is refused whole.
    // (The pause keeps it out of the read that carries the shell's own
    // report: vt-core keeps only the latest report per drain, which would
    // drop the forged one before it is even refused.)
    let refused = s.jobs.refused;
    s.run("printf '\\033]6133;jobs;ffffffffffffffffffffffffffffffff;7:s:evil\\007'; sleep 0.3");
    assert!(s.jobs.refused > refused, "the forged report was refused");
    assert!(s.table().iter().all(|j| j.0 != 7));
    // At an empty prompt `fg`/`bg` may be typed; with typed text not.
    assert_eq!(s.typing(Some(2), true), Ok(2));
    assert_eq!(s.typing(Some(1), true), Err("that job is already running"));
    assert_eq!(s.typing(Some(3), false), Err("no such job"));
    s.writer.write_all(b"x").unwrap();
    s.settle();
    assert_eq!(
        s.typing(Some(2), false),
        Err("the command line is not empty")
    );
    s.writer.write_all(b"\x7f").unwrap();
    s.settle();
    assert_eq!(s.typing(Some(2), false), Ok(2));
    // Typing `fg %2` resumes the stopped job in the foreground.
    let n = s.typing(Some(2), false).unwrap();
    s.writer
        .write_all(&crabitty_core::jobs::command_bytes(n, false))
        .unwrap();
    s.jobs.used();
    assert_eq!(
        s.typing(Some(1), false),
        Err("the job list is out of date: wait for the next prompt")
    );
    s.until("fg ran", |s| {
        matches!(s.marks.last(), Some((PromptKind::OutputStart, _)))
    });
    s.settle();
    s.writer.write_all(b"\x03").unwrap();
    s.wait_jobs("job 2 gone", |s| s.table().len() == 1);
    s.wait_prompt();
    // A finished background job disappears from a later report: bash
    // reaps a job killed by the last command only after that prompt's
    // PROMPT_COMMAND, so it is gone from the prompt after.
    s.run("kill %1");
    s.run("true");
    s.wait_jobs("no jobs", |s| s.table().is_empty());
    assert_eq!(
        s.jobs.refused,
        refused + 1,
        "only the forged report was refused"
    );
}

/// The marks with prompt redraws (an A..B repeated without a command in
/// between) collapsed, so the order check is about commands.
fn normalised(marks: &[(PromptKind, Option<i32>)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (k, code) in marks {
        let s = match k {
            PromptKind::PromptStart => "A".to_owned(),
            PromptKind::CommandStart => "B".to_owned(),
            PromptKind::OutputStart => "C".to_owned(),
            PromptKind::CommandEnd => match code {
                Some(c) => format!("D{c}"),
                None => "D".to_owned(),
            },
        };
        if s == "A" && out.len() >= 2 && out[out.len() - 2] == "A" && out[out.len() - 1] == "B" {
            out.truncate(out.len() - 2);
        }
        out.push(s);
    }
    out
}

/// The behaviour every integrated shell must show.
/// Starts at a prompt.
fn check_marks_status_and_cwd(s: &mut Session, scratch: &Scratch) {
    s.run("true");
    s.run("false");
    assert_eq!(
        normalised(&s.marks),
        ["C", "D0", "A", "B", "C", "D1", "A", "B"],
        "raw marks {:?}",
        s.marks
    );
    // The directory follows `cd`, percent-encoded on the wire and decoded
    // by vt-core (a space and a non-ASCII letter).
    let dir = scratch.home().join("a b é");
    std::fs::create_dir_all(&dir).unwrap();
    s.run("cd 'a b é'");
    let want = dir.display().to_string();
    s.until("the OSC 7 directory", |s| s.cwd().as_deref() == Some(&want));
    assert!(
        s.output_contains("%20b%20%C3%A9"),
        "the path is percent-encoded"
    );
}

/// No private variable and no trace of our directory reaches programs
/// started from the shell.
fn check_private_variables(s: &mut Session) {
    s.run(&format!(
        "env | grep -c -e '^{}_' -e shell-integration > count.txt; echo done",
        crabitty_brand::ENV_PREFIX
    ));
    let count = std::fs::read_to_string(find_count(s)).unwrap_or_default();
    assert_eq!(count.trim(), "0", "private variables leaked");
}

fn find_count(s: &Session) -> PathBuf {
    PathBuf::from(s.cwd().expect("a reported directory")).join("count.txt")
}

/// Broken, this shows the shell's marks without the pane's secret (the
/// terminal could not tell them from a program's, and a remote shell's own
/// marks would end the local command again), or the secret reaching a
/// program started from the shell, which could then forge them. With
/// `export_prompt` the prompt is exported first: it must name the secret,
/// never hold it.
fn check_secret(s: &mut Session, export_prompt: bool) {
    let secret = s.secret.clone().expect("a secret: jobs are on by default");
    let start = s.all.len();
    s.run("true");
    let own: Vec<_> = s.all[start..]
        .iter()
        .filter(|m| m.3 == MarkRoute::Own)
        .collect();
    assert!(!own.is_empty());
    assert!(
        own.iter().all(|m| m.2),
        "every mark of the shell is signed: {:?}",
        &s.all[start..]
    );
    assert!(s.output_contains(&format!(";k={secret}")));
    if export_prompt {
        s.run("export PS1");
    }
    s.run(&format!("env | grep -c -e {secret} > count.txt; echo done"));
    let count = std::fs::read_to_string(find_count(s)).unwrap_or_default();
    assert_eq!(count.trim(), "0", "the secret reached a program");
}

/// Broken, this shows marks a program prints while a command of the shell
/// runs ending that command (the fault: `ssh` to a host that marks by
/// itself), or not being entries under it.
fn check_entries(s: &mut Session) {
    let (start, own) = (s.all.len(), s.marks.len());
    s.run(r"printf '\033]133;A\007h$ \033]133;B\007\033]133;C\007x\033]133;D;5\007\n'");
    assert_eq!(normalised(&s.marks[own..]), ["C", "D0", "A", "B"]);
    let inner: Vec<(PromptKind, Option<i32>)> = s.all[start..]
        .iter()
        .filter(|m| !m.2)
        .map(|m| {
            assert_eq!(m.3, MarkRoute::Inner, "{:?}", s.all);
            (m.0, m.1)
        })
        .collect();
    assert_eq!(
        normalised(&inner),
        ["A", "B", "C", "D5"],
        "{:?}",
        &s.all[start..]
    );
}

// ---------------------------------------------------------------- bash

#[test]
fn bash_marks_status_cwd_and_rc_files() {
    let bash = require!("bash");
    let scratch = Scratch::new("bash");
    scratch.write(".bashrc", "export MARK_RC=bashrc\n");
    scratch.write(".bash_profile", "export MARK_RC=profile\n");
    let mut s = Session::start(
        &scratch,
        Spec {
            program: &bash,
            args: &[],
            login: false,
            integration: true,
            env: &[],
        },
    );
    s.wait_prompt();
    s.run("echo X${MARK_RC}Y");
    assert!(s.output_contains("XbashrcY"), "~/.bashrc was read");
    s.marks.clear();
    check_marks_status_and_cwd(&mut s, &scratch);
    check_private_variables(&mut s);
    check_secret(&mut s, true);
    check_entries(&mut s);
}

#[test]
fn bash_reports_its_jobs() {
    let bash = require!("bash");
    let scratch = Scratch::new("bash-jobs");
    let mut s = Session::start(
        &scratch,
        Spec {
            program: &bash,
            args: &[],
            login: false,
            integration: true,
            env: &[],
        },
    );
    check_jobs(&mut s, "sleep 100 &", "sleep 101");
}

#[test]
fn zsh_reports_its_jobs() {
    let zsh = require!("zsh");
    let scratch = Scratch::new("zsh-jobs");
    scratch.write(".zshrc", "PS1='z> '\n");
    let mut s = zsh_session(&scratch, &zsh, &[]);
    check_jobs(&mut s, "sleep 100", "sleep 101");
}

#[test]
fn fish_reports_its_jobs() {
    let fish = require!("fish");
    let scratch = Scratch::new("fish-jobs");
    let mut s = Session::start(
        &scratch,
        Spec {
            program: &fish,
            args: &[],
            login: false,
            integration: true,
            env: &[],
        },
    );
    check_jobs(&mut s, "sleep 100 &", "sleep 101");
}

/// Without `jobs.enabled` no token is handed out and no report is sent.
#[test]
fn jobs_disabled_hands_out_no_token() {
    let bash = require!("bash");
    let mut config = Config::default();
    config.shell.program = Some(bash.display().to_string());
    config.jobs.enabled = false;
    let var = |k: &str| std::env::var_os(k);
    let scratch = Scratch::new("bash-nojobs");
    let pane = pane_command_with(
        &config,
        &LaunchOptions::default(),
        &[],
        &SpawnEnv {
            windows: false,
            var: &var,
            scripts_dir: Some(scratch.0.join("shell-integration")),
        },
    );
    assert!(pane.integrated);
    assert!(pane.jobs_token.is_none());
    let name = crabitty_core::integration::jobs_token_variable();
    assert!(!pane.command.env.iter().any(|(k, _)| *k == *name));
    config.jobs.enabled = true;
    let pane = pane_command_with(
        &config,
        &LaunchOptions::default(),
        &[],
        &SpawnEnv {
            windows: false,
            var: &var,
            scripts_dir: Some(scratch.0.join("shell-integration")),
        },
    );
    let token = pane.jobs_token.expect("a token");
    assert!(pane.command.env.iter().any(|(k, v)| *k == *name
        && v.as_deref() == Some(std::ffi::OsStr::new(token.as_str()))));
}

#[test]
fn bash_login_reads_the_login_files() {
    let bash = require!("bash");
    let scratch = Scratch::new("bash-login");
    scratch.write(".bashrc", "export MARK_RC=bashrc\n");
    scratch.write(".bash_profile", "export MARK_RC=profile\n");
    scratch.write(".profile", "export MARK_RC=dotprofile\n");
    for (login, args) in [(true, &[][..]), (false, &["-l"][..])] {
        let mut s = Session::start(
            &scratch,
            Spec {
                program: &bash,
                args,
                login,
                integration: true,
                env: &[],
            },
        );
        s.wait_prompt();
        s.run("echo X${MARK_RC}Y");
        assert!(s.output_contains("XprofileY"), "~/.bash_profile was read");
        s.marks.clear();
        s.run("true");
        assert_eq!(normalised(&s.marks), ["C", "D0", "A", "B"]);
        check_private_variables(&mut s);
    }
}

#[test]
fn bash_keeps_the_users_prompt_command() {
    let bash = require!("bash");
    let scratch = Scratch::new("bash-pc");
    // Both forms: a string, and (bash 5.1+) an array.
    scratch.write(".bashrc", "PROMPT_COMMAND='echo -n P1:$?:'\nPS1='mine> '\n");
    let mut s = Session::start(
        &scratch,
        Spec {
            program: &bash,
            args: &[],
            login: false,
            integration: true,
            env: &[],
        },
    );
    s.wait_prompt();
    s.run("false");
    assert!(
        s.output_contains("P1:1:"),
        "the user's PROMPT_COMMAND sees $?"
    );
    assert!(s.output_contains("mine> "), "the user's PS1 is kept");
    assert_eq!(s.marks.last().map(|m| m.0), Some(PromptKind::CommandStart));
}

/// A DEBUG trap of the user's own stays theirs: bash before 4.4 writes the
/// output mark from a DEBUG trap, but never in place of one that is set.
/// (On bash 4.4 and later the mark comes from PS0 and no trap is set.)
#[test]
fn bash_keeps_the_users_debug_trap() {
    let bash = require!("bash");
    let scratch = Scratch::new("bash-trap");
    scratch.write(".bashrc", "trap 'MYTRAP=hit' DEBUG\n");
    let mut s = Session::start(
        &scratch,
        Spec {
            program: &bash,
            args: &[],
            login: false,
            integration: true,
            env: &[],
        },
    );
    s.wait_prompt();
    s.run("unset MYTRAP; echo X${MYTRAP}Y");
    assert!(s.output_contains("XhitY"), "the user's trap still runs");
    s.run("trap -p DEBUG");
    assert!(s.output_contains("MYTRAP=hit"), "and is the one set");
}

#[test]
fn bash_without_integration_injects_nothing() {
    let bash = require!("bash");
    let scratch = Scratch::new("bash-off");
    scratch.write(".bashrc", "PS1='plain> '\n");
    let mut s = Session::start(
        &scratch,
        Spec {
            program: &bash,
            args: &[],
            login: false,
            integration: false,
            env: &[],
        },
    );
    s.wait_output("plain> ");
    s.type_line(&format!(
        "echo X${{{}_BASH_LOGIN-none}}Y",
        crabitty_brand::ENV_PREFIX
    ));
    s.wait_output("XnoneY");
    s.settle();
    assert!(s.marks.is_empty(), "no marks: {:?}", s.marks);
    assert!(s.cwd().is_none());
}

// ---------------------------------------------------------------- zsh

fn zsh_session(scratch: &Scratch, zsh: &Path, env: &[(&str, &str)]) -> Session {
    Session::start(
        scratch,
        Spec {
            program: zsh,
            args: &[],
            login: false,
            integration: true,
            env,
        },
    )
}

#[test]
fn zsh_marks_status_cwd_and_rc_files() {
    let zsh = require!("zsh");
    let scratch = Scratch::new("zsh");
    scratch.write(".zshenv", "export MARK_ENV=zshenv\n");
    scratch.write(".zshrc", "export MARK_RC=zshrc\nPS1='z> '\n");
    let mut s = zsh_session(&scratch, &zsh, &[]);
    s.wait_prompt();
    s.run("echo X${MARK_ENV}-${MARK_RC}-${ZDOTDIR-unset}Y");
    assert!(
        s.output_contains("Xzshenv-zshrc-unsetY"),
        "~/.zshenv and ~/.zshrc read, ZDOTDIR unset again"
    );
    s.marks.clear();
    check_marks_status_and_cwd(&mut s, &scratch);
    check_private_variables(&mut s);
    check_secret(&mut s, false);
    check_entries(&mut s);
}

#[test]
fn zsh_respects_a_user_zdotdir() {
    let zsh = require!("zsh");
    let scratch = Scratch::new("zsh-zdotdir");
    let zdot = scratch.home().join("zdot");
    scratch.write("zdot/.zshenv", "export MARK_ENV=zdotenv\n");
    scratch.write("zdot/.zshrc", "export MARK_RC=zdotrc\n");
    scratch.write(".zshrc", "export MARK_RC=wrong\n");
    let zdot_s = zdot.display().to_string();
    let mut s = zsh_session(&scratch, &zsh, &[("ZDOTDIR", &zdot_s)]);
    s.wait_prompt();
    s.run("echo X${MARK_ENV}-${MARK_RC}Y; echo Z${ZDOTDIR}Z");
    assert!(
        s.output_contains("Xzdotenv-zdotrcY"),
        "files from the user's ZDOTDIR"
    );
    assert!(
        s.output_contains(&format!("Z{zdot_s}Z")),
        "ZDOTDIR restored"
    );
    s.marks.clear();
    s.run("false");
    assert_eq!(normalised(&s.marks), ["C", "D1", "A", "B"]);
    check_private_variables(&mut s);
}

#[test]
fn zsh_login_and_prompt_themes() {
    let zsh = require!("zsh");
    let scratch = Scratch::new("zsh-login");
    scratch.write(".zprofile", "export MARK_P=zprofile\n");
    // A theme that rebuilds PS1 in its own precmd hook, added after ours.
    scratch.write(
        ".zshrc",
        "autoload -Uz add-zsh-hook\ntheme() { PS1=\"t$?> \" }\nadd-zsh-hook precmd theme\n",
    );
    let mut s = Session::start(
        &scratch,
        Spec {
            program: &zsh,
            args: &[],
            login: true,
            integration: true,
            env: &[],
        },
    );
    // The first prompt has no marks: the theme's hook was added after ours
    // and zsh runs the hooks of the array as it was when the first one
    // started; ours is moved to the end for every later prompt.
    s.wait_output("t0> ");
    s.settle();
    s.run("echo X${MARK_P}Y");
    assert!(s.output_contains("XzprofileY"));
    s.marks.clear();
    s.run("false");
    assert_eq!(normalised(&s.marks), ["C", "D1", "A", "B"]);
    assert!(s.output_contains("t1> "), "the theme saw the status");
}

#[test]
fn zsh_without_integration_injects_nothing() {
    let zsh = require!("zsh");
    let scratch = Scratch::new("zsh-off");
    scratch.write(".zshrc", "PS1='plain> '\n");
    let mut s = Session::start(
        &scratch,
        Spec {
            program: &zsh,
            args: &[],
            login: false,
            integration: false,
            env: &[],
        },
    );
    s.wait_output("plain> ");
    s.type_line("echo X${ZDOTDIR-none}Y");
    s.wait_output("XnoneY");
    s.settle();
    assert!(s.marks.is_empty(), "no marks: {:?}", s.marks);
}

// ---------------------------------------------------------------- fish

fn fish_session(scratch: &Scratch, fish: &Path, args: &[&str], env: &[(&str, &str)]) -> Session {
    Session::start(
        scratch,
        Spec {
            program: fish,
            args,
            login: false,
            integration: true,
            env,
        },
    )
}

#[test]
fn fish_marks_status_cwd_and_config() {
    let fish = require!("fish");
    for args in [&[][..], &["--features", "no-mark-prompt"][..]] {
        let scratch = Scratch::new("fish");
        scratch.write(".config/fish/config.fish", "set -gx MARK_RC fishrc\n");
        let mut s = fish_session(&scratch, &fish, args, &[]);
        s.wait_prompt();
        s.run("echo X{$MARK_RC}Y");
        // XDG_DATA_DIRS itself may be changed by the system's own vendor
        // snippets (flatpak); ours must be gone, which the private variable
        // check below covers.
        assert!(s.output_contains("XfishrcY"), "config.fish read ({args:?})");
        s.marks.clear();
        check_marks_status_and_cwd(&mut s, &scratch);
        check_private_variables(&mut s);
        // fish 4 writes marks of its own beside the signed ones: those
        // are not followed, so the shell's own marks are as above.
        check_secret(&mut s, false);
    }
}

#[test]
fn fish_restores_xdg_data_dirs() {
    let fish = require!("fish");
    let scratch = Scratch::new("fish-xdg");
    let mut s = fish_session(&scratch, &fish, &[], &[("XDG_DATA_DIRS", "/usr/share")]);
    s.wait_prompt();
    s.run("echo X$XDG_DATA_DIRS-Y");
    assert!(s.output_contains("X/usr/share-Y"));
}

// ---------------------------------------------------------------- nushell

#[test]
fn nushell_marks_and_cwd() {
    let nu = require!("nu");
    let scratch = Scratch::new("nu");
    let mut s = Session::start(
        &scratch,
        Spec {
            program: &nu,
            args: &[],
            login: false,
            integration: true,
            env: &[],
        },
    );
    s.wait_prompt();
    s.marks.clear();
    s.run("true");
    let n = normalised(&s.marks);
    assert!(
        n.contains(&"C".to_owned()) && n.contains(&"D0".to_owned()),
        "{n:?}"
    );
    s.run("cd /");
    s.until("the OSC 7 directory", |s| s.cwd().as_deref() == Some("/"));
}

// ---------------------------------------------------------------- script hygiene

/// Runs a checker on a rendered script; skips when the tool is missing.
fn check_script(tool: &str, args: &[&str], text: &str, ext: &str) {
    let Some(path) = which(tool) else {
        eprintln!("SKIP: {tool} is not installed");
        return;
    };
    let scratch = Scratch::new(tool);
    let file = scratch.0.join(format!("script.{ext}"));
    std::fs::write(&file, text).unwrap();
    let out = std::process::Command::new(path)
        .args(args)
        .arg(&file)
        .env("HOME", scratch.home())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{tool} {args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn rendered(prefix: &str) -> String {
    crabitty_core::integration::script_files()
        .into_iter()
        .find(|(p, _)| p.starts_with(prefix))
        .unwrap()
        .1
}

#[test]
fn scripts_pass_their_shells_syntax_checks() {
    check_script("bash", &["-n"], &rendered("bash/"), "bash");
    check_script(
        "shellcheck",
        &["--shell=bash", "--severity=style"],
        &rendered("bash/"),
        "bash",
    );
    check_script("zsh", &["-n"], &rendered("zsh/"), "zsh");
    check_script("fish", &["--no-execute"], &rendered("fish/"), "fish");
    check_script(
        "nu",
        &["--ide-check", "100"],
        &crabitty_core::integration::nushell_script(),
        "nu",
    );
    // PowerShell: the parser, without running the script.
    let ps = crabitty_core::integration::powershell_script();
    {
        let shell = "pwsh";
        if let Some(p) = which(shell) {
            let scratch = Scratch::new("pwsh");
            let file = scratch.0.join("script.ps1");
            std::fs::write(&file, &ps).unwrap();
            let check = format!(
                "$e = $null; [void][System.Management.Automation.Language.Parser]::ParseFile('{}', [ref]$null, [ref]$e); if ($e.Count) {{ $e | Out-String | Write-Error; exit 1 }}",
                file.display()
            );
            let out = std::process::Command::new(p)
                .args(["-NoProfile", "-NonInteractive", "-Command", &check])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        } else {
            eprintln!("SKIP: {shell} is not installed");
        }
    }
}
