//! `stream` with the real daemon process and real programs on real
//! pseudoterminals, in a private root: a reader that never reads does not
//! hold up the program in the pane, and the exit statuses a program that
//! drives sessions sees before any frame.
//!
//! Linux only (the daemon guard of the harness).
#![cfg(target_os = "linux")]

#[macro_use]
mod support;

use std::io::{BufRead as _, BufReader};
use std::process::Stdio;
use std::time::Instant;

use support::{Root, WAIT};

#[test]
fn a_stream_whose_reader_stopped_does_not_hold_up_the_program() {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();
    let script = "sleep 1; i=0; while [ $i -lt 20000 ]; do echo row $i; i=$((i+1)); done; \
                  echo ALL-DONE; sleep 600";
    let made = root.ctl(&["new", "-s", "busy", "-d", "--", "/bin/sh", "-c", script]);
    assert_eq!(made.code, 0, "{made}");
    // A stream whose standard output is never read: once the pipe is
    // full it cannot write a line, so it acknowledges nothing.
    let mut stalled = root
        .command(&[
            "ctl",
            "stream",
            "--json",
            "-t",
            "busy",
            "--styled",
            "--interval",
            "50",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("stream");
    let started = Instant::now();
    root.wait_until("the program's last line", || {
        root.ctl(&["capture", "-t", "busy"])
            .stdout
            .contains("ALL-DONE")
    });
    let took = started.elapsed();
    eprintln!("20000 rows with a stalled stream in {took:?}");
    assert!(took < WAIT, "{took:?}");
    // The stream is still there, waiting on its reader.
    assert!(stalled.try_wait().expect("wait").is_none());
    // When it reads again, the newest screen comes.
    let out = stalled.stdout.take().expect("stdout");
    let rx = read_lines(out);
    let end = Instant::now() + WAIT;
    let mut lines = 0;
    let newest = loop {
        let left = end.saturating_duration_since(Instant::now());
        let l = rx.recv_timeout(left).expect("a line with the last screen");
        lines += 1;
        if l.contains("ALL-DONE") {
            break l;
        }
    };
    let v: serde_json::Value = serde_json::from_str(&newest).expect("JSON");
    assert_eq!(v["kind"], "screen");
    eprintln!("{lines} lines read after the stall");
    let _ = stalled.kill();
    let _ = stalled.wait();
}

#[test]
fn a_target_that_names_nothing_and_a_service_that_is_not_running() {
    needs_tools!();
    let mut root = Root::new("");
    // No service: exit 4 with the error object, never started.
    let r = root.ctl(&["stream", "--json", "-t", "work"]);
    assert_eq!(r.code, 4, "{r}");
    let v: serde_json::Value = serde_json::from_str(r.stdout.trim()).expect("JSON");
    assert_eq!(v["v"], 1);
    assert_eq!(v["error"]["name"], "not_running");
    root.start_daemon();
    let made = root.ctl(&["new", "-s", "work", "-d"]);
    assert_eq!(made.code, 0, "{made}");
    // A target that names no pane: exit 3 before anything is watched.
    for t in ["nope", "work:2", "work:1.2", "work:%999999"] {
        let r = root.ctl(&["stream", "--json", "-t", "work", "-t", t]);
        assert_eq!(r.code, 3, "{t}: {r}");
        let v: serde_json::Value = serde_json::from_str(r.stdout.trim()).expect("JSON");
        assert_eq!(v["error"]["name"], "not_found", "{t}");
    }
    // A stream of a session that ends: its first screen, then the end of
    // its pane, and status 0.
    let mut running = root
        .command(&["ctl", "stream", "--json", "-t", "work"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("stream");
    let out = running.stdout.take().expect("stdout");
    let lines = read_lines(out);
    let next = || -> serde_json::Value {
        let l = lines.recv_timeout(WAIT).expect("a line in time");
        serde_json::from_str(&l).expect("JSON")
    };
    let first = next();
    assert_eq!(first["kind"], "screen");
    assert_eq!(first["seq"], 1);
    let killed = root.ctl(&["kill", "-t", "work", "-y"]);
    assert_eq!(killed.code, 0, "{killed}");
    let last = loop {
        let l = next();
        if l["kind"] != "screen" {
            break l;
        }
    };
    assert_eq!(last["kind"], "gone");
    assert_eq!(last["reason"], "session_ended");
    let end = Instant::now() + WAIT;
    let status = loop {
        if let Some(s) = running.try_wait().expect("wait") {
            break s;
        }
        assert!(Instant::now() < end, "the stream did not end");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(0));
    let _ = running.kill();
}

/// The lines of `out` on a channel, read on a thread of their own.
fn read_lines(out: std::process::ChildStdout) -> std::sync::mpsc::Receiver<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for l in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(l).is_err() {
                break;
            }
        }
    });
    rx
}
