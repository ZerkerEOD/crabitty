//! Window smoke tests (renderer spec sections 13.4 and 13.5), each in an
//! isolated display so nothing opens on the user's session:
//!
//! - X11: `xvfb-run` (a private Xvfb server; Mesa llvmpipe);
//! - Wayland: `cage` with `WLR_BACKENDS=headless` (a private wlroots
//!   compositor without outputs on any real screen).
//!
//! Each test re-runs this test binary as the child (`smoke_child`, which
//! does nothing unless `SMOKE_CHILD=1`) inside the display, with
//! `WAYLAND_DISPLAY`, `DISPLAY` and the compositor instance variables of
//! the parent session removed, and with `HOME` and the XDG directories in
//! a fresh temporary directory (htop and btop write their configuration
//! there, and the startup cache goes there). Tests skip, with a message on
//! standard error, where the display tools or the programs are missing.
//!
//! The child's environment does not depend on the host's desktop services
//! (the same rules as `crates/cli/tests/startup_trace.rs`):
//! - no session bus: `DBUS_SESSION_BUS_ADDRESS` names a socket that does
//!   not exist (removing the variable is not enough: GIO then finds
//!   `$XDG_RUNTIME_DIR/bus`, or autolaunches a bus with `dbus-launch`);
//! - `GTK_A11Y=test`, GTK's in-process accessibility backend (the AT-SPI
//!   backend warns where no `org.a11y.Bus` service exists, as on CI);
//! - the GTK variables of start-up rule 1 for the GTK version linked
//!   (`hermitty_shell_gtk::smoke_gtk_env`: GTK 4.14 has no `GDK_DISABLE`);
//! - under cage the child runs without `DISPLAY`, so nothing starts cage's
//!   lazy Xwayland (Mesa's Vulkan device-select layer connects to it when
//!   EGL tries zink on a machine without a DRM render node, which cost
//!   about 5 s on the CI runner);
//! - checks read standard output and standard error together where it
//!   matters: Debian's and Ubuntu's `xvfb-run` run the program as
//!   `"$@" 2>&1`, Arch's keeps the streams apart.
//!
//! `WLR_RENDERER=pixman` in the environment makes cage behave as on the
//! CI runner (no DRM render node for clients; llvmpipe).
//!
//! `SMOKE_SHOT_DIR`, when set, receives PNG screenshots of the read-backs.

#![cfg(target_os = "linux")]

use std::io::Read;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The child: opens the window and runs the plan from the environment.
#[test]
fn smoke_child() {
    if std::env::var_os("SMOKE_CHILD").is_none() {
        return;
    }
    match hermitty_shell_gtk::smoke_from_env() {
        Ok(_) => {}
        Err(e) => panic!("smoke run failed: {e}"),
    }
}

fn have(tool: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| Path::new(&d).join(tool).is_file()))
}

fn skip_unless(tools: &[&str]) -> bool {
    let missing: Vec<_> = tools.iter().filter(|t| !have(t)).collect();
    if missing.is_empty() {
        return false;
    }
    eprintln!("SKIPPED: {missing:?} not installed; the window smoke test needs them");
    true
}

struct Run {
    ok: bool,
    status: Option<std::process::ExitStatus>,
    stdout: String,
    stderr: String,
}

impl Run {
    fn line(&self, key: &str) -> Option<String> {
        // libtest may print "test smoke_child ... " before the first line.
        let prefix = format!("smoke {key} ");
        self.stdout.lines().find_map(|l| {
            let l = format!("{l} ");
            let at = l.find(&prefix)?;
            Some(l[at + prefix.len()..].trim_end().to_owned())
        })
    }

    fn want(&self, key: &str) -> String {
        self.line(key).unwrap_or_else(|| {
            panic!(
                "no `smoke {key}` line; the child reported: {:?}",
                self.reported()
            )
        })
    }

    /// Every `smoke ...` line, for failure messages.
    fn reported(&self) -> Vec<&str> {
        self.stdout
            .lines()
            .filter_map(|l| l.find("smoke ").map(|at| &l[at..]))
            .collect()
    }

    /// Standard output then standard error (`xvfb-run` may merge them).
    fn all_output(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }

    /// Checks a `frame_<name>` line: a non-blank read-back whose cells
    /// match the grid (at most 1% of the judged cells, the cursor and
    /// anti-aliasing at cell edges aside).
    fn frame_ok(&self, name: &str) {
        let l = self.want(&format!("frame_{name}"));
        let field = |k: &str| -> usize {
            l.split_whitespace()
                .find_map(|w| w.strip_prefix(k))
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("{k} in {l}"))
        };
        let (colours, judged, bad) = (field("colours="), field("judged="), field("mismatched="));
        assert!(colours >= 2, "{name}: blank read-back: {l}");
        assert!(judged >= 100, "{name}: too few cells judged: {l}");
        assert!(
            bad * 100 <= judged,
            "{name}: frame does not match the grid: {l}"
        );
    }
}

/// One display at a time: `xvfb-run -a` picks its display number racily,
/// so two concurrent runs can share one server and kill each other's.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("shell-gtk-smoke-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

const XVFB: &[&str] = &["xvfb-run", "-a", "-s", "-screen 0 1280x800x24"];
/// The child runs without cage's `DISPLAY` (see the module documentation).
const CAGE: &[&str] = &["cage", "--", "env", "-u", "DISPLAY"];

/// A socket path that never exists: GIO fails to connect at once.
const NO_SESSION_BUS: &str = "unix:path=/nonexistent/session-bus";

/// The whole child run, display start-up included. The scenarios' own
/// waits return as soon as their condition holds; this only bounds a hang.
const CHILD_LIMIT: Duration = Duration::from_secs(420);

fn x11_env() -> Vec<(&'static str, String)> {
    vec![("GDK_BACKEND", "x11".into()), ("SMOKE_KIND", "x11".into())]
}

fn wayland_env() -> Vec<(&'static str, String)> {
    vec![
        ("WLR_BACKENDS", "headless".into()),
        ("WLR_LIBINPUT_NO_DEVICES", "1".into()),
        ("GDK_BACKEND", "wayland".into()),
        ("SMOKE_KIND", "wayland".into()),
    ]
}

/// Runs `wrapper... <this test binary> smoke_child` with `env`.
fn run_child(name: &str, wrapper: &[&str], env: &[(&str, String)]) -> Run {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch(name);
    let config = dir.join("config.toml");
    std::fs::write(&config, "[cursor]\nblink = false\n").expect("config");
    let exe = std::env::current_exe().expect("test binary path");
    let mut cmd = Command::new(wrapper[0]);
    // Own process group, so a timeout kills the display server and the
    // child too (they hold the output pipes open).
    cmd.process_group(0)
        .args(&wrapper[1..])
        .arg(exe)
        .args(["--exact", "smoke_child", "--nocapture", "--test-threads=1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Never reach the user's session.
    for k in [
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "DISPLAY",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "SWAYSOCK",
        "XAUTHORITY",
        "GDK_BACKEND",
        "XDG_SESSION_TYPE",
        "GSK_RENDERER",
        "GDK_DISABLE",
        "GDK_DEBUG",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("DBUS_SESSION_BUS_ADDRESS", NO_SESSION_BUS)
        .env("GTK_A11Y", "test");
    for (k, sub) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_STATE_HOME", "state"),
    ] {
        let d = dir.join(sub);
        let _ = std::fs::create_dir_all(&d);
        cmd.env(k, d);
    }
    // Start-up rule 1 of ADR 0109 (the child is a test thread, so the
    // shell's own pre-thread `set_var` is not used here).
    for (k, v) in hermitty_shell_gtk::smoke_gtk_env(false) {
        cmd.env(k, v);
    }
    cmd.env("SMOKE_CHILD", "1")
        .env("SMOKE_CONFIG", &config)
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8");
    if let Some(shots) = std::env::var_os("SMOKE_SHOT_DIR") {
        let d = PathBuf::from(shots).join(name);
        let _ = std::fs::create_dir_all(&d);
        cmd.env("SMOKE_SHOTS", d);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn the display wrapper");
    let mut out = child.stdout.take().expect("stdout");
    let mut err = child.stderr.take().expect("stderr");
    let o = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let e = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().expect("wait") {
            break Some(st);
        }
        if start.elapsed() > CHILD_LIMIT {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", child.id())])
                .status();
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let run = Run {
        ok: status.is_some_and(|s| s.success()),
        status,
        stdout: o.join().unwrap_or_default(),
        stderr: e.join().unwrap_or_default(),
    };
    eprintln!(
        "--- {name} child stdout ---\n{}\n--- child stderr ---\n{}\n--- status {status:?} after {:.1} s",
        run.stdout,
        run.stderr,
        start.elapsed().as_secs_f64()
    );
    let _ = std::fs::remove_dir_all(&dir);
    run
}

/// GLib/GTK log lines at warning level or above, from our process, on
/// either stream. The compositor's own log (cage, wlroots, Xwayland) is
/// excluded.
fn toolkit_warnings(output: &str) -> Vec<&str> {
    output
        .lines()
        .filter(|l| {
            (l.contains("-WARNING **") || l.contains("-CRITICAL **") || l.contains("-ERROR **"))
                && !l.starts_with("00:")
        })
        .collect()
}

fn check_common(run: &Run) {
    assert!(
        run.ok,
        "child failed: status {:?}; reported {:#?}",
        run.status,
        run.reported()
    );
    assert!(!run.want("gl").is_empty());
    assert!(
        run.stdout.contains("stage first_frame_presented"),
        "presentation recorded"
    );
    assert!(run.line("exiting").is_some(), "scenario finished");
    let output = run.all_output();
    let warnings = toolkit_warnings(&output);
    assert!(warnings.is_empty(), "toolkit warnings: {warnings:#?}");
}

fn check_shell(run: &Run, wayland: bool) {
    check_common(run);
    assert_eq!(run.want("prompt"), "true");
    assert_eq!(
        run.want("icon_name"),
        format!("true Some({:?})", hermitty_brand::APP_ID),
        "the icon is set after the first content"
    );
    run.frame_ok("prompt");
    assert_eq!(run.want("typed"), "true", "typed keys reached the shell");
    assert_eq!(run.want("title_osc2"), "true");
    assert_eq!(run.want("title_osc0"), "true");
    run.frame_ok("colour_emoji");
    assert_eq!(run.want("primary"), "Some(\"clip-42-board\")");
    assert_eq!(run.want("clipboard"), "Some(\"clip-42-board\")");
    assert_eq!(run.want("paste"), "true", "paste round trip");
    let reload = run.want("reload_colour");
    assert!(reload.starts_with("shown=true"), "{reload}");
    assert!(!reload.contains("=None"), "{reload}");
    assert!(run.want("reload_font").starts_with("true"));
    assert!(run.want("resized").contains("grid="));
    assert!(run.want("stty_size").starts_with("true"), "SIGWINCH size");
    run.frame_ok("after_resize");
    // DECCOLM: afterwards the frame's grid and the engine agree, and on
    // X11 (no window manager) the window took 132 and then 80 columns.
    for key in ["deccolm", "deccolm_reset"] {
        let l = run.want(key);
        let grid = l
            .split("grid=Some((")
            .nth(1)
            .and_then(|r| r.split(')').next());
        let engine = l.split("engine=(").nth(1).and_then(|r| r.split(')').next());
        assert_eq!(grid, engine, "{key}: frame and engine disagree: {l}");
    }
    if !wayland {
        assert!(run.want("deccolm").starts_with("grid132=true"));
        assert!(run.want("deccolm_reset").starts_with("grid80=true"));
    }
    assert_eq!(
        run.want("closed_by_exit"),
        "Some(Some(ExitStatus { code: Some(0), signal: None }))",
        "the shell's exit closed the window"
    );
    if wayland {
        // GtkGLArea's framebuffer follows GTK's surface scale exactly:
        // viewport = ceil(logical x surface scale).
        let scaled = run.want("scaled");
        let field = |name: &str| -> String {
            scaled
                .split_whitespace()
                .find_map(|w| w.strip_prefix(name))
                .unwrap_or_default()
                .to_owned()
        };
        let scale: f64 = field("surface_scale=").parse().expect("surface scale");
        let (lw, lh) = field("logical=")
            .split_once('x')
            .map(|(w, h)| (w.parse::<f64>().unwrap(), h.parse::<f64>().unwrap()))
            .expect("logical size");
        let want = format!(
            "viewport=[0, 0, {}, {}]",
            (lw * scale).ceil(),
            (lh * scale).ceil()
        );
        assert!(scaled.contains(&want), "{want}: {scaled}");
        run.frame_ok("scaled");
    }
}

#[test]
fn shell_session_under_xvfb() {
    if skip_unless(&["xvfb-run", "Xvfb", "xdotool", "xprop", "sh"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "shell".into()));
    let run = run_child("shell-x11", XVFB, &env);
    check_shell(&run, false);
    let class = run.want("wm_class");
    assert!(
        class.contains(&format!("\"{}\"", hermitty_brand::APP_ID)),
        "WM_CLASS {class}"
    );
}

/// cage 0.1.x (wlroots 0.17, Ubuntu 24.04) aborts when the headless output's
/// mode or scale is changed (`wlr_scene_output_layout_add_output:
/// Assertion 'solo->scene_output != so' failed`, seen in CI). The scenarios
/// that resize through `wlr-randr` need cage 0.2 or later; the start-up
/// trace and spawn-failure tests cover Wayland on the older version.
fn cage_cannot_change_outputs() -> bool {
    let out = Command::new("cage").arg("-v").output();
    let text = out
        .map(|o| {
            let mut t = String::from_utf8_lossy(&o.stdout).into_owned();
            t.push_str(&String::from_utf8_lossy(&o.stderr));
            t
        })
        .unwrap_or_default();
    let version = text
        .split_whitespace()
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or("");
    let old = version.starts_with("0.1.") || version == "0.1";
    if old {
        println!("SKIPPED: cage {version} aborts on output changes; this scenario needs cage 0.2+");
    }
    old
}

#[test]
fn shell_session_under_headless_cage() {
    if skip_unless(&["cage", "wlr-randr", "sh"]) || cage_cannot_change_outputs() {
        return;
    }
    let mut env = wayland_env();
    env.push(("SMOKE_SCENARIO", "shell".into()));
    env.push(("SMOKE_SCALE", "1.25".into()));
    let run = run_child("shell-wayland", CAGE, &env);
    check_shell(&run, true);
    assert!(
        run.stdout.contains("feedback"),
        "presentation time from wp_presentation"
    );
}

fn app(name: &str, wayland: bool) {
    let tools: &[&str] = if wayland {
        &["cage", "wlr-randr"]
    } else {
        &["xvfb-run", "Xvfb", "xdotool"]
    };
    if skip_unless(tools) || skip_unless(&[name]) || (wayland && cage_cannot_change_outputs()) {
        return;
    }
    let mut env = if wayland { wayland_env() } else { x11_env() };
    env.push(("SMOKE_SCENARIO", "app".into()));
    env.push(("SMOKE_APP", name.into()));
    let kind = if wayland { "wayland" } else { "x11" };
    let run = run_child(
        &format!("{name}-{kind}"),
        if wayland { CAGE } else { XVFB },
        &env,
    );
    check_common(&run);
    assert_eq!(run.want("app_started"), "true", "{name} drew its screen");
    run.frame_ok(name);
    assert!(run.want("resized").contains("grid="));
    assert_eq!(
        run.want("app_redrawn"),
        "true",
        "{name} redrew after resize"
    );
    run.frame_ok(&format!("{name}_resized"));
    match name {
        "vim" => {
            let tildes: usize = run.want("app_tildes").parse().unwrap();
            assert!(tildes >= 10, "vim's empty-buffer lines: {tildes}");
        }
        "btop" => assert_eq!(run.want("app_box"), "true", "btop's box corners"),
        _ => {}
    }
    assert!(
        run.want("closed_by_exit")
            .starts_with("Some(Some(ExitStatus { code: Some(0)"),
        "{name} quit and the window closed"
    );
}

#[test]
fn vim_under_xvfb() {
    app("vim", false);
}

#[test]
fn vim_under_headless_cage() {
    app("vim", true);
}

#[test]
fn htop_under_xvfb() {
    app("htop", false);
}

#[test]
fn htop_under_headless_cage() {
    app("htop", true);
}

#[test]
fn btop_under_xvfb() {
    app("btop", false);
}

#[test]
fn btop_under_headless_cage() {
    app("btop", true);
}

fn check_spawn_fail(run: &Run) {
    check_common(run);
    assert_eq!(run.want("error_text"), "true", "{}", run.want("error_rows"));
    assert!(
        run.want("error_rows")
            .contains("/nonexistent/smoke-program")
    );
    assert!(run.want("banner").contains("Press a key to close"));
    run.frame_ok("spawn_fail");
    assert_eq!(run.want("closed_by_exit"), "Some(None)", "a key closed it");
}

#[test]
fn spawn_failure_under_xvfb() {
    if skip_unless(&["xvfb-run", "Xvfb", "xdotool"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "spawn_fail".into()));
    check_spawn_fail(&run_child("spawn-x11", XVFB, &env));
}

/// The GLX path of the GL loader (`glXGetProcAddressARB`) and a desktop GL
/// core context: GTK falls back to GLX on X11 when EGL is disabled.
#[test]
fn spawn_failure_under_xvfb_glx() {
    if skip_unless(&["xvfb-run", "Xvfb", "xdotool"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "spawn_fail".into()));
    for (k, v) in hermitty_shell_gtk::smoke_gtk_env(true) {
        env.push((k, v.into()));
    }
    let run = run_child("spawn-glx", XVFB, &env);
    check_spawn_fail(&run);
    let gl = run.want("gl");
    assert!(gl.contains("GdkX11GLContextGLX"), "{gl}");
}

/// Protocol-level checks on Wayland: the `xdg_toplevel` app id (logged by
/// libwayland with `WAYLAND_DEBUG=client`).
#[test]
fn spawn_failure_under_headless_cage_and_app_id() {
    if skip_unless(&["cage"]) {
        return;
    }
    let mut env = wayland_env();
    env.push(("SMOKE_SCENARIO", "spawn_fail".into()));
    env.push(("WAYLAND_DEBUG", "client".into()));
    let run = run_child("spawn-wayland", CAGE, &env);
    check_spawn_fail(&run);
    let app_id = format!("set_app_id(\"{}\")", hermitty_brand::APP_ID);
    assert!(run.all_output().contains(&app_id), "{app_id} not sent");
}
