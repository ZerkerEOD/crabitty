//! Helpers shared by the PTY integration tests (renderer spec section 13.3).
//!
//! The reader runs on its own thread, as the pane IO thread does in the core
//! (spec section 4.1); tests wait on the collected bytes with a deadline so
//! a broken PTY fails the test instead of hanging it.

#![allow(dead_code)]

use std::ffi::OsString;
use std::io::{Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crabitty_pty::{Command, ConptySource, PtyReader, PtyWriter, SpawnOptions, WinSize};

/// Generous: CI runners are slow and shared.
pub const TIMEOUT: Duration = Duration::from_secs(20);

pub const SIZE: WinSize = WinSize {
    cols: 80,
    rows: 24,
    pixel_width: 640,
    pixel_height: 384,
};

pub fn command(program: &str, args: &[&str]) -> Command {
    Command {
        program: program.into(),
        args: args.iter().map(OsString::from).collect(),
        inherit_env: true,
        ..Command::default()
    }
}

/// An interactive `sh` that keeps no history file. Bash as `sh` would
/// otherwise add the lines a test types to the history file in the home
/// folder of whoever runs the tests.
pub fn shell(args: &[&str]) -> Command {
    let mut shell = command("sh", args);
    shell
        .env
        .push(("HISTFILE".into(), Some("/dev/null".into())));
    shell
}

pub fn options(command: Command) -> SpawnOptions {
    SpawnOptions {
        command,
        size: SIZE,
        conpty: ConptySource::Auto,
    }
}

#[derive(Default)]
struct State {
    bytes: Vec<u8>,
    eof: bool,
    error: Option<String>,
}

/// Drains a [`PtyReader`] on a thread into a buffer the test can wait on.
pub struct Collector {
    shared: Arc<(Mutex<State>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl Collector {
    pub fn start(mut reader: PtyReader) -> Self {
        Self::start_with_buffer(move |buf| reader.read(buf), 64 * 1024)
    }

    pub fn start_with_buffer(
        mut read: impl FnMut(&mut [u8]) -> std::io::Result<usize> + Send + 'static,
        size: usize,
    ) -> Self {
        let shared = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::spawn(move || {
            let mut buf = vec![0u8; size];
            loop {
                let result = read(&mut buf);
                let (lock, cvar) = &*thread_shared;
                let mut state = lock.lock().unwrap();
                match result {
                    Ok(0) => {
                        state.eof = true;
                        cvar.notify_all();
                        return;
                    }
                    Ok(n) => state.bytes.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        state.error = Some(e.to_string());
                        state.eof = true;
                        cvar.notify_all();
                        return;
                    }
                }
                cvar.notify_all();
            }
        });
        Self {
            shared,
            thread: Some(thread),
        }
    }

    /// Waits until `pred(output)` holds; panics with the output on timeout.
    pub fn wait_for(&self, what: &str, pred: impl Fn(&[u8]) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap();
        loop {
            if pred(&state.bytes) {
                return;
            }
            let now = Instant::now();
            if now >= deadline || state.eof {
                panic!(
                    "timed out or EOF waiting for {what}; eof={}, error={:?}, output={:?}",
                    state.eof,
                    state.error,
                    String::from_utf8_lossy(&state.bytes)
                );
            }
            state = cvar.wait_timeout(state, deadline - now).unwrap().0;
        }
    }

    /// Waits until the output contains `needle`.
    pub fn wait_contains(&self, needle: &str) {
        self.wait_for(needle, |b| contains(b, needle.as_bytes()));
    }

    /// Waits for end of output and returns everything read. Panics on a
    /// read error or timeout.
    pub fn wait_eof(mut self) -> Vec<u8> {
        let deadline = Instant::now() + TIMEOUT;
        {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap();
            while !state.eof {
                let now = Instant::now();
                assert!(
                    now < deadline,
                    "no EOF; output so far {:?}",
                    String::from_utf8_lossy(&state.bytes)
                );
                state = cvar.wait_timeout(state, deadline - now).unwrap().0;
            }
            assert!(state.error.is_none(), "read error: {:?}", state.error);
        }
        self.thread.take().unwrap().join().unwrap();
        let (lock, _) = &*self.shared;
        std::mem::take(&mut lock.lock().unwrap().bytes)
    }

    pub fn output(&self) -> Vec<u8> {
        self.shared.0.lock().unwrap().bytes.clone()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.output()).into_owned()
    }
}

pub fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|w| w == needle)
}

pub fn send(writer: &mut PtyWriter, bytes: &[u8]) {
    writer.write_all(bytes).unwrap();
    writer.flush().unwrap();
}

/// Runs `f` on a thread and fails if it does not finish within [`TIMEOUT`].
pub fn with_timeout<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(TIMEOUT)
        .unwrap_or_else(|_| panic!("{what} did not finish within {TIMEOUT:?}"))
}
