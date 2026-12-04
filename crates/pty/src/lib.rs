//! Pseudoterminals for local sessions (ADR 0112: direct PTY by default).
//!
//! Renderer spec section 8 (work package P): implemented for Unix
//! (`sys/unix.rs`) and Windows (`sys/windows.rs`); other platforms get a
//! stub whose [`spawn`] returns [`PtyError::Unsupported`].
//!
//! [`spawn`] starts a program on a new pseudoterminal and returns four
//! handles that move to different threads:
//!
//! | Handle | Thread | Blocking |
//! |---|---|---|
//! | [`PtyReader`] | the pane's IO thread | `read` blocks until output or EOF |
//! | [`PtyWriter`] | the pane's writer thread | `write` may block while the child does not read |
//! | [`PtyControl`] | UI thread (resize), any thread (terminate) | never |
//! | [`Child`] | the pane's waiter thread | `wait` blocks until exit |
//!
//! Unix: `posix_openpt` + `grantpt` + `unlockpt` (rustix), the child becomes
//! a session leader with the PTY as controlling terminal. Windows: ConPTY,
//! from the bundled `conpty.dll` loaded by full path when present, else the
//! inbox kernel32 API (ADR 0110). ConPTY pipes are synchronous only
//! (Microsoft Learn, `CreatePseudoConsole`), which is why reads and writes
//! each get their own thread on every platform.
//!
//! The crate does not choose the shell or the environment; the core crate
//! builds the [`Command`] (renderer spec section 8.4).

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::PathBuf;

mod sys;

// The process groups of a pane's terminal session (a close with a grace).
mod groups;
pub use groups::{
    NOT_AVAILABLE as GROUPS_NOT_AVAILABLE, leads_session, session_groups, terminate_groups,
};

// Process facts where there is no proc file system (macOS): parent, group,
// terminal group, command line, folder, session, the process list and an
// account's login shell.
#[cfg(unix)]
pub mod process;
/// Windows: what the system tells of a pane's processes. A pane's
/// foreground program is the youngest live descendant of its first program
/// that is not a console host (`conhost.exe`, `OpenConsole.exe`), found
/// through the parent ids of a process snapshot, a child never older than
/// its parent; when there is none, the first program. Its name, its
/// command line, a process's image name and current folder, and this
/// machine's name.
#[cfg(windows)]
pub mod winprocess {
    pub use crate::sys::winproc::{
        Foreground, command_line, current_folder, foreground, image_name, machine_name,
    };
}
// Who is at the other end of a Unix socket (peer credentials): the one
// function every endpoint of the workspace asks.
#[cfg(unix)]
pub use sys::peer::{PeerCred, peer_cred};
// Every inherited descriptor from a number up close-on-exec (the macOS
// launcher of service plugins, before it executes the plugin).
#[cfg(unix)]
pub use sys::cloexec_from;
// macOS: every inherited descriptor from a number up really closed (the
// plugin launcher, which forks a watcher that never executes).
#[cfg(target_os = "macos")]
pub use sys::close_from;

/// Grid size plus pixel size, as `TIOCSWINSZ` and `ResizePseudoConsole`
/// take it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WinSize {
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
    /// Grid width in pixels (Unix `ws_xpixel`; ignored by ConPTY).
    pub pixel_width: u16,
    /// Grid height in pixels (Unix `ws_ypixel`; ignored by ConPTY).
    pub pixel_height: u16,
}

/// The program to run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Command {
    /// Program path or name (searched on `PATH`).
    pub program: OsString,
    /// Arguments, not including the program name.
    pub args: Vec<OsString>,
    /// Unix only: pass `-<basename>` as `argv[0]` (login shell convention).
    pub login: bool,
    /// Working directory; `None` inherits ours.
    pub cwd: Option<PathBuf>,
    /// Start from our environment (`true`) or from an empty one.
    pub inherit_env: bool,
    /// Changes applied in order: `Some` sets, `None` removes.
    pub env: Vec<(OsString, Option<OsString>)>,
}

/// Which ConPTY implementation to use on Windows. Ignored elsewhere.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ConptySource {
    /// The bundled `conpty.dll` in `dir` if it loads, else the inbox API.
    #[default]
    Auto,
    /// Only the bundled DLL in the given directory (tests).
    Bundled(PathBuf),
    /// Only the inbox kernel32 API (tests, and the fallback).
    Inbox,
}

/// Spawn parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpawnOptions {
    /// What to run.
    pub command: Command,
    /// Initial size.
    pub size: WinSize,
    /// Windows: ConPTY selection. `Auto` looks next to the executable.
    pub conpty: ConptySource,
}

/// Which implementation a PTY uses (diagnostics, startup trace).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PtyBackend {
    /// Unix 98 PTY.
    Unix,
    /// The bundled ConPTY (`conpty.dll` + `OpenConsole.exe`).
    ConptyBundled,
    /// The inbox ConPTY in kernel32.
    ConptyInbox,
}

/// How the child ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExitStatus {
    /// Exit code, if it exited normally (on Windows always set).
    pub code: Option<i32>,
    /// Unix: the signal that terminated it.
    pub signal: Option<i32>,
}

impl ExitStatus {
    /// Exit code 0.
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// PTY failures.
#[derive(Debug)]
#[non_exhaustive]
pub enum PtyError {
    /// Not implemented yet (Phase 2 skeleton) or not available on this
    /// platform.
    Unsupported(&'static str),
    /// Opening or configuring the pseudoterminal failed.
    Open(io::Error),
    /// Starting the program failed (not found, not executable, bad cwd).
    Spawn {
        /// The program.
        program: OsString,
        /// The cause.
        source: io::Error,
    },
    /// Any other OS error.
    Io(io::Error),
}

impl fmt::Display for PtyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(what) => write!(f, "not supported: {what}"),
            Self::Open(e) => write!(f, "cannot open a pseudoterminal: {e}"),
            Self::Spawn { program, source } => {
                write!(f, "cannot start {}: {source}", program.to_string_lossy())
            }
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for PtyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Open(e) | Self::Io(e) | Self::Spawn { source: e, .. } => Some(e),
            Self::Unsupported(_) => None,
        }
    }
}

/// Program output. `read` returns `Ok(0)` at end of output (Unix: the slave
/// side closed, reported by Linux as `EIO` and mapped to 0 here; Windows:
/// the output pipe closed).
#[derive(Debug)]
pub struct PtyReader {
    inner: sys::Reader,
}

impl io::Read for PtyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

/// Program input.
#[derive(Debug)]
pub struct PtyWriter {
    inner: sys::Writer,
}

impl io::Write for PtyWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Resize and teardown. `Send + Sync`.
///
/// **Dropping it ends the session** exactly as [`PtyControl::terminate`]
/// does, so keep it for as long as the pane lives (destructuring a [`Pty`]
/// with `..` drops it).
#[derive(Debug)]
pub struct PtyControl {
    inner: sys::Control,
}

impl PtyControl {
    /// Applies a new size. Unix: `TIOCSWINSZ` on the master, which makes the
    /// kernel send `SIGWINCH` to the foreground process group. Windows:
    /// `ResizePseudoConsole`.
    pub fn resize(&self, size: WinSize) -> Result<(), PtyError> {
        self.inner.resize(size)
    }

    /// Ends the session: Unix sends `SIGHUP` (then `SIGCONT`) to the child's
    /// process group and to the terminal's foreground process group if that
    /// differs, and closes our master (the reader and writer keep their own
    /// copies until dropped); Windows closes the pseudoconsole on a
    /// short-lived thread, which ends its clients. Never blocks. Afterwards
    /// [`PtyControl::resize`] returns an error. Idempotent.
    ///
    /// When the child exits by itself, `Child::wait` on Windows releases
    /// (`ReleasePseudoConsole` where available, ADR 0110) and closes the
    /// pseudoconsole, so the reader sees EOF.
    pub fn terminate(&self) {
        self.inner.terminate();
    }

    /// Which implementation this PTY uses.
    pub fn backend(&self) -> PtyBackend {
        self.inner.backend()
    }
}

/// The child process.
///
/// Dropping it does not end the program. On Unix a child dropped before
/// [`Child::wait`] returned is reaped in the background when it exits, so
/// it never lingers as a zombie.
#[derive(Debug)]
pub struct Child {
    inner: sys::Child,
}

impl Child {
    /// Process id.
    pub fn id(&self) -> u32 {
        self.inner.id()
    }

    /// Blocks until the child exits and reaps it. Calling it again returns
    /// the same status. On Windows it then closes the pseudoconsole, which
    /// is what lets the reader reach EOF, so the core's waiter thread must
    /// call it.
    pub fn wait(&mut self) -> Result<ExitStatus, PtyError> {
        self.inner.wait()
    }
}

/// A running program on a new pseudoterminal.
#[derive(Debug)]
pub struct Pty {
    /// Output.
    pub reader: PtyReader,
    /// Input.
    pub writer: PtyWriter,
    /// Resize and teardown.
    pub control: PtyControl,
    /// The child.
    pub child: Child,
}

/// Whether process `pid` (a pane's shell) has a running descendant
/// process: Windows' "program running" test for the close confirmation
/// (daily-driver spec 3.5; a Toolhelp process snapshot). `None` where it
/// cannot be told; Unix uses the terminal's foreground process group
/// instead (the core reads it).
pub fn has_child_processes(pid: u32) -> Option<bool> {
    #[cfg(windows)]
    {
        sys::has_descendants(pid)
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        None
    }
}

/// Live upgrade of the session daemon (remote-sessions spec 4.4, Linux):
/// a running PTY's descriptors handed to another process and adopted
/// there, gated (pausable) reads and writes of the master, descriptor
/// passing over a Unix socket and the new daemon's hand-over channel.
/// Gated reads and writes ([`handover::Gate`]) work on every Unix and are
/// how every local pane reads; the rest needs pidfds and elsewhere on Unix
/// reports "unsupported".
#[cfg(unix)]
pub mod handover {
    pub use crate::sys::handover::{
        CHANNEL_FD, EXIT_INFO_WAIT, Gate, Gated, MAX_FDS, PeerCred, PidfdInfo, PtyHandover,
        claim_channel, peer_cred, pidfd_info, pidfd_pid, recv_fds, send_fds, spawn_with_channel,
    };

    /// Builds a [`crate::Pty`] over a PTY another process started and handed
    /// over (Linux): the pidfd must name `h.pid`, a live process of our
    /// real user, and the master must be a terminal. Waiting uses the
    /// pidfd (the status is unknown when the kernel cannot tell, spec 4.4);
    /// terminating hangs up the process group through the pidfd. The
    /// process is never reaped here: its parent, or whoever it was
    /// reparented to, does that.
    pub fn adopt(h: PtyHandover) -> Result<crate::Pty, crate::PtyError> {
        crate::sys::handover::adopt(h)
    }
}

#[cfg(unix)]
impl PtyControl {
    /// Duplicates of the master and of the child's pidfd, for a live
    /// upgrade (Linux). Fails when the child has exited, when the PTY was
    /// closed, or without pidfds. Nothing changes here: call
    /// [`PtyControl::release`] once the other side took over.
    pub fn handover(&self) -> Result<handover::PtyHandover, PtyError> {
        sys::handover::handover(&self.inner)
    }

    /// The PTY was handed over: from now on [`PtyControl::terminate`] and
    /// dropping this value never signal the child; they only close our
    /// copy of the master.
    pub fn release(&self) {
        sys::handover::release(&self.inner);
    }
}

#[cfg(unix)]
impl PtyReader {
    /// Reads unless `gate` is closed ([`handover::Gated::Paused`]: nothing
    /// was read). `Done(0)` at end of output. The master must be
    /// non-blocking ([`PtyReader::set_nonblocking`]): the read comes first
    /// and the wait only when there is nothing to read, so on a blocking
    /// master a closing gate would not be seen until the program writes.
    pub fn read_gated(
        &mut self,
        buf: &mut [u8],
        gate: &handover::Gate,
    ) -> io::Result<handover::Gated> {
        sys::handover::read_gated(&self.inner, buf, gate)
    }

    /// Makes the master non-blocking. The flag belongs to the open file
    /// description, so every duplicate shares it (the writer and control
    /// here, and another process's after a hand-over); plain
    /// [`io::Read::read`] and [`io::Write::write`] still wait for the PTY.
    pub fn set_nonblocking(&self) -> io::Result<()> {
        sys::handover::set_nonblocking(self.inner.fd())
    }
}

#[cfg(unix)]
impl PtyWriter {
    /// Writes some of `buf` unless `gate` is closed
    /// ([`handover::Gated::Paused`]: nothing was written). With the master
    /// non-blocking ([`PtyReader::set_nonblocking`]), a program that does
    /// not read its input does not hold up a pause.
    pub fn write_gated(
        &mut self,
        buf: &[u8],
        gate: &handover::Gate,
    ) -> io::Result<handover::Gated> {
        sys::handover::write_gated(&self.inner, buf, gate)
    }
}

/// Starts `options.command` on a new pseudoterminal of `options.size`.
///
/// Guarantees (each covered by an integration test, section 13.3):
/// - Unix: the child is a session leader whose controlling terminal is the
///   PTY; it inherits no file descriptor other than 0, 1 and 2; its signal
///   mask is empty and every signal disposition we changed is back to the
///   default (notably `SIGPIPE`, which the Rust runtime ignores).
/// - Windows: no handle is inherited except through the pseudoconsole
///   attribute; the environment block is built from `command` only.
pub fn spawn(options: &SpawnOptions) -> Result<Pty, PtyError> {
    sys::spawn(options)
}
