//! The sway adapter.
//!
//! sway has one socket, named by `SWAYSOCK`, that speaks the i3-ipc
//! frame ([`crate::i3ipc`]). A request is one connection of its own:
//! connect, write one frame, read one reply, close. A second connection
//! subscribes to window events once and stays open; i3's manual says
//! that once a connection subscribed, requests on it are no longer sure
//! to be answered in order, so no request is sent on it.
//!
//! A window is found by the `new` window event that follows its showing:
//! the first one whose container has this process's `pid` and this
//! application's `app_id` (sway-ipc(7): `pid` and `app_id` are set on
//! windows). The tree (`GET_TREE`) must then hold that container under
//! this process id, else nothing is done with it. The window is moved
//! once it is on screen with the commands of sway(5), each addressed by
//! the container's `con_id` and sent as a request of its own:
//!
//! - `move container to workspace "NAME"`, or, when no workspace is
//!   wanted, `move container to output "NAME"`;
//! - `floating enable`, then `move absolute position X Y` and
//!   `resize set width W px height H px` for a floating window.
//!
//! No rule is added (`for_window`), nothing is reloaded, and no command
//! changes the focus or the visible workspace by its documented meaning.
//! Whether `move container to workspace` leaves the visible workspace
//! alone is not said in sway(5) (read 2026-11-26).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::i3ipc::{self, Dialect, Message, Owner, View, WindowChange};
use crate::socket::{self, FrameEvents, Guard};
use crate::{
    BIND_WAIT, Caps, Change, Desktop, DesktopKind, Done, Env, Expect, Facts, Handle, Limit,
    MAX_FAILURES, Part, PlaceError, Placement, Placer, REQUEST_DEADLINE, Ticket, Version, What,
    Workspace,
};

/// The most windows that are waited for at once.
const MAX_CANDIDATES: usize = 16;

/// How long a `new` event that nobody asked about is kept.
const CANDIDATE_AGE: Duration = Duration::from_secs(10);

/// The most container ids kept of this process's views that were left
/// unbound, and of views that closed.
const MAX_REMEMBERED: usize = 64;

/// Keeps `con` at the end of `list`, at most [`MAX_REMEMBERED`] long.
fn remember(list: &mut VecDeque<u64>, con: u64) {
    list.retain(|c| *c != con);
    if list.len() >= MAX_REMEMBERED {
        list.pop_front();
    }
    list.push_back(con);
}

#[derive(Debug)]
struct Bound {
    window: Handle,
    con: u64,
    facts: Facts,
    /// An event changed the window; the tree is read before the shell is
    /// told.
    changed: bool,
}

/// The adapter. See the module text.
#[derive(Debug)]
pub(crate) struct Sway {
    guard: Guard,
    socket: PathBuf,
    events: Option<FrameEvents>,
    version: Version,
    pid: u32,
    app_id: String,
    pub(crate) deadline: Duration,
    pub(crate) bind_wait: Duration,
    failures: u8,
    /// How many commands in a row sway refused.
    refused: u8,
    /// How many windows in a row did not announce themselves in time.
    missed: u8,
    off: bool,
    candidates: VecDeque<(u64, Instant)>,
    bound: Vec<Bound>,
    changes: Vec<Change>,
    next: u64,
    /// This process's views that no ticket binds: left unbound in a tree
    /// read to find a window on screen already, or let go by the shell
    /// ([`Placer::forget`]).
    unbound_seen: VecDeque<u64>,
    /// This process's views (bound, or in `unbound_seen`) sway said have
    /// closed: left out of every later tree read to tell windows apart,
    /// until a `new` event names that id again.
    closed: VecDeque<u64>,
    /// One of `unbound_seen` closed since the shell was last told.
    unbound_gone: bool,
}

pub(crate) fn applied(result: Result<(), PlaceError>) -> Part {
    if result.is_ok() {
        Part::Applied
    } else {
        Part::Failed
    }
}

/// Whether a window on `now` is on the workspace `want` names. sway's
/// tree names a workspace; the name decides.
pub(crate) fn same_workspace(now: Option<&Workspace>, want: &Workspace) -> bool {
    now.is_some_and(|now| now.name == want.name)
}

/// The one view among `unbound` (this process's views no ticket has
/// bound) that a ticket is for: exactly one with the ticket's title,
/// compared byte for byte; else exactly one view at all.
fn one_of(mut unbound: Vec<View>, title: Option<&str>) -> Result<View, PlaceError> {
    if let Some(title) = title {
        let same: Vec<usize> = unbound
            .iter()
            .enumerate()
            .filter(|(_, v)| v.title.as_deref() == Some(title))
            .map(|(i, _)| i)
            .collect();
        if let [at] = same[..] {
            return Ok(unbound.swap_remove(at));
        }
    }
    if unbound.len() == 1 {
        Ok(unbound.remove(0))
    } else {
        Err(PlaceError::NotFound)
    }
}

impl Sway {
    /// Checks the socket, asks for the version and subscribes to window
    /// events.
    ///
    /// # Errors
    ///
    /// Why the adapter cannot be used, with the version when it was
    /// read.
    pub(crate) fn connect(
        env: &Env,
        guard: Guard,
        pid: u32,
        app_id: &str,
    ) -> Result<Self, (Limit, Option<Version>)> {
        Self::connect_within(env, guard, pid, app_id, REQUEST_DEADLINE)
    }

    pub(crate) fn connect_within(
        env: &Env,
        guard: Guard,
        pid: u32,
        app_id: &str,
        deadline: Duration,
    ) -> Result<Self, (Limit, Option<Version>)> {
        let none = |_| (Limit::NoAnswer, None);
        if !crate::names::name_ok(app_id) {
            return Err((Limit::NoAnswer, None));
        }
        let path = socket::sway_path(env, guard).map_err(none)?;
        let bytes = socket::request_frame(&path, guard, Message::GetVersion, b"", deadline)
            .map_err(none)?;
        let version = i3ipc::version_reply(&bytes).map_err(none)?;
        let events = FrameEvents::subscribe(&path, guard, i3ipc::SUBSCRIBE_WINDOW, deadline)
            .map_err(|_| (Limit::NoAnswer, Some(version)))?;
        Ok(Self {
            guard,
            socket: path,
            events: Some(events),
            version,
            pid,
            app_id: app_id.to_owned(),
            deadline,
            bind_wait: BIND_WAIT,
            failures: 0,
            refused: 0,
            missed: 0,
            off: false,
            candidates: VecDeque::new(),
            bound: Vec::new(),
            changes: Vec::new(),
            next: 1,
            unbound_seen: VecDeque::new(),
            closed: VecDeque::new(),
            unbound_gone: false,
        })
    }

    fn turn_off(&mut self) {
        self.off = true;
        self.events = None;
        self.candidates.clear();
        self.bound.clear();
        self.unbound_seen.clear();
        self.closed.clear();
        self.unbound_gone = false;
    }

    /// One request, and its reply read by `read`. A command that sway
    /// answered and refused is not a failure of the adapter; every other
    /// error is, and [`MAX_FAILURES`] of them in a row turn the adapter
    /// off.
    fn exchange<T>(
        &mut self,
        message: Message,
        payload: &[u8],
        read: impl FnOnce(&[u8]) -> Result<T, PlaceError>,
    ) -> Result<T, PlaceError> {
        if self.off {
            return Err(PlaceError::Off);
        }
        let result =
            socket::request_frame(&self.socket, self.guard, message, payload, self.deadline)
                .and_then(|bytes| read(&bytes));
        match result {
            Ok(_) | Err(PlaceError::Refused) => self.failures = 0,
            Err(_) => {
                self.failures = self.failures.saturating_add(1);
                if self.failures >= MAX_FAILURES {
                    self.turn_off();
                }
            }
        }
        result
    }

    /// This process's windows in the tree.
    fn tree(&mut self) -> Result<Vec<View>, PlaceError> {
        let owner = Owner::Pid(self.pid);
        self.exchange(Message::GetTree, b"", |bytes| i3ipc::tree(bytes, owner))
    }

    /// One command. sway answers `success` for it; `false` fails the part
    /// it was for. [`MAX_FAILURES`] commands refused in a row turn the
    /// adapter off.
    fn command(&mut self, command: &str) -> Result<(), PlaceError> {
        let result = self.exchange(
            Message::RunCommand,
            command.as_bytes(),
            i3ipc::command_reply,
        );
        match result {
            Ok(()) => self.refused = 0,
            Err(PlaceError::Refused) => {
                self.refused = self.refused.saturating_add(1);
                if self.refused >= MAX_FAILURES {
                    self.turn_off();
                }
            }
            Err(_) => {}
        }
        result
    }

    /// The container `con` as the tree has it now.
    fn reread(&mut self, con: u64) -> Option<View> {
        self.tree().ok()?.into_iter().find(|v| v.id == con)
    }

    /// Reads the events that have arrived. A broken event stream turns
    /// the adapter off: without it no window can be found.
    fn pump(&mut self) {
        let Some(events) = self.events.as_mut() else {
            return;
        };
        let Ok(frames) = events.read() else {
            self.turn_off();
            return;
        };
        let now = Instant::now();
        for frame in &frames {
            if frame.kind == i3ipc::WINDOW_EVENT {
                self.on_event(&frame.payload, now);
            }
        }
        self.candidates
            .retain(|(_, seen)| now.duration_since(*seen) < CANDIDATE_AGE);
    }

    fn on_event(&mut self, payload: &[u8], now: Instant) {
        let owner = Owner::Pid(self.pid);
        let Ok(event) = i3ipc::window_event(payload, owner, Some(&self.app_id)) else {
            return;
        };
        let Some(con) = event.id else {
            return;
        };
        if event.change == WindowChange::New {
            // A container with an id that closed before: a window again.
            self.closed.retain(|c| *c != con);
        }
        match event.change {
            WindowChange::New if event.ours && event.app => {
                if self.candidates.len() >= MAX_CANDIDATES {
                    self.candidates.pop_front();
                }
                self.candidates.push_back((con, now));
            }
            WindowChange::Close => {
                self.candidates.retain(|(c, _)| *c != con);
                if let Some(i) = self.bound.iter().position(|b| b.con == con) {
                    let gone = self.bound.swap_remove(i);
                    self.changes.push(Change {
                        window: gone.window,
                        what: What::Closed,
                    });
                    remember(&mut self.closed, con);
                } else if let Some(i) = self.unbound_seen.iter().position(|c| *c == con) {
                    // A view of ours that could not be told apart is gone:
                    // the others may be told apart now.
                    self.unbound_seen.remove(i);
                    self.unbound_gone = true;
                    remember(&mut self.closed, con);
                }
            }
            WindowChange::Move | WindowChange::Floating => {
                if let Some(b) = self.bound.iter_mut().find(|b| b.con == con) {
                    b.changed = true;
                }
            }
            _ => {}
        }
    }

    /// Tells the shell about the windows that events changed, after one
    /// reading of the tree (a `move` event does not say where to).
    fn report_changes(&mut self) {
        if !self.bound.iter().any(|b| b.changed) {
            return;
        }
        let views = self.tree().ok();
        for b in &mut self.bound {
            if !b.changed {
                continue;
            }
            b.changed = false;
            let Some(view) = views.iter().flatten().find(|v| v.id == b.con) else {
                continue;
            };
            if view.facts == b.facts {
                continue;
            }
            b.facts = view.facts.clone();
            self.changes.push(Change {
                window: b.window,
                what: What::Moved(b.facts.clone()),
            });
        }
    }

    /// The window a ticket is for: the first window of this process and
    /// this application that appeared since the ticket was taken,
    /// confirmed by the tree. When the window was on screen already, the
    /// tree alone decides ([`one_of`]).
    fn find(&mut self, t: &Ticket) -> Result<View, PlaceError> {
        if self.off {
            return Err(PlaceError::Off);
        }
        let mut con = None;
        if !t.mapped {
            let until = t.since + self.bind_wait;
            loop {
                self.pump();
                if let Some(i) = self
                    .candidates
                    .iter()
                    .position(|(_, seen)| *seen >= t.since)
                {
                    con = self.candidates.remove(i).map(|c| c.0);
                    break;
                }
                let Some(events) = &self.events else {
                    return Err(PlaceError::Off);
                };
                if !events.wait(until) {
                    break;
                }
            }
            if con.is_some() {
                self.missed = 0;
            } else {
                self.missed = self.missed.saturating_add(1);
                if self.missed >= MAX_FAILURES {
                    self.turn_off();
                }
                return Err(PlaceError::NotFound);
            }
        }
        // A window on screen already: the events that came meanwhile are
        // read first, so a view sway said has closed is known.
        if t.mapped {
            self.pump();
        }
        let mut views = self.tree()?;
        match con {
            Some(con) => views
                .into_iter()
                .find(|v| v.id == con)
                .ok_or(PlaceError::NotOurs),
            None => {
                // A view sway said has closed may still be in the tree for
                // a moment; it is not counted.
                views.retain(|v| {
                    self.bound.iter().all(|b| b.con != v.id) && !self.closed.contains(&v.id)
                });
                for v in &views {
                    remember(&mut self.unbound_seen, v.id);
                }
                one_of(views, t.title_now.as_deref())
            }
        }
    }

    /// Gives the window `view` what `want` asks for. `done.facts` start
    /// as the tree had it.
    fn apply(&mut self, view: &View, want: &Placement, done: &mut Done) {
        let con = view.id;
        // A command was sent: the tree is read again at the end.
        let mut sent = false;
        // The output a command asked for.
        let mut to_output = None;

        if let Some(workspace) = &want.workspace {
            done.workspace = if same_workspace(done.facts.workspace.as_ref(), workspace) {
                Part::Applied
            } else if let Some(command) = i3ipc::move_to_workspace(con, workspace) {
                sent = true;
                applied(self.command(&command))
            } else {
                Part::Failed
            };
        } else if let Some(output) = &want.monitor {
            // A workspace belongs to an output, so the output is asked
            // for only when no workspace is.
            done.monitor = if view.output.as_deref() == Some(output.as_str()) {
                Part::Applied
            } else if let Some(command) = i3ipc::move_to_output(con, output) {
                sent = true;
                to_output = Some(output.clone());
                applied(self.command(&command))
            } else {
                Part::Failed
            };
        }

        if want.floating == Some(true) {
            let mut floats = done.facts.floating == Some(true);
            if !floats && self.command(&i3ipc::floating_enable(con)).is_ok() {
                // The tree says whether the window floats now.
                match self.reread(con) {
                    Some(now) => {
                        floats = now.facts.floating == Some(true);
                        done.facts = now.facts;
                    }
                    None => sent = true,
                }
            }
            done.floating = if floats { Part::Applied } else { Part::Failed };
            if let Some((x, y)) = want.position {
                done.position = if floats {
                    sent = true;
                    applied(self.command(&i3ipc::move_position(Dialect::Sway, con, x, y)))
                } else {
                    Part::Failed
                };
            }
            if let Some((w, h)) = want.size {
                done.size = if floats {
                    sent = true;
                    applied(self.command(&i3ipc::resize(con, w, h)))
                } else {
                    Part::Failed
                };
            }
        }

        if !sent {
            return;
        }
        // `success` says the command was taken, not where the window
        // went: the tree is read again, and a part it contradicts failed.
        let Some(now) = self.reread(con) else {
            return;
        };
        done.facts = now.facts;
        if done.workspace == Part::Applied
            && let Some(wanted) = &want.workspace
            && !same_workspace(done.facts.workspace.as_ref(), wanted)
        {
            done.workspace = Part::Failed;
        }
        if done.monitor == Part::Applied
            && let Some(output) = &to_output
            && now.output.as_ref() != Some(output)
        {
            done.monitor = Part::Failed;
        }
        if done.floating == Part::Applied && done.facts.floating != Some(true) {
            done.floating = Part::Failed;
        }
    }
}

impl Placer for Sway {
    fn desktop(&self) -> Desktop {
        Desktop {
            kind: DesktopKind::Sway,
            version: Some(self.version),
            name: None,
            wayland: true,
            limit: None,
        }
    }

    fn caps(&self) -> Caps {
        if self.off { Caps::NONE } else { Caps::sway() }
    }

    fn before_show(&mut self, w: &Expect, want: &Placement) -> Result<Ticket, PlaceError> {
        if self.off {
            return Err(PlaceError::Off);
        }
        // A name that may not be sent: nothing is sent at all.
        if want
            .workspace
            .as_ref()
            .is_some_and(|ws| i3ipc::workspace_arg(ws).is_none())
            || (want.workspace.is_none()
                && want
                    .monitor
                    .as_deref()
                    .is_some_and(|m| i3ipc::output_arg(m).is_none()))
        {
            return Err(PlaceError::BadName);
        }
        Ok(Ticket::of(w))
    }

    fn after_show(&mut self, t: Ticket, want: &Placement) -> Result<Done, PlaceError> {
        let view = self.find(&t)?;
        let window = Handle(self.next);
        self.next += 1;
        let mut done = Done {
            window,
            workspace: Part::NotAsked,
            monitor: Part::NotAsked,
            floating: Part::NotAsked,
            position: Part::NotAsked,
            size: Part::NotAsked,
            facts: view.facts.clone(),
            state: Part::NotAsked,
        };
        self.unbound_seen.retain(|c| *c != view.id);
        self.bound.push(Bound {
            window,
            con: view.id,
            facts: done.facts.clone(),
            changed: false,
        });
        self.apply(&view, want, &mut done);
        if let Some(b) = self.bound.iter_mut().find(|b| b.con == view.id) {
            b.facts = done.facts.clone();
        }
        Ok(done)
    }

    fn poll(&mut self) -> Vec<Change> {
        if !self.off {
            self.pump();
            self.report_changes();
        }
        std::mem::take(&mut self.changes)
    }

    fn forget(&mut self, w: Handle) {
        // The shell lets go of a window that closes before sway says so:
        // it is a view of ours that no ticket binds until its `close`
        // event comes, which then wakes the retry.
        if let Some(i) = self.bound.iter().position(|b| b.window == w) {
            let gone = self.bound.swap_remove(i);
            remember(&mut self.unbound_seen, gone.con);
        }
    }

    fn take_unbound_gone(&mut self) -> bool {
        std::mem::take(&mut self.unbound_gone)
    }

    fn events(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.events.as_ref().map(FrameEvents::fd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(name: &str) -> Workspace {
        Workspace {
            name: name.to_owned(),
            number: None,
        }
    }

    #[test]
    fn a_window_is_on_a_workspace_by_its_name() {
        assert!(same_workspace(Some(&ws("3")), &ws("3")));
        assert!(same_workspace(
            Some(&ws("3")),
            &Workspace {
                name: "3".to_owned(),
                number: Some(3)
            }
        ));
        assert!(!same_workspace(Some(&ws("3")), &ws("3:mail")));
        assert!(!same_workspace(None, &ws("3")));
    }
}
