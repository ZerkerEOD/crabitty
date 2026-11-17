//! Single instance end to end with the real binaries (daily-driver spec
//! 10, 21): the launcher starts the GTK host, which serves the endpoint
//! after its first frame; a second launch through the launcher opens a
//! window in that first process, so one process id owns two windows.
//!
//! Isolation: a private Xvfb display (`scripts/xvfb-private.sh`), private `HOME`, XDG
//! directories and runtime directory, no session bus. Nothing reaches the
//! user's session. Skips (with a message) where Xvfb or xdotool is
//! missing or the binaries were not built (`just test` builds them).

#![cfg(target_os = "linux")]

use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// The private X server wrapper (`scripts/xvfb-private.sh`): the server
/// picks its own display with `-displayfd` and the command starts only once
/// it accepts connections. `xvfb-run -a` raced when several tests (or test
/// binaries) started servers at once: two runs chose one display number,
/// the loser's command ran on the winner's server and died with it.
const XVFB_PRIVATE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/xvfb-private.sh");

fn target_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.parent()?.to_path_buf())
}

fn have(tool: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(tool).is_file()))
}

/// Child role: waits (up to 60 s) for the instance at `$GUI_TEST_PROBE`
/// to answer a hello, then hangs up without a request (nothing opens).
/// The endpoint exists from before the toolkit starts but is served only
/// after the first frame (daily-driver spec 10.2), and a launch before
/// that waits only `HELLO_TIMEOUT` (500 ms) and then starts its own
/// process (10.4, as specified). So the test waits for this, not for the
/// socket file: under load the first frame came more than 500 ms after
/// the socket appeared and the second launch correctly went its own way.
#[test]
fn probe_helper() {
    use std::io::Write as _;
    let Some(path) = std::env::var_os("GUI_TEST_PROBE") else {
        return;
    };
    let start = std::time::Instant::now();
    let mut conn = std::os::unix::net::UnixStream::connect(&path).expect("connect");
    conn.set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .unwrap();
    hermitty_ipc::write_frame(
        &mut conn,
        &hermitty_ipc::ClientHello::current(hermitty_launch::APP_VERSION),
    )
    .expect("hello");
    let r = hermitty_ipc::read_frame::<hermitty_ipc::ServerHello>(&mut conn);
    let mut out = std::io::stdout();
    match r {
        Ok(_) => writeln!(out, "PROBE:accepted after {:?}", start.elapsed()),
        Err(e) => writeln!(out, "PROBE:no hello after {:?}: {e}", start.elapsed()),
    }
    .unwrap();
}

#[test]
fn second_launch_opens_a_window_in_the_first_process_under_xvfb() {
    for tool in ["Xvfb", "xauth", "xdotool", "sh", "sleep"] {
        if !have(tool) {
            eprintln!("SKIPPED: {tool} not installed");
            return;
        }
    }
    let Some(target) = target_dir() else { return };
    let launcher = target.join(hermitty_brand::BINARY_NAME);
    let gui = target.join(hermitty_brand::GUI_BINARY_NAME);
    // The display tools are here: a missing binary fails (libtest captures
    // standard error, so a skip in the gate would look like a pass).
    assert!(
        launcher.is_file() && gui.is_file(),
        "the display tools are installed but the binaries are not built \
         (`cargo build --workspace --bins`, as `just test` does)"
    );
    // `/tmp/gui-instance-<pid>/run/<dir>/instance-<16 hex>.sock` fits a
    // socket address (107 bytes) whatever `TMPDIR` is.
    let root = std::path::Path::new("/tmp").join(format!("gui-instance-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for d in ["run", "home", "config", "cache", "data", "state"] {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(root.join(d))
            .expect("private directory");
    }
    // The second window runs a program that stays, so it is still open
    // when the windows are counted.
    let script = r#"set -u
"$BIN" -e sh -c 'sleep 60' & first=$!
sock=
i=0; while [ -z "$sock" ] && [ $i -lt 600 ]; do sock=$(ls "$XDG_RUNTIME_DIR"/*/instance-*.sock 2>/dev/null | head -n 1); [ -n "$sock" ] || sleep 0.05; i=$((i+1)); done
GUI_TEST_PROBE=$sock "$PROBE" --exact probe_helper --nocapture --test-threads=1 2>&1 | grep 'PROBE:'
"$BIN" -e sh -c 'sleep 60'; echo "second=$?"
i=0; while [ "$(xdotool search --onlyvisible --pid $first 2>/dev/null | wc -l)" -lt 2 ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done
echo "windows=$(xdotool search --onlyvisible --pid $first 2>/dev/null | wc -l)"
kill $first; wait $first 2>/dev/null; true"#;
    let mut cmd = Command::new(XVFB_PRIVATE);
    for k in [
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "SWAYSOCK",
        "GSK_RENDERER",
        "GDK_DISABLE",
        "GDK_DEBUG",
        "XDG_SESSION_TYPE",
    ] {
        cmd.env_remove(k);
    }
    let out = cmd
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/session-bus",
        )
        .env("GTK_A11Y", "test")
        .env("GDK_BACKEND", "x11")
        .env("BIN", &launcher)
        .env("GUI", &gui)
        .env("PROBE", std::env::current_exe().expect("this test binary"))
        .args(["-s", "-screen 0 1280x800x24", "sh", "-c", script])
        .stdin(Stdio::null())
        .output()
        .expect("xvfb-private");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&root);
    eprintln!("{text}");
    assert!(
        text.contains("second=0"),
        "the instance answered Done: {text}"
    );
    assert!(
        text.contains("windows=2"),
        "the first process owns both windows: {text}"
    );
    let warnings: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("-WARNING **") || l.contains("-CRITICAL **"))
        .collect();
    assert!(warnings.is_empty(), "toolkit warnings: {warnings:#?}");
}
