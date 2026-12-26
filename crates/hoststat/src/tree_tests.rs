//! Tests of holding and ending a tree with real processes. Each program
//! starts a second one that shares its output, so the output ends only
//! when both are gone.

use std::io::Read;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::*;

/// A program that says `go` and leaves a second one running for about
/// `secs` seconds; it waits for that one only when `waits`.
fn program(secs: u32, waits: bool) -> Command {
    #[cfg(not(windows))]
    let mut c = {
        let mut c = Command::new("/bin/sh");
        let end = if waits { "; wait" } else { "" };
        c.arg("-c").arg(format!("sleep {secs} & echo go{end}"));
        c
    };
    #[cfg(windows)]
    let mut c = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd.exe");
        let start = if waits { "" } else { "start /B " };
        c.args(["/D", "/S", "/C"])
            .raw_arg(format!("\"echo go& {start}ping -n {secs} 127.0.0.1\""));
        c
    };
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    prepare(&mut c);
    c
}

/// Reads the first letter, then tells on the channel when the output ends.
fn until_the_end(child: &mut Child) -> mpsc::Receiver<()> {
    let mut out = child.stdout.take().unwrap();
    let mut first = [0u8; 1];
    out.read_exact(&mut first).unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut out, &mut std::io::sink());
        let _ = tx.send(());
    });
    rx
}

/// Broken, a program that is ended would leave what it started running
/// (or, on Windows, would never have been let run at all).
#[test]
fn ending_a_tree_ends_what_the_program_started() {
    let mut child = program(60, true).spawn().unwrap();
    let tree = Tree::hold(&mut child).unwrap();
    let ended = until_the_end(&mut child);
    let start = Instant::now();
    tree.end(&mut child);
    assert!(!child.wait().unwrap().success());
    ended
        .recv_timeout(Duration::from_secs(20))
        .expect("something still holds the output");
    assert!(start.elapsed() < Duration::from_secs(20));
}

/// Broken, a connection that ssh keeps for the next fetch would be cut at
/// the end of every fetch.
#[test]
fn dropping_a_tree_ends_nothing() {
    let mut child = program(8, false).spawn().unwrap();
    let tree = Tree::hold(&mut child).unwrap();
    let ended = until_the_end(&mut child);
    child.wait().unwrap();
    // (A plain `drop` is a lint where the holder has nothing to do.)
    {
        let _gone = tree;
    }
    assert!(
        ended.recv_timeout(Duration::from_secs(2)).is_err(),
        "the second program ended with the holder"
    );
    // It ends by itself.
    ended.recv_timeout(Duration::from_secs(60)).unwrap();
}
