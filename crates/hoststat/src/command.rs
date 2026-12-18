//! The runner of a status bar command item.
//!
//! [`run`] starts a [`Spec`]: a program and its arguments without a shell,
//! or a line for the system shell (`/bin/sh -c` on Linux and macOS,
//! `cmd.exe /D /S /C` on Windows). Standard input is null and standard
//! error is thrown away. Only the first line of standard output is kept,
//! cleaned by [`clean`] and cut to [`MAX_OUTPUT`] bytes on a character
//! boundary.
//!
//! The command runs for at most [`MAX_TIMEOUT`]. On Linux and macOS it is
//! the leader of a process group of its own; on Windows it is created
//! suspended, put in a job object of its own (no breakaway allowed) and
//! only then resumed. When the run ends, by the timeout or because the
//! command exited, the whole group or job is ended: nothing the command
//! started outlives its run. (On Linux and macOS a process that leaves the
//! group on purpose, with `setsid` or `setpgid`, is out of reach; its
//! output is no longer read either.)
//!
//! No more than one run of a command at a time is the caller's rule:
//! [`Slot`] enforces it. [`run`] blocks for up to the timeout; callers run
//! it on a thread of their own.

use std::io;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The longest a command may run.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a command runs when its item names no timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);
/// The most bytes of output kept (after [`clean`]).
pub const MAX_OUTPUT: usize = 256;
/// The most bytes read while looking for the end of the first line.
const READ_CAP: usize = 4096;
/// The longest pause between two looks at whether the command has
/// exited, once its first line has arrived.
const LOOK_MAX: Duration = Duration::from_millis(25);

/// What to run.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Spec {
    /// A program (looked up on `PATH`) and its arguments, without a shell.
    Argv(Vec<String>),
    /// A line for the system shell (`shell = true`).
    Shell(String),
}

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum End {
    /// The command exited by itself: its exit code, none when a signal
    /// ended it (Linux, macOS). A command that writes on after its first
    /// line can be ended that way: nothing reads the rest.
    Exited(Option<i32>),
    /// The timeout came first; the command and everything it started were
    /// ended.
    TimedOut,
}

/// What a run gave.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Output {
    /// The first line of standard output, cleaned ([`clean`]), at most
    /// [`MAX_OUTPUT`] bytes; empty when the command wrote none, or when
    /// the timeout came before the line was complete.
    pub line: String,
    /// How the run ended.
    pub end: End,
    /// The id of the process the run started (it has ended by now).
    pub pid: u32,
}

/// Why a command could not run.
#[derive(Debug)]
pub enum RunError {
    /// The command names no program.
    Empty,
    /// The system could not start it (no such program, no right to run
    /// it, no resources).
    Spawn(io::Error),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("The command names no program to run."),
            Self::Spawn(e) => write!(f, "The command could not be started: {e}."),
        }
    }
}

impl std::error::Error for RunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Empty => None,
            Self::Spawn(e) => Some(e),
        }
    }
}

/// Runs `spec` for at most `timeout` (cut to [`MAX_TIMEOUT`]) and returns
/// its first line of output. Blocks until the command exits or the
/// timeout ends it.
///
/// # Errors
/// [`RunError::Empty`] for a command without a program,
/// [`RunError::Spawn`] when the system cannot start it.
pub fn run(spec: &Spec, timeout: Duration) -> Result<Output, RunError> {
    let deadline = Instant::now() + timeout.min(MAX_TIMEOUT);
    let mut cmd = command(spec)?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    platform::run(cmd, deadline)
}

/// The command line of `spec`, not yet started.
fn command(spec: &Spec) -> Result<Command, RunError> {
    match spec {
        Spec::Argv(argv) => {
            let (program, args) = argv.split_first().ok_or(RunError::Empty)?;
            if program.is_empty() {
                return Err(RunError::Empty);
            }
            let mut c = Command::new(program);
            c.args(args);
            Ok(c)
        }
        Spec::Shell(line) => {
            if line.trim().is_empty() {
                return Err(RunError::Empty);
            }
            Ok(shell(line))
        }
    }
}

#[cfg(unix)]
fn shell(line: &str) -> Command {
    let mut c = Command::new("/bin/sh");
    c.arg("-c").arg(line);
    c
}

#[cfg(windows)]
fn shell(line: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let comspec = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
    let mut c = Command::new(comspec);
    // `/D`: no AutoRun commands; `/S` with the whole line in quotes:
    // `cmd` takes the line between the first and last quote as it is.
    c.args(["/D", "/S", "/C"]).raw_arg(format!("\"{line}\""));
    c
}

#[cfg(not(any(unix, windows)))]
fn shell(line: &str) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c").arg(line);
    c
}

/// The first line of output as it arrives.
#[derive(Debug, Default)]
struct LineBuf {
    bytes: Vec<u8>,
    done: bool,
}

impl LineBuf {
    /// Takes more output; true once the first line is complete or
    /// `READ_CAP` bytes came without a line break.
    fn push(&mut self, chunk: &[u8]) -> bool {
        if self.done {
            return true;
        }
        let room = READ_CAP - self.bytes.len();
        match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => {
                self.bytes.extend_from_slice(&chunk[..i.min(room)]);
                self.done = true;
            }
            None => {
                self.bytes
                    .extend_from_slice(&chunk[..chunk.len().min(room)]);
                self.done = self.bytes.len() >= READ_CAP;
            }
        }
        self.done
    }

    /// The line, without a carriage return before its line break, read as
    /// UTF-8 (a broken sequence becomes U+FFFD) and cleaned.
    fn finish(self) -> String {
        let b = self.bytes.strip_suffix(b"\r").unwrap_or(&self.bytes);
        clean(&String::from_utf8_lossy(b))
    }
}

/// Reads `r` until the first line is complete, the cap, the end or an
/// error.
#[cfg_attr(unix, allow(dead_code))]
fn read_line(mut r: impl io::Read) -> LineBuf {
    let mut line = LineBuf::default();
    let mut chunk = [0u8; 512];
    loop {
        match r.read(&mut chunk) {
            Ok(0) => return line,
            Ok(n) => {
                if line.push(&chunk[..n]) {
                    return line;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return line,
        }
    }
}

/// Sleeps for `step` or what is left before `deadline`, whichever is
/// shorter, and doubles `step` up to `LOOK_MAX`; false once the deadline
/// has passed (without sleeping).
fn pause(step: &mut Duration, deadline: Instant) -> bool {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return false;
    }
    std::thread::sleep((*step).min(left));
    *step = (*step * 2).min(LOOK_MAX);
    true
}

#[cfg(unix)]
mod platform {
    //! Linux and macOS: the command leads a process group of its own; its
    //! output is read with `poll` on this thread (nothing is left blocked
    //! on a pipe that a process outside the group still holds); whether it
    //! has exited is asked with `waitid(WNOWAIT)`, so that it is not reaped
    //! before its group is killed (its id, and so the group's, cannot be
    //! given to another process meanwhile).

    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno;
    use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};

    use super::{End, LineBuf, Output, RunError, pause};

    /// Whether `pid` (our child) has exited, without reaping it.
    fn exited(pid: Pid) -> bool {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        loop {
            match waitid(WaitId::Pid(pid), options) {
                Ok(status) => return status.is_some(),
                Err(Errno::INTR) => {}
                // Not our child any more: nothing left to wait for.
                Err(_) => return true,
            }
        }
    }

    /// Ends the group and the command itself (in case it left its group),
    /// then reaps it: its exit code, none when a signal ended it.
    fn end(child: &mut Child, group: Option<Pid>) -> Option<i32> {
        if let Some(g) = group {
            let _ = kill_process_group(g, Signal::KILL);
        }
        let _ = child.kill();
        child.wait().ok().and_then(|s| s.code())
    }

    pub(super) fn run(mut cmd: Command, deadline: Instant) -> Result<Output, RunError> {
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(RunError::Spawn)?;
        let pid = child.id();
        let group = i32::try_from(pid).ok().and_then(Pid::from_raw);
        let mut stdout = child.stdout.take();
        let mut line = LineBuf::default();
        let mut timed_out = false;
        // The first line.
        while let Some(out) = stdout.as_mut() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                timed_out = true;
                line = LineBuf::default();
                break;
            }
            let wait = Timespec::try_from(left).unwrap_or(Timespec {
                tv_sec: 10,
                tv_nsec: 0,
            });
            let mut fds = [PollFd::new(&*out, PollFlags::IN)];
            match poll(&mut fds, Some(&wait)) {
                Ok(0) | Err(Errno::INTR) => continue,
                Ok(_) => {}
                Err(_) => {
                    stdout = None;
                    continue;
                }
            }
            let mut chunk = [0u8; 512];
            match out.read(&mut chunk) {
                Ok(0) => stdout = None,
                Ok(n) => {
                    if line.push(&chunk[..n]) {
                        stdout = None;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => stdout = None,
            }
        }
        // Its end.
        if !timed_out && let Some(p) = group {
            let mut step = Duration::from_millis(1);
            while !exited(p) {
                if !pause(&mut step, deadline) {
                    timed_out = true;
                    break;
                }
            }
        }
        let code = end(&mut child, group);
        Ok(Output {
            line: line.finish(),
            end: if timed_out {
                End::TimedOut
            } else {
                End::Exited(code)
            },
            pid,
        })
    }
}

#[cfg(windows)]
mod platform {
    //! Windows: the command is created suspended, put in a job object of
    //! its own and resumed; everything it starts is in that job, which
    //! allows no breakaway, so ending the job closes every end of the
    //! output pipe and the reader thread always finishes. Anonymous pipes
    //! cannot be waited on with a timeout, hence that one thread.

    use std::process::{Child, Command};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::{Duration, Instant};

    use std::os::windows::process::CommandExt;

    use super::{End, LineBuf, Output, RunError, pause, read_line};
    use crate::sys::{CREATION_FLAGS, Job, resume};

    /// Ends the job (or, without one, the command), then reaps the
    /// command: its exit code.
    fn end(child: &mut Child, job: Option<&Job>) -> Option<i32> {
        match job {
            Some(j) => j.terminate(),
            None => {
                let _ = child.kill();
            }
        }
        child.wait().ok().and_then(|s| s.code())
    }

    pub(super) fn run(mut cmd: Command, deadline: Instant) -> Result<Output, RunError> {
        cmd.creation_flags(CREATION_FLAGS);
        let mut child = cmd.spawn().map_err(RunError::Spawn)?;
        let pid = child.id();
        // Without a job (the system refused one) only the command itself
        // can be ended.
        let job = Job::new().filter(|j| j.assign(&child).is_ok());
        if let Err(e) = resume(pid) {
            end(&mut child, job.as_ref());
            return Err(RunError::Spawn(e));
        }
        let (tx, rx) = mpsc::channel();
        if let Some(out) = child.stdout.take() {
            let reader = std::thread::Builder::new()
                .name("status command output".into())
                .spawn(move || {
                    let _ = tx.send(read_line(out));
                });
            if let Err(e) = reader {
                end(&mut child, job.as_ref());
                return Err(RunError::Spawn(e));
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        let (line, mut timed_out) = match rx.recv_timeout(left) {
            Ok(line) => (line, false),
            Err(RecvTimeoutError::Timeout) => (LineBuf::default(), true),
            Err(RecvTimeoutError::Disconnected) => (LineBuf::default(), false),
        };
        if !timed_out {
            let mut step = Duration::from_millis(1);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => {}
                }
                if !pause(&mut step, deadline) {
                    timed_out = true;
                    break;
                }
            }
        }
        let code = end(&mut child, job.as_ref());
        Ok(Output {
            line: line.finish(),
            end: if timed_out {
                End::TimedOut
            } else {
                End::Exited(code)
            },
            pid,
        })
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    //! Other systems: no process group or job; the command alone is
    //! ended at the timeout.

    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::{End, Output, RunError, pause, read_line};

    pub(super) fn run(mut cmd: Command, deadline: Instant) -> Result<Output, RunError> {
        let mut child = cmd.spawn().map_err(RunError::Spawn)?;
        let pid = child.id();
        let mut step = Duration::from_millis(1);
        let mut timed_out = false;
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) => {}
            }
            if !pause(&mut step, deadline) {
                timed_out = true;
                break;
            }
        }
        let _ = child.kill();
        let code = child.wait().ok().and_then(|s| s.code());
        let line = match (timed_out, child.stdout.take()) {
            (false, Some(out)) => read_line(out),
            _ => super::LineBuf::default(),
        };
        Ok(Output {
            line: line.finish(),
            end: if timed_out {
                End::TimedOut
            } else {
                End::Exited(code)
            },
            pid,
        })
    }
}

/// Whether `c` is one of the bidirectional formatting characters (the
/// set the notify crate removes): they would turn the bar's text around.
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Where [`clean`] is inside an escape sequence.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Seq {
    /// Ordinary text.
    Ground,
    /// After ESC.
    Esc,
    /// After ESC and an intermediate byte (`ESC ( B`).
    Inter,
    /// A control sequence (`ESC [` or CSI): parameters and intermediates
    /// until a final byte.
    Csi,
    /// A string (`ESC ]`, `ESC P`, `ESC X`, `ESC ^`, `ESC _`, or their C1
    /// forms) until BEL, ST or ESC.
    Str,
}

/// Program-chosen text made safe to show in one line, by the notify
/// crate's rules and more: escape sequences (control sequences, strings
/// such as window titles and links, two-character escapes) are removed
/// whole; line breaks, tabs and the other whitespace controls become
/// spaces; every other control character and every bidirectional
/// formatting character is removed; the result is trimmed and cut to at
/// most [`MAX_OUTPUT`] bytes on a character boundary.
#[must_use]
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_OUTPUT));
    let mut state = Seq::Ground;
    'chars: for c in s.chars() {
        let mut pending = Some(c);
        while let Some(c) = pending.take() {
            let b = u32::from(c);
            state = match state {
                Seq::Ground => match c {
                    '\u{1b}' => Seq::Esc,
                    '\u{9b}' => Seq::Csi,
                    '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => Seq::Str,
                    _ => {
                        let shown = if c == '\u{2028}' || c == '\u{2029}' {
                            ' '
                        } else if c.is_control() {
                            if c.is_whitespace() { ' ' } else { continue }
                        } else if is_bidi_control(c) {
                            continue;
                        } else {
                            c
                        };
                        if out.len() + shown.len_utf8() > MAX_OUTPUT {
                            break 'chars;
                        }
                        out.push(shown);
                        Seq::Ground
                    }
                },
                Seq::Esc => match b {
                    0x5B => Seq::Csi,
                    0x5D | 0x50 | 0x58 | 0x5E | 0x5F => Seq::Str,
                    0x1B => Seq::Esc,
                    0x20..=0x2F => Seq::Inter,
                    0x30..=0x7E => Seq::Ground,
                    _ => {
                        pending = Some(c);
                        Seq::Ground
                    }
                },
                Seq::Inter => match b {
                    0x1B => Seq::Esc,
                    0x20..=0x2F => Seq::Inter,
                    0x30..=0x7E => Seq::Ground,
                    _ => {
                        pending = Some(c);
                        Seq::Ground
                    }
                },
                Seq::Csi => match b {
                    0x1B => Seq::Esc,
                    0x20..=0x3F => Seq::Csi,
                    0x40..=0x7E => Seq::Ground,
                    _ => {
                        pending = Some(c);
                        Seq::Ground
                    }
                },
                Seq::Str => match b {
                    0x07 | 0x9C => Seq::Ground,
                    0x1B => Seq::Esc,
                    _ => Seq::Str,
                },
            };
        }
    }
    let trimmed = out.trim();
    if trimmed.len() == out.len() {
        out
    } else {
        trimmed.to_owned()
    }
}

/// One command item's right to run: at most one run of the item at a time.
/// Clones share the right, so a clone can go to the thread that runs the
/// command.
#[derive(Clone, Debug, Default)]
pub struct Slot(Arc<AtomicBool>);

/// A [`Slot`] taken: the run it allows; the slot is free again when this
/// is dropped.
#[derive(Debug)]
pub struct Taken(Arc<AtomicBool>);

impl Slot {
    /// A free slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the slot; none while a run holds it.
    #[must_use]
    pub fn try_take(&self) -> Option<Taken> {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            .then(|| Taken(Arc::clone(&self.0)))
    }

    /// Whether a run holds the slot.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl Taken {
    /// Runs `spec` ([`run`]) and frees the slot when it has ended.
    ///
    /// # Errors
    /// As [`run`].
    pub fn run(self, spec: &Spec, timeout: Duration) -> Result<Output, RunError> {
        run(spec, timeout)
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(test)]
#[path = "command_tests.rs"]
mod tests;
