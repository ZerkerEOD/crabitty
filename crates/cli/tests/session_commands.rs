//! The launcher's session commands end to end (remote-sessions spec 8):
//! the real launcher binary, copied into a private directory next to fake
//! session and GUI executables (shell scripts that record their argument
//! vector), so the tests see exactly what the launcher `exec`s, which exit
//! status comes back, and what reaches a single instance served in this
//! process. Every process runs with a cleared environment and a private
//! `XDG_RUNTIME_DIR`; nothing reaches the user's session, daemon or GUI.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use crabitty_ipc::{Listener, OpenSessionWindow, Response, ServeOptions};

const FAKE_DISPLAY: &str = "wayland-session-test";

/// Held while a test writes an executable and while one spawns a process:
/// a child forked by another thread while a file is open for writing keeps
/// that descriptor until its `exec`, and executing the file then fails
/// with "text file busy" (ETXTBSY).
static EXEC_FILES: Mutex<()> = Mutex::new(());

fn exec_files() -> std::sync::MutexGuard<'static, ()> {
    EXEC_FILES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn launcher() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary");
    exe.parent()
        .and_then(Path::parent)
        .expect("target dir")
        .join(crabitty_brand::BINARY_NAME)
}

/// A private root (0700) under `/tmp` (socket paths hold 107 bytes) with
/// `bin/` (a copy of the launcher and the fakes), `run/`, `home/`.
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let root = Path::new("/tmp").join(format!(
            "launch-s-{}-{}-{name}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["", "bin", "run", "home", "config", "cache"] {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(root.join(d))
                .unwrap();
        }
        // A copy, not a link: the launcher finds its neighbours through
        // `current_exe`, which resolves links.
        let _files = exec_files();
        std::fs::copy(
            launcher(),
            root.join("bin").join(crabitty_brand::BINARY_NAME),
        )
        .expect("copy the launcher (build it first)");
        Self { root }
    }

    fn bin(&self) -> PathBuf {
        self.root.join("bin")
    }

    /// A fake executable `name` in `bin/` that writes its arguments, one
    /// per line, to `<root>/<name>.args` and exits with `status`.
    fn fake(&self, name: &str, status: u8) {
        let out = self.root.join(format!("{name}.args"));
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit {status}\n",
            out.display()
        );
        let path = self.bin().join(name);
        let _files = exec_files();
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// The arguments a fake received, or `None` if it never ran.
    fn args_of(&self, name: &str) -> Option<Vec<String>> {
        let text = std::fs::read_to_string(self.root.join(format!("{name}.args"))).ok()?;
        Some(text.lines().map(str::to_owned).collect())
    }

    fn endpoint(&self) -> PathBuf {
        let rt = self.root.join("run").into_os_string();
        crabitty_ipc::endpoint_from(&move |k| match k {
            "XDG_RUNTIME_DIR" => Some(rt.clone()),
            "WAYLAND_DISPLAY" => Some(FAKE_DISPLAY.into()),
            _ => None,
        })
        .unwrap()
    }

    /// Runs the copied launcher with `args`, a private environment and
    /// standard input from `/dev/null` (no terminal).
    fn run(&self, args: &[&str]) -> Output {
        let files = exec_files();
        let child = Command::new(self.bin().join(crabitty_brand::BINARY_NAME))
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.root.join("home"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("WAYLAND_DISPLAY", FAKE_DISPLAY)
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/nonexistent/session-bus",
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run the launcher");
        drop(files);
        child.wait_with_output().expect("launcher output")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn session() -> &'static str {
    crabitty_brand::SESSION_BINARY_NAME
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn control_commands_exec_the_session_executable_with_canonical_words() {
    let sb = Sandbox::new("ctl");
    for (args, expected) in [
        (
            &["list-sessions", "--json"][..],
            &["ctl", "ls", "--json"][..],
        ),
        (
            &["kill-session", "-t", "w", "-y"],
            &["ctl", "kill", "-t", "w", "-y"],
        ),
        (&["new", "-d", "-s", "x"], &["ctl", "new", "-d", "-s", "x"]),
        (
            &["promote", "-t", "w", "--name", "n", "--close"],
            &["ctl", "promote", "-t", "w", "--name", "n", "--close"],
        ),
        (&["promote"], &["ctl", "promote"]),
        (&["sessiond", "--stdio"], &["stdio"]),
        (&["sessiond", "--status"], &["ctl", "sessiond", "--status"]),
        (
            &["tmux", "adopt", "-t", "w"],
            &["ctl", "tmux", "adopt", "-t", "w"],
        ),
        (&["relay", "status"], &["ctl", "relay", "status"]),
        (
            &["hook", "agents", "--x"],
            &["ctl", "hook", "agents", "--x"],
        ),
    ] {
        sb.fake(session(), 0);
        let out = sb.run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        assert_eq!(sb.args_of(session()).unwrap(), expected, "{args:?}");
    }
}

#[test]
fn phase6_commands_exec_ctl_with_their_words_unchanged() {
    let sb = Sandbox::new("p6");
    for args in [
        &["pair", "--role", "ro"][..],
        &["pair", "accept", "--address", "10.0.0.1:4433"],
        &["devices", "rotate-daemon-key", "--switch", "--force"],
        &["service", "set", "relay", "-H", "box"],
        &["sync", "recovery"],
        &["remote", "add", "box"],
        &["notify", "push", "-H", "box", "--remove"],
    ] {
        sb.fake(session(), 3);
        let out = sb.run(args);
        // The session executable's status is the launcher's.
        assert_eq!(
            out.status.code(),
            Some(3),
            "{args:?}: {}",
            text(&out.stderr)
        );
        let mut expected = vec!["ctl".to_string()];
        expected.extend(args.iter().map(|a| (*a).to_string()));
        assert_eq!(sb.args_of(session()).unwrap(), expected, "{args:?}");
    }
}

#[test]
fn the_session_executables_exit_status_is_the_launchers() {
    let sb = Sandbox::new("status");
    // Spec 8.4: 3 no such session, 4 not running, 5 version, 6 transport.
    for code in [1u8, 3, 4, 5, 6] {
        sb.fake(session(), code);
        let out = sb.run(&["ls"]);
        assert_eq!(out.status.code(), Some(i32::from(code)));
    }
}

#[test]
fn usage_errors_exit_2_without_running_anything() {
    let sb = Sandbox::new("usage");
    sb.fake(session(), 0);
    for args in [
        &["kill"][..],
        &["attach", "-t", "a;b"],
        &["new", "-s", "bad name"],
        &["ls", "--bogus"],
        &["resize-policy", "-t", "w", "huge"],
        &["relay", "watch"],
    ] {
        let out = sb.run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(
            text(&out.stderr).contains("session commands"),
            "{}",
            text(&out.stderr)
        );
        assert_eq!(
            sb.args_of(session()),
            None,
            "{args:?} ran the session executable"
        );
    }
}

/// `<command> --help` (or `-h`): the command's usage on standard output,
/// exit 0, nothing run; the detailed usage of the Phase 6 commands,
/// `notify push` and `relay` is the session executable's
/// (`ctl <command> --help`); `notify --help` is the launcher's short lines
/// of every `notify` command.
#[test]
fn a_command_with_help_prints_its_usage() {
    let sb = Sandbox::new("help");
    let b = crabitty_brand::BINARY_NAME;
    for (args, want) in [
        (&["ls", "--help"][..], format!("usage: {b} ls")),
        (&["kill", "-h"], format!("usage: {b} kill -t TARGET")),
        (
            &["attach-session", "-t", "w", "--help"],
            format!("usage: {b} attach"),
        ),
        (&["hook-env", "-h"], "hook-env".to_owned()),
        (&["notify", "--help"], format!("{b} notify push")),
        (&["notify", "test", "-h"], format!("{b} notify test")),
        (&["+terminfo", "--help"], format!("{b} +terminfo")),
        (&["+import-theme", "-h"], format!("{b} +import-theme")),
    ] {
        sb.fake(session(), 0);
        let out = sb.run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        assert!(
            text(&out.stdout).contains(&want),
            "{args:?}: {}",
            text(&out.stdout)
        );
        assert!(!text(&out.stdout).contains("unknown"), "{args:?}");
        assert_eq!(
            sb.args_of(session()),
            None,
            "{args:?} ran the session executable"
        );
    }
    for args in [
        &["devices", "--help"][..],
        &["relay", "--help"],
        &["relay", "enroll", "-h"],
        &["notify", "push", "--help"],
    ] {
        sb.fake(session(), 0);
        let out = sb.run(args);
        assert!(out.status.success(), "{args:?}");
        let mut want = vec!["ctl"];
        want.extend_from_slice(args);
        assert_eq!(
            sb.args_of(session()).unwrap(),
            want,
            "{args:?}: the session executable answers it"
        );
    }
}

#[test]
fn the_in_terminal_client_needs_a_terminal() {
    let sb = Sandbox::new("tty");
    sb.fake(session(), 0);
    for args in [
        &["attach"][..],
        &["a", "-t", "w"],
        &["new"],
        &["tmux", "attach"],
    ] {
        let out = sb.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(
            text(&out.stderr).contains("terminal"),
            "{}",
            text(&out.stderr)
        );
        assert_eq!(sb.args_of(session()), None, "{args:?}");
    }
    // -d needs none.
    let out = sb.run(&["new", "-d"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
}

#[test]
fn without_the_session_executable() {
    let sb = Sandbox::new("missing");
    let out = sb.run(&["ls"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains(session()));
    // A hook fails open and silent (spec 16.3).
    let out = sb.run(&["hook", "agents", "pre-tool"]);
    assert!(out.status.success());
    assert!(out.stdout.is_empty() && out.stderr.is_empty());
}

#[test]
fn a_window_command_without_an_instance_starts_the_gui_with_the_request() {
    let sb = Sandbox::new("gui");
    sb.fake(crabitty_brand::GUI_BINARY_NAME, 0);
    sb.fake(session(), 0);
    let out = sb.run(&["attach", "-t", "work", "-H", "box", "-r", "--window"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        sb.args_of(crabitty_brand::GUI_BINARY_NAME).unwrap(),
        [
            "--session",
            "--session-host",
            "box",
            "--session-name",
            "work",
            "--session-read-only"
        ]
    );
    let out = sb.run(&[
        "new",
        "--window",
        "-s",
        "n",
        "--profile",
        "fish",
        "--",
        "htop",
    ]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        sb.args_of(crabitty_brand::GUI_BINARY_NAME).unwrap(),
        [
            "--session",
            "--session-name",
            "n",
            "--session-new",
            "--profile",
            "fish",
            "-e",
            "htop"
        ]
    );
    assert_eq!(
        sb.args_of(session()),
        None,
        "no session executable for --window"
    );
}

/// An instance served in this process; its UI thread answers every
/// session request with `answer` and records it.
fn serve(
    endpoint: &Path,
    options: ServeOptions,
    answer: Response,
) -> (
    Arc<Mutex<Option<crabitty_ipc::Server>>>,
    mpsc::Receiver<OpenSessionWindow>,
) {
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let wake_tx = Mutex::new(wake_tx);
    let server = Listener::bind_at(endpoint)
        .expect("bind")
        .serve_with(crabitty_launch::APP_VERSION, options, move || {
            let _ = wake_tx.lock().unwrap().send(());
        })
        .expect("serve");
    let server = Arc::new(Mutex::new(Some(server)));
    let (seen_tx, seen_rx) = mpsc::channel();
    let s2 = Arc::clone(&server);
    std::thread::spawn(move || {
        while wake_rx.recv().is_ok() {
            let guard = s2.lock().unwrap();
            let Some(server) = guard.as_ref() else { break };
            while let Some(i) = server.try_next_session() {
                let _ = seen_tx.send(i.request.clone());
                i.reply(answer.clone());
            }
        }
    });
    (server, seen_rx)
}

#[test]
fn a_window_command_goes_to_the_running_instance_as_open_session() {
    let sb = Sandbox::new("inst");
    sb.fake(crabitty_brand::GUI_BINARY_NAME, 0);
    let (server, seen) = serve(
        &sb.endpoint(),
        ServeOptions {
            sessions: true,
            ..ServeOptions::default()
        },
        Response::Done,
    );
    let out = sb.run(&[
        "new", "--window", "-s", "n", "-c", "sub", "--", "htop", "-d",
    ]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let w = seen
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert!(w.new);
    assert_eq!(w.session.as_deref(), Some("n"));
    assert_eq!(w.command, ["htop", "-d"]);
    // A local daemon's directory is made absolute against the launcher's.
    let cwd = w.working_directory.unwrap();
    assert!(cwd.is_absolute() && cwd.ends_with("sub"), "{cwd:?}");
    let out = sb.run(&["tmux", "attach", "-t", "main", "--window"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let w = seen
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert!(w.tmux && w.session.as_deref() == Some("main"));
    assert_eq!(
        sb.args_of(crabitty_brand::GUI_BINARY_NAME),
        None,
        "no GUI started"
    );
    if let Some(s) = server.lock().unwrap().take() {
        s.shutdown();
    }
}

#[test]
fn an_instance_without_session_windows_is_reported() {
    let sb = Sandbox::new("nosess");
    sb.fake(crabitty_brand::GUI_BINARY_NAME, 0);
    let (server, _seen) = serve(&sb.endpoint(), ServeOptions::default(), Response::Done);
    let out = sb.run(&["attach", "--window"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("session windows"),
        "{}",
        text(&out.stderr)
    );
    if let Some(s) = server.lock().unwrap().take() {
        s.shutdown();
    }
}
