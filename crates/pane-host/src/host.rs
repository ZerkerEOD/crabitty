//! The pane host's work on Windows: serve the control pipe, start the
//! pane when its owner asks, hand the pane's handles to its holder and to
//! a claimant, and carry out what `state.rs` decides. Every system call is
//! the pty crate's (`crabitty_pty::hosted`, `crabitty_pty::winpipe`).
//!
//! Threads: one accepts connections, one per connection reads its frames,
//! one waits for the program; all of them report to the main thread over
//! one channel, and only the main thread decides and writes.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use crabitty_pty::WinSize;
use crabitty_pty::hosted::{self, HostPane};
use crabitty_pty::hostwire::{self, HostMsg};
use crabitty_pty::winpipe::{ControlListener, PipeConn};

use crate::state::{Action, ConnId, Host};

/// How long a new connection may take to send its first frame.
const FIRST_FRAME: Duration = Duration::from_secs(10);
/// How long the other end may take to take one answer.
const ANSWER: Duration = Duration::from_secs(5);
/// How long the main thread sleeps when nothing is due.
const IDLE: Duration = Duration::from_secs(3600);

enum Event {
    Connected { conn: ConnId, pipe: Arc<PipeConn> },
    Frame { conn: ConnId, msg: HostMsg },
    Gone { conn: ConnId },
    ChildExited,
}

/// `--pipe <name> --owner <process id>`, as the owner starts the host.
fn parse(args: &[OsString]) -> Option<(String, u32)> {
    let [p, pipe, o, owner] = args else {
        return None;
    };
    if p.to_str() != Some("--pipe") || o.to_str() != Some("--owner") {
        return None;
    }
    let pipe = pipe.to_str()?.to_owned();
    let owner: u32 = owner.to_str()?.parse().ok()?;
    (hostwire::pipe_name_ok(&pipe) && owner != 0).then_some((pipe, owner))
}

/// Runs the host; returns only when it cannot start (the host otherwise
/// ends with `std::process::exit` once `state.rs` says so).
pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let Some((pipe, owner)) = parse(args) else {
        eprintln!(
            "{}: started by the terminal for one pane; it takes --pipe and --owner",
            crabitty_brand::PANE_HOST_BINARY_NAME
        );
        return ExitCode::from(2);
    };
    let listener = match ControlListener::bind(&pipe) {
        Ok(l) => Arc::new(l),
        Err(e) => {
            eprintln!(
                "{}: cannot open the control pipe: {e}",
                crabitty_brand::PANE_HOST_BINARY_NAME
            );
            return ExitCode::from(1);
        }
    };
    let (tx, rx) = mpsc::channel();
    accept_in_background(listener, tx.clone());
    let mut run = Run {
        state: Host::new(owner, Instant::now()),
        conns: HashMap::new(),
        pane: None,
        tx,
    };
    loop {
        let now = Instant::now();
        let wait = run
            .state
            .next_wake()
            .map_or(IDLE, |t| t.saturating_duration_since(now));
        let actions = match rx.recv_timeout(wait) {
            Ok(Event::Connected { conn, pipe }) => {
                run.conns.insert(conn, pipe);
                Vec::new()
            }
            Ok(Event::Frame { conn, msg }) => match run.conns.get(&conn).map(|c| c.peer_pid()) {
                Some(pid) => run.state.frame(conn, pid, msg, Instant::now()),
                // Hung up by us meanwhile.
                None => Vec::new(),
            },
            Ok(Event::Gone { conn }) => {
                run.conns.remove(&conn);
                run.state.gone(conn, Instant::now())
            }
            Ok(Event::ChildExited) => run.state.child_exited(Instant::now()),
            Err(RecvTimeoutError::Timeout) => run.state.tick(Instant::now()),
            // The main thread keeps a sender: this does not happen.
            Err(RecvTimeoutError::Disconnected) => vec![Action::Exit],
        };
        run.carry_out(actions);
    }
}

/// Accepts connections on a thread of its own; each gets a reader thread.
fn accept_in_background(listener: Arc<ControlListener>, tx: Sender<Event>) {
    let spawned = std::thread::Builder::new()
        .name("pane-host-accept".into())
        .spawn(move || {
            let mut next: ConnId = 1;
            loop {
                let pipe = match listener.accept() {
                    Ok(p) => Arc::new(p),
                    Err(_) => {
                        // A failed instance: try again, but never spin.
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                };
                let conn = next;
                next += 1;
                if tx
                    .send(Event::Connected {
                        conn,
                        pipe: Arc::clone(&pipe),
                    })
                    .is_err()
                {
                    return;
                }
                read_in_background(conn, pipe, tx.clone());
            }
        });
    if spawned.is_err() {
        // Without connections nobody can open a pane: the owner's connect
        // times out and the wait for an open ends this host.
        eprintln!(
            "{}: cannot start the thread that takes connections",
            crabitty_brand::PANE_HOST_BINARY_NAME
        );
    }
}

/// Reads the frames of one connection on a thread of its own. The first
/// frame must come within [`FIRST_FRAME`]; a bad frame ends the
/// connection.
fn read_in_background(conn: ConnId, pipe: Arc<PipeConn>, tx: Sender<Event>) {
    let gone_tx = tx.clone();
    let spawned = std::thread::Builder::new()
        .name("pane-host-read".into())
        .spawn(move || {
            let mut timeout = Some(FIRST_FRAME);
            loop {
                match pipe.read_frame(timeout) {
                    Ok(Some(msg)) => {
                        timeout = None;
                        if tx.send(Event::Frame { conn, msg }).is_err() {
                            return;
                        }
                    }
                    _ => {
                        let _ = tx.send(Event::Gone { conn });
                        return;
                    }
                }
            }
        });
    if spawned.is_err() {
        let _ = gone_tx.send(Event::Gone { conn });
    }
}

/// The main thread's things.
struct Run {
    state: Host,
    conns: HashMap<ConnId, Arc<PipeConn>>,
    pane: Option<HostPane>,
    tx: Sender<Event>,
}

impl Run {
    fn carry_out(&mut self, actions: Vec<Action>) {
        let mut queue: VecDeque<Action> = actions.into();
        while let Some(a) = queue.pop_front() {
            match a {
                Action::Start { conn, spawn } => {
                    let ok = self.start(conn, &spawn);
                    queue.extend(self.state.started(conn, ok));
                }
                Action::Give { conn } => {
                    let ok = self.give(conn);
                    if !ok {
                        self.hang_up(conn);
                    }
                    queue.extend(self.state.given(conn, ok));
                }
                Action::Resize([cols, rows, pixel_width, pixel_height]) => {
                    if let Some(p) = &self.pane {
                        let _ = p.resize(WinSize {
                            cols,
                            rows,
                            pixel_width,
                            pixel_height,
                        });
                    }
                }
                Action::Reply { conn, msg } => {
                    if let Some(c) = self.conns.get(&conn) {
                        let _ = c.write_frame(&msg, Some(ANSWER));
                    }
                }
                Action::Hangup(conn) => self.hang_up(conn),
                Action::ClosePane => {
                    if let Some(p) = &self.pane {
                        p.close();
                    }
                }
                Action::Drain => {
                    if let Some(p) = &self.pane {
                        p.drain();
                    }
                }
                Action::EndJob => {
                    if let Some(p) = &self.pane {
                        p.end_job();
                    }
                }
                // Every answer above was written to the pipe before this
                // (writes wait for their completion), and an answer
                // written stays readable after this process is gone.
                Action::Exit => std::process::exit(0),
            }
        }
    }

    fn hang_up(&mut self, conn: ConnId) {
        if let Some(c) = self.conns.remove(&conn) {
            c.hang_up();
        }
    }

    /// Starts the program and gives the pane to `conn`; `false` when
    /// either failed (a started program is then ended again).
    fn start(&mut self, conn: ConnId, spawn: &hostwire::SpawnMsg) -> bool {
        let Some(c) = self.conns.get(&conn).cloned() else {
            return false;
        };
        let pane = match HostPane::spawn(&hosted::spawn_options(spawn)) {
            Ok(p) => p,
            Err(e) => {
                let _ = c.write_frame(&HostMsg::Failed(text(&e.to_string())), Some(ANSWER));
                return false;
            }
        };
        let given = pane
            .give(c.peer_pid())
            .and_then(|h| c.write_frame(&HostMsg::Opened(h), Some(ANSWER)));
        if let Err(e) = given {
            let _ = c.write_frame(
                &HostMsg::Failed(text(&format!("the pane could not be handed over: {e}"))),
                Some(ANSWER),
            );
            pane.close();
            pane.end_job();
            return false;
        }
        if let Some(mut child) = pane.take_child() {
            let tx = self.tx.clone();
            // `Child::wait` closes the pseudoconsole once the program has
            // ended, as for a pane in the holder's own process.
            // Without that thread the program's end is not seen; the pane
            // still ends when its holder goes (state.rs gives it up).
            let _ = std::thread::Builder::new()
                .name("pane-host-wait".into())
                .spawn(move || {
                    let _ = child.wait();
                    let _ = tx.send(Event::ChildExited);
                });
        }
        self.pane = Some(pane);
        true
    }

    /// Gives the pane to the claimant `conn`; `false` when that failed
    /// (the claimant is told, the pane stays as it was).
    fn give(&mut self, conn: ConnId) -> bool {
        let (Some(p), Some(c)) = (&self.pane, self.conns.get(&conn)) else {
            return false;
        };
        match p.give(c.peer_pid()) {
            Ok(h) => c.write_frame(&HostMsg::Claimed(h), Some(ANSWER)).is_ok(),
            Err(e) => {
                let _ = c.write_frame(
                    &HostMsg::Failed(text(&format!("the pane could not be handed over: {e}"))),
                    Some(ANSWER),
                );
                false
            }
        }
    }
}

/// A message cut to what a frame carries.
fn text(s: &str) -> String {
    let mut end = s.len().min(hostwire::MAX_TEXT);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows the host accepting arguments the owner never
    /// gives (a pipe on another computer, no owner, extra words).
    #[test]
    fn only_the_owners_arguments_are_taken() {
        let a = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        let pipe = hostwire::control_pipe_name("d", "S-1-5-21-1-2-3-1001", "0a");
        assert_eq!(
            parse(&a(&["--pipe", &pipe, "--owner", "42"])),
            Some((pipe.clone(), 42))
        );
        assert_eq!(parse(&a(&["--pipe", &pipe, "--owner", "0"])), None);
        assert_eq!(
            parse(&a(&["--pipe", r"\\host\pipe\x", "--owner", "42"])),
            None
        );
        assert_eq!(parse(&a(&["--owner", "42", "--pipe", &pipe])), None);
        assert_eq!(parse(&a(&["--pipe", &pipe, "--owner", "42", "x"])), None);
    }
}
