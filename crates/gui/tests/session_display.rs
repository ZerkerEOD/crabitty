//! The GUI executable opens a session window on a private display
//! against a `TestDaemon` (`docs/specs/remote-sessions.md` 10, 23.3;
//! WP-GUIB): X11 through `scripts/xvfb-private.sh`, Wayland through a
//! headless `cage`. The test daemon runs in this process; the GUI reaches
//! it through `<ENV_PREFIX>_SESSIOND_SOCKET`. Checked from the daemon's
//! side: the GUI attaches, creates the session, reports its window's area
//! (the pane is sized to it), and when the GUI process dies the session
//! lives on with no client. Never the user's display, bus, runtime
//! directory or daemon; skipped with a message where the display tools
//! are missing.

#![cfg(target_os = "linux")]

use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hermitty_config::Config;
use hermitty_core::session::SessionConnector;
use hermitty_gui::Connector;
use hermitty_sessiond::testing::TestDaemon;

const XVFB_PRIVATE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/xvfb-private.sh");

/// One display at a time in this binary (each run is a whole GTK process
/// on llvmpipe).
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

const LIMIT: Duration = Duration::from_secs(120);

/// The GUI executable cargo built for this package's tests (next to the
/// test binary's `deps` directory).
fn gui_binary() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary");
    let dir = exe.parent().and_then(Path::parent).expect("target dir");
    dir.join(format!(
        "{}{}",
        hermitty_brand::GUI_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ))
}

fn have(tool: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| Path::new(&d).join(tool).is_file()))
}

fn scratch(name: &str) -> PathBuf {
    let d = Path::new("/tmp").join(format!("gui-session-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&d)
        .expect("scratch dir");
    d
}

/// What runs inside the display: the GUI for a new session `$2` (it
/// becomes the single instance), then, once the test creates `$3`, a
/// second launch for session `$2-ipc`, which hands it to the first
/// process as an `OpenSession` (IPC version 2, spec 8.3) and exits; its
/// status goes to `$4`.
const SCRIPT: &str = "\"$1\" --session --session-name \"$2\" --session-new & first=$!; \
while [ ! -e \"$3\" ]; do sleep 0.1; done; \
\"$1\" --session --session-name \"$2-ipc\" --session-new; echo $? > \"$4\"; wait $first";

/// Starts `wrapper... sh -c SCRIPT` for a new session `name` on `td`.
fn start_gui(
    td: &TestDaemon,
    dir: &Path,
    wrapper: &[&str],
    env: &[(&str, &str)],
    name: &str,
) -> Child {
    let ready = dir.join("ready");
    let status = dir.join("second.status");
    let args = [
        name,
        ready.to_str().expect("UTF-8 path"),
        status.to_str().expect("UTF-8 path"),
    ];
    start_script(td, dir, wrapper, env, SCRIPT, &args)
}

/// Starts `wrapper... sh -c script sh <GUI binary> args...` on `td`, in
/// the private environment the module docs describe.
fn start_script(
    td: &TestDaemon,
    dir: &Path,
    wrapper: &[&str],
    env: &[(&str, &str)],
    script: &str,
    args: &[&str],
) -> Child {
    let mut cmd = Command::new(wrapper[0]);
    cmd.process_group(0)
        .args(&wrapper[1..])
        .args([
            "sh",
            "-c",
            script,
            "sh",
            gui_binary().as_os_str().to_str().expect("UTF-8 path"),
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for k in [
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "DISPLAY",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "SWAYSOCK",
        "XAUTHORITY",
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
    cmd.env(
        "DBUS_SESSION_BUS_ADDRESS",
        "unix:path=/nonexistent/session-bus",
    )
    .env("GTK_A11Y", "test")
    .env(hermitty_session_transport::Endpoint::env_var(), &td.socket);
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
    let runtime = dir.join("run");
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&runtime);
    if wrapper[0] == "cage" {
        cmd.env("SMOKE_RUNTIME", &runtime);
    } else {
        cmd.env("XDG_RUNTIME_DIR", &runtime);
    }
    for (k, v) in hermitty_shell_gtk::smoke_gtk_env(false) {
        cmd.env(k, v);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.spawn().expect("the GUI starts")
}

/// Ends the wrapper's process group (display server and GUI).
fn stop(child: &mut Child) {
    let _ = Command::new("kill")
        .args(["-TERM", "--", &format!("-{}", child.id())])
        .status();
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", child.id())])
        .status();
    let _ = child.wait();
}

/// Waits (at most [`LIMIT`]) until the instance under runtime directory
/// `runtime` confirms an `Activate` request (it only raises the window it
/// has): its endpoint is served and its UI thread answers.
fn wait_for_instance(runtime: &Path) -> Result<(), String> {
    let dir = runtime.join(hermitty_brand::DIR_NAME);
    let request = hermitty_ipc::Request::Activate {
        activation_token: None,
    };
    let deadline = Instant::now() + LIMIT;
    let mut last = String::from("no endpoint");
    while Instant::now() < deadline {
        let endpoint = std::fs::read_dir(&dir).ok().and_then(|d| {
            d.flatten().map(|e| e.path()).find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("instance-") && n.ends_with(".sock"))
            })
        });
        if let Some(endpoint) = endpoint {
            match hermitty_ipc::connect_at(&endpoint, &request, hermitty_launch::APP_VERSION) {
                Ok(hermitty_ipc::Response::Done) => return Ok(()),
                r => last = format!("{r:?}"),
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!(
        "the instance never confirmed a request (last: {last})"
    ))
}

fn scenario(kind: &str, wrapper: &[&str], env: &[(&str, &str)]) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let td = TestDaemon::scripted().expect("test daemon");
    let dir = scratch(kind);
    let name = format!("gui-{kind}");
    let mut child = start_gui(&td, &dir, wrapper, env, &name);
    let c = Connector::new(&Config::default()).with_endpoint(td.endpoint());
    let session = |c: &Connector| {
        c.list(None)
            .ok()
            .and_then(|l| l.into_iter().find(|s| s.name == name))
    };
    // The GUI attaches and creates the session; its window's area sizes
    // the only pane (spec 5.4 `smallest`: the one client decides).
    let deadline = Instant::now() + LIMIT;
    let mut sized = None;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            let _ = std::fs::remove_dir_all(&dir);
            panic!("{kind}: the GUI exited early: {status}");
        }
        let attached = session(&c).is_some_and(|s| s.clients == 1);
        let p = td.scripts().started().first().copied();
        if attached && let Some(p) = p {
            let sizes = td.scripts().sizes(p);
            // A resize after the spawn: the window's own area, smaller
            // than the default grid because a session window always shows
            // its strip.
            if let Some(s) = sizes.last() {
                sized = Some(*s);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let Some((cols, rows)) = sized else {
        stop(&mut child);
        let _ = std::fs::remove_dir_all(&dir);
        panic!("{kind}: no attached, sized session: {:?}", session(&c));
    };
    assert!(cols >= 20 && rows >= 5, "{kind}: window area {cols}x{rows}");
    let p = td.scripts().started()[0];
    td.scripts().output(p, b"from the daemon\r\n");
    // The instance serves its endpoint only after its first frame, and
    // starts its per-process services on the UI thread right then
    // (daily-driver spec 10.2, 19.1); the attach and the window's size
    // come earlier. A second launch in that stretch gets `Failed` after
    // the instance's 100 ms (10.4, as specified). So the second launch
    // starts once the instance has confirmed a request of its own.
    if let Err(e) = wait_for_instance(&dir.join("run")) {
        stop(&mut child);
        let _ = std::fs::remove_dir_all(&dir);
        panic!("{kind}: {e}");
    }
    // A second launch's `OpenSession` opens a session window in the first
    // process (replied within the instance's 100 ms; the window attaches
    // on its own thread).
    std::fs::write(dir.join("ready"), b"").expect("ready file");
    let ipc = format!("{name}-ipc");
    let deadline = Instant::now() + LIMIT;
    loop {
        let status = std::fs::read_to_string(dir.join("second.status")).unwrap_or_default();
        let opened = c
            .list(None)
            .ok()
            .and_then(|l| l.into_iter().find(|s| s.name == ipc))
            .is_some_and(|s| s.clients == 1);
        if opened && !status.trim().is_empty() {
            let err = std::fs::read_to_string(dir.join("second.status.err")).unwrap_or_default();
            assert_eq!(
                status.trim(),
                "0",
                "{kind}: the second launch's status (its standard error: {err:?})"
            );
            break;
        }
        if Instant::now() >= deadline {
            stop(&mut child);
            let _ = std::fs::remove_dir_all(&dir);
            panic!("{kind}: no session window from IPC (second launch: {status:?})");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // The GUI process ends (a crash, a kill): the session lives on.
    stop(&mut child);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = session(&c).expect("the session lives on");
        if s.clients == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "{kind}: the client never left");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!td.scripts().terminated(p), "{kind}: the pane ended");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_session_window_on_a_private_x_server() {
    if !have("Xvfb") || !have("xauth") {
        eprintln!("SKIPPED: Xvfb or xauth not installed; the X11 session window test needs them");
        return;
    }
    scenario(
        "x11",
        &[XVFB_PRIVATE, "-s", "-screen 0 1280x800x24"],
        &[("GDK_BACKEND", "x11")],
    );
}

#[test]
fn a_session_window_under_headless_cage() {
    if !have("cage") {
        eprintln!("SKIPPED: cage not installed; the Wayland session window test needs it");
        return;
    }
    scenario(
        "wayland",
        &[
            "cage",
            "--",
            "sh",
            "-c",
            "export WAYLAND_DISPLAY=\"$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY\" XDG_RUNTIME_DIR=\"$SMOKE_RUNTIME\"; unset DISPLAY; exec \"$@\"",
            "sh",
        ],
        &[
            ("WLR_BACKENDS", "headless"),
            ("WLR_LIBINPUT_NO_DEVICES", "1"),
            ("GDK_BACKEND", "wayland"),
        ],
    );
}

/// What runs inside the private X server for the palette test: the GUI as
/// a plain local window whose shell sets the title `$2`; once the window
/// exists (`xdotool`, XTEST: the real GTK input path), Ctrl+Shift+P opens
/// the command palette, "Sessions: Attach" runs the entry, and in the
/// picker "work" and Return attach that session in a new window. Progress
/// goes to `$3` (the test reads it when something fails).
const PALETTE_SCRIPT: &str = "\"$1\" -e sh -c 'printf \"\\033]2;%s\\007\" \"$0\"; exec sleep 600' \"$2\" & gui=$!; \
w=; i=0; while [ -z \"$w\" ] && [ $i -lt 600 ]; do \
  w=$(xdotool search --name \"$2\" 2>/dev/null | head -n 1); i=$((i+1)); sleep 0.1; done; \
[ -n \"$w\" ] || { echo 'no window' >> \"$3\"; kill $gui; exit 1; }; \
echo \"window $w\" >> \"$3\"; sleep 3; \
xdotool windowfocus --sync \"$w\"; sleep 0.5; \
xdotool key ctrl+shift+p; sleep 1; \
xdotool type --delay 40 'Sessions: Attach'; sleep 0.5; xdotool key Return; \
echo 'palette entry run' >> \"$3\"; sleep 3; \
xdotool type --delay 40 work; sleep 0.5; xdotool key Return; \
echo 'picked' >> \"$3\"; wait $gui";

/// Remote-sessions spec 10.1 through the real executable: the palette's
/// "Sessions: Attach…" entry lists the daemon's sessions and a pick
/// attaches one in a session window (checked from the daemon's side: the
/// session gains its client). X11 only: headless cage has no input
/// devices to type with.
#[test]
fn the_palette_attaches_a_session_on_a_private_x_server() {
    if !have("Xvfb") || !have("xauth") || !have("xdotool") {
        eprintln!(
            "SKIPPED: Xvfb, xauth or xdotool not installed; the palette attach test needs them"
        );
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let td = TestDaemon::scripted().expect("test daemon");
    // A detached session to attach.
    {
        let conn = td.connect();
        conn.send(hermitty_session_proto::msg::ControlMsg::NewSession {
            name: Some("work".into()),
            launch: hermitty_session_proto::intent::Launch::default(),
            size: None,
            attach: None,
        });
        conn.expect("the session is created", |m| {
            matches!(m, hermitty_session_proto::msg::ControlMsg::Created { .. })
        });
    }
    let dir = scratch("palette");
    let title = format!("palette-{}", std::process::id());
    let progress = dir.join("progress");
    let mut child = start_script(
        &td,
        &dir,
        &[XVFB_PRIVATE, "-s", "-screen 0 1280x800x24"],
        &[("GDK_BACKEND", "x11")],
        PALETTE_SCRIPT,
        &[&title, progress.to_str().expect("UTF-8 path")],
    );
    let c = Connector::new(&Config::default()).with_endpoint(td.endpoint());
    let clients = |c: &Connector| {
        c.list(None)
            .ok()
            .and_then(|l| l.into_iter().find(|s| s.name == "work"))
            .map(|s| s.clients)
    };
    let deadline = Instant::now() + LIMIT;
    let attached = loop {
        if clients(&c) == Some(1) {
            break true;
        }
        if Instant::now() >= deadline || matches!(child.try_wait(), Ok(Some(_))) {
            break false;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let log = std::fs::read_to_string(&progress).unwrap_or_default();
    stop(&mut child);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        attached,
        "the palette did not attach the session (clients {:?}); progress:\n{log}",
        clients(&c)
    );
    assert!(log.contains("palette entry run"), "{log}");
}
