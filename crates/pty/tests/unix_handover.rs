//! Live-upgrade primitives against real processes (remote-sessions spec
//! 4.4, WP-UPGRADE): a PTY started by one process ("the old daemon") is
//! handed to this one over a socketpair, the old process exits, and this
//! process, which is not the child's parent, keeps using it: same pid,
//! input and output continue, the hang-up and the exit status go through
//! the process watch (a pidfd on Linux, a kqueue on macOS). The old
//! process is this test binary re-run in helper mode (`OLD_DAEMON` set),
//! started with `spawn_with_channel`.
//!
//! Written to run on Linux and macOS. Linux has run the tests that were
//! here before macOS was added; the macOS paths (the kqueue watch, the
//! start-time identity, descriptor passing without `MSG_CMSG_CLOEXEC`) and
//! the lock-proof tests have not run anywhere yet.
//!
//! The pidfd fact the spec marks Unverified (4.4) is checked by
//! `exit_status_of_a_reparented_child_through_its_pidfd` (Linux); its
//! findings are printed (`--nocapture`).

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod common;

use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Collector, command, options, shell};
use crabitty_pty::handover::{self, ProcRef, PtyHandover};

const HELPER: &str = "PTY_HANDOVER_TEST_OLD_DAEMON";
const LOCK_HELPER: &str = "PTY_HANDOVER_TEST_LOCK_PROOF";

/// How many descriptors travel with a pane: the master, and on Linux the
/// pidfd.
#[cfg(target_os = "linux")]
const PANE_FDS: usize = 2;
#[cfg(target_os = "macos")]
const PANE_FDS: usize = 1;

/// Helper mode: the "old daemon". Starts `sh` on a PTY, sends its pid and
/// start time (0 where the system names a program by its pidfd) with its
/// descriptors on fd 3, waits for one byte, releases the PTY (so its exit
/// does not hang the shell up) and exits.
#[test]
fn old_daemon_helper() {
    if std::env::var_os(HELPER).is_none() {
        return;
    }
    let chan = handover::claim_channel().expect("channel");
    let pty = crabitty_pty::spawn(&options(shell(&[]))).expect("spawn");
    let h = pty.control.handover().expect("handover");
    let mut frame = h.pid.to_le_bytes().to_vec();
    frame.extend_from_slice(&h.started_us().unwrap_or(0).to_le_bytes());
    handover::send_fds(&chan, &frame, &h.fds()).expect("send");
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
    let theirs: OwnedFd = theirs.into();
    let child = handover::spawn_with_channel(&mut cmd, &theirs, None).unwrap();
    (ours, child)
}

fn receive(chan: &UnixStream) -> PtyHandover {
    let mut buf = [0u8; 12];
    let mut fds = Vec::new();
    let mut got = 0;
    while got < buf.len() {
        let n = handover::recv_fds(chan, &mut buf[got..], &mut fds).unwrap();
        assert!(n > 0, "the old daemon closed the channel");
        got += n;
    }
    assert_eq!(fds.len(), PANE_FDS);
    let pid = u32::from_le_bytes(buf[..4].try_into().unwrap());
    let started = u64::from_le_bytes(buf[4..].try_into().unwrap());
    #[cfg(target_os = "linux")]
    let proc = {
        let _ = started;
        ProcRef::Pidfd(fds.pop().unwrap())
    };
    #[cfg(target_os = "macos")]
    let proc = ProcRef::Started(started);
    PtyHandover {
        master: fds.pop().unwrap(),
        proc,
        pid,
    }
}

/// Whether `pid` has ended (gone, or a zombie waiting to be reaped).
fn gone_now(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return true;
        };
        stat.rsplit(')')
            .next()
            .is_some_and(|r| r.trim_start().starts_with('Z'))
    }
    #[cfg(target_os = "macos")]
    {
        // macOS cannot read a process that ended, zombie or not.
        match crabitty_pty::process::facts(pid) {
            Ok(None) => true,
            Ok(Some(f)) => f.ended,
            Err(_) => false,
        }
    }
}

/// The parent of `pid`.
fn parent_of(pid: u32) -> u32 {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        stat.rsplit(')')
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap()
    }
    #[cfg(target_os = "macos")]
    {
        crabitty_pty::process::facts(pid).unwrap().unwrap().ppid
    }
}

fn wait_gone(pid: u32) -> bool {
    wait_gone_within(pid, Duration::from_secs(10))
}

fn wait_gone_within(pid: u32, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if gone_now(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// Broken, this shows as a failed adoption, a shell that does not answer
/// after its first parent left, or a wrong exit status: on macOS the
/// status must come from the kqueue (`NOTE_EXITSTATUS`), which a run there
/// showed works for a process that is not ours.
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
    assert_ne!(parent_of(pid), std::process::id());

    let mut writer = pty.writer;
    let out = Collector::start(pty.reader);
    writer.write_all(b"echo adopted-$((6*7))\n").unwrap();
    out.wait_contains("adopted-42");
    writer.write_all(b"exit 7\n").unwrap();
    let mut child = pty.child;
    let status = common::with_timeout("the exit of the adopted shell", move || {
        child.wait().unwrap()
    });
    // Linux: the status is known once the reaper (init or a subreaper)
    // reaped the shell, on Linux 6.15+ (`PIDFD_INFO_EXIT`); otherwise
    // unknown.
    #[cfg(target_os = "linux")]
    match status.code {
        Some(c) => assert_eq!(c, 7),
        None => eprintln!(
            "exit status unknown after adoption (kernel {}): no PIDFD_INFO_EXIT or no reaper",
            kernel()
        ),
    }
    #[cfg(target_os = "macos")]
    assert_eq!(status.code, Some(7), "{status:?}");
    drop(pty.control);
}

/// Broken, an adopted shell would survive the end of its pane (no
/// hang-up through the watch, or on macOS a start time read again that
/// does not match).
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
    let s = common::with_timeout("the exit of the hung-up shell", move || {
        child.wait().unwrap()
    });
    if let Some(sig) = s.signal {
        assert_eq!(sig, 1, "SIGHUP");
    }
}

/// Broken, a control that handed its PTY over would still hang up the
/// program it no longer owns.
#[test]
fn a_released_control_never_signals() {
    let pty = crabitty_pty::spawn(&options(command("sleep", &["30"]))).unwrap();
    let pid = pty.child.id();
    pty.control.release();
    pty.control.terminate();
    drop(pty.control);
    std::thread::sleep(Duration::from_millis(200));
    assert!(!gone_now(pid), "a released control signalled the child");
    // Clean up: kill it by pid (we are its parent; the Child reaps it).
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
    let mut child = pty.child;
    let _ = child.wait();
}

/// A pipe whose ends are close-on-exec, so a program another test starts
/// meanwhile does not inherit them. Linux makes it so in one call. macOS
/// has no `pipe2`: the flags follow the `pipe` at once, and a program
/// started in between could still inherit an end (a run on Linux, made
/// this way then, showed a write end kept open by another test's program).
fn cloexec_pipe() -> (OwnedFd, OwnedFd) {
    #[cfg(target_os = "linux")]
    {
        rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let (r, w) = rustix::pipe::pipe().unwrap();
        for fd in [&r, &w] {
            rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC).unwrap();
        }
        (r, w)
    }
}

/// Whether every copy of a pipe's write end is closed: a read of the
/// (non-blocking) read end then reports the end of the stream. A program
/// another test starts at that moment holds a copy of every descriptor of
/// this process from its fork until it runs its own program (close-on-exec
/// closes it only then), so the end is waited for, five seconds at most:
/// a copy left open in this process stays open for good (a run on Linux
/// showed the end not there at the first look, once, with every pipe
/// already made close-on-exec).
fn write_end_closed(r: &OwnedFd) -> bool {
    rustix::io::ioctl_fionbio(r, true).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let mut byte = [0u8; 1];
        if rustix::io::read(r, &mut byte) == Ok(0) {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Broken, a received descriptor would leak into programs (not
/// close-on-exec), the peer would be misreported, or `send_fds` would
/// carry more than it allows.
#[test]
fn descriptors_pass_and_the_peer_is_known() {
    let (a, b) = UnixStream::pair().unwrap();
    let cred = handover::peer_cred(&a).unwrap();
    // A socketpair reports its creator on both ends (on macOS also: until
    // the other end is used by another process).
    assert_eq!(cred.pid, Some(std::process::id()));
    let f = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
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
    // Apple systems: the socket was marked not to raise `SIGPIPE`.
    #[cfg(target_os = "macos")]
    assert!(rustix::net::sockopt::socket_nosigpipe(&a).unwrap());
}

/// One descriptor more than allowed, sent by a peer that does not use
/// `send_fds`: the message is refused and no copy stays open in this
/// process (on macOS, which installs every passed descriptor even beyond
/// the reader's room, the received ones must all be closed). Broken, the
/// message would be taken, or a copy of the pipe's write end would stay
/// open here and its read end would not see the end of the stream.
#[test]
fn a_message_with_one_descriptor_too_many_is_refused_and_closed() {
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
    use std::mem::MaybeUninit;
    let (a, b) = UnixStream::pair().unwrap();
    let (r, w) = cloexec_pipe();
    let n = handover::MAX_FDS + 1;
    {
        let copies = vec![w.as_fd(); n];
        let mut space = vec![MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(n))];
        let mut cmsg = SendAncillaryBuffer::new(&mut space);
        assert!(cmsg.push(SendAncillaryMessage::ScmRights(&copies)));
        let sent = rustix::net::sendmsg(
            &a,
            &[std::io::IoSlice::new(b"x")],
            &mut cmsg,
            SendFlags::empty(),
        )
        .unwrap();
        assert_eq!(sent, 1);
    }
    // The message holds its own references now: this process's write
    // end goes, so only copies the message brings could keep it open.
    drop(w);
    let mut buf = [0u8; 4];
    let mut fds = Vec::new();
    assert!(handover::recv_fds(&b, &mut buf, &mut fds).is_err());
    assert!(fds.is_empty());
    assert!(
        write_end_closed(&r),
        "a passed copy of the write end is still open in this process"
    );
}

/// Linux: the pidfd must name the pid of the hand-over, and the master
/// must be a terminal. Broken, a pidfd of one process could be adopted as
/// another's.
#[cfg(target_os = "linux")]
#[test]
fn adopt_refuses_a_pidfd_of_another_process() {
    let pty = crabitty_pty::spawn(&options(command("sleep", &["30"]))).unwrap();
    let h = pty.control.handover().unwrap();
    let wrong = PtyHandover {
        master: h.master,
        proc: h.proc,
        pid: h.pid + 1,
    };
    assert!(handover::adopt(wrong).is_err());
    let h = pty.control.handover().unwrap();
    let not_tty = PtyHandover {
        master: std::fs::File::open("/dev/null").unwrap().into(),
        proc: h.proc,
        pid: h.pid,
    };
    assert!(handover::adopt(not_tty).is_err());
    // A start time names nothing on Linux.
    let h = pty.control.handover().unwrap();
    let started = PtyHandover {
        master: h.master,
        proc: ProcRef::Started(1),
        pid: h.pid,
    };
    assert!(handover::adopt(started).is_err());
    pty.control.terminate();
    let mut child = pty.child;
    let _ = child.wait();
}

/// The text of an adoption's refusal.
#[cfg(target_os = "macos")]
fn refusal(h: PtyHandover) -> String {
    match handover::adopt(h) {
        Ok(pty) => {
            // Never signal a process this test does not own through it.
            pty.control.release();
            panic!("adopted");
        }
        Err(e) => e.to_string(),
    }
}

/// macOS: each refusal of an adoption, against real processes. Broken,
/// the daemon would adopt (and later hang up) a process with a reused id
/// (wrong start time), a program of another terminal (wrong `e_tdev`),
/// an id whose process ended, or a descriptor that is not a terminal; or
/// it would take a pidfd on a system that has none.
#[cfg(target_os = "macos")]
#[test]
fn adopt_refuses_a_wrong_start_time_terminal_or_process() {
    let pty = crabitty_pty::spawn(&options(command("sleep", &["30"]))).unwrap();
    let other = crabitty_pty::spawn(&options(command("sleep", &["30"]))).unwrap();
    let h = pty.control.handover().unwrap();
    let started = h.started_us().expect("a start time on macOS");
    assert!(matches!(h.proc, ProcRef::Started(t) if t == started));
    assert_eq!(h.fds().len(), 1, "only the master travels");
    let dup = |fd: &OwnedFd| fd.try_clone().unwrap();

    for wrong in [started + 1, started - 1] {
        let why = refusal(PtyHandover {
            master: dup(&h.master),
            proc: ProcRef::Started(wrong),
            pid: h.pid,
        });
        assert!(why.contains("another process"), "{why}");
    }

    let oh = other.control.handover().unwrap();
    let why = refusal(PtyHandover {
        master: dup(&oh.master),
        proc: ProcRef::Started(started),
        pid: h.pid,
    });
    assert!(why.contains("terminal"), "{why}");

    // A process that ended and was reaped: its id is unknown to the
    // system (until it is reused).
    let mut done = std::process::Command::new("true").spawn().unwrap();
    let done_pid = done.id();
    done.wait().unwrap();
    let why = refusal(PtyHandover {
        master: dup(&h.master),
        proc: ProcRef::Started(started),
        pid: done_pid,
    });
    assert!(
        why.contains("exited") || why.contains("another process"),
        "{why}"
    );

    let why = refusal(PtyHandover {
        master: std::fs::File::open("/dev/null").unwrap().into(),
        proc: ProcRef::Started(started),
        pid: h.pid,
    });
    assert!(why.contains("not a terminal"), "{why}");

    let (r, _w) = cloexec_pipe();
    assert!(
        handover::adopt(PtyHandover {
            master: dup(&h.master),
            proc: ProcRef::Pidfd(r),
            pid: h.pid,
        })
        .is_err()
    );

    for p in [pty, other] {
        p.control.terminate();
        let mut child = p.child;
        let _ = child.wait();
    }
}

/// A watch on a process that is not our child (reparented when its
/// parent exited) fires at its exit; a watch of an ended process, and on
/// macOS one with a wrong start time, is refused. Broken, an adopted
/// program's exit would go unseen, or a reused id would be watched as the
/// program.
#[test]
fn a_watch_sees_a_process_that_is_not_our_child_end() {
    // `sh` starts a background child that exits a moment later, prints its
    // pid and exits at once: the child is reparented while it runs.
    let out = std::process::Command::new("sh")
        // The child must not hold the output pipe, or `output` waits for it.
        .args([
            "-c",
            "(sleep 1; exit 7) </dev/null >/dev/null 2>&1 & echo $!",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    #[cfg(target_os = "linux")]
    let started = None;
    #[cfg(target_os = "macos")]
    let started = {
        let t = crabitty_pty::process::facts(pid)
            .unwrap()
            .expect("the background child runs for a second")
            .started_us;
        let e = handover::watch_process(pid, Some(t + 1)).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
        let e = handover::watch_process(pid, None).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{e}");
        Some(t)
    };
    let watch = handover::watch_process(pid, started).expect("a watch on a running process");
    assert!(!watch.exited());
    let mut p = [rustix::event::PollFd::new(
        &watch,
        rustix::event::PollFlags::IN,
    )];
    let ten = rustix::event::Timespec {
        tv_sec: 10,
        tv_nsec: 0,
    };
    let n = rustix::event::poll(&mut p, Some(&ten)).unwrap();
    assert_eq!(n, 1, "the watch became readable at the exit");
    assert!(watch.exited());

    // A process of ours that ended and was reaped: no such process.
    let mut done = std::process::Command::new("true").spawn().unwrap();
    let done_pid = done.id();
    done.wait().unwrap();
    let e = handover::watch_process(done_pid, started).unwrap_err();
    #[cfg(target_os = "macos")]
    assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
    #[cfg(target_os = "linux")]
    let _ = e;
}

/// Broken, the upgrade could not name the executable it runs.
#[test]
fn this_process_knows_its_executable() {
    let own = handover::own_executable().expect("the executable's path");
    assert!(own.is_absolute(), "{own:?}");
    let want = std::env::current_exe().unwrap().canonicalize().unwrap();
    assert_eq!(own.canonicalize().unwrap(), want);
}

/// Broken, the debug report would miss a descriptor this process holds
/// or name it wrongly.
#[test]
fn the_descriptor_report_lists_a_socket_and_a_file() {
    let (a, _b) = UnixStream::pair().unwrap();
    let f = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
    let report = handover::open_descriptors();
    use std::os::fd::AsRawFd as _;
    let of = |fd: i32| {
        report
            .iter()
            .find(|(n, _)| *n == fd)
            .map(|(_, t)| t.clone())
            .unwrap_or_else(|| panic!("{fd} missing from {report:?}"))
    };
    assert!(of(a.as_raw_fd()).starts_with("socket:"), "{report:?}");
    let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
    let named = PathBuf::from(of(f.as_raw_fd()));
    assert_eq!(
        named.canonicalize().ok().as_deref(),
        Some(exe.as_path()),
        "{report:?}"
    );
    assert!(report.windows(2).all(|w| w[0].0 < w[1].0), "ascending");
}

// ------------------------------------------------------------ lock proof

/// A private file to lock, removed with its folder when dropped.
struct LockFile {
    dir: PathBuf,
    path: PathBuf,
}

impl LockFile {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pty-lock-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sock.lock");
        std::fs::write(&path, b"").unwrap();
        Self { dir, path }
    }

    fn open(&self) -> std::fs::File {
        std::fs::File::open(&self.path).unwrap()
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn lock(f: &std::fs::File) {
    rustix::fs::flock(f, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
}

/// The open file description that holds the lock is the proof; nothing
/// else is. Broken, a process that does not hold the endpoint (a fresh
/// open of the lock file, a free lock, another file's lock) would pass as
/// the daemon that does.
#[test]
fn only_the_description_that_holds_the_lock_proves_it() {
    let l = LockFile::new("proof");
    // Nobody holds it.
    let free = l.open();
    let why = handover::lock_proof(&free, &l.path).unwrap_err();
    assert!(why.contains("nobody holds"), "{why}");
    // The holder passes, and again (the check never releases the lock).
    let holder = l.open();
    lock(&holder);
    handover::lock_proof(&holder, &l.path).unwrap();
    handover::lock_proof(&holder, &l.path).unwrap();
    // A second open of the same file, while the holder holds it.
    let fresh = l.open();
    let why = handover::lock_proof(&fresh, &l.path).unwrap_err();
    assert!(why.contains("not the one that holds"), "{why}");
    // Another file, locked by its own description.
    let other = LockFile::new("other");
    let other_holder = other.open();
    lock(&other_holder);
    let why = handover::lock_proof(&other_holder, &l.path).unwrap_err();
    assert!(why.contains("is not"), "{why}");
    // A path that does not exist.
    let why = handover::lock_proof(&holder, &l.dir.join("none")).unwrap_err();
    assert!(!why.is_empty());
}

/// Helper mode: a new daemon started with the lock. Claims the channel
/// and fd 4, runs the proof against the path it was told, and writes one
/// byte back: `y` passed, `n` failed, `-` no lock was passed.
#[test]
fn lock_proof_helper() {
    let Some(path) = std::env::var_os(LOCK_HELPER) else {
        return;
    };
    let chan = handover::claim_channel().expect("channel");
    let answer = match handover::claim_lock_proof().expect("fd 4") {
        None => b'-',
        Some(f) => {
            if handover::lock_proof(&f, Path::new(&path)).is_ok() {
                b'y'
            } else {
                b'n'
            }
        }
    };
    (&chan).write_all(&[answer]).expect("answer");
    std::process::exit(0);
}

fn run_lock_helper(path: &Path, lock: Option<&OwnedFd>) -> u8 {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "lock_proof_helper",
        "--nocapture",
        "--test-threads=1",
    ])
    .env(LOCK_HELPER, path)
    .stdin(std::process::Stdio::null());
    let theirs: OwnedFd = theirs.into();
    let mut child = handover::spawn_with_channel(&mut cmd, &theirs, lock).unwrap();
    drop(theirs);
    let mut answer = [0u8; 1];
    (&ours)
        .read_exact(&mut answer)
        .expect("the helper's answer");
    assert!(child.wait().unwrap().success());
    answer[0]
}

/// The lock passed as fd 4 to a started daemon proves the parent holds
/// the endpoint; without it there is no proof, and a fresh open of the
/// file passed instead does not prove it. Broken, fd 4 would not arrive,
/// would land on the channel's number, or a description that does not
/// hold the lock would pass.
#[test]
fn a_lock_passed_as_fd_4_proves_the_parent_holds_it() {
    let l = LockFile::new("child");
    let holder = l.open();
    lock(&holder);
    let holder: OwnedFd = holder.into();
    assert_eq!(run_lock_helper(&l.path, Some(&holder)), b'y');
    assert_eq!(run_lock_helper(&l.path, None), b'-');
    let fresh: OwnedFd = l.open().into();
    assert_eq!(run_lock_helper(&l.path, Some(&fresh)), b'n');
    // The parent still holds the lock after the children closed theirs.
    let probe = l.open();
    assert!(
        rustix::fs::flock(&probe, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err()
    );
}

#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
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
