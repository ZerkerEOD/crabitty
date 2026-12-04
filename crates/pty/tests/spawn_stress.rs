//! Many panes started in a row and at once: each pane's program, a shell
//! that starts a background job as a pane's program may, writes its first
//! byte within a bound, and the start itself returns within it. A start
//! that hangs (in the child between `fork` and `exec`, or in the parent
//! waiting for the `exec`) is what a person would see as a tab that never
//! shows a prompt. On failure the test says which pane, how long its start
//! took and what its processes were doing.

#![cfg(unix)]

mod common;

use std::io::Read;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::{command, options, with_timeout};

/// Panes started in all.
const PANES: usize = 200;
/// Panes started at the same time in the second test.
const AT_ONCE: usize = 8;
/// How long a start and its first byte may take, each.
const BOUND: Duration = Duration::from_secs(10);

/// How long one pane took: the start, and the start to its first byte.
#[derive(Clone, Copy, Debug)]
struct Took {
    start: Duration,
    first_byte: Duration,
}

/// Starts one pane and waits for its first byte; ends it.
fn one(n: usize) -> Took {
    let t0 = Instant::now();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(crabitty_pty::spawn(&options(command(
            "/bin/sh",
            &["-c", "sleep 30 & printf x; exec sleep 30"],
        ))));
    });
    let pty = rx
        .recv_timeout(BOUND)
        .unwrap_or_else(|_| panic!("pane {n}: the start did not return within {BOUND:?}"))
        .unwrap_or_else(|e| panic!("pane {n}: the start failed: {e}"));
    let start = t0.elapsed();
    let pid = pty.child.id();
    let mut reader = pty.reader;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut b = [0u8; 1];
        let _ = tx.send(reader.read(&mut b).map(|k| (k, b[0])));
    });
    match rx.recv_timeout(BOUND) {
        Ok(Ok((1, b'x'))) => {}
        other => {
            // The pane's process group (every process `ps` lists whose
            // group is the pane's: its shell and the shell's job).
            let group = pid.to_string();
            let ps: Vec<String> = std::process::Command::new("ps")
                .args(["-A", "-o", "pid=,ppid=,pgid=,stat=,tty=,command="])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default()
                .lines()
                .filter(|l| l.split_whitespace().nth(2) == Some(group.as_str()))
                .map(str::to_owned)
                .collect();
            panic!(
                "pane {n} (pid {pid}): no first byte within {BOUND:?} after a start of \
                 {start:?}: {other:?}; ps: {ps:?}"
            );
        }
    }
    let first_byte = t0.elapsed();
    pty.control.terminate();
    let mut child = pty.child;
    with_timeout("the pane's end", move || child.wait().unwrap());
    Took { start, first_byte }
}

/// The slowest starts and first bytes, for the failure message and the
/// test's output.
fn summary(all: &[Took]) -> String {
    let mut start: Vec<Duration> = all.iter().map(|t| t.start).collect();
    let mut first: Vec<Duration> = all.iter().map(|t| t.first_byte).collect();
    start.sort();
    first.sort();
    let at = |v: &[Duration], q: usize| v[(v.len() * q / 100).min(v.len() - 1)];
    format!(
        "{} panes; start median {:?}, 99th {:?}, slowest {:?}; first byte median {:?}, \
         99th {:?}, slowest {:?}",
        all.len(),
        at(&start, 50),
        at(&start, 99),
        start.last().unwrap(),
        at(&first, 50),
        at(&first, 99),
        first.last().unwrap(),
    )
}

#[test]
fn panes_started_one_after_another_each_print_within_the_bound() {
    let all: Vec<Took> = (0..PANES).map(one).collect();
    eprintln!("in a row: {}", summary(&all));
}

#[test]
fn panes_started_at_once_each_print_within_the_bound() {
    let threads: Vec<_> = (0..AT_ONCE)
        .map(|t| {
            std::thread::spawn(move || {
                (0..PANES / AT_ONCE)
                    .map(|i| one(t * (PANES / AT_ONCE) + i))
                    .collect::<Vec<Took>>()
            })
        })
        .collect();
    let all: Vec<Took> = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    eprintln!("at once: {}", summary(&all));
}
