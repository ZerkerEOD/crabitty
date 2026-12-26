//! One run of a program with a limit on its time and its output.
//!
//! The program leads a process group of its own (Linux, macOS). At a limit
//! the group is ended by the system shell's `kill`, because the standard
//! library can only end the program itself and this crate has neither
//! `unsafe` nor a dependency. On Windows the system's `taskkill` ends the
//! program and what descends from it; a process whose own parent has
//! already ended is not found that way.
//!
//! The program is not waited for before its output has ended, so at a
//! limit its process id still belongs to it and names no other process.

use std::io::{ErrorKind, Read};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use super::{Limits, RunError};

/// The longest pause between two looks.
const LOOK: Duration = Duration::from_millis(20);
/// How long error output may stay open after the program ended: something
/// it left behind on purpose (a shared ssh connection) may still hold it.
const LEFT_OPEN: Duration = Duration::from_millis(500);
/// How long an ended program may take to be gone.
const ENDING: Duration = Duration::from_secs(2);

/// What a program that ended by itself gave.
pub(super) struct Done {
    /// Its exit code; `None` when a signal ended it.
    pub code: Option<i32>,
    /// Its whole output.
    pub out: Vec<u8>,
    /// Its error output.
    pub err: Vec<u8>,
}

/// What a reading thread has so far.
#[derive(Default)]
struct Sink {
    data: Mutex<Vec<u8>>,
    /// The pipe ended.
    ended: AtomicBool,
    /// There was more than the limit.
    over: AtomicBool,
}

impl Sink {
    fn has_ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }

    fn is_over(&self) -> bool {
        self.over.load(Ordering::Acquire)
    }

    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.data.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Reads until the end, an error or the limit, then wakes `waiting`.
    fn fill(&self, mut from: impl Read, limit: usize, waiting: &Thread) {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match from.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
                    if data.len() + n > limit {
                        self.over.store(true, Ordering::Release);
                        break;
                    }
                    data.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        self.ended.store(true, Ordering::Release);
        waiting.unpark();
    }
}

/// Reads `from` on a thread of its own. The thread is never joined: a
/// process that left the group may keep the pipe open for good.
fn read(from: impl Read + Send + 'static, limit: usize) -> std::io::Result<Arc<Sink>> {
    let sink = Arc::new(Sink::default());
    let (filled, waiting) = (Arc::clone(&sink), thread::current());
    thread::Builder::new()
        .name("git output".into())
        .spawn(move || filled.fill(from, limit, &waiting))?;
    Ok(sink)
}

/// Runs `command`, whose standard input the caller has set, to its end or
/// to a limit.
pub(super) fn run(mut command: Command, limits: Limits) -> Result<Done, RunError> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    let deadline = Instant::now() + limits.time;
    let not_started = |e: std::io::Error| RunError::Start(e.to_string());
    let mut child = command.spawn().map_err(not_started)?;
    let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
        end(child);
        return Err(RunError::Start("its output could not be read".to_owned()));
    };
    let (out, err) = match (read(out, limits.output), read(err, limits.output)) {
        (Ok(out), Ok(err)) => (out, err),
        (Err(e), _) | (_, Err(e)) => {
            end(child);
            return Err(not_started(e));
        }
    };
    let mut step = Duration::from_millis(1);
    let code = loop {
        if out.is_over() || err.is_over() {
            end(child);
            return Err(RunError::TooMuch);
        }
        if out.has_ended() {
            match child.try_wait() {
                Ok(Some(status)) => break status.code(),
                Ok(None) => {}
                Err(e) => {
                    end(child);
                    return Err(not_started(e));
                }
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            end(child);
            return Err(RunError::TimedOut);
        }
        thread::park_timeout(step.min(left));
        step = (step * 2).min(LOOK);
    };
    let until = Instant::now() + LEFT_OPEN;
    while !err.has_ended() && Instant::now() < until {
        thread::park_timeout(Duration::from_millis(5));
    }
    if err.is_over() {
        return Err(RunError::TooMuch);
    }
    Ok(Done {
        code,
        out: out.take(),
        err: err.take(),
    })
}

/// `CREATE_NO_WINDOW` (Microsoft's "Process Creation Flags"): no console
/// window appears for a window program's child.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Ends the program and everything it started, and takes its exit status.
/// Never waits long: a process stuck in the system (a dead network disk)
/// is left to a thread.
fn end(mut child: Child) {
    end_descendants(child.id());
    let _ = child.kill();
    if !gone_within(&mut child, ENDING) {
        let _ = thread::Builder::new()
            .name("git ending".into())
            .spawn(move || child.wait());
    }
}

fn gone_within(child: &mut Child, time: Duration) -> bool {
    let until = Instant::now() + time;
    loop {
        match child.try_wait() {
            Ok(None) if Instant::now() < until => thread::sleep(Duration::from_millis(5)),
            Ok(None) => return false,
            Ok(Some(_)) | Err(_) => return true,
        }
    }
}

/// The command that ends the process group `leader` leads.
#[cfg(not(windows))]
fn ending(leader: u32) -> Command {
    let mut kill = Command::new("/bin/sh");
    kill.args(["-c", "kill -KILL \"-$1\"", "sh", &leader.to_string()])
        .env_clear();
    kill
}

/// The command that ends `parent` and its descendants.
#[cfg(windows)]
fn ending(parent: u32) -> Command {
    let mut kill = Command::new(super::system_root().join(r"System32\taskkill.exe"));
    kill.args(["/F", "/T", "/PID", &parent.to_string()]);
    std::os::windows::process::CommandExt::creation_flags(&mut kill, CREATE_NO_WINDOW);
    kill
}

fn end_descendants(pid: u32) {
    let kill = ending(pid)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut kill) = kill
        && !gone_within(&mut kill, ENDING)
    {
        let _ = kill.kill();
        let _ = kill.wait();
    }
}
