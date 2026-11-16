//! Rapid spawn/terminate loops must leak neither descriptors nor zombie
//! processes (renderer spec section 13.3). One test in its own binary so
//! the descriptor count of this process is not disturbed by other tests.

#![cfg(target_os = "linux")]

mod common;

use common::{Collector, command, options, with_timeout};
use hermitty_pty::spawn;

fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

/// Children of this process that are zombies (exited, not reaped).
fn zombie_children() -> Vec<u32> {
    let me = std::process::id().to_string();
    let mut zombies = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let rest: Vec<&str> = stat[close + 2..].split_whitespace().collect();
        if rest.len() > 1 && rest[1] == me && rest[0] == "Z" {
            zombies.push(pid);
        }
    }
    zombies
}

#[test]
fn spawn_kill_loops_leak_nothing() {
    // Warm up: the first spawn may initialise lazily allocated runtime state.
    {
        let pty = spawn(&options(command("true", &[]))).unwrap();
        let out = Collector::start(pty.reader);
        let mut child = pty.child;
        child.wait().unwrap();
        out.wait_eof();
    }
    let before = open_fds();

    for i in 0..150 {
        match i % 5 {
            // Hang up a running program while the reader is blocked.
            0 => {
                let pty = spawn(&options(command("sleep", &["1000"]))).unwrap();
                let out = Collector::start(pty.reader);
                pty.control.terminate();
                let mut child = pty.child;
                let status = with_timeout("wait", move || child.wait().unwrap());
                assert_eq!(status.signal, Some(1));
                out.wait_eof();
            }
            // Drop reader, writer and control without reading, then wait.
            1 => {
                let pty = spawn(&options(command("sleep", &["1000"]))).unwrap();
                let hermitty_pty::Pty {
                    reader,
                    writer,
                    control,
                    mut child,
                } = pty;
                drop(reader);
                drop(writer);
                drop(control);
                let status = with_timeout("wait", move || child.wait().unwrap());
                assert_eq!(status.signal, Some(1));
            }
            // A program that exits by itself.
            2 => {
                let pty = spawn(&options(command("true", &[]))).unwrap();
                let out = Collector::start(pty.reader);
                let mut child = pty.child;
                assert!(child.wait().unwrap().success());
                out.wait_eof();
            }
            // Spawn failure.
            3 => {
                assert!(spawn(&options(command("/nonexistent/xyz", &[]))).is_err());
            }
            // Dropping every handle without ever calling wait: the child
            // is hung up and reaped in the background.
            _ => {
                let pty = spawn(&options(command("sleep", &["1000"]))).unwrap();
                drop(pty);
            }
        }
    }

    assert_eq!(open_fds(), before, "descriptor leak");
    let deadline = std::time::Instant::now() + common::TIMEOUT;
    loop {
        let zombies = zombie_children();
        if zombies.is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "zombie children {zombies:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}
