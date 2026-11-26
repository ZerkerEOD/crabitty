//! The i3 adapter.
//!
//! i3 speaks the same frame as sway ([`crate::i3ipc`]) on the socket
//! named by `I3SOCK`. Its tree carries no process id: a window is the node
//! whose `window` is the X11 id the toolkit gave for one of this process's
//! surfaces (i3's IPC page, read 2026-11-26: `window` is "The X11 window ID
//! of the actual client window inside this container";
//! <https://i3wm.org/docs/ipc.html>). Nothing else names it: no title, no
//! class, no process id.
//!
//! The flow is sway's: the version and one subscription to window events
//! at start; then, for each window, the tree, one command per request
//! addressed by the node's `con_id`, and the tree read again after a
//! command. The commands are those of i3's user's guide
//! (<https://i3wm.org/docs/userguide.html>, read 2026-11-26):
//! `move container to workspace "NAME"`, `move container to output
//! "NAME"`, `floating enable` and `resize set width W px height H px`.
//!
//! No position is set. The user's guide says `move position X px Y px`
//! "Moves the container to the specified pos_x and pos_y coordinates on
//! the screen" and does not say whether the screen is the output or all
//! outputs together, while the tree's `rect` is in the coordinates of all
//! outputs; a window put on the wrong corner is worse than one left where
//! i3 puts it. No position is read either.
//!
//! The window event's `container` is, in i3's words, "the window's parent
//! container". The adapter does not rely on that being the node that has
//! `window`: it reads the tree first, and if the window is not there yet
//! it waits for a `new` event that names it (or for the time to end) and
//! reads the tree once more. A `move`, `floating` or `close` event counts
//! for a window that was found when its container's `id` is the node's.

use std::path::PathBuf;
use std::time::Duration;

use crate::i3ipc::{self, Message, Owner, View, WindowChange};
use crate::socket::{self, FrameEvents, Guard};
use crate::sway::{applied, same_workspace};
use crate::{
    BIND_WAIT, Caps, Change, Desktop, DesktopKind, Done, Env, Expect, Facts, Handle, Limit,
    MAX_FAILURES, Part, PlaceError, Placement, Placer, REQUEST_DEADLINE, Ticket, Version, What,
};

#[derive(Debug)]
struct Bound {
    window: Handle,
    con: u64,
    xid: u32,
    facts: Facts,
    /// An event changed the window; the tree is read before the shell is
    /// told.
    changed: bool,
}

/// The adapter. See the module text.
#[derive(Debug)]
pub(crate) struct I3 {
    guard: Guard,
    socket: PathBuf,
    events: Option<FrameEvents>,
    version: Version,
    pub(crate) deadline: Duration,
    pub(crate) bind_wait: Duration,
    failures: u8,
    /// How many commands in a row i3 refused.
    refused: u8,
    /// How many windows in a row were not found.
    missed: u8,
    off: bool,
    /// The X11 id of the window the ticket is for.
    pending: Option<u32>,
    /// A `new` event named the pending window.
    announced: bool,
    bound: Vec<Bound>,
    changes: Vec<Change>,
    next: u64,
}

/// What is kept of a node: no position, which is neither set nor read on
/// i3.
fn without_position(mut view: View) -> View {
    view.facts.position = None;
    view
}

impl I3 {
    /// Checks the socket, asks for the version and subscribes to window
    /// events.
    ///
    /// # Errors
    ///
    /// Why the adapter cannot be used, with the version when it was
    /// read.
    pub(crate) fn connect(env: &Env, guard: Guard) -> Result<Self, (Limit, Option<Version>)> {
        Self::connect_within(env, guard, REQUEST_DEADLINE)
    }

    pub(crate) fn connect_within(
        env: &Env,
        guard: Guard,
        deadline: Duration,
    ) -> Result<Self, (Limit, Option<Version>)> {
        let none = |_| (Limit::NoAnswer, None);
        let path = socket::i3_path(env, guard).map_err(none)?;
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
            deadline,
            bind_wait: BIND_WAIT,
            failures: 0,
            refused: 0,
            missed: 0,
            off: false,
            pending: None,
            announced: false,
            bound: Vec::new(),
            changes: Vec::new(),
            next: 1,
        })
    }

    fn turn_off(&mut self) {
        self.off = true;
        self.events = None;
        self.pending = None;
        self.bound.clear();
    }

    /// One request, and its reply read by `read`. As sway's: a refused
    /// command is not a failure of the adapter, every other error is.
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

    /// The node of the window with X11 id `xid`, if the tree has one.
    fn node(&mut self, xid: u32) -> Result<Option<View>, PlaceError> {
        let views = self.exchange(Message::GetTree, b"", |bytes| {
            i3ipc::tree(bytes, Owner::Window(xid))
        })?;
        Ok(views.into_iter().next().map(without_position))
    }

    /// One command; [`MAX_FAILURES`] refused in a row turn the adapter
    /// off.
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

    /// The window `xid` as the tree has it now, when it is still the node
    /// `con`.
    fn reread(&mut self, xid: u32, con: u64) -> Option<View> {
        self.node(xid).ok().flatten().filter(|v| v.id == con)
    }

    /// Reads the events that have arrived. A broken event stream turns the
    /// adapter off.
    fn pump(&mut self) {
        let Some(events) = self.events.as_mut() else {
            return;
        };
        let Ok(frames) = events.read() else {
            self.turn_off();
            return;
        };
        for frame in &frames {
            if frame.kind == i3ipc::WINDOW_EVENT {
                self.on_event(&frame.payload);
            }
        }
    }

    fn on_event(&mut self, payload: &[u8]) {
        // Only the pending window can be "ours" by its id; a found window
        // is known by its container's id. `Owner::Window(0)` owns nothing.
        let owner = Owner::Window(self.pending.unwrap_or(0));
        let Ok(event) = i3ipc::window_event(payload, owner, None) else {
            return;
        };
        if event.change == WindowChange::New && event.ours {
            self.announced = true;
        }
        let Some(con) = event.id else {
            return;
        };
        match event.change {
            WindowChange::Close => {
                if let Some(i) = self.bound.iter().position(|b| b.con == con) {
                    let gone = self.bound.swap_remove(i);
                    self.changes.push(Change {
                        window: gone.window,
                        what: What::Closed,
                    });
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

    /// Tells the shell about the windows that events changed, after
    /// reading each one's node again.
    fn report_changes(&mut self) {
        let changed: Vec<(u32, u64)> = self
            .bound
            .iter_mut()
            .filter(|b| b.changed)
            .map(|b| {
                b.changed = false;
                (b.xid, b.con)
            })
            .collect();
        for (xid, con) in changed {
            let Some(view) = self.reread(xid, con) else {
                continue;
            };
            let Some(b) = self.bound.iter_mut().find(|b| b.con == con) else {
                continue;
            };
            if view.facts == b.facts {
                continue;
            }
            b.facts = view.facts.clone();
            self.changes.push(Change {
                window: b.window,
                what: What::Moved(view.facts),
            });
        }
    }

    /// The node of the window `xid`: the tree first; when the window is
    /// not there and was only just shown, a `new` event that names it or
    /// the end of the wait, and the tree once more.
    fn find(&mut self, t: &Ticket, xid: u32) -> Result<View, PlaceError> {
        if let Some(view) = self.node(xid)? {
            self.missed = 0;
            return Ok(view);
        }
        if !t.mapped {
            let until = t.since + self.bind_wait;
            loop {
                self.pump();
                if self.announced {
                    break;
                }
                let Some(events) = &self.events else {
                    return Err(PlaceError::Off);
                };
                if !events.wait(until) {
                    break;
                }
            }
            if let Some(view) = self.node(xid)? {
                self.missed = 0;
                return Ok(view);
            }
        }
        self.missed = self.missed.saturating_add(1);
        if self.missed >= MAX_FAILURES {
            self.turn_off();
        }
        Err(PlaceError::NotFound)
    }

    /// Gives the window what `want` asks for, as sway's adapter does,
    /// without a position.
    fn apply(&mut self, xid: u32, view: &View, want: &Placement, done: &mut Done) {
        let con = view.id;
        let mut sent = false;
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

        if want.position.is_some() {
            done.position = Part::Failed;
        }
        if want.floating == Some(true) {
            let mut floats = done.facts.floating == Some(true);
            if !floats && self.command(&i3ipc::floating_enable(con)).is_ok() {
                match self.reread(xid, con) {
                    Some(now) => {
                        floats = now.facts.floating == Some(true);
                        done.facts = now.facts;
                    }
                    None => sent = true,
                }
            }
            done.floating = if floats { Part::Applied } else { Part::Failed };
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
        let Some(now) = self.reread(xid, con) else {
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

impl Placer for I3 {
    fn desktop(&self) -> Desktop {
        Desktop {
            kind: DesktopKind::I3,
            version: Some(self.version),
            name: None,
            wayland: false,
            limit: None,
        }
    }

    fn caps(&self) -> Caps {
        if self.off { Caps::NONE } else { Caps::i3() }
    }

    fn before_show(&mut self, w: &Expect, want: &Placement) -> Result<Ticket, PlaceError> {
        if self.off {
            return Err(PlaceError::Off);
        }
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
        self.pending = w.xid.filter(|x| *x != 0);
        self.announced = false;
        Ok(Ticket {
            since: w.since,
            mapped: w.mapped,
            rule: None,
        })
    }

    fn after_show(&mut self, t: Ticket, want: &Placement) -> Result<Done, PlaceError> {
        if self.off {
            return Err(PlaceError::Off);
        }
        let Some(xid) = self.pending else {
            return Err(PlaceError::NotFound);
        };
        let found = self.find(&t, xid);
        self.pending = None;
        self.announced = false;
        let view = found?;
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
        };
        self.bound.retain(|b| b.con != view.id);
        self.bound.push(Bound {
            window,
            con: view.id,
            xid,
            facts: done.facts.clone(),
            changed: false,
        });
        self.apply(xid, &view, want, &mut done);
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
        self.bound.retain(|b| b.window != w);
    }

    fn events(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.events.as_ref().map(FrameEvents::fd)
    }
}
