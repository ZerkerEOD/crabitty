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

/// Broken (not created suspended), the program would run before the job
/// holds it, and what it started in that moment would outlive every limit.
#[cfg(windows)]
#[test]
fn windows_runs_nothing_before_it_is_held() {
    let mut child = program(3, true).spawn().unwrap();
    let mut out = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut first = [0u8; 1];
        let _ = tx.send(out.read_exact(&mut first).map(|()| first[0]).ok());
    });
    let early = rx.recv_timeout(Duration::from_secs(2));
    println!("OBSERVED: before the hold the program wrote: {early:?}");
    println!(
        "OBSERVED: its children before the hold: {:?}",
        crate::sys::live_children(child.id())
    );
    let tree = Tree::hold(&mut child).unwrap();
    let after = rx.recv_timeout(Duration::from_secs(20));
    println!("OBSERVED: after the hold the program wrote: {after:?}");
    tree.end(&mut child);
    let _ = child.wait();
    assert!(early.is_err(), "it ran before it was held: {early:?}");
    assert_eq!(after, Ok(Some(b'g')));
}

/// Broken, git's helpers would go on after git was ended: the program's own
/// child must be gone from the system's list, not only its output.
#[cfg(windows)]
#[test]
fn windows_ending_a_tree_takes_the_grandchild_off_the_list() {
    let mut child = program(60, true).spawn().unwrap();
    let pid = child.id();
    let tree = Tree::hold(&mut child).unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    let started = loop {
        let now = crate::sys::live_children(pid);
        if !now.is_empty() || Instant::now() > until {
            break now;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    println!("OBSERVED: the program {pid} started {started:?}");
    tree.end(&mut child);
    let _ = child.wait();
    assert!(!started.is_empty(), "the program started nothing");
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let left = crate::sys::live_children(pid);
        if left.is_empty() {
            break;
        }
        assert!(Instant::now() < until, "{left:?} outlived the program");
        std::thread::sleep(Duration::from_millis(20));
    }
}
