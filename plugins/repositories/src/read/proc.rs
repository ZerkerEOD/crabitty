//! Running the product's command line and `gh`: no input, no shell, the
//! output through pipes, a limit in time and size, and an end at once when
//! nobody waits for the answer any more. (git is run by
//! `crabitty_gitread::run` alone.)

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// Most bytes of error output kept.
const MAX_ERR: usize = 16 << 10;
/// How long the pipes may stay open after the program itself ended.
const PIPES: Duration = Duration::from_secs(1);
/// Between two looks at the clock and at whether the answer is wanted.
const STEP: Duration = Duration::from_millis(15);

/// What a program gave.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    /// Its exit code; `None` when a signal ended it.
    pub code: Option<i32>,
    /// Everything it wrote.
    pub out: Vec<u8>,
    /// The beginning of what it wrote as errors.
    pub err: Vec<u8>,
}

/// Why there is no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    /// The program is not there.
    NotFound,
    /// It could not be started: the system's words.
    Start(String),
    /// It ran longer than its limit and was ended.
    TimedOut,
    /// It wrote more than its limit and was ended.
    TooMuch,
    /// Nobody waits for the answer any more; it was ended.
    Cancelled,
}

enum Said {
    /// Everything of the output, or `None` past the limit.
    Out(Option<Vec<u8>>),
    Err(Vec<u8>),
}

fn read_out(mut r: impl Read, max: usize, tx: &Sender<Said>) {
    let mut all = Vec::new();
    let mut chunk = [0u8; 16 << 10];
    loop {
        match r.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) if all.len() + n > max => {
                let _ = tx.send(Said::Out(None));
                return;
            }
            Ok(n) => all.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let _ = tx.send(Said::Out(Some(all)));
}

fn read_err(mut r: impl Read, tx: &Sender<Said>) {
    let mut kept = Vec::new();
    let mut chunk = [0u8; 4 << 10];
    loop {
        match r.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let room = MAX_ERR - kept.len();
                kept.extend_from_slice(&chunk[..n.min(room)]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let _ = tx.send(Said::Err(kept));
}

/// Runs `cmd` for at most `time`, reading at most `max` bytes of output;
/// ends it (and what it started) as soon as `cancelled` says so.
///
/// # Errors
/// [`Stop`] says why there is no answer; there is never a part of one.
pub fn run(
    mut cmd: Command,
    time: Duration,
    max: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<Output, Stop> {
    let deadline = Instant::now() + time;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A group of its own, so that all of it can be ended.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    // CREATE_NO_WINDOW: it gets no part of the console the screen draws on.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Stop::NotFound
        } else {
            Stop::Start(super::text::clean(&e.to_string(), super::text::SUBJECT))
        }
    })?;
    let (tx, rx) = mpsc::channel();
    let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
        end(&mut child);
        return Err(Stop::Start("its output cannot be read".to_owned()));
    };
    let tx2 = tx.clone();
    std::thread::spawn(move || read_out(out, max, &tx));
    std::thread::spawn(move || read_err(err, &tx2));

    let (mut out, mut err) = (None, None);
    let mut code = None;
    let mut ended: Option<Instant> = None;
    loop {
        match rx.recv_timeout(STEP) {
            Ok(Said::Out(None)) => {
                end(&mut child);
                return Err(Stop::TooMuch);
            }
            Ok(Said::Out(o)) => out = o,
            Ok(Said::Err(e)) => err = Some(e),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(STEP),
        }
        if ended.is_none() {
            match child.try_wait() {
                Ok(Some(s)) => {
                    code = s.code();
                    ended = Some(Instant::now());
                }
                Ok(None) => {}
                Err(e) => {
                    end(&mut child);
                    return Err(Stop::Start(e.to_string()));
                }
            }
        }
        if ended.is_some() && out.is_some() && err.is_some() {
            return Ok(Output {
                code,
                out: out.unwrap_or_default(),
                err: err.unwrap_or_default(),
            });
        }
        let stop = if cancelled() {
            Stop::Cancelled
        } else if Instant::now() >= deadline || ended.is_some_and(|t| t.elapsed() > PIPES) {
            Stop::TimedOut
        } else {
            continue;
        };
        if ended.is_none() {
            end(&mut child);
        }
        return Err(stop);
    }
}

/// Ends `child`, which has not been waited for yet, and everything it
/// started that stayed with it. The workspace allows no direct system call
/// here, so the system's own tools do it.
fn end(child: &mut Child) {
    let id = child.id().to_string();
    #[cfg(unix)]
    let mut tool = {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "kill -s KILL -- \"-$1\"", "sh", &id]);
        c
    };
    #[cfg(not(unix))]
    let mut tool = {
        let root = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        let mut c = Command::new(root.join("System32").join("taskkill.exe"));
        c.args(["/F", "/T", "/PID", &id]);
        c
    };
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut tool, 0x0800_0000);
    let _ = tool
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(line: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", line]);
        c
    }

    const LONG: Duration = Duration::from_secs(20);

    // Broken, an answer would be lost, cut short, or mixed with errors.
    #[test]
    fn the_whole_answer_or_nothing() {
        let got = run(sh("echo out; echo bad >&2; exit 3"), LONG, 100, &|| false);
        assert_eq!(
            got,
            Ok(Output {
                code: Some(3),
                out: b"out\n".to_vec(),
                err: b"bad\n".to_vec()
            })
        );
        let big = run(sh("yes | head -c 100000"), LONG, 1000, &|| false);
        assert_eq!(big, Err(Stop::TooMuch));
        let none = run(Command::new("/no/such/program"), LONG, 10, &|| false);
        assert_eq!(none, Err(Stop::NotFound));
    }

    // Broken, a program that hangs would keep the screen waiting, or what
    // it had started would go on after the screen closed.
    #[test]
    fn a_program_that_hangs_is_ended_with_what_it_started() {
        let t = super::super::files::testing::Temp::new("proc");
        let mark = t.path().join("mark");
        let line = format!("(sleep 3; echo x > '{}') & sleep 30", mark.display());
        let begun = Instant::now();
        let got = run(sh(&line), Duration::from_millis(300), 100, &|| false);
        assert_eq!(got, Err(Stop::TimedOut));
        assert!(begun.elapsed() < Duration::from_secs(3));
        let begun = Instant::now();
        let got = run(sh("sleep 30"), LONG, 100, &|| true);
        assert_eq!(got, Err(Stop::Cancelled));
        assert!(begun.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_secs(4));
        assert!(!mark.exists(), "what it started went on");
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    // Broken, an answer would be lost on Windows, or a program that hangs
    // would keep the screen waiting.
    #[test]
    fn answers_and_limits() {
        let cmd = |line: &str| {
            let mut c = Command::new("cmd.exe");
            c.args(["/D", "/C", line]);
            c
        };
        let long = Duration::from_secs(20);
        let got = run(cmd("echo out& exit 3"), long, 100, &|| false).expect("an answer");
        assert_eq!((got.code, got.out.as_slice()), (Some(3), &b"out\r\n"[..]));
        let begun = Instant::now();
        let hang = run(
            cmd("ping -n 30 127.0.0.1"),
            Duration::from_millis(500),
            1 << 20,
            &|| false,
        );
        assert_eq!(hang, Err(Stop::TimedOut));
        assert!(begun.elapsed() < Duration::from_secs(15));
    }
}
