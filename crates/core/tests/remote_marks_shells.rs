//! The remote command word (`remote_marks::posix_command`) with real
//! shells, as sshd runs it: `$SHELL -c '<word>'` on a pseudoterminal,
//! with `SHELL` set to that shell. One command is typed, then `exit`.
//!
//! Each run has a throwaway HOME holding its own startup files (each
//! appends a word to `~/trace`), its own TMPDIR and runtime folder, the
//! XDG folders inside that HOME, no ZDOTDIR, and an environment built from
//! nothing, so the real home is never read or written. Every shell's run
//! is compared with a plain login of the same shell (`<shell> -l`) in a
//! second throwaway HOME. Shells that are not installed are skipped with a
//! visible `SKIP:` line.

#![cfg(unix)]

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use crabitty_core::remote_marks::posix_command;
use crabitty_vt_core::grid::PromptKind;
use crabitty_vt_core::{Event, Terminal};

const TIMEOUT: Duration = Duration::from_secs(25);

/// What the test types: an output to look for, the folder of every child
/// process's environment and terminal written outside HOME, and a failing
/// status at the end. The same text works in sh, bash, zsh and fish.
fn typed_line(out: &Path) -> String {
    let o = out.display();
    format!("echo one\"\"two; env > '{o}/env'; tty > '{o}/tty'; false")
}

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

/// The major version of a bash (`bash --version`, first line).
fn bash_major(bash: &Path) -> Option<u32> {
    let out = std::process::Command::new(bash)
        .arg("--version")
        .env_clear()
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let rest = text.split("version ").nth(1)?;
    rest.split('.').next()?.parse().ok()
}

/// A private scratch folder, removed on drop: `home`, `tmp`, `runtime`,
/// `out` and `bin`.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let i = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "core-remote-marks-{}-{tag}-{i}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        for sub in ["home", "tmp", "runtime", "out", "bin"] {
            std::fs::create_dir_all(p.join(sub)).unwrap();
        }
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(p.join("runtime"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        Self(p)
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    fn tmp(&self) -> PathBuf {
        self.0.join("tmp")
    }

    fn out(&self) -> PathBuf {
        self.0.join("out")
    }

    fn bin(&self) -> PathBuf {
        self.0.join("bin")
    }

    fn write(&self, rel: &str, text: &str) {
        let p = self.home().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn read_home(&self, rel: &str) -> String {
        std::fs::read_to_string(self.home().join(rel)).unwrap_or_default()
    }

    fn trace(&self) -> Vec<String> {
        self.read_home("trace")
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    /// Every path under HOME, relative, folders included.
    fn home_entries(&self) -> BTreeSet<String> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for e in entries.flatten() {
                let p = e.path();
                out.insert(p.strip_prefix(root).unwrap().display().to_string());
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    walk(root, &p, out);
                }
            }
        }
        let mut out = BTreeSet::new();
        walk(&self.home(), &self.home(), &mut out);
        out
    }

    /// The names of the variables a child process saw.
    fn env_names(&self) -> BTreeSet<String> {
        std::fs::read_to_string(self.out().join("env"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('=').map(|(k, _)| k.to_owned()))
            .collect()
    }

    fn tty(&self) -> String {
        std::fs::read_to_string(self.out().join("tty")).unwrap_or_default()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One shell on a pseudoterminal, its output read into vt-core.
struct Run {
    writer: crabitty_pty::PtyWriter,
    _control: crabitty_pty::PtyControl,
    child: crabitty_pty::Child,
    rx: Receiver<Vec<u8>>,
    term: Terminal,
    marks: Vec<(PromptKind, Option<i32>)>,
    raw: Vec<u8>,
    closed: bool,
}

impl Run {
    /// Starts `program args…` with `SHELL` set to `shell`.
    fn start(scratch: &Scratch, shell: &Path, program: &Path, args: &[&str]) -> Self {
        let home = scratch.home();
        let set = |k: &str, v: &Path| (OsString::from(k), Some(v.as_os_str().to_owned()));
        let text = |k: &str, v: &str| (OsString::from(k), Some(OsString::from(v)));
        let env = vec![
            text(
                "PATH",
                &std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
            ),
            set("HOME", &home),
            set("SHELL", shell),
            set("TMPDIR", &scratch.tmp()),
            set("XDG_RUNTIME_DIR", &scratch.0.join("runtime")),
            set("XDG_CONFIG_HOME", &home.join(".config")),
            set("XDG_DATA_HOME", &home.join(".local/share")),
            set("XDG_STATE_HOME", &home.join(".local/state")),
            set("XDG_CACHE_HOME", &home.join(".cache")),
            text("TERM", "xterm-256color"),
            text("USER", "tester"),
            text("LOGNAME", "tester"),
            text("LANG", "C.UTF-8"),
        ];
        let command = crabitty_pty::Command {
            program: program.as_os_str().to_owned(),
            args: args.iter().map(OsString::from).collect(),
            login: false,
            cwd: Some(home),
            inherit_env: false,
            env,
        };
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
        Self {
            writer: pty.writer,
            _control: pty.control,
            child: pty.child,
            rx,
            term: Terminal::new(cfg),
            marks: Vec::new(),
            raw: Vec::new(),
            closed: false,
        }
    }

    /// The word as sshd runs it: `$SHELL -c '<word>'`.
    fn marked(scratch: &Scratch, shell: &Path) -> Self {
        Self::start(scratch, shell, shell, &["-c", posix_command()])
    }

    /// A plain login of the same shell.
    fn plain(scratch: &Scratch, shell: &Path) -> Self {
        Self::start(scratch, shell, shell, &["-l"])
    }

    fn pump(&mut self, wait: Duration) {
        match self.rx.recv_timeout(wait) {
            Ok(bytes) => {
                self.term.advance(&bytes);
                self.raw.extend_from_slice(&bytes);
                // Answers to the shell's queries (fish asks and waits).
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
            Err(RecvTimeoutError::Disconnected) => self.closed = true,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }

    fn until(&mut self, what: &str, mut cond: impl FnMut(&Self) -> bool) {
        let end = Instant::now() + TIMEOUT;
        while Instant::now() < end {
            if cond(self) {
                return;
            }
            if self.closed {
                break;
            }
            self.pump(Duration::from_millis(20));
        }
        panic!(
            "timed out waiting for {what}; marks {:?}; output {}",
            self.marks,
            String::from_utf8_lossy(&self.raw).escape_debug()
        );
    }

    fn settle(&mut self) {
        let end = Instant::now() + Duration::from_millis(300);
        while Instant::now() < end && !self.closed {
            self.pump(Duration::from_millis(10));
        }
    }

    fn output(&self) -> String {
        String::from_utf8_lossy(&self.raw).into_owned()
    }

    fn prompts(&self) -> usize {
        self.output().matches("PROMPT> ").count()
    }

    /// Waits for the prompt: for a marked shell, a B mark; else the text.
    fn wait_prompt(&mut self, marked: bool) {
        if marked {
            self.until("a marked prompt", |s| {
                matches!(s.marks.last(), Some((PromptKind::CommandStart, _)))
            });
        } else {
            self.until("a prompt", |s| s.prompts() >= 1);
        }
        self.settle();
    }

    /// Types the line, waits for the command's output and the next prompt,
    /// and returns the marks that came meanwhile.
    fn type_command(&mut self, scratch: &Scratch, marked: bool) -> Vec<(PromptKind, Option<i32>)> {
        let from = self.marks.len();
        let prompts = self.prompts();
        self.writer
            .write_all(format!("{}\r", typed_line(&scratch.out())).as_bytes())
            .unwrap();
        let tty = scratch.out().join("tty");
        self.until("the command's output", |s| {
            s.output().contains("onetwo") && tty.exists()
        });
        if marked {
            self.until("the end mark and the next prompt", |s| {
                s.marks[from..]
                    .iter()
                    .any(|m| m.0 == PromptKind::CommandEnd)
                    && matches!(s.marks.last(), Some((PromptKind::CommandStart, _)))
            });
        } else {
            self.until("the next prompt", |s| s.prompts() > prompts);
        }
        self.settle();
        self.marks[from..].to_vec()
    }

    /// Types `exit` and waits until every process on the terminal is gone
    /// (the terminal's other end closes only then).
    fn exit(mut self) {
        self.writer.write_all(b"exit\r").unwrap();
        self.until("the terminal to close", |s| s.closed);
        self.child.wait().expect("wait");
    }
}

/// The marks of one command, as letters: C, D with its status, A, B.
fn letters(marks: &[(PromptKind, Option<i32>)]) -> Vec<String> {
    marks
        .iter()
        .map(|(k, code)| match k {
            PromptKind::PromptStart => "A".to_owned(),
            PromptKind::CommandStart => "B".to_owned(),
            PromptKind::OutputStart => "C".to_owned(),
            PromptKind::CommandEnd => match code {
                Some(c) => format!("D{c}"),
                None => "D".to_owned(),
            },
        })
        .collect()
}

/// What a plain login of the shell did: new entries in HOME, the trace,
/// and the variables a child process saw.
struct Baseline {
    new_entries: BTreeSet<String>,
    trace: Vec<String>,
    env: BTreeSet<String>,
}

fn baseline(tag: &str, shell: &Path, setup: impl Fn(&Scratch)) -> Baseline {
    let scratch = Scratch::new(tag);
    setup(&scratch);
    let before = scratch.home_entries();
    let mut run = Run::plain(&scratch, shell);
    run.wait_prompt(false);
    run.type_command(&scratch, false);
    run.exit();
    let after = scratch.home_entries();
    Baseline {
        new_entries: after.difference(&before).cloned().collect(),
        trace: scratch.trace(),
        env: scratch.env_names(),
    }
}

/// What every marked run must show, whatever the shell.
struct Checked {
    trace: Vec<String>,
    history: String,
}

/// Runs the word in `shell` and checks the marks, the new files, TMPDIR,
/// the child's variables and the terminal; returns the trace and the
/// history file's text for the shell's own checks.
fn check_marked(
    tag: &str,
    shell: &Path,
    history: &str,
    setup: impl Fn(&Scratch),
    base: &Baseline,
) -> Checked {
    let scratch = Scratch::new(tag);
    setup(&scratch);
    let before = scratch.home_entries();
    let mut run = Run::marked(&scratch, shell);
    run.wait_prompt(true);
    let first = letters(&run.marks);
    assert!(
        first.iter().all(|m| m == "A" || m == "B"),
        "{tag}: no command mark before the first command: {first:?}"
    );
    assert!(
        first.contains(&"A".to_owned()),
        "{tag}: the prompt is marked"
    );
    let marks = letters(&run.type_command(&scratch, true));
    // C and D exactly once, around the command, with its status; then the
    // next prompt's A and B (a prompt drawn again repeats only A and B).
    assert_eq!(
        marks.iter().filter(|m| *m == "C").count(),
        1,
        "{tag}: one C: {marks:?}"
    );
    assert_eq!(
        marks.iter().filter(|m| m.starts_with('D')).count(),
        1,
        "{tag}: one D: {marks:?}"
    );
    assert!(marks.len() >= 4, "{tag}: {marks:?}");
    assert_eq!(marks[..4], ["C", "D1", "A", "B"], "{tag}: {marks:?}");
    assert!(
        marks[4..].chunks(2).all(|p| p == ["A", "B"]),
        "{tag}: {marks:?}"
    );
    // The folder report arrived (compared without links: on macOS the
    // temporary folder is reached through one).
    let reported = run
        .term
        .working_directory()
        .map(|w| std::fs::canonicalize(&w.path).ok());
    assert_eq!(
        reported,
        Some(std::fs::canonicalize(scratch.home()).ok()),
        "{tag}: OSC 7"
    );
    run.exit();
    // The terminal was the shell's standard input again.
    let tty = scratch.tty();
    assert!(tty.starts_with("/dev/"), "{tag}: tty printed {tty:?}");
    // A child process saw no variable a plain login does not give it.
    let env = scratch.env_names();
    assert!(!env.is_empty(), "{tag}: the environment was written");
    let extra: Vec<&String> = env
        .iter()
        .filter(|n| !base.env.contains(*n) && !matches!(n.as_str(), "_" | "OLDPWD"))
        .collect();
    assert!(extra.is_empty(), "{tag}: variables {extra:?}");
    assert!(!env.iter().any(|n| n.starts_with("__")), "{tag}: {env:?}");
    // Nothing written but what a plain login writes, and the history file.
    let after = scratch.home_entries();
    let new: BTreeSet<String> = after.difference(&before).cloned().collect();
    assert!(new.contains(history), "{tag}: no history file in {new:?}");
    let unexpected: Vec<&String> = new.difference(&base.new_entries).collect();
    assert!(unexpected.is_empty(), "{tag}: new files {unexpected:?}");
    let tmp: Vec<_> = std::fs::read_dir(scratch.tmp()).unwrap().collect();
    assert!(tmp.is_empty(), "{tag}: TMPDIR holds {tmp:?}");
    let history = scratch.read_home(history);
    assert!(
        history.contains("echo one\"\"two"),
        "{tag}: the typed command is in the history: {history:?}"
    );
    assert!(!history.contains("__mark"), "{tag}: {history:?}");
    assert!(!history.contains("/bin/sh -c"), "{tag}: {history:?}");
    Checked {
        trace: scratch.trace(),
        history,
    }
}

// ---------------------------------------------------------------- bash

fn bash_files(s: &Scratch) {
    s.write(
        ".bash_profile",
        "echo bash_profile >> ~/trace\n. ~/.bashrc\n",
    );
    s.write(".bashrc", "echo bashrc >> ~/trace\nPS1='PROMPT> '\n");
    s.write(".bash_login", "echo bash_login >> ~/trace\n");
    s.write(".profile", "echo profile >> ~/trace\n");
    s.write(".bash_logout", "echo logout >> ~/trace\n");
}

#[test]
fn bash_gets_the_marks_and_its_login_files() {
    // Broken, this shows bash without marks or with doubled ones, the
    // login files not read (or read in another order, or ~/.bash_logout
    // not read at the end), a file or variable left behind, the terminal
    // not given back, or the start line in the history.
    let bash = require!("bash");
    if bash_major(&bash).is_none_or(|m| m < 4) {
        eprintln!("SKIP: this bash is older than 4.0 (see bash_before_4_gets_a_plain_login)");
        return;
    }
    let base = baseline("bash-plain", &bash, bash_files);
    assert_eq!(base.trace, ["bash_profile", "bashrc", "logout"]);
    let got = check_marked("bash", &bash, ".bash_history", bash_files, &base);
    assert_eq!(got.trace, base.trace, "the same files, in the same order");
    assert!(!got.history.contains("rcfile"));
}

#[test]
fn bash_before_4_gets_a_plain_login() {
    // Broken, a bash that reads a pipe given as its startup file as empty
    // (before 4.0) would be started that way and lose the person's login
    // files, instead of getting the plain login.
    let real = require!("bash");
    let scratch = Scratch::new("bash-old");
    bash_files(&scratch);
    let fake = scratch.bin().join("bash");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'GNU bash, version 3.2.57(1)-release'; exit 0; fi\nexec '{}' \"$@\"\n",
            real.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut run = Run::marked(&scratch, &fake);
    run.wait_prompt(false);
    run.type_command(&scratch, false);
    assert!(run.marks.is_empty(), "no marks: {:?}", run.marks);
    run.exit();
    assert_eq!(scratch.trace(), ["bash_profile", "bashrc", "logout"]);
    assert!(scratch.tty().starts_with("/dev/"));
}

// ---------------------------------------------------------------- zsh

fn zsh_files(extra: &'static str) -> impl Fn(&Scratch) {
    move |s: &Scratch| {
        s.write(".zshenv", "echo zshenv >> ~/trace\n");
        s.write(".zprofile", "echo zprofile >> ~/trace\n");
        s.write(
            ".zshrc",
            &format!(
                "echo zshrc >> ~/trace\nHISTFILE=~/.zsh_history\nSAVEHIST=100\nHISTSIZE=100\nPS1='PROMPT> '\n{extra}"
            ),
        );
        s.write(".zlogin", "echo zlogin >> ~/trace\n");
        s.write(".zlogout", "echo zlogout >> ~/trace\n");
    }
}

/// The line zsh reads from the pipe. It must stay out of the history.
const ZSH_LINE: &str = "eval \"$(cat <&3)\"";

fn zsh_case(tag: &str, extra: &'static str) -> Option<Checked> {
    let Some(zsh) = which("zsh") else {
        eprintln!("SKIP: zsh is not installed");
        return None;
    };
    let base = baseline(&format!("{tag}-plain"), &zsh, zsh_files(extra));
    assert_eq!(
        base.trace,
        ["zshenv", "zprofile", "zshrc", "zlogin", "zlogout"]
    );
    let got = check_marked(tag, &zsh, ".zsh_history", zsh_files(extra), &base);
    // sshd's `zsh -c` reads ~/.zshenv once more before the login starts.
    let mut want = vec!["zshenv".to_owned()];
    want.extend(base.trace.iter().cloned());
    assert_eq!(got.trace, want, "the login files in their usual order");
    Some(got)
}

#[test]
fn zsh_gets_the_marks_and_keeps_the_start_line_out_of_history() {
    // Broken, this shows zsh without marks or with doubled ones, its
    // startup files out of order, a file or variable left behind, the
    // terminal not given back, or the start line in the history.
    if let Some(got) = zsh_case("zsh", "") {
        assert!(!got.history.contains(ZSH_LINE), "{:?}", got.history);
    }
}

#[test]
fn zsh_with_incremental_history_keeps_the_start_line_out() {
    // Broken, a history written line by line would keep the start line.
    if let Some(got) = zsh_case("zsh-inc", "setopt incappendhistory\n") {
        assert!(!got.history.contains(ZSH_LINE), "{:?}", got.history);
    }
}

#[test]
fn zsh_with_shared_history_keeps_the_start_line_out() {
    // Broken, a shared history would keep the start line.
    if let Some(got) = zsh_case("zsh-share", "setopt sharehistory\n") {
        assert!(!got.history.contains(ZSH_LINE), "{:?}", got.history);
    }
}

#[test]
fn zsh_files_that_switch_histignorespace_off_store_the_start_line() {
    // The known cost: when the person's own files switch the option off,
    // the one start line is stored. Broken (the line missing), this test
    // shows that the cost described to people is no longer true.
    if let Some(got) = zsh_case("zsh-unset", "unsetopt histignorespace\n") {
        assert!(got.history.contains(ZSH_LINE), "{:?}", got.history);
    }
}

// ---------------------------------------------------------------- fish

fn fish_files(s: &Scratch) {
    s.write(
        ".config/fish/config.fish",
        "echo config >> ~/trace\nstatus is-login; and echo login >> ~/trace\nset -g fish_greeting\nfunction fish_prompt; printf 'PROMPT> '; end\n",
    );
    // Present, so fish starts no background job to fill them.
    for dir in [
        ".cache/fish/generated_completions",
        ".local/share/fish/generated_completions",
    ] {
        std::fs::create_dir_all(s.home().join(dir)).unwrap();
    }
}

#[test]
fn fish_gets_the_marks_once() {
    // Broken, this shows fish without marks, or with every mark twice
    // (fish 4 marks by itself and the script added its own), the login not
    // read, a file or variable left behind, or the terminal not given back.
    let fish = require!("fish");
    let base = baseline("fish-plain", &fish, fish_files);
    assert_eq!(base.trace, ["config", "login"]);
    let got = check_marked(
        "fish",
        &fish,
        ".local/share/fish/fish_history",
        fish_files,
        &base,
    );
    // sshd's `fish -c` reads config.fish once more, as a non-login shell.
    assert_eq!(got.trace, ["config", "config", "login"]);
}

// ---------------------------------------------------------------- others

fn sh_files(s: &Scratch) {
    s.write(".profile", "echo profile >> ~/trace\nPS1='PROMPT> '\n");
}

/// The word run with `SHELL` set to `shell`: a plain login, no marks.
fn check_plain(tag: &str, shell: &Path) {
    let scratch = Scratch::new(tag);
    sh_files(&scratch);
    let mut run = Run::marked(&scratch, shell);
    run.wait_prompt(false);
    run.type_command(&scratch, false);
    assert!(run.marks.is_empty(), "{tag}: no marks: {:?}", run.marks);
    run.exit();
    assert_eq!(
        scratch.trace(),
        ["profile"],
        "{tag}: a login read ~/.profile"
    );
    assert!(
        scratch.tty().starts_with("/dev/"),
        "{tag}: {:?}",
        scratch.tty()
    );
}

#[test]
fn sh_gets_a_plain_login() {
    // Broken, a plain sh would get marks it cannot carry, or no login (its
    // ~/.profile not read), or no terminal.
    let sh = require!("sh");
    check_plain("sh", &sh);
}

#[test]
fn an_unknown_shell_gets_a_plain_login() {
    // Broken, a shell the program does not know would be started another
    // way than the login the person would have had.
    let sh = require!("sh");
    let scratch_bin = Scratch::new("other-bin");
    let other = scratch_bin.bin().join("othersh");
    std::os::unix::fs::symlink(&sh, &other).unwrap();
    check_plain("other", &other);
}
