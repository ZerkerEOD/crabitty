//! Window smoke tests (renderer spec section 13.5), each in an isolated
//! display so nothing opens on the user's session:
//!
//! - X11: `xvfb-run` (a private Xvfb server);
//! - Wayland: `cage` with `WLR_BACKENDS=headless` (a private wlroots
//!   compositor without outputs on any real screen).
//!
//! Each test re-runs this test binary as the child (`smoke_child`, which
//! does nothing unless `SMOKE_CHILD=1`) inside the display, with
//! `WAYLAND_DISPLAY`, `DISPLAY` and the compositor instance variables of
//! the parent session removed. Tests skip, with a message on standard
//! error, where the display tools are missing (hosted CI installs its own).

#![cfg(target_os = "linux")]

use std::io::Read;
use std::path::Path;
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
}

/// One display at a time: `xvfb-run -a` picks its display number racily,
/// so two concurrent runs can share one server and kill each other's.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Runs `wrapper... <this test binary> smoke_child` with `env`.
fn run_child(wrapper: &[&str], env: &[(&str, &str)]) -> Run {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let exe = std::env::current_exe().expect("test binary path");
    let mut cmd = Command::new(wrapper[0]);
    cmd.args(&wrapper[1..])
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
    ] {
        cmd.env_remove(k);
    }
    // Start-up rule 1 of ADR 0109 (the child is a test thread, so the
    // shell's own pre-thread `set_var` is not used here).
    cmd.env("GSK_RENDERER", "gl")
        .env("GDK_DISABLE", "vulkan")
        .env("SMOKE_CHILD", "1");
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
        if start.elapsed() > Duration::from_secs(90) {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let run = Run {
        ok: status.is_some_and(|s| s.success()),
        stdout: o.join().unwrap_or_default(),
        stderr: e.join().unwrap_or_default(),
    };
    eprintln!(
        "--- child stdout ---\n{}\n--- child stderr ---\n{}\n--- status {status:?}",
        run.stdout, run.stderr
    );
    run
}

/// GLib/GTK log lines at warning level or above, from our process. The
/// compositor's own log (cage, wlroots, Xwayland) is excluded.
fn toolkit_warnings(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .filter(|l| {
            (l.contains("-WARNING **") || l.contains("-CRITICAL **") || l.contains("-ERROR **"))
                && !l.starts_with("00:")
        })
        .collect()
}

fn check_common(run: &Run) {
    assert!(run.ok, "child failed");
    let gl = run.line("gl").expect("GL context line");
    assert!(!gl.is_empty());
    let colours: usize = run
        .line("readback_colours")
        .expect("read-back")
        .parse()
        .expect("colour count");
    assert!(colours >= 2, "frame read back blank ({colours} colours)");
    assert_eq!(
        run.line("readback_found").as_deref(),
        Some("[true, true, true]"),
        "placeholder colours (background, block, strip) in the read-back"
    );
    let resized = run.line("resized").expect("resize observed");
    assert!(resized.contains("viewport"), "{resized}");
    assert!(run.line("readback_after").is_some());
    assert_eq!(
        run.line("clipboard").as_deref(),
        Some(
            "[(ClipboardToken(0), Some(\"smoke Clipboard \u{e9}\")), \
             (ClipboardToken(1), Some(\"smoke Primary \u{e9}\"))]"
        ),
        "clipboard and primary round trip"
    );
    assert!(run.line("closing").is_some(), "closed cleanly");
    assert!(
        run.stdout.contains("stage first_frame_presented"),
        "presentation recorded"
    );
    let warnings = toolkit_warnings(&run.stderr);
    assert!(warnings.is_empty(), "toolkit warnings: {warnings:#?}");
}

#[test]
fn window_under_xvfb() {
    if skip_unless(&["xvfb-run", "Xvfb", "xdotool", "xprop"]) {
        return;
    }
    let run = run_child(
        &["xvfb-run", "-a", "-s", "-screen 0 1280x800x24"],
        &[
            ("GDK_BACKEND", "x11"),
            ("SMOKE_KIND", "x11"),
            ("SMOKE_INPUT", "1"),
        ],
    );
    check_common(&run);
    let class = run.line("wm_class").expect("WM_CLASS read");
    assert!(
        class.contains(&format!("\"{}\"", hermitty_brand::APP_ID)),
        "WM_CLASS {class}"
    );
    let keys = run.line("keys").expect("keys typed");
    for want in [
        "Press/Char('a')/Some(KeyA)/mods=0/text=\"a\"",
        "text=\"A\"",
        "Named(Tab)",
        "Named(F(5))",
        "Named(Keypad(Enter))",
        "Named(Escape)",
        "Some(KeyC)/mods=4",
    ] {
        assert!(keys.contains(want), "{want} missing from {keys}");
    }
}

#[test]
fn window_under_headless_cage() {
    if skip_unless(&["cage", "wlr-randr"]) {
        return;
    }
    let run = run_child(
        &["cage", "--"],
        &[
            ("WLR_BACKENDS", "headless"),
            ("WLR_LIBINPUT_NO_DEVICES", "1"),
            ("GDK_BACKEND", "wayland"),
            ("SMOKE_KIND", "wayland"),
            ("SMOKE_SCALE", "1.25"),
        ],
    );
    check_common(&run);
    assert!(
        run.stdout.contains("feedback"),
        "presentation time from wp_presentation"
    );
    // GtkGLArea's framebuffer follows GTK's surface scale exactly:
    // viewport = ceil(logical x surface scale).
    let scaled = run.line("scaled").expect("scale change observed");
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
    assert!(
        scaled.contains(&want),
        "framebuffer does not follow the surface scale ({want}): {scaled}"
    );
    assert!(run.line("fractional").is_some());
}

/// The GLX path of the GL loader (`glXGetProcAddressARB`) and a desktop GL
/// core context: GTK falls back to GLX on X11 when EGL is disabled.
#[test]
fn window_under_xvfb_glx() {
    if skip_unless(&["xvfb-run", "Xvfb", "xdotool", "xprop"]) {
        return;
    }
    let run = run_child(
        &["xvfb-run", "-a", "-s", "-screen 0 1280x800x24"],
        &[
            ("GDK_BACKEND", "x11"),
            ("GDK_DISABLE", "vulkan,egl"),
            ("SMOKE_KIND", "x11"),
        ],
    );
    check_common(&run);
    let gl = run.line("gl").unwrap_or_default();
    assert!(gl.contains("GdkX11GLContextGLX"), "{gl}");
}

/// Protocol-level checks on Wayland: the `xdg_toplevel` app id, and what
/// GTK does with a fractional scale (logged by libwayland with
/// `WAYLAND_DEBUG=client`; the log is printed for the record).
#[test]
fn wayland_app_id_and_fractional_protocol() {
    if skip_unless(&["cage", "wlr-randr"]) {
        return;
    }
    let run = run_child(
        &["cage", "--"],
        &[
            ("WLR_BACKENDS", "headless"),
            ("WLR_LIBINPUT_NO_DEVICES", "1"),
            ("GDK_BACKEND", "wayland"),
            ("SMOKE_KIND", "wayland"),
            ("SMOKE_SCALE", "1.25"),
            ("WAYLAND_DEBUG", "client"),
        ],
    );
    assert!(run.ok, "child failed");
    let app_id = format!("set_app_id(\"{}\")", hermitty_brand::APP_ID);
    assert!(run.stderr.contains(&app_id), "{app_id} not sent");
    // For the record: whether the compositor offers fractional scaling,
    // and what GTK asked of wp_viewport.
    let fractional = run
        .stderr
        .lines()
        .any(|l| l.contains("global(") && l.contains("wp_fractional_scale_manager_v1"));
    eprintln!("compositor offers wp_fractional_scale_manager_v1: {fractional}");
    for l in run.stderr.lines().filter(|l| {
        l.contains("preferred_buffer_scale")
            || l.contains("set_destination")
            || l.contains("preferred_scale(")
    }) {
        eprintln!("protocol: {l}");
    }
}
