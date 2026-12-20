//! Moving panes and tabs: inside the window (a pane to a tab of its own,
//! into another tab, swapped with a neighbour) and to another open window
//! (a tab, or a pane that arrives there as a tab; a tab dragged onto a
//! place in another window's tab row lands at that place).
//!
//! Inside the window a move is a layout intent, applied as every intent is
//! (`apply_intent`): by the window's own layout in an ordinary window, by
//! the session daemon in a session window. Between two windows:
//!
//! - two session windows of the same session daemon: the daemon moves it
//!   (`SessionLink::move_to`, into the other window's session); it may ask
//!   first (the window's question, then the same move confirmed) or refuse
//!   (its sentence);
//! - two ordinary windows: the tab leaves this window's layout with its
//!   records and running panes ([`DetachedTab`]) and the shell hands it to
//!   the other window ([`Host::move_tab_to_window`],
//!   [`TerminalWindow::adopt_tab`]); when that fails, everything goes back;
//! - an ordinary window and a session window of this computer's session
//!   daemon: the ordinary one becomes a session first (this window, as
//!   Make This Window a Session does; the other, asked through the board
//!   as the Sessions list asks), then the move is run again from what was
//!   asked (its kind, the window, the place), never from ids, which the
//!   hand-over changes;
//! - a session window and a window of another process that shows a session
//!   of the same session daemon (each window its own process): what
//!   `SHOWN` says, asked once when the move runs on a link of the
//!   overview's kind; the move goes through the daemon as above, and that
//!   window is asked to come forward through the daemon (`RaiseView`).
//!
//! A window's only tab takes the whole window along, parked panes too, and
//! the emptied window closes. No move ends a program or changes a pane's
//! id; a move that cannot be done whole is not done and says why.

use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crabitty_session_proto::features::{MOVE_IN, SHOWN};
use crabitty_session_proto::ids::{ClientId, SessionId};
use crabitty_session_proto::intent::Intent;
use crabitty_session_proto::move_in::{MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::ClientKind;
use crabitty_session_proto::overview::TreeSession;
use crabitty_session_proto::shown::ShownSession;

use super::actions::intent_text;
use super::model::{Model, wdir, wp, wt};
use super::reach::{ANSWER_WITHIN, FocusAsk, HandoverReport, Line};
use super::services::DetachedTab;
use super::{Banner, BannerKind, PaneState, TerminalWindow};
use crate::action::{ActionArg, ActionError};
use crate::layout::{PaneId, TabId, WindowId};
use crate::palette::Palette;
use crate::session::{
    CallRefused, ConnectionState, OverviewAnswer, OverviewLink, OverviewTarget, OverviewTree, Role,
    move_in_older, pane_moves_older, process_tag,
};
use crate::session_layout::{MovedSession, SessionLayout};
use crate::{ConfirmRequest, Host, MenuItem, PromptId};

#[cfg(test)]
thread_local! {
    /// What this thread's tests give a window that becomes a session for
    /// a move, in place of a real hand-over: the hand-over's report, or
    /// why it could not start. Taken once.
    pub(super) static TEST_PROMOTE: std::cell::RefCell<
        Option<Result<Receiver<HandoverReport>, String>>,
    > = const { std::cell::RefCell::new(None) };
}

/// How long a session window waits for its session daemon to say which
/// windows of other processes show its sessions, before it lists the
/// windows of its own process alone.
const LOOK_WAIT: Duration = Duration::from_secs(3);
/// How long the link of that question is kept for a raise afterwards
/// (the list may stay open a while).
const LOOK_KEEP: Duration = Duration::from_secs(300);
/// How long a raise waits for the session daemon's answer before its link
/// goes.
const RAISE_WAIT: Duration = Duration::from_secs(5);
/// How often a move that waits for a window to become a session looks
/// whether it is one.
const CHAIN_POLL: Duration = Duration::from_millis(200);

/// The core pick list of a move (`Palette::core_pick`'s prompt).
pub(super) const MOVE_PICK: u64 = 3;

/// The pane is the only one of its tab.
pub const ONLY_PANE: &str =
    "This pane is the only one in its tab, so it is a tab of its own already.";
/// Swapping the only pane of a tab.
pub const SWAP_ALONE: &str =
    "This pane is the only one in its tab, so there is no pane to swap it with.";
/// The window has one tab.
pub const NO_OTHER_TAB: &str = "This window has no other tab to move the pane into.";
/// No other window of this process can take it, and none of another
/// process was asked about (an ordinary window, or a session daemon that
/// cannot tell). Other windows may be open: each window opened as a
/// separate program is out of this window's way unless both are sessions.
pub const NO_OTHER_WINDOW: &str = "No other window can take it. A window opened as a separate \
     program can take it only when both windows are sessions.";
/// No other window is open: every window of the program is one of this
/// process's (`instance.mode = "single"`), and it has no other.
pub const NO_WINDOW_OPEN: &str = "No other window is open.";
/// The session daemon was asked too, and no window of another process
/// shows one of its sessions.
pub const NONE_TAKES: &str = "No other window that can take it is open.";
/// A read-only attachment.
pub const READ_ONLY: &str = "This window is attached read-only, so nothing in it can move.";
/// The window's session has ended.
pub const ENDED: &str = "This window's session has ended, so nothing in it can move.";
/// The window's link is not connected now.
pub const NOT_CONNECTED: &str =
    "This window is not connected to the session daemon now. Try again in a moment.";
/// Another account's session gives nothing to another window.
pub const GUEST: &str =
    "This window shows another account's session, so nothing can move out of it to another window.";
/// A plugin's page shown as a tab.
pub const VIEW_TAB: &str = "A plugin's page stays in its window and cannot be moved.";
/// The window is becoming a session.
pub const BUSY: &str = "This window is becoming a session. Try again once it is one.";
/// The window chosen closed meanwhile.
pub const WINDOW_GONE: &str = "That window has closed.";
/// The tab chosen closed meanwhile.
pub const TAB_GONE: &str = "That tab has closed.";
/// The pane or tab went away before the move was sent.
pub const PART_GONE: &str = "The pane or tab to move has closed.";
/// A session window to a window of another session daemon.
pub const OTHER_DAEMON: &str =
    "That window shows a session of another session daemon, so it cannot take this.";
/// A session window to another window of the same session.
pub const SAME_SESSION: &str = "That window shows this same session, so this is there already.";
/// An ordinary window to a session window of another computer or
/// account: this window could become a session of this computer only.
pub const PLAIN_TO_REMOTE: &str = "That window shows a session of another computer or account, \
     and this window can become a session of this computer only, so it cannot take this.";
/// A session window of another computer or account to an ordinary
/// window: that window could become a session of this computer only.
pub const SESSION_TO_PLAIN_REMOTE: &str = "That window is not a session and can become one of \
     this computer only, while this window's session is elsewhere, so it cannot take this.";
/// An ordinary window that cannot become a session here, to a session
/// window.
pub const ME_CANNOT: &str = "This window cannot become a session here, so nothing can move \
     from it to a session window.";
/// This window becomes a session before the move.
pub const MAKING_ME: &str = "Making this window a session first\u{2026} The move follows once it \
     is one. To stop, choose Make This Window a Session again.";
/// The other window becomes a session before the move.
pub const MAKING_THEM: &str =
    "Making that window a session first\u{2026} The move follows once it is one.";
/// This window was told it is a session, and it did not become one (some
/// of its panes could not move, or the session did not show in time).
pub const ME_STAYED: &str = "This window did not become a session, so nothing moved.";
/// The other window could not become a session.
pub const THEM_FAILED: &str = "That window could not become a session, so nothing moved.";
/// The other window did not become a session in time.
pub const THEM_LATE: &str = "That window did not become a session in time, so nothing moved.";
/// A move waits for a window to become a session.
pub const CHAIN_WAITING: &str =
    "A move is waiting for a window to become a session. Try again once it is one.";
/// The shell cannot hand a tab to another window.
pub const SHELL_CANNOT: &str = "This program cannot move a tab into another window here yet, so \
     it stayed where it was.";
/// Why a target window takes nothing: becoming a session.
pub const TARGET_BUSY: &str = "That window is becoming a session. Try again once it is one.";
/// Why a target window takes nothing: a tmux session.
pub const TARGET_TMUX: &str = "That window shows a tmux session, so it cannot take anything.";
/// Why a target window takes nothing: another account's session.
pub const TARGET_GUEST: &str =
    "That window shows another account's session, so it cannot take anything.";
/// Why a target window takes nothing: read-only.
pub const TARGET_READ_ONLY: &str = "That window is attached read-only, so it cannot take anything.";
/// Why a target window takes nothing: its session ended.
pub const TARGET_ENDED: &str = "That window's session has ended, so it cannot take anything.";
/// Why a target window takes nothing: not connected.
pub const TARGET_NOT_CONNECTED: &str =
    "That window is not connected to the session daemon now. Try again in a moment.";

/// The list's heading for a pane going into another tab.
pub const PICK_TAB: &str = "Move the pane to which tab?";
/// The list's heading for a tab going to another window.
pub const PICK_WINDOW_TAB: &str = "Move the tab to which window?";
/// The list's heading for a pane going to another window.
pub const PICK_WINDOW_PANE: &str = "Move the pane to which window?";

/// What this window says when it could not become a session for a move.
#[must_use]
pub fn me_failed(why: &str) -> String {
    format!(
        "This window could not become a session, so nothing moved. {}",
        sentence(why)
    )
}

/// What the source window says once something moved to `name`.
#[must_use]
pub fn moved_to(name: &str) -> String {
    format!("Moved to '{name}'.")
}

/// The question before a move the session daemon asks about (its own
/// sentence).
#[must_use]
pub fn move_question(text: &str) -> ConfirmRequest {
    ConfirmRequest {
        title: "Move it?".into(),
        detail: super::strip_controls(text),
        accept: "Move".into(),
        destructive: false,
    }
}

/// Longest tab or window name a menu item shows, in characters.
const LABEL_CHARS: usize = 40;

/// The moving actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MoveKind {
    /// `pane_to_tab`.
    PaneToTab,
    /// `move_pane_to_tab`.
    PaneToOtherTab,
    /// `swap_pane:DIR`.
    Swap,
    /// `move_pane_to_window`.
    PaneToWindow,
    /// `move_tab_to_window`.
    TabToWindow,
}

impl MoveKind {
    /// The kind of the action `id` (without its argument).
    pub(super) fn of(id: &str) -> Option<Self> {
        Some(match id {
            "pane_to_tab" => Self::PaneToTab,
            "move_pane_to_tab" => Self::PaneToOtherTab,
            "swap_pane" => Self::Swap,
            "move_pane_to_window" => Self::PaneToWindow,
            "move_tab_to_window" => Self::TabToWindow,
            _ => return None,
        })
    }

    fn to_window(self) -> bool {
        matches!(self, Self::PaneToWindow | Self::TabToWindow)
    }
}

/// What leaves for another window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Out {
    /// Everything: the window's only tab and its parked panes.
    Whole,
    /// One tab.
    Tab(TabId),
    /// One pane that arrives as a tab of its own.
    Pane(PaneId),
}

/// Whether a window can take a tab or a pane now, as it says on its
/// process's board (`reach`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Take {
    /// The session daemon's id of the session it shows, once known.
    pub(super) session: Option<SessionId>,
    /// Why it takes nothing now; `None` when it can.
    pub(super) refusal: Option<&'static str>,
}

/// Where another window is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum To {
    /// A window of this process.
    Window(WindowId),
    /// A window of another process that shows a session of this window's
    /// session daemon: that daemon's view of it, to bring it forward.
    Elsewhere(ClientId),
}

/// Which window becomes a session before a move between an ordinary
/// window and a session window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum First {
    /// This window (ordinary; the other is a session window).
    Me,
    /// The other window (ordinary; this one is a session window).
    Them,
}

/// Another window as the list of a move shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Choice {
    pub(super) to: To,
    pub(super) name: String,
    pub(super) tabs: u32,
    /// Why it cannot take it; `None` when it can.
    pub(super) refusal: Option<String>,
    /// The daemon's id of its session (a session window).
    into: Option<SessionId>,
    /// One of the two windows becomes a session first.
    pub(super) first: Option<First>,
}

/// A move between two session windows, sent or to send again.
#[derive(Clone, Debug)]
struct Sent {
    to: To,
    name: String,
    into: SessionId,
    what: MoveWhat,
}

/// The question to the session daemon about the windows of other
/// processes, asked when a move to another window runs.
struct Look {
    kind: MoveKind,
    link: Box<dyn OverviewLink>,
    until: Instant,
}

/// The link a raise of a window of another process goes through, kept
/// from the question until `until`.
struct Raiser {
    link: Box<dyn OverviewLink>,
    until: Instant,
    /// A raise was asked: the link goes with its answer.
    raising: bool,
}

/// A move that waits for a window to become a session. Only what was
/// asked is kept: the hand-over changes the ids of this window's tabs and
/// panes, and the move is run again from the start once it is done.
#[derive(Debug)]
struct Chain {
    kind: MoveKind,
    target: WindowId,
    at: Option<usize>,
    step: Step,
    /// When it gives up; `None` while this window's hand-over runs (it
    /// always reports).
    until: Option<Instant>,
}

#[derive(Debug)]
enum Step {
    /// This window is becoming a session: its hand-over's report.
    Me(Receiver<HandoverReport>),
    /// This window is a session now: its layout and link are awaited.
    MeBound,
    /// The other window was asked; `busy` once it was seen becoming one.
    Them { busy: bool },
}

/// The list a move opened.
#[derive(Clone, Debug)]
enum Pick {
    /// The other tabs, for `pane`.
    Tabs { pane: PaneId, tabs: Vec<TabId> },
    /// The other windows.
    Windows {
        kind: MoveKind,
        choices: Vec<Choice>,
    },
}

/// What the window keeps of its moves.
#[derive(Default)]
pub(super) struct MoveState {
    pick: Option<Pick>,
    calls: Vec<(u32, Sent)>,
    asks: Vec<(PromptId, Sent)>,
    look: Option<Look>,
    raiser: Option<Raiser>,
    chain: Option<Chain>,
}

/// `why` as a sentence: a capital first letter and a full stop.
fn sentence(why: &str) -> String {
    let mut s = super::strip_controls(why.trim());
    if let Some(first) = s.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    if !s.ends_with('.') {
        s.push('.');
    }
    s
}

/// `text` cut to [`LABEL_CHARS`] characters, without control characters.
fn label_name(text: &str) -> String {
    crate::notify::sanitize(text, LABEL_CHARS * 4)
        .chars()
        .take(LABEL_CHARS)
        .collect()
}

impl TerminalWindow {
    // ------------------------------------------------------------ gates

    /// Why the moving action `kind` cannot run now, in one sentence;
    /// `None` when it can. The same sentence greys its menu item and
    /// refuses its key.
    pub(super) fn move_refusal(&self, kind: MoveKind) -> Option<String> {
        if self.views.active().is_some() {
            return Some(VIEW_TAB.into());
        }
        if self.handover_busy() || self.reach_handing_over() {
            return Some(BUSY.into());
        }
        if let Some(s) = self.session.as_ref() {
            if s.info.tmux {
                return Some(super::overview::BRING_TMUX.into());
            }
            if s.info.role == Role::ReadOnly {
                return Some(READ_ONLY.into());
            }
            if s.end.is_some() {
                return Some(ENDED.into());
            }
            if !matches!(s.info.state, ConnectionState::Connected { .. }) {
                return Some(NOT_CONNECTED.into());
            }
            if kind.to_window() {
                if s.link.guest_of().is_some() {
                    return Some(GUEST.into());
                }
                let features = s.link.features();
                if features != 0 && features & MOVE_IN == 0 {
                    return Some(move_in_older());
                }
            }
            let panes = match kind {
                MoveKind::TabToWindow => false,
                MoveKind::PaneToWindow => matches!(self.out_of(kind), Out::Pane(_)),
                _ => true,
            };
            if panes && !s.link.pane_moves() {
                return Some(pane_moves_older());
            }
        }
        if kind.to_window() && self.moves.chain.is_some() {
            return Some(CHAIN_WAITING.into());
        }
        let single = self.model.active_tab().tree().is_single();
        match kind {
            MoveKind::PaneToTab if single => Some(ONLY_PANE.into()),
            MoveKind::Swap if single => Some(SWAP_ALONE.into()),
            MoveKind::PaneToOtherTab if self.model.len() < 2 => Some(NO_OTHER_TAB.into()),
            _ => None,
        }
    }

    /// [`move_refusal`](Self::move_refusal), and for a move to another
    /// window: no other window, or the only other one cannot take it. A
    /// session window that asks its session daemon about the windows of
    /// other processes when the move runs is not greyed for its own
    /// process's windows.
    pub(super) fn menu_move_refusal(&self, kind: MoveKind) -> Option<String> {
        if let Some(why) = self.move_refusal(kind) {
            return Some(why);
        }
        if kind.to_window() {
            let choices = self.window_choices();
            if self.wants_look(&choices) {
                return None;
            }
            match choices.as_slice() {
                [] => return Some(self.none_open().into()),
                [one] => return one.refusal.clone(),
                _ => {}
            }
        }
        None
    }

    /// Why the moving action `id` (`pane_to_tab`, `move_pane_to_tab`,
    /// `move_pane_to_window`, `move_tab_to_window`, `swap_pane`) cannot run
    /// in this window now, in the sentence its greyed menu item carries;
    /// `None` when it can, and for every other action. For a shell's own
    /// menus (the macOS menu bar).
    #[must_use]
    pub fn action_refusal(&self, id: &str) -> Option<String> {
        MoveKind::of(id).and_then(|k| self.menu_move_refusal(k))
    }

    /// What a move of `kind` to another window takes along.
    fn out_of(&self, kind: MoveKind) -> Out {
        let only = self.model.len() == 1;
        let single = self.model.active_tab().tree().is_single();
        match kind {
            MoveKind::PaneToWindow if !single => Out::Pane(self.focused_pane()),
            _ if only => Out::Whole,
            _ => Out::Tab(self.active_tab()),
        }
    }

    /// Whether this window can take a tab or a pane from another window
    /// now, for its line on the board.
    pub(super) fn take_facts(&self) -> Take {
        let busy = self.handover_busy() || self.reach_handing_over();
        let Some(s) = self.session.as_ref() else {
            return Take {
                session: None,
                refusal: busy.then_some(TARGET_BUSY),
            };
        };
        let refusal = if s.info.tmux {
            Some(TARGET_TMUX)
        } else if s.link.guest_of().is_some() {
            Some(TARGET_GUEST)
        } else if s.info.role == Role::ReadOnly {
            Some(TARGET_READ_ONLY)
        } else if s.end.is_some() {
            Some(TARGET_ENDED)
        } else if !matches!(s.info.state, ConnectionState::Connected { .. }) {
            Some(TARGET_NOT_CONNECTED)
        } else {
            None
        };
        Take {
            session: s.link.daemon_session(),
            refusal,
        }
    }

    /// The other windows of this process, each with why it cannot take a
    /// tab or a pane of this window, or which of the two becomes a session
    /// first.
    pub(super) fn window_choices(&self) -> Vec<Choice> {
        let me = self.id;
        let mine = self.overview_session();
        let lines = self.process.with_windows(|b| b.lines());
        lines
            .into_iter()
            .filter(|l| l.id != me)
            .map(|l| {
                let (refusal, first) = self.take_refusal(&l, mine.as_ref());
                Choice {
                    to: To::Window(l.id),
                    name: label_name(&l.name),
                    tabs: l.tabs,
                    refusal,
                    into: l.take.session,
                    first,
                }
            })
            .collect()
    }

    /// Why the window of `line` cannot take a tab or a pane of this one;
    /// else which of the two becomes a session first, if one must.
    fn take_refusal(
        &self,
        line: &Line,
        mine: Option<&super::overview_model::SessionKey>,
    ) -> (Option<String>, Option<First>) {
        if let Some(why) = line.take.refusal {
            return (Some(why.into()), None);
        }
        let local = |k: Option<&super::overview_model::SessionKey>| {
            k.is_some_and(|k| k.daemon == OverviewTarget::Local)
        };
        match (self.session.is_some(), line.session) {
            (false, false) => (None, None),
            // This window becomes a session of this computer's session
            // daemon, as Make This Window a Session makes it.
            (false, true) if !local(line.overview.session.as_ref()) => {
                (Some(PLAIN_TO_REMOTE.into()), None)
            }
            (false, true) if !self.can_become_session() => (Some(ME_CANNOT.into()), None),
            (false, true) => (None, Some(First::Me)),
            // That window becomes a session of this computer's daemon: only
            // a session of that daemon can move into it.
            (true, false) if !local(mine) => (Some(SESSION_TO_PLAIN_REMOTE.into()), None),
            (true, false) => (None, Some(First::Them)),
            (true, true) => match (mine, line.overview.session.as_ref()) {
                (Some(a), Some(b)) if a.daemon == b.daemon => {
                    if a.name == b.name {
                        (Some(SAME_SESSION.into()), None)
                    } else if line.take.session.is_none() {
                        (Some(TARGET_NOT_CONNECTED.into()), None)
                    } else {
                        (None, None)
                    }
                }
                _ => (Some(OTHER_DAEMON.into()), None),
            },
        }
    }

    /// Whether this ordinary window can become a session here (a way to
    /// the session daemon is installed).
    fn can_become_session(&self) -> bool {
        #[cfg(test)]
        if TEST_PROMOTE.with(|t| t.borrow().is_some()) {
            return true;
        }
        self.handover_possible()
    }

    /// Whether every window of the program is one of this process's
    /// (`instance.mode = "single"`, the default): no window of another
    /// process could take a move.
    fn one_process(&self) -> bool {
        self.config.instance.mode == crabitty_config::model::InstanceMode::Single
    }

    /// The sentence when this process has no other window: that none is
    /// open, or, where each window is its own process, the one that claims
    /// nothing about the others.
    fn none_open(&self) -> &'static str {
        if self.one_process() {
            NO_WINDOW_OPEN
        } else {
            NO_OTHER_WINDOW
        }
    }

    /// Whether a move to another window asks the session daemon about the
    /// windows of other processes first: a session window whose daemon
    /// says who shows its sessions (`SHOWN`), unless exactly one window of
    /// this process can take it (the menu then names it and the move goes
    /// at once).
    fn wants_look(&self, choices: &[Choice]) -> bool {
        // One process owns every window: there is nothing to ask about,
        // and a window alone greys the move at once.
        if self.one_process() {
            return false;
        }
        if matches!(choices, [one] if one.refusal.is_none()) {
            return false;
        }
        let Some(s) = self.session.as_ref() else {
            return false;
        };
        s.link.features() & SHOWN != 0
            && s.link.guest_of().is_none()
            && self.overview_session().is_some()
            && super::overview::connector().is_some()
    }

    /// The other tabs of this window: id and title.
    fn other_tabs(&self) -> Vec<(TabId, String)> {
        let active = self.active_tab();
        self.model
            .tabs()
            .iter()
            .map(|t| t.id())
            .filter(|t| *t != active)
            .map(|t| (t, label_name(&self.tab_title(t).unwrap_or_default())))
            .collect()
    }

    // ------------------------------------------------------------ menus

    /// The pane menu's moves: to a new tab, into another tab, to another
    /// window; each greyed when it cannot be done, and named when there is
    /// one other tab or window.
    pub(super) fn pane_move_items(&self) -> Vec<MenuItem> {
        let to_tab = self.keyed(
            "Move Pane to New Tab",
            "pane_to_tab",
            self.move_refusal(MoveKind::PaneToTab).is_none(),
        );
        let ok = self.move_refusal(MoveKind::PaneToOtherTab).is_none();
        let others = self.other_tabs();
        let label = match (ok, others.as_slice()) {
            (true, [(_, title)]) => format!("Move Pane to Tab '{title}'"),
            _ => "Move Pane to Tab\u{2026}".to_owned(),
        };
        let into = self.keyed(&label, "move_pane_to_tab", ok);
        vec![to_tab, into, self.window_item(MoveKind::PaneToWindow)]
    }

    /// The item that moves the pane or the tab to another window: named
    /// after the only other window that can take it.
    pub(super) fn window_item(&self, kind: MoveKind) -> MenuItem {
        let refusal = self.menu_move_refusal(kind);
        let choices = self.window_choices();
        let named = match choices.as_slice() {
            [one] if refusal.is_none() && one.refusal.is_none() => Some(one.name.clone()),
            _ => None,
        };
        let (label, id) = match (kind, named) {
            (MoveKind::TabToWindow, Some(n)) => {
                (format!("Move Tab to '{n}'"), "move_tab_to_window")
            }
            (MoveKind::TabToWindow, None) => (
                "Move Tab to Window\u{2026}".to_owned(),
                "move_tab_to_window",
            ),
            (_, Some(n)) => (format!("Move Pane to '{n}'"), "move_pane_to_window"),
            (_, None) => (
                "Move Pane to Window\u{2026}".to_owned(),
                "move_pane_to_window",
            ),
        };
        self.keyed(&label, id, refusal.is_none())
    }

    /// The tooltips of a menu's items: why a greyed move cannot be done
    /// (`Host::show_menu_tipped`).
    pub(super) fn move_tips(&self, items: &[MenuItem]) -> Vec<Option<String>> {
        items
            .iter()
            .map(|i| match i {
                MenuItem::Action {
                    action,
                    enabled: false,
                    ..
                } => MoveKind::of(action.id()).and_then(|k| self.menu_move_refusal(k)),
                _ => None,
            })
            .collect()
    }

    // ---------------------------------------------------------- actions

    /// Runs a moving action: `None` for any other action. A move that
    /// cannot be done says why (the same sentence as its greyed menu
    /// item) and is taken as run, so its key does not reach the program.
    pub(super) fn move_perform(
        &mut self,
        host: &mut dyn Host,
        id: &str,
        arg: &ActionArg,
    ) -> Option<Result<(), ActionError>> {
        let kind = MoveKind::of(id)?;
        if let Some(why) = self.move_refusal(kind) {
            self.move_says(host, why);
            return Some(Ok(()));
        }
        let now = Instant::now();
        match kind {
            MoveKind::PaneToTab => {
                let pane = wp(self.focused_pane());
                self.move_intent(host, &Intent::PaneToTab { pane }, now);
            }
            MoveKind::Swap => {
                let ActionArg::Direction(d) = arg else {
                    return Some(Err(ActionError::BadArgument(
                        "swap_pane: expected left, right, up or down".into(),
                    )));
                };
                let pane = wp(self.focused_pane());
                self.move_intent(
                    host,
                    &Intent::SwapPane {
                        pane,
                        dir: wdir(*d),
                    },
                    now,
                );
            }
            MoveKind::PaneToOtherTab => {
                let pane = self.focused_pane();
                let others = self.other_tabs();
                if let [(tab, _)] = others.as_slice() {
                    self.join_into(host, pane, *tab);
                } else {
                    let rows = others
                        .iter()
                        .map(|(t, title)| {
                            let n = self.model.index_of(*t).map_or(0, |i| i + 1);
                            (format!("{n}. {title}"), String::new())
                        })
                        .collect::<Vec<_>>();
                    let tabs = others.into_iter().map(|(t, _)| t).collect();
                    self.open_move_pick(host, PICK_TAB, &rows, Pick::Tabs { pane, tabs });
                }
            }
            MoveKind::PaneToWindow | MoveKind::TabToWindow => {
                let choices = self.window_choices();
                if !(self.wants_look(&choices) && self.look_elsewhere(host, kind)) {
                    self.offer_windows(host, kind, choices, false);
                }
            }
        }
        Some(Ok(()))
    }

    /// The windows a move of `kind` can go to: none (why), one (it goes
    /// there at once, or why not), or the list. `asked`: the session
    /// daemon was asked about the windows of other processes too.
    fn offer_windows(
        &mut self,
        host: &mut dyn Host,
        kind: MoveKind,
        mut choices: Vec<Choice>,
        asked: bool,
    ) {
        if choices.is_empty() {
            let why = if asked {
                NONE_TAKES
            } else {
                self.none_open()
            };
            self.move_says(host, why.into());
        } else if choices.len() == 1 {
            let one = choices.remove(0);
            match one.refusal.clone() {
                Some(why) => self.move_says(host, why),
                None => self.move_to_window(host, kind, one, None),
            }
        } else {
            let rows = choices
                .iter()
                .map(|c| (choice_row(c), String::new()))
                .collect::<Vec<_>>();
            let header = if kind == MoveKind::TabToWindow {
                PICK_WINDOW_TAB
            } else {
                PICK_WINDOW_PANE
            };
            self.open_move_pick(host, header, &rows, Pick::Windows { kind, choices });
        }
    }

    /// Says why a move did not happen: the window's warning line.
    fn move_says(&mut self, host: &mut dyn Host, text: String) {
        self.show_banner(text, BannerKind::Warning);
        host.request_redraw();
    }

    /// What a move came to: a toast (a warning line where toasts are off).
    fn move_toast(&mut self, host: &mut dyn Host, text: String) {
        if self.config.window.toasts {
            self.show_toast(host, text, Instant::now());
        } else {
            self.show_banner(text, BannerKind::Warning);
            host.request_redraw();
        }
    }

    /// Applies a move inside the window: in an ordinary window its layout
    /// changes now, in a session window the daemon's layout follows.
    fn move_intent(&mut self, host: &mut dyn Host, i: &Intent, now: Instant) {
        let before = self.focused_pane();
        let old_tab = self.active_tab();
        match self.apply_intent(i, now) {
            Ok(_) if self.is_session() => host.request_redraw(),
            Ok(_) => {
                if self.active_tab() != old_tab {
                    self.tab_shown(host, before, old_tab, now);
                } else {
                    let after = self.focused_pane();
                    if after == before {
                        self.chrome_update(host);
                    } else {
                        self.focus_changed(host, before, after);
                    }
                }
            }
            Err(e) => self.move_says(host, sentence(&intent_text(&e))),
        }
    }

    /// `move_pane_to_tab` for the tab chosen: `pane` joins `tab`, beside
    /// its focused pane.
    fn join_into(&mut self, host: &mut dyn Host, pane: PaneId, tab: TabId) {
        if self.model.tab(tab).is_none() {
            self.move_says(host, TAB_GONE.into());
            return;
        }
        if self.model.index_of_pane(pane).is_none() {
            self.move_says(host, PART_GONE.into());
            return;
        }
        let join = Intent::JoinPane {
            pane: wp(pane),
            tab: wt(tab),
            beside: None,
            axis: None,
        };
        self.move_intent(host, &join, Instant::now());
    }

    /// Opens the core pick list of a move.
    fn open_move_pick(
        &mut self,
        host: &mut dyn Host,
        header: &str,
        rows: &[(String, String)],
        pick: Pick,
    ) {
        self.close_palette(host, false);
        self.moves.pick = Some(pick);
        self.palette = Some(super::PaletteState {
            palette: Palette::core_pick(header, MOVE_PICK, rows),
            previewing: false,
        });
        self.preedit = None;
        host.request_redraw();
    }

    /// A row of a move's list was chosen (its index as `id`).
    pub(super) fn move_picked(&mut self, host: &mut dyn Host, id: &str) {
        let Some(pick) = self.moves.pick.take() else {
            return;
        };
        let Some(i) = id.parse::<usize>().ok() else {
            return;
        };
        match pick {
            Pick::Tabs { pane, tabs } => {
                let Some(tab) = tabs.get(i).copied() else {
                    return;
                };
                match self.move_refusal(MoveKind::PaneToOtherTab) {
                    Some(why) => self.move_says(host, why),
                    None => self.join_into(host, pane, tab),
                }
            }
            Pick::Windows { kind, choices } => {
                let Some(chosen) = choices.get(i).cloned() else {
                    return;
                };
                if let Some(why) = chosen.refusal {
                    self.move_says(host, why);
                    return;
                }
                match chosen.to {
                    // The session daemon checks a window of another
                    // process when the move arrives.
                    To::Elsewhere(_) => match self.move_refusal(kind) {
                        Some(why) => self.move_says(host, why),
                        None => self.move_to_window(host, kind, chosen, None),
                    },
                    To::Window(id) => self.move_to_target(host, kind, id, None, false),
                }
            }
        }
    }

    /// Moves what `kind` moves to the window `target` of this process, as
    /// the board says it is now (`at`: the place among its tabs). `again`:
    /// the move runs again after a window became a session, and must not
    /// ask for that once more.
    fn move_to_target(
        &mut self,
        host: &mut dyn Host,
        kind: MoveKind,
        target: WindowId,
        at: Option<usize>,
        again: bool,
    ) {
        if let Some(why) = self.move_refusal(kind) {
            self.move_says(host, why);
            return;
        }
        match self
            .window_choices()
            .into_iter()
            .find(|c| c.to == To::Window(target))
        {
            None => self.move_says(host, WINDOW_GONE.into()),
            Some(Choice {
                refusal: Some(why), ..
            }) => self.move_says(host, why),
            Some(Choice { first: Some(f), .. }) if again => {
                let why = match f {
                    First::Me => ME_STAYED,
                    First::Them => THEM_FAILED,
                };
                self.move_says(host, why.into());
            }
            Some(c) => self.move_to_window(host, kind, c, at),
        }
    }

    // ------------------------------------------------- to another window

    /// Moves the pane or the tab (`kind`) to the window `to`, at `at`
    /// among its tabs (`None`: after the last). When one of the two windows
    /// must become a session first, that starts, and the move runs again
    /// once it is one.
    fn move_to_window(
        &mut self,
        host: &mut dyn Host,
        kind: MoveKind,
        to: Choice,
        at: Option<usize>,
    ) {
        if matches!(to.to, To::Window(_)) {
            self.drop_idle_raiser();
        }
        match (to.first, to.to) {
            (Some(First::Me), To::Window(target)) => self.chain_me(host, kind, target, at),
            (Some(First::Them), To::Window(target)) => self.chain_them(host, kind, target, at),
            (Some(_), To::Elsewhere(_)) => self.move_says(host, WINDOW_GONE.into()),
            (None, _) => {
                let out = self.out_of(kind);
                if self.session.is_some() {
                    self.move_session(host, out, to, at);
                } else {
                    self.move_plain(host, out, &to, at);
                }
            }
        }
    }

    /// Between two session windows of one daemon: the daemon moves it
    /// into the other window's session, which selects it; a tab with a
    /// place lands there (`TabAt`, a daemon with pane moves; another
    /// daemon puts it after the last tab).
    fn move_session(&mut self, host: &mut dyn Host, out: Out, to: Choice, at: Option<usize>) {
        let Some(into) = to.into else {
            self.move_says(host, TARGET_NOT_CONNECTED.into());
            return;
        };
        let Some(s) = self.session.as_ref() else {
            return;
        };
        let Some(me) = s.link.daemon_session() else {
            self.move_says(host, NOT_CONNECTED.into());
            return;
        };
        let placed = s.link.pane_moves();
        let tab_what = |tab| match at {
            Some(i) if placed => MoveWhat::TabAt {
                session: me,
                tab,
                index: u16::try_from(i).unwrap_or(u16::MAX),
            },
            _ => MoveWhat::Tab { session: me, tab },
        };
        // A window's only tab goes as a tab: the daemon takes the parked
        // panes along (and asks first) when there are any, and the session
        // ends once it is empty. Asking for the whole session would make
        // the daemon ask every time.
        let what = match out {
            Out::Whole => s.link.daemon_tab(self.active_tab()).map(tab_what),
            Out::Tab(t) => s.link.daemon_tab(t).map(tab_what),
            Out::Pane(p) => s
                .link
                .daemon_pane(p)
                .map(|pane| MoveWhat::PaneAsTab { session: me, pane }),
        };
        let Some(what) = what else {
            self.move_says(host, PART_GONE.into());
            return;
        };
        let sent = Sent {
            to: to.to,
            name: to.name,
            into,
            what,
        };
        self.send_window_move(host, sent, false);
    }

    /// Sends a move between two session windows (again, `confirmed`,
    /// after the daemon's question).
    fn send_window_move(&mut self, host: &mut dyn Host, sent: Sent, confirmed: bool) {
        let Some(s) = self.session.as_ref() else {
            return;
        };
        let pane = matches!(
            sent.what,
            MoveWhat::PaneAsTab { .. } | MoveWhat::TabAt { .. }
        );
        // Never sent to a daemon that cannot.
        if pane && !s.link.pane_moves() {
            self.move_says(host, pane_moves_older());
            return;
        }
        match s.link.move_to(sent.into, sent.what, true, confirmed) {
            Ok(call) => self.moves.calls.push((call, sent)),
            Err(CallRefused::Unsupported) if pane => self.move_says(host, pane_moves_older()),
            Err(CallRefused::Unsupported) => self.move_says(host, move_in_older()),
            Err(CallRefused::NotConnected) => self.move_says(host, NOT_CONNECTED.into()),
        }
    }

    /// Whether the daemon's answer `call` is a move this window sent to
    /// another window.
    pub(super) fn window_move_awaited(&self, call: u32) -> bool {
        self.moves.calls.iter().any(|(c, _)| *c == call)
    }

    /// The daemon's answer to a move to another window: done (that window
    /// comes to the front, this one says where it went), a question (asked,
    /// then sent again confirmed) or a refusal (its sentence).
    pub(super) fn window_move_answered(
        &mut self,
        host: &mut dyn Host,
        call: u32,
        outcome: MoveOutcome,
    ) {
        let Some(at) = self.moves.calls.iter().position(|(c, _)| *c == call) else {
            return;
        };
        let (_, sent) = self.moves.calls.remove(at);
        match outcome {
            MoveOutcome::Done { .. } => {
                match sent.to {
                    To::Window(target) => self.raise_window(host, target),
                    To::Elsewhere(client) => self.raise_elsewhere(host, sent.into, client),
                }
                self.move_toast(host, moved_to(&sent.name));
            }
            MoveOutcome::NeedsConfirm(text) => {
                let pid = PromptId(self.next_token);
                self.next_token += 1;
                if host.confirm(pid, &move_question(&text)) {
                    self.moves.asks.push((pid, sent));
                }
            }
            MoveOutcome::Refused { text, .. } => {
                self.move_toast(host, super::strip_controls(&text));
            }
        }
        host.request_redraw();
    }

    /// The person answered a move's question; `false` for a question that
    /// is not a move's.
    pub(super) fn move_prompt_answered(
        &mut self,
        host: &mut dyn Host,
        id: PromptId,
        yes: bool,
    ) -> bool {
        let Some(at) = self.moves.asks.iter().position(|(p, _)| *p == id) else {
            return false;
        };
        let (_, sent) = self.moves.asks.remove(at);
        if yes {
            self.send_window_move(host, sent, true);
        }
        true
    }

    /// A tab dragged onto the window `target` (`tab_drag_ended`): the
    /// active tab moves there as `move_tab_to_window` moves it, with the
    /// same checks, sentences, questions and answers, and lands at `index`
    /// among that window's tabs (`None`: after the last). A window that
    /// is not in this process's list, or cannot take it, gets the
    /// sentence and nothing moves.
    pub(super) fn drop_tab_on_window(
        &mut self,
        host: &mut dyn Host,
        target: WindowId,
        index: Option<usize>,
    ) {
        if target == self.id {
            // Dropped where it came from: the strip reorders, nothing
            // moves to another window.
            return;
        }
        self.move_to_target(host, MoveKind::TabToWindow, target, index, false);
    }

    /// Asks the window `target` of this process to come to the front.
    fn raise_window(&mut self, host: &mut dyn Host, target: WindowId) {
        let token = host.grant_activation();
        self.process
            .with_windows(|b| b.ask_focus(target, FocusAsk::Session(None), token));
    }

    /// Asks the session daemon to bring the window of another process that
    /// shows `session` (its view `client`) to the front, with this
    /// window's right to take the focus where the desktop hands one out.
    fn raise_elsewhere(&mut self, host: &mut dyn Host, session: SessionId, client: ClientId) {
        let token = host.grant_activation();
        let now = Instant::now();
        let Some(r) = self.moves.raiser.as_mut() else {
            return;
        };
        if r.link.raise_view(session, client, token, None).is_ok() {
            r.raising = true;
            r.until = now + RAISE_WAIT;
            host.schedule_wake(r.until);
        } else {
            self.moves.raiser = None;
        }
    }

    /// The link kept for a raise goes when no raise waits on it.
    fn drop_idle_raiser(&mut self) {
        if self.moves.raiser.as_ref().is_some_and(|r| !r.raising) {
            self.moves.raiser = None;
        }
    }

    /// Between two ordinary windows of this process: the tab leaves with
    /// its running panes and the shell hands it to the other window, which
    /// puts it at `at` among its tabs; when that fails, everything is back
    /// where it was.
    fn move_plain(&mut self, host: &mut dyn Host, out: Out, to: &Choice, at: Option<usize>) {
        let To::Window(target) = to.to else {
            self.move_says(host, WINDOW_GONE.into());
            return;
        };
        let now = Instant::now();
        let waker = self.pane().waker().clone();
        let title = match out {
            Out::Whole => self.tab_title(self.active_tab()),
            Out::Tab(t) => self.tab_title(t),
            Out::Pane(p) => self.pane_title(p).map(str::to_owned),
        }
        .unwrap_or_default();
        let saved = self.model.clone();
        let taken: Result<MovedSession, String> = match out {
            Out::Whole => Ok(self.model.take_all()),
            Out::Tab(t) => self
                .model
                .take_tab(t, now)
                .map(|m| SessionLayout::from_moved_tab(m).take_all())
                .map_err(|e| intent_text(&e)),
            Out::Pane(p) => self
                .model
                .take_pane(p, now)
                .map(|m| SessionLayout::from_moved_pane(m, TabId::next()).take_all())
                .map_err(|e| intent_text(&e)),
        };
        let moved = match taken {
            Ok(m) if !m.is_empty() => m,
            Ok(_) => {
                self.model.restore(saved);
                self.move_says(host, PART_GONE.into());
                return;
            }
            Err(why) => {
                self.model.restore(saved);
                self.move_says(host, sentence(&why));
                return;
            }
        };
        let panes: Vec<(PaneId, PaneState)> = moved
            .panes()
            .into_iter()
            .filter_map(|p| self.panes.remove(&p).map(|st| (p, st)))
            .collect();
        let detached = match DetachedTab::moving(moved, panes, title, self.file_config.clone()) {
            Ok(d) => d.at(at),
            Err(panes) => {
                self.put_back(host, panes, saved, now);
                self.move_says(host, PART_GONE.into());
                return;
            }
        };
        self.mouse.selecting = None;
        self.link = super::LinkState::default();
        match host.move_tab_to_window(target, detached) {
            Ok(()) => {
                self.raise_window(host, target);
                if out == Out::Whole {
                    // Nothing of this window is left: a blank pane holds its
                    // place until the shell closes it.
                    let pane = PaneId::next();
                    let blank = super::session::placeholder_pane(&self.config, "", waker);
                    self.model = Model::new(pane, TabId::next());
                    self.panes.insert(pane, PaneState::new(blank));
                    self.sync_tray(now);
                    self.record_closed();
                    host.close(None);
                    return;
                }
                let t = self.active_tab();
                self.model.set_hidden(t, None);
                let p = self.focused_pane();
                if self.focused {
                    self.send_focus(p, true);
                }
                self.sync_tray(now);
                self.record_sync();
                self.reach_sync();
                self.chrome_update(host);
                self.move_toast(host, moved_to(&to.name));
            }
            Err(back) => {
                self.put_back(host, back.into_panes(), saved, now);
                self.move_says(host, SHELL_CANNOT.into());
            }
        }
    }

    /// A move to another window that did not happen: the panes and the
    /// layout as they were.
    fn put_back(
        &mut self,
        host: &mut dyn Host,
        panes: Vec<(PaneId, PaneState)>,
        saved: Model,
        now: Instant,
    ) {
        for (p, st) in panes {
            self.panes.insert(p, st);
        }
        self.model.restore(saved);
        self.sync_tray(now);
        self.chrome_update(host);
    }

    /// Takes a tab that another ordinary window of this process gave up
    /// (`move_tab_to_window`, `move_pane_to_window`, a tab dropped here):
    /// it comes after the tabs, or at the place it carries, selected, its
    /// panes running on with this window's waker; its parked panes join
    /// the tray. `Err` gives it back untouched: this window is a session
    /// or becoming one, or its layout cannot take it (the limits of tabs,
    /// panes and parked panes).
    pub fn adopt_tab(&mut self, host: &mut dyn Host, tab: DetachedTab) -> Result<(), DetachedTab> {
        if self.session.is_some() || self.handover_busy() || self.reach_handing_over() {
            return Err(tab);
        }
        let now = Instant::now();
        let waker = self.pane().waker().clone();
        let before = self.focused_pane();
        let old_tab = self.active_tab();
        let saved = self.model.clone();
        if self
            .model
            .put_session(tab.moved_session(), true, now)
            .is_err()
        {
            self.model.restore(saved);
            return Err(tab);
        }
        if let Some(index) = tab.place() {
            // In, then to its place (clamped); it stays selected.
            let to_place = Intent::MoveTab {
                tab: wt(tab.id()),
                index: u16::try_from(index).unwrap_or(u16::MAX),
            };
            let _ = self.model.apply(&to_place, &self.panes, now);
        }
        for (id, mut st) in tab.into_panes() {
            st.pane.set_waker(waker.clone());
            st.last_drawn = None;
            self.panes.insert(id, st);
        }
        self.tab_shown(host, before, old_tab, now);
        self.sync_tray(now);
        self.record_sync();
        self.reach_sync();
        Ok(())
    }

    // ------------------------------------- windows of other processes

    /// Asks the session daemon which windows of other processes show its
    /// sessions; the move goes on with the answer (`moves_wake`). `false`
    /// when it cannot be asked (no link of the overview's kind): the move
    /// goes on with this process's windows alone.
    fn look_elsewhere(&mut self, host: &mut dyn Host, kind: MoveKind) -> bool {
        let Some(key) = self.overview_session() else {
            return false;
        };
        let Some(connector) = super::overview::connector() else {
            return false;
        };
        let waker = self.pane().waker().clone();
        let Ok(mut link) = connector.overview(key.daemon, waker) else {
            return false;
        };
        link.ask_tree(false);
        let until = Instant::now() + LOOK_WAIT;
        self.moves.raiser = None;
        self.moves.look = Some(Look { kind, link, until });
        host.schedule_wake(until);
        true
    }

    /// The sessions of this window's daemon that a window of another
    /// process shows, as rows of a move's list: each session once, with
    /// the view to bring forward (one that said it can be, where there is
    /// one). Left out: this window's own session, sessions a window of
    /// this process shows (they have their rows), saved sessions, and
    /// views that are not windows, not connected or of this process.
    fn elsewhere_rows(&self, sessions: &[TreeSession], shown: &[ShownSession]) -> Vec<Choice> {
        let Some(s) = self.session.as_ref() else {
            return Vec::new();
        };
        let me = s.link.daemon_session();
        let Some(mine) = self.overview_session() else {
            return Vec::new();
        };
        let here: Vec<SessionId> = self
            .process
            .with_windows(|b| b.lines())
            .into_iter()
            .filter(|l| {
                l.overview
                    .session
                    .as_ref()
                    .is_some_and(|k| k.daemon == mine.daemon)
            })
            .filter_map(|l| l.take.session)
            .collect();
        let tag = process_tag();
        let mut rows: Vec<Choice> = Vec::new();
        for x in shown {
            if Some(x.session) == me
                || here.contains(&x.session)
                || rows.iter().any(|r| r.into == Some(x.session))
            {
                continue;
            }
            let Some(info) = sessions
                .iter()
                .map(|t| &t.info)
                .find(|i| i.id == x.session && !i.dormant)
            else {
                continue;
            };
            let mut views = x.views.iter().filter(|v| {
                v.kind == ClientKind::Gui && v.connected && v.process.is_some_and(|p| p != tag)
            });
            let Some(first) = views.next() else {
                continue;
            };
            let view = std::iter::once(first)
                .chain(views)
                .find(|v| v.raise)
                .unwrap_or(first);
            rows.push(Choice {
                to: To::Elsewhere(view.client),
                name: label_name(&info.name),
                tabs: info.tabs,
                refusal: info.tmux.then(|| TARGET_TMUX.to_owned()),
                into: Some(x.session),
                first: None,
            });
        }
        rows
    }

    /// Once per wake: the session daemon's answer about the windows of
    /// other processes (the move goes on), a raise's answer (its link
    /// goes), and a move that waits for a window to become a session.
    /// Returns whether to redraw.
    pub(super) fn moves_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        let mut redraw = false;
        if let Some(look) = self.moves.look.as_mut() {
            let mut tree = None;
            let mut shown = None;
            for a in look.link.take_answers() {
                match a {
                    OverviewAnswer::Tree(t) => tree = Some(t),
                    OverviewAnswer::Shown(s) => shown = Some(s),
                    _ => {}
                }
            }
            if tree.is_some() || now >= look.until {
                redraw = true;
                if let Some(look) = self.moves.look.take() {
                    // Only a tree with who shows its sessions answers the
                    // question; without it nothing is known of other
                    // processes.
                    let (rows, asked) = match (tree, shown) {
                        (Some(Ok(OverviewTree::Tree { sessions, .. })), Some(list)) => {
                            (self.elsewhere_rows(&sessions, &list), true)
                        }
                        _ => (Vec::new(), false),
                    };
                    if !rows.is_empty() {
                        self.moves.raiser = Some(Raiser {
                            link: look.link,
                            until: now + LOOK_KEEP,
                            raising: false,
                        });
                        host.schedule_wake(now + LOOK_KEEP);
                    }
                    let mut choices = self.window_choices();
                    choices.extend(rows);
                    match self.move_refusal(look.kind) {
                        Some(why) => self.move_says(host, why),
                        None => self.offer_windows(host, look.kind, choices, asked),
                    }
                }
            }
        }
        if let Some(r) = self.moves.raiser.as_mut() {
            let answered = r
                .link
                .take_answers()
                .iter()
                .any(|a| matches!(a, OverviewAnswer::RaiseDone { .. }));
            if (r.raising && answered) || now >= r.until {
                self.moves.raiser = None;
            }
        }
        redraw | self.chain_wake(host, now)
    }

    // ------------------------- an ordinary window beside a session window

    /// This ordinary window becomes a session of this computer's session
    /// daemon, as Make This Window a Session makes it, and the move runs
    /// again once it is one. If that cannot start, nothing moves.
    fn chain_me(
        &mut self,
        host: &mut dyn Host,
        kind: MoveKind,
        target: WindowId,
        at: Option<usize>,
    ) {
        match self.chain_promote(host) {
            Err(why) => self.move_says(host, me_failed(&why)),
            Ok(report) => {
                self.moves.chain = Some(Chain {
                    kind,
                    target,
                    at,
                    step: Step::Me(report),
                    until: None,
                });
                self.banner = Some(Banner {
                    text: MAKING_ME.into(),
                    until: None,
                });
                host.schedule_wake(Instant::now() + CHAIN_POLL);
                host.request_redraw();
            }
        }
    }

    /// The hand-over of `chain_me`: the report of its outcome, or why it
    /// did not start.
    fn chain_promote(&mut self, host: &mut dyn Host) -> Result<Receiver<HandoverReport>, String> {
        #[cfg(test)]
        if let Some(r) = TEST_PROMOTE.with(|t| t.borrow_mut().take()) {
            return r;
        }
        let name = self.proposed_session_name();
        self.handover_start_named(host, super::promote::Then::Keep, Some(name))
            .map_err(|e| match e {
                ActionError::Unavailable(why) => why.to_owned(),
                e => e.to_string(),
            })?;
        Ok(self.reach_report(None))
    }

    /// The ordinary window `target` is asked to become a session (as the
    /// Sessions list asks another window), and the move runs once its line
    /// on the board shows a session of this daemon; after
    /// [`ANSWER_WITHIN`] it gives up.
    fn chain_them(
        &mut self,
        host: &mut dyn Host,
        kind: MoveKind,
        target: WindowId,
        at: Option<usize>,
    ) {
        if !self.process.with_windows(|b| b.ask(target)) {
            self.move_says(host, WINDOW_GONE.into());
            return;
        }
        let now = Instant::now();
        self.moves.chain = Some(Chain {
            kind,
            target,
            at,
            step: Step::Them { busy: false },
            until: Some(now + ANSWER_WITHIN),
        });
        self.banner = Some(Banner {
            text: MAKING_THEM.into(),
            until: None,
        });
        host.schedule_wake(now + CHAIN_POLL);
        host.request_redraw();
    }

    /// This window became the session and can send the move: its link is
    /// connected, the hand-over has let go and the daemon's ids of its
    /// tabs are known.
    fn chain_ready_here(&self) -> bool {
        let Some(s) = self.session.as_ref() else {
            return false;
        };
        s.end.is_none()
            && matches!(s.info.state, ConnectionState::Connected { .. })
            && !self.reach_handing_over()
            && s.link.daemon_session().is_some()
            && s.link.daemon_tab(self.active_tab()).is_some()
    }

    /// The move that waits for a window to become a session: runs again
    /// once it is one, or says why it does not. Returns whether to redraw.
    fn chain_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        let Some(mut c) = self.moves.chain.take() else {
            return false;
        };
        let late = c.until.is_some_and(|u| now >= u);
        // `Ok`: run it now; `Err`: give up with the sentence; `None`: wait.
        let mut next = None;
        let end: Option<Result<(), String>> = match &c.step {
            Step::Me(report) => match report.try_recv() {
                Ok(HandoverReport::Session(_)) => {
                    next = Some(Step::MeBound);
                    None
                }
                Ok(HandoverReport::Failed(why)) => Some(Err(me_failed(&why))),
                Err(TryRecvError::Disconnected) => Some(Err(ME_STAYED.into())),
                Err(TryRecvError::Empty) => None,
            },
            Step::MeBound => {
                if self.chain_ready_here() {
                    Some(Ok(()))
                } else if (self.session.is_none() && !self.reach_handing_over()) || late {
                    // Some panes could not move and the window stayed as
                    // it was, or the session did not show in time.
                    Some(Err(ME_STAYED.into()))
                } else {
                    None
                }
            }
            Step::Them { busy } => {
                let line = self
                    .process
                    .with_windows(|b| b.lines())
                    .into_iter()
                    .find(|l| l.id == c.target);
                match line {
                    None => Some(Err(WINDOW_GONE.into())),
                    Some(l) if l.session && l.take.session.is_some() => Some(Ok(())),
                    Some(l) if l.take.refusal == Some(TARGET_BUSY) => {
                        next = Some(Step::Them { busy: true });
                        None
                    }
                    Some(l) if *busy && !l.session => Some(Err(THEM_FAILED.into())),
                    Some(_) if late => Some(Err(THEM_LATE.into())),
                    Some(_) => None,
                }
            }
        };
        if let Some(step) = next {
            if matches!(step, Step::MeBound) {
                c.until = Some(now + ANSWER_WITHIN);
            }
            c.step = step;
        }
        let Some(end) = end else {
            self.moves.chain = Some(c);
            host.schedule_wake(now + CHAIN_POLL);
            return false;
        };
        if self
            .banner
            .as_ref()
            .is_some_and(|b| b.text == MAKING_ME || b.text == MAKING_THEM)
        {
            self.banner = None;
        }
        match end {
            Ok(()) => self.move_to_target(host, c.kind, c.target, c.at, true),
            Err(why) => self.move_says(host, why),
        }
        true
    }

    /// The move that waits gives up at once (tests: the time it allows has
    /// passed).
    #[cfg(test)]
    pub(super) fn moves_expire_for_test(&mut self) {
        let past = Instant::now();
        if let Some(c) = self.moves.chain.as_mut() {
            c.until = Some(past);
        }
        if let Some(l) = self.moves.look.as_mut() {
            l.until = past;
        }
    }
}

/// A window's row in a move's list: its name and tabs, and why it cannot
/// take it or which window becomes a session first.
fn choice_row(c: &Choice) -> String {
    let tabs = if c.tabs == 1 {
        "1 tab".to_owned()
    } else {
        format!("{} tabs", c.tabs)
    };
    let note = match (&c.refusal, c.first) {
        (Some(why), _) => Some(why.as_str()),
        (None, Some(First::Me)) => Some("this window becomes a session first"),
        (None, Some(First::Them)) => Some("it becomes a session first"),
        (None, None) => None,
    };
    match note {
        None => format!("{} \u{b7} {tabs}", c.name),
        Some(n) => format!("{} \u{b7} {tabs} \u{b7} {n}", c.name),
    }
}
