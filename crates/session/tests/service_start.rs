//! How the session daemon starts, through the real session
//! executable in a private root (a socket of its own, so never a systemd
//! unit: the detached start):
//!
//! - a detached service keeps its standard streams until it has bound its
//!   socket, so a bind error reaches whoever started it, and lets go of
//!   them right after the bind;
//! - the service removes the toolkit variables a window sets for itself
//!   from its environment, so a pane never inherits them;
//! - the commands that only look at sessions never start it;
//! - `sessiond --start` starts it once and says how;
//! - without a runtime folder (no `XDG_RUNTIME_DIR`, the usual case on
//!   macOS) the socket goes under the state folder, which does not exist
//!   before the first start: the commands say the service is not running,
//!   and a command that starts it makes the folder and succeeds quietly.
//!
//! The systemd paths cannot run here (no user manager in the test
//! container); their commands are checked in the transport's unit tests.
//! On macOS one test starts the service through launchd, as a job of its
//! own whose label is made from this root's socket (never the installed
//! agent's label), and unloads it at the end.

#![cfg(unix)]

#[macro_use]
mod support;

use std::io::Read as _;
use std::process::Stdio;

use support::{Root, quote};

#[test]
fn a_detached_service_shows_a_bind_error_and_quiets_its_streams_only_after_its_bind() {
    needs_tools!();
    let root = Root::new("");
    let mut first = root
        .command(&["daemon", "--detach"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the service");
    let mut err = first.stderr.take().expect("its standard error");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut said = String::new();
        let r = err.read_to_string(&mut said).map(|_| said);
        let _ = tx.send(r.map_err(|e| e.to_string()));
    });
    // End of file while it runs: it let go of the pipe once bound.
    let said = rx
        .recv_timeout(support::WAIT)
        .expect("the service lets go of its standard error");
    assert!(said.is_ok(), "{said:?}");
    assert!(
        first.try_wait().expect("wait").is_none(),
        "the service runs: {said:?}"
    );
    root.wait_until("the service answers", || root.ctl(&["ls"]).code == 0);

    // A second one cannot bind and says so on the standard error it was
    // given (before, it had already pointed it at /dev/null).
    let second = root
        .command(&["daemon", "--detach"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("a second service");
    let said = String::from_utf8_lossy(&second.stderr);
    assert_eq!(second.status.code(), Some(1), "{said}");
    assert!(said.contains("already running"), "{said}");

    let stop = root.ctl(&["kill-server", "-y"]);
    assert_eq!(stop.code, 0, "{stop}");
    let _ = first.wait();
}

/// `kill-server` returns when the service's process has ended, not when
/// the service has answered: the process is a child of this test, so its
/// end shows without waiting (`try_wait`), right after the command.
///
/// Broken, this shows the command returning while the service still ends
/// its sessions and holds its socket: a script that stops the service and
/// starts it again then meets "already running", and an installer finds
/// its programs in use.
#[test]
fn kill_server_returns_when_the_services_process_has_ended() {
    needs_tools!();
    let root = Root::new("");
    for round in 0..2 {
        let mut service = root
            .command(&["daemon", "--foreground"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the service");
        root.wait_until("the service answers", || root.ctl(&["ls"]).code == 0);
        assert!(
            service.try_wait().expect("wait").is_none(),
            "round {round}: the service runs (a start right after a stop found nothing in its way)"
        );
        // Sessions to end on the way out.
        for name in ["one", "two"] {
            let made = root.ctl(&["new", "-d", "-s", name]);
            assert_eq!(made.code, 0, "{made}");
        }
        let stop = root.ctl(&["kill-server", "-y"]);
        assert_eq!(stop.code, 0, "{stop}");
        assert!(
            service.try_wait().expect("wait").is_some(),
            "round {round}: kill-server returned while the service's process still ran"
        );
    }
}

#[test]
fn the_service_removes_the_toolkit_variables_a_window_sets_for_itself() {
    needs_tools!();
    let root = Root::new("");
    let mut service = root
        .command(&["daemon", "--detach"])
        .env("GSK_RENDERER", "gl")
        .env("GSK_DEBUG", "renderer")
        .env("GDK_DISABLE", "vulkan")
        .env("GDK_DEBUG", "vulkan-disable")
        .env("KEEP_THIS_ONE", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the service");
    root.wait_until("the service answers", || root.ctl(&["ls"]).code == 0);
    let file = root.dir.join("pane-env");
    let script = format!(
        "env > {t}; mv {t} {f}; exec sleep 60",
        t = quote(&format!("{}.t", file.display())),
        f = quote(&file.display().to_string()),
    );
    let made = root.ctl(&["new", "-d", "-s", "env", "--", "/bin/sh", "-c", &script]);
    assert_eq!(made.code, 0, "{made}");
    root.wait_until("the pane wrote its environment", || file.exists());
    let env = std::fs::read_to_string(&file).expect("the pane's environment");
    assert!(
        env.lines().any(|l| l == "KEEP_THIS_ONE=1"),
        "other variables pass: {env}"
    );
    for l in env.lines() {
        assert!(
            !(l.starts_with("GSK_")
                || l.starts_with("GDK_DISABLE=")
                || l.starts_with("GDK_DEBUG=")),
            "{l}"
        );
    }
    let stop = root.ctl(&["kill-server", "-y"]);
    assert_eq!(stop.code, 0, "{stop}");
    let _ = service.wait();
}

#[test]
fn the_commands_that_only_look_never_start_the_service() {
    needs_tools!();
    let root = Root::new("");
    for args in [
        &["ls"][..],
        &["ls", "--json"],
        &["send", "-t", "work", "hello"],
        &["capture", "-t", "work"],
        &["capture", "-t", "work", "--json"],
        &["wait", "-t", "work", "--exit", "--timeout", "1s"],
        &["watch", "-t", "work", "--json"],
    ] {
        let r = root.ctl(args);
        assert_eq!(r.code, 4, "not running: {r}");
    }
    // Nothing was started: a starter takes the start lock before it
    // starts anything, and a service binds the socket.
    assert!(!root.socket.exists(), "no socket");
    assert!(
        !root.socket.with_extension("start.lock").exists(),
        "no start was tried"
    );
}

#[test]
fn sessiond_start_starts_the_service_once_and_says_how() {
    needs_tools!();
    let root = Root::new("");
    // A socket of its own: never a unit, the separate process.
    let first = root.ctl(&["sessiond", "--start", "--json"]);
    assert_eq!(first.code, 0, "{first}");
    assert_eq!(
        first.stdout, "{\"v\":1,\"started\":\"detached\"}\n",
        "{first}"
    );
    assert!(root.socket.exists());
    let again = root.ctl(&["sessiond", "--start", "--json"]);
    assert_eq!(again.code, 0, "{again}");
    assert_eq!(again.stdout, "{\"v\":1,\"started\":\"already-running\"}\n");
    let text = root.ctl(&["sessiond", "--start"]);
    assert_eq!(text.code, 0, "{text}");
    assert!(text.stdout.contains("already running"), "{text}");
    let stop = root.ctl(&["kill-server", "-y"]);
    assert_eq!(stop.code, 0, "{stop}");
}

/// The commands of a root without a runtime folder and without the socket
/// variable: the socket is the default one under the state folder.
fn without_runtime(root: &Root, args: &[&str]) -> support::Ctl {
    let mut a = vec!["ctl"];
    a.extend_from_slice(args);
    let out = root
        .command(&a)
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove(format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX))
        .output()
        .unwrap_or_else(|e| panic!("ctl {args:?}: {e}"));
    support::Ctl::from_output(args, out)
}

/// Stops the service a test started at the default socket, also when the
/// test fails (the root's own clean-up reaches only its private socket).
struct StopAtTheDefault<'a>(&'a Root);

impl Drop for StopAtTheDefault<'_> {
    fn drop(&mut self) {
        let _ = without_runtime(self.0, &["kill-server", "-y"]);
    }
}

#[test]
fn without_a_runtime_folder_the_socket_is_made_under_the_state_folder() {
    needs_tools!();
    let root = Root::new("");
    let state = root.dir.join("state").join(crabitty_brand::DIR_NAME);
    assert!(
        !state.exists(),
        "the state folder is made by the first start"
    );
    let _stop = StopAtTheDefault(&root);
    // Before any start: not running, and nothing made.
    for args in [&["ls"][..], &["ls", "--json"], &["capture", "-t", "work"]] {
        let r = without_runtime(&root, args);
        assert_eq!(r.code, 4, "not running: {r}");
    }
    assert!(!state.exists(), "a command that only looks makes nothing");
    // A start makes the folder, private, and says nothing on standard
    // error when it succeeds.
    let made = without_runtime(
        &root,
        &[
            "new",
            "-d",
            "--json",
            "-s",
            "work",
            "--",
            "/bin/sh",
            "-c",
            "exec sleep 60",
        ],
    );
    assert_eq!(made.code, 0, "{made}");
    assert_eq!(made.stderr, "", "a success says nothing on standard error");
    assert_eq!(made.stdout.lines().count(), 1, "{made}");
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(&state)
        .expect("the state folder")
        .permissions()
        .mode();
    assert_eq!(mode & 0o077, 0, "made private: {mode:o}");
    let ls = without_runtime(&root, &["ls", "--json"]);
    assert_eq!(ls.code, 0, "{ls}");
    let listed = support::validate_ls_json(&ls.stdout);
    assert!(
        listed["sessions"]
            .as_array()
            .is_some_and(|a| a.iter().any(|s| s["name"] == "work")),
        "{}",
        ls.stdout
    );
    let stop = without_runtime(&root, &["kill-server", "-y"]);
    assert_eq!(stop.code, 0, "{stop}");
}

/// The commands of a root without the socket variable: the socket is the
/// default one under the root's runtime folder, which a start may hand to
/// launchd.
#[cfg(target_os = "macos")]
fn without_override(root: &Root, args: &[&str]) -> support::Ctl {
    let mut a = vec!["ctl"];
    a.extend_from_slice(args);
    let out = root
        .command(&a)
        .env_remove(format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX))
        .env(
            format!("{}_SESSIOND_START_DEBUG", crabitty_brand::ENV_PREFIX),
            "1",
        )
        .output()
        .unwrap_or_else(|e| panic!("ctl {args:?}: {e}"));
    support::Ctl::from_output(args, out)
}

/// What `launchctl print` says of `label` in each domain this account has
/// (for the log of a failure, and the service's process id).
#[cfg(target_os = "macos")]
fn launchd_print(label: &str) -> Vec<(String, String)> {
    let uid = rustix::process::getuid().as_raw();
    crabitty_session_transport::launchd_domains(uid)
        .into_iter()
        .map(|d| {
            let target = format!("{d}/{label}");
            let out = std::process::Command::new("/bin/launchctl")
                .args(["print", &target])
                .output();
            let said = match out {
                Ok(o) => format!(
                    "{}: {}{}",
                    o.status,
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                ),
                Err(e) => e.to_string(),
            };
            (target, said)
        })
        .collect()
}

/// The `pid = N` line of a `launchctl print` answer.
#[cfg(target_os = "macos")]
fn printed_pid(said: &str) -> Option<u32> {
    said.lines()
        .filter_map(|l| l.trim().strip_prefix("pid = "))
        .find_map(|p| p.trim().parse().ok())
}

/// Unloads the job of the test's label from every domain at the end, also
/// when the test fails: launchd would keep it loaded until the runner's
/// login ends.
#[cfg(target_os = "macos")]
struct Unload(String);

#[cfg(target_os = "macos")]
impl Drop for Unload {
    fn drop(&mut self) {
        let uid = rustix::process::getuid().as_raw();
        for d in crabitty_session_transport::launchd_domains(uid) {
            let _ = std::process::Command::new("/bin/launchctl")
                .args(["bootout", &format!("{d}/{}", self.0)])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// macOS: the default socket of a root (no socket variable) is started
/// through launchd as a job of its own; the service then is launchd's
/// child, in a process group and terminal session of its own, and stops
/// as any service does.
#[cfg(target_os = "macos")]
#[test]
fn on_macos_a_start_runs_the_service_as_a_launchd_job_of_its_own() {
    needs_tools!();
    let root = Root::new("");
    let socket = root
        .dir
        .join("run")
        .join(crabitty_brand::DIR_NAME)
        .join(format!("{}.sock", crabitty_brand::SESSION_SOCKET_NAME));
    let label = crabitty_session_transport::transient_agent_label(&socket);
    assert_ne!(label, crabitty_session_transport::agent_label());
    let _unload = Unload(label.clone());
    let started = without_override(&root, &["sessiond", "--start", "--json"]);
    let printed = launchd_print(&label);
    let job = socket.with_file_name(format!("{label}.plist"));
    let lint = std::process::Command::new("/usr/bin/plutil")
        .arg("-lint")
        .arg(&job)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    eprintln!("plutil -lint of the job's file: {lint:?}");
    eprintln!("the start: {started}");
    for (target, said) in &printed {
        eprintln!("launchctl print {target}: {said}");
    }
    assert_eq!(started.code, 0, "{started}");
    assert_eq!(
        started.stdout, "{\"v\":1,\"started\":\"transient-agent\"}\n",
        "{started}"
    );
    assert!(
        socket.exists(),
        "the service bound the root's default socket"
    );
    let pid = printed
        .iter()
        .find_map(|(_, said)| printed_pid(said))
        .expect("launchd names the service's process");
    let facts = crabitty_pty::process::facts(pid)
        .expect("the process table")
        .expect("the service runs");
    assert_eq!(facts.ppid, 1, "launchd is its parent: {facts:?}");
    let own_group = rustix::process::getpgrp()
        .as_raw_nonzero()
        .get()
        .unsigned_abs();
    assert_ne!(facts.pgid, own_group, "not in the starter's process group");
    // No terminal: launchd starts its jobs in its own session (1), which
    // is the session of a starter that launchd started too (the runner);
    // a starter in a terminal has a session of its own, which the service
    // is never in.
    assert_eq!(facts.tpgid, None, "no controlling terminal: {facts:?}");
    let own_session = crabitty_pty::process::session_of(std::process::id())
        .expect("own session")
        .expect("this process");
    if own_session != 1 {
        assert_ne!(
            crabitty_pty::process::session_of(pid).ok().flatten(),
            Some(own_session),
            "not in the starter's terminal session"
        );
    }
    // It serves the root's folders: a session made through it is listed.
    let made = without_override(&root, &["new", "-d", "-s", "work", "--json"]);
    assert_eq!(made.code, 0, "{made}");
    let ls = without_override(&root, &["ls", "--json"]);
    assert_eq!(ls.code, 0, "{ls}");
    assert!(ls.stdout.contains("\"work\""), "{ls}");
    let again = without_override(&root, &["sessiond", "--start", "--json"]);
    assert_eq!(again.stdout, "{\"v\":1,\"started\":\"already-running\"}\n");
    let stop = without_override(&root, &["kill-server", "-y"]);
    assert_eq!(stop.code, 0, "{stop}");
    root.wait_until("the service stopped", || !support::alive(pid));
}
