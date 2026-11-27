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

use crate::{
    Caps, Change, Desktop, Done, Expect, Handle, Part, PlaceError, Placement, Placer, Shown, Ticket,
};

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
    /// What was set up before the window under `key` shows is in place
    /// (`set`: a rule waits for it), or nothing could be (`set` false).
    /// Either way the shell may show the window now.
    Ruled {
        /// The key the shell gave with the window.
        key: u64,
        /// Whether the desktop took a rule for the window.
        set: bool,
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
    /// What became of the states asked for with [`Worker::states`] under
    /// `key`: one part per window, in the order they were asked.
    States {
        /// The key the shell gave with the request.
        key: u64,
        /// Each window and what became of its state.
        parts: Vec<(Handle, Part)>,
    },
    /// A window of this process that was not bound has closed, and the
    /// desktop said so: windows that could not be told apart may be
    /// tried again now.
    UnboundGone,
}

enum Command {
    Rule {
        key: u64,
        expect: Expect,
        want: Placement,
    },
    Place {
        key: u64,
        expect: Expect,
        want: Placement,
    },
    Cancel(u64),
    States {
        key: u64,
        windows: Vec<(Handle, Shown)>,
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
            Self::Rule { .. } => "Rule",
            Self::Place { .. } => "Place",
            Self::Cancel(_) => "Cancel",
            Self::States { .. } => "States",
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

    /// A window is about to be shown under `key` and should go to `want`;
    /// `expect` carries its first title. The adapter sets up what it can
    /// before the window shows and answers [`Report::Ruled`]; the shell
    /// shows the window then (or after a wait of its own) and calls
    /// [`Worker::place`] with the same key when the window is on screen.
    /// The `want` given here is the one that counts.
    pub fn rule(&self, key: u64, expect: Expect, want: Placement) {
        self.send(Command::Rule { key, expect, want });
    }

    /// The window under `key`, for which [`Worker::rule`] was called, will
    /// not be shown after all: what was set up for it is undone, and the
    /// answer is a [`Report::Unplaced`] for `key` (a second answer, when
    /// the window was handed over with [`Worker::place`] already).
    pub fn cancel(&self, key: u64) {
        self.send(Command::Cancel(key));
    }

    /// Windows found before should have these states, in this order: at
    /// the end of a run that opened several windows. The answer is a
    /// [`Report::States`] with the same `key`.
    pub fn states(&self, key: u64, windows: Vec<(Handle, Shown)>) {
        self.send(Command::States { key, windows });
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
    // The ticket of a window that was set up before it shows, with its key
    // and its wanted place, until the window is on screen.
    let mut kept: Option<(u64, Ticket, Placement)> = None;
    // The window whose set-up before show was refused, and why: it hears
    // the same when it is on screen.
    let mut refused: Option<(u64, PlaceError)> = None;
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
                Ok(Command::Rule { key, expect, want }) => {
                    // One window at a time: a ticket left from before is
                    // given up first.
                    if let Some((_, ticket, _)) = kept.take() {
                        placer.cancel(ticket);
                    }
                    refused = None;
                    let set = match placer.before_show(&expect, &want) {
                        Ok(ticket) => {
                            let set = ticket.rule.is_some();
                            kept = Some((key, ticket, want));
                            set
                        }
                        // The window is handed over when it is on screen,
                        // and hears the same error then.
                        Err(error) => {
                            refused = Some((key, error));
                            false
                        }
                    };
                    out.push(Report::Ruled { key, set });
                }
                Ok(Command::Place { key, expect, want }) => {
                    let early = refused.take().filter(|(k, _)| *k == key);
                    let result = match (early, kept.take()) {
                        (Some((_, error)), _) => Err(error),
                        (None, Some((k, ticket, want))) if k == key => {
                            placer.after_show(ticket, &want)
                        }
                        (None, other) => {
                            if let Some((_, ticket, _)) = other {
                                placer.cancel(ticket);
                            }
                            placer
                                .before_show(&expect, &want)
                                .and_then(|ticket| placer.after_show(ticket, &want))
                        }
                    };
                    out.push(match result {
                        Ok(done) => Report::Placed { key, done },
                        Err(error) => Report::Unplaced { key, error },
                    });
                }
                Ok(Command::Cancel(key)) => {
                    if kept.as_ref().is_some_and(|(k, _, _)| *k == key)
                        && let Some((_, ticket, _)) = kept.take()
                    {
                        placer.cancel(ticket);
                    }
                    // Always an answer: a shell that already had one for
                    // this key passes over a second.
                    out.push(Report::Unplaced {
                        key,
                        error: PlaceError::NotFound,
                    });
                }
                Ok(Command::States { key, windows }) => {
                    let parts = placer.set_states(&windows);
                    // One part per window, whatever the adapter answered.
                    let parts = windows
                        .iter()
                        .enumerate()
                        .map(|(i, (window, _))| {
                            (*window, parts.get(i).copied().unwrap_or(Part::NotAsked))
                        })
                        .collect();
                    out.push(Report::States { key, parts });
                }
                Ok(Command::Forget(window)) => placer.forget(window),
                Ok(Command::Refresh) => {}
                Ok(Command::Stop) | Err(mpsc::TryRecvError::Disconnected) => {
                    if let Some((_, ticket, _)) = kept.take() {
                        placer.cancel(ticket);
                    }
                    return;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        out.extend(placer.poll().into_iter().map(Report::Changed));
        if placer.take_unbound_gone() {
            out.push(Report::UnboundGone);
        }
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
                if let Some((_, ticket, _)) = kept.take() {
                    placer.cancel(ticket);
                }
                return;
            }
        }
        notify();
    }
}
