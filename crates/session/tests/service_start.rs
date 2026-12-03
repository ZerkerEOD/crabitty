//! How the background session service starts, through the real session
//! executable in a private root (a socket of its own, so never a systemd
//! unit: the detached start):
//!
//! - a detached service keeps its standard streams until it has bound its
//!   socket, so a bind error reaches whoever started it, and lets go of
//!   them right after the bind;
//! - the service removes the toolkit variables a window sets for itself
//!   from its environment, so a pane never inherits them;
//! - the commands that only look at sessions never start it;
//! - `sessiond --start` starts it once and says how.
//!
//! The systemd paths cannot run here (no user manager in the test
//! container); their commands are checked in the transport's unit tests.

#![cfg(target_os = "linux")]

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
