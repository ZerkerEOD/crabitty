//! The executable end to end (renderer spec sections 12, 13.5 and 16.1
//! item 10): `<binary> --exit-after first-content --startup-trace=FILE -e
//! sh -c 'echo ok'` exits 0 and writes a trace with every mark of section
//! 12, in order, under an isolated X11 server (`xvfb-run`) and an isolated
//! headless Wayland compositor (`cage`). Nothing opens on the user's
//! session: `WAYLAND_DISPLAY`, `DISPLAY` and the compositor variables are
//! removed. Skips, with a message, where the tools are missing.

#![cfg(target_os = "linux")]

use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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

/// The binary Cargo built next to this test's `deps` directory.
fn binary() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary");
    let dir = exe.parent().and_then(Path::parent).expect("target dir");
    dir.join(hermitty_brand::BINARY_NAME)
}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Out {
    status: Option<std::process::ExitStatus>,
    trace: String,
    stderr: String,
}

fn run(name: &str, wrapper: &[&str], env: &[(&str, &str)], command: &[&str]) -> Out {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("cli-startup-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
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
        .stdout(Stdio::null())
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
    ] {
        cmd.env_remove(k);
    }
    for (k, sub) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_CACHE_HOME", "cache"),
    ] {
        let d = dir.join(sub);
        let _ = std::fs::create_dir_all(&d);
        cmd.env(k, d);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn");
    let mut err = child.stderr.take().expect("stderr");
    let e = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut err, &mut s);
        s
    });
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
    let out = Out {
        status,
        trace: std::fs::read_to_string(&trace).unwrap_or_default(),
        stderr: e.join().unwrap_or_default(),
    };
    eprintln!(
        "--- {name}: {status:?}\n--- trace\n{}\n--- stderr\n{}",
        out.trace, out.stderr
    );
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
    assert!(out.trace.contains(r#""kind":"summary""#), "summary line");
    let warnings: Vec<_> = out
        .stderr
        .lines()
        .filter(|l| {
            (l.contains("-WARNING **") || l.contains("-CRITICAL **")) && !l.starts_with("00:")
        })
        .collect();
    assert!(warnings.is_empty(), "toolkit warnings: {warnings:#?}");
}

const XVFB: &[&str] = &["xvfb-run", "-a", "-s", "-screen 0 1280x800x24"];
const CAGE: &[&str] = &["cage", "--"];
const WAYLAND: &[(&str, &str)] = &[
    ("WLR_BACKENDS", "headless"),
    ("WLR_LIBINPUT_NO_DEVICES", "1"),
    ("GDK_BACKEND", "wayland"),
];

#[test]
fn first_content_trace_under_xvfb() {
    if skip_unless(&["xvfb-run", "Xvfb"]) {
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
    if skip_unless(&["xvfb-run", "Xvfb"]) {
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
        out.stderr.contains("/nonexistent/program"),
        "{}",
        out.stderr
    );
    assert!(
        marks(&out.trace)
            .iter()
            .any(|(n, _)| n == "first_content_presented"),
        "the error text was presented"
    );
}
