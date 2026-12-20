//! Reaching a plain window from outside it: what the shell answers when
//! another process asks for the open windows or asks for one of them to
//! become a session, and what the windows of one process know of each
//! other for the Sessions list.
//!
//! The shell collects [`WindowFacts`] from its windows, chooses the one a
//! request means with [`pick`], starts the hand-over with
//! [`TerminalWindow::promote_for_request`] and keeps the answer in a
//! [`Pending`] until the outcome is known or the wait is over. Nothing
//! here blocks the UI thread.
//!
//! A request to show a session in a window may name an open plain window
//! instead of a session ([`window_named_by`]). The shell gives it to that
//! window ([`TerminalWindow::open_session_or_hand_over`]), which lists
//! the sessions off the UI thread: a session of that name always wins and
//! opens in its own window as it did; without one the window becomes the
//! session, stays open and is brought to the front. No second window
//! opens: the window is the session's window already.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use super::{BannerKind, TerminalWindow};
use crate::instance::WindowRequest;
use crate::launch::{TargetError, resolve_target};
use crate::layout::WindowId;
use crate::session::SessionInfo;
use crate::{Host, Waker};

/// The sessions of this machine's session service, or why they could not
/// be listed.
pub type Listed = Result<Vec<SessionInfo>, String>;

/// How a hand-over asked for from outside the window ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandoverReport {
    /// The daemon runs the session of this name.
    Session(String),
    /// The window is as it was; why.
    Failed(String),
}

/// How long a request waits for a hand-over's outcome before it is
/// answered with [`STILL_CHECKED`]. Shorter than the wait of the IPC
/// connection ([`crabitty_ipc::PROMOTE_REPLY_TIMEOUT`]).
pub const ANSWER_WITHIN: Duration = Duration::from_secs(15);

/// The answer to a request whose hand-over has no outcome yet.
pub const STILL_CHECKED: &str =
    "the window is still becoming a session, and whether that worked is not known yet";

/// Most steps up the parent chain when looking for the window a process
/// runs in.
pub const PARENT_STEPS: usize = 64;

const NAME_RULE: &str = "a window name is 1 to 64 letters, digits, '.', '_' or '-'";

/// What a request needs to know of one window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowFacts {
    /// The window.
    pub id: WindowId,
    /// The window's name; a session window's is its session's.
    pub name: String,
    /// The window shows a session: it is not a plain window.
    pub session: bool,
    /// Tabs.
    pub tabs: u32,
    /// Panes, parked ones included.
    pub panes: u32,
    /// The window's title, without control characters.
    pub title: String,
    /// The process ids of the panes' own programs (none for a session
    /// window: its programs are the daemon's).
    pub pids: Vec<u32>,
}

impl WindowFacts {
    /// The window as the IPC lists it; `None` for a session window.
    #[must_use]
    pub fn listed(&self) -> Option<crabitty_ipc::WindowInfo> {
        (!self.session).then(|| crabitty_ipc::WindowInfo {
            name: self.name.clone(),
            tabs: self.tabs,
            panes: self.panes,
            title: self.title.clone(),
        })
    }
}

/// The parent of process `pid`, from `/proc`.
#[cfg(target_os = "linux")]
#[must_use]
pub fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The program's name is in brackets and may itself hold brackets and
    // spaces: the fields count from the last closing one.
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_ascii_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse().ok().filter(|p| *p != 0)
}

/// The parent of process `pid`, from the process table (macOS; not run
/// on a Mac yet).
#[cfg(target_os = "macos")]
#[must_use]
pub fn parent_of(pid: u32) -> Option<u32> {
    crabitty_pty::process::facts(pid)
        .ok()
        .flatten()
        .map(|f| f.ppid)
        .filter(|p| *p != 0)
}

/// The parent of process `pid`: not known on this system.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[must_use]
pub fn parent_of(_pid: u32) -> Option<u32> {
    None
}

/// The window whose pane `pid` runs in: `pid` or one of its ancestors (at
/// most [`PARENT_STEPS`] steps up, each from `parent`) is a pane's own
/// program. On Windows, where [`parent_of`] knows no parents, also a
/// window one of whose panes holds `pid` in its job (the job a pane's
/// first program and everything it starts run in; a program that left
/// the job on purpose is not found).
#[must_use]
pub fn window_of(
    windows: &[WindowFacts],
    pid: u32,
    parent: &dyn Fn(u32) -> Option<u32>,
) -> Option<WindowId> {
    #[cfg(windows)]
    {
        window_up(windows, pid, parent).or_else(|| window_by_job(windows, pid))
    }
    #[cfg(not(windows))]
    {
        window_up(windows, pid, parent)
    }
}

fn window_up(
    windows: &[WindowFacts],
    pid: u32,
    parent: &dyn Fn(u32) -> Option<u32>,
) -> Option<WindowId> {
    let mut at = pid;
    for step in 0..=PARENT_STEPS {
        if at <= 1 {
            return None;
        }
        if let Some(w) = windows.iter().find(|w| w.pids.contains(&at)) {
            return Some(w.id);
        }
        if step < PARENT_STEPS {
            at = parent(at)?;
        }
    }
    None
}

/// Windows: the window one of whose panes' jobs holds `pid`
/// (`crabitty_pty::session_groups` names the processes of the job of a
/// pane this process started or claimed).
#[cfg(windows)]
fn window_by_job(windows: &[WindowFacts], pid: u32) -> Option<WindowId> {
    if pid <= 1 {
        return None;
    }
    windows
        .iter()
        .find(|w| {
            w.pids.iter().any(|&p| {
                crabitty_pty::session_groups(p).is_ok_and(|members| members.contains(&pid))
            })
        })
        .map(|w| w.id)
}

/// Why a build for a system other than Linux, macOS and Windows hands no
/// window over.
pub const NOT_ON_THIS_SYSTEM: &str = "a window cannot be turned into a session on this system";

/// The answer to a request for the plain windows: session windows are
/// left out.
#[must_use]
pub fn listing(windows: &[WindowFacts]) -> crabitty_ipc::Response {
    crabitty_ipc::Response::Windows(
        windows
            .iter()
            .filter_map(WindowFacts::listed)
            .take(crabitty_ipc::MAX_WINDOWS)
            .collect(),
    )
}

/// The answer to "does the requesting process run in one of the plain
/// windows?": `peer` is that process as the socket reports it, never as a
/// message says. A session window's panes run in the daemon, so a process
/// in one of them is not found.
#[must_use]
pub fn inside(
    windows: &[WindowFacts],
    peer: Option<u32>,
    parent: &dyn Fn(u32) -> Option<u32>,
) -> crabitty_ipc::Response {
    crabitty_ipc::Response::Inside(peer.and_then(|p| window_of(windows, p, parent)).is_some())
}

/// The plain window a hand-over request means, or why none: `window` is
/// its name (`None`: the window the requesting process runs in), `peer`
/// the requesting process as the socket reports it (never as the message
/// says) and `parent` the parent of a process ([`parent_of`]).
///
/// A request from inside the window it means is refused as recursion
/// unless `nested`: attaching that session there would show it inside
/// itself. The window's shells are children of this process, so the
/// parent chain of the peer tells. This is a guard against confusion, not
/// a security boundary: every process of the same user may ask anyway,
/// and may say `nested`.
pub fn pick(
    windows: &[WindowFacts],
    window: Option<&str>,
    nested: bool,
    peer: Option<u32>,
    parent: &dyn Fn(u32) -> Option<u32>,
) -> Result<WindowId, String> {
    let home = peer.and_then(|p| window_of(windows, p, parent));
    let found = match window {
        Some(name) => windows
            .iter()
            .find(|w| w.name == name)
            .ok_or_else(|| format!("no open window is named {name}"))?,
        None => windows
            .iter()
            .find(|w| Some(w.id) == home)
            .ok_or("no window was named, and the command does not run inside an open window")?,
    };
    if found.session {
        return Err(format!("{} is already a session", found.name));
    }
    if home == Some(found.id) && !nested {
        return Err(format!(
            "refusing to attach the window {} from inside one of its own panes (recursion); \
             use --nested to do it anyway",
            found.name
        ));
    }
    Ok(found.id)
}

/// The open plain window a request for a session's window may mean
/// instead of a session: the window of that name, else the only one whose
/// name starts with it, as a session's target resolves. `None`: the
/// request is not for an existing session of this machine by its name (a
/// new one, another host's, a paired device's, a tmux server's, the most
/// recent one, or no session at all), no plain window matches, or several
/// start so.
///
/// Whether a session has that name is not known here: the window finds
/// out ([`TerminalWindow::open_session_or_hand_over`]), and a session
/// always wins.
#[must_use]
pub fn window_named_by(windows: &[WindowFacts], request: &WindowRequest) -> Option<WindowId> {
    let target = local_session_target(request)?;
    let plain = || windows.iter().filter(|w| !w.session);
    if let Some(w) = plain().find(|w| w.name == target) {
        return Some(w.id);
    }
    let mut starts = plain().filter(|w| w.name.starts_with(target));
    let only = starts.next()?;
    starts.next().is_none().then_some(only.id)
}

/// The name a request gives for an existing session of this machine.
fn local_session_target(request: &WindowRequest) -> Option<&str> {
    let s = request.session.as_ref()?;
    if s.host.is_some() || s.paired.is_some() || s.of.is_some() || s.new || s.tmux {
        return None;
    }
    s.session
        .as_deref()
        .filter(|t| crabitty_ipc::window_name_is_valid(t))
}

/// Whether `target` means a session of the list: one has that name or
/// starts with it (several that start so are the attach's to report, not
/// a reason to take a window instead). Without a list no session is
/// known: the session service is not started for a list, and without it
/// no session runs.
#[must_use]
pub fn names_a_session(target: &str, listed: &Listed) -> bool {
    match listed {
        Ok(list) => !matches!(
            resolve_target(Some(target), list, false),
            Err(TargetError::NotFound(_))
        ),
        Err(_) => false,
    }
}

/// Answers that wait for a hand-over's outcome. `R` is what answers (the
/// IPC connection's replier).
pub struct Pending<R> {
    waiting: Vec<Waiting<R>>,
}

struct Waiting<R> {
    rx: Receiver<HandoverReport>,
    deadline: Instant,
    reply: R,
}

impl<R> Default for Pending<R> {
    fn default() -> Self {
        Self {
            waiting: Vec::new(),
        }
    }
}

impl<R> std::fmt::Debug for Pending<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pending")
            .field("waiting", &self.waiting.len())
            .finish()
    }
}

impl<R> Pending<R> {
    /// `reply` answers once `rx` reports, at the latest at `now` plus
    /// [`ANSWER_WITHIN`]. Returns that moment: wake then.
    pub fn push(&mut self, rx: Receiver<HandoverReport>, reply: R, now: Instant) -> Instant {
        let deadline = now + ANSWER_WITHIN;
        self.waiting.push(Waiting {
            rx,
            deadline,
            reply,
        });
        deadline
    }

    /// Whether nothing waits.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    /// The earliest moment an answer is due without an outcome.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.waiting.iter().map(|w| w.deadline).min()
    }

    /// The answers that are due: the session's name, or the reason. Call
    /// after the windows took their wakes and when a deadline passed.
    pub fn ready(&mut self, now: Instant) -> Vec<(R, Result<String, String>)> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.waiting.len() {
            let answer = match self.waiting[i].rx.try_recv() {
                Ok(HandoverReport::Session(name)) => Some(Ok(name)),
                Ok(HandoverReport::Failed(why)) => Some(Err(why)),
                Err(TryRecvError::Disconnected) => Some(Err(
                    "the window closed before it became a session".to_owned(),
                )),
                Err(TryRecvError::Empty) if now >= self.waiting[i].deadline => {
                    Some(Err(STILL_CHECKED.to_owned()))
                }
                Err(TryRecvError::Empty) => None,
            };
            match answer {
                Some(a) => out.push((self.waiting.remove(i).reply, a)),
                None => i += 1,
            }
        }
        out
    }
}

/// A window's place on its process's [`Board`], and what was asked of
/// the window from outside it.
#[derive(Debug, Default)]
pub(super) struct Place {
    asked: Arc<Asked>,
    /// Requests for a session's window that named this window, waiting
    /// for the list of sessions that decides.
    claim: Option<Claim>,
    /// What the overview keeps on this window beyond its own life (bring
    /// here, its questions and calls).
    pub(super) bring: super::overview::BringState,
}

#[derive(Debug)]
struct Claim {
    listed: Receiver<Listed>,
    requests: Vec<WindowRequest>,
}

/// Another window asked this one to become a session (the flag), or to
/// focus one of its panes (the overview's Enter), with the asking
/// window's activation token.
#[derive(Debug, Default)]
struct Asked(
    AtomicBool,
    std::sync::Mutex<Option<(FocusAsk, Option<String>)>>,
);

/// What another window's overview asks this one to focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FocusAsk {
    /// A pane of a tab of this window.
    Local {
        /// The tab.
        tab: crate::layout::TabId,
        /// The pane.
        pane: crate::layout::PaneId,
    },
    /// A parked pane of this window: restored beside the focused pane.
    Parked(crate::layout::PaneId),
    /// A pane of this session window by the daemon's ids; `None`: the
    /// window only.
    Session(Option<crate::launch::FocusHint>),
    /// Something of this window closes (or its session ends) through the
    /// question that goes with it (the overview's Delete).
    Close(CloseAsk),
    /// The rename prompt for something of this window (the overview's
    /// F2).
    Rename(RenameAsk),
}

/// What another window's overview asks this one to close or end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CloseAsk {
    /// A pane of a tab of this window.
    LocalPane(crate::layout::PaneId),
    /// A parked pane of this window.
    LocalParked(crate::layout::PaneId),
    /// A tab of this window.
    LocalTab(crate::layout::TabId),
    /// The window itself.
    Window,
    /// This window's session ends.
    Session,
    /// A pane of this session window, by the daemon's id.
    SessionPane(crabitty_session_proto::ids::PaneId),
    /// The tab of this session window that holds this pane (the daemon's
    /// id).
    SessionTab(crabitty_session_proto::ids::PaneId),
}

/// What another window's overview asks this one to rename.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RenameAsk {
    /// The window, or the session it shows.
    Window,
    /// A tab of this window.
    LocalTab(crate::layout::TabId),
    /// The tab of this session window that holds this pane (the daemon's
    /// id).
    SessionTab(crabitty_session_proto::ids::PaneId),
}

/// What the windows of one process know of each other: the Sessions list
/// of any of them shows the plain ones.
#[derive(Default)]
pub(crate) struct Board {
    seats: Vec<Seat>,
}

struct Seat {
    place: Weak<Asked>,
    waker: Arc<dyn Waker>,
    line: Line,
}

/// One window as the Sessions list shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Line {
    pub(super) id: WindowId,
    pub(super) name: String,
    pub(super) session: bool,
    pub(super) tabs: u32,
    pub(super) panes: u32,
    /// What the overview needs that the pane registry does not hold.
    pub(super) overview: OverviewLine,
    /// Whether it can take a tab or a pane from another window now
    /// (`moves`).
    pub(super) take: super::moves::Take,
}

impl Board {
    fn put(&mut self, place: &Place, waker: &Arc<dyn Waker>, line: Line) {
        let at = Arc::as_ptr(&place.asked);
        if let Some(s) = self.seats.iter_mut().find(|s| s.place.as_ptr() == at) {
            if s.line != line {
                s.line = line;
            }
            return;
        }
        // A window that went away leaves its seat behind: cleared here.
        self.seats.retain(|s| s.place.strong_count() > 0);
        self.seats.push(Seat {
            place: Arc::downgrade(&place.asked),
            waker: waker.clone(),
            line,
        });
    }

    /// The plain windows that live, in the order they opened.
    fn plain(&self) -> Vec<Line> {
        self.seats
            .iter()
            .filter(|s| s.place.strong_count() > 0 && !s.line.session)
            .map(|s| s.line.clone())
            .collect()
    }

    /// Asks window `id` to become a session on its next wake. `false`
    /// when it is gone.
    pub(super) fn ask(&self, id: WindowId) -> bool {
        let Some((asked, waker)) = self
            .seats
            .iter()
            .find(|s| s.line.id == id)
            .and_then(|s| Some((s.place.upgrade()?, s.waker.clone())))
        else {
            return false;
        };
        asked.0.store(true, Ordering::Release);
        waker.wake();
        true
    }

    /// Asks window `id` to focus what `ask` names and come to the front on
    /// its next wake (the overview's Enter), with the asking window's
    /// activation `token` ([`crate::Host::grant_activation`]). `false` when
    /// it is gone.
    pub(super) fn ask_focus(&self, id: WindowId, ask: FocusAsk, token: Option<String>) -> bool {
        let Some((asked, waker)) = self
            .seats
            .iter()
            .find(|s| s.line.id == id)
            .and_then(|s| Some((s.place.upgrade()?, s.waker.clone())))
        else {
            return false;
        };
        *asked
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((ask, token));
        waker.wake();
        true
    }

    /// Whether a window of this process other than `except` shows session
    /// `name` of `daemon`.
    pub(super) fn shows(
        &self,
        except: WindowId,
        daemon: &crate::session::OverviewTarget,
        name: &str,
    ) -> bool {
        self.lines().iter().any(|l| {
            l.id != except
                && l.overview
                    .session
                    .as_ref()
                    .is_some_and(|k| &k.daemon == daemon && k.name == name)
        })
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl TerminalWindow {
    /// What a request from outside needs to know of this window.
    #[must_use]
    pub fn reach_facts(&self) -> WindowFacts {
        let mut ids = self.pane_ids();
        ids.extend(self.tray.panes());
        let session = self.session.is_some();
        let pids = if session {
            Vec::new()
        } else {
            ids.iter()
                .filter_map(|id| self.panes.get(id)?.pane.process_id())
                .collect()
        };
        let title: String = crate::notify::sanitize(&self.title, crabitty_ipc::MAX_TITLE_BYTES / 4);
        WindowFacts {
            id: self.id,
            name: self.reach_name(),
            session,
            tabs: count(self.model.len()),
            panes: count(ids.len()),
            title,
            pids,
        }
    }

    /// The window's name; a session window's is its session's.
    fn reach_name(&self) -> String {
        match &self.session {
            Some(s) if !s.info.name.is_empty() => crate::notify::sanitize(&s.info.name, 64),
            _ => self.window_name().to_owned(),
        }
    }

    /// A hand-over runs or waits for its outcome.
    pub(super) fn reach_handing_over(&self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            self.handover_active()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            false
        }
    }

    /// Hands this plain window over for a request from outside: the
    /// window stays open as a window of the session (`keep_open`) or
    /// closes once the daemon runs it; `name` renames it first. The
    /// receiver reports the outcome once (nothing while it is unknown;
    /// it disconnects if the window goes away first). `Err` says why
    /// nothing was started: the window is as it was, its name too.
    pub fn promote_for_request(
        &mut self,
        host: &mut dyn Host,
        keep_open: bool,
        name: Option<&str>,
    ) -> Result<Receiver<HandoverReport>, String> {
        if self.session.is_some() {
            return Err(format!("{} is already a session", self.reach_name()));
        }
        if self.reach_handing_over() {
            // Starting again would stop the hand-over that runs.
            return Err("the window is already becoming a session".into());
        }
        let then = if keep_open {
            super::promote::Then::Keep
        } else {
            super::promote::Then::Close
        };
        // The name it has stays taken until the outcome: a hand-over that
        // fails gives it back, whatever opened meanwhile.
        let mut before = None;
        if let Some(n) = name {
            if !super::promote::valid_name(n) {
                return Err(NAME_RULE.into());
            }
            before = self
                .name
                .set_keeping(n)
                .map_err(|()| format!("another open window is named {n}"))?;
        }
        if let Err(e) = self.handover_start(host, then) {
            if let Some(b) = before {
                self.name.take_back(b);
            }
            return Err(match e {
                crate::action::ActionError::Unavailable(why) => why.to_owned(),
                e => e.to_string(),
            });
        }
        Ok(self.reach_report(before))
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(super) fn reach_report(
        &mut self,
        name_before: Option<super::promote::KeptName>,
    ) -> Receiver<HandoverReport> {
        self.handover_report(name_before)
    }

    /// No hand-over starts on this system, so nothing reports.
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub(super) fn reach_report(
        &mut self,
        _name_before: Option<super::promote::KeptName>,
    ) -> Receiver<HandoverReport> {
        std::sync::mpsc::channel().1
    }

    /// Writes this window's line on the process's board.
    pub(super) fn reach_sync(&mut self) {
        let line = Line {
            id: self.id,
            name: self.reach_name(),
            session: self.session.is_some(),
            tabs: count(self.model.len()),
            panes: count(self.pane_ids().len() + self.tray.panes().len()),
            overview: self.overview_line(),
            take: self.take_facts(),
        };
        let waker = self.pane().waker().clone();
        self.process
            .with_windows(|b| b.put(&self.reach, &waker, line));
    }

    /// The process's plain windows for the Sessions list, this one's line
    /// fresh.
    pub(super) fn reach_plain_windows(&mut self) -> Vec<Line> {
        self.reach_sync();
        self.process.with_windows(|b| b.plain())
    }

    /// A row of the Sessions list was chosen: the plain window `id`
    /// becomes a session and stays open. Another window does it itself on
    /// its next wake.
    pub(super) fn reach_pick(&mut self, host: &mut dyn Host, id: WindowId) {
        if id == self.id {
            self.reach_become_session(host);
        } else if !self.process.with_windows(|b| b.ask(id)) {
            self.show_banner("That window has closed.".into(), BannerKind::Warning);
            host.request_redraw();
        }
    }

    /// Once per wake: another window's Sessions list asked this one to
    /// become a session, or the sessions a request waits for are listed.
    /// Returns whether to redraw.
    pub(super) fn reach_wake(&mut self, host: &mut dyn Host) -> bool {
        let asked = self.reach.asked.0.swap(false, Ordering::AcqRel);
        if asked {
            self.reach_become_session(host);
        }
        // Another window's overview asked for one of this window's panes;
        // this window's own overview takes its answers and timers.
        let focus = self
            .reach
            .asked
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let focused = focus.is_some();
        if let Some((ask, token)) = focus {
            self.focus_asked(host, ask, true, token);
        }
        let overview = self.overview_wake(host, Instant::now());
        let claimed = self.reach_claim_wake(host);
        // What the overview waits for beyond its own life: a bring after a
        // hand-over, calls on threads.
        let brought = self.bring_wake(host);
        // A move to another window: the windows of other processes, and a
        // move that waits for a window to become a session.
        let moved = self.moves_wake(host, Instant::now());
        self.reach_sync();
        asked || claimed || focused || overview || brought || moved
    }

    /// A request to show a session in a window named this plain window
    /// ([`window_named_by`]). A session of that name wins: the request
    /// then opens its window as it would have. Without one this window
    /// becomes the session, stays open and is brought to the front
    /// ([`Host::present_window`]); it is never refused as a session shown
    /// inside itself, because no view of the session is added. The
    /// sessions are listed on a thread whose answer wakes the window, and
    /// what could not be done is said in the window: the asking program
    /// was answered before.
    pub fn open_session_or_hand_over(&mut self, host: &mut dyn Host, request: WindowRequest) {
        if self.session.is_some() {
            host.request_window(request);
            return;
        }
        if let Some(claim) = self.reach.claim.as_mut() {
            // The list that is on its way decides for this one too.
            claim.requests.push(request);
            return;
        }
        let Some(connector) = crate::instance::session_connector() else {
            host.request_window(request);
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.pane().waker().clone();
        let spawned = std::thread::Builder::new()
            .name("session-list".into())
            .spawn(move || {
                let _ = tx.send(connector.list(None));
                waker.wake();
            });
        if spawned.is_ok() {
            self.reach_claim(rx, request);
        } else {
            host.request_window(request);
        }
    }

    /// Keeps `request` until `listed` answers (the next wake after it
    /// looks).
    pub(super) fn reach_claim(&mut self, listed: Receiver<Listed>, request: WindowRequest) {
        match self.reach.claim.as_mut() {
            Some(claim) => claim.requests.push(request),
            None => {
                self.reach.claim = Some(Claim {
                    listed,
                    requests: vec![request],
                });
            }
        }
    }

    /// Answers the waiting requests once the sessions are listed.
    fn reach_claim_wake(&mut self, host: &mut dyn Host) -> bool {
        let Some(claim) = self.reach.claim.take() else {
            return false;
        };
        let listed = match claim.listed.try_recv() {
            Ok(l) => l,
            Err(TryRecvError::Empty) => {
                self.reach.claim = Some(claim);
                return false;
            }
            Err(TryRecvError::Disconnected) => Err("the listing failed".into()),
        };
        for request in claim.requests {
            // A window that became a session meanwhile is that session:
            // the request opens it as any other.
            let session = self.session.is_some()
                || local_session_target(&request).is_none_or(|t| names_a_session(t, &listed));
            if session {
                host.request_window(request);
            } else {
                // Not started again while one runs: that would stop it.
                self.reach_become_session(host);
                host.present_window(request.activation_token.as_deref());
            }
        }
        true
    }

    fn reach_become_session(&mut self, host: &mut dyn Host) {
        if self.session.is_some() || self.reach_handing_over() {
            return;
        }
        if let Err(e) = self.handover_start(host, super::promote::Then::Keep) {
            let why = match e {
                crate::action::ActionError::Unavailable(why) => why.to_owned(),
                e => e.to_string(),
            };
            self.show_banner(
                format!("This window cannot become a session: {why}"),
                BannerKind::Warning,
            );
        }
        host.request_redraw();
    }

    /// `rename_window`: a one-line prompt with the window's name (a
    /// session window's: its session's).
    pub(super) fn open_window_name_prompt(&mut self, host: &mut dyn Host) {
        self.close_palette(host, false);
        // This prompt is the window's own, not one the overview opened for
        // another session.
        self.overview_rename_dropped();
        let prompt = crate::palette::TextPrompt::WindowName {
            session: self.session.is_some(),
        };
        self.palette = Some(super::PaletteState {
            palette: crate::palette::Palette::text_prompt(prompt, &self.reach_name()),
            previewing: false,
        });
        self.preedit = None;
        host.request_redraw();
    }

    /// The name prompt was confirmed. A plain window takes the name (the
    /// session it becomes will have it); a session window asks its daemon
    /// to rename the session.
    pub(super) fn window_name_answered(&mut self, host: &mut dyn Host, text: &str) {
        // The overview's prompt for a session no window here shows.
        if self.overview_rename_answered(host, text) {
            return;
        }
        let name = text.trim();
        if name.is_empty() || name == self.reach_name() {
            return;
        }
        if !super::promote::valid_name(name) {
            let mut rule = NAME_RULE.to_owned();
            if let Some(first) = rule.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            self.show_banner(rule, BannerKind::Warning);
        } else if self.session.is_some() {
            let rename = crabitty_session_proto::intent::Intent::RenameSession {
                name: name.to_owned(),
            };
            let _ = self.session_intent(rename, Instant::now());
        } else if self.reach_handing_over() {
            self.show_banner(
                "This window is being moved to a session and cannot be renamed now.".into(),
                BannerKind::Warning,
            );
        } else if self.set_window_name(name) {
            self.reach_sync();
            host.chrome_changed();
        } else {
            self.show_banner(
                format!("Another open window is named {name}."),
                BannerKind::Warning,
            );
        }
        host.request_redraw();
    }
}

// ------------------------------------------------------------- overview

/// A parked pane's engine on the board: compared by identity.
#[derive(Clone)]
pub(super) struct TermRef(pub(super) Arc<std::sync::Mutex<crabitty_vt_core::Terminal>>);

impl PartialEq for TermRef {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for TermRef {}

impl std::fmt::Debug for TermRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TermRef")
    }
}

/// A tab as the overview shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LineTab {
    pub(super) id: crate::layout::TabId,
    /// The tab strip's title.
    pub(super) title: String,
    /// Its panes in layout order, and whether each one's program ended.
    pub(super) panes: Vec<(crate::layout::PaneId, bool)>,
    pub(super) focused: crate::layout::PaneId,
}

/// A parked pane as the overview shows it (parked panes are not in the
/// pane registry).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LineParked {
    pub(super) pane: super::overview_model::LocalPane,
    pub(super) terminal: TermRef,
}

/// What the overview needs of a window that the pane registry does not
/// hold: its tabs with their titles and order, its parked panes, and for a
/// session window its daemon and session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct OverviewLine {
    pub(super) tabs: Vec<LineTab>,
    pub(super) active: Option<crate::layout::TabId>,
    pub(super) parked: Vec<LineParked>,
    pub(super) session: Option<super::overview_model::SessionKey>,
}

impl Board {
    /// Every window that lives, plain and session, in the order they
    /// opened.
    pub(super) fn lines(&self) -> Vec<Line> {
        self.seats
            .iter()
            .filter(|s| s.place.strong_count() > 0)
            .map(|s| s.line.clone())
            .collect()
    }
}

impl TerminalWindow {
    /// This window's part of its board line for the overview.
    fn overview_line(&self) -> OverviewLine {
        let tabs = self
            .model
            .tabs()
            .iter()
            .map(|t| LineTab {
                id: t.id(),
                title: self.tab_title(t.id()).unwrap_or_default(),
                panes: t
                    .tree()
                    .panes()
                    .into_iter()
                    .map(|p| (p, self.panes.get(&p).is_some_and(|st| st.exited.is_some())))
                    .collect(),
                focused: t.tree().focused(),
            })
            .collect();
        let parked = self
            .tray
            .tasks()
            .iter()
            .filter_map(|task| {
                let st = self.panes.get(&task.pane)?;
                let size = st.pane.lock().size();
                Some(LineParked {
                    pane: super::overview_model::LocalPane {
                        id: task.pane,
                        title: if task.title.is_empty() {
                            st.title.clone()
                        } else {
                            task.title.clone()
                        },
                        program: st.program.clone(),
                        cwd: st.cwd.as_ref().map(|w| w.path.clone()),
                        cols: size.cols,
                        rows: size.rows,
                        exited: st.exited.is_some(),
                    },
                    terminal: TermRef(st.pane.terminal().clone()),
                })
            })
            .collect();
        OverviewLine {
            tabs,
            active: Some(self.model.active_tab().id()),
            parked,
            session: self.overview_session(),
        }
    }

    /// A session window's daemon and session, when the window knows its
    /// daemon: another account's, a host's over SSH, a paired daemon's (the
    /// attach target the window keeps), else the local one. A tmux server
    /// in control mode has no daemon.
    pub(super) fn overview_session(&self) -> Option<super::overview_model::SessionKey> {
        use crate::session::OverviewTarget;
        let s = self.session.as_ref()?;
        let i = &s.info;
        let name = crate::notify::sanitize(&i.name, super::overview_model::TITLE_CHARS);
        if name.is_empty() || (i.tmux && !i.name.starts_with("tmux:")) {
            return None;
        }
        let paired = s
            .target
            .as_ref()
            .and_then(|t| Some((t.paired.clone()?, t.via)));
        let daemon = match (s.guest_of(), &i.alias, paired) {
            (Some(owner), _, _) => OverviewTarget::Account(owner),
            (None, Some(a), _) => OverviewTarget::Ssh(a.clone()),
            // The name the window knows; the overview lists the daemon
            // under its known name (`overview`).
            (None, None, Some((sel, via))) => OverviewTarget::Paired {
                name: crate::notify::sanitize(&i.host, super::overview_model::TITLE_CHARS),
                sel,
                via,
            },
            (None, None, None) => OverviewTarget::Local,
        };
        Some(super::overview_model::SessionKey {
            daemon,
            name,
            read_only: i.role == crate::session::Role::ReadOnly,
        })
    }

    /// The process's windows for the overview, in the order they opened,
    /// this one's line fresh: the board's lines with what the pane registry
    /// knows of their panes (title, folder, size, the running program).
    pub fn overview_windows(&mut self) -> Vec<super::overview_model::LocalWindow> {
        use crate::plugins::PaneAccess as _;
        use std::collections::HashMap;
        self.reach_sync();
        let lines = self.process.with_windows(|b| b.lines());
        let known: HashMap<crate::layout::PaneId, crate::plugins::PaneSnapshot> = self
            .process
            .plugin_panes()
            .panes()
            .into_iter()
            .map(|p| (p.pane, p))
            .collect();
        lines
            .into_iter()
            .map(|l| super::overview_model::LocalWindow {
                id: l.id,
                name: l.name,
                session: l.overview.session,
                active_tab: l.overview.active,
                tabs: l
                    .overview
                    .tabs
                    .into_iter()
                    .map(|t| super::overview_model::LocalTab {
                        id: t.id,
                        title: t.title,
                        focused: Some(t.focused),
                        panes: t
                            .panes
                            .into_iter()
                            .map(|(id, exited)| {
                                let k = known.get(&id);
                                super::overview_model::LocalPane {
                                    id,
                                    title: k.map(|k| k.title.clone()).unwrap_or_default(),
                                    program: k
                                        .and_then(|k| k.foreground.clone())
                                        .unwrap_or_default(),
                                    cwd: k.and_then(|k| k.cwd.clone()),
                                    cols: k.map_or(0, |k| k.cols),
                                    rows: k.map_or(0, |k| k.rows),
                                    exited,
                                }
                            })
                            .collect(),
                    })
                    .collect(),
                parked: l.overview.parked.into_iter().map(|p| p.pane).collect(),
            })
            .collect()
    }

    /// A preview of `pane` of `window` of this process (a pane of a tab, or
    /// a parked one), never its live terminal
    /// ([`crate::pane_access::preview_of`]).
    pub fn overview_preview(
        &self,
        window: WindowId,
        pane: crate::layout::PaneId,
    ) -> Option<crabitty_vt_core::Terminal> {
        if let Some(t) = self.process.plugin_panes().preview(pane) {
            return Some(t);
        }
        let parked = self.process.with_windows(|b| {
            b.lines()
                .into_iter()
                .find(|l| l.id == window)?
                .overview
                .parked
                .into_iter()
                .find(|p| p.pane.id == pane)
                .map(|p| p.terminal)
        })?;
        crate::pane_access::preview_of(&parked.0)
    }
}
