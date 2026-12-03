//! Gated reads and writes of a real PTY (`handover::Gate`), the way every
//! local pane reads on Unix. Each test runs with both wake-ups a gate can
//! have: the system's own (`Gate::new`: an eventfd on Linux, a pipe on
//! macOS) and the pipe (`Gate::with_pipe`), so Linux also runs the code
//! that systems without an eventfd use. Nothing here reads `/proc`: the
//! tests are meant to run unchanged on macOS.

#![cfg(unix)]

mod common;

use std::io::{self, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{command, options, shell};
use crabitty_pty::handover::{Gate, Gated};

type MakeGate = fn() -> io::Result<Gate>;

fn reads_pause_without_consuming_and_resume(make: MakeGate) {
    let pty = crabitty_pty::spawn(&options(shell(&[]))).unwrap();
    let gate = Arc::new(make().unwrap());
    let mut reader = pty.reader;
    reader.set_nonblocking().unwrap();
    let mut writer = pty.writer;
    let (tx, rx) = std::sync::mpsc::channel::<Option<Vec<u8>>>();
    let g = Arc::clone(&gate);
    let t = std::thread::spawn(move || {
        let mut buf = vec![0u8; 4096];
        loop {
            match reader.read_gated(&mut buf, &g).unwrap() {
                Gated::Done(0) => return reader,
                Gated::Done(n) => tx.send(Some(buf[..n].to_vec())).unwrap(),
                Gated::Paused => {
                    tx.send(None).unwrap();
                    while g.is_paused() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        }
    });
    let mut seen = Vec::new();
    let take_until = |needle: &str, seen: &mut Vec<u8>| {
        let until = Instant::now() + Duration::from_secs(10);
        while !String::from_utf8_lossy(seen).contains(needle) {
            let left = until.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(Some(b)) => seen.extend(b),
                Ok(None) => {}
                Err(_) => panic!("no {needle:?}: {:?}", String::from_utf8_lossy(seen)),
            }
        }
    };
    writer.write_all(b"echo one-$((1+1))\n").unwrap();
    take_until("one-2", &mut seen);
    gate.pause();
    // The reader reports the pause and reads nothing more.
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(None) => break,
            Ok(Some(b)) => seen.extend(b),
            Err(_) => panic!("the reader did not pause"),
        }
    }
    let before = seen.len();
    writer.write_all(b"echo two-$((2+2))\n").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(rx.try_recv().is_err(), "read while paused");
    assert_eq!(seen.len(), before);
    gate.resume();
    take_until("two-4", &mut seen);
    pty.control.terminate();
    let mut child = pty.child;
    let _ = child.wait();
    drop(t);
}

#[test]
fn a_gated_read_pauses_without_consuming_and_resumes() {
    reads_pause_without_consuming_and_resume(Gate::new);
}

#[test]
fn a_gated_read_pauses_without_consuming_and_resumes_on_the_pipe_gate() {
    reads_pause_without_consuming_and_resume(Gate::with_pipe);
}

fn writes_to_a_program_that_does_not_read_can_be_paused(make: MakeGate) {
    // `sleep` never reads its input: the PTY's input buffer fills and a
    // plain write would block for ever.
    let pty = crabitty_pty::spawn(&options(command("sleep", &["30"]))).unwrap();
    let gate = Arc::new(make().unwrap());
    pty.reader.set_nonblocking().unwrap();
    let g = Arc::clone(&gate);
    let mut writer = pty.writer;
    let t = std::thread::spawn(move || {
        let chunk = vec![b'x'; 4096];
        let mut written = 0usize;
        loop {
            match writer.write_gated(&chunk, &g).unwrap() {
                Gated::Done(n) => written += n,
                Gated::Paused => return written,
            }
        }
    });
    std::thread::sleep(Duration::from_millis(300));
    gate.pause();
    let written = common::with_timeout("gated writer pause", move || t.join().unwrap());
    assert!(written > 0);
    pty.control.terminate();
    let mut child = pty.child;
    let _ = child.wait();
}

#[test]
fn a_gated_write_to_a_program_that_does_not_read_can_be_paused() {
    writes_to_a_program_that_does_not_read_can_be_paused(Gate::new);
}

#[test]
fn a_gated_write_to_a_program_that_does_not_read_can_be_paused_on_the_pipe_gate() {
    writes_to_a_program_that_does_not_read_can_be_paused(Gate::with_pipe);
}

/// A reader asleep in `poll` on a program that prints nothing is woken by
/// the pause alone: this is the wake-up through the gate's own descriptor
/// (on macOS, `poll` on a PTY master and a pipe together).
fn a_pause_wakes_a_reader_of_a_silent_program(make: MakeGate) {
    let pty = crabitty_pty::spawn(&options(command("sleep", &["30"]))).unwrap();
    let gate = Arc::new(make().unwrap());
    let mut reader = pty.reader;
    reader.set_nonblocking().unwrap();
    let (started_tx, started) = std::sync::mpsc::channel();
    let g = Arc::clone(&gate);
    let t = std::thread::spawn(move || {
        let mut buf = vec![0u8; 4096];
        started_tx.send(()).unwrap();
        let first = reader.read_gated(&mut buf, &g).unwrap();
        (first, reader)
    });
    started.recv().unwrap();
    // Only makes it likely that the reader sleeps in `poll` by now; the
    // outcome is the same if the pause comes first.
    std::thread::sleep(Duration::from_millis(100));
    gate.pause();
    let (first, _reader) =
        common::with_timeout("the reader to see the pause", move || t.join().unwrap());
    assert_eq!(first, Gated::Paused, "a silent program produced output");
    pty.control.terminate();
    let mut child = pty.child;
    let _ = child.wait();
}

#[test]
fn a_pause_wakes_a_reader_of_a_silent_program_on_the_system_gate() {
    a_pause_wakes_a_reader_of_a_silent_program(Gate::new);
}

#[test]
fn a_pause_wakes_a_reader_of_a_silent_program_on_the_pipe_gate() {
    a_pause_wakes_a_reader_of_a_silent_program(Gate::with_pipe);
}

/// A program that ends: its last output is read, then the end of output
/// (`Done(0)`; Linux reports the closed terminal as `EIO`, which the PTY
/// crate maps to 0). Pauses and resumes before that change nothing.
fn the_end_of_output_is_read_through_the_gate(make: MakeGate) {
    let pty =
        crabitty_pty::spawn(&options(command("sh", &["-c", "sleep 0.2; printf bye"]))).unwrap();
    let gate = make().unwrap();
    // Many pauses at once never block and one resume clears them all.
    for _ in 0..100_000 {
        gate.pause();
    }
    gate.resume();
    let mut reader = pty.reader;
    reader.set_nonblocking().unwrap();
    let out = common::with_timeout("the end of output", move || {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 4096];
        loop {
            match reader.read_gated(&mut buf, &gate).unwrap() {
                Gated::Done(0) => return out,
                Gated::Done(n) => out.extend_from_slice(&buf[..n]),
                Gated::Paused => panic!("an open gate paused"),
            }
        }
    });
    assert_eq!(out, b"bye");
    let mut child = pty.child;
    assert!(child.wait().unwrap().success());
}

#[test]
fn the_end_of_output_is_read_through_the_system_gate() {
    the_end_of_output_is_read_through_the_gate(Gate::new);
}

#[test]
fn the_end_of_output_is_read_through_the_pipe_gate() {
    the_end_of_output_is_read_through_the_gate(Gate::with_pipe);
}
