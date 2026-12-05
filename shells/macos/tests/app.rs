//! The window app end to end on a Mac: every window is a session of the
//! session daemon from its first frame, and a program that
//! drives sessions reaches it with the command line.
//!
//! A test of its own `main` (no test harness): AppKit must run on the
//! process's main thread. The parent runs each step in a child process of
//! this same executable; the child starts the app as the window app
//! executable does (the GUI's own session connector, an empty
//! configuration, no `--config`, no command) and drives it from a thread
//! (`crabitty_shell_macos::testing`): keys go through AppKit's event
//! queue, so New Tab and Split are the menu bar's Command keys. The child
//! reports `smoke <key> <value>` lines; the parent judges them and the
//! command line's JSON.
//!
//! Every run has a private root: home, every XDG folder and the runtime
//! folder in a scratch folder under `/tmp` (short, for the 103-byte socket
//! path limit), and a private session daemon (the real session
//! executable, its socket in the private runtime folder).
//! Nothing reaches the account's own service, configuration or keychain.
//!
//! The executables are the ones `cargo build` puts beside this test's
//! `deps` folder (the workflow builds them first); without them the test
//! fails and says so.
//!
//! Steps:
//! - `live`: the window is under `sessions` in `ls --json --panes` with its
//!   pane's process; `send` types into it and `capture --json --styled
//!   --screen` reads it back; the shell carries the session and pane
//!   variables and no window variable; New Tab and Split from the window
//!   appear in `positions`; `new-tab` and `split` from the command line
//!   appear in the window; a program that waits on the session from
//!   outside shows the mark that programs control it, the window draws
//!   while it shows, and the mark goes when the program has gone; closing
//!   the idle window ends its session.
//! - `fallback`: no service runs and the window cannot start one; the window opens as an ordinary window with the notice and a
//!   working shell whose first pane carries the window variable.
//! - `promote`: with new windows not kept running, the first window is an
//!   ordinary one; `promote -t <its name>` from the command line makes it
//!   a session of the service, its shell keeps its process id, and keys
//!   typed through AppKit still reach the shell.

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("the window app's end-to-end test runs on macOS only");
}

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    mac::main()
}

#[cfg(target_os = "macos")]
mod mac {
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitCode, Stdio};
    use std::time::{Duration, Instant};

    use crabitty_brand::{BINARY_NAME, ENV_PREFIX, SESSION_BINARY_NAME};
    use crabitty_shell_macos::testing::{self, WindowFacts};
    use serde_json::Value;

    pub(super) fn main() -> ExitCode {
        match std::env::var("SMOKE_STEP") {
            Ok(step) => child(&step),
            Err(_) => parent(),
        }
    }

    // ------------------------------------------------------------ child

    fn say(key: &str, value: impl std::fmt::Display) {
        let v = value.to_string().replace('\n', " ");
        println!("smoke {key} {v}");
    }

    fn child(step: &str) -> ExitCode {
        let options =
            match crabitty_core::launch::parse_args(std::iter::empty::<std::ffi::OsString>()) {
                Ok(crabitty_core::Invocation::Run(o)) => o,
                _ => {
                    say("error", "no launch options");
                    return ExitCode::FAILURE;
                }
            };
        // As the window app executable does.
        crabitty_gui::install(&options);
        crabitty_gui::handover::install(&options);
        let events = crabitty_gui::events::install(None);
        crabitty_gui::connector::set_transport_events(Some(events));
        let step = step.to_owned();
        say("step", &step);
        // The promote step is asked from the command line, through the
        // single-instance endpoint the app serves.
        let run = if step == "promote" {
            testing::run_serving
        } else {
            testing::run
        };
        run(
            options,
            Box::new(move || {
                match step.as_str() {
                    "live" => live(),
                    "fallback" => fallback(),
                    "seed" => seed(),
                    "restored" => restored(),
                    "promote" => promote(),
                    other => say("unknown_step", other),
                }
                say("exiting", "");
                testing::on_main(testing::finish);
            }),
        )
    }

    fn windows() -> Vec<WindowFacts> {
        testing::on_main(testing::windows)
    }

    fn first() -> Option<WindowFacts> {
        windows().into_iter().next()
    }

    fn wait(limit: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + limit;
        while Instant::now() < end {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        cond()
    }

    fn at_prompt(w: &WindowFacts) -> bool {
        w.rows.iter().any(|r| {
            let r = r.trim_end();
            r.ends_with('%') || r.ends_with('$') || r.ends_with('#')
        })
    }

    fn describe(w: &WindowFacts) -> String {
        format!(
            "session={} auto={} name={} laid_out={} tabs={} panes={} banner={} fell_back={} window={}",
            w.session,
            w.auto,
            w.name,
            w.laid_out,
            w.tabs,
            w.panes,
            w.banner.as_deref().unwrap_or("none"),
            w.fell_back.as_deref().unwrap_or("none"),
            w.window_name
        )
    }

    fn cli(args: &[&str]) -> (i32, String, String) {
        let Some(bin) = std::env::var_os("SMOKE_CLI") else {
            return (-1, String::new(), "SMOKE_CLI is not set".into());
        };
        match Command::new(bin).args(args).output() {
            Ok(o) => (
                o.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&o.stdout).trim().to_owned(),
                String::from_utf8_lossy(&o.stderr).trim().to_owned(),
            ),
            Err(e) => (-1, String::new(), e.to_string()),
        }
    }

    fn ls() -> Option<Value> {
        let (code, out, _) = cli(&["ls", "--json", "--panes"]);
        (code == 0)
            .then(|| serde_json::from_str(&out).ok())
            .flatten()
    }

    /// Waits until `ls` satisfies `cond`; returns what it printed last.
    fn ls_until(cond: impl Fn(&Value) -> bool) -> String {
        let mut last = Value::Null;
        wait(Duration::from_secs(20), || {
            if let Some(v) = ls() {
                let ok = cond(&v);
                last = v;
                ok
            } else {
                false
            }
        });
        last.to_string()
    }

    fn session<'a>(ls: &'a Value, name: &str) -> Option<&'a Value> {
        ls["sessions"]
            .as_array()?
            .iter()
            .find(|s| s["name"].as_str() == Some(name))
    }

    fn positions(ls: &Value, name: &str) -> Vec<Value> {
        session(ls, name)
            .and_then(|s| s["positions"].as_array().cloned())
            .unwrap_or_default()
    }

    /// The product's variables in the environment of process `pid` (`ps -E`
    /// shows a process's environment to its own account).
    fn product_variables(pid: u64) -> String {
        let out = Command::new("ps")
            .args(["-E", "-ww", "-o", "command=", "-p", &pid.to_string()])
            .output();
        let Ok(out) = out else {
            return "unreadable".into();
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let prefix = format!("{ENV_PREFIX}_");
        let mut vars: Vec<String> = text
            .split_whitespace()
            .filter(|w| w.starts_with(&prefix))
            .map(str::to_owned)
            .collect();
        vars.sort();
        vars.dedup();
        if vars.is_empty() {
            "none".into()
        } else {
            vars.join(" ")
        }
    }

    /// With `SMOKE_SHOTS` set: a picture of window `number` there.
    fn shot(name: &str, number: isize) {
        let Some(dir) = std::env::var_os("SMOKE_SHOTS") else {
            return;
        };
        let _ = std::fs::create_dir_all(&dir);
        let path = Path::new(&dir).join(format!("{name}.png"));
        let ok = Command::new("screencapture")
            .arg("-x")
            .arg(format!("-l{number}"))
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        say(&format!("shot_{name}"), ok);
    }

    fn live() {
        let ready = wait(Duration::from_secs(60), || {
            first().is_some_and(|w| w.laid_out && at_prompt(&w))
        });
        let Some(a) = first() else {
            say("window_a", "none");
            return;
        };
        say("ready", ready);
        say("window_a", describe(&a));
        if !ready {
            say("rows", a.rows.join("|"));
            return;
        }
        let name = a.name.clone();
        let target = format!("={name}");

        let ls_first = ls_until(|j| {
            positions(j, &name)
                .iter()
                .any(|p| p["pid"].as_u64().is_some())
        });
        say("ls_first", &ls_first);
        let pid = serde_json::from_str::<Value>(&ls_first)
            .ok()
            .and_then(|j| positions(&j, &name).first().and_then(|p| p["pid"].as_u64()));
        say(
            "pane_variables",
            pid.map_or_else(|| "no pid".into(), product_variables),
        );

        let (code, _, err) = cli(&["send", "-t", &target, "--enter", "echo", "sent-$((6*7))"]);
        say("send", format!("exit={code} {err}"));
        let shown = wait(Duration::from_secs(10), || {
            first().is_some_and(|w| w.rows.iter().any(|r| r.trim() == "sent-42"))
        });
        say("send_shown", shown);
        let (code, out, err) = cli(&["capture", "-t", &target, "--screen", "--json", "--styled"]);
        say("capture", format!("exit={code} {out} {err}"));
        control_mark(&target);

        // New Tab and Split from the window: Command+T and Command+D
        // through the menu bar.
        testing::on_main(|| testing::command_key(0x11, "t", false));
        let after_tab = ls_until(|j| session(j, &name).and_then(|s| s["tabs"].as_u64()) == Some(2));
        say("ls_window_tab", &after_tab);
        testing::on_main(|| testing::command_key(0x02, "d", false));
        let after_split =
            ls_until(|j| session(j, &name).and_then(|s| s["panes"].as_u64()) == Some(3));
        say("ls_window_split", &after_split);

        // `new-tab` and `split` from the command line appear in the window.
        let (code, out, err) = cli(&["new-tab", "-t", &target, "--json"]);
        say("cli_new_tab", format!("exit={code} {out} {err}"));
        let tabs = wait(Duration::from_secs(10), || {
            first().is_some_and(|w| w.tabs == 3)
        });
        say(
            "window_after_cli_tab",
            format!(
                "{tabs} {}",
                first().map(|w| describe(&w)).unwrap_or_default()
            ),
        );
        let (code, out, err) = cli(&["split", "-t", &target, "--json"]);
        say("cli_split", format!("exit={code} {out} {err}"));
        let panes = wait(Duration::from_secs(10), || {
            first().is_some_and(|w| w.panes == 5)
        });
        say(
            "window_after_cli_split",
            format!(
                "{panes} {}",
                first().map(|w| describe(&w)).unwrap_or_default()
            ),
        );
        shot("live", a.number);

        // New Window from the menu bar (Command+N) is a session too. With
        // the stored Close, closing it while nothing runs ends its session
        // without a question.
        testing::on_main(|| testing::command_key(0x2D, "n", false));
        let c_ready = wait(Duration::from_secs(60), || {
            windows()
                .iter()
                .any(|w| w.key != a.key && w.laid_out && at_prompt(w))
        });
        let Some(c) = windows().into_iter().find(|w| w.key != a.key) else {
            say("window_c", "none");
            return;
        };
        say("window_c", format!("{c_ready} {}", describe(&c)));
        let c_name = c.name.clone();
        let listed = ls_until(|j| session(j, &c_name).is_some());
        say("ls_with_c", &listed);
        std::thread::sleep(Duration::from_millis(500));
        let key = c.key;
        testing::on_main(move || testing::close_window(key));
        let asked = wait(Duration::from_secs(2), || {
            testing::on_main(testing::alert_open)
        });
        say("idle_close_asks", asked);
        let gone = wait(Duration::from_secs(10), || {
            windows().iter().all(|w| w.key != key)
        });
        say("idle_window_closed", gone);
        let after = ls_until(|j| session(j, &c_name).is_none());
        say("ls_after_idle_close", &after);
        // The first window is left: closing it detaches or ends as the
        // close settings say; the parent ends the service.
        let k = a.key;
        testing::on_main(move || testing::close_window(k));
        let _ = wait(Duration::from_secs(10), || windows().is_empty());
    }

    /// The mark that programs control the session, drawn. A program from
    /// outside holds a control attachment on the window's session for as
    /// long as it waits for text that never comes (`capture` holds one
    /// only for the moment it reads); the strip must show the mark within
    /// a bound, more frames must have been drawn than before the program
    /// came (the mark needs a redraw; a blinking cursor also draws, so this
    /// shows a window that draws, not this one frame alone), and the mark
    /// must go once the program has gone. What this shows when it is
    /// broken: the window never learns of the program (no mark), learns
    /// but does not redraw (the frame count stands still), or keeps the
    /// mark after the program left.
    fn control_mark(target: &str) {
        let Some(bin) = std::env::var_os("SMOKE_CLI") else {
            say("control_mark", "no SMOKE_CLI");
            return;
        };
        let before = first().map_or(0, |w| w.frames);
        let waiter = Command::new(bin)
            .args([
                "wait",
                "-t",
                target,
                "--text",
                "a-line-this-test-never-prints",
                "--timeout",
                "60s",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let mut waiter = match waiter {
            Ok(c) => c,
            Err(e) => {
                say("control_mark", format!("not started: {e}"));
                return;
            }
        };
        let marked = wait(Duration::from_secs(15), || {
            first().is_some_and(|w| w.control_mark)
        });
        let redrawn = marked
            && wait(Duration::from_secs(5), || {
                first().is_some_and(|w| w.control_mark && w.frames > before)
            });
        say("control_mark", marked);
        say(
            "control_mark_frames",
            format!("{redrawn} {before} {}", first().map_or(0, |w| w.frames)),
        );
        let _ = waiter.kill();
        let _ = waiter.wait();
        let gone = wait(Duration::from_secs(15), || {
            first().is_some_and(|w| !w.control_mark)
        });
        say("control_mark_gone", gone);
    }

    /// A window of two tabs, recorded; then the process ends as a crash
    /// does (no quit), so the next start brings it back.
    fn seed() {
        let ready = wait(Duration::from_secs(60), || {
            first().is_some_and(|w| w.laid_out && at_prompt(&w))
        });
        say("seed_ready", ready);
        testing::on_main(|| testing::command_key(0x11, "t", false));
        let two = wait(Duration::from_secs(20), || {
            first().is_some_and(|w| w.tabs == 2)
        });
        let name = first().map(|w| w.name).unwrap_or_default();
        say("seed_window", format!("{two} {name}"));
        let folder = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .map(|d| d.join(crabitty_brand::DIR_NAME).join("windows"));
        let recorded = wait(Duration::from_secs(30), || {
            folder
                .as_ref()
                .is_some_and(|f| std::fs::read_dir(f).is_ok_and(|mut d| d.next().is_some()))
        });
        // Give the record a moment to hold the second tab too.
        std::thread::sleep(Duration::from_secs(2));
        say("seed_recorded", recorded);
        say("seed_name", &name);
        // Ends without quitting: the record has no mark of a quit.
        std::process::exit(0);
    }

    /// The start after the crash: the window of the record comes back.
    fn restored() {
        let name = std::env::var("SMOKE_SEED_NAME").unwrap_or_default();
        let back = wait(Duration::from_secs(60), || {
            windows()
                .iter()
                .any(|w| w.name == name && w.laid_out && w.tabs == 2)
        });
        say("restored", back);
        for w in windows() {
            say("restored_window", describe(&w));
        }
        for w in windows() {
            let k = w.key;
            testing::on_main(move || testing::close_window(k));
        }
        let _ = wait(Duration::from_secs(10), || windows().is_empty());
    }

    fn fallback() {
        let plain = wait(Duration::from_secs(30), || {
            first().is_some_and(|w| !w.session && w.banner.is_some())
        });
        let Some(a) = first() else {
            say("fallback", "no window");
            return;
        };
        say("fallback", format!("{plain} {}", describe(&a)));
        let prompt = wait(Duration::from_secs(30), || {
            first().is_some_and(|w| at_prompt(&w))
        });
        say("fallback_prompt", prompt);
        // Typed through AppKit's key events: `seq 41 43` prints a line
        // holding only 42, which the typed command does not.
        testing::on_main(|| testing::type_line("seq 41 43"));
        let shown = wait(Duration::from_secs(10), || {
            first().is_some_and(|w| w.rows.iter().any(|r| r.trim() == "42"))
        });
        say("fallback_shell", shown);
        let a = first().unwrap_or(a);
        shot("fallback", a.number);
        say(
            "fallback_variables",
            format!(
                "window={} {}",
                a.window_name,
                a.pid
                    .map_or_else(|| "no pid".into(), |p| product_variables(u64::from(p)))
            ),
        );
        let key = a.key;
        testing::on_main(move || testing::close_window(key));
        let _ = wait(Duration::from_secs(10), || windows().is_empty());
    }

    /// An ordinary window becomes a session from the command line. What
    /// this shows when it is broken: `promote` fails or never finishes
    /// (the window's side of the hand-over does not work on macOS), the
    /// shell has another process id afterwards (it was started again, not
    /// handed over), or typed keys no longer reach it (the window lost its
    /// pane on the way).
    fn promote() {
        let ready = wait(Duration::from_secs(60), || {
            first().is_some_and(|w| !w.session && at_prompt(&w))
        });
        let Some(a) = first() else {
            say("promote_window", "none");
            return;
        };
        say("promote_ready", ready);
        say("promote_window", describe(&a));
        say(
            "promote_pid_before",
            a.pid.map_or_else(|| "none".to_owned(), |p| p.to_string()),
        );
        if !ready {
            say("promote_rows", a.rows.join("|"));
            return;
        }
        let name = a.window_name.clone();
        let (code, out, err) = cli(&["promote", "-t", &name]);
        say("promote_cli", format!("exit={code} {out} {err}"));
        let became = wait(Duration::from_secs(30), || {
            first().is_some_and(|w| w.session && w.laid_out)
        });
        say(
            "promote_after",
            format!(
                "{became} {}",
                first().map(|w| describe(&w)).unwrap_or_default()
            ),
        );
        let listed = ls_until(|j| {
            positions(j, &name)
                .iter()
                .any(|p| p["pid"].as_u64().is_some())
        });
        say("promote_ls", &listed);
        say("promote_name", &name);
        // `seq 41 43` prints a line holding only 42, which the typed
        // command does not.
        testing::on_main(|| testing::type_line("seq 41 43"));
        let typed = wait(Duration::from_secs(10), || {
            first().is_some_and(|w| w.rows.iter().any(|r| r.trim() == "42"))
        });
        say("promote_typed", typed);
        shot("promote", a.number);
        // Closing the session's window detaches; the parent ends the
        // service, and with it the shell.
        let key = a.key;
        testing::on_main(move || testing::close_window(key));
        let _ = wait(Duration::from_secs(10), || windows().is_empty());
    }

    // ----------------------------------------------------------- parent

    struct Bins {
        cli: PathBuf,
        session: PathBuf,
    }

    fn bins() -> Result<Bins, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let dir = exe
            .parent()
            .and_then(Path::parent)
            .ok_or("no target folder")?
            .to_path_buf();
        let b = Bins {
            cli: dir.join(BINARY_NAME),
            session: dir.join(SESSION_BINARY_NAME),
        };
        for p in [&b.cli, &b.session] {
            if !p.is_file() {
                return Err(format!(
                    "{} is missing: build the executables first",
                    p.display()
                ));
            }
        }
        Ok(b)
    }

    /// A private root: every folder the product reads or writes.
    struct Root {
        dir: PathBuf,
        env: Vec<(String, String)>,
    }

    impl Root {
        fn new(tag: &str) -> Root {
            let dir = PathBuf::from(format!("/tmp/cma-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let mut env = Vec::new();
            // The root holds the service's socket: a folder of this account
            // that nobody else can open, as the service demands.
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::create_dir_all(&dir).expect("make the private root");
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                    .expect("private root mode");
            }
            for (var, sub) in [
                ("HOME", "home"),
                ("XDG_CONFIG_HOME", "config"),
                ("XDG_DATA_HOME", "data"),
                ("XDG_STATE_HOME", "state"),
                ("XDG_CACHE_HOME", "cache"),
                ("XDG_RUNTIME_DIR", "run"),
            ] {
                let p = dir.join(sub);
                std::fs::create_dir_all(&p).expect("make the private folders");
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700))
                    .expect("private folder mode");
                env.push((var.to_owned(), p.display().to_string()));
            }
            Root { dir, env }
        }

        fn command(&self, bin: &Path) -> Command {
            let mut c = Command::new(bin);
            c.env_clear();
            for v in ["PATH", "USER", "LOGNAME", "TMPDIR", "LANG"] {
                if let Some(x) = std::env::var_os(v) {
                    c.env(v, x);
                }
            }
            c.env("SHELL", "/bin/zsh");
            for (k, v) in &self.env {
                c.env(k, v);
            }
            c
        }
    }

    /// Runs `step` in a child; returns its `smoke` lines as (key, value).
    fn run_child(
        root: &Root,
        step: &str,
        extra: &[(String, String)],
        cli: &Path,
    ) -> Vec<(String, String)> {
        let exe = std::env::current_exe().expect("this test");
        let mut c = root.command(&exe);
        c.env("SMOKE_STEP", step)
            .env("SMOKE_CLI", cli)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit());
        for (k, v) in extra {
            c.env(k, v);
        }
        if let Some(s) = std::env::var_os("SMOKE_SHOTS") {
            c.env("SMOKE_SHOTS", s);
        }
        let started = Instant::now();
        let out = c.output().expect("run the child");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        println!(
            "child {step}: exit {:?} after {:?}\n{text}",
            out.status.code(),
            started.elapsed()
        );
        text.lines()
            .filter_map(|l| l.strip_prefix("smoke "))
            .map(|l| {
                let (k, v) = l.split_once(' ').unwrap_or((l, ""));
                (k.to_owned(), v.to_owned())
            })
            .collect()
    }

    fn get<'a>(lines: &'a [(String, String)], key: &str) -> &'a str {
        lines
            .iter()
            .find(|(k, _)| k == key)
            .map_or("", |(_, v)| v.as_str())
    }

    struct Checks {
        failed: Vec<String>,
    }

    impl Checks {
        fn check(&mut self, what: &str, ok: bool, detail: &str) {
            println!("{} {what}", if ok { "ok" } else { "FAILED" });
            if !ok {
                println!("    {detail}");
                self.failed.push(what.to_owned());
            }
        }
    }

    fn json(s: &str) -> Value {
        serde_json::from_str(s).unwrap_or(Value::Null)
    }

    fn the_session(j: &Value) -> Option<&Value> {
        j["sessions"].as_array().and_then(|a| a.first())
    }

    /// Starts a private service in `root` and waits until it answers.
    fn start_service(root: &Root, bins: &Bins) -> (std::process::Child, bool) {
        let log = std::fs::File::create(root.dir.join("service.log")).expect("log");
        let service = root
            .command(&bins.session)
            .args(["daemon", "--foreground"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("start the service");
        let end = Instant::now() + Duration::from_secs(30);
        let mut ok = false;
        while Instant::now() < end {
            let s = root.command(&bins.cli).args(["ls"]).output();
            if s.is_ok_and(|o| o.status.success()) {
                ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if !ok {
            let log = std::fs::read_to_string(root.dir.join("service.log")).unwrap_or_default();
            println!("    the service's log:\n{log}");
        }
        (service, ok)
    }

    fn stop_service(mut service: std::process::Child) {
        let _ = Command::new("kill")
            .args(["-TERM", &service.id().to_string()])
            .status();
        let _ = service.wait();
    }

    fn parent() -> ExitCode {
        let bins = match bins() {
            Ok(b) => b,
            Err(e) => {
                println!("FAILED: {e}");
                return ExitCode::FAILURE;
            }
        };
        let mut checks = Checks { failed: Vec::new() };

        // ---- live: a private service, the window a session of it.
        // Its socket is in the private runtime folder, where the window's
        // connector and the command line look for it. (The socket override
        // variable is not used: on macOS the service refuses a socket folder
        // below `/tmp`, which is a link there.)
        let root = Root::new("live");
        // Closing a session window asks by default; an alert is modal and
        // nothing here answers it. The stored Close ends a window's session
        // without a question, idle or not, which is what this run checks.
        {
            let config_dir = root.dir.join("config").join(crabitty_brand::DIR_NAME);
            std::fs::create_dir_all(&config_dir).expect("config folder");
            std::fs::write(
                config_dir.join("config.toml"),
                "[sessions]\non_close = \"close\"\n",
            )
            .expect("config");
        }
        let service_env: Vec<(String, String)> = Vec::new();
        let log = std::fs::File::create(root.dir.join("service.log")).expect("log");
        let mut service = root
            .command(&bins.session)
            .args(["daemon", "--foreground"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("start the service");
        let up = {
            let end = Instant::now() + Duration::from_secs(30);
            let mut ok = false;
            while Instant::now() < end {
                let s = root.command(&bins.cli).args(["ls"]).output();
                if s.is_ok_and(|o| o.status.success()) {
                    ok = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            ok
        };
        checks.check("the private service answers", up, "ls never succeeded");
        if !up {
            let log = std::fs::read_to_string(root.dir.join("service.log")).unwrap_or_default();
            println!("    the service's log:\n{log}");
        }
        if up {
            let lines = run_child(&root, "live", &service_env, &bins.cli);
            let a = get(&lines, "window_a");
            checks.check(
                "the first window is an auto session of the service",
                get(&lines, "ready") == "true"
                    && a.contains("session=true")
                    && a.contains("auto=true"),
                a,
            );
            let name = a
                .split_whitespace()
                .find_map(|w| w.strip_prefix("name="))
                .unwrap_or("")
                .to_owned();
            let ls1 = json(get(&lines, "ls_first"));
            let s = the_session(&ls1);
            let pid = s
                .and_then(|s| s["positions"].as_array())
                .and_then(|p| p.first())
                .and_then(|p| p["pid"].as_u64());
            checks.check(
                "the window is under sessions in ls --json --panes with its pane's pid",
                s.is_some_and(|s| s["name"].as_str() == Some(name.as_str())) && pid.is_some(),
                get(&lines, "ls_first"),
            );
            let vars = get(&lines, "pane_variables");
            checks.check(
                "the shell carries the session and pane variables and no window variable",
                vars.contains(&format!("{ENV_PREFIX}_SESSION="))
                    && vars.contains(&format!("{ENV_PREFIX}_PANE="))
                    && !vars.contains(&format!("{ENV_PREFIX}_WINDOW=")),
                vars,
            );
            checks.check(
                "send types into the window",
                get(&lines, "send").starts_with("exit=0") && get(&lines, "send_shown") == "true",
                &format!(
                    "{} shown={}",
                    get(&lines, "send"),
                    get(&lines, "send_shown")
                ),
            );
            let cap = get(&lines, "capture");
            let cap_json = cap
                .strip_prefix("exit=0 ")
                .map(|r| json(r.trim()))
                .unwrap_or(Value::Null);
            checks.check(
                "capture --json --styled --screen reads it back",
                cap_json["v"].as_u64() == Some(1) && cap.contains("sent-42"),
                cap,
            );
            checks.check(
                "a program in control shows the mark in the strip",
                get(&lines, "control_mark") == "true",
                get(&lines, "control_mark"),
            );
            checks.check(
                "the window drew frames since the program came, and shows the mark",
                get(&lines, "control_mark_frames").starts_with("true "),
                get(&lines, "control_mark_frames"),
            );
            checks.check(
                "the mark goes when the program has gone",
                get(&lines, "control_mark_gone") == "true",
                get(&lines, "control_mark_gone"),
            );
            let count = |key: &str, field: &str| {
                the_session(&json(get(&lines, key)))
                    .and_then(|s| s[field].as_u64())
                    .unwrap_or(0)
            };
            checks.check(
                "New Tab from the window appears in positions",
                count("ls_window_tab", "tabs") == 2,
                get(&lines, "ls_window_tab"),
            );
            let positions_split = the_session(&json(get(&lines, "ls_window_split")))
                .and_then(|s| s["positions"].as_array().map(Vec::len))
                .unwrap_or(0);
            checks.check(
                "Split from the window appears in positions",
                count("ls_window_split", "panes") == 3 && positions_split == 3,
                get(&lines, "ls_window_split"),
            );
            checks.check(
                "new-tab from the command line appears in the window",
                get(&lines, "cli_new_tab").starts_with("exit=0")
                    && get(&lines, "window_after_cli_tab").starts_with("true"),
                &format!(
                    "{} / {}",
                    get(&lines, "cli_new_tab"),
                    get(&lines, "window_after_cli_tab")
                ),
            );
            checks.check(
                "split from the command line appears in the window",
                get(&lines, "cli_split").starts_with("exit=0")
                    && get(&lines, "window_after_cli_split").starts_with("true"),
                &format!(
                    "{} / {}",
                    get(&lines, "cli_split"),
                    get(&lines, "window_after_cli_split")
                ),
            );
            let c = get(&lines, "window_c");
            let c_name = c
                .split_whitespace()
                .find_map(|w| w.strip_prefix("name="))
                .unwrap_or("")
                .to_owned();
            checks.check(
                "New Window from the menu bar is an auto session of its own",
                c.starts_with("true")
                    && c.contains("session=true")
                    && c.contains("auto=true")
                    && !c_name.is_empty()
                    && c_name != name,
                c,
            );
            let after = json(get(&lines, "ls_after_idle_close"));
            let still = after["sessions"].as_array().is_some_and(|a| {
                a.iter()
                    .any(|s| s["name"].as_str() == Some(c_name.as_str()))
            });
            checks.check(
                "with the stored Close, closing the idle window ends its session without a question",
                get(&lines, "idle_close_asks") == "false"
                    && get(&lines, "idle_window_closed") == "true"
                    && !still
                    && !after.is_null(),
                &format!(
                    "asks={} closed={} ls={}",
                    get(&lines, "idle_close_asks"),
                    get(&lines, "idle_window_closed"),
                    get(&lines, "ls_after_idle_close")
                ),
            );
        }
        let _ = Command::new("kill")
            .args(["-TERM", &service.id().to_string()])
            .status();
        let _ = service.wait();

        // ---- restore: a window of two tabs comes back after a crash.
        let root = Root::new("rest");
        let config_dir = root.dir.join("config").join(crabitty_brand::DIR_NAME);
        std::fs::create_dir_all(&config_dir).expect("config folder");
        std::fs::write(
            config_dir.join("config.toml"),
            // A session window asks before it closes by default; an alert
            // is modal and nothing here answers it: the stored Detach lets
            // go of the sessions as closing did before it asked.
            "[restore]\nafter_crash = \"restore\"\n\n[sessions]\non_close = \"detach\"\n",
        )
        .expect("config");
        let (service, up) = start_service(&root, &bins);
        if up {
            let lines = run_child(&root, "seed", &[], &bins.cli);
            let name = get(&lines, "seed_name").to_owned();
            checks.check(
                "a window of two tabs is recorded",
                get(&lines, "seed_recorded") == "true"
                    && get(&lines, "seed_window").starts_with("true"),
                &format!(
                    "{} {}",
                    get(&lines, "seed_window"),
                    get(&lines, "seed_recorded")
                ),
            );
            let lines = run_child(
                &root,
                "restored",
                &[("SMOKE_SEED_NAME".to_owned(), name.clone())],
                &bins.cli,
            );
            checks.check(
                "after a crash the window comes back on its own session with its two tabs",
                get(&lines, "restored") == "true",
                &format!("seed={name} {}", get(&lines, "restored_window")),
            );
        } else {
            checks.check("the restore scenario's service answers", false, "");
        }
        stop_service(service);

        // ---- promote: an ordinary window becomes a session of the
        // service from the command line.
        let root = Root::new("prom");
        let config_dir = root.dir.join("config").join(crabitty_brand::DIR_NAME);
        std::fs::create_dir_all(&config_dir).expect("config folder");
        std::fs::write(
            config_dir.join("config.toml"),
            // The stored Detach: closing the session's window lets go of it
            // without an alert that nothing here would answer.
            "[sessiond]\ndefault_persistent = false\n\n[sessions]\non_close = \"detach\"\n",
        )
        .expect("config");
        let (service, up) = start_service(&root, &bins);
        if up {
            let lines = run_child(&root, "promote", &[], &bins.cli);
            let before = get(&lines, "promote_window");
            checks.check(
                "with new windows not kept running the first window is an ordinary one",
                get(&lines, "promote_ready") == "true" && before.contains("session=false"),
                before,
            );
            checks.check(
                "promote makes the ordinary window a session of the service",
                get(&lines, "promote_cli").starts_with("exit=0")
                    && get(&lines, "promote_after").starts_with("true")
                    && get(&lines, "promote_after").contains("session=true"),
                &format!(
                    "{} / {}",
                    get(&lines, "promote_cli"),
                    get(&lines, "promote_after")
                ),
            );
            let pid_before = get(&lines, "promote_pid_before").parse::<u64>().ok();
            let ls = json(get(&lines, "promote_ls"));
            let name = get(&lines, "promote_name");
            let pid_after = ls["sessions"]
                .as_array()
                .and_then(|a| a.iter().find(|s| s["name"].as_str() == Some(name)))
                .and_then(|s| s["positions"].as_array())
                .and_then(|p| p.first())
                .and_then(|p| p["pid"].as_u64());
            checks.check(
                "the shell keeps its process id when its window becomes a session",
                pid_before.is_some() && pid_before == pid_after,
                &format!(
                    "before={} ls={}",
                    get(&lines, "promote_pid_before"),
                    get(&lines, "promote_ls")
                ),
            );
            checks.check(
                "typing reaches the shell after its window became a session",
                get(&lines, "promote_typed") == "true",
                get(&lines, "promote_typed"),
            );
        } else {
            checks.check("the promote scenario's service answers", false, "");
        }
        stop_service(service);

        // ---- fallback: no service runs, and the window cannot start one
        // (no session executable beside this test).
        let root = Root::new("fall");
        let unreachable: Vec<(String, String)> = Vec::new();
        let lines = run_child(&root, "fallback", &unreachable, &bins.cli);
        let f = get(&lines, "fallback");
        checks.check(
            "with the service unreachable the window is an ordinary window with the notice",
            f.starts_with("true") && f.contains("session=false") && !f.contains("banner=none"),
            f,
        );
        checks.check(
            "the ordinary window's shell works",
            get(&lines, "fallback_prompt") == "true" && get(&lines, "fallback_shell") == "true",
            &format!(
                "prompt={} shell={}",
                get(&lines, "fallback_prompt"),
                get(&lines, "fallback_shell")
            ),
        );
        let v = get(&lines, "fallback_variables");
        checks.check(
            "the ordinary window's first pane carries the window variable",
            v.contains(&format!("{ENV_PREFIX}_WINDOW=")),
            v,
        );

        if checks.failed.is_empty() {
            println!("all checks passed");
            ExitCode::SUCCESS
        } else {
            println!("{} checks failed: {:?}", checks.failed.len(), checks.failed);
            ExitCode::FAILURE
        }
    }
}
