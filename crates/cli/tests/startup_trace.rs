//! The executable end to end (renderer spec sections 12, 13.5 and 16.1
//! item 10): `<binary> --exit-after first-content --startup-trace=FILE -e
//! sh -c 'echo ok'` exits 0 and writes a trace with every mark of section
//! 12, in order, under an isolated X11 server (`scripts/xvfb-private.sh`) and an isolated
//! headless Wayland compositor (`cage`). Nothing opens on the user's
//! session: `WAYLAND_DISPLAY`, `DISPLAY` and the compositor variables are
//! removed. Skips, with a message, where the tools are missing.
//!
//! The environment is the same as the window smoke tests'
//! (`shells/linux-gtk/tests/smoke.rs`), so a run does not depend on the
//! host's desktop services:
//! - no session bus: `DBUS_SESSION_BUS_ADDRESS` names a socket that does
//!   not exist, so GIO neither reaches the user's bus (portals, the
//!   accessibility bus) nor autolaunches one with `dbus-launch`;
//! - `GTK_A11Y=test`: GTK's in-process accessibility backend (GTK's
//!   documentation recommends it for test suites and CI). The AT-SPI
//!   backend needs the `org.a11y.Bus` service, which CI images without
//!   at-spi2-core lack (GTK warns "Unable to acquire the address of the
//!   accessibility bus");
//! - under cage the program runs without `DISPLAY`: cage starts Xwayland
//!   lazily on the first X client, and Mesa's Vulkan device-select layer
//!   (loaded when EGL tries zink on a machine without a DRM render node,
//!   like the CI runner) connects to `DISPLAY`, which starts Xwayland and
//!   waits for it: 0.2-0.4 s here, about 5 s on the CI runner;
//! - output is read from both standard output and standard error:
//!   Debian's and Ubuntu's `xvfb-run` run the program as `"$@" 2>&1`, Arch's
//!   keeps the streams apart.
//!
//! `WLR_RENDERER=pixman` in the environment makes cage behave as on the
//! CI runner (no render node for clients: Mesa logs "failed to get driver
//! name for fd -1" and falls back to llvmpipe).

#![cfg(target_os = "linux")]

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

fn have(tool: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| Path::new(&d).join(tool).is_file()))
}

fn skip_unless(tools: &[&str]) -> bool {
    let missing: Vec<_> = tools.iter().filter(|t| !have(t)).collect();
    if missing.is_empty() {
        return false;
    }
    eprintln!("SKIPPED: {missing:?} not installed; the startup test needs them");
    true
}

/// The binary Cargo built next to this test's `deps` directory. On Linux
/// it is the launcher, which `exec`s the GTK host built next to it (spec
/// 10.1): `cargo test --workspace` builds both.
fn binary() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary");
    let dir = exe.parent().and_then(Path::parent).expect("target dir");
    let gui = dir.join(crabitty_brand::GUI_BINARY_NAME);
    assert!(
        gui.is_file(),
        "{} missing: build the GTK host package (cargo test --workspace builds it)",
        gui.display()
    );
    dir.join(crabitty_brand::BINARY_NAME)
}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Out {
    status: Option<std::process::ExitStatus>,
    trace: String,
    /// Standard output and standard error, in that order (see the module
    /// documentation: `xvfb-run` may merge them).
    output: String,
}

/// A socket path that never exists: GIO fails to connect at once.
const NO_SESSION_BUS: &str = "unix:path=/nonexistent/session-bus";

fn run(name: &str, wrapper: &[&str], env: &[(&str, &str)], command: &[&str]) -> Out {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Private (0700) and under /tmp itself: the compositor's and the
    // instance's sockets in `run/` must fit a socket address (107 bytes).
    let dir = Path::new("/tmp").join(format!("cli-startup-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .expect("scratch");
    let trace = dir.join("trace.jsonl");
    let mut cmd = Command::new(wrapper[0]);
    cmd.process_group(0)
        .args(&wrapper[1..])
        .arg(binary())
        .arg("--exit-after")
        .arg("first-content")
        .arg(format!("--startup-trace={}", trace.display()))
        .arg("-e")
        .args(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for k in [
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "DISPLAY",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "SWAYSOCK",
        "XAUTHORITY",
        "GDK_BACKEND",
        "GSK_RENDERER",
        "GDK_DISABLE",
        "GDK_DEBUG",
        "XDG_SESSION_TYPE",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("DBUS_SESSION_BUS_ADDRESS", NO_SESSION_BUS)
        .env("GTK_A11Y", "test");
    for (k, sub) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_CACHE_HOME", "cache"),
    ] {
        let d = dir.join(sub);
        let _ = std::fs::create_dir_all(&d);
        cmd.env(k, d);
    }
    // A private runtime directory: nothing reaches the session's (cage
    // puts its Wayland socket here; the launcher does not look for an
    // instance with `--startup-trace`, spec 10.1).
    let runtime = dir.join("run");
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&runtime);
    cmd.env("XDG_RUNTIME_DIR", &runtime);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn");
    let read = |mut r: Box<dyn std::io::Read + Send>| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = r.read_to_string(&mut s);
            s
        })
    };
    let o = read(Box::new(child.stdout.take().expect("stdout")));
    let e = read(Box::new(child.stderr.take().expect("stderr")));
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().expect("wait") {
            break Some(s);
        }
        if start.elapsed() > Duration::from_secs(60) {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", child.id())])
                .status();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let (stdout, stderr) = (o.join().unwrap_or_default(), e.join().unwrap_or_default());
    eprintln!(
        "--- {name}: {status:?} after {:.2} s\n--- trace\n{}\n--- stdout\n{stdout}\n--- stderr\n{stderr}",
        start.elapsed().as_secs_f64(),
        std::fs::read_to_string(&trace).unwrap_or_default(),
    );
    let out = Out {
        status,
        trace: std::fs::read_to_string(&trace).unwrap_or_default(),
        output: stdout + &stderr,
    };
    let _ = std::fs::remove_dir_all(&dir);
    out
}

/// `(name, t_ns)` of each mark, in file order.
fn marks(trace: &str) -> Vec<(String, u64)> {
    trace
        .lines()
        .filter(|l| l.contains(r#""kind":"mark""#))
        .map(|l| {
            let field = |k: &str| {
                let at = l.find(&format!("\"{k}\":")).expect(k) + k.len() + 3;
                l[at..]
                    .split([',', '}'])
                    .next()
                    .unwrap()
                    .trim_matches('"')
                    .to_owned()
            };
            (field("name"), field("t_ns").parse().expect("t_ns"))
        })
        .collect()
}

/// Plugins spec 4.1 and 13.1: nothing plugin-related happens before the
/// first frame. Whenever a plugin mark appears (`plugin_index_loaded`,
/// `plugin_runtime_ready`, `plugin_activated`, or any later `plugin_*`
/// mark), it is after `first_frame_presented`, in the file and in time,
/// and the index is read before the runtime exists and before anything
/// activates.
fn check_plugin_marks(m: &[(String, u64)]) {
    let Some(ff) = m.iter().position(|(n, _)| n == "first_frame_presented") else {
        panic!("first_frame_presented missing");
    };
    let ff_t = m[ff].1;
    for (i, (n, t)) in m.iter().enumerate() {
        if n.starts_with("plugin_") {
            assert!(i > ff, "{n} written before first_frame_presented");
            assert!(
                *t >= ff_t,
                "{n} at {t} ns, before the first frame at {ff_t} ns"
            );
        }
    }
    let at = |name: &str| m.iter().position(|(n, _)| n == name);
    if let (Some(index), Some(rt)) = (at("plugin_index_loaded"), at("plugin_runtime_ready")) {
        assert!(index < rt, "the runtime started before the index was read");
    }
    if let Some(act) = at("plugin_activated") {
        assert!(at("plugin_runtime_ready").is_some_and(|rt| rt < act));
    }
}

#[test]
fn plugin_marks_are_checked() {
    let ok = |names: &[&str]| -> Vec<(String, u64)> {
        names
            .iter()
            .enumerate()
            .map(|(i, n)| ((*n).to_owned(), i as u64 * 10))
            .collect()
    };
    check_plugin_marks(&ok(&[
        "main",
        "first_frame_presented",
        "plugin_index_loaded",
        "plugin_runtime_ready",
        "plugin_activated",
    ]));
    check_plugin_marks(&ok(&["main", "first_frame_presented"]));
    let early = std::panic::catch_unwind(|| {
        check_plugin_marks(&ok(&[
            "main",
            "plugin_index_loaded",
            "first_frame_presented",
        ]))
    });
    assert!(early.is_err(), "a plugin mark before the first frame fails");
}

/// Every Linux mark of spec 12 before the trace ends, and their order.
fn check_trace(out: &Out) {
    assert!(
        out.status.is_some_and(|s| s.success()),
        "exit status {:?}",
        out.status
    );
    let m = marks(&out.trace);
    let at = |name: &str| -> u64 {
        m.iter()
            .find(|(n, _)| n == name)
            .map(|(_, t)| *t)
            .unwrap_or_else(|| panic!("mark {name} missing from the trace"))
    };
    for name in [
        "main",
        "config_loaded",
        "pty_spawned",
        "toolkit_init",
        "primary_font_ready",
        "window_realized",
        "first_frame_submitted",
        "first_frame_presented",
        "first_pty_output",
        "first_content_submitted",
        "first_content_presented",
    ] {
        at(name);
    }
    let before = |a: &str, b: &str| {
        assert!(at(a) <= at(b), "{a} ({}) after {b} ({})", at(a), at(b));
    };
    before("main", "config_loaded");
    before("config_loaded", "pty_spawned");
    before("pty_spawned", "toolkit_init");
    before("toolkit_init", "primary_font_ready");
    before("toolkit_init", "window_realized");
    before("window_realized", "first_frame_submitted");
    before("primary_font_ready", "first_frame_submitted");
    before("first_frame_submitted", "first_frame_presented");
    before("first_frame_submitted", "first_content_submitted");
    before("first_pty_output", "first_content_submitted");
    before("first_content_submitted", "first_content_presented");
    check_plugin_marks(&m);
    assert!(out.trace.contains(r#""kind":"summary""#), "summary line");
    let warnings: Vec<_> = out
        .output
        .lines()
        .filter(|l| {
            (l.contains("-WARNING **") || l.contains("-CRITICAL **")) && !l.starts_with("00:")
        })
        .collect();
    assert!(warnings.is_empty(), "toolkit warnings: {warnings:#?}");
}

const XVFB: &[&str] = &[XVFB_PRIVATE, "-s", "-screen 0 1280x800x24"];
/// The program runs without cage's `DISPLAY` (see the module documentation).
const CAGE: &[&str] = &["cage", "--", "env", "-u", "DISPLAY"];
const WAYLAND: &[(&str, &str)] = &[
    ("WLR_BACKENDS", "headless"),
    ("WLR_LIBINPUT_NO_DEVICES", "1"),
    ("GDK_BACKEND", "wayland"),
];

#[test]
fn first_content_trace_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth"]) {
        return;
    }
    let out = run(
        "x11",
        XVFB,
        &[("GDK_BACKEND", "x11")],
        &["sh", "-c", "echo ok"],
    );
    check_trace(&out);
}

#[test]
fn first_content_trace_under_headless_cage() {
    if skip_unless(&["cage"]) {
        return;
    }
    let out = run("wayland", CAGE, WAYLAND, &["sh", "-c", "echo ok"]);
    check_trace(&out);
    assert!(
        out.trace.contains(r#""source":"wp_presentation""#),
        "presentation feedback on Wayland"
    );
}

/// A program that cannot start: the window shows the error (that is the
/// first content), and the exit status says the run failed.
#[test]
fn spawn_failure_exits_with_failure_under_xvfb() {
    if skip_unless(&["Xvfb", "xauth"]) {
        return;
    }
    let out = run(
        "x11-fail",
        XVFB,
        &[("GDK_BACKEND", "x11")],
        &["/nonexistent/program"],
    );
    assert_eq!(out.status.and_then(|s| s.code()), Some(1));
    assert!(
        out.output.contains("/nonexistent/program"),
        "the error names the program; output: {:?}",
        out.output
    );
    assert!(
        marks(&out.trace)
            .iter()
            .any(|(n, _)| n == "first_content_presented"),
        "the error text was presented"
    );
}
