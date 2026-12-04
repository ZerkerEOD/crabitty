//! The window app's settings, appearance and window parts end to end on a
//! Mac: the settings window and the theme chooser, glass, "Option as
//! Meta", a window put back at its size and place with its kept text,
//! layout files from the command line, and a project's layout file
//! offered in a bar.
//!
//! Built as `tests/app.rs` is: a test of its own `main` (AppKit needs the
//! main thread), each step a child process of this executable with a
//! private root (home, every XDG folder and the runtime folder in a scratch
//! folder) and a private background session service. The child reports
//! `smoke <key> <value>` lines; the parent judges them.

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
    use std::time::{Duration, Instant, SystemTime};

    use crabitty_brand::{BINARY_NAME, DIR_NAME, SESSION_BINARY_NAME};
    use crabitty_shell_macos::testing::{self, WindowFacts};
    use crabitty_shell_macos::testing_windows as tw;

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
        crabitty_gui::install(&options);
        let events = crabitty_gui::events::install(None);
        crabitty_gui::connector::set_transport_events(Some(events));
        let step = step.to_owned();
        say("step", &step);
        // The layout commands reach the app through its single-instance
        // endpoint, as they reach the window app executable.
        let serving = step == "layouts" || step == "no_runtime";
        let driver = Box::new(move || {
            match step.as_str() {
                "settings" => settings(),
                "glass" => glass(),
                "meta" => meta(),
                "place_seed" => place_seed(),
                "place_back" => place_back(),
                "layouts" => layouts(),
                "no_runtime" => no_runtime(),
                "project" => project(),
                other => say("unknown_step", other),
            }
            say("exiting", "");
            testing::on_main(testing::finish);
        });
        if serving {
            testing::run_serving(options, driver)
        } else {
            testing::run(options, driver)
        }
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

    fn ready() -> Option<WindowFacts> {
        wait(Duration::from_secs(60), || {
            first().is_some_and(|w| (!w.session || w.laid_out) && at_prompt(&w))
        });
        first()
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

    fn close_all() {
        for w in windows() {
            let k = w.key;
            testing::on_main(move || testing::close_window(k));
        }
        let _ = wait(Duration::from_secs(10), || windows().is_empty());
    }

    /// Settings… on Command+comma, then the theme chooser.
    fn settings() {
        let Some(_) = ready() else {
            say("settings", "no window");
            return;
        };
        // Command+comma (`kVK_ANSI_Comma` 0x2B) through the menu bar.
        testing::on_main(|| testing::command_key(0x2B, ",", false));
        let open = wait(Duration::from_secs(15), || {
            testing::on_main(tw::settings_rows).0
        });
        let (_, rows) = testing::on_main(tw::settings_rows);
        say("settings_open", open);
        say("settings_rows", rows.len());
        say("settings_has_theme", rows.iter().any(|r| r == "theme"));
        testing::on_main(tw::open_themes);
        let want = crabitty_config::Sources::default().list_themes().len();
        let listed = wait(Duration::from_secs(30), || {
            testing::on_main(tw::themes_listed).1.len() == want
        });
        let (open, names) = testing::on_main(tw::themes_listed);
        say("themes_open", open);
        say(
            "themes_listed",
            format!("{listed} {} of {want}", names.len()),
        );
        if let Some(n) = names.get(1).cloned() {
            testing::on_main(move || tw::select_theme(&n));
            let drawn = wait(Duration::from_secs(10), || {
                !testing::on_main(tw::theme_sample).0.is_empty()
            });
            let (sample, _) = testing::on_main(tw::theme_sample);
            say("theme_sample", drawn && sample.contains("you@harbor"));
        }
        close_all();
    }

    /// `window.style = "glass"`: a see-through, blurred window drawn as
    /// glass.
    fn glass() {
        let Some(w) = ready() else {
            say("glass", "no window");
            return;
        };
        let key = w.key;
        let (translucent, blur, opaque, glass) = testing::on_main(move || tw::look_of(key));
        say(
            "glass",
            format!("translucent={translucent} blur={blur} opaque={opaque} glass={glass}"),
        );
        shot("glass", w.number);
        close_all();
    }

    /// `window.option_as_meta = "both"`: Option+F reaches the program as
    /// Escape and f.
    fn meta() {
        let Some(_) = ready() else {
            say("meta", "no window");
            return;
        };
        testing::on_main(|| testing::type_line("cat -v"));
        std::thread::sleep(Duration::from_millis(800));
        // `kVK_ANSI_F` (0x03) with the left Option key, typing "ƒ" as a US
        // layout would.
        let flags = (1u64 << 19) | 0x20;
        testing::on_main(move || testing::press(0x03, "\u{192}", flags));
        testing::on_main(|| testing::press(0x24, "\r", 0));
        let shown = wait(Duration::from_secs(10), || {
            first().is_some_and(|w| w.rows.iter().any(|r| r.contains("^[f")))
        });
        say("meta", shown);
        if !shown && let Some(w) = first() {
            say("meta_rows", w.rows.join(" | "));
        }
        // Control+D (`kVK_ANSI_D` 0x02) ends `cat`; the prompt comes back.
        testing::on_main(|| testing::press(0x02, "\u{4}", 1 << 18));
        let _ = wait(Duration::from_secs(10), || {
            first().is_some_and(|w| at_prompt(&w))
        });
        close_all();
    }

    /// The newest change of a file of the kept text, if there is one.
    fn kept_written(state: Option<&Path>) -> Option<SystemTime> {
        let dir = state?.join(crabitty_core::kept_text::FOLDER);
        std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .filter_map(|e| e.metadata().ok()?.modified().ok())
            .max()
    }

    /// The first start: a plain window moved and sized, with text, recorded;
    /// then the process ends as a crash would.
    ///
    /// A pane's text is written when the window is first recorded (before
    /// anything was typed) and then at most once every
    /// `kept_text::SAVE_INTERVAL`: the crash comes after the write that
    /// holds the typed line, as a crash a minute after it would.
    fn place_seed() {
        let Some(w) = ready() else {
            say("seed", "no window");
            return;
        };
        let key = w.key;
        testing::on_main(|| testing::type_line("echo kept77"));
        let shown = wait(Duration::from_secs(20), || {
            first().is_some_and(|w| w.rows.iter().any(|r| r.trim() == "kept77"))
        });
        let since = SystemTime::now();
        testing::on_main(move || tw::move_window(key, 180.0, 140.0, 720.0, 430.0));
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .map(|d| d.join(DIR_NAME));
        let has = |sub: &str| {
            state.as_ref().is_some_and(|d| {
                std::fs::read_dir(d.join(sub)).is_ok_and(|mut e| e.next().is_some())
            })
        };
        let recorded = wait(Duration::from_secs(40), || {
            has("windows") && has(crabitty_core::kept_text::FOLDER)
        });
        let limit = crabitty_core::kept_text::SAVE_INTERVAL + Duration::from_secs(20);
        let saved = wait(limit, || {
            kept_written(state.as_deref()).is_some_and(|t| t > since)
        });
        // The record of the new place a moment later.
        std::thread::sleep(Duration::from_secs(3));
        let (x, y, fw, fh) = testing::on_main(move || tw::frame_of(key));
        say("seed_recorded", recorded);
        say("seed_text", format!("{shown} {saved}"));
        say("seed_frame", format!("{x} {y} {fw} {fh}"));
        std::process::exit(0);
    }

    /// The start after the crash: the window back at its place and size,
    /// with its text.
    fn place_back() {
        let back = wait(Duration::from_secs(60), || {
            first().is_some_and(|w| w.rows.iter().any(|r| r.contains("kept77")))
        });
        say("back_text", back);
        if let Some(w) = first() {
            let key = w.key;
            let (x, y, fw, fh) = testing::on_main(move || tw::frame_of(key));
            say("back_frame", format!("{x} {y} {fw} {fh}"));
            say("back_windows", windows().len());
            say("back_session", w.session);
            // Why a window that was to be a session is an ordinary one.
            say("back_fell_back", w.fell_back.as_deref().unwrap_or("-"));
            say("back_banner", w.banner.as_deref().unwrap_or("-"));
            if !back {
                say("back_rows", w.rows.join(" | "));
            }
        }
        close_all();
    }

    /// `layout save` and `layout apply` from the command line reach the
    /// running app.
    fn layouts() {
        let Some(_) = ready() else {
            say("layouts", "no window");
            return;
        };
        let (code, out, err) = cli(&["layout", "save", "two"]);
        say("layout_save", format!("exit={code} {out} {err}"));
        let (code, out, err) = cli(&["layout", "apply", "two", "--json"]);
        say("layout_apply", format!("exit={code} {out} {err}"));
        let two = wait(Duration::from_secs(30), || windows().len() >= 2);
        say("layout_windows", format!("{two} {}", windows().len()));
        close_all();
    }

    /// Without `XDG_RUNTIME_DIR`, as a Mac has it: the app's endpoint is in
    /// the state folder, a second launch joins this app (a second window,
    /// no second app) and `layout save` reaches it.
    fn no_runtime() {
        let Some(_) = ready() else {
            say("no_runtime", "no window");
            return;
        };
        say("runtime_set", std::env::var_os("XDG_RUNTIME_DIR").is_some());
        let endpoint = crabitty_ipc::endpoint().ok();
        say(
            "endpoint",
            format!(
                "{} {}",
                endpoint
                    .as_ref()
                    .is_some_and(|p| std::fs::symlink_metadata(p).is_ok()),
                endpoint
                    .as_ref()
                    .map_or_else(String::new, |p| p.display().to_string())
            ),
        );
        // The launcher with no arguments, as a second start from a shell or
        // the Finder. Joined, it asks this app for a window and ends; not
        // joined, it would start an app of its own, which is ended here.
        let joined = match std::env::var_os("SMOKE_CLI") {
            Some(bin) => match Command::new(bin).stdin(Stdio::null()).spawn() {
                Ok(mut c) => {
                    let end = Instant::now() + Duration::from_secs(20);
                    let mut status = None;
                    while Instant::now() < end {
                        if let Ok(Some(s)) = c.try_wait() {
                            status = s.code();
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    if status.is_none() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    format!("exit={status:?}")
                }
                Err(e) => format!("not started: {e}"),
            },
            None => "SMOKE_CLI is not set".to_owned(),
        };
        let two = wait(Duration::from_secs(30), || windows().len() >= 2);
        say(
            "second_launch",
            format!("{joined} {two} {}", windows().len()),
        );
        let (code, out, err) = cli(&["layout", "save", "mac"]);
        say("no_runtime_save", format!("exit={code} {out} {err}"));
        close_all();
    }

    /// A window that opens in a project folder with a layout file offers it.
    fn project() {
        let Some(_) = ready() else {
            say("project", "no window");
            return;
        };
        let shown = wait(Duration::from_secs(30), || {
            !testing::on_main(tw::project_bar).is_empty()
        });
        say("project_bar", shown);
        say(
            "project_text",
            testing::on_main(tw::project_bar).join(" | "),
        );
        if let Some(w) = first() {
            shot("project", w.number);
        }
        close_all();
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
            use std::os::unix::fs::PermissionsExt as _;
            let dir = PathBuf::from(format!("/tmp/cmw-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("make the private root");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .expect("private root mode");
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
                std::fs::create_dir_all(&p).expect("make the private folders");
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700))
                    .expect("private folder mode");
                env.push((var.to_owned(), p.display().to_string()));
            }
            Root { dir, env }
        }

        /// Every process of this root runs without `XDG_RUNTIME_DIR`, as on
        /// a Mac.
        fn without_runtime(mut self) -> Root {
            self.env.retain(|(k, _)| k != "XDG_RUNTIME_DIR");
            self
        }

        /// Writes the configuration file.
        fn config(&self, text: &str) {
            let d = self.dir.join("config").join(DIR_NAME);
            std::fs::create_dir_all(&d).expect("config folder");
            // Closing a window never asks: a question would wait for a
            // person.
            let text = format!("{text}\n[sessions]\non_close = \"close\"\n");
            std::fs::write(d.join("config.toml"), text).expect("config");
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

    /// The longest a child may run.
    const CHILD_LIMIT: Duration = Duration::from_secs(150);

    fn run_child(root: &Root, step: &str, cli: &Path) -> Vec<(String, String)> {
        let exe = std::env::current_exe().expect("this test");
        let mut c = root.command(&exe);
        c.env("SMOKE_STEP", step)
            .env("SMOKE_CLI", cli)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit());
        if let Some(s) = std::env::var_os("SMOKE_SHOTS") {
            c.env("SMOKE_SHOTS", s);
        }
        let started = Instant::now();
        c.stdout(Stdio::piped());
        let mut child = c.spawn().expect("run the child");
        let mut stdout = child.stdout.take().expect("the child's output");
        let reader = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = std::io::Read::read_to_string(&mut stdout, &mut text);
            text
        });
        // A child that hangs (a question nobody answers) is ended, so one
        // step cannot hold up the others.
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s.code(),
                Ok(None) if started.elapsed() > CHILD_LIMIT => {
                    let _ = child.kill();
                    let _ = child.wait();
                    println!("child {step}: ended after {CHILD_LIMIT:?}");
                    break None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(200)),
                Err(_) => break None,
            }
        };
        let text = reader.join().unwrap_or_default();
        println!(
            "child {step}: exit {status:?} after {:?}\n{text}",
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
        (service, ok)
    }

    fn stop_service(mut service: std::process::Child) {
        let _ = Command::new("kill")
            .args(["-TERM", &service.id().to_string()])
            .status();
        let _ = service.wait();
    }

    /// Runs `steps` in a fresh root with `config` and a private service.
    fn scenario(
        bins: &Bins,
        checks: &mut Checks,
        tag: &str,
        config: &str,
        steps: &[&str],
    ) -> Vec<Vec<(String, String)>> {
        let steps: Vec<(&str, &str)> = steps.iter().map(|s| (*s, config)).collect();
        scenario_steps(bins, checks, tag, &steps)
    }

    /// Runs each step in one fresh root with a private service, the
    /// configuration file written with the step's text before it starts.
    fn scenario_steps(
        bins: &Bins,
        checks: &mut Checks,
        tag: &str,
        steps: &[(&str, &str)],
    ) -> Vec<Vec<(String, String)>> {
        let root = if tag == "norun" {
            Root::new(tag).without_runtime()
        } else {
            Root::new(tag)
        };
        let home = root.dir.join("home").display().to_string();
        let config_of = |text: &str| text.replace("@HOME@", &home);
        if let Some((_, first)) = steps.first() {
            root.config(&config_of(first));
        }
        if tag == "proj" {
            let d = root
                .dir
                .join("home")
                .join("proj")
                .join(format!(".{DIR_NAME}"));
            std::fs::create_dir_all(&d).expect("project folder");
            std::fs::write(d.join("layout.toml"), "version = 1\n\n[[window]]\n")
                .expect("layout file");
        }
        let (service, up) = start_service(&root, bins);
        checks.check(
            &format!("the service of {tag} answers"),
            up,
            "ls never succeeded",
        );
        let out = if up {
            steps
                .iter()
                .map(|(s, config)| {
                    root.config(&config_of(config));
                    run_child(&root, s, &bins.cli)
                })
                .collect()
        } else {
            Vec::new()
        };
        stop_service(service);
        out
    }

    fn close_to(a: f64, b: f64) -> bool {
        (a - b).abs() <= 2.0
    }

    fn numbers(s: &str) -> Vec<f64> {
        s.split_whitespace()
            .filter_map(|v| v.parse().ok())
            .collect()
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

        let out = scenario(&bins, &mut checks, "set", "", &["settings"]);
        if let Some(l) = out.first() {
            checks.check(
                "Command+comma opens the settings window with the appearance rows",
                get(l, "settings_open") == "true"
                    && get(l, "settings_has_theme") == "true"
                    && get(l, "settings_rows").parse::<usize>().unwrap_or(0) > 3,
                &format!(
                    "open={} rows={} theme={}",
                    get(l, "settings_open"),
                    get(l, "settings_rows"),
                    get(l, "settings_has_theme")
                ),
            );
            checks.check(
                "the theme chooser lists every bundled theme",
                get(l, "themes_open") == "true" && get(l, "themes_listed").starts_with("true"),
                &format!("open={} {}", get(l, "themes_open"), get(l, "themes_listed")),
            );
            checks.check(
                "a selected theme's sample is drawn",
                get(l, "theme_sample") == "true",
                get(l, "theme_sample"),
            );
        }

        let out = scenario(
            &bins,
            &mut checks,
            "glass",
            "[window]\nstyle = \"glass\"\n",
            &["glass"],
        );
        if let Some(l) = out.first() {
            let g = get(l, "glass");
            checks.check(
                "a glass window is see-through, blurred and drawn as glass",
                g == "translucent=true blur=true opaque=false glass=true",
                g,
            );
        }

        let out = scenario(
            &bins,
            &mut checks,
            "meta",
            "[window]\noption_as_meta = \"both\"\n",
            &["meta"],
        );
        if let Some(l) = out.first() {
            checks.check(
                "with Option as Meta, Option+F reaches the program as Escape and f",
                get(l, "meta") == "true",
                get(l, "meta_rows"),
            );
        }

        // A plain window (new windows are not kept running) comes back as a
        // plain window. The seed waits more than a minute with no session:
        // the scenario's service must not end when idle meanwhile (the test
        // executable has no session executable beside it to start another,
        // as the app has).
        let plain = "[restore]\nafter_crash = \"restore\"\nplacement = \"full\"\npersist_scrollback = true\n\
             [sessiond]\ndefault_persistent = false\nexit_when_idle = \"0s\"\n";
        let out = scenario(
            &bins,
            &mut checks,
            "place",
            plain,
            &["place_seed", "place_back"],
        );
        if let [seed, back] = out.as_slice() {
            let s = numbers(get(seed, "seed_frame"));
            let b = numbers(get(back, "back_frame"));
            checks.check(
                "a moved and resized window is recorded with its text",
                get(seed, "seed_recorded") == "true" && get(seed, "seed_text") == "true true",
                &format!(
                    "recorded={} text shown, then written={} frame={}",
                    get(seed, "seed_recorded"),
                    get(seed, "seed_text"),
                    get(seed, "seed_frame")
                ),
            );
            checks.check(
                "after a crash it comes back with its text above the prompt",
                get(back, "back_text") == "true" && get(back, "back_session") == "false",
                &format!(
                    "text={} session={} rows: {}",
                    get(back, "back_text"),
                    get(back, "back_session"),
                    get(back, "back_rows")
                ),
            );
            checks.check(
                "it comes back at its place and size",
                s.len() == 4
                    && b.len() == 4
                    && close_to(s[0], b[0])
                    && close_to(s[1], b[1])
                    && (s[2] - b[2]).abs() <= 24.0
                    && (s[3] - b[3]).abs() <= 40.0,
                &format!("seed {:?} back {:?}", s, b),
            );
        }

        // The same plain window brought back while new windows are kept
        // running: it becomes a session of the service, and its text travels
        // with it to be shown above the session's first prompt.
        let kept = "[restore]\nafter_crash = \"restore\"\nplacement = \"full\"\npersist_scrollback = true\n\
             [sessiond]\ndefault_persistent = true\nexit_when_idle = \"0s\"\n";
        let out = scenario_steps(
            &bins,
            &mut checks,
            "kept",
            &[("place_seed", plain), ("place_back", kept)],
        );
        if let [seed, back] = out.as_slice() {
            checks.check(
                "a window whose text is written is recorded again",
                get(seed, "seed_recorded") == "true" && get(seed, "seed_text") == "true true",
                &format!(
                    "recorded={} text shown, then written={}",
                    get(seed, "seed_recorded"),
                    get(seed, "seed_text")
                ),
            );
            let as_session =
                get(back, "back_text") == "true" && get(back, "back_session") == "true";
            checks.check(
                "after a crash it comes back as a session with its text above the prompt",
                as_session,
                &format!(
                    "text={} session={} fell back: {} notice: {} rows: {}",
                    get(back, "back_text"),
                    get(back, "back_session"),
                    get(back, "back_fell_back"),
                    get(back, "back_banner"),
                    get(back, "back_rows")
                ),
            );
            if !as_session {
                let log = PathBuf::from(format!("/tmp/cmw-kept-{}", std::process::id()))
                    .join("service.log");
                let text = std::fs::read_to_string(log).unwrap_or_default();
                let lines: Vec<&str> = text.lines().collect();
                println!("SERVICE LOG (kept, last lines):");
                for l in &lines[lines.len().saturating_sub(40)..] {
                    println!("    {l}");
                }
            }
        }

        let out = scenario(&bins, &mut checks, "lay", "", &["layouts"]);
        if let Some(l) = out.first() {
            checks.check(
                "layout save and layout apply reach the running app",
                get(l, "layout_save").starts_with("exit=0")
                    && get(l, "layout_apply").starts_with("exit=0")
                    && get(l, "layout_windows").starts_with("true"),
                &format!(
                    "{} / {} / {}",
                    get(l, "layout_save"),
                    get(l, "layout_apply"),
                    get(l, "layout_windows")
                ),
            );
        }

        let out = scenario(&bins, &mut checks, "norun", "", &["no_runtime"]);
        if let Some(l) = out.first() {
            checks.check(
                "without a runtime folder the app serves its endpoint in the state folder",
                get(l, "runtime_set") == "false" && get(l, "endpoint").starts_with("true "),
                &format!(
                    "set={} endpoint={}",
                    get(l, "runtime_set"),
                    get(l, "endpoint")
                ),
            );
            checks.check(
                "without a runtime folder a second launch joins the running app",
                get(l, "second_launch").starts_with("exit=Some(0) true"),
                get(l, "second_launch"),
            );
            checks.check(
                "without a runtime folder layout save reaches the running app",
                get(l, "no_runtime_save").starts_with("exit=0"),
                get(l, "no_runtime_save"),
            );
        }

        let out = scenario(
            &bins,
            &mut checks,
            "proj",
            "[shell]\nworking_directory = \"@HOME@/proj\"\n[layouts]\noffer_project = true\n",
            &["project"],
        );
        if let Some(l) = out.first() {
            checks.check(
                "a window in a project folder offers its layout file in a bar",
                get(l, "project_bar") == "true" && get(l, "project_text").contains("layout.toml"),
                get(l, "project_text"),
            );
        }

        if checks.failed.is_empty() {
            println!("all checks passed");
            ExitCode::SUCCESS
        } else {
            println!("{} checks failed: {:?}", checks.failed.len(), checks.failed);
            ExitCode::FAILURE
        }
    }
}
