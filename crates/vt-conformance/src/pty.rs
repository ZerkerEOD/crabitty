//! The PTY bridge (ADR 0118, report 18): run an external program on a
//! pseudo-terminal whose other side is an [`Engine`].
//!
//! ```text
//!  program ──writes──► slave ─► master ─► Engine::feed
//!  program ◄─reads──── slave ◄─ master ◄─ Engine::take_replies  (DA, DSR, CPR, DECRQCRA…)
//!                                       ◄─ Bridge::send         (scripted keystrokes)
//! ```
//!
//! Timing: every chunk read from the master is fed to the engine at once and
//! the engine's replies are queued and flushed before the next read, so a
//! program that sends a query and waits for the answer gets it within one
//! poll round. Nothing depends on rendering or wall-clock pacing except idle
//! detection ([`Bridge::run_until_idle`]), which callers use to find pauses.
//!
//! Platform support: Unix (Linux first) through the safe `rustix` PTY and
//! termios wrappers; this crate keeps `#![forbid(unsafe_code)]`. Other
//! platforms compile a stub whose [`Bridge::spawn`] returns an error. A
//! Windows ConPTY backend can be added later as another `imp` module with the
//! same surface.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use hermitty_vt_core::Size;

/// A program to run on the PTY.
#[derive(Clone, Debug, Default)]
pub struct Program {
    /// Executable (searched on `PATH` if relative and without a slash).
    pub program: PathBuf,
    /// Arguments.
    pub args: Vec<OsString>,
    /// Start from an empty environment (then apply `env`).
    pub env_clear: bool,
    /// Environment overrides.
    pub env: Vec<(OsString, OsString)>,
    /// Working directory.
    pub cwd: Option<PathBuf>,
}

impl Program {
    /// A program with arguments, inheriting the environment.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            ..Self::default()
        }
    }

    /// Adds an argument.
    #[must_use]
    pub fn arg(mut self, a: impl Into<OsString>) -> Self {
        self.args.push(a.into());
        self
    }

    /// Sets an environment variable.
    #[must_use]
    pub fn env(mut self, k: impl Into<OsString>, v: impl Into<OsString>) -> Self {
        self.env.push((k.into(), v.into()));
        self
    }
}

/// Why a pump call returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    /// No output for the idle period, replies flushed, engine at ground.
    Idle,
    /// The program closed the terminal (exited).
    Exited,
    /// The overall time limit ran out first.
    Deadline,
}

/// Pumping parameters.
#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// Quiet period that counts as a pause.
    pub idle: Duration,
    /// Upper bound for one call.
    pub max: Duration,
}

impl Pace {
    /// `idle` quiet period, `max` overall limit.
    pub fn new(idle: Duration, max: Duration) -> Self {
        Self { idle, max }
    }
}

/// Whether this platform has a PTY bridge.
pub const SUPPORTED: bool = cfg!(unix);

#[cfg(unix)]
mod imp {
    use std::os::fd::OwnedFd;
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    use rustix::event::{PollFd, PollFlags, poll};
    use rustix::fs::{Mode, OFlags};
    use rustix::io::Errno;
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use rustix::termios::{Winsize, tcsetwinsize};

    use super::{Pace, Program, Wait};
    use crate::{BoxError, Engine};
    use hermitty_vt_core::Size;

    /// A running program on a PTY.
    pub struct Bridge {
        master: OwnedFd,
        child: Child,
        winsize: Size,
        transcript: Vec<u8>,
        outbox: Vec<u8>,
        eof: bool,
        status: Option<ExitStatus>,
    }

    impl std::fmt::Debug for Bridge {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Bridge")
                .field("pid", &self.child.id())
                .field("winsize", &self.winsize)
                .field("eof", &self.eof)
                .finish_non_exhaustive()
        }
    }

    fn winsize(s: Size) -> Winsize {
        Winsize {
            ws_row: s.rows,
            ws_col: s.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }

    impl Bridge {
        /// Opens a PTY of `size` and starts `prog` on its slave side as the
        /// session leader with the slave as controlling terminal (through
        /// util-linux `setsid --ctty` when available; otherwise in a new
        /// process group without a controlling terminal).
        pub fn spawn(prog: &Program, size: Size) -> Result<Self, BoxError> {
            let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
            grantpt(&master)?;
            unlockpt(&master)?;
            let name = ptsname(&master, Vec::new())?;
            let slave = rustix::fs::open(
                name.as_c_str(),
                OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            tcsetwinsize(&master, winsize(size))?;
            let flags = rustix::fs::fcntl_getfl(&master)?;
            rustix::fs::fcntl_setfl(&master, flags | OFlags::NONBLOCK)?;
            rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC)?;

            let mut cmd = match crate::externals::which("setsid") {
                Some(setsid) => {
                    let mut c = Command::new(setsid);
                    c.arg("--ctty").arg(&prog.program);
                    c
                }
                None => {
                    use std::os::unix::process::CommandExt as _;
                    let mut c = Command::new(&prog.program);
                    c.process_group(0);
                    c
                }
            };
            cmd.args(&prog.args);
            if prog.env_clear {
                cmd.env_clear();
            }
            for (k, v) in &prog.env {
                cmd.env(k, v);
            }
            cmd.env("LINES", size.rows.to_string())
                .env("COLUMNS", size.cols.to_string());
            if let Some(d) = &prog.cwd {
                cmd.current_dir(d);
            }
            cmd.stdin(Stdio::from(slave.try_clone()?))
                .stdout(Stdio::from(slave.try_clone()?))
                .stderr(Stdio::from(slave));
            let child = cmd
                .spawn()
                .map_err(|e| format!("spawning {}: {e}", prog.program.display()))?;
            Ok(Self {
                master,
                child,
                winsize: size,
                transcript: Vec::new(),
                outbox: Vec::new(),
                eof: false,
                status: None,
            })
        }

        /// Queues bytes for the program, as if typed on the keyboard.
        pub fn send(&mut self, bytes: &[u8]) {
            self.outbox.extend_from_slice(bytes);
        }

        /// Everything the program has written so far, exactly.
        pub fn transcript(&self) -> &[u8] {
            &self.transcript
        }

        /// The program has closed the terminal.
        pub fn exited(&self) -> bool {
            self.eof
        }

        /// Exit status once known.
        pub fn status(&mut self) -> Option<ExitStatus> {
            if self.status.is_none() {
                self.status = self.child.try_wait().ok().flatten();
            }
            self.status
        }

        /// Tells the program the terminal size changed (`TIOCSWINSZ`, which
        /// also sends `SIGWINCH` to the foreground process group).
        pub fn resize(&mut self, size: Size) -> Result<(), BoxError> {
            if size != self.winsize {
                tcsetwinsize(&self.master, winsize(size))?;
                self.winsize = size;
            }
            Ok(())
        }

        fn flush(&mut self) -> Result<(), BoxError> {
            while !self.outbox.is_empty() {
                match rustix::io::write(&self.master, &self.outbox) {
                    Ok(0) => break,
                    Ok(n) => {
                        self.outbox.drain(..n);
                    }
                    Err(Errno::AGAIN | Errno::INTR) => break,
                    Err(Errno::IO) => {
                        self.eof = true;
                        self.outbox.clear();
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(())
        }

        /// Reads what is available; returns the number of bytes fed.
        fn read_some(&mut self, engine: &mut dyn Engine) -> Result<usize, BoxError> {
            let mut buf = [0u8; 16 * 1024];
            let mut total = 0;
            loop {
                match rustix::io::read(&self.master, &mut buf) {
                    Ok(0) => {
                        self.eof = true;
                        break;
                    }
                    Ok(n) => {
                        let chunk = &buf[..n];
                        self.transcript.extend_from_slice(chunk);
                        engine.feed(chunk);
                        // Answer at once: the program may be waiting.
                        let replies = engine.take_replies();
                        self.outbox.extend_from_slice(&replies);
                        self.flush()?;
                        total += n;
                    }
                    Err(Errno::AGAIN | Errno::INTR) => break,
                    // Linux reports EIO on the master once every slave fd is closed.
                    Err(Errno::IO) => {
                        self.eof = true;
                        break;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            // Mirror engine-driven size changes (DECCOLM) to the program.
            let s = engine.size();
            if s != self.winsize {
                self.resize(s)?;
            }
            Ok(total)
        }

        /// Pumps bytes both ways until a pause (no output for `pace.idle`,
        /// outbox flushed, engine at ground), the program exits, or
        /// `pace.max` elapses. An engine that never returns to ground counts
        /// as paused after four idle periods, so a broken engine cannot hang
        /// the run.
        pub fn run_until_idle(
            &mut self,
            engine: &mut dyn Engine,
            pace: Pace,
        ) -> Result<Wait, BoxError> {
            self.pump(engine, pace, true)
        }

        /// Pumps until the program exits or `max` elapses.
        pub fn run_until_exit(
            &mut self,
            engine: &mut dyn Engine,
            max: Duration,
        ) -> Result<Wait, BoxError> {
            self.pump(engine, super::Pace::new(max, max), false)
        }

        fn pump(
            &mut self,
            engine: &mut dyn Engine,
            pace: Pace,
            stop_on_idle: bool,
        ) -> Result<Wait, BoxError> {
            let start = Instant::now();
            let mut last = Instant::now();
            loop {
                self.flush()?;
                if self.eof {
                    // Drain anything left, then report.
                    self.status();
                    return Ok(Wait::Exited);
                }
                let now = Instant::now();
                if now.duration_since(start) >= pace.max {
                    return Ok(Wait::Deadline);
                }
                let quiet = now.duration_since(last);
                if stop_on_idle
                    && self.outbox.is_empty()
                    && quiet >= pace.idle
                    && (engine.at_ground() || quiet >= pace.idle * 4)
                {
                    return Ok(Wait::Idle);
                }
                let mut wait = pace.max.saturating_sub(now.duration_since(start));
                if stop_on_idle {
                    wait = wait.min(
                        pace.idle
                            .saturating_sub(quiet)
                            .max(Duration::from_millis(1)),
                    );
                }
                wait = wait.min(Duration::from_millis(50));
                let mut flags = PollFlags::IN;
                if !self.outbox.is_empty() {
                    flags |= PollFlags::OUT;
                }
                let mut fds = [PollFd::new(&self.master, flags)];
                // `wait` is at most 50 ms, so whole seconds are always 0.
                let ts = rustix::event::Timespec {
                    tv_sec: 0,
                    tv_nsec: wait.subsec_nanos().into(),
                };
                match poll(&mut fds, Some(&ts)) {
                    Ok(_) | Err(Errno::INTR) => {}
                    Err(e) => return Err(e.into()),
                }
                let rev = fds[0].revents();
                if rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
                    && (self.read_some(engine)? > 0 || rev.contains(PollFlags::HUP))
                {
                    last = Instant::now();
                    if rev.contains(PollFlags::HUP) && !rev.contains(PollFlags::IN) {
                        self.eof = true;
                    }
                }
            }
        }

        /// Stops the program (SIGKILL) and reaps it.
        pub fn kill(&mut self) {
            if self.status().is_none() {
                let _ = self.child.kill();
                self.status = self.child.wait().ok();
            }
        }
    }

    impl Drop for Bridge {
        fn drop(&mut self) {
            self.kill();
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use std::process::ExitStatus;
    use std::time::Duration;

    use super::{Pace, Program, Wait};
    use crate::{BoxError, Engine};
    use hermitty_vt_core::Size;

    /// Stub: no PTY bridge on this platform yet (a ConPTY backend is planned).
    #[derive(Debug)]
    pub struct Bridge(());

    impl Bridge {
        /// Always fails on this platform.
        pub fn spawn(prog: &Program, size: Size) -> Result<Self, BoxError> {
            let _ = (prog, size);
            Err("the PTY bridge is only implemented on Unix so far".into())
        }
        /// Unreachable on this platform.
        pub fn send(&mut self, bytes: &[u8]) {
            let _ = bytes;
        }
        /// Unreachable on this platform.
        pub fn transcript(&self) -> &[u8] {
            &[]
        }
        /// Unreachable on this platform.
        pub fn exited(&self) -> bool {
            true
        }
        /// Unreachable on this platform.
        pub fn status(&mut self) -> Option<ExitStatus> {
            None
        }
        /// Unreachable on this platform.
        pub fn resize(&mut self, size: Size) -> Result<(), BoxError> {
            let _ = size;
            Err("unsupported".into())
        }
        /// Unreachable on this platform.
        pub fn run_until_idle(
            &mut self,
            engine: &mut dyn Engine,
            pace: Pace,
        ) -> Result<Wait, BoxError> {
            let _ = (engine, pace);
            Err("unsupported".into())
        }
        /// Unreachable on this platform.
        pub fn run_until_exit(
            &mut self,
            engine: &mut dyn Engine,
            max: Duration,
        ) -> Result<Wait, BoxError> {
            let _ = (engine, max);
            Err("unsupported".into())
        }
        /// Unreachable on this platform.
        pub fn kill(&mut self) {}
    }
}

pub use imp::Bridge;

/// Convenience: is `size` a usable PTY size?
pub fn valid_size(size: Size) -> bool {
    size.cols > 0 && size.rows > 0
}
