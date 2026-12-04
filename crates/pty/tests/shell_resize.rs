//! A real shell on a real PTY, rendered by the VT engine, through a window
//! drag: the prompt must survive resizes without leaving stray glyphs.
//!
//! The shell's output goes into a headless `crabitty_vt_core::Terminal`;
//! the engine's replies go back to the shell. A drag is a series of sizes,
//! each applied as the GUI applies it (engine first, then `TIOCSWINSZ`),
//! with the output left to settle after each. The grid is then checked for
//! cells that no prompt or command wrote.
//!
//! Shells and prompt programs are optional: a test whose program is missing
//! records a skip (the gate lists it) instead of passing silently.
//!
//! Set `<ENV_PREFIX>_RESIZE_CAPTURE=<dir>` to write the byte stream of every
//! step to `<dir>/<test>.<step>.bin` (used to make the engine fixtures in
//! `crates/vt-core/tests/data/resize/`).

#![cfg(unix)]

mod common;

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crabitty_pty::{Command, ConptySource, SpawnOptions, WinSize, spawn};
use crabitty_vt_core::{Config, Size, Terminal};

const ENV_PREFIX_FILE: &str = include_str!("../../brand/src/lib.rs");

fn env_prefix() -> String {
    ENV_PREFIX_FILE
        .lines()
        .find_map(|l| {
            l.strip_prefix("pub const ENV_PREFIX: &str = \"")
                .and_then(|r| r.strip_suffix("\";"))
        })
        .unwrap_or("TERM_TEST")
        .to_owned()
}

/// Records a skip the way the gate expects (`scripts/phase5/gate-skips.sh`).
fn skip(test: &str, why: &str) {
    eprintln!("skipping: {test}: {why}");
    if let Some(p) = std::env::var_os(format!("{}_TEST_SKIP_LOG", env_prefix())) {
        let line = format!("{test}\t{}\n", why.replace(['\n', '\t'], " "));
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(program))
        .find(|p| p.is_file())
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/shell_resize")
}

/// A private home: `$HOME`, the XDG directories and a working directory,
/// removed on drop.
struct Home {
    root: PathBuf,
}

impl Home {
    fn new(test: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "pty-shell-resize-{}-{test}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in [".config", ".local/share", ".cache", ".local/state", "run"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(root.join("run"), std::fs::Permissions::from_mode(0o700));
        }
        Self { root }
    }

    fn put(&self, rel: &str, contents: &[u8]) {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, contents).unwrap();
    }

    fn env(&self) -> Vec<(OsString, Option<OsString>)> {
        let r = &self.root;
        let mut env: Vec<(OsString, Option<OsString>)> = vec![
            ("HOME".into(), Some(r.into())),
            ("XDG_CONFIG_HOME".into(), Some(r.join(".config").into())),
            ("XDG_DATA_HOME".into(), Some(r.join(".local/share").into())),
            ("XDG_CACHE_HOME".into(), Some(r.join(".cache").into())),
            ("XDG_STATE_HOME".into(), Some(r.join(".local/state").into())),
            ("XDG_RUNTIME_DIR".into(), Some(r.join("run").into())),
            (
                "STARSHIP_CONFIG".into(),
                Some(r.join(".config/starship.toml").into()),
            ),
            (
                "STARSHIP_CACHE".into(),
                Some(r.join(".cache/starship").into()),
            ),
            ("TERM".into(), Some("xterm-256color".into())),
            ("COLORTERM".into(), Some("truecolor".into())),
            ("LANG".into(), Some("C.UTF-8".into())),
            ("LC_ALL".into(), Some("C.UTF-8".into())),
            ("USER".into(), Some("user".into())),
            ("LOGNAME".into(), Some("user".into())),
        ];
        for k in [
            "LINES",
            "COLUMNS",
            "TERMCAP",
            "VTE_VERSION",
            "TERM_PROGRAM",
            "TERM_PROGRAM_VERSION",
            "KITTY_WINDOW_ID",
            "WEZTERM_PANE",
            "TMUX",
            "STY",
            "SSH_CONNECTION",
            "SSH_CLIENT",
            "SSH_TTY",
            "SSH_AUTH_SOCK",
            "DBUS_SESSION_BUS_ADDRESS",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_DATA_DIRS",
            "ZDOTDIR",
            "BASH_ENV",
            "ENV",
            "fish_features",
        ] {
            env.push((k.into(), None));
        }
        env
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn win(cols: u16, rows: u16) -> WinSize {
    WinSize {
        cols,
        rows,
        pixel_width: cols * 9,
        pixel_height: rows * 18,
    }
}

/// The shell, the engine and the byte log.
struct Rig {
    term: Terminal,
    rx: mpsc::Receiver<Vec<u8>>,
    writer: crabitty_pty::PtyWriter,
    control: crabitty_pty::PtyControl,
    _child: crabitty_pty::Child,
    log: Vec<(String, Vec<u8>)>,
    step: String,
}

impl Rig {
    fn start(command: Command, cols: u16, rows: u16) -> Self {
        let pty = spawn(&SpawnOptions {
            command,
            size: win(cols, rows),
            conpty: ConptySource::Auto,
        })
        .unwrap();
        let mut reader = pty.reader;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Self {
            term: Terminal::new(Config {
                size: Size { cols, rows },
                ..Config::default()
            }),
            rx,
            writer: pty.writer,
            control: pty.control,
            _child: pty.child,
            log: Vec::new(),
            step: "start".into(),
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.term.advance(bytes);
        match self.log.last_mut() {
            Some((s, b)) if *s == self.step => b.extend_from_slice(bytes),
            _ => self.log.push((self.step.clone(), bytes.to_vec())),
        }
        let mut replies = Vec::new();
        self.term.take_replies(&mut replies);
        if !replies.is_empty() {
            let _ = self.writer.write_all(&replies);
        }
    }

    /// Feeds output until `quiet` passes with none, or `cap` passes.
    fn settle(&mut self, quiet: Duration, cap: Duration) {
        let end = Instant::now() + cap;
        loop {
            let now = Instant::now();
            if now >= end {
                return;
            }
            match self.rx.recv_timeout(quiet.min(end - now)) {
                Ok(b) => self.feed(&b),
                Err(_) => return,
            }
        }
    }

    /// Feeds output until the screen text satisfies `pred`.
    fn wait_screen(&mut self, what: &str, pred: impl Fn(&str) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !pred(&self.screen()) {
            let now = Instant::now();
            assert!(
                now < end,
                "timed out waiting for {what}:\n{}",
                self.screen()
            );
            if let Ok(b) = self.rx.recv_timeout(Duration::from_millis(50)) {
                self.feed(&b);
            }
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).unwrap();
    }

    /// The engine's half of a GUI resize (every frame).
    fn resize_engine(&mut self, cols: u16, rows: u16) {
        self.step = format!("resize-{cols}x{rows}");
        // Every engine resize is a step of the capture, output or not.
        self.log.push((self.step.clone(), Vec::new()));
        self.term.resize(Size { cols, rows });
    }

    /// The PTY's half (`TIOCSWINSZ`, so `SIGWINCH`).
    fn resize_pty(&mut self, size: (u16, u16)) {
        self.control.resize(win(size.0, size.1)).unwrap();
    }

    fn screen(&self) -> String {
        let g = self.term.grid();
        let mut s = String::new();
        for r in 0..g.size().rows {
            if let Some(row) = g.active_row(r) {
                s.push_str(row.text().trim_end());
            }
            s.push('\n');
        }
        s
    }

    /// History and screen, numbered, with the cursor.
    fn dump(&self) -> String {
        let g = self.term.grid();
        let mut s = String::new();
        for i in 0..g.history_len() {
            if let Some(row) = g.history_row(i) {
                s.push_str(&format!(
                    "h{i:03}{}|{}\n",
                    if row.wrapped() { "+" } else { " " },
                    row.text().trim_end()
                ));
            }
        }
        for r in 0..g.size().rows {
            if let Some(row) = g.active_row(r) {
                let marks: String = row
                    .row()
                    .prompt_marks()
                    .iter()
                    .map(|m| format!("{:?}@{} ", m.kind, m.col))
                    .collect();
                s.push_str(&format!(
                    "a{r:03}{}|{}   {marks}\n",
                    if row.wrapped() { "+" } else { " " },
                    row.text().trim_end()
                ));
            }
        }
        let c = self.term.cursor();
        s.push_str(&format!(
            "cursor row {} col {} size {}x{}\n",
            c.row,
            c.col,
            g.size().cols,
            g.size().rows
        ));
        s
    }

    fn all_text(&self) -> Vec<String> {
        let g = self.term.grid();
        let mut v = Vec::new();
        for i in 0..g.history_len() {
            if let Some(row) = g.history_row(i) {
                v.push(row.text());
            }
        }
        for r in 0..g.size().rows {
            if let Some(row) = g.active_row(r) {
                v.push(row.text());
            }
        }
        v
    }

    fn write_capture(&self, test: &str) {
        let Some(dir) = std::env::var_os(format!("{}_RESIZE_CAPTURE", env_prefix())) else {
            return;
        };
        let dir = PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&dir);
        let mut index = String::new();
        for (i, (step, bytes)) in self.log.iter().enumerate() {
            let name = format!("{test}.{i:03}.{step}.bin");
            let _ = std::fs::write(dir.join(&name), bytes);
            index.push_str(&format!("{name}\n"));
        }
        let _ = std::fs::write(dir.join(format!("{test}.index")), index);
        let _ = std::fs::write(dir.join(format!("{test}.dump")), self.dump());
    }
}

/// The drag the GUI delivers: one size per frame from `from` to `to`.
fn drag(from: (u16, u16), to: (u16, u16), steps: u16) -> Vec<(u16, u16)> {
    (1..=steps)
        .map(|i| {
            let f = |a: u16, b: u16| {
                (i32::from(a) + (i32::from(b) - i32::from(a)) * i32::from(i) / i32::from(steps))
                    as u16
            };
            (f(from.0, to.0), f(from.1, to.1))
        })
        .collect()
}

fn fish_home(test: &str) -> Home {
    let home = Home::new(test);
    home.put(
        ".config/fish/config.fish",
        &std::fs::read(fixtures().join("config.fish")).unwrap(),
    );
    home.put(
        ".config/starship.toml",
        &std::fs::read(fixtures().join("starship.toml")).unwrap(),
    );
    home
}

fn shell_command(program: &Path, args: &[&str], home: &Home) -> Command {
    Command {
        program: program.into(),
        args: args.iter().map(OsString::from).collect(),
        login: false,
        cwd: Some(home.root.clone()),
        inherit_env: true,
        env: home.env(),
    }
}

/// How sizes reach the shell.
#[derive(Clone, Copy)]
enum Delivery {
    /// The GUI: the engine every frame, the PTY through the window's
    /// debounce (`PTY_RESIZE_DEBOUNCE` in `crates/core/src/window`: once
    /// the size stayed the same for 100 ms).
    Gui,
    /// Engine and PTY every frame, no debounce (the behaviour before it).
    EveryFrame,
    /// Engine and PTY together, the shell's redraw awaited after each
    /// size: shows what the engine alone does with each redraw.
    Settled,
}

const FRAME: Duration = Duration::from_millis(16);
const DEBOUNCE: Duration = Duration::from_millis(100);

/// Runs the drags and returns the rig for checks.
fn run(
    test: &str,
    command: Command,
    drags: &[Vec<(u16, u16)>],
    delivery: Delivery,
    ready: &dyn Fn(&str) -> bool,
) -> Rig {
    let mut rig = Rig::start(command, 100, 30);
    rig.wait_screen("the first prompt", ready);
    rig.settle(Duration::from_millis(400), Duration::from_secs(5));
    // Some output that must survive, then a fresh prompt.
    rig.step = "command".into();
    rig.send(b"printf 'line-%s\\n' 1 2 3\r");
    rig.wait_screen("the command output", |s| s.contains("line-3"));
    rig.settle(Duration::from_millis(400), Duration::from_secs(5));
    let trace = std::env::var_os("RESIZE_TRACE").is_some();
    for d in drags {
        // The debounce is timed on the drag's own clock, one frame per
        // size, not on the wall clock: a busy machine that takes longer
        // than the debounce between two frames would otherwise send the
        // terminal sizes that the drag only passed through, and the shell
        // would draw prompts for widths that are already gone (the race
        // `Delivery::EveryFrame` captures), which is not the drag this
        // test describes.
        let mut clock = Duration::ZERO;
        let mut pending: Option<((u16, u16), Duration)> = None;
        for &(c, r) in d {
            rig.resize_engine(c, r);
            match delivery {
                Delivery::Settled => {
                    rig.resize_pty((c, r));
                    rig.settle(Duration::from_millis(300), Duration::from_secs(5));
                }
                Delivery::EveryFrame => {
                    rig.resize_pty((c, r));
                    rig.settle(FRAME, FRAME);
                }
                Delivery::Gui => {
                    pending = Some(((c, r), clock));
                    rig.settle(FRAME, FRAME);
                    clock += FRAME;
                    if let Some((size, at)) = pending
                        && clock - at >= DEBOUNCE
                    {
                        rig.resize_pty(size);
                        pending = None;
                    }
                }
            }
            if trace {
                eprintln!("---- after {c}x{r}\n{}", rig.dump());
            }
        }
        if let Some((size, at)) = pending {
            rig.settle(DEBOUNCE, (at + DEBOUNCE).saturating_sub(clock));
            rig.resize_pty(size);
        }
        rig.settle(Duration::from_millis(400), Duration::from_secs(5));
    }
    rig.settle(Duration::from_millis(500), Duration::from_secs(5));
    rig.write_capture(test);
    rig
}

fn stray(rig: &Rig, glyph: char) -> usize {
    rig.all_text()
        .iter()
        .map(|l| l.matches(glyph).count())
        .sum()
}

/// Rows between the last line of `marker` output and the prompt line.
fn gap(rig: &Rig, last_output: &str, prompt: &dyn Fn(&str) -> bool) -> Option<usize> {
    let l = rig.all_text();
    let out = l.iter().rposition(|x| x.trim_end() == last_output)?;
    let p = l.iter().rposition(|x| prompt(x))?;
    p.checked_sub(out)
}

fn shrink_then_grow() -> Vec<Vec<(u16, u16)>> {
    vec![drag((100, 30), (44, 30), 14), drag((44, 30), (100, 30), 14)]
}

fn fish_prompt(s: &str) -> bool {
    s.contains('\u{25ce}') || s.contains('\u{25cb}')
}

fn fish_screen_ready(s: &str) -> bool {
    fish_prompt(s)
}

fn fish_and_starship(test: &str) -> Option<(PathBuf, Home)> {
    let Some(fish) = which("fish") else {
        skip(test, "fish is not installed");
        return None;
    };
    if which("starship").is_none() {
        skip(test, "starship is not installed");
        return None;
    }
    Some((fish, fish_home(test)))
}

/// fish with a two-line starship prompt whose first line is padded to the
/// full width: after the drag the screen holds the output, the prompt's
/// two lines, and nothing else.
fn fish_case(test: &str, drags: &[Vec<(u16, u16)>], delivery: Delivery) {
    let Some((fish, home)) = fish_and_starship(test) else {
        return;
    };
    let rig = run(
        test,
        shell_command(&fish, &["-i"], &home),
        drags,
        delivery,
        &fish_screen_ready,
    );
    let dump = rig.dump();
    assert!(
        dump.contains("line-1") && dump.contains("line-3"),
        "command output lost:\n{dump}"
    );
    assert_eq!(stray(&rig, '\u{2026}'), 0, "stray ellipses:\n{dump}");
    assert_eq!(
        gap(&rig, "line-3", &fish_prompt),
        Some(2),
        "rows left between the output and the prompt:\n{dump}"
    );
}

#[test]
fn fish_starship_gui_drag() {
    fish_case("fish_starship_gui_drag", &shrink_then_grow(), Delivery::Gui);
}

#[test]
fn fish_starship_settled_drag() {
    fish_case(
        "fish_starship_settled_drag",
        &[drag((100, 30), (44, 30), 7), drag((44, 30), (100, 30), 7)],
        Delivery::Settled,
    );
}

#[test]
fn fish_starship_single_shrink_and_grow() {
    fish_case(
        "fish_starship_single_shrink_and_grow",
        &[vec![(60, 30)], vec![(100, 30)]],
        Delivery::Settled,
    );
}

/// Not part of the gate's assertions: without the window's debounce a
/// shell can draw for a width that is already gone; this only captures
/// such a run (`<ENV_PREFIX>_RESIZE_CAPTURE`) for the engine fixtures.
#[test]
#[ignore = "captures a race; run by hand to refresh fixtures"]
fn fish_starship_every_frame_capture() {
    let test = "fish_starship_every_frame_capture";
    let Some((fish, home)) = fish_and_starship(test) else {
        return;
    };
    let rig = run(
        test,
        shell_command(&fish, &["-i"], &home),
        &shrink_then_grow(),
        Delivery::EveryFrame,
        &fish_screen_ready,
    );
    eprintln!("{}", rig.dump());
}

// ------------------------------------------------------- zsh and bash

/// A zsh prompt shaped like the fish one: a first line padded to the full
/// width, a second line, a right prompt; with the prompt marks our zsh
/// integration adds (`A` before `PS1`, `B` after it) or without any.
fn zshrc(marks: bool) -> String {
    let (a, b) = if marks {
        (r"%{\e]133;A\a%}", r"%{\e]133;B\a%}")
    } else {
        ("", "")
    };
    format!(
        "setopt prompt_subst\n\
         unsetopt beep\n\
         HISTFILE=\n\
         PROMPT=$'{a}${{(l:$COLUMNS::-:)}}\\nzsh-prompt> {b}'\n\
         RPROMPT='rp'\n"
    )
}

/// A bash prompt with a right-aligned part printed before `PS1` and the
/// marks of our bash integration, or without them.
fn bashrc(marks: bool) -> String {
    let (a, b) = if marks {
        (r"\[\e]133;A\a\]", r"\[\e]133;B\a\]")
    } else {
        ("", "")
    };
    format!(
        "HISTFILE=/dev/null\n\
         PS1='{a}$(printf \"%*s\" $((COLUMNS-1)) right)\\n\\[\\r\\]bash-prompt> {b}'\n"
    )
}

fn shell_case(
    test: &str,
    program: &str,
    args: &[&str],
    rc: (&str, String),
    prompt: &'static str,
    marks: bool,
) {
    let Some(path) = which(program) else {
        skip(test, &format!("{program} is not installed"));
        return;
    };
    let home = Home::new(test);
    home.put(rc.0, rc.1.as_bytes());
    let mut command = shell_command(&path, args, &home);
    command
        .env
        .push(("ZDOTDIR".into(), Some(home.root.clone().into())));
    let ready = move |s: &str| s.contains(prompt);
    let rig = run(test, command, &shrink_then_grow(), Delivery::Gui, &ready);
    let dump = rig.dump();
    eprintln!("{test}:\n{dump}");
    assert!(dump.contains("line-3"), "command output lost:\n{dump}");
    let gap = gap(&rig, "line-3", &|l: &str| l.contains(prompt));
    if marks {
        // The output, the padded line, the prompt.
        assert_eq!(gap, Some(2), "rows left between output and prompt:\n{dump}");
    } else {
        // Without marks the prompt reflows like output (rule 8 does not
        // apply); the shell may leave rows behind. Recorded, not asserted.
        eprintln!("{test}: gap without marks: {gap:?}");
    }
}

#[test]
fn zsh_marked_two_line_prompt_drag() {
    shell_case(
        "zsh_marked_two_line_prompt_drag",
        "zsh",
        &["-i"],
        (".zshrc", zshrc(true)),
        "zsh-prompt>",
        true,
    );
}

#[test]
fn zsh_unmarked_two_line_prompt_drag() {
    shell_case(
        "zsh_unmarked_two_line_prompt_drag",
        "zsh",
        &["-i"],
        (".zshrc", zshrc(false)),
        "zsh-prompt>",
        false,
    );
}

#[test]
fn bash_marked_right_aligned_prompt_drag() {
    shell_case(
        "bash_marked_right_aligned_prompt_drag",
        "bash",
        &["--noprofile", "--rcfile", ".bashrc", "-i"],
        (".bashrc", bashrc(true)),
        "bash-prompt>",
        true,
    );
}

#[test]
fn bash_unmarked_right_aligned_prompt_drag() {
    shell_case(
        "bash_unmarked_right_aligned_prompt_drag",
        "bash",
        &["--noprofile", "--rcfile", ".bashrc", "-i"],
        (".bashrc", bashrc(false)),
        "bash-prompt>",
        false,
    );
}
