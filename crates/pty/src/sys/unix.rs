//! Unix PTY (renderer spec section 8.2). Allowed to use `unsafe`.
//!
//! - Master: `openpt(RDWR | NOCTTY | CLOEXEC)` (macOS: `/dev/ptmx` opened
//!   with those flags, `open_master`), `grantpt`, `unlockpt`. The
//!   slave is opened with `O_NOCTTY | O_CLOEXEC`, on Linux through
//!   `TIOCGPTPEER` (no path lookup, so no race on the `/dev/pts` name),
//!   elsewhere and as a fallback through `ptsname`. Size via
//!   `tcsetwinsize`; `IUTF8` is set on Linux and macOS so cooked-mode line
//!   editing erases whole UTF-8 characters (macOS defines it in
//!   `<sys/termios.h>` as `0x00004000`, the value `libc` carries for Apple
//!   targets).
//! - Child: `std::process::Command` with the slave as stdio and a `pre_exec`
//!   hook ([`child_setup`]) that runs between `fork` and `exec`: `setsid`,
//!   `TIOCSCTTY` on fd 0, empty signal mask, ignored signals back to the
//!   default, and close-on-exec on every descriptor above 2.
//! - Reader, writer and control each own a duplicate of the master, so the
//!   reader can block in `read` while the UI thread resizes.
//! - Exit: the child is waited for with `waitid(WNOWAIT)` first and reaped
//!   under a lock afterwards, so [`Control::terminate`] never signals a
//!   process id that has been reaped and possibly reused.
//! - Live upgrade (Linux and macOS, remote-sessions 4.4): when a PTY is
//!   handed over, what names its child beside the id is taken under the
//!   reap lock with the child not yet reaped (we are its parent, so the id
//!   cannot have been reused): a pidfd on Linux, the start time on macOS;
//!   no pane holds either otherwise. A PTY handed to another process is
//!   *adopted* there (`sys::handover`): that process is not the child's
//!   parent, so it waits on a process watch (the pidfd, or a kqueue) and
//!   reads the exit status from it. A handed-over [`Control`] is
//!   *released*: it never signals the child again.

#![allow(unsafe_code)]

use std::ffi::OsString;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rustix::io::Errno;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, WaitOptions, WaitStatus};
use rustix::pty::OpenptFlags;
use rustix::termios::Winsize;

use crate::{ExitStatus, PtyBackend, PtyError, SpawnOptions, WinSize};

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Output side: a duplicate of the master.
#[derive(Debug)]
pub(crate) struct Reader {
    pub(crate) fd: OwnedFd,
}

impl Reader {
    pub(crate) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match rustix::io::read(&self.fd, &mut *buf) {
                Ok(n) => return Ok(n),
                Err(Errno::INTR) => {}
                // Linux reports a closed slave side as EIO on the master.
                Err(Errno::IO) => return Ok(0),
                // The master is non-blocking once a pane uses gated reads
                // (`PtyReader::read_gated`); the flag is shared by every
                // duplicate, so a plain read waits for data itself.
                Err(Errno::AGAIN) => wait_ready(&self.fd, rustix::event::PollFlags::IN)?,
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub(crate) fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// Blocks until `fd` is ready for `what` (a non-blocking master read or
/// written outside the gated calls).
fn wait_ready(fd: &OwnedFd, what: rustix::event::PollFlags) -> io::Result<()> {
    let mut p = [rustix::event::PollFd::new(fd, what)];
    match rustix::event::poll(&mut p, None) {
        Ok(_) | Err(Errno::INTR) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Input side: a duplicate of the master.
#[derive(Debug)]
pub(crate) struct Writer {
    pub(crate) fd: OwnedFd,
}

impl Writer {
    pub(crate) fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            match rustix::io::write(&self.fd, buf) {
                Ok(n) => return Ok(n),
                Err(Errno::INTR) => {}
                Err(Errno::IO) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "the program closed its terminal",
                    ));
                }
                Err(Errno::AGAIN) => wait_ready(&self.fd, rustix::event::PollFlags::OUT)?,
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub(crate) fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// The terminal's echo flags and characters: `tcgetattr` on the master
    /// reports the slave's (Linux: the kernel's ioctl swaps in the slave for
    /// a master; seen on Linux and on macOS 15 at every step of `stty
    /// -echo`, `-icanon`, `-echoctl`). `None` when the read fails: macOS
    /// answers `ENOTTY` until the slave has been opened, so a caller keeps
    /// the last flags it read.
    pub(crate) fn echo_modes(&self) -> Option<crate::EchoModes> {
        rustix::termios::tcgetattr(&self.fd)
            .ok()
            .map(|t| echo_modes_of(&t))
    }

    /// Output the program wrote that nobody read yet: `FIONREAD` on the
    /// master (Linux). `None` on Apple systems, where `FIONREAD` on a
    /// master answers 0 while output waits (seen on macOS 15 with 10 bytes
    /// unread), so a reader there counts the bytes it read itself.
    pub(crate) fn unread_output(&self) -> Option<u32> {
        #[cfg(target_vendor = "apple")]
        {
            let _ = self;
            None
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            rustix::io::ioctl_fionread(&self.fd)
                .ok()
                .and_then(|n| u32::try_from(n).ok())
        }
    }
}

/// The echo settings of `t` in the form every system shares. A special
/// character set to `_POSIX_VDISABLE` (0 on Linux, `0xff` on macOS) is off.
fn echo_modes_of(t: &rustix::termios::Termios) -> crate::EchoModes {
    use rustix::termios::{InputModes as I, LocalModes as L, OutputModes as O, SpecialCodeIndex};
    let (l, i, o) = (t.local_modes, t.input_modes, t.output_modes);
    let cc = |at: SpecialCodeIndex| {
        let c = t.special_codes[at];
        (c != libc::_POSIX_VDISABLE).then_some(c)
    };
    crate::EchoModes {
        echo: l.contains(L::ECHO),
        echoe: l.contains(L::ECHOE),
        echok: l.contains(L::ECHOK),
        echoke: l.contains(L::ECHOKE),
        echonl: l.contains(L::ECHONL),
        echoctl: l.contains(L::ECHOCTL),
        echoprt: l.contains(L::ECHOPRT),
        icanon: l.contains(L::ICANON),
        isig: l.contains(L::ISIG),
        iexten: l.contains(L::IEXTEN),
        noflsh: l.contains(L::NOFLSH),
        icrnl: i.contains(I::ICRNL),
        inlcr: i.contains(I::INLCR),
        igncr: i.contains(I::IGNCR),
        ixon: i.contains(I::IXON),
        iutf8: i.contains(I::IUTF8),
        opost: o.contains(O::OPOST),
        onlcr: o.contains(O::ONLCR),
        verase: cc(SpecialCodeIndex::VERASE),
        vkill: cc(SpecialCodeIndex::VKILL),
        vwerase: cc(SpecialCodeIndex::VWERASE),
        vreprint: cc(SpecialCodeIndex::VREPRINT),
        vlnext: cc(SpecialCodeIndex::VLNEXT),
        vintr: cc(SpecialCodeIndex::VINTR),
        vquit: cc(SpecialCodeIndex::VQUIT),
        vsusp: cc(SpecialCodeIndex::VSUSP),
        veof: cc(SpecialCodeIndex::VEOF),
        vstart: cc(SpecialCodeIndex::VSTART),
        vstop: cc(SpecialCodeIndex::VSTOP),
    }
}

/// The child's process id and whether it has been reaped. The flag is
/// only set while holding the lock, and signals are only sent while holding
/// it with the flag clear, so a reaped (and possibly reused) id is never
/// signalled.
#[derive(Debug)]
pub(crate) struct Process {
    pub(crate) pid: Pid,
    /// Reaped by us (parent), or, for an adopted process, seen to exit (its
    /// watch fired): its id may be reused and is never signalled again.
    pub(crate) reaped: Mutex<bool>,
    /// The exit watch of an adopted process (Linux: the pidfd received
    /// with its PTY; macOS: a kqueue registered when it was adopted). A
    /// spawned child has none.
    pub(crate) watch: Option<super::handover::ProcWatch>,
    /// macOS: the start time an adopted process was adopted with, which
    /// names it beside its id. `None` for a spawned child and on Linux.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) started_us: Option<u64>,
    /// Whether this process is the child's parent and reaps it with
    /// `waitpid`; `false` for a PTY adopted at a live upgrade.
    pub(crate) parent: bool,
    /// Handed over to another process: never signalled from here again.
    pub(crate) released: AtomicBool,
}

impl Process {
    fn spawned(pid: Pid) -> Self {
        Self {
            pid,
            reaped: Mutex::new(false),
            watch: None,
            started_us: None,
            parent: true,
            released: AtomicBool::new(false),
        }
    }

    /// Blocks until the child has exited; reaps it when we are its parent.
    /// An adopted process's status comes from its watch (both fields
    /// `None` when the system cannot tell, remote-sessions 4.4).
    fn wait_exit(&self) -> io::Result<ExitStatus> {
        if !self.parent {
            let Some(w) = &self.watch else {
                return Err(io::Error::other("an adopted process without a watch"));
            };
            let status = super::handover::wait_adopted(w)?;
            *lock(&self.reaped) = true;
            return Ok(status);
        }
        let status = self.reap()?;
        Ok(ExitStatus {
            code: status.exit_status(),
            signal: status.terminating_signal(),
        })
    }

    /// Blocks until the child has exited, then reaps it.
    fn reap(&self) -> io::Result<WaitStatus> {
        // Wait without reaping: the id stays reserved (a zombie) until the
        // reap below, which happens under the lock.
        loop {
            match rustix::process::waitid(
                WaitId::Pid(self.pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            ) {
                Ok(_) => break,
                Err(Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
        let mut reaped = lock(&self.reaped);
        loop {
            match rustix::process::waitpid(Some(self.pid), WaitOptions::empty()) {
                Ok(Some((_, status))) => {
                    *reaped = true;
                    return Ok(status);
                }
                Ok(None) | Err(Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Reaps the child if it has already exited.
    fn try_reap(&self) -> bool {
        let mut reaped = lock(&self.reaped);
        if *reaped {
            return true;
        }
        if !self.parent {
            *reaped = self
                .watch
                .as_ref()
                .is_none_or(super::handover::ProcWatch::exited);
            return *reaped;
        }
        if let Ok(Some(_)) = rustix::process::waitpid(Some(self.pid), WaitOptions::NOHANG) {
            *reaped = true;
        }
        *reaped
    }
}

/// Resize and hang-up: a duplicate of the master plus the child's id.
#[derive(Debug)]
pub(crate) struct Control {
    pub(crate) master: Mutex<Option<OwnedFd>>,
    pub(crate) process: Arc<Process>,
}

impl Control {
    pub(crate) fn resize(&self, size: WinSize) -> Result<(), PtyError> {
        let master = lock(&self.master);
        let Some(fd) = master.as_ref() else {
            return Err(PtyError::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                "the pseudoterminal has been closed",
            )));
        };
        rustix::termios::tcsetwinsize(fd, winsize(size)).map_err(|e| PtyError::Io(e.into()))
    }

    pub(crate) fn terminate(&self) {
        let master = lock(&self.master).take();
        if self.process.released.load(Ordering::Acquire) {
            // Handed over (live upgrade): another daemon owns the child.
            return;
        }
        if !self.process.parent {
            // Not our child: its id is only known to be its own until its
            // watch reports the exit, so the hang-up goes through the watch.
            let foreground = master
                .as_ref()
                .and_then(|fd| rustix::termios::tcgetpgrp(fd).ok());
            super::handover::hang_up_adopted(&self.process, foreground);
            return;
        }
        let reaped = lock(&self.process.reaped);
        if !*reaped {
            let pid = self.process.pid;
            // The child is a session leader, so its process group id is
            // its pid. A job-control shell runs the foreground job in a
            // group of its own; hang that one up too, as the kernel would
            // when the terminal goes away. SIGCONT wakes stopped groups so
            // they see the hang-up.
            let foreground = master
                .as_ref()
                .and_then(|fd| rustix::termios::tcgetpgrp(fd).ok())
                .filter(|&group| group != pid);
            for group in [Some(pid), foreground].into_iter().flatten() {
                let _ = rustix::process::kill_process_group(group, Signal::HUP);
                let _ = rustix::process::kill_process_group(group, Signal::CONT);
            }
        }
        drop(reaped);
        drop(master);
    }

    pub(crate) fn backend(&self) -> PtyBackend {
        PtyBackend::Unix
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// The child process.
#[derive(Debug)]
pub(crate) struct Child {
    pub(crate) process: Arc<Process>,
    pub(crate) status: Option<ExitStatus>,
}

impl Child {
    pub(crate) fn id(&self) -> u32 {
        self.process.pid.as_raw_nonzero().get().unsigned_abs()
    }

    pub(crate) fn wait(&mut self) -> Result<ExitStatus, PtyError> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        let status = self.process.wait_exit().map_err(PtyError::Io)?;
        self.status = Some(status);
        Ok(status)
    }
}

impl Drop for Child {
    /// A child dropped without [`Child::wait`] is reaped now if it has
    /// exited, else by a short-lived background thread when it does, so no
    /// zombie is left behind.
    fn drop(&mut self) {
        if self.status.is_some() || self.process.try_reap() || !self.process.parent {
            // An adopted child is reaped by its parent (or init).
            return;
        }
        let process = Arc::clone(&self.process);
        let _ = std::thread::Builder::new()
            .name("pty-reaper".into())
            .spawn(move || {
                let _ = process.reap();
            });
    }
}

fn winsize(size: WinSize) -> Winsize {
    Winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: size.pixel_width,
        ws_ypixel: size.pixel_height,
    }
}

/// Opens a master and its slave, both close-on-exec, at `size`.
fn open_pty(size: WinSize) -> io::Result<(OwnedFd, OwnedFd)> {
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd"
    ))]
    let master =
        rustix::pty::openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd"
    )))]
    let master = open_master()?;
    rustix::pty::grantpt(&master)?;
    rustix::pty::unlockpt(&master)?;
    let slave = open_slave(&master)?;
    rustix::termios::tcsetwinsize(&master, winsize(size))?;
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    {
        let mut termios = rustix::termios::tcgetattr(&slave)?;
        termios.input_modes |= rustix::termios::InputModes::IUTF8;
        rustix::termios::tcsetattr(&slave, rustix::termios::OptionalActions::Now, &termios)?;
    }
    Ok((master, slave))
}

/// The master where `posix_openpt` takes no `O_CLOEXEC` (POSIX lists only
/// `O_RDWR` and `O_NOCTTY` for it; rustix passes `CLOEXEC` on to it only on
/// Linux, FreeBSD and NetBSD). On macOS the master is opened from the
/// clone device `/dev/ptmx` with `O_CLOEXEC`, so that no program another
/// thread starts in the same instant can inherit it: a master copy left
/// open in another program would keep the terminal from ever hanging up.
/// That `posix_openpt` on macOS is this same `open` of `/dev/ptmx` is from
/// memory of Apple's C library, not checked against its source here; if
/// the device cannot be opened so, the master comes from `posix_openpt`
/// and is marked close-on-exec right after (the earlier behaviour).
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "netbsd"
)))]
fn open_master() -> io::Result<OwnedFd> {
    #[cfg(target_os = "macos")]
    {
        use rustix::fs::{Mode, OFlags};
        let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
        if let Ok(fd) = rustix::fs::open(c"/dev/ptmx", flags, Mode::empty()) {
            return Ok(fd);
        }
    }
    let fd = rustix::pty::openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
    Ok(fd)
}

fn open_slave(master: &OwnedFd) -> io::Result<OwnedFd> {
    // rustix exposes `TIOCGPTPEER` on Linux only; Android takes `ptsname`
    // below (mobile spec 19.5: nothing spawns panes on a phone, this only
    // keeps the crate compiling there).
    #[cfg(target_os = "linux")]
    if let Ok(slave) = rustix::pty::ioctl_tiocgptpeer(
        master,
        OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC,
    ) {
        return Ok(slave);
    }
    use rustix::fs::{Mode, OFlags};
    let name = rustix::pty::ptsname(master, Vec::new())?;
    Ok(rustix::fs::open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

/// `-<basename>`: the login-shell convention for `argv[0]`.
fn login_argv0(program: &OsString) -> OsString {
    let bytes = program.as_bytes();
    let base = bytes.rsplit(|&b| b == b'/').next().unwrap_or(bytes);
    let mut argv0 = Vec::with_capacity(base.len() + 1);
    argv0.push(b'-');
    argv0.extend_from_slice(base);
    OsString::from_vec(argv0)
}

pub(crate) fn spawn(options: &SpawnOptions) -> Result<crate::Pty, PtyError> {
    let command = &options.command;
    let (master, slave) = open_pty(options.size).map_err(PtyError::Open)?;
    // Duplicate everything before the child exists, so no failure after
    // `spawn` leaves a running child without handles.
    let dup = |fd: &OwnedFd| fd.try_clone().map_err(PtyError::Open);
    let reader_fd = dup(&master)?;
    let writer_fd = dup(&master)?;
    let stdin = dup(&slave)?;
    let stdout = dup(&slave)?;
    let stderr = slave;

    let mut cmd = std::process::Command::new(&command.program);
    cmd.args(&command.args);
    if command.login {
        cmd.arg0(login_argv0(&command.program));
    }
    if let Some(cwd) = &command.cwd {
        cmd.current_dir(cwd);
    }
    if !command.inherit_env {
        cmd.env_clear();
    }
    for (key, value) in &command.env {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        };
    }
    // The folder as it was asked for, in `PWD` (unless the command sets
    // that itself): a shell keeps it as its logical folder when it names
    // the folder it starts in, so `pwd` prints the path that was asked
    // for, not the path with links resolved (on macOS `/tmp` is a link to
    // `/private/tmp`), and a `PWD` inherited from whoever started this
    // process never stands for another folder.
    if let Some(cwd) = &command.cwd
        && cwd.is_absolute()
        && !command.env.iter().any(|(k, _)| k == "PWD")
    {
        cmd.env("PWD", cwd);
    }
    cmd.stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    // SAFETY: `pre_exec` requires the closure to be safe to run in the
    // forked child of a possibly multi-threaded parent, i.e. to use only
    // async-signal-safe operations. `child_setup` makes raw system calls
    // (rustix's direct syscalls and libc's thin syscall wrappers), touches
    // no lock, does not allocate (errors are `io::Error`s of the `Os`
    // variant, built from an errno without allocating) and captures nothing.
    unsafe {
        cmd.pre_exec(child_setup);
    }
    let spawned = cmd.spawn();
    // `cmd` holds the parent's copies of the slave; close them now so the
    // master sees EOF (EIO) once the child and its descendants close theirs.
    drop(cmd);
    let child = spawned.map_err(|source| PtyError::Spawn {
        program: command.program.clone(),
        source,
    })?;
    let raw = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
    // Dropping a std `Child` neither waits nor kills; waiting is ours.
    drop(child);
    let Some(pid) = raw else {
        return Err(PtyError::Io(io::Error::other("invalid child process id")));
    };

    let process = Arc::new(Process::spawned(pid));
    Ok(crate::Pty {
        reader: crate::PtyReader {
            inner: Reader { fd: reader_fd },
        },
        writer: crate::PtyWriter {
            inner: Writer { fd: writer_fd },
        },
        control: crate::PtyControl {
            inner: Control {
                master: Mutex::new(Some(master)),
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

/// Runs in the child between `fork` and `exec` (std has already put the
/// slave on fds 0, 1 and 2 and changed directory). Only async-signal-safe
/// operations: see the safety argument at the `pre_exec` call.
fn child_setup() -> io::Result<()> {
    // A new session without a controlling terminal ...
    rustix::process::setsid()?;
    // SAFETY: fd 0 is open for the duration of this call: std duplicated the
    // slave onto it before running this hook.
    let stdin = unsafe { BorrowedFd::borrow_raw(0) };
    // ... whose controlling terminal becomes the slave.
    rustix::process::ioctl_tiocsctty(stdin)?;
    reset_signals()?;
    cloexec_above_stdio()?;
    Ok(())
}

/// Empties the signal mask and returns every ignored signal to its default
/// disposition. Caught signals need nothing: `exec` resets them. Ignored
/// ones survive `exec`: the Rust runtime ignores `SIGPIPE`, and whoever
/// started us may have ignored others (`nohup` ignores `SIGHUP`).
pub(crate) fn reset_signals() -> io::Result<()> {
    // SAFETY: `sigset_t` is plain data and all-zero is a valid bit pattern;
    // `sigemptyset` initialises it; `sigprocmask` is async-signal-safe
    // (POSIX.1-2017, section 2.4.3) and only reads the set we pass.
    unsafe {
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        if libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // Signal numbers 1..=64 cover the standard and real-time signals on
    // every Unix we build for; numbers the C library reserves or the kernel
    // does not know fail with EINVAL and are skipped.
    for signal in 1..=64 {
        if signal == libc::SIGKILL || signal == libc::SIGSTOP {
            continue;
        }
        // SAFETY: `sigaction` is async-signal-safe; both structures are
        // plain data, zero-initialised and owned by this frame; the first
        // call only reads the current disposition.
        unsafe {
            let mut current: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut current) != 0 {
                reset_reserved_signal(signal);
                continue;
            }
            if current.sa_sigaction == libc::SIG_IGN {
                let mut default: libc::sigaction = std::mem::zeroed();
                default.sa_sigaction = libc::SIG_DFL;
                libc::sigemptyset(&mut default.sa_mask);
                libc::sigaction(signal, &default, std::ptr::null_mut());
            }
        }
    }
    Ok(())
}

/// glibc reserves the first real-time signals for itself (32 and 33:
/// thread cancellation and set*id broadcast) and its `sigaction` refuses
/// them with EINVAL, but an ignored disposition of them is still inherited
/// across `exec`. Observed: on an Ubuntu 6.8 kernel with Arch's glibc the
/// test process itself had signal 32 ignored (`SigIgn` 0x80001000, while
/// its parent cargo had only SIGPIPE), and every child then started with
/// it ignored. Resets such a signal to the default with the raw system
/// call. Only `exec` follows, which resets caught signals anyway, so the
/// default is what the program would have started with.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn reset_reserved_signal(signal: libc::c_int) {
    if !(32..=64).contains(&signal) {
        return;
    }
    /// The kernel's `struct sigaction` on x86_64 and aarch64 (handler,
    /// flags, restorer, 64-bit mask), not the C library's.
    #[repr(C)]
    struct KernelSigaction {
        handler: usize,
        flags: libc::c_ulong,
        restorer: usize,
        mask: u64,
    }
    let default = KernelSigaction {
        handler: libc::SIG_DFL,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    // SAFETY: `rt_sigaction` is a system call (async-signal-safe); the new
    // action is a valid kernel `struct sigaction` for these architectures
    // owned by this frame; the old action is not requested (null); the
    // size argument is the kernel's 8-byte signal set. Errors (a number
    // the kernel does not know) are ignored, as for the other signals.
    unsafe {
        libc::syscall(
            libc::SYS_rt_sigaction,
            libc::c_long::from(signal),
            &raw const default,
            std::ptr::null_mut::<KernelSigaction>(),
            8usize,
        );
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn reset_reserved_signal(_signal: libc::c_int) {}

/// Sets close-on-exec on every descriptor above 2, so the program inherits
/// only its stdio. Marking rather than closing keeps std's own
/// close-on-exec status pipe alive, which reports an `exec` failure (for
/// example a missing program) back to `spawn`.
fn cloexec_above_stdio() -> io::Result<()> {
    cloexec_from(3)
}

/// Sets close-on-exec on every descriptor numbered `first` or above (see
/// [`cloexec_above_stdio`]). Async-signal-safe.
///
/// - Linux: one `close_range(first, ~0, CLOSE_RANGE_CLOEXEC)` (Linux
///   man-pages `close_range(2)`: the flag since Linux 5.11), else the list
///   of open descriptors in `/proc/self/fd`.
/// - Android: that list.
/// - macOS: no such call exists (neither `close_range` nor `closefrom`;
///   the `libc` crate binds neither for Apple systems), so the kernel's
///   list of this process's open descriptors (`proc_pidinfo` with
///   `PROC_PIDLISTFDS`, `<libproc.h>` and `<sys/proc_info.h>`; Apple
///   publishes no manual page for it), one `fcntl` per open descriptor,
///   and the walk below only when the list may be cut short.
/// - Elsewhere: every number from `first` up to the open-file limit (at
///   most 65 536).
pub fn cloexec_from(first: u32) -> io::Result<()> {
    // Android's libc bindings lack `CLOSE_RANGE_CLOEXEC`: walk the
    // descriptor list there (mobile spec 19.5; no pane spawns on a phone).
    #[cfg(target_os = "android")]
    {
        cloexec_listed_descriptors(first)
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `close_range` (Linux 5.11+ for CLOSE_RANGE_CLOEXEC) takes
        // three integers and touches no memory; with CLOSE_RANGE_CLOEXEC it
        // only changes descriptor flags. `syscall` is a thin wrapper.
        let result = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                first as libc::c_uint,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        };
        if result == 0 {
            return Ok(());
        }
        cloexec_listed_descriptors(first)
    }
    #[cfg(target_os = "macos")]
    {
        if cloexec_listed_by_the_kernel(first) {
            return Ok(());
        }
        cloexec_up_to_the_limit(first);
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    {
        cloexec_up_to_the_limit(first);
        Ok(())
    }
}

/// Every descriptor number from `first` up to the open-file limit, at most
/// 65 536: a number that is not open fails harmlessly.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn cloexec_up_to_the_limit(first: u32) {
    let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile)
        .current
        .unwrap_or(65_536)
        .min(65_536);
    for fd in u64::from(first)..limit {
        let Ok(fd) = i32::try_from(fd) else { break };
        // SAFETY: setting a flag on a descriptor number that may be
        // closed is harmless (EBADF); nothing else uses it here.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let _ = rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC);
    }
}

/// macOS: closes every descriptor numbered `first` or above that the
/// kernel lists for this process (`proc_pidinfo` with `PROC_PIDLISTFDS`),
/// for a process that forks a child that never executes (where a
/// close-on-exec mark does nothing). Lists again afterwards and fails if
/// any is left. Allocates: not for use between `fork` and `exec`.
///
/// Only for a single-threaded process that owns no object on those
/// numbers (the plugin launcher before it opens anything).
#[cfg(target_os = "macos")]
pub fn close_from(first: u32) -> io::Result<()> {
    for _ in 0..2 {
        let open = listed_descriptors()?;
        let mut closed = false;
        for fd in open.into_iter().filter(|fd| *fd >= first) {
            let Ok(raw) = i32::try_from(fd) else { continue };
            // SAFETY: the number came from the kernel's list of this
            // process's open descriptors; the caller owns no object on it
            // (see above), so closing it invalidates nothing in use.
            unsafe { libc::close(raw) };
            closed = true;
        }
        if !closed {
            return Ok(());
        }
    }
    if listed_descriptors()?.into_iter().any(|fd| fd >= first) {
        return Err(io::Error::other(
            "inherited descriptors could not be closed",
        ));
    }
    Ok(())
}

/// Every open descriptor of this process, from the kernel's list, with a
/// buffer grown until the answer no longer fills it.
#[cfg(target_os = "macos")]
fn listed_descriptors() -> io::Result<Vec<u32>> {
    let pid = rustix::process::getpid().as_raw_nonzero().get();
    let mut cap = 1024usize;
    loop {
        let mut list = vec![
            libc::proc_fdinfo {
                proc_fd: 0,
                proc_fdtype: 0,
            };
            cap
        ];
        let size = std::mem::size_of_val(list.as_slice());
        let size = libc::c_int::try_from(size).map_err(|_| io::Error::other("too many"))?;
        // SAFETY: `list` holds `cap` plain-data entries, `size` bytes, and
        // outlives the call, which writes at most `size` bytes into it.
        let bytes = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                list.as_mut_ptr().cast(),
                size,
            )
        };
        let Ok(bytes) = usize::try_from(bytes) else {
            return Err(io::Error::last_os_error());
        };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        if bytes < size_of_list(cap) {
            let n = bytes / std::mem::size_of::<libc::proc_fdinfo>();
            return Ok(list[..n]
                .iter()
                .filter_map(|i| u32::try_from(i.proc_fd).ok())
                .collect());
        }
        if cap >= 1 << 20 {
            return Err(io::Error::other("the descriptor list does not end"));
        }
        cap *= 2;
    }
}

#[cfg(target_os = "macos")]
fn size_of_list(cap: usize) -> usize {
    cap * std::mem::size_of::<libc::proc_fdinfo>()
}

/// How many descriptors one `PROC_PIDLISTFDS` answer may hold here: 8 KiB
/// of stack (8 bytes each). A process with more falls back to the walk.
#[cfg(target_os = "macos")]
const LISTED_FDS: usize = 1024;

/// macOS: marks every descriptor from `first` up that the kernel lists for
/// this process. `false` when the list failed or may have been cut short
/// (it filled the buffer): the caller then walks every number.
#[cfg(target_os = "macos")]
fn cloexec_listed_by_the_kernel(first: u32) -> bool {
    let mut list = [libc::proc_fdinfo {
        proc_fd: 0,
        proc_fdtype: 0,
    }; LISTED_FDS];
    let size = std::mem::size_of_val(&list);
    let Ok(size) = libc::c_int::try_from(size) else {
        return false;
    };
    let pid = rustix::process::getpid().as_raw_nonzero().get();
    // SAFETY: `proc_pidinfo` writes at most `size` bytes into `list`, which
    // lives in this frame for the whole call and is `size` bytes long; the
    // structure is plain data (two integers) and every bit pattern is
    // valid. It returns the number of bytes written, or 0 or less on an
    // error. Between `fork` and `exec` it must not allocate or lock: it is
    // a thin wrapper of the `proc_info` system call that does neither (from
    // memory of Apple's published `libsyscall` source, not checked here;
    // Apple documents it as neither safe nor unsafe in a signal handler).
    let bytes = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            list.as_mut_ptr().cast(),
            size,
        )
    };
    let Ok(bytes) = usize::try_from(bytes) else {
        return false;
    };
    if bytes == 0 || bytes >= std::mem::size_of_val(&list) {
        return false;
    }
    let listed = bytes / std::mem::size_of::<libc::proc_fdinfo>();
    for info in &list[..listed] {
        let Ok(fd) = u32::try_from(info.proc_fd) else {
            continue;
        };
        if fd < first {
            continue;
        }
        // SAFETY: the number came from the kernel's list of our open
        // descriptors; setting a flag on one closed meanwhile is harmless.
        let fd = unsafe { BorrowedFd::borrow_raw(info.proc_fd) };
        let _ = rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC);
    }
    true
}

/// Fallback for kernels before 5.11: walk `/proc/self/fd` with a stack
/// buffer (`getdents64`, no allocation).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn cloexec_listed_descriptors(first: u32) -> io::Result<()> {
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd;

    use rustix::fs::{Mode, OFlags, RawDir};

    let dir = rustix::fs::open(
        c"/proc/self/fd",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut buf = [MaybeUninit::<u8>::uninit(); 1024];
    let mut entries = RawDir::new(dir.as_fd(), &mut buf);
    while let Some(entry) = entries.next() {
        let entry = entry?;
        let mut fd: i32 = 0;
        let mut digits = 0;
        for &b in entry.file_name().to_bytes() {
            if !b.is_ascii_digit() {
                digits = 0;
                break;
            }
            fd = fd.saturating_mul(10).saturating_add(i32::from(b - b'0'));
            digits += 1;
        }
        if digits == 0 || i64::from(fd) < i64::from(first) || fd == dir.as_raw_fd() {
            continue;
        }
        // SAFETY: the number came from the kernel's list of our open
        // descriptors; setting a flag on one closed meanwhile is harmless.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let _ = rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Command, ConptySource};

    fn options(program: &str, args: &[&str]) -> SpawnOptions {
        SpawnOptions {
            command: Command {
                program: program.into(),
                args: args.iter().map(OsString::from).collect(),
                inherit_env: true,
                ..Command::default()
            },
            size: WinSize {
                cols: 80,
                rows: 24,
                pixel_width: 800,
                pixel_height: 480,
            },
            conpty: ConptySource::Auto,
        }
    }

    fn run_to_end(options: &SpawnOptions) -> String {
        use std::io::Read;
        let pty = spawn(options).unwrap();
        let mut reader = pty.reader;
        let output = std::thread::spawn(move || {
            let mut out = Vec::new();
            reader.read_to_end(&mut out).unwrap();
            out
        });
        let mut child = pty.child;
        assert!(child.wait().unwrap().success());
        String::from_utf8(output.join().unwrap()).unwrap()
    }

    #[test]
    fn pixel_size_set_and_resized() {
        let pty = spawn(&options("sleep", &["1000"])).unwrap();
        let get = || {
            let master = lock(&pty.control.inner.master);
            rustix::termios::tcgetwinsize(master.as_ref().unwrap()).unwrap()
        };
        let initial = get();
        assert_eq!(
            (
                initial.ws_col,
                initial.ws_row,
                initial.ws_xpixel,
                initial.ws_ypixel
            ),
            (80, 24, 800, 480)
        );
        let size = WinSize {
            cols: 132,
            rows: 43,
            pixel_width: 1188,
            pixel_height: 903,
        };
        pty.control.resize(size).unwrap();
        let now = get();
        assert_eq!(
            (now.ws_col, now.ws_row, now.ws_xpixel, now.ws_ypixel),
            (132, 43, 1188, 903)
        );
        pty.control.terminate();
        let mut child = pty.child;
        assert_eq!(child.wait().unwrap().signal, Some(libc::SIGHUP));
    }

    /// Serialises the tests that change process-wide descriptor flags: the
    /// fallback walk marks every descriptor of this process close-on-exec,
    /// which would hide a leak in the descriptor test.
    static FD_FLAGS: Mutex<()> = Mutex::new(());

    #[test]
    fn login_argv0_uses_basename() {
        assert_eq!(login_argv0(&"/usr/bin/fish".into()), "-fish");
        assert_eq!(login_argv0(&"bash".into()), "-bash");
    }

    /// A descriptor without close-on-exec and a blocked signal in the
    /// spawning thread must not reach the child.
    #[cfg(target_os = "linux")]
    #[test]
    fn leaked_descriptor_and_blocked_signal_not_inherited() {
        let _serial = lock(&FD_FLAGS);
        let file = std::fs::File::open("/proc/self/stat").unwrap();
        // `dup` does not set close-on-exec: this descriptor would leak into
        // any child that std alone spawned with fork + exec.
        let leaky = rustix::io::dup(&file).unwrap();
        let flags = rustix::io::fcntl_getfd(&leaky).unwrap();
        assert!(!flags.contains(rustix::io::FdFlags::CLOEXEC));

        // Block SIGUSR1 in this thread; `fork` copies the calling thread's
        // mask into the child.
        // SAFETY: plain-data signal sets owned by this frame; only this
        // thread's mask changes, and it is restored below.
        let previous = unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGUSR1);
            let mut previous: libc::sigset_t = std::mem::zeroed();
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut previous),
                0
            );
            previous
        };

        let status = run_to_end(&options("cat", &["/proc/self/status"]));
        let listing = run_to_end(&options("ls", &["/proc/self/fd/"]));

        // SAFETY: restores the mask saved above.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
        }
        drop(leaky);

        let blocked = status
            .lines()
            .find_map(|l| l.strip_prefix("SigBlk:"))
            .unwrap()
            .trim();
        assert_eq!(blocked, "0000000000000000");
        let mut fds: Vec<u32> = listing
            .split_whitespace()
            .map(|n| n.parse().unwrap())
            .collect();
        fds.sort_unstable();
        // 0, 1, 2 and the directory `ls` itself opened.
        assert_eq!(fds, vec![0, 1, 2, 3], "{listing}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fallback_descriptor_walk_marks_cloexec() {
        let _serial = lock(&FD_FLAGS);
        let file = std::fs::File::open("/proc/self/stat").unwrap();
        let leaky = rustix::io::dup(&file).unwrap();
        cloexec_listed_descriptors(3).unwrap();
        let flags = rustix::io::fcntl_getfd(&leaky).unwrap();
        assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
    }

    /// A descriptor without close-on-exec does not reach the program: the
    /// child marks every descriptor above 2 (`cloexec_from`). Asked from
    /// inside the child by the shell itself, one number at a time with
    /// `test -e /dev/fd/N` (a `stat`, no descriptor of its own), which Linux
    /// and macOS both answer. Not `ls /dev/fd/`: `ls` opens descriptors of
    /// its own while it lists, one on Linux and two on macOS, which listed
    /// `0 1 2 3 4` there for a program that got only `0 1 2`.
    #[test]
    fn a_descriptor_without_close_on_exec_does_not_reach_the_program() {
        use std::os::fd::AsRawFd as _;
        let _serial = lock(&FD_FLAGS);
        // `pipe` without flags: neither end is close-on-exec.
        let (read, write) = rustix::pipe::pipe().unwrap();
        for fd in [&read, &write] {
            let flags = rustix::io::fcntl_getfd(fd).unwrap();
            assert!(!flags.contains(rustix::io::FdFlags::CLOEXEC));
        }
        let highest = read.as_raw_fd().max(write.as_raw_fd()) + 8;
        let script = format!(
            "i=0; while [ $i -le {highest} ]; do [ -e /dev/fd/$i ] && printf '%s ' $i; i=$((i+1)); done; echo"
        );
        let listing = run_to_end(&options("sh", &["-c", &script]));
        let fds: Vec<u32> = listing
            .split_whitespace()
            .map(|n| n.parse().unwrap())
            .collect();
        assert_eq!(fds, vec![0, 1, 2], "{listing}");
        drop((read, write));
    }

    /// Broken, this would read the flags from the wrong side or map them
    /// wrongly: the master must report what was set on the slave, and a
    /// special character switched off must read as `None`.
    #[test]
    fn the_master_reports_the_echo_settings_of_the_slave() {
        use rustix::termios::{LocalModes, OptionalActions, SpecialCodeIndex};
        let (master, slave) = open_pty(WinSize {
            cols: 10,
            rows: 5,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
        let mut t = rustix::termios::tcgetattr(&slave).unwrap();
        t.local_modes |= LocalModes::ECHO | LocalModes::ICANON | LocalModes::ECHOCTL;
        t.special_codes[SpecialCodeIndex::VINTR] = 3;
        t.special_codes[SpecialCodeIndex::VERASE] = 0x7f;
        rustix::termios::tcsetattr(&slave, OptionalActions::Now, &t).unwrap();
        let m = echo_modes_of(&rustix::termios::tcgetattr(&master).unwrap());
        assert!(m.echo && m.icanon && m.echoctl, "{m:?}");
        assert_eq!((m.vintr, m.verase), (Some(3), Some(0x7f)), "{m:?}");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(m.iutf8, "set by open_pty: {m:?}");
        t.local_modes -= LocalModes::ECHO | LocalModes::ICANON | LocalModes::ECHOCTL;
        t.special_codes[SpecialCodeIndex::VINTR] = libc::_POSIX_VDISABLE;
        rustix::termios::tcsetattr(&slave, OptionalActions::Now, &t).unwrap();
        let m = echo_modes_of(&rustix::termios::tcgetattr(&master).unwrap());
        assert!(!m.echo && !m.icanon && !m.echoctl, "{m:?}");
        assert_eq!(m.vintr, None, "{m:?}");
        assert_eq!(m.verase, Some(0x7f), "{m:?}");
    }

    #[test]
    fn slave_is_utf8_and_sized() {
        let (master, slave) = open_pty(WinSize {
            cols: 10,
            rows: 5,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
        let size = rustix::termios::tcgetwinsize(&slave).unwrap();
        assert_eq!((size.ws_col, size.ws_row), (10, 5));
        for fd in [&master, &slave] {
            let flags = rustix::io::fcntl_getfd(fd).unwrap();
            assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(
            rustix::termios::tcgetattr(&slave)
                .unwrap()
                .input_modes
                .contains(rustix::termios::InputModes::IUTF8)
        );
    }
}
