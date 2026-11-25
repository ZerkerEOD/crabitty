//! Live-upgrade primitives against real processes (remote-sessions spec
//! 4.4, WP-UPGRADE): a PTY started by one process ("the old daemon") is
//! handed to this one over a socketpair, the old process exits, and this
//! process, which is not the child's parent, keeps using it: same pid,
//! input and output continue, the hang-up and the exit status go through
//! the pidfd. The old process is this test binary re-run in helper mode
//! (`OLD_DAEMON` set), started with `spawn_with_channel`.
//!
//! The pidfd fact the spec marks Unverified (4.4) is checked by
//! `exit_status_of_a_reparented_child_through_its_pidfd`; its findings are
//! printed (`--nocapture`) and recorded in the package report.

#![cfg(target_os = "linux")]

mod common;

use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use common::{Collector, command, options, shell};
use crabitty_pty::handover::{self, Gate, Gated, PtyHandover};

const HELPER: &str = "PTY_HANDOVER_TEST_OLD_DAEMON";

/// Helper mode: the "old daemon". Starts `sh` on a PTY, sends its master,
/// pidfd and pid on fd 3, waits for one byte, releases the PTY (so its exit
/// does not hang the shell up) and exits.
#[test]
fn old_daemon_helper() {
    if std::env::var_os(HELPER).is_none() {
        return;
    }
    let chan = handover::claim_channel().expect("channel");
    let pty = crabitty_pty::spawn(&options(shell(&[]))).expect("spawn");
    let h = pty.control.handover().expect("handover");
    let pid = h.pid.to_le_bytes();
    handover::send_fds(&chan, &pid, &[h.master.as_fd(), h.pidfd.as_fd()]).expect("send");
    let mut ack = [0u8; 1];
    (&chan).read_exact(&mut ack).expect("ack");
    pty.control.release();
    drop(pty);
    // Exit without running the rest of the harness's tests.
    std::process::exit(0);
}

fn start_old_daemon() -> (UnixStream, std::process::Child) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut cmd = std::process::Command::new(exe);
    cmd.args([
        "--exact",
        "old_daemon_helper",
        "--nocapture",
        "--test-threads=1",
    ])
    .env(HELPER, "1")
    .stdin(std::process::Stdio::null());
    let theirs: std::os::fd::OwnedFd = theirs.into();
    let child = handover::spawn_with_channel(&mut cmd, &theirs).unwrap();
    (ours, child)
}

fn receive(chan: &UnixStream) -> PtyHandover {
    let mut buf = [0u8; 4];
    let mut fds = Vec::new();
    let mut got = 0;
    while got < 4 {
        let n = handover::recv_fds(chan, &mut buf[got..], &mut fds).unwrap();
        assert!(n > 0, "the old daemon closed the channel");
        got += n;
    }
    assert_eq!(fds.len(), 2);
    let pidfd = fds.pop().unwrap();
    let master = fds.pop().unwrap();
    PtyHandover {
        master,
        pidfd,
        pid: u32::from_le_bytes(buf),
    }
}

fn wait_gone(pid: u32) -> bool {
    wait_gone_within(pid, Duration::from_secs(10))
}

fn wait_gone_within(pid: u32, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return true;
        };
        if stat
            .rsplit(')')
            .next()
            .is_some_and(|r| r.trim_start().starts_with('Z'))
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn a_pty_handed_over_by_an_exiting_process_keeps_working() {
    let (chan, mut old) = start_old_daemon();
    let h = receive(&chan);
    let pid = h.pid;
    let pty = handover::adopt(h).expect("adopt");
    assert_eq!(pty.child.id(), pid, "same process");
    (&chan).write_all(b"k").unwrap();
    assert!(old.wait().unwrap().success(), "the old daemon exited");
    // The shell survived its parent's exit (released: no hang-up) and is
    // not our child.
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let ppid: u32 = stat
        .rsplit(')')
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(ppid, std::process::id());

    let mut writer = pty.writer;
    let out = Collector::start(pty.reader);
    writer.write_all(b"echo adopted-$((6*7))\n").unwrap();
    out.wait_contains("adopted-42");
    writer.write_all(b"exit 7\n").unwrap();
    let mut child = pty.child;
    let status = child.wait().unwrap();
    // The status is known once the reaper (init or a subreaper) reaped the
    // shell, on Linux 6.15+ (`PIDFD_INFO_EXIT`); otherwise unknown.
    match status.code {
        Some(c) => assert_eq!(c, 7),
        None => eprintln!(
            "exit status unknown after adoption (kernel {}): no PIDFD_INFO_EXIT or no reaper",
            kernel()
        ),
    }
    drop(pty.control);
}

#[test]
fn terminating_an_adopted_pty_hangs_up_its_process_group() {
    let (chan, mut old) = start_old_daemon();
    let h = receive(&chan);
    let pid = h.pid;
    let pty = handover::adopt(h).expect("adopt");
    (&chan).write_all(b"k").unwrap();
    assert!(old.wait().unwrap().success());
    let out = Collector::start(pty.reader);
    let mut writer = pty.writer;
    // Wait for the shell itself: the terminal echoes the typed line at
    // once, so the marker must appear only in the command's output (the
    // typed `re""ady` is not `ready`). Waiting on the echo let the hang-up
    // arrive while the shell was still starting (before it read its first
    // command), where a start-up that has not set up its interactive
    // signal handling yet may not act on it (the J3 flake).
    writer.write_all(b"echo re\"\"ady-$((6*7))\n").unwrap();
    out.wait_contains("ready-42");
    pty.control.terminate();
    // The shell catches the hang-up. A shell that is between two commands
    // when the signal arrives may only note it and act on it at its next
    // step, and with nothing to read it never takes that step (bash 5.3 as
    // `sh`: about one run in eight on a machine that is kept busy, none on
    // an idle one). The terminal stays open in this test, so that nothing
    // but the signal can end the shell; an empty line gives a shell that
    // noted the signal its next step. A shell that was never signalled
    // answers the line with a new prompt and stays, and the test fails.
    if !wait_gone_within(pid, Duration::from_millis(500)) {
        let _ = writer.write_all(b"\n");
    }
    assert!(wait_gone(pid), "the shell did not end after the hang-up");
    let mut child = pty.child;
    let s = child.wait().unwrap();
    if let Some(sig) = s.signal {
        assert_eq!(sig, 1, "SIGHUP");
    }
}

#[test]
fn a_released_control_never_signals() {
    let pty = crabitty_pty::spawn(&options(command("sleep", &["30"]))).unwrap();
    let pid = pty.child.id();
    pty.control.release();
    pty.control.terminate();
    drop(pty.control);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !wait_gone_quick(pid),
        "a released control signalled the child"
    );
    // Clean up: kill it by pid (we are its parent; the Child reaps it).
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
    let mut child = pty.child;
    let _ = child.wait();
}

fn wait_gone_quick(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return true;
    };
    stat.rsplit(')')
        .next()
        .is_some_and(|r| r.trim_start().starts_with('Z'))
}

#[test]
fn a_gated_read_pauses_without_consuming_and_resumes() {
    let pty = crabitty_pty::spawn(&options(shell(&[]))).unwrap();
    let gate = std::sync::Arc::new(Gate::new().unwrap());
    let mut reader = pty.reader;
    reader.set_nonblocking().unwrap();
    let mut writer = pty.writer;
    let (tx, rx) = std::sync::mpsc::channel::<Option<Vec<u8>>>();
    let g = std::sync::Arc::clone(&gate);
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
fn a_gated_write_to_a_program_that_does_not_read_can_be_paused() {
    // `sleep` never reads its input: the PTY's input buffer fills and a
    // plain write would block for ever.
    let pty = crabitty_pty::spawn(&options(command("sleep", &["30"]))).unwrap();
    let gate = std::sync::Arc::new(Gate::new().unwrap());
    pty.reader.set_nonblocking().unwrap();
    let g = std::sync::Arc::clone(&gate);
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
fn descriptors_pass_and_the_peer_is_known() {
    let (a, b) = UnixStream::pair().unwrap();
    let cred = handover::peer_cred(&a).unwrap();
    // A socketpair reports its creator on both ends.
    assert_eq!(cred.pid, std::process::id());
    let f = std::fs::File::open("/proc/self/stat").unwrap();
    handover::send_fds(&a, b"hello", &[f.as_fd()]).unwrap();
    let mut buf = [0u8; 16];
    let mut fds = Vec::new();
    let n = handover::recv_fds(&b, &mut buf, &mut fds).unwrap();
    assert_eq!(&buf[..n], b"hello");
    assert_eq!(fds.len(), 1);
    let flags = rustix::io::fcntl_getfd(&fds[0]).unwrap();
    assert!(
        flags.contains(rustix::io::FdFlags::CLOEXEC),
        "received descriptors are close-on-exec"
    );
    let too_many: Vec<_> = (0..=handover::MAX_FDS).map(|_| f.as_fd()).collect();
    assert!(handover::send_fds(&a, b"x", &too_many).is_err());
}

#[test]
fn adopt_refuses_a_pidfd_of_another_process() {
    let pty = crabitty_pty::spawn(&options(command("sleep", &["30"]))).unwrap();
    let h = pty.control.handover().unwrap();
    let wrong = PtyHandover {
        master: h.master,
        pidfd: h.pidfd,
        pid: h.pid + 1,
    };
    assert!(handover::adopt(wrong).is_err());
    let h = pty.control.handover().unwrap();
    let not_tty = PtyHandover {
        master: std::fs::File::open("/dev/null").unwrap().into(),
        pidfd: h.pidfd,
        pid: h.pid,
    };
    assert!(handover::adopt(not_tty).is_err());
    pty.control.terminate();
    let mut child = pty.child;
    let _ = child.wait();
}

fn kernel() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// The Unverified fact of spec 4.4, checked: a process that is not the
/// child's parent reads the child's exit status through a pidfd it
/// received, after the child was reparented when its parent exited.
/// Findings (printed): the pidfd becomes readable at the exit; the status
/// (`PIDFD_INFO_EXIT`) appears only once the reaper has reaped the zombie.
#[test]
fn exit_status_of_a_reparented_child_through_its_pidfd() {
    // `sh` starts a background child that exits 7 a moment later, prints
    // its pid and exits at once: the child is reparented (to a subreaper or
    // init) while it runs.
    let out = std::process::Command::new("sh")
        // The child must not hold the output pipe, or `output` waits for it.
        .args([
            "-c",
            "(sleep 1; exit 7) </dev/null >/dev/null 2>&1 & echo $!",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let pid: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    let pidfd = rustix::process::pidfd_open(
        rustix::process::Pid::from_raw(pid).unwrap(),
        rustix::process::PidfdFlags::empty(),
    )
    .expect("pidfd_open of a process that is not our child");
    let k = kernel();
    let mut p = [rustix::event::PollFd::new(
        &pidfd,
        rustix::event::PollFlags::IN,
    )];
    let ten = rustix::event::Timespec {
        tv_sec: 10,
        tv_nsec: 0,
    };
    let n = rustix::event::poll(&mut p, Some(&ten)).unwrap();
    assert_eq!(n, 1, "the pidfd became readable at the exit");
    let first = handover::pidfd_info(pidfd.as_fd());
    let until = Instant::now() + Duration::from_secs(5);
    let mut last = first.as_ref().ok().copied();
    while last.is_some_and(|i| i.exit.is_none()) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
        last = handover::pidfd_info(pidfd.as_fd()).ok();
    }
    match (first, last) {
        (Err(e), _) => eprintln!("pidfd finding (kernel {k}): PIDFD_GET_INFO unsupported: {e}"),
        (Ok(f), Some(l)) => {
            eprintln!(
                "pidfd finding (kernel {k}): readable at exit; status at first look: {:?}; \
                 after waiting for the reaper: {:?}",
                f.exit, l.exit
            );
            if let Some(s) = l.exit {
                assert_eq!(s.code, Some(7));
            }
        }
        (Ok(_), None) => eprintln!("pidfd finding (kernel {k}): PIDFD_GET_INFO failed later"),
    }
}
