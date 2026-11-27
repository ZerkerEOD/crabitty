//! The Hyprland adapter.
//!
//! Hyprland has a request socket and an event socket in
//! `hypr/<instance>/` under the runtime folder. A request is one
//! connection: connect, write, read the reply, close. The event socket
//! stays connected and sends one line per event.
//!
//! A window is found by the `openwindow` event that follows its showing:
//! the first one that carries this application's class. The window list
//! then has to show that the window at that address belongs to this
//! process, else nothing is done with it. The window is moved once it is
//! on screen, with `follow = false`, so the visible workspace does not
//! change and the focus is not asked for. The one place the adapter asks
//! for the focus is after the maximised states at the end of a run (see
//! below).
//!
//! A window that is about to be shown with a workspace wanted and a first
//! title that ends in a token of this start gets a rule first: a named
//! window rule, from a pool of eight names, that matches exactly that
//! first title and opens the window on its workspace without the view
//! following. The rule is switched off again once the window was found,
//! not found, or will not be shown; redefining a name replaces its rule,
//! so at most eight exist, and a reload of the desktop's configuration
//! removes them. The move after show stays for every window the rule did
//! not reach.
//!
//! The order of the calls for a floating window is float, size, then
//! position: a resize keeps the window's centre, a move puts its top left
//! corner where asked (measured on 0.57.2).
//!
//! A run that opens several windows (a restore) asks for their maximised
//! states at its end ([`Placer::set_states`]): Hyprland ends a window's
//! maximised state when another window opens on its workspace, and keeps
//! at most one maximised window per workspace. Maximising a window that
//! does not have the focus while another window of its workspace has it
//! leaves no window with the focus (measured on 0.57.2). So the active
//! window is read before the first maximise call, and when it was another
//! window on the workspace of a window that this request maximised, that
//! window is given the focus: it covers the one that had it. A window on
//! another workspace is never focused, so the workspace in view does not
//! change.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::names::{address_selector, literal, name_ok, quote, workspace_target};
use crate::reply::{self, Client, Event};
use crate::socket::{self, Events, Guard};
use crate::{
    BIND_WAIT, Cap, Caps, Change, Desktop, DesktopKind, Done, Env, Expect, Facts, HYPRLAND_MINIMUM,
    Handle, Limit, MAX_FAILURES, Part, PlaceError, Placement, Placer, REQUEST_DEADLINE, SetWhen,
    Shown, Ticket, Version, What, Workspace,
};

/// The request for the version, with JSON output.
const VERSION_REQUEST: &str = "j/version";

/// The request for the window list, with JSON output.
const CLIENTS_REQUEST: &str = "j/clients";

/// The request for the window that has the keyboard focus, with JSON
/// output.
const ACTIVE_REQUEST: &str = "j/activewindow";

/// What Hyprland answers to a request that worked.
const OK_REPLY: &[u8] = b"ok";

/// The most windows that are waited for at once.
const MAX_CANDIDATES: usize = 16;

/// How long an `openwindow` event that nobody asked about is kept.
const CANDIDATE_AGE: Duration = Duration::from_secs(10);

/// A window of this application the desktop said has opened.
#[derive(Debug)]
struct Candidate {
    address: u64,
    seen: Instant,
    /// The title it opened with, kept only when it could be the first
    /// title of a window that has a rule ([`rule_title_ok`]): any other
    /// title is the word of the program in the window and is not needed.
    title: Option<String>,
}

/// The number of rule names the adapter takes turns with.
const RULES: usize = 8;

/// The most addresses kept of this process's windows that were left
/// unbound, and of windows that closed.
const MAX_REMEMBERED: usize = 64;

/// Keeps `address` at the end of `list`, at most [`MAX_REMEMBERED`] long.
fn remember(list: &mut VecDeque<u64>, address: u64) {
    list.retain(|a| *a != address);
    if list.len() >= MAX_REMEMBERED {
        list.pop_front();
    }
    list.push_back(address);
}

#[derive(Debug)]
struct Bound {
    window: Handle,
    address: u64,
    facts: Facts,
    /// An event changed the facts; the shell has not been told.
    changed: bool,
    /// The window list is read again before the shell is told.
    reread: bool,
}

/// The adapter. See the module text.
#[derive(Debug)]
pub(crate) struct Hyprland {
    guard: Guard,
    request: PathBuf,
    events: Option<Events>,
    version: Version,
    pid: u32,
    app_id: String,
    pub(crate) deadline: Duration,
    pub(crate) bind_wait: Duration,
    failures: u8,
    /// How many dispatcher calls in a row the desktop refused.
    refused: u8,
    /// How many windows in a row did not announce themselves in time.
    missed: u8,
    off: bool,
    candidates: VecDeque<Candidate>,
    bound: Vec<Bound>,
    /// An event said that a bound window may sit elsewhere or have
    /// another state without naming what changed: the list is read again
    /// and only what differs is reported.
    look_again: bool,
    changes: Vec<Change>,
    next: u64,
    /// Whether a rule is set before a window shows; on, and switched off
    /// only by tests of the move after show.
    pub(crate) rule_before_show: bool,
    next_rule: usize,
    /// The rule that waits for a window that was not found yet.
    pending_rule: Option<usize>,
    /// Addresses of this process's windows that no ticket binds: left
    /// unbound in a list read to find a window on screen already, or let
    /// go by the shell ([`Placer::forget`]).
    unbound_seen: VecDeque<u64>,
    /// Addresses of this process's windows (bound, or in `unbound_seen`)
    /// the desktop said have closed: left out of every later list read
    /// to tell windows apart, until a window opens at that address again.
    closed: VecDeque<u64>,
    /// One of `unbound_seen` closed since the shell was last told.
    unbound_gone: bool,
}

fn ok_reply(bytes: &[u8]) -> Result<(), PlaceError> {
    if bytes.trim_ascii() == OK_REPLY {
        Ok(())
    } else {
        Err(PlaceError::Refused)
    }
}

fn applied(result: Result<(), PlaceError>) -> Part {
    if result.is_ok() {
        Part::Applied
    } else {
        Part::Failed
    }
}

/// Whether a window on `now` is on the workspace `want` names.
fn same_workspace(now: Option<&Workspace>, want: &Workspace) -> bool {
    now.is_some_and(|now| match (now.number, want.number) {
        (Some(a), Some(b)) => a == b,
        (None, None) => now.name == want.name,
        _ => false,
    })
}

/// The one window among `unbound` (this process's windows no ticket has
/// bound) that a ticket is for: exactly one with the ticket's title,
/// compared byte for byte; else, exactly one window at all. Anything else
/// is not guessed at.
fn one_of(mut unbound: Vec<Client>, title: Option<&str>) -> Result<Client, PlaceError> {
    if let Some(title) = title {
        let same: Vec<usize> = unbound
            .iter()
            .enumerate()
            .filter(|(_, c)| c.title.as_deref() == Some(title))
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

/// Which windows of a run get their maximised state at its end, given
/// where each is now (`None`: it is not asked about, or is gone): on
/// Hyprland a workspace has at most one maximised window, so of the
/// windows on one workspace only the last in the run's order is acted on.
/// A window whose workspace is not known is acted on.
fn last_per_workspace(now: &[Option<Option<&Workspace>>]) -> Vec<bool> {
    now.iter()
        .enumerate()
        .map(|(i, here)| match here {
            None => false,
            Some(None) => true,
            Some(Some(ws)) => !now[i + 1..].iter().any(
                |later| matches!(later, Some(Some(other)) if same_workspace(Some(*other), ws)),
            ),
        })
        .collect()
}

/// Whether the window at `address`, just maximised and now with `facts`,
/// took the focus from `before` (the window that had it before the
/// maximise): another window on the same workspace. Nothing when no window
/// had the focus, when the window had it itself, or when either workspace
/// is not known, so the workspace in view never changes for it.
fn took_focus(before: Option<&reply::Active>, address: u64, facts: &Facts) -> bool {
    before.is_some_and(|active| {
        active.address != address
            && facts
                .workspace
                .as_ref()
                .is_some_and(|ws| same_workspace(active.workspace.as_ref(), ws))
    })
}

fn rule_name(app_id: &str, slot: usize) -> String {
    format!("{app_id}-restore-{}", slot + 1)
}

/// Whether `title` may be matched by a rule: letters, digits, `-` and `_`
/// only, so that no character of the pattern means more than itself, and
/// within the length of a name.
fn rule_title_ok(title: &str) -> bool {
    name_ok(title)
        && title
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The request that sets a rule for the window whose first title is
/// `title`, matched as a whole: it opens on `workspace` without the view
/// following.
fn rule_request(
    app_id: &str,
    slot: usize,
    title: &str,
    workspace: &Workspace,
    version: Version,
) -> Option<String> {
    let name = literal(&rule_name(app_id, slot))?;
    if !rule_title_ok(title) {
        return None;
    }
    let title = quote(format!("^{title}$").as_bytes());
    let target = workspace_target(workspace, version)?;
    let effect = quote(format!("{target} silent").as_bytes());
    Some(format!(
        "/eval _G[{name}] = hl.window_rule({{ name = {name}, match = {{ initial_title = {title} }}, workspace = {effect} }})"
    ))
}

/// The request that disables the rule in `slot` again.
fn rule_off_request(app_id: &str, slot: usize) -> Option<String> {
    let name = literal(&rule_name(app_id, slot))?;
    Some(format!(
        "/eval local rule = _G[{name}]; if rule then rule:set_enabled(false) end"
    ))
}

impl Hyprland {
    /// Checks the sockets, asks for the version and connects to the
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
        if !name_ok(app_id) {
            return Err((Limit::NoAnswer, None));
        }
        let paths = socket::hyprland_paths(env, guard).map_err(none)?;
        let bytes = socket::request(&paths.request, guard, VERSION_REQUEST.as_bytes(), deadline)
            .map_err(none)?;
        let version = reply::version(&bytes).map_err(none)?;
        if version < HYPRLAND_MINIMUM {
            return Err((Limit::TooOld, Some(version)));
        }
        let events =
            Events::open(&paths.events, guard).map_err(|_| (Limit::NoAnswer, Some(version)))?;
        Ok(Self {
            guard,
            request: paths.request,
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
            look_again: false,
            changes: Vec::new(),
            next: 1,
            rule_before_show: true,
            next_rule: 0,
            pending_rule: None,
            unbound_seen: VecDeque::new(),
            closed: VecDeque::new(),
            unbound_gone: false,
        })
    }

    fn turn_off(&mut self) {
        // A rule that waits for a window is switched off even now.
        if let Some(slot) = self.pending_rule.take() {
            self.rule_off(slot);
        }
        self.off = true;
        self.events = None;
        self.candidates.clear();
        self.bound.clear();
        self.unbound_seen.clear();
        self.closed.clear();
        self.unbound_gone = false;
    }

    /// Switches the rule in `slot` off. Sent even when the adapter takes
    /// no other request any more, and not counted as a failure: a rule
    /// left on matches only a title nobody else has, until the desktop's
    /// next reload.
    fn rule_off(&mut self, slot: usize) {
        if let Some(request) = rule_off_request(&self.app_id, slot) {
            let _ = socket::request(&self.request, self.guard, request.as_bytes(), self.deadline);
        }
    }

    /// The rule of `t` is of no more use: switched off, unless that was
    /// done already (the adapter turned itself off meanwhile).
    fn rule_done(&mut self, t: &Ticket) {
        if let Some(slot) = t.rule
            && self.pending_rule == Some(slot)
        {
            self.pending_rule = None;
            self.rule_off(slot);
        }
    }

    /// One request, and its reply read by `read`. A request that the
    /// desktop answered and refused is not a failure of the adapter;
    /// every other error is, and [`MAX_FAILURES`] of them in a row turn
    /// the adapter off.
    fn exchange<T>(
        &mut self,
        request: &str,
        read: impl FnOnce(&[u8]) -> Result<T, PlaceError>,
    ) -> Result<T, PlaceError> {
        if self.off {
            return Err(PlaceError::Off);
        }
        let result = socket::request(&self.request, self.guard, request.as_bytes(), self.deadline)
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

    /// This process's windows.
    fn clients(&mut self) -> Result<Vec<Client>, PlaceError> {
        let pid = self.pid;
        self.exchange(CLIENTS_REQUEST, |bytes| reply::clients(bytes, pid))
    }

    /// The window that has the keyboard focus, which may be another
    /// program's; `None` when no window has it or the answer cannot be
    /// read. A reply that is not the documented shape is taken as no
    /// window, not as a failure of the adapter: what Hyprland answers when
    /// no window has the focus is not documented.
    fn active(&mut self) -> Option<reply::Active> {
        self.exchange(ACTIVE_REQUEST, |bytes| {
            Ok(reply::active(bytes).ok().flatten())
        })
        .ok()
        .flatten()
    }

    /// One dispatcher call. The desktop's answer is `ok` or a reason; a
    /// reason fails the part it was for. [`MAX_FAILURES`] calls refused
    /// in a row turn the adapter off: a desktop that takes none of our
    /// calls is not asked again for every window.
    fn dispatch(&mut self, call: &str) -> Result<(), PlaceError> {
        let result = self.exchange(&format!("/dispatch {call}"), ok_reply);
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

    /// Where the window at `address` is now.
    fn reread(&mut self, address: u64) -> Option<Facts> {
        let list = self.clients().ok()?;
        list.into_iter()
            .find(|c| c.address == address)
            .map(|c| c.facts)
    }

    fn bound_mut(&mut self, address: u64) -> Option<&mut Bound> {
        self.bound.iter_mut().find(|b| b.address == address)
    }

    /// The list shows the bound window at `address` with `facts`. When
    /// they differ from what the shell was told, the shell is told at the
    /// next [`Placer::poll`]: the event that follows a call of this
    /// adapter finds nothing new by then, so it would not say it.
    fn learn(&mut self, address: u64, facts: &Facts) {
        if let Some(b) = self.bound_mut(address)
            && b.facts != *facts
        {
            b.facts = facts.clone();
            b.changed = true;
        }
    }

    /// Reads the events that have arrived. A broken event stream turns
    /// the adapter off: without it no window can be found.
    fn pump(&mut self) {
        let Some(events) = self.events.as_mut() else {
            return;
        };
        let Ok(lines) = events.read() else {
            self.turn_off();
            return;
        };
        let now = Instant::now();
        for line in &lines {
            self.on_event(line, now);
        }
        self.candidates
            .retain(|c| now.duration_since(c.seen) < CANDIDATE_AGE);
    }

    fn on_event(&mut self, line: &str, now: Instant) {
        let event = reply::event(line);
        // A window at an address that closed before: that address is a
        // window again.
        if let Some(Event::Opened { address, .. }) = &event {
            self.closed.retain(|a| a != address);
        }
        match event {
            Some(Event::Opened {
                address,
                class,
                title,
            }) if class == self.app_id => {
                if self.candidates.len() >= MAX_CANDIDATES {
                    self.candidates.pop_front();
                }
                self.candidates.push_back(Candidate {
                    address,
                    seen: now,
                    title: rule_title_ok(title).then(|| title.to_owned()),
                });
            }
            Some(Event::Closed { address }) => {
                self.candidates.retain(|c| c.address != address);
                if let Some(i) = self.bound.iter().position(|b| b.address == address) {
                    let gone = self.bound.swap_remove(i);
                    self.changes.push(Change {
                        window: gone.window,
                        what: What::Closed,
                    });
                    remember(&mut self.closed, address);
                } else if let Some(i) = self.unbound_seen.iter().position(|a| *a == address) {
                    // A window of ours that could not be told apart is
                    // gone: the others may be told apart now.
                    self.unbound_seen.remove(i);
                    self.unbound_gone = true;
                    remember(&mut self.closed, address);
                }
            }
            Some(Event::Moved { address, workspace }) => {
                if let Some(b) = self.bound_mut(address) {
                    b.facts.workspace = workspace;
                    b.changed = true;
                    // A floating window may sit elsewhere now.
                    b.reread |= b.facts.floating == Some(true);
                }
            }
            Some(Event::Floating { address, floating }) => {
                if let Some(b) = self.bound_mut(address) {
                    b.facts.floating = Some(floating);
                    if !floating {
                        b.facts.position = None;
                        b.facts.size = None;
                    }
                    b.changed = true;
                    b.reread |= floating;
                }
            }
            // Which window's state changed is not said: every bound one is
            // read again.
            Some(Event::Fullscreen) if !self.bound.is_empty() => {
                for b in &mut self.bound {
                    b.reread = true;
                }
                self.look_again = true;
            }
            // A floating window that was moved or resized by hand sends no
            // event; a change of focus usually follows. Only while a bound
            // window floats is the list read again, once per change.
            Some(Event::Active { .. }) => {
                let mut any = false;
                for b in &mut self.bound {
                    if b.facts.floating == Some(true) {
                        b.reread = true;
                        any = true;
                    }
                }
                self.look_again |= any;
            }
            _ => {}
        }
    }

    /// Tells the shell about the windows that events changed, after one
    /// reading of the window list where a position is wanted.
    fn report_changes(&mut self) {
        let look_again = std::mem::take(&mut self.look_again);
        if !look_again && !self.bound.iter().any(|b| b.changed) {
            return;
        }
        let list = if self.bound.iter().any(|b| b.reread) {
            self.clients().ok()
        } else {
            None
        };
        for b in &mut self.bound {
            let mut differs = false;
            if b.reread
                && let Some(c) = list.iter().flatten().find(|c| c.address == b.address)
                && c.facts != b.facts
            {
                b.facts = c.facts.clone();
                differs = true;
            }
            b.reread = false;
            if !b.changed && !differs {
                continue;
            }
            b.changed = false;
            self.changes.push(Change {
                window: b.window,
                what: What::Moved(b.facts.clone()),
            });
        }
    }

    /// Where in the list of opened windows the one for `t` is: the first
    /// that opened since the ticket was taken. With `exact`, a ticket
    /// that has a rule takes only the window that opened with its first
    /// title, so that another window of this process that opens while
    /// this one is held back is not taken for it.
    fn candidate(&self, t: &Ticket, exact: bool) -> Option<usize> {
        self.candidates.iter().position(|c| {
            c.seen >= t.since && (!exact || t.first_title.is_none() || c.title == t.first_title)
        })
    }

    /// The window a ticket is for: the first window of this application
    /// that opened since the ticket was taken (for a window with a rule,
    /// the one that opened with its first title), confirmed as this
    /// process's by the window list. When no such event came in time, or
    /// the window was on screen already, the window list alone decides
    /// ([`one_of`]).
    fn find(&mut self, t: &Ticket) -> Result<Client, PlaceError> {
        if self.off {
            return Err(PlaceError::Off);
        }
        let mut address = None;
        if !t.mapped {
            let until = t.since + self.bind_wait;
            let at = loop {
                self.pump();
                if let Some(i) = self.candidate(t, true) {
                    break Some(i);
                }
                let Some(events) = &self.events else {
                    return Err(PlaceError::Off);
                };
                if !events.wait(until) {
                    // A window that was not announced with its first
                    // title is looked for as one without a rule is.
                    break self.candidate(t, false);
                }
            };
            address = at
                .and_then(|i| self.candidates.remove(i))
                .map(|c| c.address);
            if address.is_some() {
                self.missed = 0;
            } else {
                // The desktop does not announce this application's
                // windows; waiting for every further one helps nobody.
                self.missed = self.missed.saturating_add(1);
                if self.missed >= MAX_FAILURES {
                    self.turn_off();
                    return Err(PlaceError::NotFound);
                }
            }
        }
        // A window on screen already: the events that came meanwhile are
        // read first, so a window the desktop said has closed is known.
        if t.mapped {
            self.pump();
        }
        let mut list = self.clients()?;
        match address {
            Some(address) => list
                .into_iter()
                .find(|c| c.address == address)
                .ok_or(PlaceError::NotOurs),
            None => {
                // A window the desktop said has closed may still be in the
                // list for a moment; it is not counted.
                list.retain(|c| {
                    self.bound.iter().all(|b| b.address != c.address)
                        && !self.closed.contains(&c.address)
                });
                for c in &list {
                    remember(&mut self.unbound_seen, c.address);
                }
                one_of(list, t.title_now.as_deref())
            }
        }
    }

    /// Asks the desktop to maximise the window at `address`. The call
    /// without `action` toggles (24.5), so it is sent only for a window
    /// the list says is not maximised.
    fn maximize(&mut self, address: u64) -> Result<(), PlaceError> {
        let window = quote(address_selector(address).as_bytes());
        self.dispatch(&format!(
            "hl.dsp.window.fullscreen({{ window = {window}, mode = \"maximized\" }})"
        ))
    }

    /// Gives the window at `address` what `want` asks for.
    fn apply(&mut self, address: u64, want: &Placement, done: &mut Done) {
        let window = quote(address_selector(address).as_bytes());
        // The facts in `done` are older than a request that was sent.
        let mut old = false;
        // A call for the workspace was sent and taken.
        let mut moved = false;
        // A call to maximise was sent and taken.
        let mut maximized = false;
        let version = self.version;

        if let Some(workspace) = &want.workspace {
            done.workspace = if same_workspace(done.facts.workspace.as_ref(), workspace) {
                Part::Applied
            } else if let Some(target) =
                workspace_target(workspace, version).and_then(|t| literal(&t))
            {
                old = true;
                moved = self
                    .dispatch(&format!(
                        "hl.dsp.window.move({{ window = {window}, workspace = {target}, follow = false }})"
                    ))
                    .is_ok();
                if moved { Part::Applied } else { Part::Failed }
            } else {
                Part::Failed
            };
        } else if let Some(monitor) = &want.monitor {
            // A workspace belongs to a monitor, so the monitor is asked
            // for only when no workspace is.
            done.monitor = if let Some(monitor) = literal(monitor) {
                old = true;
                applied(self.dispatch(&format!(
                    "hl.dsp.window.move({{ window = {window}, monitor = {monitor}, follow = false }})"
                )))
            } else {
                Part::Failed
            };
        }

        if want.floating == Some(true) {
            let mut floats = done.facts.floating == Some(true);
            if !floats
                && self
                    .dispatch(&format!(
                        "hl.dsp.window.float({{ window = {window}, action = \"enable\" }})"
                    ))
                    .is_ok()
                && let Some(facts) = self.reread(address)
            {
                // The window list says whether the window floats now.
                floats = facts.floating == Some(true);
                done.facts = facts;
                old = false;
            }
            done.floating = if floats { Part::Applied } else { Part::Failed };
            // The size first: a resize keeps the window's centre, a move
            // puts its top left corner where asked. A size that was not
            // given does not hold the position back.
            if let Some((w, h)) = want.size {
                done.size = if floats {
                    old = true;
                    applied(self.dispatch(&format!(
                        "hl.dsp.window.resize({{ window = {window}, x = {w}, y = {h}, relative = false }})"
                    )))
                } else {
                    Part::Failed
                };
            }
            if let Some((x, y)) = want.position {
                done.position = if floats {
                    old = true;
                    applied(self.dispatch(&format!(
                        "hl.dsp.window.move({{ window = {window}, x = {x}, y = {y}, relative = false }})"
                    )))
                } else {
                    Part::Failed
                };
            }
        }

        // Maximised is asked of the desktop, and only when its list says
        // the window is not: the call toggles.
        if want.state == Some(Shown::Maximized) {
            done.state = if done.facts.state == Some(Shown::Maximized) {
                Part::Applied
            } else if self.maximize(address).is_ok() {
                old = true;
                maximized = true;
                Part::Applied
            } else {
                Part::Failed
            };
        }

        if old && let Some(facts) = self.reread(address) {
            done.facts = facts;
            old = false;
        }
        if maximized && !old && done.facts.state != Some(Shown::Maximized) {
            done.state = Part::Failed;
        }
        // `ok` says the call was taken, not where the window went. When
        // the window list was read after the call and has the window on
        // another workspace, the workspace was not set.
        if moved
            && !old
            && let (Some(now), Some(wanted)) = (&done.facts.workspace, &want.workspace)
            && !same_workspace(Some(now), wanted)
        {
            done.workspace = Part::Failed;
        }
    }
}

impl Placer for Hyprland {
    fn desktop(&self) -> Desktop {
        Desktop {
            kind: DesktopKind::Hyprland,
            version: Some(self.version),
            name: None,
            wayland: true,
            limit: None,
        }
    }

    fn caps(&self) -> Caps {
        if self.off {
            return Caps::NONE;
        }
        let mut caps = Caps::hyprland();
        if !self.rule_before_show {
            caps.workspace = Cap {
                read: true,
                set: SetWhen::AfterShow,
            };
        }
        caps
    }

    fn before_show(&mut self, w: &Expect, want: &Placement) -> Result<Ticket, PlaceError> {
        if self.off {
            return Err(PlaceError::Off);
        }
        // A name that may not be sent: nothing is sent at all.
        if want
            .workspace
            .as_ref()
            .is_some_and(|ws| workspace_target(ws, self.version).is_none())
            || want.monitor.as_deref().is_some_and(|m| !name_ok(m))
        {
            return Err(PlaceError::BadName);
        }
        let mut rule = None;
        // A window on screen already opened long ago: no rule can reach it.
        if self.rule_before_show
            && !w.mapped
            && let (Some(title), Some(workspace)) = (&w.title, &want.workspace)
            && let Some(request) =
                rule_request(&self.app_id, self.next_rule, title, workspace, self.version)
        {
            let slot = self.next_rule;
            self.next_rule = (slot + 1) % RULES;
            if self.exchange(&request, ok_reply).is_ok() {
                rule = Some(slot);
                self.pending_rule = Some(slot);
            }
        }
        Ok(Ticket {
            rule,
            first_title: rule.and(w.title.clone()),
            ..Ticket::of(w)
        })
    }

    fn after_show(&mut self, t: Ticket, want: &Placement) -> Result<Done, PlaceError> {
        let found = self.find(&t);
        self.rule_done(&t);
        let client = found?;
        let window = Handle(self.next);
        self.next += 1;
        let mut done = Done {
            window,
            workspace: Part::NotAsked,
            monitor: Part::NotAsked,
            floating: Part::NotAsked,
            position: Part::NotAsked,
            size: Part::NotAsked,
            facts: client.facts,
            state: Part::NotAsked,
        };
        self.unbound_seen.retain(|a| *a != client.address);
        self.bound.push(Bound {
            window,
            address: client.address,
            facts: done.facts.clone(),
            changed: false,
            reread: false,
        });
        self.apply(client.address, want, &mut done);
        if let Some(b) = self.bound_mut(client.address) {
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
        // The shell lets go of a window that closes before the desktop
        // says so: it is a window of ours that no ticket binds until its
        // `closewindow` comes, which then wakes the retry.
        if let Some(i) = self.bound.iter().position(|b| b.window == w) {
            let gone = self.bound.swap_remove(i);
            remember(&mut self.unbound_seen, gone.address);
        }
    }

    fn cancel(&mut self, t: Ticket) {
        self.rule_done(&t);
    }

    fn take_unbound_gone(&mut self) -> bool {
        std::mem::take(&mut self.unbound_gone)
    }

    fn set_states(&mut self, windows: &[(Handle, Shown)]) -> Vec<Part> {
        let asked = |state: &Shown| *state == Shown::Maximized;
        let failed = || {
            windows
                .iter()
                .map(|(_, s)| {
                    if asked(s) {
                        Part::Failed
                    } else {
                        Part::NotAsked
                    }
                })
                .collect()
        };
        if self.off {
            return failed();
        }
        // The list decides, as for one window: read it first.
        let Ok(list) = self.clients() else {
            return failed();
        };
        let addresses: Vec<Option<u64>> = windows
            .iter()
            .map(|(handle, state)| {
                let b = self.bound.iter().find(|b| b.window == *handle)?;
                asked(state).then_some(b.address)
            })
            .collect();
        let now: Vec<Option<&Client>> = addresses
            .iter()
            .map(|a| a.and_then(|a| list.iter().find(|c| c.address == a)))
            .collect();
        let acted = last_per_workspace(
            &now.iter()
                .map(|c| c.map(|c| c.facts.workspace.as_ref()))
                .collect::<Vec<_>>(),
        );
        let mut parts = vec![Part::NotAsked; windows.len()];
        // Which window has the focus, read before the first maximise call
        // and only when one will be sent: maximising a window that does
        // not have the focus while another of its workspace has it leaves
        // no window active on Hyprland 0.57.2 (measured).
        let will_send = now.iter().enumerate().any(|(i, client)| {
            acted[i] && client.is_some_and(|c| c.facts.state != Some(Shown::Maximized))
        });
        let before = if will_send { self.active() } else { None };
        let mut sent = Vec::new();
        for (i, client) in now.iter().enumerate() {
            let Some(client) = client.filter(|_| acted[i]) else {
                continue;
            };
            parts[i] = if client.facts.state == Some(Shown::Maximized) {
                self.learn(client.address, &client.facts);
                Part::Applied
            } else if self.maximize(client.address).is_ok() {
                sent.push((i, client.address));
                Part::Applied
            } else {
                Part::Failed
            };
        }
        if sent.is_empty() {
            return parts;
        }
        // `ok` says the call was taken: the list says whether the window
        // is maximised now. A list that cannot be read leaves the word of
        // the call, as for one window.
        let Ok(list) = self.clients() else {
            return parts;
        };
        let mut focus = None;
        for (i, address) in sent {
            let Some(client) = list.iter().find(|c| c.address == address) else {
                continue;
            };
            if client.facts.state != Some(Shown::Maximized) {
                parts[i] = Part::Failed;
            } else if focus.is_none() && took_focus(before.as_ref(), address, &client.facts) {
                focus = Some(address);
            }
            // The window's record is to say what the window is now.
            self.learn(address, &client.facts);
        }
        // The focus goes back to the window that covers the one that had
        // it. Its answer changes no part: the state was set.
        if let Some(address) = focus {
            let window = quote(address_selector(address).as_bytes());
            let _ = self.dispatch(&format!("hl.dsp.focus({{ window = {window} }})"));
        }
        parts
    }

    fn events(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.events.as_ref().map(Events::fd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(name: &str, number: Option<i32>) -> Workspace {
        Workspace {
            name: name.to_owned(),
            number,
        }
    }

    #[test]
    fn a_window_is_on_a_workspace_by_number_or_by_name() {
        assert!(same_workspace(
            Some(&ws("3", Some(3))),
            &ws("three", Some(3))
        ));
        assert!(!same_workspace(Some(&ws("3", Some(3))), &ws("3", Some(4))));
        assert!(same_workspace(Some(&ws("mail", None)), &ws("mail", None)));
        assert!(!same_workspace(Some(&ws("mail", None)), &ws("chat", None)));
        assert!(!same_workspace(Some(&ws("3", None)), &ws("3", Some(3))));
        assert!(!same_workspace(None, &ws("3", Some(3))));
    }

    #[test]
    fn of_the_windows_on_one_workspace_only_the_last_is_maximised() {
        let one = ws("1", Some(1));
        let two = ws("2", Some(2));
        let named = ws("mail", None);
        assert_eq!(
            last_per_workspace(&[
                Some(Some(&one)),
                Some(Some(&two)),
                Some(Some(&one)),
                None,
                Some(None),
                Some(Some(&named)),
            ]),
            [false, true, true, false, true, true]
        );
        // A window that is gone or not asked about takes nothing over.
        assert_eq!(last_per_workspace(&[Some(Some(&one)), None]), [true, false]);
        assert!(last_per_workspace(&[]).is_empty());
    }

    #[test]
    fn only_another_window_of_the_same_workspace_loses_the_focus_to_a_maximise() {
        let on = |workspace: Option<Workspace>| Facts {
            workspace,
            ..Facts::default()
        };
        let active =
            |address: u64, workspace: Option<Workspace>| reply::Active { address, workspace };
        let one = Some(ws("1", Some(1)));
        let a = active(0x20, one.clone());
        assert!(took_focus(Some(&a), 0x10, &on(one.clone())));
        // By name, for a workspace without a number.
        let pad = Some(ws("special:pad", None));
        assert!(took_focus(
            Some(&active(0x20, pad.clone())),
            0x10,
            &on(pad.clone())
        ));
        // The window itself had it; another workspace; nothing active; a
        // workspace not known on either side.
        assert!(!took_focus(Some(&a), 0x20, &on(one.clone())));
        assert!(!took_focus(Some(&a), 0x10, &on(Some(ws("2", Some(2))))));
        assert!(!took_focus(Some(&a), 0x10, &on(pad)));
        assert!(!took_focus(None, 0x10, &on(one.clone())));
        assert!(!took_focus(Some(&a), 0x10, &on(None)));
        assert!(!took_focus(Some(&active(0x20, None)), 0x10, &on(one)));
    }

    #[test]
    fn the_rule_requests_hold_only_checked_names() {
        let app = "test.app.Terminal";
        let v = Version {
            major: 0,
            minor: 57,
            patch: 2,
        };
        assert_eq!(
            rule_request(app, 0, "t-1a2b3c", &ws("3", Some(3)), v).as_deref(),
            Some(
                "/eval _G[\"test.app.Terminal-restore-1\"] = hl.window_rule({ name = \"test.app.Terminal-restore-1\", match = { initial_title = \"^t-1a2b3c$\" }, workspace = \"3 silent\" })"
            )
        );
        assert_eq!(
            rule_off_request(app, 7).as_deref(),
            Some(
                "/eval local rule = _G[\"test.app.Terminal-restore-8\"]; if rule then rule:set_enabled(false) end"
            )
        );
        assert_eq!(rule_request(app, 0, "a title", &ws("3", Some(3)), v), None);
        assert_eq!(rule_request(app, 0, "t\"x", &ws("3", Some(3)), v), None);
        // A character a pattern reads as more than itself is not matched.
        for title in ["t.x", "t+x", "t:x", "t*x", "^t", "t$", ""] {
            assert_eq!(
                rule_request(app, 0, title, &ws("3", Some(3)), v),
                None,
                "{title}"
            );
        }
        assert!(rule_request(app, 0, "crab_1-ff", &ws("3", Some(3)), v).is_some());
        assert_eq!(rule_request(app, 0, "t", &ws("my mail", None), v), None);
        assert_eq!(rule_request("an app", 0, "t", &ws("3", Some(3)), v), None);
    }
}
