//! Live upgrade support (remote-sessions spec 4.4; WP-UPGRADE): pidfds,
//! adopted PTYs, gated (pausable) master I/O, descriptor passing and the
//! hand-over channel of a new daemon. Unix; the pidfd parts are Linux only
//! and elsewhere report "unsupported". Allowed to use `unsafe` (see
//! `sys/mod.rs`); every block carries its argument.
//!
//! Kernel facts this module relies on (each checked by a test in
//! `tests/unix_handover.rs`; Linux man-pages `pidfd_open(2)`,
//! `pidfd_send_signal(2)`, `ioctl_pidfd(2)` / `uapi/linux/pidfd.h`):
//! - `pidfd_open` (5.3) works for any process the caller may see; the
//!   descriptor becomes readable when the process exits, also for a process
//!   that is not the caller's child.
//! - `PIDFD_GET_INFO` with `PIDFD_INFO_EXIT` (6.15) reports the exit status
//!   to any holder of the pidfd, but only **once the process has been
//!   reaped** (by its parent, or by the subreaper or init it was reparented
//!   to). Observed on Linux 7.3: right after the pidfd became readable the
//!   answer had no `PIDFD_INFO_EXIT` bit while the zombie was still there;
//!   after the reap it had the status. So [`wait_adopted`] retries for a
//!   short while and reports an unknown status otherwise (a reaper that
//!   never reaps, or a kernel before 6.15).
//! - `pidfd_send_signal` with `PIDFD_SIGNAL_PROCESS_GROUP` (6.9) signals the
//!   process group of the pidfd's process without a reuse race; on older
//!   kernels the group is signalled by number after the pidfd said the
//!   process is still alive (a narrow race, as for any `kill`).
//! - Descriptors received with `SCM_RIGHTS` share the sender's open file
//!   description (flags such as `O_NONBLOCK` included).

#![allow(unsafe_code)]

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags};
use rustix::io::Errno;
use rustix::process::Pid;

use super::{Child, Control, Process, Reader, Writer};
use crate::{ExitStatus, PtyError};

/// How long [`wait_adopted`] waits, after the pidfd reported the exit, for
/// the reaper to reap the process so its status can be read.
pub const EXIT_INFO_WAIT: Duration = Duration::from_secs(2);

// ------------------------------------------------------------------ pidfds

/// A pidfd for `pid`, `None` where the kernel has none (before Linux 5.3,
/// or not Linux).
pub(crate) fn open_pidfd(pid: Pid) -> Option<OwnedFd> {
    #[cfg(target_os = "linux")]
    {
        rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// Whether the pidfd's process has exited (the descriptor is readable).
pub(crate) fn pidfd_exited(fd: &OwnedFd) -> bool {
    let mut p = [PollFd::new(fd, PollFlags::IN)];
    let zero = rustix::event::Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    matches!(rustix::event::poll(&mut p, Some(&zero)), Ok(n) if n > 0)
}

/// What `PIDFD_GET_INFO` says about a process (Linux 6.13+; the exit
/// status 6.15+).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PidfdInfo {
    /// Process id (in our pid namespace).
    pub pid: u32,
    /// Real uid.
    pub ruid: u32,
    /// The exit status, once the process exited and was reaped.
    pub exit: Option<ExitStatus>,
}

/// `PIDFD_GET_INFO` on `fd`. `Unsupported` before Linux 6.13 (the kernel
/// answers `ENOTTY`) and off Linux.
pub fn pidfd_info(fd: BorrowedFd<'_>) -> io::Result<PidfdInfo> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `pidfd_info` is plain data (integers only), so the
        // all-zero pattern is a valid value; the kernel reads `mask` and
        // writes at most `size_of::<pidfd_info>()` bytes into it (the
        // request number encodes that size, `_IOWR`), and `info` lives in
        // this frame for the whole call. `fd` is a borrowed, open
        // descriptor. An `ioctl` on another kind of descriptor fails with
        // an error and writes nothing.
        let (r, info) = unsafe {
            let mut info: libc::pidfd_info = std::mem::zeroed();
            info.mask = u64::from(libc::PIDFD_INFO_EXIT);
            let r = libc::ioctl(fd.as_raw_fd(), libc::PIDFD_GET_INFO, &raw mut info);
            (r, info)
        };
        if r != 0 {
            let e = io::Error::last_os_error();
            return Err(match e.raw_os_error() {
                Some(libc::ENOTTY | libc::EINVAL) => {
                    io::Error::new(io::ErrorKind::Unsupported, "PIDFD_GET_INFO unsupported")
                }
                _ => e,
            });
        }
        let exit = (info.mask & u64::from(libc::PIDFD_INFO_EXIT) != 0)
            .then(|| decode_wait_status(info.exit_code));
        Ok(PidfdInfo {
            pid: info.pid,
            ruid: info.ruid,
            exit,
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = fd;
        Err(io::Error::new(io::ErrorKind::Unsupported, "no pidfds"))
    }
}

/// A wait status as `waitpid` reports it (`exit_code` of `pidfd_info`).
/// `pidfd_info` is read on Linux only (unused on phones).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn decode_wait_status(s: i32) -> ExitStatus {
    let sig = s & 0x7f;
    if sig == 0 {
        ExitStatus {
            code: Some((s >> 8) & 0xff),
            signal: None,
        }
    } else if sig != 0x7f {
        ExitStatus {
            code: None,
            signal: Some(sig),
        }
    } else {
        ExitStatus {
            code: None,
            signal: None,
        }
    }
}

/// The process id a pidfd refers to, from `/proc/self/fdinfo` (Linux 5.3+;
/// works where `PIDFD_GET_INFO` does not). `None` when it has exited (the
/// kernel then reports -1) or cannot be told.
pub fn pidfd_pid(fd: BorrowedFd<'_>) -> Option<u32> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).ok()?;
    info.lines()
        .find_map(|l| l.strip_prefix("Pid:"))
        .and_then(|v| v.trim().parse::<i64>().ok())
        .and_then(|p| u32::try_from(p).ok())
        .filter(|&p| p > 0)
}

/// Waits for an adopted (not our child) process to exit, then reads its
/// status through the pidfd: unknown (`None` fields) when the kernel cannot
/// tell within [`EXIT_INFO_WAIT`] (module comment).
pub(crate) fn wait_adopted(fd: &OwnedFd) -> io::Result<ExitStatus> {
    loop {
        let mut p = [PollFd::new(fd, PollFlags::IN)];
        match rustix::event::poll(&mut p, None) {
            Ok(n) if n > 0 => break,
            Ok(_) | Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let until = Instant::now() + EXIT_INFO_WAIT;
    loop {
        match pidfd_info(fd.as_fd()) {
            Ok(PidfdInfo { exit: Some(s), .. }) => return Ok(s),
            Ok(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                return Ok(ExitStatus {
                    code: None,
                    signal: None,
                });
            }
        }
    }
}

/// `pidfd_send_signal(fd, sig, NULL, flags)`.
#[cfg(target_os = "linux")]
fn pidfd_signal(fd: BorrowedFd<'_>, sig: i32, flags: u32) -> io::Result<()> {
    // SAFETY: the system call takes a descriptor, a signal number, a
    // `siginfo_t` pointer that may be null (the kernel then fills in a
    // `SI_USER` siginfo itself) and integer flags; it touches no memory of
    // ours. `syscall` is a thin variadic wrapper; every argument is passed
    // as a machine word of the right width.
    let r = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            libc::c_long::from(fd.as_raw_fd()),
            libc::c_long::from(sig),
            std::ptr::null::<libc::siginfo_t>(),
            libc::c_long::from(flags),
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The hang-up of [`Control::terminate`] for an adopted process: SIGHUP then
/// SIGCONT to its process group through the pidfd, and to the terminal's
/// foreground group (`foreground`) when that differs. Nothing once the
/// pidfd says the process exited.
pub(crate) fn hang_up_adopted(p: &Process, foreground: Option<Pid>) {
    let mut reaped = super::lock(&p.reaped);
    let Some(fd) = &p.pidfd else { return };
    if *reaped || pidfd_exited(fd) {
        *reaped = true;
        return;
    }
    #[cfg(target_os = "linux")]
    {
        let mut by_pidfd = true;
        for sig in [libc::SIGHUP, libc::SIGCONT] {
            if pidfd_signal(fd.as_fd(), sig, libc::PIDFD_SIGNAL_PROCESS_GROUP).is_err() {
                by_pidfd = false;
            }
        }
        if !by_pidfd {
            // Before Linux 6.9: by number, the pidfd having just said the
            // process (a session and group leader) is alive.
            let _ = rustix::process::kill_process_group(p.pid, rustix::process::Signal::HUP);
            let _ = rustix::process::kill_process_group(p.pid, rustix::process::Signal::CONT);
        }
    }
    if let Some(group) = foreground.filter(|&g| g != p.pid) {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::HUP);
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::CONT);
    }
}

// --------------------------------------------------------- hand-over of a PTY

/// A running PTY's descriptors as one daemon hands them to the next
/// (remote-sessions 4.4). Dropping it closes them; the program goes on.
#[derive(Debug)]
pub struct PtyHandover {
    /// A duplicate of the PTY master (the same open file description).
    pub master: OwnedFd,
    /// The child's pidfd.
    pub pidfd: OwnedFd,
    /// The child's process id.
    pub pid: u32,
}

pub(crate) fn handover(c: &Control) -> Result<PtyHandover, PtyError> {
    let unsupported = || PtyError::Unsupported("live upgrade needs pidfds (Linux 5.3 or later)");
    let master = super::lock(&c.master);
    let Some(m) = master.as_ref() else {
        return Err(PtyError::Io(io::Error::new(
            io::ErrorKind::NotConnected,
            "the pseudoterminal has been closed",
        )));
    };
    let exited = || PtyError::Io(io::Error::other("the program has exited"));
    let pidfd = match &c.process.pidfd {
        Some(fd) => fd.try_clone().map_err(PtyError::Io)?,
        None => {
            // Our child: opened under the reap lock while it is not reaped,
            // so the id still names it (a zombie at worst, refused below).
            let reaped = super::lock(&c.process.reaped);
            if *reaped {
                return Err(exited());
            }
            open_pidfd(c.process.pid).ok_or_else(unsupported)?
        }
    };
    if pidfd_exited(&pidfd) {
        return Err(exited());
    }
    Ok(PtyHandover {
        master: m.try_clone().map_err(PtyError::Io)?,
        pidfd,
        pid: c.process.pid.as_raw_nonzero().get().unsigned_abs(),
    })
}

pub(crate) fn release(c: &Control) {
    c.process.released.store(true, Ordering::Release);
}

/// Builds a [`crate::Pty`] over a PTY another process started and handed
/// over (Linux only). Checks that the pidfd names `h.pid`, that the process
/// is alive and that it runs as our real user; the master must be a
/// terminal. Waiting uses the pidfd; the process is never reaped here.
pub(crate) fn adopt(h: PtyHandover) -> Result<crate::Pty, PtyError> {
    if !cfg!(target_os = "linux") {
        return Err(PtyError::Unsupported("live upgrade is Linux only"));
    }
    let bad = |m: &str| PtyError::Io(io::Error::new(io::ErrorKind::InvalidData, m.to_owned()));
    if !rustix::termios::isatty(&h.master) {
        return Err(bad("the handed master is not a terminal"));
    }
    match pidfd_pid(h.pidfd.as_fd()) {
        Some(p) if p == h.pid => {}
        Some(_) => return Err(bad("the pidfd names another process")),
        None => return Err(bad("the handed process has exited or is not a pidfd")),
    }
    let uid = rustix::process::getuid().as_raw();
    match pidfd_info(h.pidfd.as_fd()) {
        Ok(i) if i.pid != h.pid || i.ruid != uid => {
            return Err(bad("the handed process is not ours"));
        }
        Ok(_) => {}
        // Before 6.13: the owner from `/proc` (the pidfd pins the struct
        // pid, and its fdinfo named this pid just above).
        Err(_) => {
            let status = std::fs::read_to_string(format!("/proc/{}/status", h.pid))
                .map_err(|_| bad("the handed process has exited"))?;
            let ruid = status
                .lines()
                .find_map(|l| l.strip_prefix("Uid:"))
                .and_then(|v| v.split_whitespace().next())
                .and_then(|v| v.parse::<u32>().ok());
            if ruid != Some(uid) {
                return Err(bad("the handed process is not ours"));
            }
        }
    }
    let pid = i32::try_from(h.pid)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| bad("invalid process id"))?;
    let dup = |fd: &OwnedFd| fd.try_clone().map_err(PtyError::Io);
    let reader_fd = dup(&h.master)?;
    let writer_fd = dup(&h.master)?;
    let process = Arc::new(Process {
        pid,
        reaped: Mutex::new(false),
        pidfd: Some(h.pidfd),
        parent: false,
        released: AtomicBool::new(false),
    });
    Ok(crate::Pty {
        reader: crate::PtyReader {
            inner: Reader { fd: reader_fd },
        },
        writer: crate::PtyWriter {
            inner: Writer { fd: writer_fd },
        },
        control: crate::PtyControl {
            inner: Control {
                master: Mutex::new(Some(h.master)),
                process: Arc::clone(&process),
            },
        },
        child: crate::Child {
            inner: Child {
                process,
                status: None,
            },
        },
    })
}

// ------------------------------------------------------------ gated master I/O

/// Makes gated reads and writes of a PTY return [`Gated::Paused`] instead of
/// touching the master, so a daemon can stop reading a pane after the
/// current chunk and know that nothing more is read (live upgrade). An
/// `eventfd` wakes a reader or writer blocked in `poll`.
#[derive(Debug)]
pub struct Gate {
    paused: AtomicBool,
    /// Linux: an `eventfd`; elsewhere `None` and the wait polls every
    /// 50 ms.
    wake: Option<OwnedFd>,
}

/// The outcome of a gated read or write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gated {
    /// Bytes read (0: end of output) or written.
    Done(usize),
    /// The gate is closed; nothing was read or written.
    Paused,
}

impl Gate {
    /// An open gate.
    pub fn new() -> io::Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let wake = Some(rustix::event::eventfd(
            0,
            rustix::event::EventfdFlags::CLOEXEC | rustix::event::EventfdFlags::NONBLOCK,
        )?);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let wake = None;
        Ok(Self {
            paused: AtomicBool::new(false),
            wake,
        })
    }

    /// Closes the gate: a gated call in progress returns
    /// [`Gated::Paused`] after the transfer it is doing, later ones at once.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::Release);
        if let Some(w) = &self.wake {
            let _ = rustix::io::write(w, &1u64.to_ne_bytes());
        }
    }

    /// Opens the gate again.
    pub fn resume(&self) {
        self.paused.store(false, Ordering::Release);
        self.drain();
    }

    fn drain(&self) {
        if let Some(w) = &self.wake {
            let mut b = [0u8; 8];
            let _ = rustix::io::read(w, &mut b);
        }
    }

    /// Whether the gate is closed.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Waits until `fd` is ready for `what` or the gate closes; `true` when
    /// the descriptor is ready.
    fn wait(&self, fd: BorrowedFd<'_>, what: PollFlags) -> io::Result<bool> {
        loop {
            if self.is_paused() {
                return Ok(false);
            }
            let tick = rustix::event::Timespec {
                tv_sec: 0,
                tv_nsec: 50_000_000,
            };
            let ready = match &self.wake {
                Some(w) => {
                    let mut p = [PollFd::new(&fd, what), PollFd::new(w, PollFlags::IN)];
                    match rustix::event::poll(&mut p, None) {
                        Ok(_) => {}
                        Err(Errno::INTR) => continue,
                        Err(e) => return Err(e.into()),
                    }
                    !p[0].revents().is_empty()
                }
                None => {
                    let mut p = [PollFd::new(&fd, what)];
                    match rustix::event::poll(&mut p, Some(&tick)) {
                        Ok(_) => {}
                        Err(Errno::INTR) => continue,
                        Err(e) => return Err(e.into()),
                    }
                    !p[0].revents().is_empty()
                }
            };
            if self.is_paused() {
                return Ok(false);
            }
            if ready {
                return Ok(true);
            }
            // A stale wake of an earlier pause: drain it and wait again.
            self.drain();
        }
    }
}

/// Makes the master non-blocking (shared by every duplicate, also those in
/// another process after a hand-over); plain reads and writes then wait in
/// `poll` themselves.
pub(crate) fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    let flags = rustix::fs::fcntl_getfl(fd)?;
    rustix::fs::fcntl_setfl(fd, flags | rustix::fs::OFlags::NONBLOCK)?;
    Ok(())
}

pub(crate) fn read_gated(r: &Reader, buf: &mut [u8], gate: &Gate) -> io::Result<Gated> {
    loop {
        // The gate is looked at before every read; the wait in `poll` is
        // only for a master with nothing to read, so a program that writes
        // without a pause costs one system call per read. The master must
        // be non-blocking (`set_nonblocking`): a blocking read would not
        // see the gate close.
        if gate.is_paused() {
            return Ok(Gated::Paused);
        }
        match rustix::io::read(r.fd(), &mut *buf) {
            Ok(n) => return Ok(Gated::Done(n)),
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => {
                if !gate.wait(r.fd(), PollFlags::IN)? {
                    return Ok(Gated::Paused);
                }
            }
            Err(Errno::IO) => return Ok(Gated::Done(0)),
            Err(e) => return Err(e.into()),
        }
    }
}

pub(crate) fn write_gated(w: &Writer, buf: &[u8], gate: &Gate) -> io::Result<Gated> {
    loop {
        if !gate.wait(w.fd(), PollFlags::OUT)? {
            return Ok(Gated::Paused);
        }
        match rustix::io::write(w.fd(), buf) {
            Ok(n) => return Ok(Gated::Done(n)),
            Err(Errno::INTR | Errno::AGAIN) => {}
            Err(Errno::IO) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "the program closed its terminal",
                ));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

// ------------------------------------------------------- descriptor passing

/// The most descriptors one [`send_fds`] or [`recv_fds`] carries.
pub const MAX_FDS: usize = 4;

/// Sends `bytes` on a stream socket with `fds` attached to the first byte
/// (`SCM_RIGHTS`). The whole buffer is sent.
#[cfg(not(target_vendor = "apple"))]
pub fn send_fds(sock: &UnixStream, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<()> {
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
    use std::io::IoSlice;
    use std::mem::MaybeUninit;
    if fds.len() > MAX_FDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "too many descriptors",
        ));
    }
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "nothing to send",
        ));
    }
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
        return Err(io::Error::other("ancillary buffer too small"));
    }
    let mut sent = loop {
        match rustix::net::sendmsg(
            sock,
            &[IoSlice::new(bytes)],
            &mut control,
            SendFlags::NOSIGNAL,
        ) {
            Ok(n) => break n,
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    };
    while sent < bytes.len() {
        match rustix::net::send(sock, &bytes[sent..], SendFlags::NOSIGNAL) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => sent += n,
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Receives up to `buf.len()` bytes and any descriptors attached to them
/// (appended to `fds`; more than [`MAX_FDS`] in one message, or ancillary
/// data that is not `SCM_RIGHTS`, is an error, and every descriptor that
/// arrived is closed). Received descriptors are close-on-exec. `Ok(0)` at
/// end of stream.
#[cfg(not(target_vendor = "apple"))]
pub fn recv_fds(sock: &UnixStream, buf: &mut [u8], fds: &mut Vec<OwnedFd>) -> io::Result<usize> {
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags};
    use std::io::IoSliceMut;
    use std::mem::MaybeUninit;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let msg = loop {
        match rustix::net::recvmsg(
            sock,
            &mut [IoSliceMut::new(buf)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        ) {
            Ok(m) => break m,
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    };
    let mut got = Vec::new();
    let mut foreign = false;
    for m in control.drain() {
        match m {
            RecvAncillaryMessage::ScmRights(it) => got.extend(it),
            _ => foreign = true,
        }
    }
    if msg.flags.contains(ReturnFlags::CTRUNC) || foreign || got.len() > MAX_FDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected ancillary data on the hand-over channel",
        ));
    }
    fds.extend(got);
    Ok(msg.bytes)
}

/// Apple targets have neither `MSG_NOSIGNAL` nor `MSG_CMSG_CLOEXEC`, and
/// nothing hands panes over there (the iOS library only type-checks this
/// crate, mobile spec 19.5): the call reports "unsupported", as
/// [`peer_cred`] does off Linux.
#[cfg(target_vendor = "apple")]
pub fn send_fds(sock: &UnixStream, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<()> {
    let _ = (sock, bytes, fds, MAX_FDS);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no descriptor hand-over on this platform",
    ))
}

/// See the Apple [`send_fds`].
#[cfg(target_vendor = "apple")]
pub fn recv_fds(sock: &UnixStream, buf: &mut [u8], fds: &mut Vec<OwnedFd>) -> io::Result<usize> {
    let _ = (sock, buf, fds);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no descriptor hand-over on this platform",
    ))
}

/// The peer credentials of a Unix socket (`SO_PEERCRED`). For a
/// `socketpair` both ends report the process that created the pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerCred {
    /// Process id.
    pub pid: u32,
    /// Effective uid.
    pub uid: u32,
}

/// [`PeerCred`] of `sock`.
pub fn peer_cred(sock: &UnixStream) -> io::Result<PeerCred> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let c = rustix::net::sockopt::socket_peercred(sock)?;
        Ok(PeerCred {
            pid: c.pid.as_raw_nonzero().get().unsigned_abs(),
            uid: c.uid.as_raw(),
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = sock;
        Err(io::Error::new(io::ErrorKind::Unsupported, "no SO_PEERCRED"))
    }
}

// ------------------------------------------------- the new daemon's channel

/// The descriptor number the hand-over channel has in the new daemon.
pub const CHANNEL_FD: RawFd = 3;

/// Starts `cmd` with `channel` as its descriptor [`CHANNEL_FD`] (the only
/// descriptor above 2 it inherits; everything else is close-on-exec), an
/// empty signal mask and default signal dispositions. Returns the child.
pub fn spawn_with_channel(
    cmd: &mut std::process::Command,
    channel: &OwnedFd,
) -> io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    let raw = channel.as_raw_fd();
    let child_setup = move || -> io::Result<()> {
        // SAFETY: `raw` is open in the child (the parent holds `channel`
        // for the whole `spawn` call, and `fork` copies the table);
        // `BorrowedFd` only names it for the next calls.
        let from = unsafe { BorrowedFd::borrow_raw(raw) };
        if raw == CHANNEL_FD {
            // `dup2` onto itself would keep close-on-exec set.
            rustix::io::fcntl_setfd(from, rustix::io::FdFlags::empty())?;
        } else {
            // SAFETY: descriptor 3 in the child is either unused or one of
            // the parent's (close-on-exec) descriptors that nothing in the
            // child uses: only `exec` follows this hook. `dup2` replaces
            // it atomically and leaves the new one without close-on-exec.
            let mut target = unsafe { OwnedFd::from_raw_fd(CHANNEL_FD) };
            let r = rustix::io::dup2(from, &mut target);
            // Ownership ends here: the descriptor must stay open for exec.
            std::mem::forget(target);
            r?;
        }
        super::reset_signals()?;
        super::cloexec_from(4)?;
        Ok(())
    };
    // SAFETY: `pre_exec` requires async-signal-safe work only: `child_setup`
    // makes raw system calls (`fcntl`, `dup2`, `sigprocmask`, `sigaction`,
    // `close_range`), does not allocate (errors are `Os` variants) and
    // takes no lock; it captures one integer.
    unsafe {
        cmd.pre_exec(child_setup);
    }
    cmd.spawn()
}

/// Takes descriptor [`CHANNEL_FD`] as the hand-over channel of a daemon
/// started with `--take-over`: it must be an open Unix stream socket. It is
/// made close-on-exec at once. Call before anything else opens a file.
pub fn claim_channel() -> io::Result<UnixStream> {
    // SAFETY: descriptor 3 is only named here; nothing is done with it
    // until the checks below pass.
    let fd = unsafe { BorrowedFd::borrow_raw(CHANNEL_FD) };
    let st = rustix::fs::fstat(fd)
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "no hand-over channel on fd 3"))?;
    if rustix::fs::FileType::from_raw_mode(st.st_mode) != rustix::fs::FileType::Socket {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fd 3 is not a socket",
        ));
    }
    rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)?;
    let ty = rustix::net::sockopt::socket_type(fd)?;
    if ty != rustix::net::SocketType::STREAM {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fd 3 is not a stream socket",
        ));
    }
    // SAFETY: descriptor 3 is open (fstat succeeded), was inherited by this
    // process at exec and is owned by nothing else in it (the daemon calls
    // this first, before opening any file); from here the `UnixStream`
    // owns it and closes it once.
    Ok(unsafe { UnixStream::from_raw_fd(CHANNEL_FD) })
}
