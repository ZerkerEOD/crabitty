//! An adapter on a thread of its own.
//!
//! A request to a desktop can take as long as its deadline, and finding
//! a window that was just shown can take two seconds. The thread that
//! draws must never wait for either, so it hands the work to this thread
//! and reads the results when it is woken.
//!
//! The thread sleeps until there is a command or the desktop has sent an
//! event; it has no timer.

use std::io::{Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, Sender};

use rustix::event::{PollFd, PollFlags};

use crate::{Caps, Change, Desktop, Done, Expect, Handle, PlaceError, Placement, Placer};

/// What the thread tells the shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Report {
    /// The adapter is ready, or what it can do has changed.
    State {
        /// The desktop it serves.
        desktop: Desktop,
        /// What it can do now.
        caps: Caps,
    },
    /// The window shown under `key` was found.
    Placed {
        /// The key the shell gave with the window.
        key: u64,
        /// What the window was given and where it is.
        done: Done,
    },
    /// The window shown under `key` was not placed.
    Unplaced {
        /// The key the shell gave with the window.
        key: u64,
        /// Why.
        error: PlaceError,
    },
    /// A window moved or closed.
    Changed(Change),
}

enum Command {
    Place {
        key: u64,
        expect: Expect,
        want: Placement,
    },
    Forget(Handle),
    Refresh,
    Stop,
}

/// The shell's end of the thread.
#[derive(Debug)]
pub struct Worker {
    commands: Sender<Command>,
    reports: Receiver<Report>,
    wake: UnixStream,
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Place { .. } => "Place",
            Self::Forget(_) => "Forget",
            Self::Refresh => "Refresh",
            Self::Stop => "Stop",
        })
    }
}

impl Worker {
    /// Starts the thread. `make` builds the adapter on the thread, so it
    /// may open sockets and wait for a reply. `notify` is called on the
    /// thread after it has put reports where [`Worker::reports`] finds
    /// them; it should do no more than wake the shell.
    ///
    /// # Errors
    ///
    /// The thread or its wake-up channel could not be made.
    pub fn start(
        make: impl FnOnce() -> Box<dyn Placer + Send> + Send + 'static,
        notify: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let (wake, woken) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        woken.set_nonblocking(true)?;
        let (commands, inbox) = mpsc::channel();
        let (outbox, reports) = mpsc::channel();
        std::thread::Builder::new()
            .name("placement".to_owned())
            .spawn(move || run(make(), &inbox, &outbox, &woken, &notify))?;
        Ok(Self {
            commands,
            reports,
            wake,
        })
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_ok() {
            // A full pipe means the thread has wake-ups waiting already.
            let _ = (&self.wake).write(&[1]);
        }
    }

    /// A window is shown right after this call (or, with
    /// [`Expect::mapped`], is on screen already) and should go to
    /// `want`. The answer is a [`Report::Placed`] or a
    /// [`Report::Unplaced`] with the same `key`. One window at a time:
    /// wait for the answer before the next window is shown.
    pub fn place(&self, key: u64, expect: Expect, want: Placement) {
        self.send(Command::Place { key, expect, want });
    }

    /// The window closed.
    pub fn forget(&self, window: Handle) {
        self.send(Command::Forget(window));
    }

    /// Wakes the thread so the adapter reads its windows again: for an
    /// adapter that hears of no move by itself (X11's).
    pub fn refresh(&self) {
        self.send(Command::Refresh);
    }

    /// What the thread has reported since the last call. Never waits.
    #[must_use]
    pub fn reports(&self) -> Vec<Report> {
        self.reports.try_iter().collect()
    }
}

impl Drop for Worker {
    /// Tells the thread to end and does not wait for it.
    fn drop(&mut self) {
        self.send(Command::Stop);
    }
}

/// Sleeps until the shell sent a command or the desktop an event.
fn sleep(placer: &dyn Placer, woken: &UnixStream) {
    let events = placer.events();
    let mut fds = Vec::with_capacity(2);
    fds.push(PollFd::from_borrowed_fd(woken.as_fd(), PollFlags::IN));
    if let Some(fd) = events {
        fds.push(PollFd::from_borrowed_fd(fd, PollFlags::IN));
    }
    // An interrupted wait is a wake-up like any other.
    let _ = rustix::event::poll(&mut fds, None);
}

fn run(
    mut placer: Box<dyn Placer + Send>,
    inbox: &Receiver<Command>,
    outbox: &Sender<Report>,
    woken: &UnixStream,
    notify: &dyn Fn(),
) {
    let mut caps = placer.caps();
    let state = |placer: &dyn Placer, caps| Report::State {
        desktop: placer.desktop(),
        caps,
    };
    if outbox.send(state(placer.as_ref(), caps)).is_err() {
        return;
    }
    notify();
    loop {
        sleep(placer.as_ref(), woken);
        let mut drain = [0u8; 64];
        let mut woken_end = woken;
        while matches!(woken_end.read(&mut drain), Ok(n) if n > 0) {}

        let mut out = Vec::new();
        loop {
            match inbox.try_recv() {
                Ok(Command::Place { key, expect, want }) => {
                    let result = placer
                        .before_show(&expect, &want)
                        .and_then(|ticket| placer.after_show(ticket, &want));
                    out.push(match result {
                        Ok(done) => Report::Placed { key, done },
                        Err(error) => Report::Unplaced { key, error },
                    });
                }
                Ok(Command::Forget(window)) => placer.forget(window),
                Ok(Command::Refresh) => {}
                Ok(Command::Stop) | Err(mpsc::TryRecvError::Disconnected) => return,
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        out.extend(placer.poll().into_iter().map(Report::Changed));
        let now = placer.caps();
        if now != caps {
            caps = now;
            out.push(state(placer.as_ref(), caps));
        }
        if out.is_empty() {
            continue;
        }
        for report in out {
            if outbox.send(report).is_err() {
                return;
            }
        }
        notify();
    }
}
