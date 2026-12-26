//! Running the product's command line and `gh`: no input, no shell, the
//! output through pipes, a limit in time and size, and an end at once when
//! nobody waits for the answer any more. (git is run by
//! `crabitty_gitread::run` alone.)

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use crabitty_hoststat::tree::{self, Tree};

/// Most bytes of error output kept.
const MAX_ERR: usize = 16 << 10;
/// How long error output may stay open after the program itself ended.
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
    tree::prepare(&mut cmd);
    let not_started = |e: &std::io::Error| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Stop::NotFound
        } else {
            Stop::Start(super::text::clean(&e.to_string(), super::text::SUBJECT))
        }
    };
    let mut child = cmd.spawn().map_err(|e| not_started(&e))?;
    let tree = Tree::hold(&mut child).map_err(|e| not_started(&e))?;
    let (tx, rx) = mpsc::channel();
    let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
        end(&tree, child);
        return Err(Stop::Start("its output cannot be read".to_owned()));
    };
    let tx2 = tx.clone();
    std::thread::spawn(move || read_out(out, max, &tx));
    std::thread::spawn(move || read_err(err, &tx2));

    let (mut out, mut err) = (None, None);
    // It is not waited for before its output has ended: until then its
    // number is its own and all of it can be ended by it.
    let mut ended: Option<(Option<i32>, Instant)> = None;
    loop {
        match rx.recv_timeout(STEP) {
            Ok(Said::Out(None)) => {
                end(&tree, child);
                return Err(Stop::TooMuch);
            }
            Ok(Said::Out(o)) => out = o,
            Ok(Said::Err(e)) => err = Some(e),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(STEP),
        }
        if out.is_some() && ended.is_none() {
            match child.try_wait() {
                Ok(Some(s)) => ended = Some((s.code(), Instant::now())),
                Ok(None) => {}
                Err(e) => {
                    end(&tree, child);
                    return Err(not_started(&e));
                }
            }
        }
        if let Some((code, at)) = ended {
            // Something it left behind on purpose may hold its error
            // output; the answer does not wait for that.
            if err.is_some() || at.elapsed() > PIPES {
                return Ok(Output {
                    code,
                    out: out.unwrap_or_default(),
                    err: err.unwrap_or_default(),
                });
            }
            continue;
        }
        let stop = if cancelled() {
            Stop::Cancelled
        } else if Instant::now() >= deadline {
            Stop::TimedOut
        } else {
            continue;
        };
        end(&tree, child);
        return Err(stop);
    }
}

/// Ends `child`, which has not been waited for yet, and everything it
/// started. Its end is taken on a thread of its own: a program stuck in
/// the system (a dead network disk) must not hold the screen.
fn end(tree: &Tree, mut child: Child) {
    tree.end(&mut child);
    std::thread::spawn(move || child.wait());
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

    // Broken, a program that leaves another one behind on purpose would
    // hold its own answer back, or that other one would be ended.
    #[test]
    fn something_left_behind_does_not_hold_the_answer() {
        let t = super::super::files::testing::Temp::new("proc-left");
        let mark = t.path().join("mark");
        let line = format!(
            "(sleep 3; echo x > '{}') > /dev/null & echo done",
            mark.display()
        );
        let begun = Instant::now();
        let got = run(sh(&line), LONG, 100, &|| false).expect("an answer");
        assert_eq!((got.code, got.out.as_slice()), (Some(0), &b"done\n"[..]));
        assert!(begun.elapsed() < Duration::from_millis(2_800));
        let until = Instant::now() + LONG;
        while !mark.exists() {
            assert!(Instant::now() < until, "it was ended");
            std::thread::sleep(Duration::from_millis(20));
        }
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
        assert_eq!(
            run(Command::new("no-such-program.exe"), long, 10, &|| false),
            Err(Stop::NotFound)
        );
    }

    // Broken, what a program had started would go on after the screen
    // closed: the inner one would write its file.
    #[test]
    fn what_it_started_ends_with_it() {
        let t = super::super::files::testing::Temp::new("proc");
        let mark = t.path().join("mark");
        let inner = t.file(
            "inner.bat",
            &format!(
                "@ping -n 5 127.0.0.1 >nul\r\n@echo x>\"{}\"\r\n",
                mark.display()
            ),
        );
        let begun = Instant::now();
        let mut c = Command::new("cmd.exe");
        c.args(["/D", "/C"]).arg(inner);
        let got = run(c, Duration::from_secs(60), 100, &|| {
            begun.elapsed() > Duration::from_secs(1)
        });
        assert_eq!(got, Err(Stop::Cancelled));
        assert!(begun.elapsed() < Duration::from_secs(4));
        std::thread::sleep(Duration::from_secs(7));
        assert!(!mark.exists(), "what it started went on");
    }
}
