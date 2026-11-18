//! Runs a helper process with a request on its standard input and a
//! capped answer on its standard output, within a deadline. Shared by the
//! `tool` and `systemd-creds` backends. Secrets travel only through the
//! pipes (never the command line or the environment) and every buffer
//! that held one is wiped.

use std::io::{Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

/// Longest standard-error text kept for a message.
const STDERR_CAP: u64 = 4 << 10;

/// What a helper answered.
pub(crate) struct Output {
    pub status: ExitStatus,
    pub stdout: Zeroizing<Vec<u8>>,
    /// Read by the Linux-only `systemd_creds` store (unused on phones).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub stderr: String,
}

/// Why a helper gave no answer.
#[derive(Debug)]
pub(crate) enum RunError {
    /// It could not be started (missing, not executable).
    Spawn(std::io::Error),
    /// It did not finish within the deadline (killed).
    TimedOut,
    /// It wrote more than the cap.
    TooLarge,
}

/// Runs `cmd` with `input` on standard input; keeps at most `cap` bytes of
/// standard output (more is [`RunError::TooLarge`]).
pub(crate) fn run(
    cmd: &mut Command,
    input: &[u8],
    cap: usize,
    timeout: Duration,
) -> Result<Output, RunError> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(RunError::Spawn)?;
    let mut stdin = child.stdin.take();
    let input = Zeroizing::new(input.to_vec());
    let writer = std::thread::spawn(move || {
        if let Some(s) = stdin.as_mut() {
            // A helper that exits early closes the pipe; its answer says why.
            let _ = s.write_all(&input);
        }
        drop(stdin);
        drop(input);
    });
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut buf = Zeroizing::new(Vec::new());
        if let Some(s) = stdout {
            let _ = s.take(cap as u64 + 1).read_to_end(&mut buf);
        }
        buf
    });
    let stderr = child.stderr.take();
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stderr {
            let _ = s.take(STDERR_CAP).read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).trim().to_owned()
    });
    let end = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(2)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                // The threads end when the pipes close; a descendant that
                // still holds one must not hold this caller too.
                drop((writer, reader, err_reader));
                return Err(RunError::TimedOut);
            }
        }
    };
    let _ = writer.join();
    let stdout = reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    if stdout.len() > cap {
        return Err(RunError::TooLarge);
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}
