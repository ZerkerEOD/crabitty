//! Windows that are sessions of the session daemon from their
//! first frame (`[sessiond] default_persistent = true`): the parent side of
//! the `sessions` scenario (`src/linux/smoke_sessions.rs`), and the
//! start-up cost of such windows measured with the real executables.
//!
//! Every run has a private root: its home, XDG folders and runtime folder
//! in a scratch directory, and a private session daemon (the
//! real session executable, its socket in `<P>_SESSIOND_SOCKET` inside the
//! root). The child installs the GUI's own session connector and runs the
//! real command-line executable against the same service. Nothing reaches
//! the user's service, configuration or desktop.
//!
//! The executables are the ones `cargo build --bins` puts beside this
//! test's `deps` folder (the gate builds them first); without them the
//! tests say so and stop.
//!
//! Every check of a test is collected and reported at its end: one run
//! shows every case that fails, not only the first.

use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crabitty_brand::{BINARY_NAME, DIR_NAME, ENV_PREFIX, GUI_BINARY_NAME, SESSION_BINARY_NAME};
use crabitty_core::window_registry::{WindowKind, decode, encode};
use serde_json::Value;

use super::{
    CAGE, Run, XVFB, check_common, run_child_in, scratch, skip_unless, wayland_env, x11_env,
};

/// The executables beside the test's `deps` folder.
struct Bins {
    cli: PathBuf,
    session: PathBuf,
    gui: PathBuf,
}

fn bins() -> Option<Bins> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.parent()?.to_path_buf();
    let b = Bins {
        cli: dir.join(BINARY_NAME),
        session: dir.join(SESSION_BINARY_NAME),
        gui: dir.join(GUI_BINARY_NAME),
    };
    for p in [&b.cli, &b.session, &b.gui] {
        if !p.is_file() {
            eprintln!(
                "SKIPPED: {} missing: build the executables first (cargo build --bins)",
                p.display()
            );
            return None;
        }
    }
    Some(b)
}

fn socket_variable() -> String {
    format!("{ENV_PREFIX}_SESSIOND_SOCKET")
}

fn private_dir(p: &Path) {
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(p)
        .expect("private folder");
}

/// `text` with `[sessiond] exit_when_idle = "0s"`: the service does not
/// stop by itself while a test waits for its turn.
fn keep_running(text: &str) -> String {
    const KEEP: &str = "exit_when_idle = \"0s\"\n";
    if text.contains("[sessiond]\n") {
        text.replacen("[sessiond]\n", &format!("[sessiond]\n{KEEP}"), 1)
    } else {
        format!("{text}\n[sessiond]\n{KEEP}")
    }
}

/// A private root and its session daemon.
struct Root {
    dir: PathBuf,
    socket: PathBuf,
    service: Option<Child>,
    bins: Bins,
}

impl Root {
    fn new(name: &str, bins: Bins) -> Self {
        let dir = scratch(name);
        for sub in ["home", "config", "cache", "data", "state", "run", "s"] {
            private_dir(&dir.join(sub));
        }
        private_dir(&dir.join("config").join(DIR_NAME));
        Self {
            socket: dir.join("s").join("sessiond.sock"),
            dir,
            service: None,
            bins,
        }
    }

    /// The private folders and the service's socket, for every process.
    fn vars(&self) -> Vec<(String, String)> {
        let d = |s: &str| self.dir.join(s).display().to_string();
        vec![
            ("HOME".into(), d("home")),
            ("XDG_CONFIG_HOME".into(), d("config")),
            ("XDG_CACHE_HOME".into(), d("cache")),
            ("XDG_DATA_HOME".into(), d("data")),
            ("XDG_STATE_HOME".into(), d("state")),
            ("XDG_RUNTIME_DIR".into(), d("run")),
            (socket_variable(), self.socket.display().to_string()),
        ]
    }

    fn config_file(&self) -> PathBuf {
        self.dir.join("config").join(DIR_NAME).join("config.toml")
    }

    /// Writes the configuration, with the private service kept running
    /// while it is idle: a test may wait minutes for its turn at the
    /// display, longer than the service's idle limit.
    fn config(&self, text: &str) {
        std::fs::write(self.config_file(), keep_running(text)).expect("config");
    }

    fn command(&self, program: &Path) -> Command {
        let mut c = Command::new(program);
        c.env_clear()
            .envs(self.vars())
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            .env("LANG", "C.UTF-8")
            .env("TERM", "xterm-256color")
            .current_dir("/")
            .stdin(Stdio::null());
        c
    }

    /// Runs the command-line executable: exit code and standard output.
    fn cli(&self, args: &[&str]) -> (i32, String) {
        let out = self
            .command(&self.bins.cli)
            .args(args)
            .output()
            .expect("run the command line");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    /// Starts the service in the foreground and waits until it answers.
    fn start_service(&mut self) -> bool {
        if !self.config_file().exists() {
            self.config("");
        }
        let log = std::fs::File::create(self.dir.join("service.log")).expect("log");
        let child = self
            .command(&self.bins.session)
            .args(["daemon", "--foreground"])
            .stdout(Stdio::null())
            .stderr(log)
            .process_group(0)
            .spawn()
            .expect("start the service");
        self.service = Some(child);
        let limit = Instant::now() + Duration::from_secs(30);
        while Instant::now() < limit {
            if self.cli(&["ls"]).0 == 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    fn stop_service(&mut self) {
        if let Some(mut c) = self.service.take() {
            let _ = Command::new("kill")
                .args(["-TERM", &c.id().to_string()])
                .status();
            let limit = Instant::now() + Duration::from_secs(10);
            while Instant::now() < limit {
                if c.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// One child run of `step` under `wrapper`, with `more` variables.
    fn run(&self, name: &str, wayland: bool, step: &str, more: &[(&'static str, String)]) -> Run {
        let (wrapper, mut env) = if wayland {
            (CAGE, wayland_env())
        } else {
            (XVFB, x11_env())
        };
        env.push(("SMOKE_SCENARIO", "sessions".into()));
        env.push(("SMOKE_STEP", step.into()));
        env.push(("SMOKE_CLI", self.bins.cli.display().to_string()));
        let socket = self.socket.display().to_string();
        let var: &'static str = Box::leak(socket_variable().into_boxed_str());
        env.push((var, socket));
        env.extend(more.iter().cloned());
        let cage = wayland;
        run_child_in(&self.dir, name, wrapper, &env, &|dir| {
            if !cage {
                return Vec::new();
            }
            let own = dir.join("cage");
            private_dir(&own);
            vec![("XDG_RUNTIME_DIR", own.display().to_string())]
        })
    }

    fn registry(&self) -> PathBuf {
        self.dir.join("state").join(DIR_NAME).join("windows")
    }

    fn kept_text(&self) -> PathBuf {
        self.dir
            .join("state")
            .join(DIR_NAME)
            .join(crabitty_core::kept_text::FOLDER)
    }

    /// Keeps the records and the kept text of the state folder aside as
    /// the set `name`.
    fn keep(&self, name: &str) {
        for (from, to) in [
            (self.registry(), self.dir.join(format!("kept-{name}"))),
            (self.kept_text(), self.dir.join(format!("text-{name}"))),
        ] {
            let _ = std::fs::remove_dir_all(&to);
            private_dir(&to);
            if let Ok(d) = std::fs::read_dir(&from) {
                for e in d.flatten() {
                    std::fs::copy(e.path(), to.join(e.file_name())).expect("keep a file");
                }
            }
        }
    }

    /// Makes the state folder hold the set `name` and nothing else.
    fn put_back(&self, name: &str) {
        for (to, from) in [
            (self.registry(), self.dir.join(format!("kept-{name}"))),
            (self.kept_text(), self.dir.join(format!("text-{name}"))),
        ] {
            let _ = std::fs::remove_dir_all(&to);
            private_dir(&to);
            if let Ok(d) = std::fs::read_dir(&from) {
                for e in d.flatten() {
                    std::fs::copy(e.path(), to.join(e.file_name())).expect("put a file back");
                }
            }
        }
    }

    /// Marks the first pane of every kept plain window of set `name` as
    /// one that ran a command: a plain restore says so above its prompt.
    fn mark_command(&self, name: &str) -> bool {
        let mut done = false;
        let Ok(d) = std::fs::read_dir(self.dir.join(format!("kept-{name}"))) else {
            return false;
        };
        for e in d.flatten() {
            let Some(mut doc) = std::fs::read(e.path()).ok().and_then(|b| decode(&b).ok()) else {
                continue;
            };
            for w in &mut doc.windows {
                if let WindowKind::Plain { panes, .. } = &mut w.kind
                    && let Some(p) = panes.first_mut()
                {
                    p.custom_program = true;
                    done = true;
                }
            }
            if let Ok(bytes) = encode(&doc) {
                std::fs::write(e.path(), bytes).expect("write the record");
            }
        }
        done
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        self.stop_service();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The failed checks of one test, reported together at its end.
#[derive(Default)]
struct Checks {
    label: String,
    failures: Vec<String>,
}

impl Checks {
    fn at(&mut self, label: &str) {
        label.clone_into(&mut self.label);
    }

    fn check(&mut self, ok: bool, what: impl std::fmt::Display) {
        if !ok {
            let line = format!("{}: {what}", self.label);
            println!("FAILED CHECK: {line}");
            self.failures.push(line);
        }
    }

    /// The child reported `key` and it starts with `want`.
    fn starts(&mut self, run: &Run, key: &str, want: &str) {
        let got = run.line(key);
        self.check(
            got.as_deref().is_some_and(|g| g.starts_with(want)),
            format!("`{key}`: got {got:?}, expected it to start with {want:?}"),
        );
    }

    /// The child reported `key` and it contains `want`.
    fn has(&mut self, run: &Run, key: &str, want: &str) {
        let got = run.line(key);
        self.check(
            got.as_deref().is_some_and(|g| g.contains(want)),
            format!("`{key}`: got {got:?}, expected it to contain {want:?}"),
        );
    }

    /// The child reported `key` and it does not contain `unwanted`.
    fn lacks(&mut self, run: &Run, key: &str, unwanted: &str) {
        let got = run.line(key);
        self.check(
            got.as_deref().is_some_and(|g| !g.contains(unwanted)),
            format!("`{key}`: got {got:?}, expected no {unwanted:?}"),
        );
    }

    fn common(&mut self, run: &Run) {
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check_common(run)));
        if let Err(e) = caught {
            let text = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .unwrap_or_else(|| "a check failed".to_owned());
            self.check(false, text);
        }
    }

    fn finish(self) {
        assert!(
            self.failures.is_empty(),
            "{} check(s) failed:\n{}",
            self.failures.len(),
            self.failures.join("\n")
        );
    }
}

/// The JSON a child reported under `key`.
fn json(run: &Run, key: &str) -> Value {
    run.line(key)
        .and_then(|l| serde_json::from_str(&l).ok())
        .unwrap_or(Value::Null)
}

/// The sessions of an `ls --json --panes` answer.
fn sessions(v: &Value) -> Vec<Value> {
    v["sessions"].as_array().cloned().unwrap_or_default()
}

fn session_named<'a>(list: &'a [Value], name: &str) -> Option<&'a Value> {
    list.iter().find(|s| s["name"] == name)
}

fn positions(s: &Value) -> Vec<Value> {
    s["positions"].as_array().cloned().unwrap_or_default()
}

/// The value of `key=` in a reported line, up to the next space.
fn field(line: &str, key: &str) -> Option<String> {
    let at = line.find(&format!("{key}="))?;
    Some(
        line[at + key.len() + 1..]
            .split(' ')
            .next()
            .unwrap_or_default()
            .to_owned(),
    )
}

const ON: &str = "[cursor]\nblink = false\n\n[sessiond]\ndefault_persistent = true\n";

/// The window of a launch is a session; everything a program that drives
/// sessions does with it works; new tabs, splits, a tab moved out, closing
/// with and without something running; a held window; the fallback; the
/// window variable of ordinary windows; a layout file.
fn live(wayland: bool) {
    let Some(bins) = bins() else { return };
    let tag = if wayland { "wl" } else { "x11" };
    let mut root = Root::new(&format!("sessions-{tag}"), bins);
    let mut c = Checks::default();
    root.config(ON);
    assert!(root.start_service(), "the private service answers");

    // ---- live
    c.at("live");
    let run = root.run(&format!("sessions-live-{tag}"), wayland, "live", &[]);
    c.common(&run);
    c.starts(&run, "ready", "session=true prompt=true");
    c.has(&run, "window_a", "session=true auto=true kept=None");
    let a_name = run
        .line("window_a")
        .and_then(|l| field(&l, "name"))
        .unwrap_or_default();
    let first = json(&run, "ls_first");
    let listed = sessions(&first);
    c.check(
        listed.len() == 1,
        format!("one session after the first window: {first}"),
    );
    c.check(
        first["windows"].as_array().is_some_and(Vec::is_empty),
        "the window is not listed as an ordinary window",
    );
    let a = session_named(&listed, &a_name)
        .cloned()
        .unwrap_or(Value::Null);
    c.check(
        !a.is_null(),
        format!("the window's session {a_name:?} is listed: {first}"),
    );
    let pid = positions(&a).first().map(|p| p["pid"].clone());
    c.check(
        pid.as_ref().is_some_and(Value::is_u64),
        format!("its pane has a process id: {pid:?}"),
    );
    let p = ENV_PREFIX;
    c.has(&run, "pane_variables", &format!("{p}_SESSION="));
    c.has(&run, "pane_variables", &format!("{p}_PANE="));
    c.lacks(&run, "pane_variables", &format!("{p}_WINDOW="));
    c.starts(&run, "send", "exit=0");
    c.starts(&run, "send_shown", "true");
    c.starts(&run, "capture", "exit=0");
    c.has(&run, "capture", "sent-42");
    let one = |v: &Value| {
        sessions(v)
            .into_iter()
            .find(|s| s["name"] == a_name.as_str())
    };
    let tab = json(&run, "ls_window_tab");
    c.check(
        one(&tab).is_some_and(|s| s["tabs"] == 2 && positions(&s).iter().any(|p| p["tab"] == 2)),
        format!("a new tab in the window is in `positions`: {tab}"),
    );
    let split = json(&run, "ls_window_split");
    c.check(
        one(&split).is_some_and(|s| s["panes"] == 3 && positions(&s).len() == 3),
        format!("a split in the window is in `positions`: {split}"),
    );
    c.starts(&run, "cli_new_tab", "exit=0");
    c.starts(&run, "window_after_cli_tab", "true");
    c.starts(&run, "cli_split", "exit=0");
    c.starts(&run, "window_after_cli_split", "true");
    c.starts(&run, "move_tab", "ok");
    c.starts(&run, "moved_window", "true");
    c.has(&run, "moved_window", "session=true auto=true kept=None");
    let before = json(&run, "ls_before_move");
    let sleeping = |v: &Value| -> Vec<(String, Value)> {
        sessions(v)
            .iter()
            .flat_map(|s| {
                positions(s)
                    .into_iter()
                    .filter(|p| p["program"] == "sleep")
                    .map(|p| {
                        (
                            s["name"].as_str().unwrap_or_default().to_owned(),
                            p["pid"].clone(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    let was = sleeping(&before);
    let now = sleeping(&json(&run, "ls_after_move"));
    c.check(
        was.len() == 1 && was[0].0 == a_name,
        format!("before the move the program runs in the window's session: {was:?}"),
    );
    c.check(
        now.len() == 1 && now[0].0 != a_name && was.first().map(|w| &w.1) == Some(&now[0].1),
        format!("after the move the same pane runs in a session of its own: {now:?}"),
    );
    let b_name = run
        .line("moved_window")
        .and_then(|l| field(&l, "name"))
        .unwrap_or_default();
    c.check(
        now.first().is_some_and(|n| n.0 == b_name),
        format!("the new window shows that session: {b_name:?} {now:?}"),
    );
    // Named as a new window's session is, never the service's bare counter.
    c.check(
        b_name
            .strip_prefix("session-")
            .is_some_and(|n| n.parse::<u32>().is_ok_and(|n| n >= 1)),
        format!("the moved tab's session has a window's name: {b_name:?}"),
    );
    c.starts(&run, "busy_close_asks", "true");
    c.starts(&run, "busy_close_kept", "true");
    c.starts(&run, "new_window", "ok");
    c.starts(&run, "window_c", "true");
    c.has(&run, "window_c", "session=true auto=true kept=None");
    let c_name = run.line("window_c_name").unwrap_or_default();
    c.check(
        session_named(&sessions(&json(&run, "ls_with_c")), &c_name).is_some(),
        format!("the new window's session {c_name:?} is listed"),
    );
    // Closing asks also when nothing runs, with three answers, and the
    // list of the other sessions arrives in the open dialog.
    c.starts(&run, "idle_close_asks", "true");
    c.starts(
        &run,
        "close_buttons",
        "close-detach close-end close-all close-cancel",
    );
    c.starts(&run, "close_others", "true");
    c.starts(&run, "close_pressed", "true");
    c.starts(&run, "idle_window_closed", "true");
    let after = json(&run, "ls_after_idle_close");
    c.check(
        !c_name.is_empty()
            && after.is_object()
            && session_named(&sessions(&after), &c_name).is_none(),
        format!("Close in the question ended the idle window's session {c_name:?}: {after}"),
    );
    // Close all: its own confirmation, locked until the tick; then no
    // session is left.
    c.starts(&run, "end_all", "ok");
    c.starts(&run, "close_all_asks", "true");
    c.starts(&run, "close_all_locked", "true true");
    c.starts(&run, "close_all_unlocked", "true");
    let limit = Instant::now() + Duration::from_secs(20);
    let mut left = root.cli(&["ls", "--json"]).1;
    let none_left = |text: &str| {
        serde_json::from_str::<Value>(text)
            .is_ok_and(|v| v["sessions"].is_array() && sessions(&v).is_empty())
    };
    while Instant::now() < limit && !none_left(&left) {
        std::thread::sleep(Duration::from_millis(100));
        left = root.cli(&["ls", "--json"]).1;
    }
    c.check(
        none_left(&left),
        format!("Close all ended every session: {left}"),
    );

    // ---- held
    c.at("held");
    root.config(&format!("{ON}\n[shell]\non_exit = \"hold\"\n"));
    let run = root.run(&format!("sessions-held-{tag}"), wayland, "held", &[]);
    c.starts(&run, "held", "true");
    // The daemon, started before the setting was saved, follows it: it
    // holds the pane (its own sentence is the banner) and keeps the session.
    c.has(&run, "ls_after_exit", "\"held\":true");
    let held = run.line("held");
    c.check(
        held.as_deref()
            .is_some_and(|h| h.ends_with("banner=The program exited with code 3")),
        format!("the held pane's banner is the daemon's: {held:?}"),
    );
    // The key closed the window with the status its session ended with.
    c.has(&run, "closed_by_exit", "code: Some(3)");
    c.check(run.ok, format!("the child ended well: {:?}", run.status));

    // ---- layout file: two tabs and a split
    c.at("layout");
    root.config(ON);
    // One of the user's own layouts (in the configuration folder's
    // `layouts`), which is applied without asking for trust.
    let own = root.dir.join("config").join(DIR_NAME).join("layouts");
    private_dir(&own);
    std::fs::write(
        own.join("two.toml"),
        "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\n\
         [[window.tab.pane]]\nsplit = \"right\"\n[[window.tab]]\n[[window.tab.pane]]\n",
    )
    .expect("layout file");
    let run = root.run(
        &format!("sessions-layout-{tag}"),
        wayland,
        "layout",
        &[("SMOKE_IPC", "1".into()), ("SMOKE_LAYOUT", "two".into())],
    );
    c.common(&run);
    c.starts(&run, "layout_apply", "exit=0");
    c.starts(&run, "layout_window", "true");
    c.has(&run, "layout_window", "session=true auto=true");
    c.has(&run, "layout_window", "tabs=2 panes=3");
    let l_name = run
        .line("layout_window")
        .and_then(|l| field(&l, "name"))
        .unwrap_or_default();
    let listed = json(&run, "ls_layout");
    c.check(
        session_named(&sessions(&listed), &l_name)
            .is_some_and(|s| s["tabs"] == 2 && s["panes"] == 3 && positions(s).len() == 3),
        format!("the layout's session {l_name:?} has every pane: {listed}"),
    );

    // ---- ordinary windows carry their name
    c.at("plain");
    root.config("[cursor]\nblink = false\n\n[sessiond]\ndefault_persistent = false\n");
    let run = root.run(
        &format!("sessions-plain-{tag}"),
        wayland,
        "plain",
        &[("SMOKE_IPC", "1".into())],
    );
    c.common(&run);
    c.starts(&run, "two_windows", "true");
    let listed = json(&run, "ls_plain");
    let names: Vec<String> = listed["windows"]
        .as_array()
        .map(|w| {
            w.iter()
                .filter_map(|x| x["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    for i in 0..2 {
        let line = run.line(&format!("plain_window_{i}")).unwrap_or_default();
        let name = field(&line, "name").unwrap_or_default();
        c.check(
            !name.is_empty() && line.contains(&format!("{p}_WINDOW={name}")),
            format!("the first pane carries its window's name: {line}"),
        );
        c.check(
            names.contains(&name),
            format!("`ls` lists the window {name:?}: {names:?}"),
        );
    }

    // ---- the service cannot be reached
    c.at("fallback");
    root.config(ON);
    root.stop_service();
    let blocker = root.dir.join("not-a-folder");
    std::fs::write(&blocker, "").expect("a file");
    let nowhere = blocker.join("sessiond.sock").display().to_string();
    let var: &'static str = Box::leak(socket_variable().into_boxed_str());
    let run = root.run(
        &format!("sessions-fallback-{tag}"),
        wayland,
        "fallback",
        &[(var, nowhere)],
    );
    c.common(&run);
    c.starts(&run, "fallback", "true");
    c.has(&run, "fallback", "session=false");
    // The reason in a person's words, with the folder that is not safe;
    // never the transport's own text.
    c.has(
        &run,
        "fallback",
        &format!(
            "banner=The session daemon was not used because {} is not safe: it \
             must be a folder of your own that other users cannot open. This window is an \
             ordinary window: closing it ends its programs.",
            blocker.display()
        ),
    );
    c.lacks(&run, "fallback", "refusing");
    c.starts(&run, "fallback_prompt", "true");
    c.starts(&run, "fallback_shell", "true");
    let line = run.line("fallback_variables").unwrap_or_default();
    let name = field(&line, "window").unwrap_or_default();
    c.check(
        !name.is_empty() && line.contains(&format!("{p}_WINDOW={name}")),
        format!("the shell of the ordinary window carries its name: {line}"),
    );
    c.finish();
}

#[test]
fn sessions_live_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth"]) {
        return;
    }
    live(false);
}

#[test]
fn sessions_live_under_headless_cage() {
    if skip_unless(&["cage"]) {
        return;
    }
    live(true);
}

/// The programs called `sleep` in an `ls --json --panes` answer: the
/// session each is in, and its process id.
fn sleeping(v: &Value) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    for s in sessions(v) {
        let name = s["name"].as_str().unwrap_or_default().to_owned();
        for p in positions(&s) {
            if p["program"] == "sleep"
                && let Some(pid) = p["pid"].as_u64()
            {
                out.push((name.clone(), pid));
            }
        }
    }
    out
}

/// The number of tabs `ls` gives the session `name`.
fn tabs_of(v: &Value, name: &str) -> Option<u64> {
    session_named(&sessions(v), name).and_then(|s| s["tabs"].as_u64())
}

/// Tabs between two session windows of one session daemon: by "Move Tab
/// to Window…" and by a drop on the other window's strip. Each tab's
/// program keeps running with its process id, in the other window's
/// session, and each session has the tabs its window shows.
fn moves(wayland: bool) {
    let Some(bins) = bins() else { return };
    let tag = if wayland { "wl" } else { "x11" };
    let mut root = Root::new(&format!("sessions-moves-{tag}"), bins);
    let mut c = Checks::default();
    root.config(ON);
    assert!(root.start_service(), "the private service answers");
    c.at("moves");
    let run = root.run(&format!("sessions-moves-{tag}"), wayland, "moves", &[]);
    c.common(&run);
    c.starts(&run, "ready", "session=true prompt=true");
    let name = |key: &str| {
        run.line(key)
            .and_then(|l| field(&l, "name"))
            .unwrap_or_default()
    };
    let (a_name, b_name) = (name("moves_window_a"), name("moves_window_b"));
    c.check(
        !a_name.is_empty() && !b_name.is_empty() && a_name != b_name,
        format!("two session windows: {a_name:?} {b_name:?}"),
    );
    let before = sleeping(&json(&run, "moves_ls_before"));
    c.check(
        before.len() == 1 && before[0].0 == a_name,
        format!("one program in the first window's session: {before:?}"),
    );
    let pid = before.first().map(|(_, p)| *p);
    c.starts(&run, "moves_after_action", "true");
    let after = json(&run, "moves_ls_after_action");
    c.check(
        sleeping(&after)
            == pid
                .map(|p| (b_name.clone(), p))
                .into_iter()
                .collect::<Vec<_>>(),
        format!("the program moved with its tab, the same process: {after}"),
    );
    c.check(
        tabs_of(&after, &a_name) == Some(1) && tabs_of(&after, &b_name) == Some(2),
        format!("one tab left, two in the other session: {after}"),
    );
    c.starts(&run, "moves_after_drop", "true");
    c.has(&run, "moves_after_drop", "over=true");
    c.has(&run, "moves_after_drop", "index=Some(0)");
    c.has(&run, "moves_after_drop", "dropped=true");
    let dropped = json(&run, "moves_ls_after_drop");
    let now = sleeping(&dropped);
    c.check(
        now.len() == 2
            && now.iter().all(|(n, _)| *n == b_name)
            && pid.is_some_and(|p| now.iter().any(|(_, q)| *q == p)),
        format!("both programs run in the other session: {dropped}"),
    );
    c.check(
        tabs_of(&dropped, &a_name) == Some(1) && tabs_of(&dropped, &b_name) == Some(3),
        format!("the dropped tab is in the other session: {dropped}"),
    );
    c.finish();
}

#[test]
fn sessions_moves_under_xvfb() {
    // Broken, this shows a tab of a session window that does not reach
    // another session window by the action or by a drop, or a program
    // that ends or changes on the way.
    if skip_unless(&["Xvfb", "xauth"]) {
        return;
    }
    moves(false);
}

#[test]
fn sessions_moves_under_headless_cage() {
    // Broken, this shows the same as under X11, on a Wayland display.
    if skip_unless(&["cage"]) {
        return;
    }
    moves(true);
}

/// Windows brought back at a start become sessions with every pane: a
/// plain window's record, a record of a window whose session lives, the
/// same record after its session ended, and a window with kept text, which
/// shows it above its prompt.
#[test]
fn sessions_restore_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth"]) {
        return;
    }
    let Some(bins) = bins() else { return };
    let mut root = Root::new("sessions-restore", bins);
    let mut c = Checks::default();
    assert!(root.start_service(), "the private service answers");
    let restore = "\n[restore]\nafter_crash = \"restore\"\n";
    let off =
        format!("[cursor]\nblink = false\n\n[sessiond]\ndefault_persistent = false\n{restore}");
    let on = format!("{ON}{restore}");

    // ---- the seeds
    c.at("seed plain");
    root.config(&off);
    let run = root.run("sessions-seed-plain", false, "seed", &[]);
    c.starts(&run, "seed_built", "true");
    c.starts(&run, "seed_recorded", "true");
    c.starts(&run, "crash", "now");
    root.keep("plain");
    c.check(root.mark_command("plain"), "the plain record was marked");

    c.at("seed own");
    root.put_back("none");
    root.config(&on);
    let run = root.run(
        "sessions-seed-own",
        false,
        "seed",
        &[("SMOKE_SEED_SESSION", "1".into())],
    );
    c.starts(&run, "seed_built", "true");
    c.has(&run, "seed_built", "session=true auto=true");
    c.starts(&run, "seed_recorded", "true");
    let own = run.line("seed_session").unwrap_or_default();
    c.check(!own.is_empty(), "the seed's session has a name");
    root.keep("own");

    c.at("seed kept text");
    root.put_back("none");
    root.config(&format!("{off}persist_scrollback = true\n"));
    let run = root.run(
        "sessions-seed-kept",
        false,
        "seed",
        &[("SMOKE_SEED_TEXT", "1".into())],
    );
    c.starts(&run, "seed_text", "true");
    c.starts(&run, "seed_recorded", "true");
    root.keep("kept");

    // ---- a plain window's record
    c.at("restore plain");
    root.put_back("plain");
    root.config(&on);
    let run = root.run("sessions-restore-plain", false, "restored", &[]);
    c.common(&run);
    c.has(&run, "restored_0", "session=true auto=true");
    c.has(&run, "restored_0", "tabs=2 panes=3");
    c.check(run.line("restored_1").is_none(), "one window came back");
    c.lacks(
        &run,
        "restored_0_rows",
        crabitty_core::window_restore::NOTE_COMMAND,
    );
    let name = run
        .line("restored_0")
        .and_then(|l| field(&l, "name"))
        .unwrap_or_default();
    let listed = json(&run, "ls_restored");
    c.check(
        session_named(&sessions(&listed), &name).is_some_and(|s| s["panes"] == 3),
        format!("its session {name:?} has every pane: {listed}"),
    );

    // ---- a window that was a session, whose session lives
    c.at("restore own, alive");
    root.put_back("own");
    let run = root.run("sessions-restore-own", false, "restored", &[]);
    c.common(&run);
    c.has(&run, "restored_0", "session=true auto=true");
    c.has(&run, "restored_0", &format!("name={own} "));
    c.has(&run, "restored_0", "tabs=2 panes=3");
    c.check(run.line("restored_1").is_none(), "one window came back");
    // The start's own window went, and the session that came with it
    // ended with it instead of staying behind, empty.
    let listed = json(&run, "ls_restored");
    let stray: Vec<String> = sessions(&listed)
        .iter()
        .filter_map(|s| s["name"].as_str())
        .filter(|n| n.starts_with("session-") && *n != own)
        .map(str::to_owned)
        .collect();
    c.check(
        stray.is_empty(),
        format!("the start's own window left no session behind: {stray:?}"),
    );

    // ---- the same record, its session gone
    c.at("restore own, gone");
    let (code, _) = root.cli(&["kill", "-t", &format!("={own}"), "-y"]);
    c.check(
        code == 0,
        format!("the seed's session was ended: exit {code}"),
    );
    let named = format!("\"name\":\"{own}\"");
    let limit = Instant::now() + Duration::from_secs(20);
    while Instant::now() < limit && root.cli(&["ls", "--json"]).1.contains(&named) {
        std::thread::sleep(Duration::from_millis(100));
    }
    // Reported, not judged: the record of a window whose session ended but
    // is kept as a saved one.
    let (_, all) = root.cli(&["ls", "--json", "--all"]);
    println!("SAVED AFTER KILL: {all}");
    root.put_back("own");
    let saved = root.run("sessions-restore-saved", false, "restored", &[]);
    println!(
        "RESTORE OF A SAVED SESSION: ok={} restored_0={:?} closed_by_exit={:?}",
        saved.ok,
        saved.line("restored_0"),
        saved.line("closed_by_exit")
    );
    // An ended session may be kept as a saved one: the restore must find
    // it neither running nor saved.
    let limit = Instant::now() + Duration::from_secs(20);
    while Instant::now() < limit && root.cli(&["ls", "--json", "--all"]).1.contains(&named) {
        let _ = root.cli(&["kill", "--dormant", "-t", &own, "-y"]);
        std::thread::sleep(Duration::from_millis(100));
    }
    let (_, all) = root.cli(&["ls", "--json", "--all"]);
    c.check(!all.contains(&named), format!("the session is gone: {all}"));
    root.put_back("own");
    let run = root.run("sessions-restore-gone", false, "restored", &[]);
    c.common(&run);
    c.has(&run, "restored_0", "session=true auto=true");
    c.has(&run, "restored_0", "tabs=2 panes=3");
    c.check(run.line("restored_1").is_none(), "one window came back");
    let listed = json(&run, "ls_restored");
    let name = run
        .line("restored_0")
        .and_then(|l| field(&l, "name"))
        .unwrap_or_default();
    c.check(
        session_named(&sessions(&listed), &name).is_some_and(|s| s["panes"] == 3),
        format!("a new session {name:?} with every pane: {listed}"),
    );

    // ---- the record's name taken by another session
    // The window of the last run made a session of that name; it ends, and
    // a stranger's session takes the name. The record's window must not
    // attach to it, and closing that window idle must not end it.
    c.at("restore own, name taken");
    let limit = Instant::now() + Duration::from_secs(20);
    while Instant::now() < limit && root.cli(&["ls", "--json", "--all"]).1.contains(&named) {
        let _ = root.cli(&["kill", "-t", &format!("={own}"), "-y"]);
        let _ = root.cli(&["kill", "--dormant", "-t", &own, "-y"]);
        std::thread::sleep(Duration::from_millis(100));
    }
    let (code, out) = root.cli(&["new", "-d", "-s", &own, "--json"]);
    c.check(
        code == 0,
        format!("a stranger's session took the name: exit {code} {out}"),
    );
    let stranger =
        |list: &Value| -> Option<Value> { session_named(&sessions(list), &own).cloned() };
    let listed: Value = serde_json::from_str(&root.cli(&["ls", "--json"]).1).unwrap_or(Value::Null);
    let before = stranger(&listed).unwrap_or(Value::Null);
    c.check(
        before["id"].is_u64(),
        format!("the stranger's session is listed: {listed}"),
    );
    root.put_back("own");
    // Closing a session window asks by default; this run closes its idle
    // window as one that set `on_idle_close = "end"`, which a person may.
    root.config(&format!("{on}\n[sessions]\non_idle_close = \"end\"\n"));
    let run = root.run(
        "sessions-restore-taken",
        false,
        "restored",
        &[("SMOKE_CLOSE_IDLE", "1".into())],
    );
    // The run ends when its last window closes, before the scenario says
    // it finished: the child's own end is what is judged.
    c.check(run.ok, format!("the child ended well: {:?}", run.status));
    c.has(&run, "restored_0", "session=true auto=true");
    c.lacks(&run, "restored_0", &format!("name={own} "));
    c.has(&run, "restored_0", "tabs=2 panes=3");
    c.check(run.line("restored_1").is_none(), "one window came back");
    c.starts(&run, "closing_idle", "1");
    let rebuilt = run
        .line("restored_0")
        .and_then(|l| field(&l, "name"))
        .unwrap_or_default();
    // The restored window's own new session ended with it; the stranger's
    // is untouched: the same id, alive, with its one pane.
    let rebuilt_gone = |text: &str| {
        serde_json::from_str::<Value>(text)
            .is_ok_and(|v| session_named(&sessions(&v), &rebuilt).is_none())
    };
    let limit = Instant::now() + Duration::from_secs(20);
    let mut after = root.cli(&["ls", "--json", "--all"]).1;
    while Instant::now() < limit && !rebuilt_gone(&after) {
        std::thread::sleep(Duration::from_millis(100));
        after = root.cli(&["ls", "--json", "--all"]).1;
    }
    c.check(
        !rebuilt.is_empty() && rebuilt != own && rebuilt_gone(&after),
        format!("closing the restored window ended its own session {rebuilt:?}: {after}"),
    );
    let after: Value = serde_json::from_str(&after).unwrap_or(Value::Null);
    let now = stranger(&after).unwrap_or(Value::Null);
    c.check(
        before["id"].is_u64()
            && now["id"] == before["id"]
            && now["created_ms"] == before["created_ms"]
            && now["dormant"] != true
            && now["panes"] == 1,
        format!("the stranger's session is untouched and alive: before {before}, after {now}"),
    );

    // ---- a window with kept text becomes a session that shows it
    c.at("restore kept text");
    root.put_back("kept");
    root.config(&format!("{on}persist_scrollback = true\n"));
    let run = root.run("sessions-restore-kept", false, "restored", &[]);
    c.common(&run);
    c.has(&run, "restored_0", "session=true auto=true");
    c.has(&run, "restored_0_rows", "kept-text-line");
    c.has(&run, "restored_0_rows", "restored scrollback");
    let name = run
        .line("restored_0")
        .and_then(|l| field(&l, "name"))
        .unwrap_or_default();
    let listed = json(&run, "ls_restored");
    c.check(
        session_named(&sessions(&listed), &name).is_some(),
        format!("its session {name:?} is listed for programs: {listed}"),
    );
    if !c.failures.is_empty() {
        println!(
            "SERVICE LOG:\n{}",
            std::fs::read_to_string(root.dir.join("service.log")).unwrap_or_default()
        );
    }
    c.finish();
}

/// The made-up secret the audit scenario prints (as the window's smoke
/// scenario names it).
const SECRET: &str = "Zq7mWx3kPv9Lt";

/// Every stored output the audit log's instances keep under the data folder
/// `data`: how many frames were read, how many could not be, and the text
/// of each that holds a piece (four characters or more) of `secret`.
fn stored_output_pieces(data: &Path, secret: &str) -> (usize, usize, Vec<String>) {
    use crabitty_plugin_audit_log::frames::{self, FrameRef, OutEvent};
    use crabitty_plugin_audit_log::record;
    use crabitty_plugin_audit_log::store::DirStore;
    let plugin = data
        .join(crabitty_brand::DIR_NAME)
        .join("plugins")
        .join("io.zerkersec.audit-log");
    let chars: Vec<char> = secret.chars().collect();
    let pieces: Vec<String> = chars.windows(4).map(|w| w.iter().collect()).collect();
    let (mut frames_read, mut unreadable, mut leaks) = (0, 0, Vec::new());
    let Ok(instances) = std::fs::read_dir(&plugin) else {
        return (0, 0, leaks);
    };
    for inst in instances.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        let Ok(folders) = std::fs::read_dir(&inst) else {
            continue;
        };
        let names: Vec<String> = folders
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        let outs: Vec<DirStore> = names
            .iter()
            .filter(|n| n.starts_with("out"))
            .filter_map(|n| DirStore::open_existing(&inst.join(n)).ok())
            .collect();
        for log in names.iter().filter(|n| n.starts_with("log")) {
            let Ok(segs) = std::fs::read_dir(inst.join(log)) else {
                continue;
            };
            for seg in segs.flatten() {
                let text = std::fs::read(seg.path()).unwrap_or_default();
                for line in text.split(|&b| b == b'\n') {
                    let Ok(r) = record::parse_line(line) else {
                        continue;
                    };
                    let Some(f) = FrameRef::of(&r) else {
                        continue;
                    };
                    let Some(ev) = outs
                        .iter()
                        .find_map(|o| frames::read_frame(o, &f, None).ok())
                    else {
                        unreadable += 1;
                        let why: Vec<String> = outs
                            .iter()
                            .map(|o| format!("{:?}", frames::read_frame(o, &f, None).err()))
                            .collect();
                        println!(
                            "audit stored output: frame {} unreadable: {}",
                            f.frame,
                            why.join("; ")
                        );
                        continue;
                    };
                    frames_read += 1;
                    let out: Vec<u8> = ev
                        .iter()
                        .filter_map(|e| match e {
                            OutEvent::Data { bytes, .. } => Some(bytes.clone()),
                            _ => None,
                        })
                        .flatten()
                        .collect();
                    let t = String::from_utf8_lossy(&out).into_owned();
                    if pieces.iter().any(|p| t.contains(p.as_str())) {
                        leaks.push(t);
                    }
                }
            }
        }
    }
    (frames_read, unreadable, leaks)
}

/// The audit log in a session window: the bundled audit log runs in the
/// window and in the service (staged beside a copy of the session
/// executable, as an install lays them out); the window shows its status,
/// its History tab lists the session pane's command with the stored
/// output, and "Record This Pane" has the service's instance record the
/// pane: redacted, in the service's data folder, output only.
#[test]
fn sessions_audit_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "bash"]) {
        return;
    }
    let Some(bins) = bins() else { return };
    let target = bins.cli.parent().expect("target folder").to_path_buf();
    let tool = target.join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME);
    for exe in [tool.clone(), target.join("audit-log")] {
        if !exe.is_file() {
            eprintln!("SKIPPED: {} missing (cargo build --bins)", exe.display());
            return;
        }
    }
    let mut root = Root::new("sessions-audit", bins);
    // The service runs from a folder of its own, with the bundled
    // plugins and the plugin tool beside it.
    let bin = root.dir.join("bin");
    private_dir(&bin);
    let stage =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/stage-bundled-plugins.sh");
    let staged = Command::new(&stage)
        .arg(&target)
        .arg(bin.join("plugins"))
        .status()
        .expect("stage the bundled plugins");
    assert!(staged.success(), "staging failed");
    for exe in [&root.bins.session, &tool] {
        let to = bin.join(exe.file_name().expect("name"));
        std::fs::copy(exe, &to).expect("copy an executable");
    }
    root.bins.session = bin.join(SESSION_BINARY_NAME);
    // Notifications show while the window has the focus, so the child sees
    // the audit log's. Stored output is kept unencrypted, so this test can
    // read every frame and judge it for the secret.
    root.config(&format!(
        "{ON}\n[shell]\nprogram = \"/bin/bash\"\n\n[notifications]\nwhen = \"always\"\n\n\
         [plugin.\"io.zerkersec.audit-log\"]\noutput_encrypt = false\n"
    ));
    assert!(root.start_service(), "the private service answers");
    let mut c = Checks::default();
    c.at("audit");
    let run = root.run(
        "sessions-audit",
        false,
        "audit",
        &[
            ("SMOKE_BUNDLED", bin.join("plugins").display().to_string()),
            ("SMOKE_PLUGIN_TOOL", tool.display().to_string()),
        ],
    );
    c.common(&run);
    c.starts(&run, "ready", "session=true prompt=true");
    c.starts(&run, "audit_pill", "entry=true pill=true");
    // The service's instance stored the command, in its own data folder.
    c.starts(&run, "audit_stored", "true commands: exit=0");
    // The History tab finds the command, and Enter on it shows the pane's
    // timeline with the command's stored output under it.
    c.starts(
        &run,
        "audit_history",
        "entry=true ran=ok opened=true found=true timeline=true body=output closed=true selected=true page=true block=true",
    );
    // "Record This Pane" in a session window: the service's instance
    // records the pane, and the window's status item counts it; no banner
    // says an action did not run or a plugin stopped.
    c.starts(&run, "audit_record", "ok on=true");
    c.lacks(&run, "audit_record", "did not run");
    c.lacks(&run, "audit_record", "stopped");
    c.starts(&run, "audit_record_off", "ok off=true");
    // One recording, in the service's data folder and none in the
    // window's: the output is there, a secret was hidden, the line typed
    // with echo off is not (neither on the screen nor in the recording),
    // and it holds only output, size and marker events (`o`, `r`, `m`),
    // never input (`i`).
    c.starts(
        &run,
        "audit_recording",
        "files=1 output=true typed=false shown=false redacted=true output_only=true window_files=0",
    );
    // No line of the recording holds the secret, and no part of it four
    // characters or longer is in its output as a person reads it: neither
    // the line the program printed nor the echo of the command as it was
    // typed, wherever the shell's escape sequences and the keys' timing
    // fell.
    c.starts(&run, "audit_recording_secret", "lines=0 pieces=0");
    // Nor the stored output of any command, the ones that ran while the
    // keys were typed ahead included.
    let (frames, unreadable, leaks) = stored_output_pieces(&root.dir.join("data"), SECRET);
    println!(
        "audit stored output: frames={frames} unreadable={unreadable} pieces={}",
        leaks.len()
    );
    for l in &leaks {
        println!("audit stored output with a piece: {l:?}");
    }
    c.check(
        frames > 0 && unreadable == 0 && leaks.is_empty(),
        format!(
            "stored output: frames={frames} unreadable={unreadable} pieces={}",
            leaks.len()
        ),
    );
    // The service's chain holds its start and its stop.
    c.starts(&run, "audit_recording_log", "start=1 stop=1");
    // The person read the same two sentences as in an ordinary window.
    for said in [
        "Recording this pane's output from now on. Input is never recorded.",
        "Stopped recording this pane.",
    ] {
        let seen = run
            .stdout
            .lines()
            .any(|l| l.contains("smoke notification_policy") && l.contains(said));
        c.check(seen, format!("no notification saying {said:?}"));
    }
    // The History tab finds the command run while recording, with its
    // stored output.
    c.starts(
        &run,
        "audit_history_recorded",
        "entry=true ran=ok opened=true found=true timeline=true body=output closed=true selected=true page=true block=true",
    );
    // The record list of the session window shows the service's rows with
    // the window's own: the command run while recording, the recording's
    // start and stop, each marked as the service's; no line says the
    // service's part is loading or could not be read.
    c.starts(
        &run,
        "audit_list",
        "ran=ok command=true start=true stop=true state_line=false",
    );
    if !c.failures.is_empty() {
        println!(
            "SERVICE LOG:\n{}",
            std::fs::read_to_string(root.dir.join("service.log")).unwrap_or_default()
        );
    }
    c.finish();
}

// ------------------------------------------------------- start-up cost

/// The marks of a start-up trace, `(name, t_ns)`, in file order.
fn marks(trace: &str) -> Vec<(String, u64)> {
    trace
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["kind"] == "mark")
        .filter_map(|v| Some((v["name"].as_str()?.to_owned(), v["t_ns"].as_u64()?)))
        .collect()
}

/// One start of the real launcher under `wrapper` with
/// `--exit-after first-content --startup-trace`: its marks, in
/// milliseconds after the start.
fn timed_start(
    root: &Root,
    wrapper: &[&str],
    wayland: bool,
    n: usize,
) -> Option<Vec<(String, f64)>> {
    let trace = root.dir.join(format!("trace-{n}.jsonl"));
    let _ = std::fs::remove_file(&trace);
    let mut cmd = Command::new(wrapper[0]);
    cmd.process_group(0)
        .args(&wrapper[1..])
        .arg(&root.bins.cli)
        .arg("--exit-after")
        .arg("first-content")
        .arg(format!("--startup-trace={}", trace.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for k in [
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "DISPLAY",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "SWAYSOCK",
        "XAUTHORITY",
        "GDK_BACKEND",
        "GSK_RENDERER",
        "GDK_DISABLE",
        "GDK_DEBUG",
        "XDG_SESSION_TYPE",
        "SSH_AUTH_SOCK",
    ] {
        cmd.env_remove(k);
    }
    cmd.envs(root.vars())
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/session-bus",
        )
        .env("GTK_A11Y", "test")
        .env("SHELL", "/bin/sh")
        .env("LANG", "C.UTF-8");
    if wayland {
        cmd.env("WLR_BACKENDS", "headless")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("GDK_BACKEND", "wayland");
    } else {
        cmd.env("GDK_BACKEND", "x11");
    }
    let mut child = cmd.spawn().ok()?;
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().ok()? {
            break Some(s);
        }
        if start.elapsed() > Duration::from_secs(60) {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", child.id())])
                .status();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let text = std::fs::read_to_string(&trace).unwrap_or_default();
    if !status.is_some_and(|s| s.success()) {
        let mut out = String::new();
        if let Some(mut o) = child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut o, &mut out);
        }
        println!("START {n} FAILED: {status:?}\n{out}\n{text}");
        return None;
    }
    // The marks are on the monotonic clock; the summary gives the first
    // content's time after the process started, which places the start.
    let marks = marks(&text);
    let cold = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["kind"] == "summary")
        .and_then(|v| v["cold_start_ns"].as_u64());
    let content = marks
        .iter()
        .find(|(k, _)| k == "first_content_presented")
        .map(|(_, t)| *t);
    let (Some(cold), Some(content)) = (cold, content) else {
        println!("START {n}: no summary or first content in\n{text}");
        return None;
    };
    let t0 = content.saturating_sub(cold);
    Some(
        marks
            .into_iter()
            .map(|(k, t)| (k, t.saturating_sub(t0) as f64 / 1e6))
            .collect(),
    )
}

/// Median and worst of `values`.
fn median_worst(values: &mut [f64]) -> (f64, f64) {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    if n == 0 {
        return (f64::NAN, f64::NAN);
    }
    let median = if n % 2 == 1 {
        values[n / 2]
    } else {
        f64::midpoint(values[n / 2 - 1], values[n / 2])
    };
    (median, values[n - 1])
}

/// Prints median and worst of every mark over `runs`.
fn report(case: &str, runs: &[Vec<(String, f64)>]) -> Vec<(String, f64, f64)> {
    let mut names: Vec<String> = Vec::new();
    for r in runs {
        for (k, _) in r {
            if !names.contains(k) {
                names.push(k.clone());
            }
        }
    }
    let mut out = Vec::new();
    for name in names {
        let mut v: Vec<f64> = runs
            .iter()
            .filter_map(|r| r.iter().find(|(k, _)| *k == name).map(|(_, t)| *t))
            .collect();
        let count = v.len();
        let (median, worst) = median_worst(&mut v);
        println!(
            "STARTUP {case} {name}: median {median:.1} ms, worst {worst:.1} ms ({count} runs)"
        );
        out.push((name, median, worst));
    }
    out
}

/// The start-up cost of a window that is a session (renderer spec 12
/// marks), measured with the real launcher: 20 starts each of (a) an
/// ordinary window, (b) a session window that starts the service (the
/// detached start: the private socket is not the user unit's endpoint),
/// (c) a session window with the service running. Prints the numbers;
/// fails only when a start fails or a session start was not a session.
/// Run by hand (`--ignored`): it takes a few minutes.
#[test]
#[ignore = "a measurement, run on demand"]
fn session_window_startup_cost() {
    let wayland = std::env::var("SMOKE_COST_WAYLAND").is_ok_and(|v| v == "1");
    if if wayland {
        skip_unless(&["cage"])
    } else {
        skip_unless(&["Xvfb", "xauth"])
    } {
        return;
    }
    let Some(bins) = bins() else { return };
    let runs: usize = std::env::var("SMOKE_COST_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let mut root = Root::new("sessions-cost", bins);
    let cage = ["cage", "--", "env", "-u", "DISPLAY"];
    let wrapper: &[&str] = if wayland { &cage } else { XVFB };
    let mut failures = Vec::new();
    let mut results = Vec::new();
    for case in ["a", "b", "c"] {
        root.config(if case == "a" {
            "[sessiond]\ndefault_persistent = false\n"
        } else {
            "[sessiond]\ndefault_persistent = true\n"
        });
        if case == "c" && !root.start_service() {
            failures.push("the service for case c did not answer".to_owned());
        }
        let mut got = Vec::new();
        for n in 0..runs {
            let marks = timed_start(&root, wrapper, wayland, n);
            match marks {
                Some(m) => {
                    // A session window starts no program of its own.
                    let local = m.iter().any(|(k, _)| k == "pty_spawned");
                    if (case == "a") != local {
                        failures.push(format!("case {case} start {n}: local program {local}"));
                    }
                    got.push(m);
                }
                None => failures.push(format!("case {case} start {n} failed")),
            }
            if case == "b" {
                // The window started the service: it answers now; it is
                // stopped again for the next cold start.
                let (code, _) = root.cli(&["ls"]);
                if code != 0 {
                    failures.push(format!("case b start {n}: no service afterwards ({code})"));
                }
                let _ = root.cli(&["kill-server", "-y"]);
                let limit = Instant::now() + Duration::from_secs(10);
                while Instant::now() < limit && root.cli(&["ls"]).0 == 0 {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        results.push((case, report(case, &got)));
        if case == "c" {
            root.stop_service();
        }
    }
    let at = |case: &str, name: &str| -> Option<(f64, f64)> {
        results
            .iter()
            .find(|(c, _)| *c == case)?
            .1
            .iter()
            .find(|(k, _, _)| k == name)
            .map(|(_, m, w)| (*m, *w))
    };
    for name in ["first_frame_presented", "first_content_presented"] {
        if let (Some(a), Some(b), Some(c)) = (at("a", name), at("b", name), at("c", name)) {
            println!(
                "STARTUP SUMMARY {name}: a {:.1}/{:.1} b {:.1}/{:.1} (+{:.1}) c {:.1}/{:.1} (+{:.1}) ms median/worst",
                a.0,
                a.1,
                b.0,
                b.1,
                b.0 - a.0,
                c.0,
                c.1,
                c.0 - a.0
            );
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
