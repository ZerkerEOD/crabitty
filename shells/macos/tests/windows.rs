//! The window app's settings, appearance and window parts end to end on a
//! Mac: the settings window and the theme chooser, glass, "Option as
//! Meta", a window put back at its size and place with its kept text,
//! layout files from the command line, a project's layout file offered in
//! a bar, a session daemon from an older build offered an update in a bar
//! while the window goes on working, and (`parts`) the status bar in a
//! window, the right-click menu
//! and the label's menu read from the built menus, the menu bar, the help
//! window with its key sheet and filter, and the key bindings and the
//! status bar's lists in Settings, each edit read back from the
//! configuration file, and (`rows`) the rows of the real Settings window
//! as this system has them: no row of another system, the notes of a
//! glass window, why a Reset is off, Open Config File filling a short
//! file, and a cursor shape chosen in Settings drawn by the window, and
//! (`moves_plain`, `moves_sessions`, `drag`) tabs moved between two windows
//! by the menu bar's action and by a drag, with the menu bar's moving items
//! greyed where they cannot run, and (`pointer_focus`) the pane under
//! the pointer taking the focus, guarded against a still pointer, and the
//! first press in a pane without the focus selecting at once.
//!
//! Built as `tests/app.rs` is: a test of its own `main` (AppKit needs the
//! main thread), each step a child process of this executable with a
//! private root (home, every XDG folder and the runtime folder in a scratch
//! folder) and a private session daemon. The child reports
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
    use crabitty_shell_macos::pages_testing::{self as pt, Scripted};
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
                "older" => older(),
                "parts" => parts(),
                "rows" => rows(),
                "moves_plain" => moves(false),
                "moves_sessions" => moves(true),
                "drag" => drag(),
                "pointer_focus" => pointer_focus(),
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
        // The app answers a second launch within a second, or says that
        // the window was not confirmed and may still open. This
        // step is about the join, so the launch waits until the main thread
        // answers at once: not in the middle of the first window's start.
        let mut quick = 0;
        let calm = wait(Duration::from_secs(20), || {
            let t = Instant::now();
            testing::on_main(|| ());
            if t.elapsed() < Duration::from_millis(30) {
                quick += 1;
            } else {
                quick = 0;
            }
            quick >= 3
        });
        say("main_calm", calm);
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

    /// A window that opens as a session of a session daemon from an older
    /// build offers to update the daemon in a bar, and goes on working
    /// after the bar showed.
    fn older() {
        // The bar comes with the daemon's first word, before the session
        // is laid out.
        let shown = wait(Duration::from_secs(60), || {
            !testing::on_main(tw::offer_bars).is_empty()
        });
        say("older_bar", shown);
        say("older_text", testing::on_main(tw::offer_bars).join(" | "));
        // After the bar: the window is the session, laid out, at its
        // prompt.
        let window = ready();
        say(
            "older_window",
            match &window {
                Some(w) => format!(
                    "session={} laid_out={} prompt={}",
                    w.session,
                    w.laid_out,
                    at_prompt(w)
                ),
                None => "none".to_owned(),
            },
        );
        if let Some(w) = &window {
            shot("older", w.number);
        }
        // "Not now" takes the bar away and leaves the window.
        let clicked = testing::on_main(|| tw::offer_click("Not now"));
        let gone = wait(Duration::from_secs(10), || {
            testing::on_main(tw::offer_bars).is_empty()
        });
        say(
            "older_not_now",
            format!(
                "clicked={clicked} gone={gone} window={}",
                first().is_some_and(|w| w.session && w.laid_out)
            ),
        );
        close_all();
    }

    // ------------------------------------------------------------ parts

    /// With `SMOKE_SHOTS` set: a picture of the whole screen there (a menu
    /// is not a window of its own to take).
    fn shot_screen(name: &str) {
        let Some(dir) = std::env::var_os("SMOKE_SHOTS") else {
            return;
        };
        let _ = std::fs::create_dir_all(&dir);
        let path = Path::new(&dir).join(format!("{name}.png"));
        let ok = Command::new("screencapture")
            .arg("-x")
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        say(&format!("shot_{name}"), ok);
    }

    /// The test's configuration file.
    fn config_path() -> Option<PathBuf> {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .map(|d| d.join(DIR_NAME).join("config.toml"))
    }

    fn config_text() -> String {
        config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default()
    }

    /// Writes the configuration file and has the window read it again.
    fn reconfigure(key: u64, text: &str) {
        if let Some(p) = config_path() {
            let _ = std::fs::write(p, text);
        }
        testing::on_main(move || pt::perform(key, "reload_config"));
    }

    /// The surface of window `key`: (width, height, grid rows, a bar at
    /// the top, a bar at the bottom).
    fn surface(key: u64) -> Option<(u32, u32, u16, bool, bool)> {
        testing::on_main(move || testing::surface(key))
    }

    fn surface_text(s: Option<(u32, u32, u16, bool, bool)>) -> String {
        s.map_or_else(
            || "none".to_owned(),
            |(w, h, rows, top, bottom)| format!("{w} {h} {rows} {top} {bottom}"),
        )
    }

    /// Opens a menu with `open` (on the main thread, later: the menu holds
    /// it until it closes), waits for it, takes a picture, lets the
    /// scripted close go on and waits until it closed; the menu read back.
    fn menu_opened_by(name: &str, open: impl FnOnce() + Send + 'static) -> Option<pt::MenuShown> {
        let n = pt::menus_shown().len();
        pt::script_menu_close(true);
        testing::later(open);
        let seen = wait(Duration::from_secs(15), || pt::menus_shown().len() > n);
        if seen {
            std::thread::sleep(Duration::from_millis(300));
            shot_screen(name);
        }
        pt::shot_taken();
        let closed = wait(Duration::from_secs(20), || {
            pt::menus_shown().get(n).is_some_and(|m| m.closed)
        });
        say(&format!("{name}_closed"), format!("{seen} {closed}"));
        pt::menus_shown().get(n).cloned()
    }

    fn menu_text(m: Option<&pt::MenuShown>) -> String {
        m.map_or_else(|| "none".to_owned(), |m| m.items.join("|"))
    }

    /// The parts of a window this program added last: the status bar, the
    /// menus, the help window, the key bindings and the status bar's lists
    /// in Settings.
    fn parts() {
        let Some(w) = ready() else {
            say("parts", "no window");
            return;
        };
        let key = w.key;

        // ---- the status bar at the bottom (`[status_bar] show =
        // "bottom"` in the configuration), then off, then on again.
        let with_bar = surface(key);
        say("bar_surface", surface_text(with_bar));
        say("bar_window", format!("{} {}", w.rows.len(), w.session));
        shot("status-bar", w.number);
        let base = config_text();
        let off = base.replace("show = \"bottom\"", "show = \"off\"");
        reconfigure(key, &off);
        let rows_with = with_bar.map_or(0, |s| s.2);
        wait(Duration::from_secs(15), || {
            surface(key).is_some_and(|s| !s.4)
        });
        // The rows settle after the band changed.
        std::thread::sleep(Duration::from_millis(500));
        say("nobar_surface", surface_text(surface(key)));
        reconfigure(key, &base);
        wait(Duration::from_secs(15), || {
            surface(key).is_some_and(|s| s.2 == rows_with && s.4)
        });
        say("bar_again_surface", surface_text(surface(key)));

        // ---- the right-click menu in the pane, opened as a Mac's own
        // right click (Control with a click), read from the built menu.
        let (cx, cy) = with_bar.map_or((200.0, 200.0), |s| {
            (f64::from(s.0) / 2.0, f64::from(s.1) / 2.0)
        });
        let menu = menu_opened_by("context-menu", move || {
            let b = testing::click(key, cx, cy, true);
            say("context_button", format!("{b:?}"));
        });
        say("context_menu", menu_text(menu.as_ref()));

        // ---- the label's menu: with two tabs the strip shows the label.
        testing::on_main(|| testing::command_key(0x11, "t", false));
        wait(Duration::from_secs(20), || {
            first().is_some_and(|w| w.tabs == 2)
        });
        std::thread::sleep(Duration::from_millis(500));
        let point = testing::on_main(move || testing::label_point(key));
        say("label_point", format!("{point:?}"));
        if let Some((x, y, _)) = point {
            let menu = menu_opened_by("label-menu", move || {
                let b = testing::click(key, x, y, false);
                say("label_button", format!("{b:?}"));
            });
            say("label_menu", menu_text(menu.as_ref()));
        }

        // ---- the menu bar as AppKit holds it.
        let bar = testing::on_main(tw::menu_bar);
        say(
            "menu_bar",
            bar.iter()
                .map(|(t, items)| format!("{t}: {}", items.join("|")))
                .collect::<Vec<_>>()
                .join(" / "),
        );

        // ---- the help window from the action, its filter, and Escape.
        testing::on_main(move || pt::perform(key, "open_help"));
        let open = wait(Duration::from_secs(15), || {
            testing::on_main(tw::help_facts).is_some_and(|f| f.open && !f.key_lines.is_empty())
        });
        let facts = testing::on_main(tw::help_facts).unwrap_or_default();
        say("help_open", open);
        say("help_parts", facts.parts.join("|"));
        say("help_part", &facts.part);
        say("help_lines", facts.key_lines.len());
        say(
            "help_sample",
            facts
                .key_lines
                .iter()
                .take(6)
                .map(|(what, keys)| format!("{what}={keys}"))
                .collect::<Vec<_>>()
                .join("|"),
        );
        shot("help", facts.number);
        let all = facts.key_lines.len();
        testing::on_main(|| tw::help_type_filter("tab"));
        let narrowed = wait(Duration::from_secs(10), || {
            testing::on_main(tw::help_facts)
                .is_some_and(|f| !f.key_lines.is_empty() && f.key_lines.len() < all)
        });
        let facts = testing::on_main(tw::help_facts).unwrap_or_default();
        say(
            "help_filtered",
            format!(
                "{narrowed} {} of {all} filter={} {}",
                facts.key_lines.len(),
                facts.filter,
                facts
                    .key_lines
                    .iter()
                    .map(|(what, keys)| format!("{what}={keys}"))
                    .collect::<Vec<_>>()
                    .join("|")
            ),
        );
        shot("help-filtered", facts.number);
        testing::on_main(tw::help_press_escape);
        let by_escape = wait(Duration::from_secs(3), || {
            testing::on_main(tw::help_facts).is_some_and(|f| !f.open)
        });
        let by_button = !by_escape && {
            testing::on_main(tw::help_click_close);
            wait(Duration::from_secs(3), || {
                testing::on_main(tw::help_facts).is_some_and(|f| !f.open)
            })
        };
        say(
            "help_closed",
            if by_escape {
                "escape"
            } else if by_button {
                "button"
            } else {
                "no"
            },
        );

        // ---- Settings, key bindings: the list, "Add a key" and a recorded
        // chord written to `[keybinds]`.
        testing::on_main(tw::open_settings);
        let open = wait(Duration::from_secs(15), || {
            testing::on_main(tw::settings_rows).0
        });
        say("settings_open", open);
        let page = testing::on_main(|| tw::settings_page("keybinds"));
        let texts = || testing::on_main(tw::settings_texts);
        let listed = wait(Duration::from_secs(10), || {
            texts().0.iter().any(|t| t == "[Add a key]")
        });
        let (shown, _) = texts();
        fn count(shown: &[String], t: &str) -> usize {
            shown.iter().filter(|x| *x == t).count()
        }
        say(
            "keys_page",
            format!(
                "{page} {listed} add={} type={} reset={} heading={} new_tab={}",
                count(&shown, "[Add a key]"),
                count(&shown, "[Type it\u{2026}]"),
                count(&shown, "[Reset]"),
                shown.iter().any(|t| t == "Keys in the window"),
                shown.iter().any(|t| t == "New Tab")
            ),
        );
        shot("settings-keys", testing::on_main(tw::settings_number));
        let at = shown.iter().position(|t| t == "New Tab");
        let nth = at.map(|i| count(&shown[..i], "[Add a key]"));
        say("keys_row", format!("{at:?} {nth:?}"));
        if let Some(nth) = nth {
            let clicked = testing::on_main(move || tw::settings_click("Add a key", nth));
            let recording = wait(Duration::from_secs(10), || {
                texts()
                    .0
                    .iter()
                    .any(|t| t == "[Press the keys, or Escape to stop.]")
            });
            say("keys_recording", format!("{clicked} {recording}"));
            // Should the key be taken already, the question to take it is
            // answered with its first button (take it).
            let alerts = pt::alerts_shown().len();
            pt::script_alert(Scripted {
                press: 0,
                tick: false,
                field: None,
                shot: false,
            });
            // Control+Shift+J (`kVK_ANSI_J` 0x26).
            let flags = (1u64 << 18) | (1u64 << 17);
            testing::on_main(move || tw::settings_post_key(0x26, "J", flags));
            let written = wait(Duration::from_secs(15), || {
                let c = config_text();
                c.contains("[keybinds]") && c.contains("new_tab")
            });
            let shown_yours = wait(Duration::from_secs(10), || {
                texts().0.iter().any(|t| t.contains("(yours)"))
            });
            let (after, line) = texts();
            let row: Vec<String> = after
                .iter()
                .skip_while(|t| *t != "New Tab")
                .take(8)
                .cloned()
                .collect();
            say("keys_written", written);
            say("keys_shown", format!("{shown_yours} {}", row.join("|")));
            say("keys_line", line);
            say(
                "keys_question",
                pt::alerts_shown().len().saturating_sub(alerts),
            );
            say("keys_config", config_text());
        }

        // ---- Settings, the status bar's lists: one item removed.
        let page = testing::on_main(|| tw::settings_page("status_bar"));
        let listed = wait(Duration::from_secs(10), || {
            texts().0.iter().any(|t| t == "[Remove]")
        });
        let (shown, _) = texts();
        let removes = count(&shown, "[Remove]");
        say(
            "bar_page",
            format!(
                "{page} {listed} remove={removes} up={} down={} add={} {}",
                count(&shown, "[Up]"),
                count(&shown, "[Down]"),
                count(&shown, "[Add]"),
                shown.join("|")
            ),
        );
        shot("settings-status-bar", testing::on_main(tw::settings_number));
        let before = config_text();
        let clicked = testing::on_main(|| tw::settings_click("Remove", 0));
        let written = wait(Duration::from_secs(15), || {
            let c = config_text();
            c != before && ["left", "center", "right"].iter().any(|k| c.contains(k))
        });
        let fewer = wait(Duration::from_secs(10), || {
            count(&texts().0, "[Remove]") == removes.saturating_sub(1)
        });
        say("bar_removed", format!("{clicked} {written} {fewer}"));
        say("bar_config", config_text());
        close_all();
    }

    // ----------------------------------------------------------- moves

    /// The titles of the menu bar's moving items.
    const MOVE_TITLES: [&str; 4] = [
        "Move Pane to New Tab",
        "Move Pane to Tab\u{2026}",
        "Move Pane to Window\u{2026}",
        "Move Tab to Window\u{2026}",
    ];

    /// The Shell menu's moving items as AppKit shows them after validating
    /// them: `title=enabled:tooltip`, joined by `|`.
    fn shell_moves() -> String {
        let bar = testing::on_main(tw::menu_bar_states);
        let Some((_, items)) = bar.iter().find(|(t, _)| t == "Shell") else {
            return "no Shell menu".to_owned();
        };
        MOVE_TITLES
            .iter()
            .map(|want| {
                items.iter().find(|(t, _, _)| t == want).map_or_else(
                    || format!("{want}=missing"),
                    |(t, enabled, tip)| format!("{t}={enabled}:{tip}"),
                )
            })
            .collect::<Vec<_>>()
            .join("|")
    }

    /// Whether process `pid` runs.
    fn alive(pid: Option<u32>) -> bool {
        pid.is_some_and(|p| {
            Command::new("kill")
                .args(["-0", &p.to_string()])
                .status()
                .is_ok_and(|s| s.success())
        })
    }

    /// The window `key`, as read now.
    fn window_of(key: u64) -> Option<WindowFacts> {
        windows().into_iter().find(|w| w.key == key)
    }

    /// Ready means at a prompt, and laid out for a session window.
    fn settled(w: &WindowFacts) -> bool {
        (!w.session || w.laid_out) && at_prompt(w)
    }

    /// A second tab in window `key`, then a second window: their keys, or
    /// `None` with what went wrong said.
    fn two_windows(key: u64, name: &str) -> Option<u64> {
        testing::on_main(move || pt::perform(key, "new_tab"));
        let tabs = wait(Duration::from_secs(30), || {
            window_of(key).is_some_and(|w| w.tabs == 2 && settled(&w))
        });
        testing::on_main(move || pt::perform(key, "new_window"));
        let second = wait(Duration::from_secs(60), || {
            let w = windows();
            w.len() == 2 && w.iter().all(settled)
        });
        let other = windows().into_iter().find(|w| w.key != key).map(|w| w.key);
        say(
            &format!("{name}_setup"),
            format!("tabs={tabs} second={second} other={other:?}"),
        );
        other
    }

    /// Moving a tab to another window by the menu bar's action, between two
    /// ordinary windows (`sessions` false) or two session windows: the
    /// menu bar's items greyed while the window is alone, the tab moved with
    /// its pane running, then a window's only tab taking the whole window
    /// along.
    ///
    /// Broken, this shows the moving items missing from the menu bar or
    /// offered where they cannot run, a tab that stays where it was or
    /// arrives without its running program (the shell's hand-over to the
    /// other window failing), or an emptied window left open.
    fn moves(sessions: bool) {
        let name = if sessions { "mvs" } else { "mvp" };
        let Some(a) = ready() else {
            say(name, "no window");
            return;
        };
        let ak = a.key;
        say(&format!("{name}_kind"), format!("session={}", a.session));
        // One window of one tab and one pane: every moving item greyed,
        // each with its reason.
        say(&format!("{name}_alone"), shell_moves());
        let Some(bk) = two_windows(ak, name) else {
            return;
        };
        // The window with the keyboard (the new one, one tab and one pane)
        // can go to the other window, but has no pane or tab to spare.
        say(&format!("{name}_two"), shell_moves());
        let before = window_of(ak).unwrap_or_default();
        let b_before = window_of(bk).unwrap_or_default();
        testing::on_main(move || pt::perform(ak, "move_tab_to_window"));
        let moved = wait(Duration::from_secs(30), || {
            window_of(ak).is_some_and(|w| w.tabs == 1)
                && window_of(bk).is_some_and(|w| w.tabs == 2 && settled(&w))
        });
        let a_now = window_of(ak).unwrap_or_default();
        let b_now = window_of(bk).unwrap_or_default();
        say(
            &format!("{name}_moved"),
            format!(
                "moved={moved} a_tabs={} b_tabs={} panes={}->{} same_pane={} alive={} prompt={} banner={:?}",
                a_now.tabs,
                b_now.tabs,
                before.panes + b_before.panes,
                a_now.panes + b_now.panes,
                sessions || (b_now.pid.is_some() && b_now.pid == before.pid),
                sessions || alive(before.pid),
                at_prompt(&b_now),
                a_now.banner,
            ),
        );
        // The first window's only tab: the whole window goes, and it
        // closes.
        testing::on_main(move || pt::perform(ak, "move_tab_to_window"));
        let whole = wait(Duration::from_secs(30), || {
            let w = windows();
            w.len() == 1 && w.first().is_some_and(|b| b.key == bk && b.tabs == 3)
        });
        let left = windows();
        say(
            &format!("{name}_whole"),
            format!(
                "whole={whole} windows={} b_tabs={}",
                left.len(),
                left.iter().find(|w| w.key == bk).map_or(0, |w| w.tabs)
            ),
        );
        close_all();
    }

    /// A tab dragged out of its strip and dropped on another window, then
    /// one cancelled with Escape, then one released outside every window,
    /// driven through the functions the views' dragging methods call (a
    /// test cannot post the mouse events an AppKit dragging session
    /// tracks; the drags begin from real presses and moves in the strip).
    ///
    /// Broken, this shows no drag beginning when a tab leaves its strip, a
    /// drag of another process taken, a drop that moves nothing or loses
    /// the program, Escape changing something, or a release outside every
    /// window that does not make a window.
    fn drag() {
        let Some(a) = ready() else {
            say("drag", "no window");
            return;
        };
        let ak = a.key;
        let Some(bk) = two_windows(ak, "drag") else {
            return;
        };
        testing::on_main(|| tw::script_tab_drags(true));
        let moved_pid = window_of(ak).and_then(|w| w.pid);

        // Presses the `index`th tab of window `key` and moves the button
        // to the middle of the window, far below the strip: whether a drag
        // began.
        let drag_out = |key: u64, index: usize, name: &str| -> bool {
            let n = testing::on_main(tw::tab_drags_begun).len();
            let point = testing::on_main(move || tw::tab_point(key, index));
            let size = testing::on_main(move || testing::surface(key));
            say(&format!("{name}_point"), format!("{point:?} {size:?}"));
            let (Some((x, y)), Some((_, h, ..))) = (point, size) else {
                return false;
            };
            let low = f64::from(h) / 2.0;
            testing::on_main(move || {
                testing::press_at(key, x, y);
                testing::drag_to(key, x, y + 4.0);
                testing::drag_to(key, x, low);
            });
            wait(Duration::from_secs(10), || {
                testing::on_main(tw::tab_drags_begun).len() > n
            })
        };
        let centre = |key: u64| {
            testing::on_main(move || testing::surface(key)).map_or((200.0, 200.0), |(w, h, ..)| {
                (f64::from(w) / 2.0, f64::from(h) / 2.0)
            })
        };

        // ---- onto the other window's panes.
        let begun = drag_out(ak, 1, "drag_onto");
        let token = testing::on_main(tw::tab_drag_token).unwrap_or_default();
        say(
            "drag_begun",
            format!("{begun} {:?}", testing::on_main(tw::tab_drags_begun)),
        );
        let (cx, cy) = centre(bk);
        let t = token.clone();
        let refused = testing::on_main(move || {
            format!(
                "foreign={} wrong={} foreign_drop={}",
                tw::tab_drag_over(bk, &t, false, cx, cy),
                tw::tab_drag_over(bk, "1.1.1", true, cx, cy),
                tw::tab_drop(bk, &t, false, cx, cy),
            )
        });
        say("drag_refused", refused);
        let t = token.clone();
        let (op, taken) = testing::on_main(move || {
            let op = tw::tab_drag_over(bk, &t, true, cx, cy);
            let taken = tw::tab_drop(bk, &t, true, cx, cy);
            tw::tab_drag_end(if taken { 16 } else { 0 }, false, false);
            (op, taken)
        });
        let moved = wait(Duration::from_secs(30), || {
            window_of(ak).is_some_and(|w| w.tabs == 1) && window_of(bk).is_some_and(|w| w.tabs == 2)
        });
        let b_now = window_of(bk).unwrap_or_default();
        say(
            "drag_onto",
            format!(
                "op={op} taken={taken} moved={moved} a_tabs={} b_tabs={} same_pane={} alive={}",
                window_of(ak).map_or(0, |w| w.tabs),
                b_now.tabs,
                b_now.pid.is_some() && b_now.pid == moved_pid,
                alive(moved_pid),
            ),
        );

        // ---- the other window's second tab dragged out, then Escape.
        let begun = drag_out(bk, 1, "drag_escape");
        testing::on_main(|| tw::tab_drag_end(0, true, false));
        std::thread::sleep(Duration::from_secs(1));
        let (rx, ry) = centre(bk);
        testing::on_main(move || testing::release_at(bk, rx, ry));
        std::thread::sleep(Duration::from_millis(500));
        say(
            "drag_escape",
            format!(
                "begun={begun} b_tabs={} windows={}",
                window_of(bk).map_or(0, |w| w.tabs),
                windows().len()
            ),
        );

        // ---- the same tab released outside every window: a window of
        // its own.
        let begun = drag_out(bk, 1, "drag_outside");
        testing::on_main(|| tw::tab_drag_end(0, false, true));
        let apart = wait(Duration::from_secs(30), || {
            windows().len() == 3 && window_of(bk).is_some_and(|w| w.tabs == 1)
        });
        say(
            "drag_outside",
            format!(
                "begun={begun} apart={apart} windows={} b_tabs={}",
                windows().len(),
                window_of(bk).map_or(0, |w| w.tabs)
            ),
        );
        testing::on_main(|| tw::script_tab_drags(false));
        close_all();
    }

    // --------------------------------------------------- pointer focus

    /// The text the left and the right pane show (`echo`'s output: the
    /// typed line holds `echo` before it).
    const LEFT_TEXT: &str = "pfleft";
    const RIGHT_TEXT: &str = "pfright";

    /// `kVK_F8` and the character AppKit gives it (`NSF8FunctionKey`).
    const F8: (u16, &str) = (0x64, "\u{F70B}");

    /// Says step `n` of the pointer scenario with the pane that has the
    /// focus, once `want` has it or the wait is over (`None`: after a
    /// pause, for a step where nothing is to change).
    fn pointer_step(key: u64, n: u8, want: Option<u64>, left: u64, right: u64) {
        let focused = || window_of(key).map(|w| w.focused_pane);
        match want {
            Some(p) => {
                let _ = wait(Duration::from_secs(6), || focused() == Some(p));
            }
            None => std::thread::sleep(Duration::from_millis(400)),
        }
        let name = match focused() {
            Some(p) if p == left => "left".to_owned(),
            Some(p) if p == right => "right".to_owned(),
            other => format!("{other:?}"),
        };
        say(&format!("pointer_step{n}"), format!("focused={name}"));
    }

    /// Focus that follows the pointer, in a window split into a left and a
    /// right pane with known text in each: two moves into the left pane
    /// give it the focus; F8 (`focus_pane:right` in the configuration)
    /// gives it to the right one; a move to the same place and a move of
    /// two points keep it there; a move of 40 points in the left pane
    /// takes it back; then, with the setting off, one press over the
    /// right pane's text, a drag and the release focus that pane and
    /// select its text. Moves are mouse-moved events handed to the view of
    /// the key window, as AppKit hands them; the press, drag and release
    /// are the left-button events of `drag`.
    ///
    /// Broken, this shows the pane under the pointer not taking the focus,
    /// a still pointer undoing a focus change made by a key, or the first
    /// press in a pane without the focus only focusing it.
    fn pointer_focus() {
        let Some(a) = ready() else {
            say("pointer_error", "no window");
            return;
        };
        let key = a.key;
        testing::on_main(move || testing::make_key(key));
        say(
            "pointer_config",
            format!("follows={}", a.focus_follows_mouse),
        );
        testing::on_main(|| testing::type_line("clear; echo pfleft"));
        let left_text = wait(Duration::from_secs(15), || {
            window_of(key).is_some_and(|w| w.rows.iter().any(|r| r == LEFT_TEXT))
        });
        testing::on_main(move || pt::perform(key, "split_right"));
        let split = wait(Duration::from_secs(30), || {
            window_of(key).is_some_and(|w| w.pane_rects.len() == 2 && at_prompt(&w))
        });
        testing::on_main(|| testing::type_line("clear; echo pfright"));
        let right_text = wait(Duration::from_secs(15), || {
            window_of(key).is_some_and(|w| w.rows.iter().any(|r| r == RIGHT_TEXT))
        });
        testing::on_main(move || testing::make_key(key));
        std::thread::sleep(Duration::from_millis(300));
        let w = window_of(key).unwrap_or_default();
        let mut rects = w.pane_rects.clone();
        rects.sort_by_key(|(_, r)| r[0]);
        let (Some(&(left, l)), Some(&(right, _))) = (rects.first(), rects.get(1)) else {
            say("pointer_error", format!("no split: {rects:?}"));
            close_all();
            return;
        };
        say(
            "pointer_ready",
            format!(
                "split={split} left_text={left_text} right_text={right_text} key_window={}",
                w.key_window
            ),
        );
        // Physical pixels; the distances are points times the scale.
        let s = w.scale.max(0.01);
        let [lx, ly, lw, lh] = l.map(f64::from);
        let p1 = (lx + lw * 0.2, ly + lh * 0.5);
        let p2 = (p1.0 + 30.0 * s, p1.1);
        let p4 = (p2.0 + 2.0 * s, p2.1 + 2.0 * s);
        let p5 = (p2.0 + 40.0 * s, p2.1);
        let inside = |p: (f64, f64)| p.0 > lx && p.0 < lx + lw && p.1 > ly && p.1 < ly + lh;
        say(
            "pointer_places",
            format!(
                "inside={} left={l:?} scale={s}",
                [p1, p2, p4, p5].into_iter().all(inside)
            ),
        );
        let mv = |p: (f64, f64)| {
            testing::on_main(move || testing::mouse_moved(key, p.0, p.1));
            std::thread::sleep(Duration::from_millis(150));
        };

        // 1. Two moves into the left pane.
        mv(p1);
        mv(p2);
        pointer_step(key, 1, Some(left), left, right);
        // 2. The key of `focus_pane:right`.
        testing::on_main(|| testing::press(F8.0, F8.1, 0));
        pointer_step(key, 2, Some(right), left, right);
        // 3. A move to the very same place.
        mv(p2);
        pointer_step(key, 3, None, left, right);
        // 4. Two points across and two down.
        mv(p4);
        pointer_step(key, 4, None, left, right);
        // 5. 40 points inside the left pane.
        mv(p5);
        pointer_step(key, 5, Some(left), left, right);

        // 6. The setting off; one press over the right pane's text, a
        // drag, the release.
        let off =
            config_text().replace("focus_follows_mouse = true", "focus_follows_mouse = false");
        reconfigure(key, &off);
        let reloaded = wait(Duration::from_secs(15), || {
            window_of(key).is_some_and(|w| !w.focus_follows_mouse)
        });
        say("pointer_off", reloaded);
        let span = testing::on_main(move || testing::text_span(key, right, RIGHT_TEXT));
        let Some((from, to)) = span else {
            let rows = testing::on_main(move || testing::pane_rows(key, right));
            say(
                "pointer_step6",
                format!("no text in the right pane: {rows:?}"),
            );
            close_all();
            return;
        };
        let mid = ((from.0 + to.0) / 2.0, from.1);
        mv(from);
        testing::on_main(move || {
            testing::press_at(key, from.0, from.1);
            testing::drag_to(key, mid.0, mid.1);
            testing::drag_to(key, to.0, to.1);
            testing::release_at(key, to.0, to.1);
        });
        let _ = wait(Duration::from_secs(6), || {
            window_of(key).is_some_and(|w| {
                w.focused_pane == right && w.selection.as_deref() == Some(RIGHT_TEXT)
            })
        });
        let w = window_of(key).unwrap_or_default();
        let name = if w.focused_pane == right {
            "right".to_owned()
        } else if w.focused_pane == left {
            "left".to_owned()
        } else {
            w.focused_pane.to_string()
        };
        say(
            "pointer_step6",
            format!("focused={name} selection={:?}", w.selection),
        );
        close_all();
    }

    fn pointer_checks(checks: &mut Checks, l: &[(String, String)]) {
        let g = |k: &str| get(l, k).to_owned();
        checks.check(
            "the pointer scenario runs with focus following the pointer",
            g("pointer_config") == "follows=true",
            &g("pointer_config"),
        );
        checks.check(
            "a left and a right pane with their text, in the key window",
            g("pointer_ready") == "split=true left_text=true right_text=true key_window=true",
            &format!("{} {}", g("pointer_ready"), g("pointer_error")),
        );
        checks.check(
            "every place of the moves is in the left pane",
            g("pointer_places").starts_with("inside=true"),
            &g("pointer_places"),
        );
        for (n, want, what) in [
            (1, "left", "two moves into the left pane give it the focus"),
            (2, "right", "the key of focus_pane:right moves the focus"),
            (3, "right", "a move to the same place is not a move"),
            (
                4,
                "right",
                "a move of two points does not undo the key's focus",
            ),
            (
                5,
                "left",
                "a move of 40 points gives the left pane the focus",
            ),
        ] {
            let k = format!("pointer_step{n}");
            checks.check(what, g(&k) == format!("focused={want}"), &g(&k));
        }
        checks.check(
            "the setting switched off",
            g("pointer_off") == "true",
            &g("pointer_off"),
        );
        checks.check(
            "one press and drag in the pane without the focus focuses it and selects its text",
            g("pointer_step6") == "focused=right selection=Some(\"pfright\")",
            &g("pointer_step6"),
        );
    }

    // ------------------------------------------------------------ rows

    /// The lines of `text` that are not comments, trimmed.
    fn live_lines(text: &str) -> Vec<String> {
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_owned)
            .collect()
    }

    /// Whether a line of `text`, with or without its `#`, sets `key`.
    fn names_key(text: &str, key: &str) -> bool {
        text.lines().any(|l| {
            let l = l.trim().trim_start_matches('#').trim_start();
            l.strip_prefix(key)
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        })
    }

    fn row_text(r: Option<&tw::SettingsRowShown>) -> String {
        r.map_or_else(|| "none".to_owned(), |r| format!("{r:?}"))
    }

    /// Chooses `label` for the cursor shape in Settings and waits until
    /// the file says `value` and the window draws `drawn`, by the
    /// configuration's watcher alone. Says what it saw under `name`.
    fn cursor_to(key: u64, number: isize, name: &str, label: &str, value: &str, drawn: &str) {
        let (l, v) = (label.to_owned(), value.to_owned());
        let chosen = testing::on_main(move || tw::settings_choose("cursor.shape", &l));
        let line = format!("shape = \"{v}\"");
        let written = wait(Duration::from_secs(15), || {
            live_lines(&config_text()).contains(&line)
        });
        let shown = wait(Duration::from_secs(20), || {
            testing::on_main(move || tw::cursor_drawn(key))
                .is_some_and(|(_, focused, _, _)| focused == drawn)
        });
        let facts = testing::on_main(move || tw::cursor_drawn(key));
        let row = wait(Duration::from_secs(10), || {
            testing::on_main(|| tw::settings_row("cursor.shape")).is_some_and(|r| r.value == label)
        });
        say(
            &format!("cursor_{name}"),
            format!("chosen={chosen} written={written} drawn={shown} row={row} {facts:?}"),
        );
        say(
            &format!("cursor_{name}_row"),
            row_text(testing::on_main(|| tw::settings_row("cursor.shape")).as_ref()),
        );
        shot(&format!("cursor-{name}"), number);
    }

    /// The rows of the real Settings window on this system, opened from a
    /// glass window whose configuration file has six lines.
    ///
    /// Broken, this shows a Windows-only row (Backdrop material) in the
    /// window or its search, the blur and opacity rows of a glass window
    /// without the sentence that says why they do not act, a greyed Reset
    /// without its reason, Open Config File that leaves a short file as it
    /// was or opens nothing, or a cursor shape chosen in Settings that is
    /// written but not drawn (what was seen on the installed build).
    fn rows() {
        let Some(w) = ready() else {
            say("rows", "no window");
            return;
        };
        let key = w.key;
        testing::on_main(tw::open_settings);
        let open = wait(Duration::from_secs(15), || {
            testing::on_main(tw::settings_rows).0
        });
        say("rows_open", open);

        // ---- this system's rows only, in the model and in the search.
        let all = testing::on_main(tw::settings_all_paths);
        say(
            "rows_all",
            format!(
                "count={} backdrop={} meta={}",
                all.len(),
                all.iter().any(|p| p == "window.backdrop"),
                all.iter().any(|p| p == "window.option_as_meta")
            ),
        );
        let before = testing::on_main(tw::settings_rows).1;
        testing::on_main(|| tw::settings_search("backdrop"));
        let searched = wait(Duration::from_secs(10), || {
            testing::on_main(tw::settings_rows).1 != before
        });
        let found = testing::on_main(tw::settings_rows).1;
        say(
            "rows_search_backdrop",
            format!(
                "{searched} backdrop={} {}",
                found.iter().any(|p| p == "window.backdrop"),
                found.join("|")
            ),
        );
        testing::on_main(|| tw::settings_search("Option keys"));
        let meta = wait(Duration::from_secs(10), || {
            testing::on_main(tw::settings_rows)
                .1
                .iter()
                .any(|p| p == "window.option_as_meta")
        });
        let meta_row = testing::on_main(|| tw::settings_row("window.option_as_meta"));
        say(
            "rows_search_meta",
            format!("{meta} {}", row_text(meta_row.as_ref())),
        );
        testing::on_main(|| tw::settings_search(""));

        // ---- the notes of a glass window, and why a Reset is off.
        let page = testing::on_main(|| tw::settings_page("window"));
        let shown = wait(Duration::from_secs(10), || {
            testing::on_main(|| tw::settings_row("window.blur")).is_some()
        });
        say("rows_window_page", format!("{page} {shown}"));
        let blur = testing::on_main(|| tw::settings_row("window.blur"));
        let opacity = testing::on_main(|| tw::settings_row("window.opacity"));
        say("rows_blur", row_text(blur.as_ref()));
        say("rows_opacity", row_text(opacity.as_ref()));
        let (texts, _) = testing::on_main(tw::settings_texts);
        say(
            "rows_note_in_texts",
            texts
                .iter()
                .any(|t| t == crabitty_core::settings::effect::BLUR_UNDER_GLASS),
        );
        shot("settings-notes", testing::on_main(tw::settings_number));

        // ---- Open Config File on a file of six lines.
        let before = config_text();
        let opened_before = testing::on_main(tw::files_opened).len();
        let clicked = testing::on_main(tw::settings_open_config_file);
        let filled = wait(Duration::from_secs(15), || {
            config_text().lines().count() > before.lines().count()
        });
        let opened = wait(Duration::from_secs(10), || {
            testing::on_main(tw::files_opened).len() > opened_before
        });
        let after = config_text();
        let files = testing::on_main(tw::files_opened);
        let (_, line) = testing::on_main(tw::settings_texts);
        say(
            "open_file",
            format!(
                "clicked={clicked} filled={filled} opened={opened} lines={}->{} line={line:?}",
                before.lines().count(),
                after.lines().count()
            ),
        );
        let (was, now) = (live_lines(&before), live_lines(&after));
        say(
            "open_file_kept",
            format!(
                "{} {was:?} {now:?}",
                !was.is_empty() && was.iter().all(|x| now.contains(x))
            ),
        );
        say(
            "open_file_keys",
            format!(
                "meta={} backdrop={} keybinds={}",
                names_key(&after, "option_as_meta"),
                names_key(&after, "backdrop"),
                after.contains("[keybinds]")
            ),
        );
        say(
            "open_file_path",
            format!(
                "{} {}",
                config_path().is_some_and(|p| files.last() == Some(&p)),
                files
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("|")
            ),
        );

        // ---- the cursor shape chosen in Settings, drawn by the window.
        let page = testing::on_main(|| tw::settings_page("cursor"));
        let shown = wait(Duration::from_secs(10), || {
            testing::on_main(|| tw::settings_row("cursor.shape")).is_some()
        });
        say(
            "cursor_before",
            format!(
                "{page} {shown} {:?} {}",
                testing::on_main(move || tw::cursor_drawn(key)),
                row_text(testing::on_main(|| tw::settings_row("cursor.shape")).as_ref())
            ),
        );
        cursor_to(key, w.number, "bar", "Vertical bar", "bar", "Bar");
        cursor_to(
            key,
            w.number,
            "underline",
            "Underline",
            "underline",
            "Underline",
        );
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

    /// The longest a child may run (the `parts` step's waits together
    /// stay well below it).
    const CHILD_LIMIT: Duration = Duration::from_secs(240);

    fn run_child(root: &Root, step: &str, cli: &Path) -> Vec<(String, String)> {
        run_child_with(root, step, cli, &[])
    }

    /// [`run_child`] with `more` variables in the child's environment.
    fn run_child_with(
        root: &Root,
        step: &str,
        cli: &Path,
        more: &[(String, String)],
    ) -> Vec<(String, String)> {
        let exe = std::env::current_exe().expect("this test");
        let mut c = root.command(&exe);
        c.env("SMOKE_STEP", step)
            .env("SMOKE_CLI", cli)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit());
        for (k, v) in more {
            c.env(k, v);
        }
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

    /// A window against a session daemon from an older build: a test
    /// daemon of this process whose greeting says a version without a
    /// build stamp, as a daemon from before the stamp does. The child
    /// reaches it through the socket variable; its own folders are a
    /// private root as in every other step.
    ///
    /// Broken, this shows a window that does not offer to update a daemon
    /// an install left running, or one that stops working once the bar
    /// with the offer showed (on another system the whole process once
    /// stood still at that moment).
    fn older_checks(bins: &Bins, checks: &mut Checks) {
        use crabitty_sessiond::testing::{TestDaemon, TestOptions};

        let root = Root::new("older");
        root.config("");
        let daemon = TestDaemon::start_with(TestOptions {
            app_version: Some("0.0.0".into()),
            ..TestOptions::default()
        });
        let daemon = match daemon {
            Ok(d) => d,
            Err(e) => {
                checks.check("the older test daemon starts", false, &e.to_string());
                return;
            }
        };
        let socket = (
            format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX),
            daemon.socket.display().to_string(),
        );
        let l = run_child_with(&root, "older", &bins.cli, &[socket]);
        drop(daemon);
        checks.check(
            "a window offers to update a session daemon from an older build",
            get(&l, "older_bar") == "true"
                && get(&l, "older_text").contains("from an older build")
                && get(&l, "older_text").contains("[Update now]")
                && get(&l, "older_text").contains("[Not now]"),
            get(&l, "older_text"),
        );
        checks.check(
            "the window goes on working after the bar showed",
            get(&l, "older_window") == "session=true laid_out=true prompt=true",
            get(&l, "older_window"),
        );
        checks.check(
            "Not now takes the bar away and leaves the window",
            get(&l, "older_not_now") == "clicked=true gone=true window=true",
            get(&l, "older_not_now"),
        );
    }

    fn close_to(a: f64, b: f64) -> bool {
        (a - b).abs() <= 2.0
    }

    fn numbers(s: &str) -> Vec<f64> {
        s.split_whitespace()
            .filter_map(|v| v.parse().ok())
            .collect()
    }

    fn parts_checks(checks: &mut Checks, l: &[(String, String)]) {
        let g = |k: &str| get(l, k);
        let surf =
            |k: &str| -> Vec<String> { g(k).split_whitespace().map(str::to_owned).collect() };
        let (bar, nobar, again) = (
            surf("bar_surface"),
            surf("nobar_surface"),
            surf("bar_again_surface"),
        );
        fn rows(v: &[String]) -> u32 {
            v.get(2).and_then(|r| r.parse::<u32>().ok()).unwrap_or(0)
        }
        // Without the bar the session's label is in the tab strip, which
        // then shows for one tab too: the rows without the bar are not
        // more than with it, so only their return is compared.
        checks.check(
            "the status bar is at the bottom of the window, goes when it is turned off and comes back with the same rows",
            bar.len() == 5
                && bar[4] == "true"
                && bar[3] == "false"
                && rows(&bar) > 0
                && nobar.get(4).map(String::as_str) == Some("false")
                && rows(&nobar) > 0
                && again.get(4).map(String::as_str) == Some("true")
                && rows(&again) == rows(&bar),
            &format!(
                "bar={} off={} again={}",
                g("bar_surface"),
                g("nobar_surface"),
                g("bar_again_surface")
            ),
        );
        let ctx = g("context_menu");
        checks.check(
            "the menu of Control with a click (the Mac's right click) holds Overview…, Help… and End All Sessions…",
            [
                "Overview\u{2026}",
                "Help\u{2026}",
                "End All Sessions\u{2026}",
            ]
            .iter()
            .all(|t| ctx.split('|').any(|i| i == *t))
                && g("context-menu_closed") == "true true",
            &format!(
                "button={} closed={} items={ctx}",
                g("context_button"),
                g("context-menu_closed")
            ),
        );
        let label = g("label_menu");
        checks.check(
            "the label's menu holds Overview…",
            label.split('|').any(|i| i == "Overview\u{2026}")
                && g("label-menu_closed") == "true true",
            &format!(
                "point={} button={} closed={} items={label}",
                g("label_point"),
                g("label_button"),
                g("label-menu_closed")
            ),
        );
        checks.check(
            "the menu bar has a Help menu with the help item",
            g("menu_bar").contains("Help: ")
                && g("menu_bar").contains(&format!("{} Help", crabitty_brand::PRODUCT_NAME)),
            g("menu_bar"),
        );
        checks.check(
            "the menu bar's Shell menu holds the detach items and End All Sessions…",
            [
                "Detach Pane",
                "Detach Tab",
                "Detach This Window",
                "End All Sessions\u{2026}",
            ]
            .iter()
            .all(|t| g("menu_bar").contains(t)),
            g("menu_bar"),
        );
        checks.check(
            "open_help opens the help window with its parts and the key sheet from the key map",
            g("help_open") == "true"
                && g("help_parts").contains('|')
                && g("help_lines").parse::<usize>().unwrap_or(0) > 10
                && g("help_sample").contains('='),
            &format!(
                "open={} parts={} part={} lines={} sample={}",
                g("help_open"),
                g("help_parts"),
                g("help_part"),
                g("help_lines"),
                g("help_sample")
            ),
        );
        checks.check(
            "typing in the help window's filter narrows the key sheet",
            g("help_filtered").starts_with("true "),
            g("help_filtered"),
        );
        checks.check(
            "the help window closes with Escape or its Close button",
            g("help_closed") == "escape" || g("help_closed") == "button",
            g("help_closed"),
        );
        let keys = g("keys_page");
        checks.check(
            "Settings shows the key list with Add a key, Type it… and Reset per action",
            keys.starts_with("true true ")
                && !keys.contains("add=0 ")
                && !keys.contains("type=0 ")
                && !keys.contains("reset=0 ")
                && keys.contains("heading=true")
                && keys.contains("new_tab=true"),
            keys,
        );
        checks.check(
            "a chord recorded with Add a key is written to [keybinds] and shown in the list",
            g("keys_recording") == "true true"
                && g("keys_written") == "true"
                && g("keys_shown").starts_with("true "),
            &format!(
                "row={} recording={} written={} shown={} line={} question={} config={}",
                g("keys_row"),
                g("keys_recording"),
                g("keys_written"),
                g("keys_shown"),
                g("keys_line"),
                g("keys_question"),
                g("keys_config")
            ),
        );
        let bar_page = g("bar_page");
        checks.check(
            "Settings shows the status bar's ordered lists with Up, Down and Remove",
            bar_page.starts_with("true true ") && !bar_page.contains("remove=0 "),
            bar_page,
        );
        checks.check(
            "removing an item of the status bar's list is written to the configuration",
            g("bar_removed") == "true true true",
            &format!("{} config={}", g("bar_removed"), g("bar_config")),
        );
    }

    /// The `rows` step judged. Broken, a check names the row, the note,
    /// the file or the cursor that was wrong, with what was seen.
    fn rows_checks(checks: &mut Checks, l: &[(String, String)]) {
        use crabitty_core::settings::effect::{BLUR_UNDER_GLASS, OPACITY_UNDER_GLASS};
        let g = |k: &str| get(l, k);
        checks.check(
            "the Settings window on macOS has the Option keys as Meta row and no Backdrop material row",
            g("rows_open") == "true"
                && g("rows_all").contains(" backdrop=false ")
                && g("rows_all").ends_with(" meta=true"),
            &format!("open={} {}", g("rows_open"), g("rows_all")),
        );
        checks.check(
            "searching Settings for backdrop finds no row of another system, and Option keys finds the Meta row",
            g("rows_search_backdrop").starts_with("true backdrop=false")
                && g("rows_search_meta").starts_with("true ")
                && g("rows_search_meta").contains("Option keys as Meta"),
            &format!(
                "backdrop: {} / meta: {}",
                g("rows_search_backdrop"),
                g("rows_search_meta")
            ),
        );
        let blur = g("rows_blur");
        let opacity = g("rows_opacity");
        let glass = format!("{}", crabitty_core::apply::GLASS_OPACITY);
        checks.check(
            "with glass on, the blur row says under its help why it has no effect",
            blur.contains(&format!("note: Some({BLUR_UNDER_GLASS:?})"))
                && g("rows_note_in_texts") == "true",
            &format!("in texts={} row={blur}", g("rows_note_in_texts")),
        );
        checks.check(
            "with glass on, the opacity row shows the value in force and why",
            opacity.contains(&format!("value: {glass:?}"))
                && opacity.contains(&format!("note: Some({OPACITY_UNDER_GLASS:?})")),
            opacity,
        );
        checks.check(
            "a default row's Reset is off and its tooltip says why",
            blur.contains(&format!(
                "reset: Some((false, {:?}))",
                crabitty_core::settings::RESET_DEFAULT
            )),
            blur,
        );
        checks.check(
            "the hint line of a row says where the value comes from",
            blur.contains("hint: \"Default") && opacity.contains("hint: \"Default"),
            &format!("blur={blur} opacity={opacity}"),
        );
        let open = g("open_file");
        checks.check(
            "Open Config File fills a six-line config file and opens it, with no error in the window",
            open.starts_with("clicked=true filled=true opened=true lines=6->")
                && open.ends_with("line=\"\"")
                && g("open_file_path").starts_with("true "),
            &format!("{open} path={}", g("open_file_path")),
        );
        checks.check(
            "Open Config File keeps every line the file had",
            g("open_file_kept").starts_with("true "),
            g("open_file_kept"),
        );
        checks.check(
            "the filled config file names this system's settings and keys only",
            g("open_file_keys") == "meta=true backdrop=false keybinds=true",
            g("open_file_keys"),
        );
        checks.check(
            "Settings shows the cursor shape as the file sets it",
            g("cursor_before").starts_with("true true ")
                && g("cursor_before").contains("value: \"Block\""),
            g("cursor_before"),
        );
        for name in ["bar", "underline"] {
            let k = format!("cursor_{name}");
            checks.check(
                &format!(
                    "choosing {name} for the cursor shape in Settings writes it, and the window draws it without a restart"
                ),
                g(&k).starts_with("chosen=true written=true drawn=true row=true "),
                &format!("{} row: {}", g(&k), g(&format!("{k}_row"))),
            );
        }
    }

    /// The `moves_plain` and `moves_sessions` steps judged (`name`: the
    /// step's prefix, `what`: the kind of window in the checks' words).
    fn moves_checks(checks: &mut Checks, l: &[(String, String)], name: &str, what: &str) {
        let g = |k: &str| get(l, &format!("{name}_{k}"));
        let alone = g("alone");
        checks.check(
            &format!("in {what} alone with one tab and one pane, the menu bar greys the four moving items, each with its reason"),
            MOVE_TITLES.iter().all(|t| {
                alone
                    .split('|')
                    .any(|i| i.starts_with(&format!("{t}=false:")) && i.len() > t.len() + 8)
            }),
            &format!("{} {alone}", g("kind")),
        );
        let two = g("two");
        checks.check(
            &format!("with two {what}s, a window of one tab and one pane offers the moves to the other window only"),
            two.contains("Move Pane to New Tab=false:")
                && two.contains("Move Pane to Tab\u{2026}=false:")
                && two.contains("Move Pane to Window\u{2026}=true:")
                && two.contains("Move Tab to Window\u{2026}=true:"),
            &format!("{} {two}", g("setup")),
        );
        let moved = g("moved");
        checks.check(
            &format!("Move Tab to Window moves a tab between two {what}s with its pane running"),
            moved.starts_with("moved=true a_tabs=1 b_tabs=2 ")
                && moved.contains(" same_pane=true alive=true prompt=true ")
                && {
                    // No pane ended and none was made.
                    let p = moved
                        .split_whitespace()
                        .find_map(|w| w.strip_prefix("panes="))
                        .unwrap_or("");
                    p.split_once("->").is_some_and(|(a, b)| a == b && a != "0")
                },
            moved,
        );
        checks.check(
            &format!("a {what}'s only tab moves as the whole window, and the empty window closes"),
            g("whole") == "whole=true windows=1 b_tabs=3",
            g("whole"),
        );
    }

    /// The `drag` step judged.
    fn drag_checks(checks: &mut Checks, l: &[(String, String)]) {
        let g = |k: &str| get(l, k);
        checks.check(
            "pressing a tab and moving far below the strip begins a tab drag between windows",
            g("drag_begun").starts_with("true "),
            &format!("{} point={}", g("drag_begun"), g("drag_onto_point")),
        );
        checks.check(
            "a tab drag of another process, or with a token that is not this drag's, is refused",
            g("drag_refused") == "foreign=0 wrong=0 foreign_drop=false",
            g("drag_refused"),
        );
        checks.check(
            "a tab dropped on another window's panes moves there with its pane running",
            g("drag_onto")
                == "op=16 taken=true moved=true a_tabs=1 b_tabs=2 same_pane=true alive=true",
            g("drag_onto"),
        );
        checks.check(
            "a tab drag cancelled with Escape changes nothing",
            g("drag_escape") == "begun=true b_tabs=2 windows=2",
            &format!("{} point={}", g("drag_escape"), g("drag_escape_point")),
        );
        checks.check(
            "a tab released outside every window becomes a window of its own",
            g("drag_outside").starts_with("begun=true apart=true windows=3 b_tabs=1"),
            &format!("{} point={}", g("drag_outside"), g("drag_outside_point")),
        );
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

        older_checks(&bins, &mut checks);

        let out = scenario(
            &bins,
            &mut checks,
            "parts",
            "[status_bar]\nshow = \"bottom\"\n",
            &["parts"],
        );
        if let Some(l) = out.first() {
            parts_checks(&mut checks, l);
        }

        // Six lines in the configuration file (with the one table the
        // root adds): a glass window, and a cursor shape set in the file.
        let out = scenario(
            &bins,
            &mut checks,
            "rows",
            "[cursor]\nshape = \"block\"\n[window]\nstyle = \"glass\"",
            &["rows"],
        );
        if let Some(l) = out.first() {
            rows_checks(&mut checks, l);
        }

        // Moving tabs between windows: by the menu bar's action between two
        // ordinary windows and between two session windows, and by a drag
        // between two ordinary windows.
        let ordinary = "[sessiond]\ndefault_persistent = false\nexit_when_idle = \"0s\"\n";
        let out = scenario(&bins, &mut checks, "mvp", ordinary, &["moves_plain"]);
        if let Some(l) = out.first() {
            moves_checks(&mut checks, l, "mvp", "ordinary window");
        }
        let out = scenario(&bins, &mut checks, "mvs", "", &["moves_sessions"]);
        if let Some(l) = out.first() {
            moves_checks(&mut checks, l, "mvs", "session window");
        }
        let out = scenario(&bins, &mut checks, "drag", ordinary, &["drag"]);
        if let Some(l) = out.first() {
            drag_checks(&mut checks, l);
        }

        // Focus that follows the pointer, set here and not left to the
        // default, with a key of the person's own for `focus_pane:right`
        // (it has none by default).
        let pointer = "[sessiond]\ndefault_persistent = false\nexit_when_idle = \"0s\"\n\
             [splits]\nfocus_follows_mouse = true\n\
             [keybinds]\n\"f8\" = \"focus_pane:right\"\n";
        let out = scenario(&bins, &mut checks, "ptr", pointer, &["pointer_focus"]);
        if let Some(l) = out.first() {
            pointer_checks(&mut checks, l);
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
