//! The plugins' calls about windows end to end on a Mac: opening a window
//! where it is wanted, placing a window on screen, what macOS lets a plugin
//! do, the windows of the last run, the text of a layout, and the bundled
//! Layouts plugin's own use of them.
//!
//! A test of its own `main` (AppKit must run on the process's main
//! thread), built like `pages.rs`: the parent starts a private background
//! session service in a private root (home, every XDG folder and the
//! runtime folder under `/tmp`), writes the configuration and one layout,
//! then runs the steps in a child process of this same executable, which
//! starts the app as the window app executable does (the session
//! connector, the event bus and the plugin host's factory) and drives it
//! from a thread. The child reports `smoke <key> <value>` lines; the parent
//! judges them.
//!
//! Each call is handed to the shell as the core hands a plugin's call to
//! it, under a test plugin's name whose answers the shell keeps for the
//! test. The bundled Layouts plugin (staged beside the executables by the
//! workflow, as for `pages.rs`) makes its own calls through the plugin
//! host: its `apply` action opens a layout, and its layout `last` is saved
//! after window events.
//!
//! Pictures of the windows go to `SMOKE_SHOTS` when it is set.

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("the plugin window calls test runs on macOS only");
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

    use crabitty_brand::{BINARY_NAME, DIR_NAME, PLUGIN_TOOL_BINARY_NAME, SESSION_BINARY_NAME};
    use crabitty_core::layout::WindowId;
    use crabitty_core::plugins::windows::{
        Parts, WindowAnswer, WindowCall, WindowError, WindowShown, WindowSnapshot, WindowWant,
    };
    use crabitty_shell_macos::pages_testing as pt;
    use crabitty_shell_macos::testing::{self, on_main};
    use crabitty_shell_macos::testing_plugin_windows as tw;

    /// The bundled plugin whose own calls are checked.
    const LAYOUTS: &str = "io.zerkersec.layouts";

    pub(super) fn main() -> ExitCode {
        match std::env::var("SMOKE_STEP") {
            Ok(_) => child(),
            Err(_) => parent(),
        }
    }

    fn say(key: &str, value: impl std::fmt::Display) {
        let v = value.to_string().replace('\n', " ");
        println!("smoke {key} {v}");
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

    fn shot(name: &str, number: isize) {
        let Some(dir) = std::env::var_os("SMOKE_SHOTS") else {
            return;
        };
        let _ = std::fs::create_dir_all(&dir);
        let path = Path::new(&dir).join(format!("plugin-windows-{name}.png"));
        let ok = Command::new("screencapture")
            .arg("-x")
            .arg(format!("-l{number}"))
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        say(&format!("shot_{name}"), ok);
    }

    // ------------------------------------------------------------ child

    fn child() -> ExitCode {
        let options =
            match crabitty_core::launch::parse_args(std::iter::empty::<std::ffi::OsString>()) {
                Ok(crabitty_core::Invocation::Run(o)) => o,
                _ => {
                    say("error", "no launch options");
                    return ExitCode::FAILURE;
                }
            };
        // As the window app executable does.
        let tool = std::env::var_os("SMOKE_TOOL").map(PathBuf::from);
        let mut factory = crabitty_plugin_host::platform::PlatformFactory::new();
        if let Some(t) = tool {
            factory = factory.with_tool(t);
        }
        crabitty_core::plugins::set_bridge_factory(std::sync::Arc::new(factory));
        crabitty_gui::install(&options);
        let events = crabitty_gui::events::install(None);
        crabitty_gui::connector::set_transport_events(Some(events));
        // A step that never ends ends the child with what it said so far.
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(600));
            say("watchdog", "the steps did not end within ten minutes");
            std::process::exit(3);
        });
        testing::run(
            options,
            Box::new(move || {
                steps();
                say("exiting", "");
                on_main(testing::finish);
            }),
        )
    }

    /// Hands `call` to window `key` and waits for its answer.
    fn ask(key: u64, call: WindowCall) -> Option<Result<WindowAnswer, WindowError>> {
        let token = on_main(move || tw::call(key, call))?;
        let mut got = None;
        wait(Duration::from_secs(8), || {
            got = on_main(move || tw::answer(token));
            got.is_some()
        });
        got
    }

    /// The parts by name, for the log.
    fn names(p: Parts) -> String {
        let all = [
            (Parts::WORKSPACE, "workspace"),
            (Parts::MONITOR, "monitor"),
            (Parts::STATE, "state"),
            (Parts::SIZE, "size"),
            (Parts::FLOATING, "floating"),
            (Parts::POSITION, "position"),
        ];
        let got: Vec<&str> = all
            .iter()
            .filter(|(part, _)| p.has(*part))
            .map(|(_, n)| *n)
            .collect();
        if got.is_empty() {
            "nothing".to_owned()
        } else {
            got.join(",")
        }
    }

    fn snapshot(id: WindowId) -> Option<WindowSnapshot> {
        on_main(tw::snapshots).into_iter().find(|w| w.id == id)
    }

    /// Waits until window `id`'s snapshot holds `cond`; the snapshot then.
    fn snapshot_until(id: WindowId, cond: impl Fn(&WindowSnapshot) -> bool) -> String {
        let mut last = None;
        let ok = wait(Duration::from_secs(8), || {
            last = snapshot(id);
            last.as_ref().is_some_and(&cond)
        });
        match last {
            Some(s) => format!(
                "{ok} {}x{} {:?} {:?} session={}",
                s.columns, s.rows, s.state, s.monitor, s.session
            ),
            None => format!("{ok} no snapshot"),
        }
    }

    /// A placement answer as `<as expected> <parts>`.
    fn placed_line(answer: Option<Result<WindowAnswer, WindowError>>, expected: Parts) -> String {
        match answer {
            Some(Ok(WindowAnswer::Placed(p))) => format!("{} {}", p == expected, names(p)),
            other => format!("false {other:?}"),
        }
    }

    fn place(
        key: u64,
        window: WindowId,
        want: WindowWant,
    ) -> Option<Result<WindowAnswer, WindowError>> {
        ask(key, WindowCall::Place { window, want })
    }

    #[allow(clippy::too_many_lines)]
    fn steps() {
        let ready = wait(Duration::from_secs(60), || {
            on_main(testing::windows)
                .first()
                .is_some_and(|w| w.laid_out)
        });
        say("ready", ready);
        let Some(first) = on_main(testing::windows).into_iter().next() else {
            say("window", "none");
            return;
        };
        let key = first.key;
        let screens = on_main(tw::screens);
        say("screens", format!("{screens:?}"));
        let Some((main_name, main)) = screens.first().cloned() else {
            say("screens", "none");
            return;
        };

        // What macOS lets a plugin do.
        match ask(key, WindowCall::Support) {
            Some(Ok(WindowAnswer::Support(s))) => {
                let set = Parts(
                    Parts::STATE | Parts::SIZE | Parts::MONITOR | Parts::FLOATING | Parts::POSITION,
                );
                let ok = s.desktop == "macOS"
                    && s.before_show == set
                    && s.after_show == set
                    && s.read == Parts(Parts::STATE | Parts::SIZE | Parts::MONITOR)
                    && !s.note.is_empty();
                say(
                    "support",
                    format!(
                        "{ok} desktop={} read={} before={} after={} note={}",
                        s.desktop,
                        names(s.read),
                        names(s.before_show),
                        names(s.after_show),
                        s.note
                    ),
                );
            }
            other => say("support", format!("false {other:?}")),
        }

        // A window opened where it is wanted.
        let at = (main[0] as i32 + 40, main[1] as i32 + 40);
        let want = WindowWant {
            workspace: None,
            monitor: Some(main_name.clone()),
            state: Some(WindowShown::Normal),
            size: Some((90, 28)),
            floating: Some(true),
            position: Some(at),
        };
        let before = on_main(testing::windows).len();
        let opened = ask(
            key,
            WindowCall::Open {
                profile: None,
                argv: Vec::new(),
                session: None,
                cwd: None,
                want,
            },
        );
        let all = Parts(Parts::ALL & !Parts::WORKSPACE);
        let mut new = None;
        match &opened {
            Some(Ok(WindowAnswer::Opened {
                window,
                pane,
                placed,
            })) => {
                new = Some(*window);
                let count = on_main(testing::windows).len();
                say(
                    "open",
                    format!(
                        "{} {} windows={before}->{count} pane={}",
                        *placed == all && count == before + 1,
                        names(*placed),
                        pane.0
                    ),
                );
            }
            other => say("open", format!("false {other:?}")),
        }
        let Some(id) = new else { return };
        let Some(new_key) = on_main(move || tw::key_of(id)) else {
            say("open_key", "none");
            return;
        };
        let name = main_name.clone();
        say(
            "open_snapshot",
            snapshot_until(id, move |s| {
                s.columns == 90
                    && s.rows == 28
                    && s.state == WindowShown::Normal
                    && s.monitor.as_deref() == Some(name.as_str())
            }),
        );
        let number = on_main(testing::windows)
            .iter()
            .find(|w| w.key == new_key)
            .map_or(0, |w| w.number);
        shot("opened", number);

        // On screen: a new size and position.
        let to = (at.0 + 60, at.1 + 30);
        let answer = place(
            new_key,
            id,
            WindowWant {
                size: Some((70, 20)),
                position: Some(to),
                ..WindowWant::default()
            },
        );
        say(
            "place_frame",
            placed_line(answer, Parts(Parts::SIZE | Parts::POSITION)),
        );
        say(
            "place_frame_snapshot",
            snapshot_until(id, |s| s.columns == 70 && s.rows == 20),
        );

        // Zoomed, full screen, normal again.
        for (step, state) in [
            ("maximized", WindowShown::Maximized),
            ("fullscreen", WindowShown::Fullscreen),
            ("normal", WindowShown::Normal),
        ] {
            say("step", step);
            let answer = place(
                new_key,
                id,
                WindowWant {
                    state: Some(state),
                    ..WindowWant::default()
                },
            );
            say(
                &format!("place_{step}"),
                placed_line(answer, Parts(Parts::STATE)),
            );
            say(
                &format!("place_{step}_snapshot"),
                snapshot_until(id, move |s| s.state == state),
            );
            say(
                &format!("place_{step}_shown"),
                format!("{:?}", on_main(move || tw::shown(new_key))),
            );
        }

        // A Space, and tiling: never.
        let answer = place(
            new_key,
            id,
            WindowWant {
                workspace: Some("2".to_owned()),
                floating: Some(false),
                ..WindowWant::default()
            },
        );
        say("place_space", placed_line(answer, Parts(0)));

        // A window that is not there.
        let gone = place(new_key, WindowId(u64::MAX - 7), WindowWant::default());
        say(
            "place_gone",
            format!("{} {gone:?}", matches!(gone, Some(Err(WindowError::Gone)))),
        );

        // The windows of the last run: none here.
        let pending = ask(key, WindowCall::RestorePending);
        let restore = ask(key, WindowCall::Restore);
        say(
            "restore",
            format!(
                "{} {pending:?} {restore:?}",
                matches!(pending, Some(Ok(WindowAnswer::Count(0))))
                    && matches!(restore, Some(Ok(WindowAnswer::Count(0))))
            ),
        );

        // The open windows as a layout's text.
        match ask(key, WindowCall::LayoutText) {
            Some(Ok(WindowAnswer::LayoutText(text))) => {
                let windows = text.matches("[[window]]").count();
                let open = on_main(testing::windows).len();
                say(
                    "layout_text",
                    format!("{} windows_in_text={windows} open={open}", windows == open),
                );
            }
            other => say("layout_text", format!("false {other:?}")),
        }

        // The bundled Layouts plugin: up, then its layout `last` saved
        // after the window events above, then its `apply` action.
        let up = wait(Duration::from_secs(60), || {
            on_main(pt::host_plugins).is_some_and(|l| l.iter().any(|(p, _)| p == LAYOUTS))
        });
        say(
            "layouts_plugin",
            format!("{up} {:?}", on_main(pt::host_plugins)),
        );
        let folder = std::env::var_os("SMOKE_LAYOUTS").map(PathBuf::from);
        if let Some(folder) = folder {
            let last = folder.join("last.toml");
            let saved = wait(Duration::from_secs(60), || last.is_file());
            let text = std::fs::read_to_string(&last).unwrap_or_default();
            say(
                "keep_last",
                format!(
                    "{} windows={}",
                    saved && text.contains("[[window]]"),
                    text.matches("[[window]]").count()
                ),
            );
        } else {
            say("keep_last", "false no layouts folder");
        }
        let before = on_main(testing::windows).len();
        on_main(move || pt::perform(key, &format!("{LAYOUTS}.apply:work")));
        let applied = wait(Duration::from_secs(30), || {
            on_main(testing::windows).len() == before + 1
        });
        say(
            "plugin_apply",
            format!(
                "{applied} windows={before}->{}",
                on_main(testing::windows).len()
            ),
        );

        // A window of a session the plugin names: its size, never a screen.
        // Last: two windows of one session are not one layout.
        if first.session && !first.name.is_empty() {
            let before = on_main(testing::windows).len();
            let answer = ask(
                key,
                WindowCall::Open {
                    profile: None,
                    argv: Vec::new(),
                    session: Some(first.name.clone()),
                    cwd: None,
                    want: WindowWant {
                        monitor: Some(main_name.clone()),
                        size: Some((80, 24)),
                        ..WindowWant::default()
                    },
                },
            );
            match answer {
                Some(Ok(WindowAnswer::Opened { window, placed, .. })) => {
                    let k = on_main(move || tw::key_of(window));
                    let shows = wait(Duration::from_secs(20), || {
                        on_main(testing::windows)
                            .iter()
                            .any(|w| Some(w.key) == k && w.session && w.name == first.name)
                    });
                    say(
                        "open_session",
                        format!(
                            "{} {} windows={before}->{} shows_session={shows}",
                            !placed.has(Parts::MONITOR) && shows,
                            names(placed),
                            on_main(testing::windows).len()
                        ),
                    );
                }
                other => say("open_session", format!("false {other:?}")),
            }
        } else {
            say("open_session", "false the first window is not a session");
        }

        for w in on_main(testing::windows) {
            let k = w.key;
            on_main(move || testing::close_window(k));
        }
        let _ = wait(Duration::from_secs(10), || {
            on_main(testing::windows).is_empty()
        });
    }

    // ----------------------------------------------------------- parent

    fn command(env: &[(String, String)], bin: &Path) -> Command {
        let mut c = Command::new(bin);
        c.env_clear();
        for v in ["PATH", "USER", "LOGNAME", "TMPDIR", "LANG"] {
            if let Some(x) = std::env::var_os(v) {
                c.env(v, x);
            }
        }
        c.env("SHELL", "/bin/zsh");
        for (k, v) in env {
            c.env(k, v);
        }
        c
    }

    fn get<'a>(lines: &'a [(String, String)], key: &str) -> &'a str {
        lines
            .iter()
            .find(|(k, _)| k == key)
            .map_or("", |(_, v)| v.as_str())
    }

    #[allow(clippy::too_many_lines)]
    fn parent() -> ExitCode {
        use std::os::unix::fs::PermissionsExt as _;
        let exe = std::env::current_exe().expect("this test");
        let deps = exe.parent().expect("deps").to_path_buf();
        let target = deps.parent().expect("target").to_path_buf();
        let cli = target.join(BINARY_NAME);
        let session = target.join(SESSION_BINARY_NAME);
        let tool = target.join(PLUGIN_TOOL_BINARY_NAME);
        for p in [&cli, &session] {
            if !p.is_file() {
                println!(
                    "FAILED: {} is missing: build the executables first",
                    p.display()
                );
                return ExitCode::FAILURE;
            }
        }
        // The bundled plugins beside this test, as beside the window app.
        let staged = target.join("plugins");
        let beside = deps.join("plugins");
        if staged.is_dir() && !beside.exists() {
            let _ = std::os::unix::fs::symlink(&staged, &beside);
        }
        println!("bundled plugins staged: {}", staged.is_dir());

        let dir = PathBuf::from(format!("/tmp/cpw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("root");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("mode");
        let mut env = Vec::new();
        for (var, sub) in [
            ("HOME", "home"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_RUNTIME_DIR", "run"),
        ] {
            let p = dir.join(sub);
            std::fs::create_dir_all(&p).expect("folders");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).expect("mode");
            env.push((var.to_owned(), p.display().to_string()));
        }
        // Closing never asks (a question would wait for a person); the
        // Layouts plugin keeps the layout `last`, a second after a change.
        let config = dir.join("config").join(DIR_NAME);
        let layouts = config.join("layouts");
        std::fs::create_dir_all(&layouts).expect("layouts folder");
        for d in [&config, &layouts] {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).expect("mode");
        }
        std::fs::write(
            config.join("config.toml"),
            format!(
                "[sessions]\non_close = \"close\"\n\n[plugin.\"{LAYOUTS}\"]\nkeep_last = true\nlast_wait_seconds = 1\n"
            ),
        )
        .expect("config");
        let work = layouts.join("work.toml");
        std::fs::write(&work, "version = 1\n\n[[window]]\nsize = [60, 20]\n").expect("layout");
        std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o600)).expect("mode");

        let log = std::fs::File::create(dir.join("service.log")).expect("log");
        let mut service = command(&env, &session)
            .args(["daemon", "--foreground"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("start the service");
        let up = wait(Duration::from_secs(30), || {
            command(&env, &cli)
                .arg("ls")
                .output()
                .is_ok_and(|o| o.status.success())
        });
        let mut failed = Vec::new();
        let mut check = |what: &str, ok: bool, detail: &str| {
            println!("{} {what}", if ok { "ok" } else { "FAILED" });
            if !ok {
                println!("    {detail}");
                failed.push(what.to_owned());
            }
        };
        check("the private service answers", up, "ls never succeeded");
        if up {
            let mut c = command(&env, &exe);
            c.env("SMOKE_STEP", "plugin_windows")
                .env("SMOKE_LAYOUTS", &layouts)
                .stdin(Stdio::null())
                .stderr(Stdio::inherit());
            if tool.is_file() {
                c.env("SMOKE_TOOL", &tool);
            }
            if let Some(s) = std::env::var_os("SMOKE_SHOTS") {
                c.env("SMOKE_SHOTS", s);
            }
            // Each line is printed as it comes, so a child that hangs
            // still shows how far it got.
            c.stdout(Stdio::piped());
            let mut child = c.spawn().expect("run the child");
            let mut text = String::new();
            if let Some(out) = child.stdout.take() {
                use std::io::BufRead as _;
                for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                    println!("child: {line}");
                    text.push_str(&line);
                    text.push('\n');
                }
            }
            // A child ended by a signal says which.
            let status = child.wait().ok();
            println!(
                "child: exit {:?} signal {:?}",
                status.and_then(|s| s.code()),
                status.and_then(|s| std::os::unix::process::ExitStatusExt::signal(&s))
            );
            let lines: Vec<(String, String)> = text
                .lines()
                .filter_map(|l| l.strip_prefix("smoke "))
                .map(|l| {
                    let (k, v) = l.split_once(' ').unwrap_or((l, ""));
                    (k.to_owned(), v.to_owned())
                })
                .collect();
            let judged = [
                ("the window opened", "ready"),
                (
                    "a plugin is told it can give a window its state, size, screen and position, never a Space",
                    "support",
                ),
                (
                    "a window opens on the screen, at the position, size and state asked for, and says so",
                    "open",
                ),
                (
                    "what plugins see of the opened window holds its cells, state and screen",
                    "open_snapshot",
                ),
                (
                    "a window on screen gets a new size and position, and says so",
                    "place_frame",
                ),
                (
                    "what plugins see follows the new size",
                    "place_frame_snapshot",
                ),
                ("a window on screen is zoomed", "place_maximized"),
                ("what plugins see says zoomed", "place_maximized_snapshot"),
                ("a window on screen goes full screen", "place_fullscreen"),
                (
                    "what plugins see says full screen",
                    "place_fullscreen_snapshot",
                ),
                ("a window on screen comes back to normal", "place_normal"),
                ("what plugins see says normal", "place_normal_snapshot"),
                (
                    "a Space and tiling are never said to be done",
                    "place_space",
                ),
                ("a window that is not there is gone", "place_gone"),
                (
                    "a window of a named session opens on it, at its size, and is never moved to a screen",
                    "open_session",
                ),
                (
                    "with no windows from last time, none are pending and none come back",
                    "restore",
                ),
                (
                    "the open windows are written as a layout's text, one window each",
                    "layout_text",
                ),
                ("the bundled Layouts plugin runs", "layouts_plugin"),
                (
                    "the Layouts plugin saves the layout last after window events",
                    "keep_last",
                ),
                (
                    "the Layouts plugin's apply action opens the layout's window",
                    "plugin_apply",
                ),
            ];
            for (what, key) in judged {
                let v = get(&lines, key);
                check(what, v == "true" || v.starts_with("true "), v);
            }
        }
        let _ = Command::new("kill")
            .args(["-TERM", &service.id().to_string()])
            .status();
        let _ = service.wait();
        if failed.is_empty() {
            println!("all checks passed");
            ExitCode::SUCCESS
        } else {
            println!("{} checks failed: {failed:?}", failed.len());
            ExitCode::FAILURE
        }
    }
}
