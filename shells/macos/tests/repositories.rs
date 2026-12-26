//! The bundled Repositories plugin in the macOS window, end to end: its
//! card with its settings in the Plugins window, the branch of the focused
//! pane in the tab bar, its entries in the menus, and its screen opened
//! with the key, from the menus' action and with a press on the branch.
//!
//! A test of its own `main` (AppKit must run on the process's main
//! thread), built like `pages.rs`: the parent starts a private session
//! daemon in a private root (home, every XDG folder and the runtime folder
//! under `/private/tmp`), makes a repository in the private home, then runs
//! the steps in a child process of this same executable, which starts the
//! app as the window app executable does and drives it from a thread. The
//! child reports `smoke <key> <value>` lines; the parent judges them.
//!
//! The bundled plugins are found as the window app finds them, beside the
//! executable: the workflow stages them in the target folder
//! (`scripts/stage-bundled-plugins.sh`) and the parent links that folder
//! beside this test. Without the Repositories plugin there the test fails
//! and says so.
//!
//! The menus are read from the menus AppKit shows; choosing an entry in one
//! is not made here (a menu's own loop holds the main thread), so the
//! entry's action is run as the menu runs it.
//!
//! Pictures of the windows go to `SMOKE_SHOTS` when it is set.

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("the window app's Repositories test runs on macOS only");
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
    use crabitty_shell_macos::pages_testing as pt;
    use crabitty_shell_macos::testing::{self, StripStatus, WindowFacts, on_main};
    use crabitty_shell_macos::testing_windows as tw;

    const ID: &str = "io.zerkersec.repositories";
    /// The branch of the repository the parent makes, and its folder in the
    /// private home.
    const BRANCH: &str = "trunk-pills";
    const FOLDER: &str = "work";
    /// `NSEventModifierFlagControl` and `NSEventModifierFlagOption`.
    const CONTROL_OPTION: u64 = (1 << 18) | (1 << 19);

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

    fn capture(name: &str, args: &[String]) {
        let Some(dir) = std::env::var_os("SMOKE_SHOTS") else {
            return;
        };
        let _ = std::fs::create_dir_all(&dir);
        let ok = Command::new("screencapture")
            .arg("-x")
            .args(args)
            .arg(Path::new(&dir).join(format!("repositories-{name}.png")))
            .status()
            .is_ok_and(|s| s.success());
        say(&format!("shot_{name}"), ok);
    }

    fn shot(name: &str, number: isize) {
        capture(name, &[format!("-l{number}")]);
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
        let mut factory = crabitty_plugin_host::platform::PlatformFactory::new();
        if let Some(t) = std::env::var_os("SMOKE_TOOL") {
            factory = factory.with_tool(PathBuf::from(t));
        }
        crabitty_core::plugins::set_bridge_factory(std::sync::Arc::new(factory));
        crabitty_gui::install(&options);
        crabitty_gui::pages_macos::install(&options);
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

    fn window(key: u64) -> Option<WindowFacts> {
        on_main(testing::windows).into_iter().find(|w| w.key == key)
    }

    fn strip(key: u64) -> StripStatus {
        on_main(move || testing::strip_status(key)).unwrap_or_default()
    }

    /// The place of the branch in the strip: the pill whose tooltip names
    /// the branch.
    fn mark(s: &StripStatus) -> Option<(f64, f64)> {
        s.places
            .iter()
            .find(|(tip, ..)| tip.contains(BRANCH))
            .map(|(_, x, y)| (*x, *y))
    }

    /// Does `open` and waits for a tab with the screen on the repository;
    /// then leaves the screen with its own key and waits for the tab to go.
    /// The line says: the screen came, it went, what the tab showed, and
    /// what the plugin's item in the strip said meanwhile (an opening that
    /// was refused is told there for eight seconds, the reason in its
    /// tooltip).
    fn screen_from(name: &str, key: u64, open: impl FnOnce()) {
        let tabs = window(key).map_or(0, |w| w.tabs);
        open();
        let mut last = WindowFacts::default();
        let mut said: Vec<(String, String, String)> = Vec::new();
        let came = wait(Duration::from_secs(60), || {
            for (plugin, text, tip, action) in strip(key).items {
                let item = (text, tip, action);
                if plugin == ID && said.len() < 8 && !said.contains(&item) {
                    said.push(item);
                }
            }
            last = window(key).unwrap_or_default();
            last.tabs == tabs + 1
                && last.rows.iter().any(|r| r.contains("BRANCH"))
                && last
                    .rows
                    .iter()
                    .any(|r| r.contains(FOLDER) && r.contains(BRANCH))
        });
        shot(name, last.number);
        if last.tabs > tabs {
            on_main(|| testing::type_text("q"));
        }
        let went = wait(Duration::from_secs(20), || {
            window(key).is_some_and(|w| w.tabs == tabs)
        });
        let rows: Vec<&str> = last
            .rows
            .iter()
            .map(String::as_str)
            .filter(|r| !r.trim().is_empty())
            .take(12)
            .collect();
        say(
            name,
            format!(
                "{came} {went} tabs={tabs}->{} banner={:?} items={said:?} rows={rows:?}",
                last.tabs, last.banner
            ),
        );
    }

    /// Opens a menu with `open` (later, on the main thread, which the menu
    /// holds until the scripted close) and reads its entries back.
    fn menu(name: &str, open: impl FnOnce() + Send + 'static) {
        let n = pt::menus_shown().len();
        pt::script_menu_close(true);
        testing::later(open);
        let seen = wait(Duration::from_secs(15), || pt::menus_shown().len() > n);
        if seen {
            std::thread::sleep(Duration::from_millis(300));
            capture(name, &[]);
        }
        pt::shot_taken();
        let closed = wait(Duration::from_secs(20), || {
            pt::menus_shown().get(n).is_some_and(|m| m.closed)
        });
        let items = pt::menus_shown()
            .get(n)
            .map(|m| {
                m.items
                    .iter()
                    .zip(&m.enabled)
                    .map(|(t, on)| format!("{t}={on}"))
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .unwrap_or_default();
        say(name, format!("{seen} {closed} {items}"));
    }

    fn steps() {
        let ready = wait(Duration::from_secs(60), || {
            on_main(testing::windows)
                .first()
                .is_some_and(|w| w.laid_out)
        });
        say("ready", ready);
        let Some(win) = on_main(testing::windows).into_iter().next() else {
            say("window", "none");
            return;
        };
        let key = win.key;

        // The plugin runs in the window's plugin host.
        let mut listed = Vec::new();
        let up = wait(Duration::from_secs(90), || {
            listed = on_main(pt::host_plugins).unwrap_or_default();
            listed.iter().any(|(id, st)| id == ID && st == "Active")
        });
        say("host_plugins", format!("{up} {listed:?}"));

        // The Plugins window: its card, and its settings once their section
        // is opened.
        if let Some(k) = on_main(pt::open_plugins) {
            let section = format!("section:settings:{ID}");
            let there = {
                let section = section.clone();
                wait(Duration::from_secs(20), move || {
                    let section = section.clone();
                    on_main(pt::forms)
                        .iter()
                        .any(|(f, _, ids)| *f == k && ids.contains(&section))
                })
            };
            let named = on_main(move || pt::texts(k))
                .iter()
                .any(|t| t == "Repositories");
            let clicked = on_main(move || pt::click(k, &section));
            let mut ids = Vec::new();
            wait(Duration::from_secs(10), || {
                ids = on_main(pt::forms)
                    .into_iter()
                    .find(|(f, ..)| *f == k)
                    .map(|(.., ids)| ids)
                    .unwrap_or_default();
                ids.retain(|i| i.starts_with("setting:") && i.contains(ID));
                !ids.is_empty()
            });
            say("plugins_card", format!("{there} {named} {clicked}"));
            say("plugins_settings", ids.join(" "));
            shot("plugins", on_main(move || pt::window_number(k)));
            on_main(move || pt::close(k));
        } else {
            say("plugins_card", "no Plugins window");
        }

        // Into the repository, as a person goes there; the branch comes to
        // the tab bar.
        on_main(move || testing::make_key(key));
        let prompt = wait(Duration::from_secs(30), || {
            window(key).is_some_and(|w| {
                w.rows.iter().any(|r| {
                    let r = r.trim_end();
                    r.ends_with('%') || r.ends_with('$') || r.ends_with('#')
                })
            })
        });
        say("prompt", prompt);
        // A wide window first: the window's own label takes up to 320
        // pixels of the room the strip gives to status items, and a
        // runner's computer name is long enough to fill that. The steps
        // below make it narrower again.
        let (x0, y0, w_before, h_before) = on_main(move || tw::frame_of(key));
        if w_before < 1500.0 {
            on_main(move || tw::move_window(key, x0, y0, 1500.0, h_before));
            std::thread::sleep(Duration::from_millis(500));
        }
        say(
            "wide",
            format!("{w_before} -> {}", on_main(move || tw::frame_of(key)).2),
        );
        say("strip_before", format!("{:?}", strip(key)));
        on_main(|| testing::type_line(&format!("cd {FOLDER}")));
        let mut shown = StripStatus::default();
        let marked = wait(Duration::from_secs(40), || {
            shown = strip(key);
            mark(&shown).is_some()
        });
        let icon = shown.pills.iter().any(|(_, icon)| icon == "Branch");
        say("mark", format!("{marked} {icon} {shown:?}"));
        shot("mark", win.number);

        // The entries in the menu of the pane and in the one beside "new
        // tab".
        if let Some((w, h, ..)) = on_main(move || testing::surface(key)) {
            let (x, y) = (f64::from(w) / 2.0, f64::from(h) / 2.0);
            menu("context_menu", move || {
                testing::click(key, x, y, true);
            });
        }
        match shown.new_tab_menu {
            Some((x, y)) => menu("new_tab_menu", move || {
                testing::click(key, x, y, false);
            }),
            None => say("new_tab_menu", "no button for it in the strip"),
        }

        // The screen: with its key (`kVK_ANSI_G` 0x05 with Control and
        // Option), by the entries' action, and with a press on the branch.
        on_main(move || testing::make_key(key));
        screen_from("by_key", key, || {
            on_main(|| testing::press(0x05, "g", CONTROL_OPTION));
        });
        screen_from("by_entry", key, || {
            on_main(move || pt::perform(key, &format!("{ID}.open")));
        });
        // The item settles after the tabs came and went (it may go and come
        // back): it is pressed once it stood still for longer than that, as
        // a person presses what they see.
        let mut stood: Option<((f64, f64), Instant)> = None;
        let still = wait(Duration::from_secs(30), || {
            match (mark(&strip(key)), stood) {
                (Some(at), Some((was, since))) if at == was => {
                    since.elapsed() >= Duration::from_secs(2)
                }
                (at, _) => {
                    stood = at.map(|at| (at, Instant::now()));
                    false
                }
            }
        });
        let mut press = testing::PillPress::default();
        screen_from("by_mark", key, || {
            press = on_main(move || testing::press_pill(key, BRANCH));
        });
        say("mark_press", format!("still={still} {press:?}"));
        say("strip_after", format!("{:?}", strip(key)));

        // The window made narrower step by step: before the branch has no
        // room at all, it is drawn cut, and still found by its tooltip.
        let (x, y, w0, h0) = on_main(move || tw::frame_of(key));
        let mut cut = String::from("false false never cut");
        let mut w = w0;
        while w > 200.0 {
            w -= 10.0;
            on_main(move || tw::move_window(key, x, y, w, h0));
            std::thread::sleep(Duration::from_millis(150));
            let s = strip(key);
            if let Some((_, label)) = s
                .drawn
                .iter()
                .find(|(whole, label)| whole == BRANCH && label != whole)
            {
                let parts = label.split_once('\u{2026}');
                let of_it =
                    parts.is_some_and(|(a, b)| BRANCH.starts_with(a) && BRANCH.ends_with(b));
                cut = format!("{of_it} {} width={w} {label:?}", mark(&s).is_some());
                break;
            }
        }
        say("mark_cut", cut);
        shot("mark_cut", win.number);
        on_main(move || tw::move_window(key, x, y, w0, h0));

        // The window shows a session, so closing it asks: Close is the
        // second button.
        pt::script_alert(pt::Scripted {
            press: 1,
            tick: false,
            field: None,
            shot: false,
        });
        testing::later(move || testing::close_window(key));
        let closed = wait(Duration::from_secs(30), || {
            on_main(testing::windows).is_empty()
        });
        say("window_closed", closed);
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

    /// A repository made by hand, on [`BRANCH`], before its first commit,
    /// with one file git does not know.
    fn repository(at: &Path) {
        let git = at.join(".git");
        for d in ["objects", "refs/heads"] {
            std::fs::create_dir_all(git.join(d)).expect("repository");
        }
        std::fs::write(git.join("HEAD"), format!("ref: refs/heads/{BRANCH}\n")).expect("HEAD");
        std::fs::write(
            git.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
        )
        .expect("config");
        std::fs::write(at.join("a-new-file"), "x\n").expect("file");
    }

    /// The keys of the settings the staged manifest declares.
    fn declared(manifest: &Path) -> Result<Vec<String>, String> {
        let text = std::fs::read(manifest).map_err(|e| format!("{}: {e}", manifest.display()))?;
        let m = crabitty_plugin_api::Manifest::parse(&text).map_err(|e| e.to_string())?;
        Ok(m.settings.into_iter().map(|s| s.key).collect())
    }

    fn parent() -> ExitCode {
        use std::os::unix::fs::PermissionsExt as _;
        let exe = std::env::current_exe().expect("this test");
        let deps = exe.parent().expect("deps").to_path_buf();
        let target = deps.parent().expect("target").to_path_buf();
        let cli = target.join(BINARY_NAME);
        let session = target.join(SESSION_BINARY_NAME);
        let tool = target.join(PLUGIN_TOOL_BINARY_NAME);
        for p in [&cli, &session, &tool] {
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
        let settings = match declared(&staged.join(ID).join("plugin.toml")) {
            Ok(s) => s,
            Err(e) => {
                println!("FAILED: the Repositories plugin is not staged beside the programs: {e}");
                return ExitCode::FAILURE;
            }
        };
        println!("OBSERVED: the manifest declares the settings {settings:?}");

        // The real path of the folder: that a location may be written
        // through a link is tested with the screen itself.
        let dir = std::fs::canonicalize("/tmp")
            .expect("/tmp")
            .join(format!("cmr-{}", std::process::id()));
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
        repository(&dir.join("home").join(FOLDER));
        let config = dir.join("config").join(DIR_NAME);
        std::fs::create_dir_all(&config).expect("config folder");
        std::fs::write(
            config.join("config.toml"),
            format!(
                "[plugin.\"{ID}\"]\nfolders = [\"{}\"]\ngithub = false\n",
                dir.join("home").display()
            ),
        )
        .expect("config");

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
            c.env("SMOKE_STEP", "repositories")
                .env("SMOKE_TOOL", &tool)
                .stdin(Stdio::null())
                .stderr(Stdio::inherit())
                .stdout(Stdio::piped());
            if let Some(s) = std::env::var_os("SMOKE_SHOTS") {
                c.env("SMOKE_SHOTS", s);
            }
            // Each line is printed as it comes, so a child that hangs
            // still shows how far it got.
            let mut child = c.spawn().expect("run the child");
            let mut lines: Vec<(String, String)> = Vec::new();
            if let Some(out) = child.stdout.take() {
                use std::io::BufRead as _;
                for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                    println!("child: {line}");
                    if let Some(l) = line.strip_prefix("smoke ") {
                        let (k, v) = l.split_once(' ').unwrap_or((l, ""));
                        lines.push((k.to_owned(), v.to_owned()));
                    }
                }
            }
            println!("child: exit {:?}", child.wait().ok().and_then(|s| s.code()));
            let g = |k: &str| get(&lines, k);
            check("the window opened", g("ready") == "true", g("ready"));
            // Broken, the plugin would not start in the window app on a Mac.
            check(
                "the Repositories plugin runs in the window's plugin host",
                g("host_plugins").starts_with("true "),
                g("host_plugins"),
            );
            // Broken, it could not be switched off or set up in the app.
            check(
                "the Plugins window shows Repositories in a card with a section of settings",
                g("plugins_card") == "true true true",
                g("plugins_card"),
            );
            let missing: Vec<&String> = settings
                .iter()
                .filter(|k| {
                    !g("plugins_settings")
                        .split(' ')
                        .any(|id| id.ends_with(&format!(".{k}")))
                })
                .collect();
            check(
                "every setting its manifest declares has a control there",
                !settings.is_empty() && missing.is_empty(),
                &format!("missing {missing:?} of {}", g("plugins_settings")),
            );
            // Broken, the branch of the folder a person works in would not
            // show, or without its icon.
            check(
                "the branch of the pane's repository shows in the tab bar with the branch icon",
                g("mark").starts_with("true true "),
                &format!("prompt={} {}", g("prompt"), g("mark")),
            );
            // Broken, the branch would vanish from a narrow window's tab
            // bar at once, or a cut one would not say its name.
            check(
                "a narrow window cuts the branch in the middle before it leaves it out",
                g("mark_cut").starts_with("true true "),
                g("mark_cut"),
            );
            // Broken, the menus would not offer the screen, or grey it.
            for (key, what) in [
                ("context_menu", "the menu of the pane"),
                ("new_tab_menu", "the menu beside \"new tab\""),
            ] {
                let v = g(key);
                let offered = v
                    .split('|')
                    .any(|i| i.contains("Repositories") && i.ends_with("=true"));
                check(
                    &format!("{what} offers Repositories"),
                    v.starts_with("true true ") && offered,
                    v,
                );
            }
            // Broken, the way in would open nothing, another program, or the
            // screen on another row than the pane's repository; or the tab
            // would stay behind when the screen is left.
            for (key, what) in [
                ("by_key", "Control+Option+G opens"),
                ("by_entry", "the entries' action opens"),
                ("by_mark", "a press on the branch opens"),
            ] {
                let press = if key == "by_mark" {
                    format!("\n    {}\n    after: {}", g("mark_press"), g("strip_after"))
                } else {
                    String::new()
                };
                check(
                    &format!("{what} the screen on the repository in a tab, which goes with it"),
                    g(key).starts_with("true true "),
                    &format!("{}{press}", g(key)),
                );
            }
            check(
                "the steps end and the window closes",
                g("window_closed") == "true"
                    && g("watchdog").is_empty()
                    && lines.iter().any(|(k, _)| k == "exiting"),
                &format!("closed={} {}", g("window_closed"), g("watchdog")),
            );
        }
        let _ = Command::new("kill")
            .args(["-TERM", &service.id().to_string()])
            .status();
        let _ = service.wait();
        if failed.is_empty() {
            let _ = std::fs::remove_dir_all(&dir);
            println!("all checks passed");
            ExitCode::SUCCESS
        } else {
            let log = std::fs::read_to_string(dir.join("service.log")).unwrap_or_default();
            println!("the session daemon said:\n{log}");
            println!("{} checks failed: {failed:?}", failed.len());
            ExitCode::FAILURE
        }
    }
}
