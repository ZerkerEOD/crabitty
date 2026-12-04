//! Threat-model item 2: descriptors the daemon inherits beyond the
//! standard three are closed at start (`daemon.rs::close_inherited`), so a
//! starter's pipe or socket never reaches the daemon's panes. The test
//! starts the real daemon holding the write end of a pipe (inheritable);
//! the read end sees end of file once the daemon closed it, while the
//! daemon keeps running.
//!
//! Its own test binary with one test: while the inheritable descriptor
//! exists, any other process this test process started would inherit it
//! too. The daemon lists its descriptors in `/proc/self/fd` on Linux and
//! `/dev/fd` on macOS.

#![cfg(any(target_os = "linux", target_os = "macos"))]

#[macro_use]
mod support;

use std::io::Read as _;
use std::process::Stdio;

use support::Root;

#[test]
fn inherited_descriptors_are_closed_at_daemon_start() {
    needs_tools!();
    let root = Root::new("");
    let (mut reader, writer) = std::io::pipe().expect("pipe");
    // Inheritable (std opens it close-on-exec).
    rustix::io::fcntl_setfd(&writer, rustix::io::FdFlags::empty()).expect("clear cloexec");
    let mut daemon = root
        .command(&["daemon", "--foreground"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the daemon");
    drop(writer);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut b = [0u8; 1];
        let _ = tx.send(reader.read(&mut b).map_err(|e| e.to_string()));
    });
    let got = rx.recv_timeout(support::WAIT);
    let running = daemon.try_wait().expect("wait").is_none();
    let _ = daemon.kill();
    let _ = daemon.wait();
    assert!(running, "the daemon runs");
    assert_eq!(
        got,
        Ok(Ok(0)),
        "end of file: the daemon closed the inherited write end"
    );
}
