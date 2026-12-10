//! The window app's plugin host, plugin windows, dialogs, management pages
//! and notices end to end on a Mac.
//!
//! A test of its own `main` (AppKit must run on the process's main
//! thread), built like `app.rs`: the parent starts a private session
//! daemon in a private root (home, every XDG folder and the
//! runtime folder under `/tmp`), then runs the steps in a child process of
//! this same executable, which starts the app as the window app executable
//! does (the session connector, the event bus and the plugin host's
//! factory) and drives it from a thread. The child reports `smoke <key>
//! <value>` lines; the parent judges them.
//!
//! The bundled plugins are found as the window app finds them, beside the
//! executable: the workflow stages them in the target folder
//! (`scripts/stage-bundled-plugins.sh`) and the parent links that folder
//! beside this test. Without them the plugin checks fail and say so.
//!
//! The audit log's History tab is driven as a person drives it: a command
//! typed into the window's pane, its search typed into the tab, Up and
//! Enter to the page about what is searched, Esc back. What the tab holds
//! is read from the model the window draws it from
//! (`pages_testing::view_facts`).
//!
//! Pictures of the windows go to `SMOKE_SHOTS` when it is set.

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("the window app's pages test runs on macOS only");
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

    use crabitty_brand::{BINARY_NAME, PLUGIN_TOOL_BINARY_NAME, SESSION_BINARY_NAME};
    use crabitty_core::plugins::{PanelContent, PanelModel, PanelRow, Tone};
    use crabitty_shell_macos::pages_testing as pt;
    use crabitty_shell_macos::testing::{self, on_main};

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
        let path = Path::new(&dir).join(format!("pages-{name}.png"));
        let ok = Command::new("screencapture")
            .arg("-x")
            .arg(format!("-l{number}"))
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        say(&format!("shot_{name}"), ok);
    }

    /// The system's number of form window `key` (for a picture).
    fn form_number(key: u64) -> isize {
        on_main(move || pt::window_number(key))
    }

    /// Whether a record of a command whose line holds `marker` is in an
    /// audit log of this root (the window app's or the session daemon's
    /// instance: a pane of a session is the daemon's).
    fn command_logged(marker: &str) -> bool {
        fn walk(d: &Path, marker: &str) -> bool {
            let Ok(rd) = std::fs::read_dir(d) else {
                return false;
            };
            rd.flatten().any(|e| {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, marker)
                } else {
                    std::fs::read(&p).is_ok_and(|b| {
                        String::from_utf8_lossy(&b)
                            .lines()
                            .any(|l| l.contains("\"kind\":\"command\"") && l.contains(marker))
                    })
                }
            })
        }
        let Some(data) = std::env::var_os("XDG_DATA_HOME") else {
            return false;
        };
        let plugin = Path::new(&data)
            .join(crabitty_brand::DIR_NAME)
            .join("plugins")
            .join("io.zerkersec.audit-log");
        walk(&plugin, marker)
    }

    /// The facts of the view tab window `key` shows, on one line.
    fn facts_line(f: Option<&crabitty_core::views::ViewFacts>) -> String {
        let Some(f) = f else {
            return "no view tab shown".to_owned();
        };
        let hits: Vec<String> = f
            .hits
            .iter()
            .take(4)
            .map(|(s, b, t)| format!("{s}/{}/{t}", b.as_deref().unwrap_or("-")))
            .collect();
        let rows: Vec<&str> = f
            .rows
            .iter()
            .map(String::as_str)
            .filter(|r| !r.trim().is_empty())
            .take(8)
            .collect();
        format!(
            "crumb={:?} query={:?} hits={hits:?} selected={:?} page={:?} block={:?} rows={rows:?}",
            f.breadcrumb, f.query, f.selected_hit, f.page_title, f.selected_block
        )
    }

    /// The history search in the History tab of window `key`, as a person
    /// does it: `marker` is typed as the query, the first result must be
    /// the command and be selected, the line about what is searched above
    /// it; Up then Enter opens the page about what is searched at its
    /// first line; Esc goes back to the search with the query kept. Each
    /// step says what the tab held (`history_*` lines).
    fn history_search(key: u64, marker: &str, number: isize) {
        use crabitty_plugin_audit_log::history::{SCOPE, SCOPE_PAGE_TITLE, line};
        let facts = move || on_main(move || pt::view_facts(key));
        let typed = marker.to_owned();
        on_main(move || testing::type_text(&typed));
        let found = wait(Duration::from_secs(30), || {
            facts().is_some_and(|f| f.hits.iter().any(|(_, _, t)| t.contains(marker)))
        });
        let f = facts();
        // The first result: the first hit that is not the line about what
        // is searched.
        let first_result = f
            .as_ref()
            .and_then(|f| f.hits.iter().position(|(s, _, _)| s != SCOPE));
        let rule = f.as_ref().is_some_and(|f| {
            f.query.as_deref() == Some(marker)
                && f.hits.first().is_some_and(|(s, _, _)| s == SCOPE)
                && first_result == Some(1)
                && f.selected_hit == Some(1)
                && f.hits[1].2.contains(marker)
        });
        say(
            "history_found",
            format!("{found} {rule} {}", facts_line(f.as_ref())),
        );
        on_main(|| pt::press_named("up"));
        let up = wait(Duration::from_secs(5), || {
            facts().is_some_and(|f| f.selected_hit == Some(0))
        });
        say(
            "history_up",
            format!("{up} {}", facts_line(facts().as_ref())),
        );
        on_main(|| pt::press_named("enter"));
        let page = wait(Duration::from_secs(20), || {
            facts().is_some_and(|f| {
                f.page_title.as_deref() == Some(SCOPE_PAGE_TITLE)
                    && f.selected_block.as_deref() == Some(line::LOCAL)
                    && f.rows
                        .iter()
                        .any(|r| r.contains("Search this computer: On"))
            })
        });
        say(
            "history_page",
            format!("{page} {}", facts_line(facts().as_ref())),
        );
        shot("history-page", number);
        on_main(|| pt::press_named("escape"));
        let back = wait(Duration::from_secs(10), || {
            facts().is_some_and(|f| {
                f.page_title.is_none()
                    && f.query.as_deref() == Some(marker)
                    && f.hits.iter().any(|(_, _, t)| t.contains(marker))
            })
        });
        say(
            "history_back",
            format!("{back} {}", facts_line(facts().as_ref())),
        );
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
        crabitty_gui::pages_macos::install(&options);
        let events = crabitty_gui::events::install(None);
        crabitty_gui::connector::set_transport_events(Some(events));
        // A step that never ends (a modal panel holding the main thread)
        // ends the child with what it said so far.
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

        // The plugin host of the window app.
        let mut listed = None;
        let up = wait(Duration::from_secs(60), || {
            listed = on_main(pt::host_plugins);
            listed.as_ref().is_some_and(|l| !l.is_empty())
        });
        say(
            "host_plugins",
            format!(
                "{up} {}",
                listed
                    .unwrap_or_default()
                    .iter()
                    .map(|(id, st)| format!("{id}={st}"))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        );

        // A command typed into the window's pane, as a person types it
        // (AppKit key events), that the audit log records: the search
        // below looks for it.
        let marker = format!("histmark{}", std::process::id());
        let prompt = wait(Duration::from_secs(30), || {
            on_main(testing::windows).iter().any(|w| {
                w.key == key
                    && w.rows.iter().any(|r| {
                        let r = r.trim_end();
                        r.ends_with('%') || r.ends_with('$') || r.ends_with('#')
                    })
            })
        });
        let line = format!("echo {marker}");
        on_main(move || testing::type_line(&line));
        let logged = wait(Duration::from_secs(60), || command_logged(&marker));
        say("history_logged", format!("prompt={prompt} logged={logged}"));

        // The audit log's history as a tab of the window: a view tab in the
        // tab strip, after the layout's tabs, and the one the window shows.
        // A view tab is not a tab of the layout, so the layout's count stays.
        let views = win.view_tabs.len();
        on_main(move || pt::perform(key, "plugin_view.open:io.zerkersec.audit-log/history"));
        let shown = wait(Duration::from_secs(20), || {
            on_main(testing::windows)
                .iter()
                .any(|w| w.key == key && w.view_tabs.len() > views && w.view_shown)
        });
        let strip = on_main(testing::windows)
            .into_iter()
            .find(|w| w.key == key)
            .map(|w| format!("tabs={} views={:?}", w.tabs, w.view_tabs))
            .unwrap_or_default();
        say("history_tab", format!("{shown} {strip}"));
        if shown {
            history_search(key, &marker, win.number);
        }
        shot("history", win.number);
        // Esc clears the query, Esc again closes the tab.
        if shown {
            for _ in 0..2 {
                on_main(|| pt::press_named("escape"));
                std::thread::sleep(Duration::from_millis(300));
            }
        }

        // The Plugins window.
        let plugins = on_main(pt::open_plugins);
        say("plugins_window", plugins.is_some());
        if let Some(k) = plugins {
            let named = wait(Duration::from_secs(10), || {
                on_main(move || pt::texts(k))
                    .iter()
                    .any(|t| t == "Audit Log")
            });
            say("plugins_card", named);
            say("plugins_texts", on_main(move || pt::texts(k)).join(" | "));
            shot("plugins", form_number(k));
            on_main(move || pt::close(k));
        }

        // A plugin panel: a list, a row selected then opened, closed by the
        // plugin.
        let model = PanelModel {
            plugin: "io.zerkersec.audit-log".into(),
            panel: "smoke".into(),
            title: "Smoke".into(),
            window: None,
            content: PanelContent::List {
                rows: ["alpha", "beta"]
                    .iter()
                    .map(|r| PanelRow {
                        id: (*r).into(),
                        title: (*r).into(),
                        detail: None,
                        group: None,
                        badges: Vec::new(),
                        tone: Tone::Normal,
                    })
                    .collect(),
                row_actions: vec![("open".into(), "Open".into(), Tone::Accent)],
            },
            buttons: vec![("done".into(), "Done".into(), Tone::Normal)],
        };
        let m = model.clone();
        on_main(move || pt::show_panel(&m));
        let mut panel = None;
        wait(Duration::from_secs(5), || {
            panel = on_main(pt::panels)
                .into_iter()
                .find(|(_, p, _)| p == "smoke")
                .map(|(_, _, k)| k);
            panel.is_some()
        });
        say("panel_open", panel.is_some());
        if let Some(k) = panel {
            let off = on_main(move || pt::enabled(k, "action:open"));
            on_main(move || pt::click(k, "row:1"));
            let on = wait(Duration::from_secs(5), || {
                on_main(move || pt::enabled(k, "action:open")) == Some(true)
            });
            say("panel_row_action", format!("{off:?} {on}"));
            shot("panel", form_number(k));
            on_main(|| pt::close_panel("io.zerkersec.audit-log", "smoke"));
            let gone = wait(Duration::from_secs(5), || !on_main(move || pt::is_open(k)));
            say("panel_closed", gone);
        }

        // The first-use question: accept off, then armed, then answered.
        let q = crabitty_plugin_ui::FirstUse::new(
            "Hosts (unsigned plugin)",
            Some("unsigned".into()),
            &crabitty_plugin_api::Capability::ClipboardRead,
        );
        let k = on_main(move || pt::first_use(&q));
        if let Some(k) = k {
            let before = on_main(move || pt::enabled(k, "accept"));
            let armed = wait(Duration::from_secs(5), || {
                on_main(move || pt::enabled(k, "accept")) == Some(true)
            });
            shot("consent", form_number(k));
            on_main(move || pt::click(k, "accept"));
            let answered = wait(Duration::from_secs(5), || {
                on_main(pt::consent_answer).is_some()
            });
            say(
                "first_use",
                format!(
                    "{before:?} {armed} {answered} {:?} {}",
                    on_main(pt::consent_answer),
                    on_main(move || pt::is_open(k))
                ),
            );
        } else {
            say("first_use", "no window");
        }

        // The install consent: cancelled.
        let manifest = crabitty_plugin_api::Manifest::parse(
            "manifest = 1\nid = \"dev.example.hosts\"\nname = \"Hosts\"\nversion = \"1.2.0\"\n\
             api = \"1.0\"\nkind = \"component\"\npublisher = \"Example Corp\"\n\
             description = \"Lists hosts.\"\ncapabilities = [\"ui.status\", \"clipboard.read\"]\n\
             [entry]\ncomponent = \"x.wasm\"\n"
                .as_bytes(),
        );
        match manifest {
            Ok(m) => {
                let c = crabitty_plugin_ui::InstallConsent::new(
                    &m,
                    crabitty_plugin_api::TrustLevel::Unsigned,
                    true,
                    None,
                );
                let k = on_main(move || pt::install_consent(&c));
                if let Some(k) = k {
                    on_main(move || pt::click(k, "cancel"));
                    let answered = wait(Duration::from_secs(5), || {
                        on_main(pt::consent_answer).as_deref() == Some("cancelled")
                    });
                    say("install_consent", answered);
                }
            }
            Err(e) => say("install_consent", format!("manifest: {e}")),
        }

        // A management page: Devices, from the window's action.
        on_main(move || pt::perform(key, "manage_devices"));
        let mut page = None;
        wait(Duration::from_secs(10), || {
            page = on_main(pt::page_windows).into_iter().next();
            page.is_some()
        });
        say("page", format!("{page:?}"));
        if let Some((k, _)) = page {
            std::thread::sleep(Duration::from_secs(3));
            say("page_texts", on_main(move || pt::texts(k)).join(" | "));
            shot("devices", form_number(k));
            on_main(move || pt::close_by_person(k));
            let gone = wait(Duration::from_secs(5), || {
                on_main(pt::page_windows).is_empty()
            });
            say("page_closed", gone);
        }

        // A notification outside a bundle: the Dock icon instead, said once.
        on_main(move || pt::notify(key, "probe"));
        std::thread::sleep(Duration::from_millis(500));
        say(
            "notification",
            format!(
                "bundle={:?} said={}",
                on_main(pt::bundle_id),
                on_main(pt::notifications_said).join(" / ")
            ),
        );

        // An error a person must see: an action that cannot run shows as
        // the window's notice.
        on_main(move || pt::perform(key, "restore_windows"));
        let notice = wait(Duration::from_secs(5), || {
            on_main(testing::windows)
                .iter()
                .any(|w| w.key == key && w.banner.is_some())
        });
        say(
            "notice",
            format!(
                "{notice} {}",
                on_main(testing::windows)
                    .first()
                    .and_then(|w| w.banner.clone())
                    .unwrap_or_default()
            ),
        );

        // The file panel of Import Theme, a sheet of the window, cancelled.
        // Last: should the panel ever hold the main thread again, the
        // watchdog ends the run with what was said so far.
        on_main(move || pt::perform(key, "import_theme"));
        let shown = wait(Duration::from_secs(10), || on_main(pt::file_panel_open));
        let sheet = wait(Duration::from_secs(5), || {
            on_main(move || pt::sheet_on(key))
        });
        shot("import-theme", win.number);
        on_main(pt::cancel_file_panel);
        let ended = wait(Duration::from_secs(5), || {
            !on_main(pt::file_panel_open) && !on_main(move || pt::sheet_on(key))
        });
        say("file_panel", format!("{shown} {sheet} {ended}"));

        // The window shows a session, so closing it asks: the question is
        // answered Close (its second button) by a scripted answer. Without
        // one the alert held the main thread until the ten-minute limit
        // ended the child, in every run since closing asks.
        let before = pt::alerts_shown().len();
        for w in on_main(testing::windows) {
            let k = w.key;
            pt::script_alert(pt::Scripted {
                press: 1,
                tick: false,
                field: None,
                shot: false,
            });
            testing::later(move || testing::close_window(k));
        }
        let closed = wait(Duration::from_secs(30), || {
            on_main(testing::windows).is_empty()
        });
        say(
            "windows_closed",
            format!(
                "{closed} questions={} unanswered={}",
                pt::alerts_shown().len().saturating_sub(before),
                pt::alerts_waiting()
            ),
        );
    }

    // ----------------------------------------------------------- parent

    fn command(root: &Path, env: &[(String, String)], bin: &Path) -> Command {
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
        let _ = root;
        c
    }

    fn get<'a>(lines: &'a [(String, String)], key: &str) -> &'a str {
        lines
            .iter()
            .find(|(k, _)| k == key)
            .map_or("", |(_, v)| v.as_str())
    }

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

        let dir = PathBuf::from(format!("/tmp/cmp-{}", std::process::id()));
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
        let log = std::fs::File::create(dir.join("service.log")).expect("log");
        let mut service = command(&dir, &env, &session)
            .args(["daemon", "--foreground"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("start the service");
        let up = wait(Duration::from_secs(30), || {
            command(&dir, &env, &cli)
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
            let mut c = command(&dir, &env, &exe);
            c.env("SMOKE_STEP", "pages")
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
            println!("child: exit {:?}", child.wait().ok().and_then(|s| s.code()));
            let lines: Vec<(String, String)> = text
                .lines()
                .filter_map(|l| l.strip_prefix("smoke "))
                .map(|l| {
                    let (k, v) = l.split_once(' ').unwrap_or((l, ""));
                    (k.to_owned(), v.to_owned())
                })
                .collect();
            check(
                "the window opened",
                get(&lines, "ready") == "true",
                get(&lines, "ready"),
            );
            let host = get(&lines, "host_plugins");
            check(
                "the window app runs a plugin host with the bundled plugins",
                host.starts_with("true") && host.contains("io.zerkersec.audit-log"),
                host,
            );
            check(
                "the audit log's history opens as a tab of the window",
                get(&lines, "history_tab").starts_with("true "),
                get(&lines, "history_tab"),
            );
            // Broken, the command typed into the pane would never reach
            // an audit log (shell integration, capture or the plugin), the
            // search would not find it, would select the line about what
            // is searched instead of the first result (or put that line
            // elsewhere), Up and Enter would not open the page about what
            // is searched at its first line, or Esc would not bring the
            // search back with its query.
            check(
                "a command typed into the window's pane reaches the audit log",
                get(&lines, "history_logged").ends_with("logged=true"),
                get(&lines, "history_logged"),
            );
            check(
                "a search in the History tab finds it with the first result selected and the line about what is searched above it",
                get(&lines, "history_found").starts_with("true true "),
                get(&lines, "history_found"),
            );
            check(
                "Up selects the line about what is searched",
                get(&lines, "history_up").starts_with("true "),
                get(&lines, "history_up"),
            );
            check(
                "Enter on it opens the page about what is searched at its first line",
                get(&lines, "history_page").starts_with("true "),
                get(&lines, "history_page"),
            );
            check(
                "Esc goes back to the search with its query",
                get(&lines, "history_back").starts_with("true "),
                get(&lines, "history_back"),
            );
            check(
                "the Plugins window shows the audit log in a card",
                get(&lines, "plugins_window") == "true" && get(&lines, "plugins_card") == "true",
                get(&lines, "plugins_texts"),
            );
            check(
                "a plugin panel opens, a row selected turns its action on, the plugin closes it",
                get(&lines, "panel_open") == "true"
                    && get(&lines, "panel_row_action") == "Some(false) true"
                    && get(&lines, "panel_closed") == "true",
                &format!(
                    "open={} action={} closed={}",
                    get(&lines, "panel_open"),
                    get(&lines, "panel_row_action"),
                    get(&lines, "panel_closed")
                ),
            );
            check(
                "the first-use question arms its button after a moment and is answered",
                get(&lines, "first_use") == "Some(false) true true Some(\"allowed\") false",
                get(&lines, "first_use"),
            );
            check(
                "the install consent's Cancel answers no",
                get(&lines, "install_consent") == "true",
                get(&lines, "install_consent"),
            );
            let page = get(&lines, "page");
            check(
                "Devices opens a page window that shows something and closes",
                page.starts_with("Some(")
                    && !get(&lines, "page_texts").is_empty()
                    && get(&lines, "page_closed") == "true",
                &format!("{page} texts={}", get(&lines, "page_texts")),
            );
            check(
                "Import Theme shows the system's open panel as a sheet of the window, and Cancel ends it",
                get(&lines, "file_panel") == "true true true",
                get(&lines, "file_panel"),
            );
            let n = get(&lines, "notification");
            check(
                "a notification outside a bundle says why it is not shown",
                n.contains("bundle=None") && n.contains("needs the app bundle"),
                n,
            );
            let notice = get(&lines, "notice");
            check(
                "an action that cannot run shows as the window's notice",
                notice.starts_with("true") && notice.contains("from last time"),
                notice,
            );
            check(
                "the steps end: the window closes once its close question is answered, and no step ran into the time limit",
                get(&lines, "windows_closed").starts_with("true ")
                    && get(&lines, "watchdog").is_empty()
                    && lines.iter().any(|(k, _)| k == "exiting"),
                &format!(
                    "closed={} watchdog={}",
                    get(&lines, "windows_closed"),
                    get(&lines, "watchdog")
                ),
            );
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
