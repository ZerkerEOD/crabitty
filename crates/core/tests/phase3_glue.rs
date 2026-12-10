//! The second Phase 3 integration pass, headless (`docs/specs/daily-driver.md`
//! sections 3.6, 6, 7, 8, 9.4, 9.5, 12, 14.1, 14.3 and 21): windows started
//! with a profile, new tabs with detected profiles, bash and zsh panes with
//! shell integration through real PTYs (prompt marks, the command log,
//! long-command notifications, prompt jumps and command output selection),
//! inherited directories through OSC 7, the settings plumbing, the system
//! appearance in every window, the config actions, theme import and the
//! targeted font-fallback loop.
//!
//! Every config, theme, cache and script directory is a private temporary
//! one; shells run with a scrubbed environment and a temporary HOME, so the
//! user's files are never read. Shells that are not installed are skipped
//! with a visible `SKIP:` line.

#![cfg(unix)]

mod support;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::model::Profile;
use crabitty_config::{ActionRef, Sources};
use crabitty_core::action::ActionError;
use crabitty_core::events::CommandEvent;
use crabitty_core::instance::{Instance, PaneRequest};
use crabitty_core::layout::PaneId;
use crabitty_core::profile::{Detected, ShellKind};
use crabitty_core::render::{Image, SoftBackend};
use crabitty_core::{LaunchOptions, Pane, PaneLaunch, PaneOptions, Startup, TerminalWindow};
use crabitty_vt_core::Size;
use support::{RecordingHost, TestWaker, fonts, surface_for};

const TIMEOUT: Duration = Duration::from_secs(20);

fn which(prog: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_string_lossy()
        .split(':')
        .map(|d| PathBuf::from(d).join(prog))
        .find(|p| p.is_file())
}

/// A private directory (mode 0700), removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let i = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("core-glue-{}-{tag}-{i}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join("home")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(p)
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The test fonts and Phase 2 colours, `/bin/sh` with a `$ ` prompt.
const BASE: &str = "theme = \"classic\"\n\
    [font]\nfamily = [\"TestMono\"]\nsize = 12.0\nhinting = \"none\"\n\
    [cursor]\nblink = false\n\
    [shell]\nprogram = \"/bin/sh\"\nlogin = false\nenv = { PS1 = \"$ \" }\n";

/// A window from a [`Startup`] over `user` (a private config file).
struct Live {
    window: TerminalWindow,
    waker: Arc<TestWaker>,
    host: RecordingHost,
    backend: SoftBackend,
    img: Image,
    seen: u64,
}

impl Live {
    fn start(user: &Path, launch: &LaunchOptions, cache: Option<PathBuf>) -> Self {
        let sources = Sources {
            user: Some(user.to_path_buf()),
            ..Sources::default()
        };
        let startup = Startup::load_from(sources, cache);
        assert!(startup.load_ok, "{:?}", startup.diagnostics);
        let waker = Arc::new(TestWaker::default());
        let pane = startup
            .spawn_pane(launch, &[], waker.clone())
            .expect("spawn the first pane");
        let surface = surface_for(Size::new(80, 24), &startup.config);
        let mut window = TerminalWindow::create_with_fonts(startup, pane, fonts(), surface);
        window.disable_discovery();
        Self::from_window(window, waker)
    }

    fn from_window(window: TerminalWindow, waker: Arc<TestWaker>) -> Self {
        Self {
            window,
            waker,
            host: RecordingHost::default(),
            backend: SoftBackend::new(),
            img: Image::new(1, 1),
            seen: 0,
        }
    }

    fn pump(&mut self) {
        self.seen = self.waker.wait_past(self.seen, Duration::from_millis(20));
        self.window.on_wake(&mut self.host, Instant::now());
        self.window
            .render(&mut self.backend, &mut self.img, Instant::now())
            .expect("soft render");
    }

    fn until(&mut self, what: &str, mut cond: impl FnMut(&Self) -> bool) {
        let end = Instant::now() + TIMEOUT;
        while Instant::now() < end {
            if cond(self) {
                self.window.on_wake(&mut self.host, Instant::now());
                return;
            }
            self.pump();
        }
        let screens: Vec<String> = self
            .window
            .pane_ids()
            .into_iter()
            .map(|p| format!("--- {p:?}\n{}", self.text(p)))
            .collect();
        assert!(
            cond(self),
            "timed out waiting for {what}:\n{}",
            screens.join("\n")
        );
    }

    fn act(&mut self, action: &str) -> Result<(), ActionError> {
        let a = ActionRef::parse(action).unwrap();
        self.window.perform(&mut self.host, &a)
    }

    fn text(&self, pane: PaneId) -> String {
        let t = self.window.pane_by_id(pane).unwrap().lock();
        (0..t.size().rows)
            .filter_map(|r| {
                t.grid()
                    .active_row(r)
                    .map(|row| row.text().trim_end().to_owned())
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn type_line(&mut self, pane: PaneId, line: &str) {
        self.window
            .pane_by_id(pane)
            .unwrap()
            .write(format!("{line}\r").into_bytes());
    }

    /// Waits for `n` OSC 133 D marks recorded by the command log.
    fn commands(&mut self, n: usize, log: &mut Vec<CommandEvent>) {
        let shared = self.window.command_log().clone();
        self.until(&format!("{n} finished commands"), |_| {
            log.extend(shared.drain());
            log.iter()
                .filter(|e| matches!(e, CommandEvent::Finished(_)))
                .count()
                >= n
        });
    }
}

fn write_config(dir: &Scratch, extra: &str) -> PathBuf {
    let user = dir.path("config/config.toml");
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(&user, format!("{BASE}{extra}")).unwrap();
    user
}

// ------------------------------------------------------------ profiles

#[test]
fn a_window_started_with_a_profile_runs_it_and_an_unknown_one_falls_back() {
    let dir = Scratch::new("profile-start");
    let user = write_config(
        &dir,
        "[profile.work]\ntitle = \"Work\"\nprogram = \"/bin/sh\"\n\
         env = { GLUE_MARK = \"from-profile\" }\ntheme = \"coral-reef\"\n",
    );
    let launch = LaunchOptions {
        profile: Some("work".into()),
        ..LaunchOptions::default()
    };
    let mut l = Live::start(&user, &launch, None);
    let first = l.window.focused_pane();
    assert_eq!(l.window.pane_profile(first), Some("work"));
    assert_eq!(l.window.pane_integrated(first), Some(false), "sh: none");
    assert_eq!(
        l.window.tab_title(l.window.active_tab()).as_deref(),
        Some("Work")
    );
    // The profile's theme is this pane's colours, not the window's.
    let coral = crabitty_config::parse_str("theme = \"coral-reef\"", crabitty_config::Layer::User)
        .unwrap()
        .config
        .colors
        .background;
    let bg = |l: &Live, p: PaneId| {
        let c = l.window.pane_by_id(p).unwrap().lock().background_color();
        [c.r, c.g, c.b]
    };
    assert_eq!(bg(&l, first), [coral.r, coral.g, coral.b]);
    assert_eq!(l.window.config().colors.background.r, 0, "window: classic");
    l.until("the prompt", |l| l.text(first).contains('$'));
    l.type_line(first, "echo M=$GLUE_MARK");
    l.until("the profile's env", |l| {
        l.text(first).contains("M=from-profile")
    });
    // A new tab without a profile runs [shell] in the window's colours.
    l.act("new_tab").unwrap();
    let second = l.window.focused_pane();
    assert_eq!(l.window.pane_profile(second), None);
    assert_eq!(
        bg(&l, second),
        [0, 0, 0],
        "the profile's theme stays in its pane"
    );
    l.window.shutdown();

    // An unknown --profile: the default runs, with a warning banner.
    let launch = LaunchOptions {
        profile: Some("nope".into()),
        ..LaunchOptions::default()
    };
    let mut l = Live::start(&user, &launch, None);
    assert_eq!(l.window.pane_profile(l.window.focused_pane()), None);
    let banner = l.window.banner().unwrap_or_default().to_owned();
    assert!(banner.contains("no profile named"), "{banner}");
    l.window.shutdown();
}

fn fake_detected() -> Vec<Detected> {
    vec![Detected {
        id: "auto:shell:/bin/sh".into(),
        kind: ShellKind::Other,
        profile: Profile {
            title: Some("detected sh".into()),
            program: Some("/bin/sh".into()),
            env: Some([("GLUE_DET".to_owned(), "yes".to_owned())].into()),
            ..Profile::default()
        },
    }]
}

#[test]
fn a_new_tab_with_a_detected_profile() {
    let dir = Scratch::new("detected");
    let user = write_config(&dir, "");
    let mut l = Live::start(&user, &LaunchOptions::default(), None);
    // A fake detection result instead of the machine's shells.
    l.window.process_state().set_detected(fake_detected());
    l.pump();
    l.pump();
    let id = "new_tab:auto:shell:/bin/sh";
    let entry = l
        .window
        .registry()
        .dynamic()
        .iter()
        .find(|e| e.action.to_string() == id)
        .cloned()
        .expect("a palette entry for the detected profile");
    assert_eq!(entry.title, "New tab: detected sh");
    assert!(
        l.window
            .profile_entries()
            .iter()
            .any(|e| e.id == "auto:shell:/bin/sh" && e.detected),
        "the new-tab drop-down lists it"
    );
    l.act(id).unwrap();
    let pane = l.window.focused_pane();
    assert_eq!(l.window.pane_profile(pane), Some("auto:shell:/bin/sh"));
    assert_eq!(
        l.window.tab_title(l.window.active_tab()).as_deref(),
        Some("detected sh")
    );
    l.until("the prompt", |l| l.text(pane).contains('$'));
    l.type_line(pane, "echo D=$GLUE_DET");
    l.until("the detected profile's env", |l| {
        l.text(pane).contains("D=yes")
    });
    // Unknown ids are refused, not started.
    let before = l.window.tabs().len();
    assert!(l.act("new_tab:auto:shell:/nonexistent").is_err());
    assert_eq!(l.window.tabs().len(), before);
    l.window.shutdown();
}

#[test]
fn detection_runs_after_the_first_frame_and_fills_its_cache() {
    let dir = Scratch::new("detect-cache");
    let user = write_config(&dir, "");
    let cache = dir.path("cache/startup.bin");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    let mut l = Live::start(&user, &LaunchOptions::default(), Some(cache.clone()));
    let profiles = cache.with_file_name(crabitty_core::profile::CACHE_FILE_NAME);
    assert!(!profiles.exists(), "nothing before the first frame");
    l.pump();
    l.until("the detection cache", |_| profiles.is_file());
    // What was cached is what detection found on this machine.
    let cached =
        crabitty_core::profile::load_cache(&profiles, crabitty_core::profile::inputs_fingerprint())
            .expect("a valid cache");
    assert_eq!(cached, crabitty_core::profile::detect());
    l.window.shutdown();
}

// ------------------------------------------------------- shell integration

/// A spawner running the requested profile with our integration through a
/// real PTY, in a scrubbed environment with a private HOME and a private
/// scripts directory.
fn integrated_spawner(
    scratch: &Scratch,
    waker: Arc<TestWaker>,
    requests: Arc<Mutex<Vec<PaneRequest>>>,
) -> crabitty_core::instance::PaneSpawner {
    let home = scratch.home();
    let scripts = scratch.path("shell-integration");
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
    Box::new(move |req: &PaneRequest| {
        requests.lock().unwrap().push(req.clone());
        let var = |k: &str| base.get(k).map(OsString::from);
        let launch = LaunchOptions {
            working_directory: req.working_directory.clone(),
            command: req.command.clone(),
            ..LaunchOptions::default()
        };
        let pc = crabitty_core::env::pane_command_with(
            &req.config,
            &launch,
            &[],
            &crabitty_core::env::SpawnEnv {
                windows: false,
                var: &var,
                scripts_dir: Some(scripts.clone()),
            },
        );
        let mut command = pc.command;
        command.inherit_env = false;
        let mut env: Vec<(OsString, Option<OsString>)> = base
            .iter()
            .map(|(k, v)| (OsString::from(k), Some(OsString::from(v))))
            .collect();
        env.append(&mut command.env);
        command.env = env;
        let program = PaneLaunch::program_name(&command.program);
        let size = Size::new(req.size.cols, req.size.rows);
        let mut pane = Pane::spawn_local(
            PaneOptions {
                command,
                size: req.size,
                engine: crabitty_core::apply::engine_config(&req.config, size),
            },
            waker.clone(),
        )?;
        pane.set_launch(PaneLaunch {
            profile: req.profile.clone(),
            integrated: pc.integrated,
            integration_error: pc.error.map(|e| e.to_string()),
            warning: None,
            program,
            jobs_token: pc.jobs_token,
            remote: pc.remote,
        });
        Ok(pane)
    })
}

/// bash or zsh in a new tab of a window whose first pane is `/bin/sh`
/// without integration: marks, the command log, a long-command
/// notification, prompt jumps, command output selection and copy, and the
/// "needs shell integration" answer in the plain pane.
fn shell_session(shell: &str) {
    let Some(program) = which(shell) else {
        eprintln!("SKIP: {shell} is not installed");
        return;
    };
    let dir = Scratch::new(shell);
    std::fs::write(dir.home().join(".bashrc"), "PS1='$ '\n").unwrap();
    std::fs::write(dir.home().join(".zshrc"), "PS1='$ '\n").unwrap();
    let user = write_config(
        &dir,
        &format!(
            "[notifications]\nwhen = \"always\"\ncommand_finished_seconds = 1\n\
             [profile.integrated]\nprogram = \"{}\"\nworking_directory = \"{}\"\n",
            program.display(),
            dir.home().display()
        ),
    );
    // The first pane starts in the private HOME, so new tabs inherit it.
    let launch = LaunchOptions {
        working_directory: Some(dir.home()),
        ..LaunchOptions::default()
    };
    let mut l = Live::start(&user, &launch, None);
    let plain = l.window.focused_pane();
    assert_eq!(l.window.pane_integrated(plain), Some(false));
    l.until("the plain prompt", |l| l.text(plain).contains('$'));
    // No marks and no integration: the prompt actions say why.
    for a in ["scroll_to_previous_prompt", "select_command_output"] {
        match l.act(a) {
            Err(ActionError::Unavailable(m)) => assert_eq!(m, "needs shell integration", "{a}"),
            other => panic!("{a}: {other:?}"),
        }
    }
    let requests = Arc::new(Mutex::new(Vec::new()));
    let spawner = integrated_spawner(&dir, l.waker.clone(), requests.clone());
    l.window.set_pane_spawner(spawner);
    l.window.command_log().attach();
    l.act("new_tab:integrated").unwrap();
    let pane = l.window.focused_pane();
    assert_eq!(l.window.pane_integrated(pane), Some(true), "{shell}");
    assert_eq!(l.window.pane_profile(pane), Some("integrated"));
    let mut log = Vec::new();
    // The first prompt's D (no command yet) may or may not come; count
    // from what is there after the first prompt.
    l.until("the integrated prompt", |l| l.text(pane).contains('$'));
    std::thread::sleep(Duration::from_millis(300));
    l.pump();
    log.extend(l.window.command_log().drain());
    let base = log
        .iter()
        .filter(|e| matches!(e, CommandEvent::Finished(_)))
        .count();
    l.type_line(pane, "true");
    l.commands(base + 1, &mut log);
    l.type_line(pane, "false");
    l.commands(base + 2, &mut log);
    l.type_line(pane, "sleep 1.3");
    l.commands(base + 3, &mut log);
    l.type_line(pane, "echo glue-out");
    l.commands(base + 4, &mut log);
    let finished: Vec<_> = log
        .iter()
        .filter_map(|e| match e {
            CommandEvent::Finished(r) => Some(r.clone()),
            CommandEvent::Gap { .. } => None,
        })
        .skip(base)
        .collect();
    assert_eq!(finished[0].exit_code, Some(0), "true: {finished:?}");
    assert_eq!(finished[1].exit_code, Some(1), "false");
    let slept = finished[2].duration.expect("timed from C to D");
    assert!(slept >= Duration::from_millis(1200), "{slept:?}");
    assert!(slept < Duration::from_secs(10), "{slept:?}");
    assert!(
        finished
            .iter()
            .all(|r| r.pane == pane && r.window == l.window.id())
    );
    assert!(
        finished[3]
            .cwd
            .as_deref()
            .is_some_and(|c| Path::new(c) == dir.home()),
        "OSC 7 directory recorded: {:?}",
        finished[3].cwd
    );
    // One notification for the long command, none for the short ones.
    let long: Vec<_> = l
        .host
        .shown
        .iter()
        .filter(|n| n.body.starts_with("Took"))
        .collect();
    assert_eq!(long.len(), 1, "{:?}", l.host.shown);
    assert_eq!(long[0].source.2, pane);

    // Select and copy the last command's output.
    l.act("select_command_output").unwrap();
    let sel = l.window.selection_text().unwrap_or_default();
    assert!(sel.contains("glue-out"), "{sel:?}");
    assert!(!sel.contains("echo glue-out"), "output only: {sel:?}");
    l.act("copy_command_output").unwrap();
    assert!(
        l.host
            .clipboard
            .last()
            .is_some_and(|(_, t)| t.contains("glue-out")),
        "{:?}",
        l.host.clipboard
    );
    // The copy is confirmed in the window.
    assert!(
        l.window.toast().is_some_and(|t| t.starts_with("Copied")),
        "{:?}",
        l.window.toast()
    );

    // Push the prompts into the scrollback, then jump back to them.
    l.type_line(pane, "seq 1 60");
    l.commands(base + 5, &mut log);
    assert_eq!(l.window.scroll_back(), 0);
    l.act("scroll_to_previous_prompt").unwrap();
    let back = l.window.scroll_back();
    assert!(back > 0, "jumped into the scrollback");
    l.act("scroll_to_previous_prompt").unwrap();
    assert!(l.window.scroll_back() > back, "further back");
    l.act("scroll_to_next_prompt").unwrap();
    assert_eq!(l.window.scroll_back(), back, "and forward again");

    // A new tab inherits the directory OSC 7 reported (spec 3.6).
    let sub = dir.home().join("sub dir");
    std::fs::create_dir_all(&sub).unwrap();
    l.type_line(pane, "cd 'sub dir'");
    l.commands(base + 6, &mut log);
    l.until("the OSC 7 directory", |l| {
        l.window
            .pane_working_directory(pane)
            .is_some_and(|w| Path::new(&w.path) == sub)
    });
    l.act("new_tab:integrated").unwrap();
    let wd = requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .working_directory
        .clone();
    assert_eq!(wd.as_deref(), Some(sub.as_path()));
    l.window.shutdown();
}

#[test]
fn bash_with_integration_end_to_end() {
    shell_session("bash");
}

#[test]
fn zsh_with_integration_end_to_end() {
    shell_session("zsh");
}

#[test]
fn inherit_refuses_foreign_and_traversing_osc7_directories() {
    let dir = Scratch::new("osc7");
    let cwd = dir.path("start");
    std::fs::create_dir_all(&cwd).unwrap();
    let user = write_config(&dir, "");
    let launch = LaunchOptions {
        working_directory: Some(cwd.clone()),
        ..LaunchOptions::default()
    };
    let mut l = Live::start(&user, &launch, None);
    let first = l.window.focused_pane();
    l.until("the prompt", |l| l.text(first).contains('$'));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let spawner = integrated_spawner(&dir, l.waker.clone(), requests.clone());
    l.window.set_pane_spawner(spawner);
    let canonical = std::fs::canonicalize(&cwd).unwrap();
    for (n, hostile) in [
        "file://evil.example/etc",
        "file:///tmp/../etc",
        "file:///nonexistent/dir",
    ]
    .into_iter()
    .enumerate()
    {
        l.type_line(
            first,
            &format!("printf '\\033]7;{hostile}\\033\\\\'; echo sent-{n}"),
        );
        l.until("the report", |l| {
            l.text(first).contains(&format!("sent-{n}"))
        });
        l.act("split_right").unwrap();
        let wd = requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .working_directory
            .clone();
        // Refused: the program's own directory instead (Linux), never the
        // reported one.
        assert_ne!(wd.as_deref(), Some(Path::new("/etc")), "{hostile}");
        if cfg!(target_os = "linux") {
            assert_eq!(wd.as_deref(), Some(canonical.as_path()), "{hostile}");
        }
        l.act("close_pane").unwrap();
    }
    l.window.shutdown();
}

// ------------------------------------------------- instance services

/// Two windows of one instance over a private config file.
struct TwoWindows {
    instance: Instance,
    a: Live,
    b: Live,
    user: PathBuf,
    _dir: Scratch,
}

impl TwoWindows {
    fn new(tag: &str, extra: &str, prefers_dark: Option<bool>) -> Self {
        let dir = Scratch::new(tag);
        let user = write_config(&dir, extra);
        let mut instance = Instance::new();
        let mk = |instance: &mut Instance| {
            let sources = Sources {
                user: Some(user.clone()),
                prefers_dark,
                ..Sources::default()
            };
            let startup = Startup::load_from(sources, None);
            assert!(startup.load_ok, "{:?}", startup.diagnostics);
            let waker = Arc::new(TestWaker::default());
            let pane = startup
                .spawn_pane(&LaunchOptions::default(), &[], waker.clone())
                .unwrap();
            let surface = surface_for(Size::new(80, 24), &startup.config);
            let mut w = TerminalWindow::create_with_fonts(startup, pane, fonts(), surface);
            w.disable_discovery();
            instance.attach(&mut w);
            Live::from_window(w, waker)
        };
        let mut a = mk(&mut instance);
        let b = mk(&mut instance);
        let info = a.window.take_startup_info().unwrap();
        let config = a.window.config().clone();
        let faces = a.window.cached_faces();
        instance
            .start_config_service(info, config, faces, a.waker.clone())
            .unwrap();
        a.pump();
        Self {
            instance,
            a,
            b,
            user,
            _dir: dir,
        }
    }

    /// Hands the instance's reloads to both windows until `cond`.
    fn until(&mut self, what: &str, cond: impl Fn(&Self) -> bool) {
        let end = Instant::now() + TIMEOUT;
        while Instant::now() < end {
            for ev in self.instance.take_reloads() {
                self.a.window.config_reloaded(&mut self.a.host, ev.clone());
                self.b.window.config_reloaded(&mut self.b.host, ev);
            }
            if cond(self) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for {what}");
    }
}

fn bg_of(w: &TerminalWindow) -> [u8; 3] {
    let c = w.pane().lock().background_color();
    [c.r, c.g, c.b]
}

#[test]
fn prefers_dark_changes_the_colours_of_every_window() {
    let extra = "";
    let mut t = TwoWindows::new(
        "appearance",
        // `theme` comes before any table.
        extra,
        Some(true),
    );
    // Replace the theme line with a dark/light choice.
    let text = std::fs::read_to_string(&t.user).unwrap().replace(
        "theme = \"classic\"",
        "theme = { dark = \"abyssal\", light = \"sand-dollar\" }",
    );
    std::fs::write(&t.user, text).unwrap();
    let theme_bg = |name: &str| {
        let c = crabitty_config::parse_str(
            &format!("theme = \"{name}\""),
            crabitty_config::Layer::User,
        )
        .unwrap()
        .config
        .colors
        .background;
        [c.r, c.g, c.b]
    };
    let (dark, light) = (theme_bg("abyssal"), theme_bg("sand-dollar"));
    assert_ne!(dark, light);
    t.until("the dark theme", |t| {
        bg_of(&t.a.window) == dark && bg_of(&t.b.window) == dark
    });
    t.instance.set_prefers_dark(Some(false));
    t.until("the light theme in both windows", |t| {
        bg_of(&t.a.window) == light
            && bg_of(&t.b.window) == light
            && t.a.window.config().colors.background == t.b.window.config().colors.background
    });
    // Through a window works the same (one process state).
    t.b.window.set_prefers_dark(Some(true));
    t.until("dark again", |t| {
        bg_of(&t.a.window) == dark && bg_of(&t.b.window) == dark
    });
    t.instance.shutdown();
    t.a.window.shutdown();
    t.b.window.shutdown();
}

#[test]
fn settings_model_and_apply_setting_write_the_user_file_and_reload() {
    let mut t = TwoWindows::new(
        "settings",
        "# keep this comment\n[scrollback]\nlines = 500\n",
        None,
    );
    assert_eq!(
        t.instance.user_config_path().as_deref(),
        Some(t.user.as_path())
    );
    let model = t.instance.settings_model();
    let row = model.row("scrollback.lines").expect("a row per key");
    assert_eq!(
        row.source,
        crabitty_core::settings::ValueSource::User,
        "{row:?}"
    );
    t.instance
        .apply_setting(&[crabitty_config::edit::Edit::set("scrollback.lines", 777)])
        .unwrap();
    let text = std::fs::read_to_string(&t.user).unwrap();
    assert!(text.contains("# keep this comment"), "lossless: {text}");
    assert!(text.contains("lines = 777"), "{text}");
    t.until("the reload in both windows", |t| {
        t.a.window.config().scrollback.lines.get() == Some(777)
            && t.b.window.config().scrollback.lines.get() == Some(777)
    });
    // The model follows the reload.
    let model = t.instance.settings_model();
    assert_eq!(
        model.row("scrollback.lines").unwrap().current,
        Some(crabitty_config::edit::Value::Integer(777))
    );
    // An invalid value is refused and the file is untouched.
    let before = std::fs::read(&t.user).unwrap();
    assert!(
        t.instance
            .apply_setting(&[crabitty_config::edit::Edit::set("scrollback.lines", "lots")])
            .is_err()
    );
    assert_eq!(std::fs::read(&t.user).unwrap(), before);
    t.instance.shutdown();
    t.a.window.shutdown();
    t.b.window.shutdown();
}

/// A theme chosen in the palette lasts until the program quits ("Until you quit", not
/// "Command line (-o)", and editable); choosing one on the settings screen
/// saves it to the file and drops the session choice.
#[test]
fn the_settings_theme_picker_saves_and_replaces_the_session_theme() {
    use crabitty_core::settings::ValueSource;
    let mut t = TwoWindows::new("theme-session", "", None);
    let source = |t: &TwoWindows| t.instance.settings_model().row("theme").unwrap().source;
    assert_eq!(
        source(&t),
        ValueSource::User,
        "the test config names a theme"
    );
    let theme_of = |w: &TerminalWindow| match &w.config().theme {
        crabitty_config::model::ThemeSetting::Name(n) => n.clone(),
        other => format!("{other:?}"),
    };
    t.a.act("set_theme:tidepool").unwrap();
    t.until("the session theme in both windows", |t| {
        theme_of(&t.a.window) == "tidepool" && theme_of(&t.b.window) == "tidepool"
    });
    let row = t.instance.settings_model().row("theme").unwrap().clone();
    assert_eq!(row.source, ValueSource::Session);
    assert!(row.editable);
    t.instance
        .apply_setting(&[crabitty_config::edit::Edit::set("theme", "abyssal")])
        .unwrap();
    assert!(
        std::fs::read_to_string(&t.user)
            .unwrap()
            .contains("abyssal")
    );
    assert_eq!(t.a.window.process_state().config().theme(), None);
    t.until("the saved theme in both windows", |t| {
        theme_of(&t.a.window) == "abyssal" && theme_of(&t.b.window) == "abyssal"
    });
    assert_eq!(source(&t), ValueSource::User);
    t.instance.shutdown();
    t.a.window.shutdown();
    t.b.window.shutdown();
}

// ------------------------------------------------------- config actions

#[test]
fn open_config_file_creates_it_and_reload_config_reads_it() {
    let dir = Scratch::new("config-actions");
    let user = write_config(&dir, "");
    let mut l = Live::start(&user, &LaunchOptions::default(), None);
    l.pump();
    // The file exists: opened with every setting and default key it does
    // not mention added as comments, its own lines kept as they were, and
    // loading to the same settings.
    l.act("open_config_file").unwrap();
    assert_eq!(l.host.opened_files, std::slice::from_ref(&user));
    let filled = std::fs::read_to_string(&user).unwrap();
    assert!(
        filled.starts_with(&crabitty_core::settings::reference::first_line()),
        "{filled}"
    );
    for line in BASE.lines() {
        assert!(filled.lines().any(|l| l == line), "{line:?} is gone");
    }
    assert!(filled.contains("\n[keybinds]\n"), "{filled}");
    assert_eq!(
        crabitty_config::parse_str(&filled, crabitty_config::Layer::User)
            .unwrap()
            .config,
        crabitty_config::parse_str(BASE, crabitty_config::Layer::User)
            .unwrap()
            .config
    );
    // reload_config reads the files now (no watcher needed).
    std::fs::write(&user, format!("{BASE}[scrollback]\nlines = 4321\n")).unwrap();
    l.act("reload_config").unwrap();
    assert_eq!(l.window.config().scrollback.lines.get(), Some(4321));
    // A broken file: the error banner, the old configuration stays.
    std::fs::write(&user, "[scrollback]\nlines = \"many\"\n").unwrap();
    l.act("reload_config").unwrap();
    assert_eq!(l.window.config().scrollback.lines.get(), Some(4321));
    assert!(l.window.banner().is_some_and(|b| b.contains("config.toml")));
    l.window.shutdown();

    // A missing file is created first, holding the reference config file
    // of this system.
    let fresh = dir.path("other/config.toml");
    let sources = Sources {
        user: Some(fresh.clone()),
        ..Sources::default()
    };
    let startup = Startup::load_from(sources, None);
    let waker = Arc::new(TestWaker::default());
    let pane = startup
        .spawn_pane(
            &LaunchOptions {
                command: vec!["/bin/sh".into()],
                ..LaunchOptions::default()
            },
            &[],
            waker.clone(),
        )
        .unwrap();
    let surface = surface_for(Size::new(80, 24), &startup.config);
    let mut w = TerminalWindow::create_with_fonts(startup, pane, fonts(), surface);
    w.disable_discovery();
    let mut l = Live::from_window(w, waker);
    l.act("open_config_file").unwrap();
    assert_eq!(l.host.opened_files, std::slice::from_ref(&fresh));
    let text = std::fs::read_to_string(&fresh).unwrap();
    assert_eq!(
        text,
        crabitty_core::settings::reference::reference_text(
            crabitty_core::keybind::System::current()
        )
    );
    l.window.shutdown();
}

#[test]
fn import_theme_from_a_picked_fixture_file() {
    let dir = Scratch::new("import");
    let user = write_config(&dir, "");
    let mut l = Live::start(&user, &LaunchOptions::default(), None);
    l.act("import_theme").unwrap();
    let (token, purpose) = *l.host.picks.last().expect("a file request");
    assert_eq!(purpose, crabitty_core::FilePurpose::ImportTheme);
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../theme/tests/fixtures/kelp.itermcolors");
    l.window.file_picked(&mut l.host, token, Some(fixture));
    let banner = l.window.banner().unwrap_or_default().to_owned();
    assert!(banner.starts_with("Imported"), "{banner}");
    let themes: Vec<PathBuf> = std::fs::read_dir(user.parent().unwrap().join("themes"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(themes.len(), 1, "{themes:?}");
    let name = themes[0]
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(banner.contains(&name), "{banner}");
    // The imported theme is listed and can be chosen.
    l.until("the theme list", |l| {
        l.window
            .registry()
            .dynamic()
            .iter()
            .any(|e| e.action.to_string() == format!("set_theme:{name}"))
    });
    // A file that is no scheme: a failure banner, nothing written.
    let bogus = dir.path("bogus.conf");
    std::fs::write(&bogus, "nothing to see\n").unwrap();
    l.window.file_picked(&mut l.host, token, Some(bogus));
    let banner = l.window.banner().unwrap_or_default().to_owned();
    assert!(banner.starts_with("Theme import failed"), "{banner}");
    l.window.shutdown();
}

// ------------------------------------------------- targeted font fallback

#[test]
fn targeted_font_fallback_loop_in_the_window() {
    use crabitty_text::test_fonts;
    let mut h = support::Harness::new(20, 3);
    // Discovery finds TestMono only; afterwards the targeted search may look
    // at every test font (the window uses its one file plan for both).
    h.window
        .set_discovery_files(vec![test_fonts::path("TestMono-Regular.ttf")]);
    h.render();
    for _ in 0..25 {
        h.wake();
        std::thread::sleep(Duration::from_millis(20));
    }
    h.window.set_discovery_files(test_fonts::all());
    // α is in TestFallback; U+0E01 is in no test font; column 3 is empty.
    h.output("\u{3b1}\u{e01}".as_bytes());
    let cells = [
        h.window.geometry().cell_rect(0, 0),
        h.window.geometry().cell_rect(1, 0),
        h.window.geometry().cell_rect(3, 0),
    ];
    let pixels = |img: &Image, cell: [u32; 4]| -> Vec<u8> {
        let mut out = Vec::new();
        for y in cell[1]..cell[1] + cell[3] {
            let s = ((y * img.width + cell[0]) * 4) as usize;
            out.extend_from_slice(&img.pixels[s..s + (cell[2] * 4) as usize]);
        }
        out
    };
    let before = h.render();
    let blank = pixels(&before, cells[2]);
    assert_eq!(
        pixels(&before, cells[0]),
        blank,
        "a cluster waiting for its search is blank, not the box"
    );
    assert_eq!(pixels(&before, cells[1]), blank);
    let end = Instant::now() + TIMEOUT;
    let mut img = before;
    while Instant::now() < end && pixels(&img, cells[0]) == blank {
        h.wake();
        img = h.render();
        std::thread::sleep(Duration::from_millis(20));
    }
    let boxed = pixels(&img, cells[1]);
    assert_ne!(
        boxed, blank,
        "no face covers the second: the box once answered"
    );
    assert_ne!(
        pixels(&img, cells[0]),
        blank,
        "the targeted search installed a face for the first cluster"
    );
    assert_ne!(pixels(&img, cells[0]), boxed);
    h.window.shutdown();
}

/// Daily-driver spec 14.3: an icon (private-use code point) printed before
/// the first frame is blank in it, never the replacement box, and is drawn
/// from the icon font once the search by code point answers, without
/// waiting for a later wake; a code point no font has turns into the box
/// only then.
#[test]
fn an_icon_is_blank_until_its_face_is_found_never_a_box() {
    use crabitty_text::test_fonts;
    let mut h = support::Harness::new(20, 3);
    h.window.set_discovery_files(vec![
        test_fonts::path("TestMono-Regular.ttf"),
        test_fonts::path("TestSymbols-Regular.ttf"),
    ]);
    // U+F0E7 is in TestSymbols; U+E999 is in no test font; then text, so
    // neither may spread into the next cell.
    h.output("\u{F0E7}x\u{E999}x\x1b[?25l".as_bytes());
    let cell = |h: &support::Harness, col| h.window.geometry().cell_rect(col, 0);
    let pixels = |img: &Image, cell: [u32; 4]| -> Vec<u8> {
        let mut out = Vec::new();
        for y in cell[1]..cell[1] + cell[3] {
            let s = ((y * img.width + cell[0]) * 4) as usize;
            out.extend_from_slice(&img.pixels[s..s + (cell[2] * 4) as usize]);
        }
        out
    };
    let (icon, unknown, empty) = (cell(&h, 0), cell(&h, 2), cell(&h, 6));
    let first = h.render();
    let blank = pixels(&first, empty);
    assert_eq!(
        pixels(&first, icon),
        blank,
        "first frame: no box for the icon"
    );
    assert_eq!(pixels(&first, unknown), blank, "nor for the unknown one");
    let end = Instant::now() + TIMEOUT;
    let mut img = first;
    let mut frames = 1;
    while Instant::now() < end && (pixels(&img, icon) == blank || pixels(&img, unknown) == blank) {
        // Every frame in between: the icon is blank or the glyph.
        h.wake();
        img = h.render();
        frames += 1;
        std::thread::sleep(Duration::from_millis(5));
    }
    let boxed = pixels(&img, unknown);
    assert_ne!(boxed, blank, "U+E999 draws the box once answered");
    assert_ne!(
        pixels(&img, icon),
        blank,
        "U+F0E7 drawn after {frames} frames"
    );
    assert_ne!(
        pixels(&img, icon),
        boxed,
        "U+F0E7 from TestSymbols, not the box"
    );
    h.window.shutdown();
}
