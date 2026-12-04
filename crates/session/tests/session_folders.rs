//! A window that is a session of the background session service records
//! where each of its panes' programs is: its link reads the folder from
//! the service, as `ls --json --panes` lists it, with a real shell that
//! reports nothing (no shell integration). The shell starts in one folder
//! and moves to another; the folder read follows, and the link sends at
//! most one request per debounce of the record however often it is read.
//!
//! Linux and macOS: the service reads the folder from `/proc` on Linux and
//! from the process table on macOS, which gives the folder's real path
//! (`/tmp` is a link to `/private/tmp` there), so both sides are compared
//! as the system resolves them.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[macro_use]
mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crabitty_core::session::SessionLink;
use crabitty_core::window_registry::recorder::DEBOUNCE;
use crabitty_session_proto::msg::Role;
use support::{Root, WAIT};

fn real(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).expect("the folder exists")
}

#[test]
fn a_session_window_reads_where_its_shell_is_from_the_service() {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();
    let start = root.dir.join("home").join("start");
    let moved = root.dir.join("home").join("moved");
    for d in [&start, &moved] {
        std::fs::create_dir_all(d).expect("a folder");
    }
    let made = root.ctl(&[
        "new",
        "-s",
        "work",
        "-d",
        "--json",
        "-c",
        start.to_str().expect("a UTF-8 folder"),
    ]);
    assert_eq!(made.code, 0, "{made}");
    let linked = root.link("work", Role::ReadWrite, 80, 24);
    let pane = linked.core_of(linked.wire_panes()[0]);
    let probe = linked.link.folder_probe(pane);
    // Where the shell started.
    assert_eq!(probe.read(), Some(real(&start)));
    assert_eq!(linked.link.stats().folder_requests, 1);

    // The shell moves and says nothing.
    let cd = format!("cd '{}'", moved.display());
    let sent = root.ctl(&["send", "-t", "work", "--enter", &cd]);
    assert_eq!(sent.code, 0, "{sent}");
    // Every read stands for one write of the record; the folder follows
    // within a debounce of the move.
    let begun = Instant::now();
    let mut reads: u64 = 0;
    loop {
        reads += 1;
        if probe.read() == Some(real(&moved)) {
            break;
        }
        assert!(
            begun.elapsed() < WAIT,
            "the folder did not follow the shell; daemon log:\n{}",
            root.daemon_log()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let elapsed = u64::try_from(begun.elapsed().as_millis()).unwrap_or(u64::MAX);
    let debounce = u64::try_from(DEBOUNCE.as_millis()).unwrap_or(1);
    let asked = linked.link.stats().folder_requests;
    // The first request, then at most one per debounce since the move.
    assert!(
        (2..=2 + elapsed / debounce).contains(&asked),
        "{asked} requests in {elapsed} ms for {reads} reads"
    );
}
