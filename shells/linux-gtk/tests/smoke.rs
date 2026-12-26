//! Window smoke tests (renderer spec sections 13.4 and 13.5), each in an
//! isolated display so nothing opens on the user's session:
//!
//! - X11: `scripts/xvfb-private.sh` (a private Xvfb server; Mesa llvmpipe);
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
//!   (`crabitty_shell_gtk::smoke_gtk_env`: GTK 4.14 has no `GDK_DISABLE`);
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
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The private X server wrapper (`scripts/xvfb-private.sh`): the server
/// picks its own display with `-displayfd` and the command starts only once
/// it accepts connections. `xvfb-run -a` raced when several tests (or test
/// binaries) started servers at once: two runs chose one display number,
/// the loser's command ran on the winner's server and died with it.
const XVFB_PRIVATE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/xvfb-private.sh");

/// Windows that come back at the next start (`smoke/restore.rs`).
#[path = "smoke/restore.rs"]
mod restore;

/// A project's layout file offered in a bar (`smoke/project.rs`).
#[path = "smoke/project.rs"]
mod project;

/// Windows that are sessions from their first frame (`smoke/sessions.rs`).
#[path = "smoke/sessions.rs"]
mod sessions;

/// The settings window against the real window (`smoke/settings.rs`).
#[path = "smoke/settings.rs"]
mod settings;

/// The child: opens the window and runs the plan from the environment.
#[test]
fn smoke_child() {
    if std::env::var_os("SMOKE_CHILD").is_none() {
        return;
    }
    // The scenario of windows that are sessions, and any run that asks for
    // it, runs with the GUI's own session connector, installed as the GUI
    // executable installs it.
    if std::env::var("SMOKE_SCENARIO").is_ok_and(|s| s == "sessions")
        || std::env::var("SMOKE_CONNECTOR").is_ok_and(|v| v == "1")
    {
        crabitty_gui::install(&crabitty_core::LaunchOptions::default());
    }
    match crabitty_shell_gtk::smoke_from_env() {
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
    /// The child ran under Wayland.
    wayland: bool,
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

/// One display at a time within this binary: each run starts a whole GTK
/// process with llvmpipe, and parallel runs only add load (the display
/// race of `xvfb-run -a` is gone with [`XVFB_PRIVATE`]).
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A private directory (mode 0700) for one run, under `/tmp` itself rather
/// than `TMPDIR`: the single-instance socket and the private bus socket
/// below it must fit a socket address (107 bytes). Removed by the caller.
fn scratch(name: &str) -> PathBuf {
    let d = Path::new("/tmp").join(format!("shell-gtk-smoke-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&d)
        .expect("scratch dir");
    d
}

const XVFB: &[&str] = &[XVFB_PRIVATE, "-s", "-screen 0 1280x800x24"];
/// The child runs without cage's `DISPLAY` (see the module documentation).
///
/// cage itself keeps its Wayland socket in the runtime directory it was
/// started with (as before Phase 3: a long private path would not fit a
/// socket address); the child connects to it by absolute path and gets
/// the test's private runtime directory (`SMOKE_RUNTIME`) for everything
/// of its own.
const CAGE: &[&str] = &[
    "cage",
    "--",
    "sh",
    "-c",
    "export WAYLAND_DISPLAY=\"$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY\" XDG_RUNTIME_DIR=\"$SMOKE_RUNTIME\"; unset DISPLAY; exec \"$@\"",
    "sh",
];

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
    run_child_prepared(name, wrapper, env, &|_| Vec::new())
}

/// [`run_child`] with `prepare(dir)` run in the fresh scratch directory
/// before the child starts; it returns extra environment variables (which
/// may replace `SMOKE_CONFIG`).
fn run_child_prepared(
    name: &str,
    wrapper: &[&str],
    env: &[(&str, String)],
    prepare: &dyn Fn(&Path) -> Vec<(&'static str, String)>,
) -> Run {
    let dir = scratch(name);
    let run = run_child_in(&dir, name, wrapper, env, prepare);
    let _ = std::fs::remove_dir_all(&dir);
    run
}

/// [`run_child_prepared`] in a scratch directory the caller made and
/// keeps: what one run leaves in its private folders is what the next run
/// in the same directory finds.
fn run_child_in(
    dir: &Path,
    name: &str,
    wrapper: &[&str],
    env: &[(&str, String)],
    prepare: &dyn Fn(&Path) -> Vec<(&'static str, String)>,
) -> Run {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        "[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n",
    )
    .expect("config");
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
        "I3SOCK",
        "XAUTHORITY",
        // Never the user's agent (the bundled SSH manager's programs
        // would be handed it).
        "SSH_AUTH_SOCK",
        "SSH_AGENT_PID",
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
    // A private runtime directory (mode 0700, as the single-instance
    // endpoint requires): nothing reaches the session's.
    let run = dir.join("run");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&run)
        .expect("runtime dir");
    cmd.env("SMOKE_RUNTIME", &run);
    if wrapper[0] != "cage" {
        cmd.env("XDG_RUNTIME_DIR", &run);
    }
    // Start-up rule 1 of ADR 0109 (the child is a test thread, so the
    // shell's own pre-thread `set_var` is not used here).
    for (k, v) in crabitty_shell_gtk::smoke_gtk_env(false) {
        cmd.env(k, v);
    }
    cmd.env("SMOKE_CHILD", "1")
        .env("SMOKE_CONFIG", &config)
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        // New tabs and windows run `$SHELL`: a plain shell, not the
        // host user's (whose first-run wizards eat typed keys).
        .env("SHELL", "/bin/sh");
    if let Some(shots) = std::env::var_os("SMOKE_SHOT_DIR") {
        let d = PathBuf::from(shots).join(name);
        let _ = std::fs::create_dir_all(&d);
        cmd.env("SMOKE_SHOTS", d);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    for (k, v) in prepare(dir) {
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
        wayland: env
            .iter()
            .any(|(k, v)| *k == "SMOKE_KIND" && v == "wayland"),
    };
    eprintln!(
        "--- {name} child stdout ---\n{}\n--- child stderr ---\n{}\n--- status {status:?} after {:.1} s",
        run.stdout,
        run.stderr,
        start.elapsed().as_secs_f64()
    );
    run
}

/// GLib/GTK log lines at warning level or above, from our process, on
/// either stream. The compositor's own log (cage, wlroots, Xwayland) is
/// excluded.
fn toolkit_warnings(output: &str, wayland: bool) -> Vec<&str> {
    output
        .lines()
        .filter(|l| {
            (l.contains("-WARNING **") || l.contains("-CRITICAL **") || l.contains("-ERROR **"))
                && !l.starts_with("00:")
                && !(!wayland && gtk_x11_popover_warning(l))
                && !(wayland && gtk_wayland_popup_presented_warning(l))
        })
        .collect()
}

/// GDK's warning when a popup surface (a `GtkPopoverMenu`) and its
/// toplevel, which share one frame clock, both commit in the same frame and
/// the compositor presents them on different refresh cycles: GDK records
/// the frame's presentation time from the first `wp_presentation_feedback`
/// and warns when the second, for the other surface, reports a time about
/// one refresh later. Observed under headless cage (wlroots, GTK 4.24.1) in
/// 2 of 12 runs of the daily scenario, both while a popover was mapped
/// (the client protocol log shows the two feedbacks, for the window's
/// `wl_surface` and the popup's, about 17 ms apart). Our code
/// never reports a presentation (GDK calls `gdk_frame_timings_presented`
/// itself; the shell only reads frame timings), so this is a toolkit and
/// compositor artefact. Accepted under Wayland only, and only this line.
fn gtk_wayland_popup_presented_warning(line: &str) -> bool {
    line.contains("Gdk-WARNING **")
        && line.contains(
            "Duplicate call to gdk_frame_timings_presented() with different values: presentation time is",
        )
}

/// GTK's own warning when a popover first appears on X11 without a
/// window manager (Xvfb): a ten-line GTK program with a `GtkPopoverMenu`
/// and none of our code logs it too (GTK 4.24.1, Xvfb). Accepted on X11
/// only; any other line, and this one under Wayland, still fails a test.
fn gtk_x11_popover_warning(line: &str) -> bool {
    line.contains("Gdk-WARNING **")
        && line.contains("gdk_frame_timings_submitted() called on submitted frame")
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
    let old_gtk = run.line("toolkit").is_some_and(|t| gtk_older_than(&t, 24));
    let warnings: Vec<&str> = toolkit_warnings(&output, run.wayland)
        .into_iter()
        .filter(|l| !(old_gtk && !run.wayland && gtk_old_x11_active_state_warning(l)))
        .collect();
    assert!(warnings.is_empty(), "toolkit warnings: {warnings:#?}");
}

/// Whether a `smoke toolkit gtk X.Y.Z` value names GTK 4 older than 4.`minor`.
fn gtk_older_than(toolkit: &str, minor: u32) -> bool {
    let mut parts = toolkit.trim_start_matches("gtk ").split('.');
    let major = parts.next().and_then(|p| p.parse::<u32>().ok());
    let got = parts.next().and_then(|p| p.parse::<u32>().ok());
    matches!((major, got), (Some(4), Some(m)) if m < minor)
}

/// GTK 4.14 (Ubuntu 24.04, seen in CI) logs "Broken accounting of active
/// state" for the drawing area and the window when the drawn caption's
/// drag starts GDK's own window-move emulation on Xvfb (no window
/// manager): the button release goes to the move, not to the widgets.
/// GTK 4.24 does not log it for the same steps. Accepted on X11 with GTK
/// older than 4.24 only; under Wayland, or with a current GTK, it fails.
fn gtk_old_x11_active_state_warning(line: &str) -> bool {
    line.contains("Gtk-WARNING **")
        && line.contains("Broken accounting of active state for widget")
        && (line.contains("(GtkGLArea)") || line.contains("(GtkWindow)"))
}

fn check_shell(run: &Run, wayland: bool) {
    check_common(run);
    assert_eq!(run.want("prompt"), "true");
    assert_eq!(
        run.want("icon_name"),
        format!("true Some({:?})", crabitty_brand::APP_ID),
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
        // Broken, this shows a notch of a real wheel (through GTK's scroll
        // controller) that does not scroll `mouse.scroll_lines` (3) lines.
        assert_eq!(run.want("wheel_notch"), "3", "one wheel notch");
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
    if skip_unless(&["Xvfb", "xauth", "xdotool", "xprop", "sh"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "shell".into()));
    let run = run_child("shell-x11", XVFB, &env);
    check_shell(&run, false);
    let class = run.want("wm_class");
    assert!(
        class.contains(&format!("\"{}\"", crabitty_brand::APP_ID)),
        "WM_CLASS {class}"
    );
}

/// cage 0.1.x (wlroots 0.17, Ubuntu 24.04) aborts when the headless output's
/// mode or scale is changed (`wlr_scene_output_layout_add_output:
/// Assertion 'solo->scene_output != so' failed`, seen in CI). The scenarios
/// that resize through `wlr-randr` need cage 0.2 or later; the start-up
/// trace and spawn-failure tests cover Wayland on the older version.
fn cage_cannot_change_outputs() -> bool {
    let (old, version) = old_cage();
    if old {
        println!("SKIPPED: cage {version} aborts on output changes; this scenario needs cage 0.2+");
    }
    old
}

/// Whether `cage -v` reports 0.1.x, and the version it reports.
fn old_cage() -> (bool, String) {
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
    (old, version.to_owned())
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
        &["Xvfb", "xauth", "xdotool"]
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
    if skip_unless(&["Xvfb", "xauth", "xdotool"]) {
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
    if skip_unless(&["Xvfb", "xauth", "xdotool"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "spawn_fail".into()));
    for (k, v) in crabitty_shell_gtk::smoke_gtk_env(true) {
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
    let app_id = format!("set_app_id(\"{}\")", crabitty_brand::APP_ID);
    assert!(run.all_output().contains(&app_id), "{app_id} not sent");
}

// ------------------------------------------------------- Phase 3 (WP-G)

/// The daily-driver scenario's checks (daily-driver spec 21, WP-G).
fn check_daily(run: &Run, drawn: bool) {
    check_common(run);
    assert_eq!(run.want("prompt"), "true");
    let caption = run.want("caption_mode");
    assert_eq!(caption, if drawn { "Drawn" } else { "System" });
    // Broken, this shows a blank strip of the toolkit over the tab strip
    // (a theme's minimum height for the empty titlebar the window gives
    // GTK where it draws its own caption): 46 pixels with GTK's own theme.
    assert_eq!(
        run.want("toolkit_strip"),
        "0",
        "the toolkit takes room above the terminal's area"
    );
    assert!(
        run.want("tabs_by_chord").starts_with("true true"),
        "{}",
        run.want("tabs_by_chord")
    );
    assert_eq!(run.want("tab_switch_chord"), "true true");
    assert_eq!(run.want("tab_click"), "true", "clicking the drawn strip");
    // Every tab has a label: the OSC title, else the program.
    assert_eq!(run.want("tab_titles"), "sh|sh|osc-title");
    run.frame_ok("tab_strip");
    let split = run.want("split");
    assert!(split.starts_with("true divider=true"), "{split}");
    // The divider moved: the widths changed.
    let widths: Vec<&str> = split.split(" -> ").collect();
    assert_ne!(
        widths[0].split("widths ").nth(1),
        Some(widths[1]),
        "{split}"
    );
    run.frame_ok("split");
    let ctx = run.want("context_menu");
    assert!(
        ctx.starts_with("open=true ran=true selected=true show_menu Copy|Paste|Select All"),
        "{ctx}"
    );
    let tab_menu = run.want("tab_menu");
    assert!(
        tab_menu.starts_with("open=true ran=true duplicated=true"),
        "{tab_menu}"
    );
    assert_eq!(
        run.want("confirm_close"),
        "asked=true cancel=true kept=true asked_again=true close=true gone=true"
    );
    assert_eq!(run.want("palette"), "open=true ran=true");
    // The crimson band under the palette was the context menu's Select
    // All selection; a click clears it.
    assert_eq!(run.want("palette_selection"), "1");
    assert_eq!(run.want("selection_cleared"), "true");
    assert!(run.line("frame_palette_over_split").is_some());
    assert!(
        run.want("search").starts_with("true"),
        "{}",
        run.want("search")
    );
    // The palette and the search bar cover cells, so their frames are
    // screenshots, not compared with the grid.
    assert!(run.line("frame_palette").is_some() && run.line("frame_search").is_some());
    let theme = run.want("theme_switch");
    assert!(theme.starts_with("listed=true switched=true"), "{theme}");
    assert!(
        run.want("second_window")
            .starts_with("true prompt=true pid_windows=2"),
        "{}",
        run.want("second_window")
    );
    assert_eq!(run.want("second_window_closed"), "true");
    assert!(
        run.want("tab_moved")
            .starts_with("ran=true new_window=true"),
        "{}",
        run.want("tab_moved")
    );
    // window.opacity = 0.5 by hot reload: a translucent surface, and back.
    let t = run.want("translucency");
    assert!(t.starts_with("on=true min_alpha=Some("), "{t}");
    let min_alpha: u8 = t
        .split("min_alpha=Some(")
        .nth(1)
        .and_then(|s| s.split(')').next())
        .and_then(|s| s.parse().ok())
        .expect("alpha");
    assert!(
        min_alpha < 255,
        "the default background is translucent: {t}"
    );
    assert!(t.contains("off=true alpha_after=Some(255)"), "{t}");
    run.frame_ok("translucent");
    // window.style = "glass" by hot reload at full opacity: a translucent
    // surface drawn as glass, and back to an opaque one.
    let g = run.want("glass");
    assert!(g.starts_with("on=true min_alpha=Some("), "{g}");
    let glass_alpha: u8 = g
        .split("min_alpha=Some(")
        .nth(1)
        .and_then(|s| s.split(')').next())
        .and_then(|s| s.parse().ok())
        .expect("alpha");
    assert!(glass_alpha < 255, "a glass window is see-through: {g}");
    assert!(g.contains("off=true alpha_after=Some(255)"), "{g}");
    // No test display has a compositor that blurs on request, so the
    // window does not ask: GTK would draw the blur itself in every frame.
    assert!(g.ends_with("blur_asked=false"), "{g}");
    assert_eq!(run.want("settings_open"), "true");
    let settings = run.want("settings_write");
    assert!(
        settings.starts_with(
            "toggle=true reloaded_blink=true number=true reloaded_size=true comment_kept=true inline_kept=true"
        ),
        "{settings}"
    );
    let row = run.want("settings_theme_row");
    assert!(
        row.starts_with("sensitive=true") && row.contains("Until you quit"),
        "{row}"
    );
    assert_eq!(
        run.want("settings_read_only"),
        "env: button=true sensitive=true reason=true opened=true"
    );
    // Broken, these show the key list still read-only (no "Add a key"),
    // a recorded key not reaching [keybinds], or the status bar's list
    // still a text field that "Remove" and "Add" never write.
    assert_eq!(
        run.want("settings_key_recorded"),
        "clicked recording=true saved=true stopped=true"
    );
    assert_eq!(
        run.want("settings_ordered"),
        "clicked saved=true chosen clicked saved=true"
    );
    assert_eq!(
        run.want("settings_theme"),
        "picked saved=true session_cleared=true applied=true"
    );
    let about = run.want("about");
    assert!(about.starts_with("true"), "{about}");
    assert!(about.contains(crabitty_brand::CREDIT_LINE), "{about}");
    assert!(about.contains(env!("CARGO_PKG_VERSION")), "{about}");
    assert_eq!(run.want("about_picture"), "true built_with_asset=true");
    // F1's action opens the one help window at the key sheet; asked again
    // with a page it comes forward there, still one window; the filter
    // narrows the key sheet.
    assert_eq!(
        run.want("help"),
        "opened=true part=keys lines=true filtered=true again=true part=closing windows=1 \
         closed=true"
    );
    if drawn {
        run.frame_ok("caption");
        let c = run.want("caption");
        assert!(
            c.starts_with(
                "maximize=true minimize=true drag_hit=Some(Drag) begin_move=true window_menu=true"
            ),
            "{c}"
        );
        assert_eq!(run.want("close_hit"), "Some(Caption(Close))");
    }
}

#[test]
fn daily_driver_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "xdotool", "sh", "sleep"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "daily".into()));
    let run = run_child("daily-x11", XVFB, &env);
    check_daily(&run, false);
}

/// GTK's client-side decorations on X11 (`GTK_CSD=1`): the shell replaces
/// GTK's header bar with the drawn caption (spec 4.6), driven with real
/// pointer events.
#[test]
fn daily_driver_drawn_caption_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "xdotool", "sh", "sleep"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "daily".into()));
    env.push(("GTK_CSD", "1".into()));
    let run = run_child("daily-x11-csd", XVFB, &env);
    check_daily(&run, true);
}

/// Headless cage does not prefer server-side decorations, so GTK would
/// draw a header bar: the drawn caption replaces it. Input goes through
/// the core (no input devices).
#[test]
fn daily_driver_under_headless_cage() {
    if skip_unless(&["cage", "sh", "sleep"]) {
        return;
    }
    let mut env = wayland_env();
    env.push(("SMOKE_SCENARIO", "daily".into()));
    env.push(("WAYLAND_DEBUG", "client".into()));
    // cage 0.1.x aborts on output changes: the scenario keeps everything
    // but its 1.25 scale step there.
    let (old, version) = old_cage();
    println!("cage version {version:?}");
    if old {
        println!("cage {version}: the scenario's output-scale step is skipped");
        env.push(("SMOKE_FIXED_OUTPUTS", "1".into()));
    }
    let run = run_child("daily-wayland", CAGE, &env);
    check_daily(&run, true);
    // The caption buttons reached the compositor.
    let out = run.all_output();
    for request in ["set_minimized(", "set_maximized("] {
        assert!(out.contains(request), "xdg_toplevel.{request}) not sent");
    }
}

/// Tabs between the ordinary windows of one process (`smoke_drags.rs`):
/// by "Move Tab to Window…", dropped on the other window's strip, released
/// outside every window, cancelled, with Escape, a window's only tab
/// released outside; on X11 also one real pointer drag onto the desktop.
fn check_tab_drag(run: &Run) {
    check_common(run);
    assert_eq!(run.want("tabs_ready"), "true true");
    assert_eq!(run.want("second_window"), "true true");
    let action = run.want("action_move");
    assert!(
        action.starts_with("ran=ok moved=true") && action.ends_with("alive=true"),
        "the action moves the tab and its shell answers: {action}"
    );
    let onto = run.want("drop_onto");
    for want in [
        "begun=true",
        "over=true",
        "index=Some(0)",
        "dropped=true",
        "moved=true",
        "first=true",
        "alive=true",
    ] {
        assert!(onto.contains(want), "{want} in {onto}");
    }
    assert_eq!(run.want("foreign_drop"), "idle=true refused=true");
    assert_eq!(run.want("drop_outside"), "opened=true a=1 alive=true");
    assert_eq!(
        run.want("drag_cancelled"),
        "cancelled=true escape=true after_escape=true only_tab=true"
    );
    let real = run.want("real_drag");
    if run.wayland {
        assert_eq!(real, "skipped");
    } else {
        assert_eq!(
            real, "ran=true new_window=true tabs=2 alive=true",
            "a real pointer drag out of the window onto the desktop"
        );
    }
}

#[test]
fn tab_drag_under_xvfb() {
    // Broken, this shows a tab that does not move to another window of
    // the process by the action or by a drop, a program that ends on the
    // way, a drop outside that opens no window, or a cancelled drag that
    // moves something.
    if skip_unless(&["Xvfb", "xauth", "xdotool", "sh", "sleep"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "tab_drag".into()));
    let run = run_child("tab-drag-x11", XVFB, &env);
    check_tab_drag(&run);
}

#[test]
fn tab_drag_under_headless_cage() {
    // Broken, this shows the same as under X11, for a Wayland display
    // (without the real pointer drag: headless cage has no pointer).
    if skip_unless(&["cage", "sh", "sleep"]) {
        return;
    }
    let mut env = wayland_env();
    env.push(("SMOKE_SCENARIO", "tab_drag".into()));
    let run = run_child("tab-drag-wayland", CAGE, &env);
    check_tab_drag(&run);
}

/// The pointer scenario's config file (`smoke_pointer.rs`): focus follows
/// the pointer, set here and not left to the default; a key of the
/// person's own for `focus_pane:right` (it has no default key). The
/// scenario switches the setting off itself for its last step.
fn write_pointer_config(dir: &Path) -> Vec<(&'static str, String)> {
    std::fs::write(
        dir.join("config.toml"),
        "[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n\n\
         [splits]\nfocus_follows_mouse = true\n\n\
         [keybinds]\n\"ctrl+shift+l\" = \"focus_pane:right\"\n",
    )
    .expect("config");
    Vec::new()
}

/// One line per step of the pointer scenario (`smoke_pointer.rs`).
fn check_pointer(run: &Run) {
    check_common(run);
    assert_eq!(run.want("prompt"), "true");
    assert_eq!(run.want("pointer_config"), "follows=true");
    let ready = run.want("pointer_ready");
    assert!(
        ready.starts_with("split=true left_text=true right_text=true"),
        "a left and a right pane with their text: {ready}"
    );
    assert!(
        run.want("pointer_places").starts_with("inside=true"),
        "every place of steps 1 to 5 is in the left pane: {}",
        run.want("pointer_places")
    );
    for (n, want, what) in [
        (1, "left", "two moves into the left pane give it the focus"),
        (2, "right", "the key of focus_pane:right moves the focus"),
        (3, "right", "a motion event at the same place is not a move"),
        (
            4,
            "right",
            "a move of two pixels does not undo the key's focus",
        ),
        (
            5,
            "left",
            "a move of 40 pixels gives the left pane the focus",
        ),
    ] {
        assert_eq!(
            run.want(&format!("pointer_step{n}")),
            format!("focused={want}"),
            "step {n}: {what}; window active: {}",
            run.want("window_active")
        );
    }
    assert_eq!(run.want("pointer_off"), "true", "the setting switched off");
    assert_eq!(
        run.want("pointer_step6"),
        "focused=right selection=Some(\"pf-right-42\")",
        "step 6: one press and drag in the pane without the focus focuses it and selects"
    );
}

#[test]
fn pointer_focus_under_xvfb() {
    // Broken, this shows the pane under the pointer not taking the focus
    // when the pointer moves, a still pointer (a repeated motion, a move
    // of two pixels) undoing a focus change made by a key, or the first
    // press in a pane without the focus only focusing it (no selection).
    if skip_unless(&["Xvfb", "xauth", "xdotool", "sh", "sleep"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "pointer_focus".into()));
    let run = run_child_prepared("pointer-x11", XVFB, &env, &write_pointer_config);
    check_pointer(&run);
}

#[test]
fn pointer_focus_under_headless_cage() {
    // Broken, this shows the same as under X11, through the shell's own
    // motion handler with each motion repeated at one place (headless
    // cage has no pointer).
    if skip_unless(&["cage", "sh", "sleep"]) {
        return;
    }
    let mut env = wayland_env();
    env.push(("SMOKE_SCENARIO", "pointer_focus".into()));
    let run = run_child_prepared("pointer-wayland", CAGE, &env, &write_pointer_config);
    check_pointer(&run);
}

/// Writes the image escape the images scenario `cat`s: a solid
/// `IMAGE_W` x `IMAGE_H` RGBA image in the colour the scenario looks for,
/// transmitted and displayed (`a=T`) in 4096-byte chunks, quiet.
fn write_image_escape(dir: &Path) -> Vec<(&'static str, String)> {
    const IMAGE_W: u32 = 96;
    const IMAGE_H: u32 = 64;
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let px: Vec<u8> = [17u8, 233, 211, 255].repeat((IMAGE_W * IMAGE_H) as usize);
    let mut enc = Vec::new();
    for c in px.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            enc.push(if i <= c.len() {
                T[(n >> (18 - 6 * i) & 63) as usize]
            } else {
                b'='
            });
        }
    }
    let chunks: Vec<&[u8]> = enc.chunks(4096).collect();
    let mut out = Vec::new();
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            out.extend_from_slice(
                format!("\x1b_Ga=T,f=32,s={IMAGE_W},v={IMAGE_H},q=2,m={more};").as_bytes(),
            );
        } else {
            out.extend_from_slice(format!("\x1b_Gm={more};").as_bytes());
        }
        out.extend_from_slice(c);
        out.extend_from_slice(b"\x1b\\");
    }
    let path = dir.join("home").join("image.apc");
    std::fs::write(&path, out).expect("image escape");
    vec![
        ("SMOKE_IMAGE", path.display().to_string()),
        ("SMOKE_IMAGE_SIZE", format!("{IMAGE_W}x{IMAGE_H}")),
    ]
}

/// The images scenario's checks (inline-images spec 11).
fn check_images(run: &Run) {
    assert!(run.ok, "child failed: {:?}", run.status);
    assert_eq!(run.want("image_prompt"), "true");
    assert_eq!(run.want("image_split_panes"), "true");
    for step in [
        "split",
        "zoomed",
        "unfocused",
        "scrolled_out",
        "scrollback",
        "resized",
    ] {
        let l = run.want(&format!("image_{step}"));
        assert!(l.starts_with("ok=true"), "image_{step}: {l}");
    }
    let widths = run.want("image_resize_widths");
    let w: Vec<u32> = widths.split(' ').filter_map(|s| s.parse().ok()).collect();
    assert!(w.len() == 2 && w[1] > w[0], "the pane grew: {widths}");
}

#[test]
fn images_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "xdotool", "sh", "sleep", "cat", "seq"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "images".into()));
    let run = run_child_prepared("images-x11", XVFB, &env, &write_image_escape);
    check_images(&run);
}

#[test]
fn images_under_headless_cage() {
    if skip_unless(&["cage", "sh", "sleep", "cat", "seq"]) {
        return;
    }
    let mut env = wayland_env();
    env.push(("SMOKE_SCENARIO", "images".into()));
    let run = run_child_prepared("images-wayland", CAGE, &env, &write_image_escape);
    check_images(&run);
}

/// A private session bus for one test: `dbus-daemon` with no service
/// directories (nothing is activated), stopped on drop.
struct PrivateBus {
    daemon: std::process::Child,
    address: String,
    dir: PathBuf,
    fake: Option<std::process::Child>,
    log: PathBuf,
}

impl PrivateBus {
    fn start(name: &str, with_fake: bool) -> Self {
        let dir = scratch(&format!("bus-{name}"));
        let socket = dir.join("bus");
        // A socket address holds at most 107 bytes; a long temporary
        // directory gets an abstract socket with a unique name instead.
        let listen = if socket.as_os_str().len() < 100 {
            format!("unix:path={}", socket.display())
        } else {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            format!(
                "unix:abstract=smoke-bus-{}-{name}-{nanos}",
                std::process::id()
            )
        };
        let config = dir.join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                listen
            ),
        )
        .expect("bus config");
        let mut daemon = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address=1"])
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon");
        let mut out = daemon.stdout.take().expect("stdout");
        let mut buf = [0u8; 512];
        let mut address = String::new();
        let start = Instant::now();
        while !address.contains('\n') && start.elapsed() < Duration::from_secs(5) {
            let n = out.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            address.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        let address = address.trim().to_owned();
        assert!(address.starts_with("unix:"), "bus address {address:?}");
        let log = dir.join("fake.log");
        let fake = with_fake.then(|| {
            let exe = std::env::current_exe().expect("test binary");
            let child = Command::new(exe)
                .args(["--exact", "fake_bus_child", "--nocapture"])
                .env("FAKE_BUS_LOG", &log)
                .env("DBUS_SESSION_BUS_ADDRESS", &address)
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("fake services");
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(10) {
                if std::fs::read_to_string(&log).is_ok_and(|t| t.contains("ready")) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            child
        });
        Self {
            daemon,
            address,
            dir,
            fake,
            log,
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        if let Some(f) = self.fake.as_mut() {
            let _ = f.kill();
            let _ = f.wait();
        }
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The fake notification server and settings portal (run by
/// `PrivateBus` in its own process).
#[test]
fn fake_bus_child() {
    let Some(log) = std::env::var_os("FAKE_BUS_LOG") else {
        return;
    };
    if let Err(e) = crabitty_shell_gtk::fake_bus_services(PathBuf::from(log)) {
        panic!("fake services: {e}");
    }
}

/// Desktop notifications over a private session bus with a fake
/// notification server (spec 11.4): app name, icon, hints, the body
/// escaped for a server with body markup, the replace id, and a click
/// that focuses the pane and selects its tab; the settings portal's
/// colour scheme reaches the core.
#[test]
fn notifications_with_a_fake_server_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "xdotool", "dbus-daemon", "sh", "sleep"]) {
        return;
    }
    let bus = PrivateBus::start("notify", true);
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "notify".into()));
    env.push(("DBUS_SESSION_BUS_ADDRESS", bus.address.clone()));
    let run = run_child("notify-x11", XVFB, &env);
    let log = bus.log();
    eprintln!("--- fake service log ---\n{log}");
    check_common(&run);
    assert_eq!(run.want("notify_config"), "true");
    assert_eq!(run.want("notified"), "true");
    let first = log
        .lines()
        .find(|l| l.starts_with("notify id=1 "))
        .unwrap_or_else(|| panic!("no notification reached the server: {log}"));
    assert!(
        first.contains(&format!("app={:?}", crabitty_brand::PRODUCT_NAME)),
        "{first}"
    );
    assert!(
        first.contains(&format!("icon={:?}", crabitty_brand::APP_ID)),
        "{first}"
    );
    assert!(
        first.contains(&format!("desktop_entry={:?}", crabitty_brand::APP_ID)),
        "{first}"
    );
    assert!(first.contains("urgency=Some(1)"), "{first}");
    assert!(first.contains("summary=\"Build <done>\""), "{first}");
    // The body is escaped for a body-markup server and names the tab.
    assert!(
        first.contains("body=\"a&amp;b &lt;i&gt;x&lt;/i&gt;\\nin "),
        "{first}"
    );
    assert!(first.contains("actions=[\"default\", \"Show\"]"), "{first}");
    assert!(log.contains("clicked id=1 ok=true"), "{log}");
    assert_eq!(run.want("notification_click_focused"), "true");
    // The replacement carries the first one's server id.
    let replaced = log
        .lines()
        .filter(|l| l.contains("summary=\"Command failed (exit 1)\""))
        .collect::<Vec<_>>();
    let original = log
        .lines()
        .find(|l| l.contains("summary=\"Command finished\""))
        .and_then(|l| l.split_whitespace().nth(1).map(str::to_owned))
        .unwrap_or_default();
    let original_id = original.trim_start_matches("id=");
    assert_eq!(replaced.len(), 1, "{log}");
    assert!(
        replaced[0].contains(&format!("replaces={original_id} ")),
        "{log}"
    );
    // The portal was asked after the first frame, and its answer reached
    // the core.
    assert!(
        log.contains("portal ReadOne org.freedesktop.appearance color-scheme"),
        "{log}"
    );
    assert_eq!(run.want("prefers_dark"), "Some(true)");
    assert_eq!(run.want("alive_after_notify"), "true");
}

/// No notification service on the bus (and, in the default smoke
/// environment, no bus at all): nothing is shown, nothing is printed,
/// the terminal keeps working.
#[test]
fn notifications_fail_quietly_without_a_server_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "xdotool", "dbus-daemon", "sh", "sleep"]) {
        return;
    }
    let bus = PrivateBus::start("quiet", false);
    for (name, address) in [
        ("quiet-bus", bus.address.clone()),
        ("quiet-nobus", NO_SESSION_BUS.to_owned()),
    ] {
        let mut env = x11_env();
        env.push(("SMOKE_SCENARIO", "notify".into()));
        env.push(("SMOKE_NO_SERVER", "1".into()));
        env.push(("DBUS_SESSION_BUS_ADDRESS", address));
        let run = run_child(name, XVFB, &env);
        check_common(&run);
        assert_eq!(
            run.want("notified"),
            "true",
            "{name}: the policy approved it"
        );
        assert_eq!(run.want("alive_after_notify"), "true", "{name}");
        assert!(run.line("prefers_dark").is_none(), "{name}: no portal");
    }
}

/// The launcher binary next to this test binary's target directory.
/// Called only once the display tools were found: a missing binary then
/// fails the test (libtest captures standard error, so a skip in the gate
/// would look like a pass).
fn launcher() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let target = exe.parent()?.parent()?;
    let p = target.join(crabitty_brand::BINARY_NAME);
    let gui = target.join(crabitty_brand::GUI_BINARY_NAME);
    assert!(
        p.is_file() && gui.is_file(),
        "the display tools are installed but {} or {} is not built \
         (`cargo build --workspace --bins`, as `just test` does)",
        p.display(),
        gui.display()
    );
    Some(p)
}

/// Single instance (spec 10, 21): second launches through the real
/// launcher open windows in this process (one pid owns them all), `--tab`
/// opens a tab, and an unknown profile is refused.
#[test]
fn second_launch_opens_a_window_in_the_same_process_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "sh"]) {
        return;
    }
    second_launch(false);
}

#[test]
fn second_launch_opens_a_window_in_the_same_process_under_headless_cage() {
    if skip_unless(&["cage", "sh"]) {
        return;
    }
    second_launch(true);
}

fn second_launch(wayland: bool) {
    let Some(launcher) = launcher() else { return };
    let mut env = if wayland { wayland_env() } else { x11_env() };
    env.push(("SMOKE_SCENARIO", "ipc".into()));
    env.push(("SMOKE_IPC", "1".into()));
    env.push(("SMOKE_LAUNCHER", launcher.display().to_string()));
    env.push((
        "SMOKE_RUNS",
        std::env::var("SMOKE_RUNS").unwrap_or_else(|_| "3".into()),
    ));
    let (name, wrapper) = if wayland {
        ("ipc-wayland", CAGE)
    } else {
        ("ipc-x11", XVFB)
    };
    let run = run_child(name, wrapper, &env);
    check_common(&run);
    assert!(run.line("ipc_bind_error").is_none());
    let opens: Vec<&str> = run
        .stdout
        .lines()
        .filter(|l| l.contains("smoke ipc_open "))
        .collect();
    assert!(!opens.is_empty());
    for o in &opens {
        assert!(
            o.contains("code=Some(0)") && o.contains("mapped=true"),
            "{o}"
        );
    }
    assert!(
        run.want("ipc_windows_in_pid").ends_with("windows=2"),
        "{}",
        run.want("ipc_windows_in_pid")
    );
    assert_eq!(run.want("ipc_tab"), "code=Some(0) tab=true");
    assert_eq!(run.want("ipc_unknown_profile"), "code=Some(1)");
}

/// A stopped instance (`SIGSTOP`) never blocks a launch: the launcher
/// gives up after the hello timeout and starts its own process (spec
/// 10.4), which here runs `true` and exits.
#[test]
fn a_stopped_instance_falls_back_to_a_new_process_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "sh", "kill"]) {
        return;
    }
    let Some(launcher) = launcher() else { return };
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("stopped");
    let run_dir = dir.join("run");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&run_dir)
        .expect("runtime dir");
    let script = r#"set -u
"$BIN" -e sh -c 'sleep 60' & first=$!
i=0; while [ -z "$(ls "$XDG_RUNTIME_DIR"/*/instance-*.sock 2>/dev/null)" ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done
sleep 1
kill -STOP $first
start=$(date +%s%N)
"$BIN" -e true; code=$?
end=$(date +%s%N)
echo "second=$code ms=$(( (end-start)/1000000 ))"
kill -CONT $first; kill $first; wait $first 2>/dev/null
"#;
    let mut cmd = Command::new(XVFB_PRIVATE);
    for k in [
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "GSK_RENDERER",
    ] {
        cmd.env_remove(k);
    }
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
    let out = cmd
        .env("XDG_RUNTIME_DIR", &run_dir)
        .env("DBUS_SESSION_BUS_ADDRESS", NO_SESSION_BUS)
        .env("GTK_A11Y", "test")
        .env("GDK_BACKEND", "x11")
        .env("BIN", &launcher)
        .args(["-s", "-screen 0 1280x800x24", "sh", "-c", script])
        .stdin(Stdio::null())
        .output()
        .expect("xvfb-private");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    eprintln!("{text}");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(text.contains("second=0"), "{text}");
    let ms: u64 = text
        .split("ms=")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse().ok())
        .expect("duration");
    // The hello timeout (500 ms) plus a separate start that exits at once.
    assert!(ms < 5000, "fallback took {ms} ms");
    let warnings = toolkit_warnings(&text, false);
    assert!(warnings.is_empty(), "toolkit warnings: {warnings:#?}");
}

/// Layout files against a real instance: `layout apply` opens the two
/// windows of one of the user's own layouts in the running process and
/// each pane runs the program the file gives it; `layout save` writes the
/// open windows as a layout; a start with nothing running opens a layout
/// itself; and a start whose file is not the one that was read opens
/// nothing and ends with the status of a refusal.
#[test]
fn a_layout_is_applied_and_saved_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "sh", "kill", "timeout"]) {
        return;
    }
    let Some(launcher) = launcher() else { return };
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("layout");
    let run_dir = dir.join("run");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&run_dir)
        .expect("runtime dir");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).expect("out dir");
    let layouts = dir
        .join("config")
        .join(crabitty_brand::DIR_NAME)
        .join("layouts");
    std::fs::create_dir_all(&layouts).expect("layouts dir");
    // Layout files of ordinary windows: new windows are not kept running.
    std::fs::write(
        layouts.parent().expect("config folder").join("config.toml"),
        "[sessiond]\ndefault_persistent = false\n",
    )
    .expect("config");
    // What a pane's program leaves behind, for the test to see.
    let marks = |name: &str| {
        format!(
            "run = [\"sh\", \"-c\", \"echo {name} > {}/{name}; sleep 60\"]\n",
            out_dir.display()
        )
    };
    std::fs::write(
        layouts.join("two.toml"),
        format!(
            "version = 1\n[[window]]\nsize = [90, 30]\n[[window.tab]]\n[[window.tab.pane]]\n{}\
             [[window.tab.pane]]\nsplit = \"right\"\n\
             [[window]]\nfocus = true\n[[window.tab]]\n[[window.tab.pane]]\n{}",
            marks("one"),
            marks("two")
        ),
    )
    .expect("layout");
    std::fs::write(
        layouts.join("solo.toml"),
        format!(
            "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\n{}",
            marks("three")
        ),
    )
    .expect("layout");
    let script = r#"set -u
sock() { ls "$XDG_RUNTIME_DIR"/*/instance-*.sock 2>/dev/null; }
mark() { i=0; while [ ! -s "$OUT/$1" ] && [ $i -lt 300 ]; do sleep 0.05; i=$((i+1)); done; cat "$OUT/$1" 2>/dev/null; }
"$BIN" -e sh -c 'sleep 60' & first=$!
i=0; while [ -z "$(sock)" ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done
sleep 1
timeout 90 "$BIN" layout apply two --json > "$OUT/apply.json" 2> "$OUT/apply.err"; echo "apply=$?"
echo "one=$(mark one) two=$(mark two)"
timeout 30 "$BIN" layout save kept --stdout > "$OUT/kept.toml" 2> "$OUT/kept.err"; echo "save=$?"
timeout 30 "$BIN" layout save cmds --with-commands > "$OUT/cmds.out" 2> "$OUT/cmds.err"; echo "save_commands=$?"
kill $first; wait $first 2>/dev/null
rm -f "$XDG_RUNTIME_DIR"/*/instance-*.sock
timeout 60 "$BIN" --layout-file "$LAYOUTS/two.toml" --layout-hash "$ZEROS" --layout-own > "$OUT/changed.out" 2> "$OUT/changed.err"; echo "changed=$?"
"$BIN" layout apply solo > "$OUT/start.out" 2> "$OUT/start.err" & second=$!
echo "three=$(mark three)"
i=0; while [ ! -s "$OUT/start.out" ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done
kill $second; wait $second 2>/dev/null
"#;
    let mut cmd = Command::new(XVFB_PRIVATE);
    for k in [
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "GSK_RENDERER",
    ] {
        cmd.env_remove(k);
    }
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
    let out = cmd
        .env("XDG_RUNTIME_DIR", &run_dir)
        .env("DBUS_SESSION_BUS_ADDRESS", NO_SESSION_BUS)
        .env("GTK_A11Y", "test")
        .env("GDK_BACKEND", "x11")
        .env("BIN", &launcher)
        .env("OUT", &out_dir)
        .env("LAYOUTS", &layouts)
        .env("ZEROS", "0".repeat(64))
        .args(["-s", "-screen 0 1280x800x24", "sh", "-c", script])
        .stdin(Stdio::null())
        .output()
        .expect("xvfb-private");
    let mut text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    let read = |name: &str| std::fs::read_to_string(out_dir.join(name)).unwrap_or_default();
    let files = [
        "apply.json",
        "apply.err",
        "kept.toml",
        "kept.err",
        "cmds.out",
        "cmds.err",
        "changed.out",
        "changed.err",
        "start.out",
        "start.err",
    ]
    .map(|name| (name, read(name)));
    let file = |name: &str| {
        files
            .iter()
            .find(|(n, _)| *n == name)
            .map_or("", |(_, t)| t.as_str())
    };
    for (name, content) in &files {
        text.push_str(&format!("--- {name}\n{content}\n"));
    }
    let cmds = std::fs::read_to_string(layouts.join("cmds.toml")).unwrap_or_default();
    text.push_str(&format!("--- cmds.toml\n{cmds}\n"));
    eprintln!("{text}");
    let _ = std::fs::remove_dir_all(&dir);

    // The running instance opened both windows and started both programs.
    assert!(text.contains("apply=0"), "{text}");
    let answer = file("apply.json");
    assert!(answer.starts_with("{\"ok\":true,\"error\":null"), "{text}");
    assert_eq!(answer.matches("\"kind\":\"plain\"").count(), 2, "{text}");
    assert!(answer.contains("\"programs\":2"), "{text}");
    assert_eq!(file("apply.err"), "", "{text}");
    assert!(text.contains("one=one two=two"), "{text}");

    // The three open windows as a layout: without the programs unless
    // they are asked for.
    assert!(text.contains("save=0"), "{text}");
    let kept = file("kept.toml");
    assert!(kept.starts_with("version = 1\n"), "{text}");
    assert_eq!(kept.matches("[[window]]").count(), 3, "{text}");
    assert_eq!(kept.matches("split = \"right\"").count(), 1, "{text}");
    assert!(!kept.contains("run ="), "{text}");
    assert!(file("kept.err").contains("3 windows"), "{text}");
    assert!(text.contains("save_commands=0"), "{text}");
    assert_eq!(cmds.matches("[[window]]").count(), 3, "{text}");
    assert!(cmds.contains("echo one >"), "{text}");
    assert!(cmds.contains("echo two >"), "{text}");

    // A start with a file that is not the one that was read opens nothing
    // and ends as a refusal.
    assert!(text.contains("changed=7"), "{text}");
    assert_eq!(file("changed.out"), "", "{text}");
    assert!(
        file("changed.err").contains("changed after it was read, so nothing was opened."),
        "{text}"
    );

    // With nothing running, the start opens the layout itself and says so.
    assert!(text.contains("three=three"), "{text}");
    assert!(
        file("start.out").starts_with("Opened 1 window from "),
        "{text}"
    );

    let warnings = toolkit_warnings(&text, false);
    assert!(warnings.is_empty(), "toolkit warnings: {warnings:#?}");
}

// ------------------------------------------------------- Phase 4 (WP-UI)

/// The plugin UI scenario's checks (`docs/specs/plugins.md` 6.6, 7.2, 9.5)
/// against the fake bridge of `smoke_plugins.rs`.
fn check_plugins(run: &Run) {
    check_common(run);
    assert_eq!(run.want("prompt"), "true");
    // Segments are sanitised: the override and the escape are gone.
    // Ordered by plugin id (equal priorities, both on the right).
    assert_eq!(run.want("status_shown"), "true rec[31m|hosts: 3");
    assert_eq!(run.want("status_click"), "true", "the click ran the action");
    // Broken, a long item would lose its end or its whole text, or vanish.
    assert_eq!(
        run.want("status_cut"),
        "ellipsis=true start=true tail=true tooltip=true"
    );
    assert_eq!(
        run.want("indicator_strip"),
        "shown=true red=true label=Some(Some(\"Audit Log is reading commands\"))"
    );
    assert_eq!(run.want("indicator_light"), "light=true red=true");
    let floating = run.want("indicator_floating");
    assert!(
        floating == "hidden=true red=true" || floating.starts_with("skipped"),
        "{floating}"
    );
    assert_eq!(run.want("indicator_off"), "true");
    // The heading is the plugin's name, its trust caption beneath (a
    // warning for an untrusted plugin); the window title does not repeat
    // what the panel title already says.
    assert_eq!(
        run.want("panel_text"),
        "open=true title=\"Changes to ~/.ssh/config \u{b7} Hosts\" \
         who=\"Hosts\" caption=\"Unsigned plugin\" warns=true"
    );
    // The theme's style sheet is in force: the background is the theme's,
    // opaque, where nothing is drawn.
    assert_eq!(run.want("panel_style"), "styled=true background=theme");
    assert_eq!(run.want("panel_button"), "true");
    assert_eq!(
        run.want("panel_list"),
        "items=#prod,web-1,db-1,#lab,lab-1,#Other,pi filtered=#prod,web-1,db-1 row_events=true"
    );
    assert_eq!(run.want("panel_pills"), "prod");
    assert_eq!(
        run.want("panel_no_match"),
        "Some(\"No rows match the filter\")"
    );
    assert_eq!(
        run.want("panel_empty"),
        "Some(\"Nothing to show yet\") title=\"Hosts\""
    );
    // Four badges as four widgets; a cut row shows its full text as a
    // tooltip; group headings (the rows further down may be off screen).
    let mixed = run.want("panel_mixed");
    assert!(
        mixed.starts_with("styled=true most_badges=4 cut_tooltip=true groups=Today"),
        "{mixed}"
    );
    assert_eq!(
        run.want("panel_form"),
        "true",
        "every field's value submitted"
    );
    assert_eq!(
        run.want("panel_replace_close"),
        "same_window=true closed_event=true gone=true"
    );
    assert_eq!(run.want("panel_plugin_close"), "gone=true quiet=true");
    let hostile = run.want("hostile_list");
    assert!(
        // The title is cut to 128 characters, then " · " and the name.
        hostile.starts_with("rows=10000 title_len=136 title_clean=true note=\"Shortened by"),
        "{hostile}"
    );
    assert!(hostile.ends_with("responsive=true"), "{hostile}");
    let ms: u64 = hostile
        .split("ms=")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse().ok())
        .expect("ms");
    assert!(ms < 15_000, "a hostile list took {ms} ms to build");
    let text_ms: u64 = run
        .want("hostile_text")
        .trim_start_matches("ms=")
        .parse()
        .expect("ms");
    assert!(text_ms < 15_000, "a hostile text took {text_ms} ms");
    let file = run.want("file_dialog");
    assert!(
        file.starts_with("asked=true shown=true title=\"Hosts (unsigned plugin): Import hosts\""),
        "{file}"
    );
    assert!(file.ends_with("cancelled=true"), "{file}");
    assert_eq!(
        run.want("consent"),
        "refused=true activate=true unticked=false,false armed=true \
         granted=scrollback.read,ui.status,ui.panel"
    );
    let enter = run.want("consent_enter");
    assert!(
        enter.starts_with("default=cancel:true focus=cancel:true enter="),
        "{enter}"
    );
    if !run.wayland {
        assert!(
            enter.ends_with("enter=Some(false)"),
            "Return cancels: {enter}"
        );
    }
    assert_eq!(run.want("first_use"), "Some(false)");
    assert_eq!(
        run.want("plugins_page"),
        "listed=true badge=true revoke_button=true revoked=true reloaded=true \
         disabled_written=true bridge_told=true"
    );
    // A bundled plugin's permissions are listed with no Revoke; its id is
    // shown only in About; the switch of a card with a part writes both.
    assert_eq!(
        run.want("plugins_card"),
        "card_permissions=true card_about=true card_switch_covers_parts=true"
    );
    // A plugin's settings are in its card, not in the page list; writing
    // one keeps its section open.
    assert_eq!(
        run.want("plugins_settings_inline"),
        "no_plugin_pages=true label=\"Settings (2)\" control=true written=true kept_open=true"
    );
    // A search hit names its plugin and shows the row in the card.
    assert_eq!(
        run.want("plugins_settings_search"),
        "hit=true caption=\"Audit Log plugin\" show=true revealed=true opened=true"
    );
    // A state change from the host reaches the card in place.
    assert_eq!(
        run.want("plugins_follow_state"),
        "state=true restart=true same_card=true back=true"
    );
    assert_eq!(
        run.want("palette_prompt"),
        "who=\"Hosts (unsigned plugin)\" answered=true"
    );
}

#[test]
fn plugin_ui_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "xdotool", "sh", "sleep"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "plugins".into()));
    // GTK's file chooser saves its state through GSettings: in memory,
    // not the host's dconf.
    env.push(("GSETTINGS_BACKEND", "memory".into()));
    let run = run_child("plugins-x11", XVFB, &env);
    check_plugins(&run);
}

#[test]
fn plugin_ui_under_headless_cage() {
    if skip_unless(&["cage", "sh", "sleep"]) {
        return;
    }
    let mut env = wayland_env();
    env.push(("SMOKE_SCENARIO", "plugins".into()));
    env.push(("GSETTINGS_BACKEND", "memory".into()));
    let run = run_child("plugins-wayland", CAGE, &env);
    check_plugins(&run);
}

/// The background-task scenario's checks (`docs/specs/background-tasks.md`
/// sections 3 to 6): park by chord, a live preview, work in the new
/// shell, the exit notice, the picker with two tasks, a zoomed pane whose
/// slot closes, a restore beside, the close confirmation, and the question
/// a window asks when its programs could be kept running.
fn check_park(run: &Run) {
    check_common(run);
    assert_eq!(run.want("prompt"), "true");
    assert_eq!(run.want("parked_by_chord"), "true true");
    let preview = run.want("preview_updates");
    assert!(preview.starts_with("true "), "{preview}");
    assert!(preview.contains("tick"), "{preview}");
    assert_eq!(run.want("new_shell_works"), "true");
    let notice = run.want("exit_notice");
    assert!(notice.starts_with("true "), "{notice}");
    assert_eq!(run.want("two_parked"), "true");
    let picker = run.want("picker_restore");
    assert!(
        picker.starts_with("open=true rows=8 restored=true parked=2"),
        "{picker}"
    );
    assert_eq!(
        run.want("zoomed_park"),
        "zoomed_before=true stays_zoomed=true on_neighbour=true panes=2"
    );
    assert_eq!(run.want("restore_split"), "ok panes=true unzoomed=true");
    assert_eq!(
        run.want("overview"),
        "opened=true preview=true listed=true closed=true"
    );
    let confirm = run.want("close_confirmation");
    assert!(
        confirm.starts_with("asked=true named=true cancel=true"),
        "{confirm}"
    );
    let question = run.want("close_question");
    assert!(
        question.starts_with(
            "asked=true buttons=true tick=true how=true field=true focus=true refused=true \
             valid_again=true cancel=true kept=true"
        ),
        "{question}"
    );
    for name in [
        "park_running_dark",
        "park_ended_dark",
        "park_two_light",
        "park_split_dark",
        "overview_dark",
    ] {
        run.frame_ok(name);
    }
}

#[test]
fn parked_panes_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "xdotool", "sh", "sleep"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "park".into()));
    let run = run_child("park-x11", XVFB, &env);
    check_park(&run);
}

#[test]
fn parked_panes_under_headless_cage() {
    if skip_unless(&["cage", "sh", "sleep"]) {
        return;
    }
    let mut env = wayland_env();
    env.push(("SMOKE_SCENARIO", "park".into()));
    let run = run_child("park-wayland", CAGE, &env);
    check_park(&run);
}

/// The plugin tool next to this test binary's target directory. As
/// [`launcher`]: called once the display tools were found, so a missing
/// binary fails the test.
fn plugin_tool() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let p = exe
        .parent()?
        .parent()?
        .join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME);
    assert!(
        p.is_file(),
        "the display tools are installed but {} is not built \
         (`cargo build --workspace --bins`, as `just test` does)",
        p.display()
    );
    Some(p)
}

/// The SDK template plugin, packed and installed by the tool into the
/// child's store (its HOME and XDG directories under `dir`), and the
/// child's config file at the platform location (so `+plugin disable`
/// edits the file the window watches).
fn install_template(dir: &Path, tool: &Path) -> Vec<(&'static str, String)> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let src = dir.join("hello-src");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::copy(
        repo.join("sdk/rust/template/plugin.toml"),
        src.join("plugin.toml"),
    )
    .expect("manifest");
    std::fs::copy(
        repo.join("crates/plugin-testkit/fixtures/hello.wasm"),
        src.join("hello_plugin.wasm"),
    )
    .expect("component");
    let config_dir = dir.join("config").join(crabitty_brand::DIR_NAME);
    std::fs::create_dir_all(&config_dir).expect("config dir");
    let config = config_dir.join("config.toml");
    std::fs::write(
        &config,
        "[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n[notifications]\nwhen = \"always\"\n",
    )
    .expect("config");
    let pkg = dir.join("hello.pkg");
    let tool_env = |c: &mut Command| {
        c.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        for (k, sub) in [
            ("HOME", "home"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
        ] {
            let d = dir.join(sub);
            let _ = std::fs::create_dir_all(&d);
            c.env(k, d);
        }
    };
    for args in [
        vec![
            "pack".to_owned(),
            src.display().to_string(),
            pkg.display().to_string(),
        ],
        vec![
            "install".to_owned(),
            pkg.display().to_string(),
            "--yes".to_owned(),
        ],
    ] {
        let mut c = Command::new(tool);
        c.args(&args);
        tool_env(&mut c);
        let o = c.output().expect("run the plugin tool");
        assert!(
            o.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
    }
    vec![("SMOKE_CONFIG", config.display().to_string())]
}

/// `(name, t_ns)` of each mark of a start-up trace, relative to its `t0`.
fn trace_marks(trace: &str) -> Vec<(String, u64)> {
    let field = |l: &str, k: &str| -> Option<String> {
        let at = l.find(&format!("\"{k}\":"))? + k.len() + 3;
        Some(
            l[at..]
                .split([',', '}'])
                .next()?
                .trim_matches('"')
                .to_owned(),
        )
    };
    let t0: u64 = trace
        .lines()
        .find(|l| l.contains(r#""kind":"header""#))
        .and_then(|l| field(l, "t0_ns"))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    trace
        .lines()
        .filter(|l| l.contains(r#""kind":"mark""#))
        .filter_map(|l| {
            let t: u64 = field(l, "t_ns")?.parse().ok()?;
            Some((field(l, "name")?, t.saturating_sub(t0)))
        })
        .collect()
}

/// Plugins spec 14.7 and 4.1: the GUI's plugin host over a store the tool
/// filled; the palette entry appears after the first frame, running it
/// activates the plugin and its notification passes the core's policy,
/// `+plugin disable` removes the entry live, and no plugin mark is in the
/// trace before `first_frame_presented`.
#[test]
fn plugin_end_to_end_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "sh"]) {
        return;
    }
    let (Some(tool), Some(launcher)) = (plugin_tool(), launcher()) else {
        return;
    };
    let trace = Path::new("/tmp").join(format!(
        "shell-gtk-smoke-{}-plugin-e2e-trace.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&trace);
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "plugin_e2e".into()));
    env.push(("SMOKE_PLUGIN_TOOL", tool.display().to_string()));
    env.push(("SMOKE_LAUNCHER", launcher.display().to_string()));
    env.push(("SMOKE_TRACE", trace.display().to_string()));
    let run = run_child_prepared("plugin-e2e", XVFB, &env, &|dir| {
        install_template(dir, &tool)
    });
    check_common(&run);
    assert_eq!(run.want("plugin_palette_entry"), "true");
    assert_eq!(run.want("plugin_action_ran"), "Ok(())");
    assert_eq!(run.want("plugin_notified"), "true");
    assert_eq!(run.want("plugin_state_after_run"), "Active");
    assert_eq!(run.want("plugin_disable_command"), "true");
    assert_eq!(run.want("plugin_entry_removed"), "true");
    assert_eq!(run.want("plugin_state_after_disable"), "Disabled");
    let text = std::fs::read_to_string(&trace).unwrap_or_default();
    let _ = std::fs::remove_file(&trace);
    let marks = trace_marks(&text);
    let ff = marks
        .iter()
        .position(|(n, _)| n == "first_frame_presented")
        .unwrap_or_else(|| panic!("no first_frame_presented in\n{text}"));
    let ff_t = marks[ff].1;
    let plugin: Vec<&(String, u64)> = marks
        .iter()
        .filter(|(n, _)| n.starts_with("plugin_"))
        .collect();
    assert!(
        plugin.iter().any(|(n, _)| n == "plugin_index_loaded")
            && plugin.iter().any(|(n, _)| n == "plugin_activated"),
        "the host's marks are in the trace:\n{text}"
    );
    for (i, (n, t)) in marks.iter().enumerate() {
        if n.starts_with("plugin_") {
            assert!(i > ff && *t >= ff_t, "{n} before the first frame:\n{text}");
        }
    }
    eprintln!(
        "plugin e2e: first_frame_presented at {:.2} ms after t0",
        ff_t as f64 / 1e6
    );
}

/// A plugin's view as a tab (plugins spec 28): the plugin test service,
/// laid out as a bundled plugin that declares a view, through the GUI's
/// real host and the plugin tool's launcher. The view opens from the
/// palette, a search typed into the tab shows its hit, Enter shows the
/// timeline with the stored output in colour, Esc goes back, clears the
/// query and closes the tab.
#[test]
fn view_tab_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "sh"]) {
        return;
    }
    let Some(tool) = plugin_tool() else {
        return;
    };
    let target = tool.parent().expect("target dir").to_path_buf();
    let svc = target.join("plugin-rpc-test-service");
    assert!(
        svc.is_file(),
        "the display tools are installed but {} is not built \
         (`cargo build --workspace --bins`, as `just test` does)",
        svc.display()
    );
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "view_tab".into()));
    env.push(("SMOKE_PLUGIN_TOOL", tool.display().to_string()));
    let run = run_child_prepared("view-tab", XVFB, &env, &move |dir| {
        let plugin = dir.join("bundled").join("dev.example.svc");
        std::fs::create_dir_all(plugin.join("bin")).expect("bundled dir");
        std::fs::write(
            plugin.join("plugin.toml"),
            "manifest = 1\nid = \"dev.example.svc\"\nname = \"Service Probe\"\n\
             version = \"1.0.0\"\napi = \"1.0.0-draft.1\"\nkind = \"service\"\n\
             activation = [\"onView:history\"]\ncapabilities = [\"ui.view\"]\n\n\
             [entry]\nlinux = \"bin/svc\"\nwindows = \"bin/svc.exe\"\n\n\
             [[views]]\nid = \"history\"\ntitle = \"Command History\"\n",
        )
        .expect("manifest");
        std::fs::copy(&svc, plugin.join("bin/svc")).expect("the test service");
        let config = dir.join("view-config.toml");
        std::fs::write(
            &config,
            "[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n",
        )
        .expect("config");
        vec![
            ("SMOKE_BUNDLED", dir.join("bundled").display().to_string()),
            ("SMOKE_CONFIG", config.display().to_string()),
        ]
    });
    check_common(&run);
    assert_eq!(
        run.want("view_tab"),
        "entry=true ran=ok opened=true hits=true typed=true query=\"make\" timeline=true \
         back=true cleared=true closed=true"
    );
    run.frame_ok("view_timeline_dark");
}

/// The bundled plugins (plugins spec 12.3, 14.7): the SSH manager and the
/// audit log, laid out by `scripts/stage-bundled-plugins.sh` from the
/// workspace's binaries into a bundled directory the GUI's host is given,
/// run through the real launcher. Their palette entries and status
/// segments appear after the first frame, the SSH host list opens, a
/// command in an integrated bash pane reaches the audit log, the
/// indicator stays dark (a bundled plugin doing its declared work), and a
/// parked task and the segments are read back together (screenshots with `SMOKE_SHOT_DIR`). No plugin
/// mark precedes `first_frame_presented`.
fn bundled_run(theme: &str, theme_name: &str) {
    if skip_unless(&["Xvfb", "xauth", "xdotool", "bash", "ssh"]) {
        return;
    }
    // With the display tools present (the gate's container), a missing
    // binary fails the test: libtest captures standard error, so a skip
    // there would look like a pass.
    let Some(tool) = plugin_tool() else {
        panic!(
            "the display tools are installed but the plugin tool is not built \
             (`cargo build --workspace --bins`, as `just test` does)"
        );
    };
    let target = tool.parent().expect("target dir").to_path_buf();
    for exe in ["ssh-manager", "audit-log", "agents", "repositories"] {
        assert!(
            target.join(exe).is_file(),
            "the display tools are installed but {exe} is not built \
             (`cargo build --workspace --bins`, as `just test` does)"
        );
    }
    let trace = Path::new("/tmp").join(format!(
        "shell-gtk-smoke-{}-bundled-{theme}-trace.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&trace);
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "bundled".into()));
    env.push(("SMOKE_THEME", theme.into()));
    env.push(("SMOKE_PLUGIN_TOOL", tool.display().to_string()));
    env.push(("SMOKE_TRACE", trace.display().to_string()));
    let stage =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/stage-bundled-plugins.sh");
    let theme_name = theme_name.to_owned();
    let run = run_child_prepared(&format!("bundled-{theme}"), XVFB, &env, &move |dir| {
        let bundled = dir.join("bundled");
        let st = Command::new(&stage)
            .arg(&target)
            .arg(&bundled)
            .status()
            .expect("stage the bundled plugins");
        assert!(st.success(), "staging failed");
        let ssh = dir.join("home/.ssh");
        std::fs::create_dir_all(&ssh).expect("fixture .ssh");
        std::fs::write(
            ssh.join("config"),
            "Host web\n  HostName 10.0.0.5\n  Port 2200\n\nHost db\n  HostName db.internal\n",
        )
        .expect("fixture ssh config");
        let config = dir.join("bundled-config.toml");
        std::fs::write(
            &config,
            format!(
                "theme = \"{theme_name}\"\n\n[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n\n[tabs]\nshow = \"always\"\n\n\
                 [shell]\nprogram = \"/bin/bash\"\n\n\
                 [plugin.\"io.zerkersec.ssh-manager\"]\nssh_config_file = \"{}\"\n",
                ssh.join("config").display()
            ),
        )
        .expect("config");
        vec![
            ("SMOKE_BUNDLED", bundled.display().to_string()),
            ("SMOKE_CONFIG", config.display().to_string()),
        ]
    });
    check_common(&run);
    assert_eq!(run.want("prompt"), "true");
    assert_eq!(run.want("bundled_palette"), "true");
    let status = run.want("bundled_status");
    assert!(status.starts_with("true"), "{status}");
    assert_eq!(run.want("ssh_hosts_panel"), "ok true");
    assert_eq!(run.want("audit_logged"), "true");
    // The history tab finds the command and shows its pane's timeline with
    // the command's stored output under it (the host captures it, the
    // plugin stores it, the tab replays it).
    assert_eq!(
        run.want("history"),
        "entry=true ran=ok opened=true found=true timeline=true body=output closed=true selected=true page=true block=true"
    );
    assert_eq!(
        run.want("indicator"),
        "false None",
        "a bundled plugin doing its declared work does not light the indicator"
    );
    assert_eq!(run.want("parked"), "ok true");
    run.frame_ok(&format!("bundled_{theme}"));
    // The two halves of Agents are one card.
    assert_eq!(run.want("bundled_listed"), "true [] agents_one_card=true");
    // The start-up plugins are running after a fresh staging (they once
    // sat at "not running" after a new build).
    assert_eq!(run.want("bundled_running"), "true");
    assert_eq!(run.want("bundled_disabled"), "true []");
    let text = std::fs::read_to_string(&trace).unwrap_or_default();
    let _ = std::fs::remove_file(&trace);
    let marks = trace_marks(&text);
    let ff = marks
        .iter()
        .position(|(n, _)| n == "first_frame_presented")
        .unwrap_or_else(|| panic!("no first_frame_presented in\n{text}"));
    assert!(
        marks.iter().any(|(n, _)| n == "plugin_activated"),
        "the bundled plugins activated:\n{text}"
    );
    for (i, (n, t)) in marks.iter().enumerate() {
        if n.starts_with("plugin_") {
            assert!(
                i > ff && *t >= marks[ff].1,
                "{n} before the first frame:\n{text}"
            );
        }
    }
}

#[test]
fn bundled_plugins_dark_under_xvfb() {
    bundled_run("dark", "crab-crimson");
}

#[test]
fn bundled_plugins_light_under_xvfb() {
    bundled_run("light", "coral-reef");
}

/// The settings window, plugin panels, the consent dialog, About and the
/// context menu share one style sheet (`window_style.rs`): it is not
/// installed before the first of them opens, each of them carries its
/// class, and a live change of `window.style` reaches an open settings
/// window (screenshots of every window with `SMOKE_SHOT_DIR`).
#[test]
fn window_style_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "xdotool", "sh", "sleep"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "window_style".into()));
    env.push(("GSETTINGS_BACKEND", "memory".into()));
    let run = run_child("window-style-x11", XVFB, &env);
    check_common(&run);
    assert_eq!(run.want("prompt"), "true");
    assert_eq!(run.want("style_before"), "ready=true installed=false");
    assert_eq!(run.want("style_first"), "installed=true glass=false");
    assert_eq!(
        run.want("style_live"),
        "glass=true translucent=true solid=true opaque=true",
        "{}",
        run.want("style_alpha")
    );
    assert_eq!(
        run.want("style_classes"),
        "settings=true panel=true consent=true about=true menu=true"
    );
    assert!(
        run.line("shot_error").is_none(),
        "{:?}",
        run.line("shot_error")
    );
}

/// The theme chooser: nothing of it at start-up, opened once by the
/// action, the config written by its buttons and its switch, the search,
/// the keyboard, and the settings row that opens it.
#[test]
fn theme_chooser_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth", "xdotool", "sh", "sleep"]) {
        return;
    }
    let mut env = x11_env();
    env.push(("SMOKE_SCENARIO", "theme_chooser".into()));
    let run = run_child("theme-chooser-x11", XVFB, &env);
    check_common(&run);
    assert_eq!(
        run.want("chooser_start"),
        "built=0 held=false windows=0",
        "nothing of the chooser is built before it is opened"
    );
    assert_eq!(
        run.want("chooser_open"),
        "asked=true opened=true mapped=true built=1 title=Themes"
    );
    assert_eq!(
        run.want("chooser_again"),
        "same=true built=1 windows=1",
        "a second call raises the window that is open"
    );
    let list = run.want("chooser_list");
    assert!(list.starts_with("loaded=true rows="), "{list}");
    assert!(
        list.ends_with(
            "marked=crab-crimson selected=crab-crimson own_heading=true family_heading=true"
        ),
        "{list}"
    );
    assert_eq!(
        run.want("chooser_select"),
        "dark=true light=true selected=catppuccin-latte \
         named=Some((\"Catppuccin Latte\", \"by Catppuccin, MIT licence\")) file_theme=\"\"",
        "selecting a row writes nothing"
    );
    assert_eq!(
        run.want("chooser_use"),
        "saved=true applied=true marked=catppuccin-latte status=\"\" \
         line=theme = \"catppuccin-latte\""
    );
    let follow = run.want("chooser_follow");
    assert!(
        follow.starts_with(
            "saved=true on=true cards=Some((\"Catppuccin Mocha\", \"Catppuccin Latte\")) line=theme = {"
        ),
        "{follow}"
    );
    let modes = run.want("chooser_modes");
    assert!(
        modes.starts_with(
            "dark=true light=true applied=true \
             cards=Some((\"Tokyo Night\", \"Tokyo Night Day\")) marked=tokyo-night line=theme = {"
        ),
        "{modes}"
    );
    assert_eq!(
        run.want("chooser_single"),
        "saved=true on=false marked=tokyo-night-storm line=theme = \"tokyo-night-storm\""
    );
    let search = run.want("chooser_search");
    assert!(
        search.starts_with(
            "found=tokyo-night,tokyo-night-storm,tokyo-night-day light=tokyo-night-day \
             selected=tokyo-night-day none=0 told=true all="
        ),
        "{search}"
    );
    assert_eq!(
        run.want("chooser_keys"),
        format!(
            "typed=gruvbox-dark,gruvbox-light first=gruvbox-dark down=gruvbox-light \
             up=gruvbox-dark entered=true cleared={} open=true",
            search.rsplit("all=").next().unwrap_or_default()
        ),
        "typing searches, the arrows move, Enter uses the theme, Escape clears the search"
    );
    assert_eq!(
        run.want("chooser_glass"),
        "picked=true saved=true styled=true slider=72/95",
        "glass is written, the chooser turns to glass, the slider shows the glass default"
    );
    assert_eq!(run.want("chooser_opacity"), "saved=true status=\"\"");
    assert_eq!(
        run.want("chooser_contrast"),
        "start=Some(4.5)/Some(\"4.5\") followed=true unsaved=true saved=true \
         shown=Some(6.0)/Some(\"6\") status=\"\"",
        "the slider starts at the default, the sample follows it before the save, the key is written"
    );
    assert_eq!(
        run.want("chooser_hard_to_read"),
        "selected=true \
         line=Some(\"Some colours of this theme are hard to read on its background: green, \
         yellow, cyan. They are drawn darker.\") \
         off=Some(\"Some colours of this theme are hard to read on its background: green, \
         yellow, cyan.\") default=true default_line=None",
        "a theme with colours that are hard to read says so, the line follows the slider, \
         the default theme has none"
    );
    assert_eq!(run.want("chooser_closed"), "closed=true windows=0");
    assert_eq!(
        run.want("chooser_settings_row"),
        "settings=true title=\"Gruvbox Light\" button=\"Choose\u{2026}\" opened=true \
         mapped=true built=2"
    );
    let pair = run.want("chooser_settings_pair");
    assert!(
        pair.starts_with(
            "shown=true title=\"Dark: Gruvbox Dark, light: Gruvbox Light\" button=true line=theme = {"
        ),
        "{pair}"
    );
}
