//! Closing: a whole window, a tab or a pane, and every session at once.
//!
//! **A window.** Every way of closing one (the title bar's button, the
//! button the window draws itself, Alt+F4, the red button, the taskbar,
//! `close_window`, a tab or a pane whose closing closes the window) comes
//! to [`TerminalWindow::close_window`], and [`TerminalWindow::close_step`]
//! decides. A session window asks Detach, Close or Close all unless an
//! answer is stored in `sessions.on_close`: a stored Detach lets go of the
//! session, a stored Close ends it, idle or not. For a session that is
//! the window's own only (it came with the window because new windows are
//! kept running) where nothing runs, `sessions.on_idle_close` may instead
//! end it (`end`) or let it go (`keep`) without a question; `ask` (the
//! default) asks. A window that may not end its session (read-only, another
//! account's) or whose session is already ending lets go without a
//! question. A plain window where nothing runs closes without a question;
//! where something runs it asks the same question, and Detach hands its
//! programs to the session daemon (when that cannot be done the question
//! says why in place of Detach). The question lists the other sessions,
//! which a thread fetches while the dialog is already open; a short text
//! folded behind "What is the difference?" says what each answer does. A
//! tick box stores Detach or Close, never Close all.
//!
//! **Close all.** A second confirmation of its own
//! ([`Host::ask_close_all`]) lists what ends and what is not touched;
//! the button that ends everything is enabled only by its tick box. On
//! yes the local daemon's sessions end (`kill_all`), then every window of
//! the program closes, ending the session it shows wherever that runs
//! ([`TerminalWindow::close_for_end_all`]). What could not be ended is
//! said in one dialog.
//!
//! **A tab or a pane** in which something runs asks Detach or Close; an
//! idle one closes without a question. Detach makes it a session of its
//! own, without a window: in a session window the daemon breaks it out
//! (`break_pane`, `BreakTab`), in a plain window it is handed to the local
//! daemon alone (`promote`). A toast says the new session's name.
//!
//! Everything that decides is here, so that the shells only show the
//! questions: [`prompt`] writes the window's text and [`quit_plan`] turns
//! the windows of a program that quits into at most one question for all
//! of them. Handing a window, a tab or a pane to the daemon works on
//! Linux, macOS and Windows; elsewhere the question says it cannot be done.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crabitty_config::edit::Edit;
use crabitty_config::model::{ConfirmClose, OnClose, OnIdleClose};
use crabitty_session_proto::move_in::MoveOutcome;
use crabitty_session_proto::msg::ClientKind;

use super::{Banner, BannerKind, CloseTarget, Pending, TerminalWindow};
use crate::action::ActionError;
use crate::layout::{PaneId, TabId};
use crate::session::{
    BrokenTab, CallRefused, ConnectionState, EndAll, OverviewTarget, Role, RosterWho,
    SessionConnector, SessionSummary,
};
use crate::{
    CloseAllPrompt, CloseAnswer, CloseChoice, ClosePrompt, ConfirmRequest, Host, PromptId,
    SessionLine, SessionList,
};

/// Names a question lists before it says "and N more".
const NAMED: usize = 3;

pub(super) const ENDING: &str = "Ending the session\u{2026}";

/// The session name rule, as the name field shows it.
pub(super) const NAME_RULE: &str = "A session name is 1 to 64 letters, digits, '.', '_' or '-'.";

/// The third button of a window's question.
const CLOSE_ALL: &str = "Close all";

/// What folds the short text on the three answers away.
const DIFFERENCE_LABEL: &str = "What is the difference?";

/// The three answers for a window that shows a session.
const DIFFERENCE_SESSION: &str = "Detach keeps the session and its programs running in the \
     background, and you can come back to it through the overview. Close ends this session and \
     its programs. Close all ends every session and closes every window.";

/// The three answers for an ordinary window.
const DIFFERENCE_PLAIN: &str = "Detach keeps this window's programs running in the background \
     as a session, and you can come back to it through the overview. Close ends this window's \
     programs. Close all ends every session and closes every window.";

/// The three answers when several windows close at once.
const DIFFERENCE_SEVERAL: &str = "Detach keeps the programs running in the background as \
     sessions, and you can come back to them through the overview. Close ends them. Close all \
     ends every session and closes every window.";

/// The two answers for a tab or a pane.
const DIFFERENCE_PART: &str = "Detach keeps it running in the background as a session of its \
     own, and you can come back to it through the overview. Close ends what runs in it.";

/// How long a question waits for its list in a shell whose dialogs cannot
/// change while they are open.
const LIST_WAIT: Duration = Duration::from_secs(2);

/// What a question says when its list did not come in time.
const LIST_LATE: &str = "The other sessions could not be listed in time.";

/// The banner while Close all ends the sessions.
const ENDING_ALL: &str = "Ending every session\u{2026}";

/// What a shell without the confirmation of Close all is told.
const NO_ALL_DIALOG: &str = "This window cannot ask before it ends every session, so nothing \
     was ended.";

/// A daemon too old for a pane to leave its session.
const PANE_OLDER: &str = "The session daemon is older and cannot detach a pane. Update it with \
     `crabitty sessiond --upgrade`; your sessions keep running.";

/// A link that cannot ask for a tab to leave its session.
const TAB_OLDER: &str = "The session daemon cannot detach this tab now. If it is older, \
     restart it to update it.";

/// A link that is not connected.
const NOT_CONNECTED: &str =
    "The connection to the session daemon is being restored. Try again in a moment.";

/// What a request to close the window does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// The window closes and its programs end.
    End,
    /// A plain window gives its programs to the session daemon, then
    /// closes.
    HandOver,
    /// A session window lets go of its session and closes.
    Leave,
    /// A session window ends its session, then closes.
    EndSession,
    /// The three-way question.
    Ask,
    /// The yes/no confirmation of a window where nothing runs
    /// (`tabs.confirm_close = "always"`).
    Confirm,
    /// A hand-over runs: the window closes when the session is made.
    Wait,
}

/// A question of this window that is open.
#[derive(Debug)]
enum Asked {
    /// The window's question, as it was last shown.
    Window(Box<ClosePrompt>),
    /// A tab's or a pane's question.
    Part(CloseTarget),
    /// The confirmation of Close all.
    All,
    /// After Close all: what could not be ended. Yes closes every window.
    Leftover,
}

/// A daemon's sessions as a list answers them.
type Listed = Result<Vec<SessionSummary>, String>;

/// The window's question, kept back until its list arrives (a shell whose
/// dialogs cannot change while open).
#[derive(Debug)]
struct Held {
    prompt: ClosePrompt,
    until: Instant,
}

/// The confirmation of Close all while it is being prepared or is open.
#[derive(Debug)]
struct AllAsk {
    /// Its prompt id once the shell shows it.
    id: Option<PromptId>,
    /// What the windows of this program end and keep.
    windows: Vec<WindowEnd>,
    /// The local daemon's sessions, once listed.
    listed: Option<Listed>,
    /// The list on its way.
    rx: Option<Receiver<Listed>>,
    /// Until when a shell that cannot change an open dialog waits.
    until: Instant,
}

/// What Close all does with one window of this program.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WindowEnd {
    /// What ends with it, as a line of the list.
    line: Option<SessionLine>,
    /// What is not touched, and why.
    kept: Option<String>,
    /// It shows a session of another computer that it ends.
    remote_session: bool,
    /// The session it shows on another computer (to name it once).
    key: Option<String>,
}

/// What the window remembers between two close requests.
#[derive(Debug, Default)]
pub(super) struct Closing {
    /// `sessions.on_close = "detach"` already started a hand-over that
    /// did not close the window: the next request asks instead of trying
    /// the same again.
    detach_tried: bool,
    /// The session was told to end: the window closes when it has.
    ending: bool,
    /// The program closes this window because nothing was done in it, and
    /// waits until its new session is attached so that it can end it.
    unused: bool,
    /// The questions that are open, by prompt id.
    asked: HashMap<PromptId, Asked>,
    /// The window's question waiting for its list.
    held: Option<Held>,
    /// The list of other sessions for the window's question, on its way.
    others: Option<Receiver<Listed>>,
    /// Close all, while its confirmation is prepared or open.
    all: Option<AllAsk>,
    /// Close all was confirmed: the local daemon's sessions are ending.
    ending_all: Option<Receiver<Result<EndAll, String>>>,
    /// Panes this window asked to leave its session, by call.
    pane_calls: HashMap<u32, PaneId>,
    /// Tabs this window asked to leave its session.
    tab_breaks: HashSet<TabId>,
    /// The last pane or tab detached: its session's name and the SSH
    /// alias of its daemon (`None`: this computer's).
    last_detached: Option<(String, Option<String>)>,
}

/// What closing one window involves, for a question that may cover
/// several windows ([`quit_plan`]). From
/// [`TerminalWindow::close_state`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseState {
    step: Step,
    /// A session window.
    session: bool,
    /// Detach keeps this window's programs.
    detaches: bool,
    /// A plain window with a program that has not exited.
    live: bool,
    /// The session's name, or the one the window's session would get.
    name: String,
    /// The command that attaches to it.
    pub(super) attach: String,
    /// A program runs in a pane that is shown.
    running: bool,
    /// The running parked tasks' titles.
    parked: Vec<String>,
    /// The window's own confirmation, when `step` is [`Step::Confirm`].
    confirm: Option<ConfirmRequest>,
    /// A window that is a session only because new windows are kept
    /// running, where nothing runs, and whose session closing ends
    /// (`sessions.on_idle_close = "end"`): it closes like an ordinary
    /// window where nothing runs, without a question.
    idle_end: bool,
    /// Why a plain window where something runs cannot be detached.
    refusal: Option<String>,
}

/// What an application that quits asks, once for all its windows.
// Made once per quit and handed to a shell: its size does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuitPlan {
    /// Nothing: every window gets
    /// [`TerminalWindow::quit_close`]`(None)`.
    Close,
    /// The three-way question ([`Host::ask_close`]'s dialog). Every
    /// window gets the answer through
    /// [`TerminalWindow::quit_close`]`(Some(choice))`, after
    /// [`TerminalWindow::remember_close`] on one of them when the tick
    /// box was set.
    Ask(ClosePrompt),
    /// A yes/no confirmation ([`Host::confirm`]'s dialog). On yes every
    /// window gets [`TerminalWindow::quit_close`]`(None)`.
    Confirm(ConfirmRequest),
}

/// What quitting asks for these windows (all windows of the
/// application): one question at most.
#[must_use]
pub fn quit_plan(windows: &[CloseState]) -> QuitPlan {
    if windows.iter().any(|w| w.step == Step::Ask) {
        // The question is about the windows that the answer decides; the
        // others take their quiet path.
        let (asked, quiet): (Vec<CloseState>, Vec<CloseState>) =
            windows.iter().cloned().partition(CloseState::asked);
        return QuitPlan::Ask(if windows.len() == 1 {
            prompt(&asked, false)
        } else {
            several(&asked, &quiet)
        });
    }
    let asking: Vec<&CloseState> = windows.iter().filter(|w| w.step == Step::Confirm).collect();
    match asking.as_slice() {
        [] => QuitPlan::Close,
        [one] if windows.len() == 1 => match &one.confirm {
            Some(c) => QuitPlan::Confirm(c.clone()),
            None => QuitPlan::Close,
        },
        _ => QuitPlan::Confirm(confirmation(windows)),
    }
}

impl CloseState {
    /// The window is named in a question for several windows: the answer
    /// decides what happens to it, or it cannot be detached and its
    /// programs end. Not named: a window that ends with nothing running
    /// or that lets go of its session whatever the answer
    /// ([`TerminalWindow::quit_close`] has the same rule).
    fn asked(&self) -> bool {
        if self.idle_end {
            return false;
        }
        !matches!(self.step, Step::End | Step::Leave) || (self.live && !self.detaches)
    }
}

impl ClosePrompt {
    /// Whether `name` may be the session's name ([`ClosePrompt::name`]):
    /// 1 to 64 letters, digits, `.`, `_` and `-`.
    #[must_use]
    pub fn name_ok(name: &str) -> bool {
        super::promote::valid_name(name)
    }
}

/// `1 window`, `3 windows`.
fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `"a", "b" and 2 more`.
fn listed(names: &[&str]) -> String {
    let shown: Vec<String> = names
        .iter()
        .take(NAMED)
        .map(|n| format!("\"{n}\""))
        .collect();
    let more = names.len().saturating_sub(NAMED);
    if more > 0 {
        format!("{} and {more} more", shown.join(", "))
    } else {
        shown.join(", ")
    }
}

/// The sentences that name what still runs in `windows` (of `total`
/// windows), each followed by a space.
fn running_text(windows: &[CloseState], total: usize) -> String {
    let mut out = String::new();
    let running = windows.iter().filter(|w| w.running).count();
    if running > 0 {
        if total == 1 {
            out.push_str("A program is still running in this window. ");
        } else {
            out.push_str(&format!(
                "A program is still running in {running} of these windows. "
            ));
        }
    }
    let parked: Vec<&str> = windows
        .iter()
        .flat_map(|w| w.parked.iter().map(String::as_str))
        .collect();
    if !parked.is_empty() {
        out.push_str(&format!(
            "{} still running: {}. ",
            count(parked.len(), "parked task is", "parked tasks are"),
            listed(&parked)
        ));
    }
    out
}

/// How to come back to a session by name.
fn come_back(attach: &str) -> String {
    format!("To come back, run {attach}, or choose Sessions\u{2026} in the new-tab menu.")
}

/// The three-way question for one window; `field`: with the name field
/// (an ordinary window closed by itself, not by a quit).
fn prompt(windows: &[CloseState], field: bool) -> ClosePrompt {
    let mut name = None;
    let mut no_detach = None;
    let (title, detail, difference) = match windows {
        [w] if w.session => (
            "Close this window?".to_owned(),
            format!(
                "This window shows the session {}. Detach leaves the session running. {} \
                 Close ends the session and every program in it.",
                w.name,
                come_back(&w.attach)
            ),
            DIFFERENCE_SESSION,
        ),
        [w] if !w.detaches => {
            no_detach = Some(
                w.refusal
                    .clone()
                    .unwrap_or_else(|| "This window cannot be detached.".to_owned()),
            );
            (
                "Close this window?".to_owned(),
                format!("{}Close ends the programs.", running_text(windows, 1)),
                DIFFERENCE_PLAIN,
            )
        }
        [w] if field => {
            name = Some(w.name.clone());
            (
                "Close this window?".to_owned(),
                format!(
                    "{}Detach keeps this window's programs running in a session with the name \
                     below. If that name is taken, a number is added to it. {} Close ends the \
                     programs.",
                    running_text(windows, 1),
                    come_back(&format!("{} attach -t NAME", crabitty_brand::BINARY_NAME))
                ),
                DIFFERENCE_PLAIN,
            )
        }
        [w] => (
            "Close this window?".to_owned(),
            format!(
                "{}Detach keeps this window's programs running in a session named {}. {} \
                 Close ends the programs.",
                running_text(windows, 1),
                w.name,
                come_back(&w.attach)
            ),
            DIFFERENCE_PLAIN,
        ),
        _ => return several(windows, &[]),
    };
    ClosePrompt {
        title,
        detail,
        detach: "Detach".into(),
        close: "Close".into(),
        close_all: Some(CLOSE_ALL.into()),
        no_detach,
        remember: "Do not ask again".into(),
        others: None,
        difference_label: DIFFERENCE_LABEL.into(),
        difference: difference.into(),
        name,
        name_label: "Session name".into(),
        name_rule: NAME_RULE.into(),
    }
}

/// The three-way question when several windows close: it names the
/// windows `windows` ([`CloseState::asked`]). The windows `quiet` close
/// whatever the answer: an ordinary one in which nothing runs ends, and
/// one that shows a session lets go of it.
fn several(windows: &[CloseState], quiet: &[CloseState]) -> ClosePrompt {
    let total = windows.len() + quiet.len();
    let names: Vec<&str> = windows
        .iter()
        .filter(|w| w.detaches)
        .map(|w| w.name.as_str())
        .collect();
    let mut detail = running_text(windows, total);
    detail.push_str(&format!(
        "Detach keeps the programs running in {}: {}. {} ",
        if names.len() == 1 {
            "the session"
        } else {
            "the sessions"
        },
        listed(&names),
        come_back(&format!("{} attach -t NAME", crabitty_brand::BINARY_NAME))
    ));
    detail.push_str(if windows.iter().any(|w| w.session) {
        "Close ends the programs and the sessions that these windows show."
    } else {
        "Close ends the programs."
    });
    let stuck = windows.iter().filter(|w| w.live && !w.detaches).count();
    if stuck > 0 {
        detail.push_str(&format!(
            " {} cannot be detached: {} either way.",
            count(stuck, "window", "windows"),
            if stuck == 1 {
                "its programs end"
            } else {
                "their programs end"
            }
        ));
    }
    detail.push_str(&quiet_text(quiet));
    ClosePrompt {
        title: format!("Close all {total} windows?"),
        detail,
        detach: "Detach".into(),
        close: "Close".into(),
        close_all: Some(CLOSE_ALL.into()),
        no_detach: names
            .is_empty()
            .then(|| "None of these windows can be detached.".to_owned()),
        remember: "Do not ask again".into(),
        others: None,
        difference_label: DIFFERENCE_LABEL.into(),
        difference: DIFFERENCE_SEVERAL.into(),
        name: None,
        name_label: "Session name".into(),
        name_rule: NAME_RULE.into(),
    }
}

/// What the question for several windows says of those it does not name
/// (`quiet`), with a space in front; empty when there are none. It never
/// says that nothing runs in a window that shows a session: such a
/// window also lets go while a program runs (a session it may not end).
fn quiet_text(quiet: &[CloseState]) -> String {
    let n = quiet.len();
    let shown = quiet.iter().filter(|w| w.session).count();
    if n == 0 {
        String::new()
    } else if shown == 0 && n == 1 {
        " Nothing runs in the other window: it closes.".into()
    } else if shown == 0 {
        format!(" Nothing runs in the other {n} windows: they close.")
    } else if n == 1 {
        " The other window shows a session: the window closes and the session keeps running.".into()
    } else if shown == n {
        format!(
            " The other {n} windows show sessions: the windows close and the sessions keep \
             running."
        )
    } else {
        format!(
            " The other {n} windows close: nothing runs in the ordinary ones, and the sessions \
             that the others show keep running."
        )
    }
}

/// The yes/no confirmation for several windows of which some cannot be
/// detached and ask before they end their programs.
fn confirmation(windows: &[CloseState]) -> ConfirmRequest {
    let ending = windows.iter().filter(|w| w.live && !w.detaches).count();
    let mut detail = running_text(windows, windows.len());
    if ending == windows.len() {
        detail.push_str("Closing these windows ends their programs.");
    } else {
        detail.push_str(&format!(
            "{} cannot be detached: closing ends {}.",
            count(ending, "window", "windows"),
            if ending == 1 {
                "its programs"
            } else {
                "their programs"
            }
        ));
    }
    ConfirmRequest {
        title: format!("Close all {} windows?", windows.len()),
        detail,
        accept: "Close".into(),
        destructive: true,
    }
}

impl TerminalWindow {
    /// A program of a plain window has not exited.
    fn has_live_program(&self) -> bool {
        self.panes.values().any(|st| st.exited.is_none())
    }

    /// A program runs in a pane that is shown (not the shell waiting at
    /// its prompt, where that is known).
    fn shown_program_runs(&self) -> bool {
        self.pane_ids().iter().any(|p| {
            self.panes
                .get(p)
                .is_some_and(|st| st.exited.is_none() && st.pane.program_running() == Some(true))
        })
    }

    /// Something runs in this plain window: a program in a shown pane or
    /// a running parked task.
    fn plain_runs(&self) -> bool {
        self.shown_program_runs() || !self.running_parked_titles().is_empty()
    }

    /// Whether something runs in this session window, as the daemon's
    /// facts say: a pane's program runs (or its integrated shell is
    /// inside a command), or a parked task runs. `Some(false)`: every pane
    /// is known to be idle or ended. `None`: a pane's state is not known
    /// (no facts yet, or the daemon cannot tell), and nothing is known to
    /// run. Not a session window: `None`.
    fn session_runs(&self) -> Option<bool> {
        self.session.as_ref()?;
        let mut known = true;
        for p in self.pane_ids().into_iter().chain(self.parked_panes()) {
            let Some(f) = self.session_pane_facts(p) else {
                known = false;
                continue;
            };
            if f.exited.is_some() {
                continue;
            }
            if f.program_running == Some(true)
                || f.command_since_ms.is_some()
                || self.tray.get(p).is_some_and(|t| t.state.is_running())
            {
                return Some(true);
            }
            known &= f.program_running.is_some();
        }
        known.then_some(false)
    }

    /// What `sessions.on_idle_close` decides for this window now, when it
    /// is the one to decide: the window shows a session only because new
    /// windows are kept running, the session is still the window's own (no
    /// [`Kept`](super::auto::Kept) reason: not named, renamed, detached by
    /// hand or attached to by name), the service says nothing runs in it,
    /// its first list of who is attached has arrived and names nobody else,
    /// and no program controls it. `None` otherwise: what the session
    /// shows when something runs, or when that is not known, stays with
    /// `sessions.on_close`, and a session that is not the window's own is
    /// never ended this way. The safe side of every doubt is `None`.
    fn idle_close(&self) -> Option<OnIdleClose> {
        let s = self.session.as_ref()?;
        if !s.auto || s.kept.is_some() || s.end.is_some() || s.held.is_some() {
            return None;
        }
        if s.guest_of().is_some() || !s.rostered || s.roster.iter().any(|m| !m.me) {
            return None;
        }
        if !s.controls.is_empty() {
            return None;
        }
        (self.session_runs() == Some(false)).then_some(self.config.sessions.on_idle_close)
    }

    /// The window ends its session and closes once it has
    /// ([`close_wake`](Self::close_wake)).
    pub(super) fn closing_ends_session(&self) -> bool {
        self.closing.ending
    }

    /// `tabs.confirm_close = "always"`: a window that has the question
    /// asks it even when nothing runs.
    fn always_asks(&self) -> bool {
        self.config.tabs.confirm_close == ConfirmClose::Always
    }

    /// Whether this window's session can be ended from here: attached
    /// read-write as the owner or an admin device, and connected.
    fn session_can_end(&self) -> bool {
        self.session.as_ref().is_some_and(|s| {
            s.end.is_none()
                && s.may_manage()
                && matches!(s.info.state, ConnectionState::Connected { .. })
        })
    }

    /// What a request to close the window does now. The one place that
    /// decides.
    fn close_step(&self) -> Step {
        let policy = self.config.sessions.on_close;
        if self.session.is_some() {
            // A session that is gone, that this window may not end, that
            // was already told to end or that the window is still moving
            // into: only letting go is left.
            if self.closing.ending || !self.session_can_end() || self.handover_holds() {
                return Step::Leave;
            }
            // A stored answer acts whether something runs or not.
            match policy {
                OnClose::Detach => return Step::Leave,
                OnClose::Close => return Step::EndSession,
                OnClose::Ask => {}
            }
            // A session that is the window's own only (it came with the
            // window because new windows are kept running) where nothing
            // runs: `sessions.on_idle_close` may end it or let it go.
            // `tabs.confirm_close = "always"` still asks.
            if let Some(idle) = self.idle_close() {
                return match idle {
                    OnIdleClose::Ask => Step::Ask,
                    _ if self.always_asks() => Step::Ask,
                    OnIdleClose::End => Step::EndSession,
                    OnIdleClose::Keep => Step::Leave,
                };
            }
            return Step::Ask;
        }
        if self.handover_transfers() {
            return Step::Wait;
        }
        if !self.has_live_program() {
            // Nothing to keep: what closing a window always did.
            return if self.needs_confirmation(CloseTarget::Window) {
                Step::Confirm
            } else {
                Step::End
            };
        }
        if !self.handover_ready() {
            // Something may run, and it cannot be handed over: the
            // question without Detach where something runs; a stored Close
            // ends without one.
            return if !self.needs_confirmation(CloseTarget::Window) || policy == OnClose::Close {
                Step::End
            } else {
                Step::Ask
            };
        }
        match policy {
            OnClose::Close => Step::End,
            OnClose::Detach if self.closing.detach_tried => Step::Ask,
            OnClose::Detach if self.plain_runs() => Step::HandOver,
            // Nothing runs: idle shells are not worth a session, so the
            // window ends as with `ask`, and a stored answer asks nothing
            // even under `tabs.confirm_close = "always"`.
            OnClose::Detach => Step::End,
            OnClose::Ask if self.always_asks() || self.plain_runs() => Step::Ask,
            // Nothing runs: the shells end without a question.
            OnClose::Ask => Step::End,
        }
    }

    /// Why this plain window cannot be handed to the daemon now, as one
    /// sentence; `None` when it can (or it shows a session).
    fn window_detach_refusal(&self) -> Option<String> {
        if self.session.is_some() || self.handover_ready() {
            return None;
        }
        let why = self
            .model
            .tabs()
            .iter()
            .find_map(|t| self.handover_part_refusal(super::promote::Part::Tab(t.id())))
            .unwrap_or("its programs cannot be moved to a session now");
        Some(format!("This window cannot be detached: {why}."))
    }

    /// What closing this window involves, for [`quit_plan`].
    #[must_use]
    pub fn close_state(&self) -> CloseState {
        let step = self.close_step();
        let bin = crabitty_brand::BINARY_NAME;
        let (name, attach) = match self.session.as_ref() {
            Some(s) => {
                let name = s.info.name.clone();
                let attach = match (&s.info.alias, s.guest_of()) {
                    (_, Some(owner)) => format!("{bin} attach --of {owner} -t {name}"),
                    (Some(alias), None) => format!("{bin} attach -H {alias} -t {name}"),
                    (None, None) => format!("{bin} attach -t {name}"),
                };
                (name, attach)
            }
            None => {
                let name = self.proposed_session_name();
                let attach = format!("{bin} attach -t {name}");
                (name, attach)
            }
        };
        // An idle window that ends its own session is told of as an
        // ordinary window where nothing runs.
        let idle_end = step == Step::EndSession && self.idle_close() == Some(OnIdleClose::End);
        let session = self.session.is_some() && !idle_end;
        let live = !session && !idle_end && self.has_live_program();
        let detaches = session || matches!(step, Step::Wait) || (live && self.handover_ready());
        CloseState {
            step,
            session,
            detaches,
            live,
            name,
            attach,
            running: !session && self.shown_program_runs(),
            parked: if session {
                Vec::new()
            } else {
                self.running_parked_titles()
            },
            confirm: (step == Step::Confirm).then(|| self.close_question(CloseTarget::Window)),
            idle_end,
            refusal: (live && !detaches)
                .then(|| self.window_detach_refusal())
                .flatten(),
        }
    }

    /// A new prompt id of this window.
    fn next_prompt(&mut self) -> PromptId {
        let id = PromptId(self.next_token);
        self.next_token += 1;
        id
    }

    /// The window's own question is open or waits for its list.
    fn window_question_open(&self) -> bool {
        self.closing.held.is_some()
            || self
                .closing
                .asked
                .values()
                .any(|a| matches!(a, Asked::Window(_)))
    }

    /// A request to close the whole window (every button and key that
    /// closes it, `close_window`). `true`: it closes now and the caller
    /// closes it; `false`: a question is open or the window closes later
    /// by itself ([`Host::close`]).
    pub(super) fn close_window(&mut self, host: &mut dyn Host) -> bool {
        match self.close_step() {
            Step::End => {
                // A transfer whose outcome is unknown lets its panes go
                // before anything here ends them.
                self.handover_before_close();
                true
            }
            Step::Leave => {
                self.detach_session();
                true
            }
            Step::EndSession => {
                self.end_session(host);
                false
            }
            Step::HandOver => {
                self.closing.detach_tried = true;
                self.detach_window(host, None);
                false
            }
            Step::Wait => {
                self.handover_then_close(host);
                false
            }
            Step::Confirm => {
                self.ask_close(host, CloseTarget::Window);
                false
            }
            Step::Ask => {
                if self.window_question_open() {
                    // The question is already open.
                    return false;
                }
                let mut prompt = prompt(&[self.close_state()], !self.is_session());
                // The list of the other sessions follows; the dialog shows
                // at once with "Looking…".
                let rx = self.start_summaries();
                prompt.others = Some(if rx.is_some() {
                    SessionList::Looking
                } else {
                    SessionList::Listed(Vec::new())
                });
                self.closing.others = rx;
                if self.closing.others.is_some() && !host.updates_open_dialogs() {
                    let until = Instant::now() + LIST_WAIT;
                    self.closing.held = Some(Held { prompt, until });
                    host.schedule_wake(until);
                    return false;
                }
                self.show_window_question(host, prompt)
            }
        }
    }

    /// Shows the window's question. `true`: the window closes now (the
    /// shell has no such question: what closing did before it existed).
    fn show_window_question(&mut self, host: &mut dyn Host, prompt: ClosePrompt) -> bool {
        let id = self.next_prompt();
        if host.ask_close(id, &prompt) {
            self.closes.insert(id, Pending::CloseWindow);
            self.closing
                .asked
                .insert(id, Asked::Window(Box::new(prompt)));
            return false;
        }
        self.closing.others = None;
        if self.is_session() {
            self.detach_session();
            return true;
        }
        if self.needs_confirmation(CloseTarget::Window) {
            self.ask_close(host, CloseTarget::Window);
            return false;
        }
        self.handover_before_close();
        true
    }

    /// The user answered a question of [`Host::ask_close`]: the window's,
    /// or a tab's or a pane's.
    pub fn answer_close(&mut self, host: &mut dyn Host, id: PromptId, answer: CloseAnswer) {
        if self.closes.get(&id) != Some(&Pending::CloseWindow) {
            return;
        }
        let asked = self.closing.asked.remove(&id);
        self.closes.remove(&id);
        match asked {
            Some(Asked::Window(prompt)) => self.window_answered(host, &prompt, answer),
            Some(Asked::Part(target)) => self.part_answered(host, target, answer.choice),
            Some(Asked::All | Asked::Leftover) | None => {}
        }
    }

    /// The answer to the window's question.
    fn window_answered(&mut self, host: &mut dyn Host, prompt: &ClosePrompt, answer: CloseAnswer) {
        // The list is of no use any more.
        self.closing.others = None;
        let choice = match answer.choice {
            // Detach was not offered: the shell should not have sent it.
            CloseChoice::Detach if prompt.no_detach.is_some() => CloseChoice::Cancel,
            c => c,
        };
        if choice == CloseChoice::Cancel {
            return;
        }
        if choice == CloseChoice::CloseAll {
            // Never stored: the confirmation of its own asks every time.
            self.end_all_sessions(host);
            return;
        }
        // The name field's text: refused when it breaks the rule (the
        // shell should not have let it through), else the next free one.
        let name = match answer.name.as_deref().map(str::trim) {
            Some(n) if choice == CloseChoice::Detach && !self.is_session() => {
                if !ClosePrompt::name_ok(n) {
                    self.show_banner(
                        format!("{NAME_RULE} The window was not closed."),
                        BannerKind::Warning,
                    );
                    self.record_stayed();
                    host.request_redraw();
                    return;
                }
                Some(super::promote::free_name(n, self.window_name()))
            }
            _ => None,
        };
        if answer.remember && !self.remember_close(host, choice) {
            return;
        }
        match choice {
            CloseChoice::Detach if self.is_session() => {
                self.keep_session(super::auto::Kept::Detached);
                self.detach_session();
                host.close(None);
            }
            CloseChoice::Detach => self.detach_window(host, name),
            CloseChoice::Close => self.end_window(host),
            CloseChoice::CloseAll | CloseChoice::Cancel => {}
        }
    }

    /// Stores an answer in `sessions.on_close` of the user's config file,
    /// the way the settings screen writes a key. `false`: it could not be
    /// stored; a banner says why and the window should stay, so that the
    /// banner is seen. Close all and Cancel are never stored (`true`).
    pub fn remember_close(&mut self, host: &mut dyn Host, choice: CloseChoice) -> bool {
        let (value, policy) = match choice {
            CloseChoice::Detach => ("detach", OnClose::Detach),
            CloseChoice::Close => ("close", OnClose::Close),
            CloseChoice::CloseAll | CloseChoice::Cancel => return true,
        };
        let saved = self
            .process
            .config()
            .sources()
            .and_then(|s| s.user)
            .ok_or_else(|| "the config file location is not known".to_owned())
            .and_then(|path| {
                crate::instance::apply_edits_to(&path, &[Edit::set("sessions.on_close", value)])
                    .map_err(|e| e.to_string())
            });
        match saved {
            Ok(()) => {
                // This window follows at once; the others with the
                // reload.
                self.config.sessions.on_close = policy;
                if !self.process.config().watching() {
                    let _ = self.reload_now(host);
                }
                true
            }
            Err(e) => {
                self.show_banner(
                    format!("Cannot save the choice: {e}. The window was not closed."),
                    BannerKind::Warning,
                );
                host.request_redraw();
                false
            }
        }
    }

    /// One window's part of an application that quits. `Some`: the
    /// answer to the one question ([`QuitPlan::Ask`]). `None`: no
    /// question was needed, or the user agreed to the confirmation
    /// ([`QuitPlan::Confirm`]); the window does what its setting says.
    ///
    /// With Detach a window that cannot be detached closes and its
    /// programs end, as the question said. Close all is not an answer
    /// for each window: the shell opens its confirmation from one window
    /// ([`end_all_sessions`](Self::end_all_sessions)) instead, so here it
    /// changes nothing.
    pub fn quit_close(&mut self, host: &mut dyn Host, choice: Option<CloseChoice>) {
        // A window with nothing running was not asked about: it takes its
        // quiet path whatever the answer.
        let choice = match choice {
            Some(CloseChoice::Detach | CloseChoice::Close)
                if matches!(self.close_step(), Step::End | Step::Leave)
                    || self.close_state().idle_end =>
            {
                None
            }
            Some(CloseChoice::CloseAll) => Some(CloseChoice::Cancel),
            c => c,
        };
        if choice != Some(CloseChoice::Cancel) {
            // Before anything closes: the windows open now are what the
            // next start brings back.
            self.record_quitting();
        }
        match choice {
            Some(CloseChoice::Cancel | CloseChoice::CloseAll) => {}
            Some(CloseChoice::Detach) => {
                if self.is_session() {
                    self.detach_session();
                    host.close(None);
                } else if self.handover_transfers()
                    || (self.has_live_program() && self.handover_ready())
                {
                    self.detach_window(host, None);
                } else {
                    self.close_now(host, CloseTarget::Window);
                }
            }
            Some(CloseChoice::Close) => self.end_window(host),
            None => match self.close_step() {
                Step::End | Step::Confirm => self.close_now(host, CloseTarget::Window),
                Step::Leave => {
                    self.detach_session();
                    host.close(None);
                }
                Step::EndSession => self.end_session(host),
                Step::HandOver => {
                    self.closing.detach_tried = true;
                    self.detach_window(host, None);
                }
                Step::Wait => {
                    self.handover_then_close(host);
                }
                // Its question was not asked (the setting changed in
                // between): the window stays.
                Step::Ask => self.record_stayed(),
            },
        }
    }

    /// `close_window`: asks or acts as [`close_window`](Self::close_window)
    /// says, and closes the window when nothing is left to wait for.
    pub(super) fn close_window_action(&mut self, host: &mut dyn Host) {
        if self.close_window(host) {
            if self.is_session() {
                host.close(None);
            } else {
                self.close_now(host, CloseTarget::Window);
            }
        }
    }

    /// `quit`: the shell closes every window; one that cannot closes
    /// this window.
    pub(super) fn quit(&mut self, host: &mut dyn Host) {
        if !host.quit() {
            self.close_window_action(host);
        }
    }

    /// Detach for a plain window: its programs go to the session daemon
    /// under `name` (`None`: the name from the folder,
    /// [`proposed_session_name`](Self::proposed_session_name)) and the
    /// window closes when they are there. When that cannot start the
    /// window stays and a banner says why.
    fn detach_window(&mut self, host: &mut dyn Host, name: Option<String>) {
        if self.handover_then_close(host) {
            return;
        }
        let name = name.unwrap_or_else(|| self.proposed_session_name());
        if let Err(e) = self.handover_start_named(host, super::promote::Then::Close, Some(name)) {
            let why = match e {
                ActionError::Unavailable(why) => why.to_owned(),
                e => e.to_string(),
            };
            self.show_banner(
                format!("This window cannot be detached: {why}."),
                BannerKind::Warning,
            );
            self.record_stayed();
            host.request_redraw();
        }
    }

    /// Close: a plain window's programs end; a session window's session
    /// ends where this window may end it.
    fn end_window(&mut self, host: &mut dyn Host) {
        if !self.is_session() {
            self.close_now(host, CloseTarget::Window);
        } else if self.session_can_end() && !self.closing.ending {
            self.end_session(host);
        } else {
            self.detach_session();
            host.close(None);
        }
    }

    /// Tells the session to end; the window closes when it has
    /// ([`close_wake`](Self::close_wake)). A close request before that
    /// lets go of the session and closes at once.
    fn end_session(&mut self, host: &mut dyn Host) {
        self.kill_session();
        self.closing.ending = true;
        self.banner = Some(Banner {
            text: ENDING.into(),
            until: None,
        });
        host.request_redraw();
    }

    /// Whether this window is on its way out without anything left to
    /// ask: its session was told to end, or it waits to end the session
    /// that came with it ([`close_unused`](Self::close_unused)). It closes
    /// by itself.
    #[must_use]
    pub fn going_away(&self) -> bool {
        self.closing.ending || self.closing.unused
    }

    /// The program itself closes this window because nothing was done in
    /// it ([`untouched`](Self::untouched)): the first window of a start,
    /// once the windows that were brought back or that a layout file opened
    /// are up. Never a question. A session that came with the window, that
    /// nobody else is attached to and that no program controls ends with
    /// it, so no empty session stays behind; while that session is still
    /// being attached, or has not sent its tabs yet, the window waits for
    /// it and closes then. Any other
    /// session is let go of and keeps running. A plain window's shell
    /// ends.
    pub fn close_unused(&mut self, host: &mut dyn Host) {
        self.closing.unused = false;
        if self.closing.ending {
            return;
        }
        let Some(s) = self.session.as_ref() else {
            self.close_now(host, CloseTarget::Window);
            return;
        };
        let own = s.auto
            && s.kept.is_none()
            && s.held.is_none()
            && s.end.is_none()
            && s.guest_of().is_none()
            && s.controls.is_empty()
            && !s.roster.iter().any(|m| !m.me);
        if own && !self.handover_holds() {
            match s.info.state {
                ConnectionState::Connected { .. } if !s.may_manage() => {}
                // The session's first document names the tabs that end.
                ConnectionState::Connected { .. } if s.rev > 0 => {
                    self.end_session(host);
                    return;
                }
                ConnectionState::Connected { .. } | ConnectionState::Connecting => {
                    self.closing.unused = true;
                    return;
                }
                _ => {}
            }
        }
        self.detach_session();
        host.close(None);
    }

    /// After the session's updates were read: a window that waits for
    /// its session to end closes once the link says it is over; the lists
    /// of the open questions are taken in, a question that waited for its
    /// list is asked, and what Close all ended is said.
    pub(super) fn close_wake(&mut self, host: &mut dyn Host) {
        if self.closing.ending && self.session.as_ref().is_none_or(|s| s.end.is_some()) {
            self.closing.ending = false;
            self.detach_session();
            host.close(None);
            return;
        }
        if self.closing.unused {
            // Something was done in it meanwhile: it stays.
            if self.untouched() {
                self.close_unused(host);
                return;
            }
            self.closing.unused = false;
        }
        let now = Instant::now();
        self.others_wake(host, now);
        self.all_wake(host, now);
        self.end_all_wake(host);
    }

    // ------------------------------------------------- the other sessions

    /// Starts listing the local daemon's sessions on a thread (never
    /// starting the daemon); the answer wakes the window. `None` without a
    /// way to the daemon.
    fn start_summaries(&self) -> Option<Receiver<Listed>> {
        let c = connector()?;
        let (tx, rx) = mpsc::channel();
        let waker = self.pane().waker().clone();
        std::thread::Builder::new()
            .name("close-list".into())
            .spawn(move || {
                let _ = tx.send(c.session_summaries(None));
                waker.wake();
            })
            .ok()?;
        Some(rx)
    }

    /// The name of this window's session when it is one of this
    /// computer's daemon: the list of other sessions leaves it out.
    fn own_local_session(&self) -> Option<String> {
        let s = self.session.as_ref()?;
        let remote = s.info.alias.is_some()
            || s.guest_of().is_some()
            || s.target.as_ref().is_some_and(|t| t.paired.is_some());
        (!remote).then(|| s.info.name.clone())
    }

    /// The other sessions as the window's question lists them.
    fn others_list(&self, r: Listed) -> SessionList {
        match r {
            Ok(list) => {
                let own = self.own_local_session();
                SessionList::Listed(
                    list.iter()
                        .filter(|s| own.as_deref() != Some(s.info.name.as_str()))
                        .map(summary_line)
                        .collect(),
                )
            }
            Err(e) => SessionList::Failed(format!(
                "The other sessions could not be listed: {}.",
                sentence(&e)
            )),
        }
    }

    /// The list for the window's question: into the open dialog, or the
    /// question that waited for it is asked now (also when it waited long
    /// enough).
    fn others_wake(&mut self, host: &mut dyn Host, now: Instant) {
        let got = match self.closing.others.as_ref().map(Receiver::try_recv) {
            Some(Ok(r)) => Some(r),
            Some(Err(TryRecvError::Disconnected)) => Some(Err("the listing stopped".to_owned())),
            Some(Err(TryRecvError::Empty)) | None => None,
        };
        let list = match got {
            Some(r) => {
                self.closing.others = None;
                Some(self.others_list(r))
            }
            None if self.closing.held.as_ref().is_some_and(|h| now >= h.until) => {
                self.closing.others = None;
                Some(SessionList::Failed(LIST_LATE.to_owned()))
            }
            None => None,
        };
        let Some(list) = list else {
            return;
        };
        if let Some(mut held) = self.closing.held.take() {
            held.prompt.others = Some(list);
            if self.show_window_question(host, held.prompt) {
                if self.is_session() {
                    host.close(None);
                } else {
                    self.close_now(host, CloseTarget::Window);
                }
            }
            return;
        }
        let open: Vec<PromptId> = self
            .closing
            .asked
            .iter()
            .filter_map(|(id, a)| matches!(a, Asked::Window(_)).then_some(*id))
            .collect();
        for id in open {
            if let Some(Asked::Window(p)) = self.closing.asked.get_mut(&id) {
                p.others = Some(list.clone());
                host.update_close(id, p);
            }
        }
    }

    // ------------------------------------------------------ a tab, a pane

    /// Whether closing `target` (a tab or a pane that does not close the
    /// window) asks: something runs in it, as `tabs.confirm_close` counts
    /// it; in a session window as the daemon's facts say (not known
    /// counts as running).
    fn part_asks(&self, target: CloseTarget) -> bool {
        let Some(s) = self.session.as_ref() else {
            return self.needs_confirmation(target);
        };
        // A window attached read-only closes nothing: the daemon says so.
        if s.info.role == Role::ReadOnly {
            return false;
        }
        match self.config.tabs.confirm_close {
            ConfirmClose::Never => false,
            ConfirmClose::Always => true,
            ConfirmClose::Running => self.panes_of(target).iter().any(|p| {
                self.session_pane_facts(*p).is_none_or(|f| {
                    f.exited.is_none()
                        && (f.program_running != Some(false)
                            || f.command_since_ms.is_some()
                            || self.tray.get(*p).is_some_and(|t| t.state.is_running()))
                })
            }),
        }
    }

    /// Why `target` cannot be detached, as one sentence; `None` when it
    /// can.
    fn part_detach_refusal(&self, target: CloseTarget) -> Option<String> {
        let what = part_word(target);
        if let Some(s) = self.session.as_ref() {
            if s.info.role == Role::ReadOnly {
                return Some(format!(
                    "This window is attached read-only, so this {what} cannot be detached."
                ));
            }
            if s.guest_of().is_some() {
                return Some(format!(
                    "A {what} of another account's session cannot be detached."
                ));
            }
            if s.end.is_some() || !matches!(s.info.state, ConnectionState::Connected { .. }) {
                return Some(format!(
                    "The session daemon is not connected, so this {what} cannot be detached."
                ));
            }
            return None;
        }
        let part = part_of(target)?;
        self.handover_part_refusal(part)
            .map(|why| format!("This {what} cannot be detached: {why}."))
    }

    /// The question before a tab or a pane in which something runs
    /// closes: Detach or Close. `false` when it was not asked (nothing
    /// runs, or the shell has no such dialog): the caller closes as before.
    pub(super) fn ask_close_part(&mut self, host: &mut dyn Host, target: CloseTarget) -> bool {
        if part_of(target).is_none() || !self.part_asks(target) {
            return false;
        }
        let what = part_word(target);
        let no_detach = self.part_detach_refusal(target);
        let detail = if no_detach.is_some() {
            format!("A program is still running in this {what}. Close ends it.")
        } else {
            format!(
                "A program is still running in this {what}. Detach keeps it running as a \
                 session of its own, which you find in the overview. Close ends it."
            )
        };
        let prompt = ClosePrompt {
            title: format!("Close this {what}?"),
            detail,
            detach: "Detach".into(),
            close: "Close".into(),
            close_all: None,
            no_detach,
            remember: String::new(),
            others: None,
            difference_label: DIFFERENCE_LABEL.into(),
            difference: DIFFERENCE_PART.into(),
            name: None,
            name_label: String::new(),
            name_rule: String::new(),
        };
        let id = self.next_prompt();
        if !host.ask_close(id, &prompt) {
            return false;
        }
        self.closes.insert(id, Pending::CloseWindow);
        self.closing.asked.insert(id, Asked::Part(target));
        true
    }

    /// The answer to a tab's or a pane's question.
    fn part_answered(&mut self, host: &mut dyn Host, target: CloseTarget, choice: CloseChoice) {
        match choice {
            CloseChoice::Detach => {
                if let Err(e) = self.detach_part(host, target) {
                    self.show_banner(e.to_string(), BannerKind::Warning);
                    host.request_redraw();
                }
            }
            CloseChoice::Close => self.close_part_now(host, target),
            CloseChoice::CloseAll | CloseChoice::Cancel => {}
        }
    }

    /// Closes a tab or a pane the person agreed to close: its programs
    /// end (a session window tells its daemon, which then asks nothing).
    fn close_part_now(&mut self, host: &mut dyn Host, target: CloseTarget) {
        // The window may have changed while the question was open.
        if self.closes_window(target) {
            self.close_window_action(host);
            return;
        }
        if self.session.is_none() {
            self.close_now(host, target);
            return;
        }
        let now = Instant::now();
        let intent = match target {
            CloseTarget::Pane(p) => crabitty_session_proto::intent::Intent::ClosePane {
                pane: super::model::wp(p),
                confirmed: true,
            },
            CloseTarget::Tab(t) => crabitty_session_proto::intent::Intent::CloseTab {
                tab: super::model::wt(t),
                confirmed: true,
            },
            _ => return,
        };
        self.session_intent(intent, now);
        host.request_redraw();
    }

    /// `detach_pane`, `detach_tab` and the Detach of their question: the
    /// pane or the tab becomes a session of its own and leaves the
    /// window, which opens no window for it; a toast says its name. The
    /// window's last pane or tab is the window's Detach. A refusal is a
    /// banner; `Err` only for a target that is neither.
    pub(super) fn detach_part(
        &mut self,
        host: &mut dyn Host,
        target: CloseTarget,
    ) -> Result<(), ActionError> {
        if part_of(target).is_none() {
            return Err(ActionError::Unavailable(
                "only a tab or a pane can be detached",
            ));
        }
        if self.closes_window(target) {
            if self.is_session() {
                if self.session.as_ref().is_some_and(|s| s.end.is_none()) {
                    self.keep_session(super::auto::Kept::Detached);
                }
                self.detach_session();
                host.close(None);
            } else {
                self.detach_window(host, None);
            }
            return Ok(());
        }
        if let Some(why) = self.part_detach_refusal(target) {
            self.show_banner(why, BannerKind::Warning);
            host.request_redraw();
            return Ok(());
        }
        let what = part_word(target);
        let refused = |w: &mut Self, host: &mut dyn Host, why: String| {
            w.show_banner(why, BannerKind::Warning);
            host.request_redraw();
        };
        if self.session.is_some() {
            match target {
                CloseTarget::Pane(p) => {
                    // The daemon does not name it after its folder: the
                    // name goes with the request, the next free one when
                    // it is taken.
                    let name = self.part_session_name(p);
                    let asked = self
                        .session
                        .as_ref()
                        .map(|s| s.link.break_pane(p, name.as_deref(), true));
                    match asked {
                        Some(Ok(call)) => {
                            self.closing.pane_calls.insert(call, p);
                        }
                        Some(Err(CallRefused::NotConnected)) => {
                            refused(self, host, NOT_CONNECTED.to_owned());
                        }
                        Some(Err(CallRefused::Unsupported)) | None => {
                            refused(self, host, PANE_OLDER.to_owned());
                        }
                    }
                }
                CloseTarget::Tab(t) => {
                    let focused = self.model.tab(t).map(|tab| tab.tree().focused());
                    let stem = focused
                        .and_then(|p| self.part_session_name(p))
                        .unwrap_or_else(|| crate::instance::session_stem(&self.config));
                    let asked = self
                        .session
                        .as_ref()
                        .is_some_and(|s| s.link.break_tab(t, &stem));
                    if asked {
                        self.closing.tab_breaks.insert(t);
                    } else {
                        refused(self, host, TAB_OLDER.to_owned());
                    }
                }
                _ => {}
            }
            host.request_redraw();
            return Ok(());
        }
        let (part, pane) = match target {
            CloseTarget::Pane(p) => (super::promote::Part::Pane(p), Some(p)),
            CloseTarget::Tab(t) => (
                super::promote::Part::Tab(t),
                self.model.tab(t).map(|tab| tab.tree().focused()),
            ),
            _ => return Ok(()),
        };
        let name = pane
            .and_then(|p| self.part_session_name(p))
            .map(|n| super::promote::free_name(&n, self.window_name()));
        if let Err(e) = self.handover_start_part(host, part, name) {
            let why = match e {
                ActionError::Unavailable(why) => why.to_owned(),
                e => e.to_string(),
            };
            refused(
                self,
                host,
                format!("This {what} cannot be detached: {why}."),
            );
        }
        Ok(())
    }

    /// A pane or a tab left as the session `name`: the toast that says so
    /// (a banner when toasts are off).
    pub(super) fn part_detached(&mut self, host: &mut dyn Host, name: &str, now: Instant) {
        let name = crate::notify::sanitize(name, 64);
        let alias = self.session.as_ref().and_then(|s| s.info.alias.clone());
        self.closing.last_detached = Some((name.clone(), alias));
        let said = format!("Detached as '{name}'. Find it in the overview.");
        if self.config.window.toasts {
            self.show_toast(host, said, now);
        } else {
            self.show_banner(said, BannerKind::Warning);
            host.request_redraw();
        }
    }

    /// The session the last detached pane or tab became, by name, and the
    /// SSH alias of its daemon (`None`: this computer's).
    #[must_use]
    pub fn last_detached(&self) -> Option<(&str, Option<&str>)> {
        self.closing
            .last_detached
            .as_ref()
            .map(|(n, a)| (n.as_str(), a.as_deref()))
    }

    /// "Go there" for the last detached pane or tab: a window attached to
    /// the session it became. `false` when nothing was detached.
    pub fn go_to_detached(&mut self, host: &mut dyn Host) -> bool {
        let Some((name, alias)) = self.closing.last_detached.clone() else {
            return false;
        };
        host.request_window(crate::instance::WindowRequest {
            session: Some(crate::launch::SessionWindow {
                host: alias,
                session: Some(name),
                new: false,
                ..crate::launch::SessionWindow::default()
            }),
            ..crate::instance::WindowRequest::default()
        });
        true
    }

    /// Whether `call` is a pane this window asked to leave its session.
    pub(super) fn pane_detach_awaited(&self, call: u32) -> bool {
        self.closing.pane_calls.contains_key(&call)
    }

    /// The daemon's answer to a pane that was to leave the session.
    pub(super) fn pane_detach_answered(
        &mut self,
        host: &mut dyn Host,
        call: u32,
        outcome: MoveOutcome,
        now: Instant,
    ) {
        self.closing.pane_calls.remove(&call);
        match outcome {
            MoveOutcome::Done { name, .. } => self.part_detached(host, &name, now),
            MoveOutcome::NeedsConfirm(why) | MoveOutcome::Refused { text: why, .. } => {
                self.show_banner(
                    format!("The pane could not be detached: {}.", sentence(&why)),
                    BannerKind::Warning,
                );
                host.request_redraw();
            }
        }
    }

    /// Whether `tab` is a tab this window asked to leave its session.
    pub(super) fn tab_detach_awaited(&self, tab: TabId) -> bool {
        self.closing.tab_breaks.contains(&tab)
    }

    /// The daemon's answer to a tab that was to leave the session: no
    /// window is opened for it.
    pub(super) fn tab_detach_answered(
        &mut self,
        host: &mut dyn Host,
        tab: TabId,
        result: Result<BrokenTab, String>,
        now: Instant,
    ) {
        self.closing.tab_breaks.remove(&tab);
        match result {
            Ok(b) => self.part_detached(host, &b.name, now),
            Err(why) => {
                self.show_banner(
                    format!("The tab could not be detached: {}.", sentence(&why)),
                    BannerKind::Warning,
                );
                host.request_redraw();
            }
        }
    }

    // ------------------------------------------------------------ close all

    /// `session_end_all` and the Close all answer: the confirmation that
    /// lists what ends. It opens at once; the local daemon's list follows.
    pub fn end_all_sessions(&mut self, host: &mut dyn Host) {
        if self.closing.all.is_some() || self.closing.ending_all.is_some() {
            return;
        }
        let windows = self.window_ends();
        let rx = self.start_summaries();
        let listed = rx.is_none().then(|| Ok(Vec::new()));
        let all = AllAsk {
            id: None,
            windows,
            listed,
            rx,
            until: Instant::now() + LIST_WAIT,
        };
        if all.rx.is_some() && !host.updates_open_dialogs() {
            host.schedule_wake(all.until);
            self.closing.all = Some(all);
            return;
        }
        self.show_all_question(host, all);
    }

    /// Shows the confirmation of Close all.
    fn show_all_question(&mut self, host: &mut dyn Host, mut all: AllAsk) {
        let id = self.next_prompt();
        let prompt = all.prompt();
        if host.ask_close_all(id, &prompt) {
            self.closes.insert(id, Pending::CloseWindow);
            self.closing.asked.insert(id, Asked::All);
            all.id = Some(id);
            self.closing.all = Some(all);
        } else {
            self.show_banner(NO_ALL_DIALOG.to_owned(), BannerKind::Warning);
            host.request_redraw();
        }
    }

    /// What Close all does with each window of this program, this one
    /// included.
    fn window_ends(&mut self) -> Vec<WindowEnd> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for w in self.overview_windows() {
            let mut programs: Vec<String> = Vec::new();
            for p in w.tabs.iter().flat_map(|t| &t.panes).filter(|p| !p.exited) {
                let name = crate::notify::sanitize(&p.program, 32);
                if !name.is_empty() && !programs.contains(&name) {
                    programs.push(name);
                }
            }
            let runs = runs_text(&programs, false);
            let wname = crate::notify::sanitize(&w.name, 64);
            let end = match &w.session {
                None => WindowEnd {
                    line: Some(SessionLine {
                        name: format!("window {wname}"),
                        runs,
                        place: "closes".into(),
                    }),
                    kept: None,
                    remote_session: false,
                    key: None,
                },
                Some(k) => {
                    let host = match &k.daemon {
                        // This computer's sessions are in the daemon's
                        // own list.
                        OverviewTarget::Local => continue,
                        OverviewTarget::Account(owner) => {
                            out.push(WindowEnd {
                                line: None,
                                kept: Some(format!(
                                    "{} of {}: another account's session is not ended. Its \
                                     window closes.",
                                    k.name,
                                    crate::notify::sanitize(owner, 64)
                                )),
                                remote_session: false,
                                key: None,
                            });
                            continue;
                        }
                        OverviewTarget::Ssh(a) => crate::notify::sanitize(a, 64),
                        OverviewTarget::Paired { name, .. } => crate::notify::sanitize(name, 64),
                    };
                    let key = format!("{host}\u{0}{}", k.name);
                    if !seen.insert(key.clone()) {
                        continue;
                    }
                    if k.read_only {
                        WindowEnd {
                            line: None,
                            kept: Some(format!(
                                "{} on {host}: this window is attached read-only, so the \
                                 session is not ended. Its window closes.",
                                k.name
                            )),
                            remote_session: false,
                            key: Some(key),
                        }
                    } else {
                        WindowEnd {
                            line: Some(SessionLine {
                                name: format!("{} on {host}", k.name),
                                runs,
                                place: "open in a window here".into(),
                            }),
                            kept: None,
                            remote_session: true,
                            key: Some(key),
                        }
                    }
                }
            };
            out.push(end);
        }
        out
    }

    /// The confirmation's list arrived (or it waited long enough): into
    /// the open dialog, or the confirmation that waited for it opens.
    fn all_wake(&mut self, host: &mut dyn Host, now: Instant) {
        let Some(all) = self.closing.all.as_mut() else {
            return;
        };
        let got = match all.rx.as_ref().map(Receiver::try_recv) {
            Some(Ok(r)) => Some(r),
            Some(Err(TryRecvError::Disconnected)) => Some(Err("the listing stopped".to_owned())),
            Some(Err(TryRecvError::Empty)) | None => None,
        };
        let late = all.id.is_none() && all.listed.is_none() && now >= all.until;
        match got {
            Some(r) => {
                all.rx = None;
                all.listed = Some(r);
            }
            None if late => {
                all.rx = None;
                all.listed = Some(Err(LIST_LATE.trim_end_matches('.').to_owned()));
            }
            None => return,
        }
        match all.id {
            Some(id) => {
                let prompt = all.prompt();
                host.update_close_all(id, &prompt);
            }
            None => {
                if let Some(all) = self.closing.all.take() {
                    self.show_all_question(host, all);
                }
            }
        }
    }

    /// The person answered the confirmation of Close all. On yes the local
    /// daemon's sessions end on a thread, then every window closes
    /// ([`Host::close_all_windows`]).
    pub fn answer_close_all(&mut self, host: &mut dyn Host, id: PromptId, yes: bool) {
        if !matches!(self.closing.asked.get(&id), Some(Asked::All)) {
            return;
        }
        self.closing.asked.remove(&id);
        self.closes.remove(&id);
        let all = self.closing.all.take();
        // Without a known list the button could not be pressed.
        if !yes || all.is_none_or(|a| a.prompt().count.is_none()) {
            return;
        }
        let Some(c) = connector() else {
            self.after_end_all(host, Ok(EndAll::default()));
            return;
        };
        let (tx, rx) = mpsc::channel();
        let waker = self.pane().waker().clone();
        let spawned = std::thread::Builder::new()
            .name("end-all".into())
            .spawn(move || {
                let _ = tx.send(c.kill_all(None));
                waker.wake();
            });
        if spawned.is_err() {
            self.after_end_all(host, Err("the system refused a new thread".to_owned()));
            return;
        }
        self.closing.ending_all = Some(rx);
        self.banner = Some(Banner {
            text: ENDING_ALL.into(),
            until: None,
        });
        host.request_redraw();
    }

    /// What ending the local daemon's sessions came to.
    fn end_all_wake(&mut self, host: &mut dyn Host) {
        let r = match self.closing.ending_all.as_ref().map(Receiver::try_recv) {
            Some(Ok(r)) => r,
            Some(Err(TryRecvError::Disconnected)) => Err("it stopped before it was done".into()),
            Some(Err(TryRecvError::Empty)) | None => return,
        };
        self.closing.ending_all = None;
        self.after_end_all(host, r);
    }

    /// Every window closes, unless something could not be ended: then one
    /// dialog says what and why, and closing every window is the
    /// person's word.
    fn after_end_all(&mut self, host: &mut dyn Host, r: Result<EndAll, String>) {
        if self.banner.as_ref().is_some_and(|b| b.text == ENDING_ALL) {
            self.banner = None;
        }
        let left = leftover_lines(&r);
        if left.is_empty() {
            self.close_everything(host);
            return;
        }
        let request = ConfirmRequest {
            title: "Some sessions are still running".into(),
            detail: format!(
                "{}\n\nEvery other session was ended. Close every window all the same?",
                left.join("\n")
            ),
            accept: "Close all windows".into(),
            destructive: true,
        };
        let id = self.next_prompt();
        if host.confirm(id, &request) {
            self.closes.insert(id, Pending::CloseWindow);
            self.closing.asked.insert(id, Asked::Leftover);
        } else {
            self.show_banner(left.join(" "), BannerKind::Error);
            host.request_redraw();
        }
    }

    /// The answer to a yes/no question of closing ([`Host::confirm`]):
    /// what Close all could not end; yes closes every window.
    pub(super) fn close_confirm_answered(&mut self, host: &mut dyn Host, id: PromptId, yes: bool) {
        if matches!(self.closing.asked.remove(&id), Some(Asked::Leftover)) && yes {
            self.close_everything(host);
        }
    }

    /// Every window of this program closes as Close all closes it.
    fn close_everything(&mut self, host: &mut dyn Host) {
        if !host.close_all_windows() {
            self.close_for_end_all(host);
        }
    }

    /// This window's part of Close all, after the local daemon's sessions
    /// were ended: a session window ends its session wherever it runs
    /// when it may (and lets go of it otherwise) and closes; a plain
    /// window's programs end.
    pub fn close_for_end_all(&mut self, host: &mut dyn Host) {
        if self.is_session() {
            if self.session_can_end() && !self.closing.ending {
                self.end_session(host);
            } else {
                self.detach_session();
                host.close(None);
            }
        } else {
            self.close_now(host, CloseTarget::Window);
        }
    }

    /// Waits until the lists the open questions wait for have arrived and
    /// takes them in (tests: the list comes from a thread).
    #[cfg(test)]
    pub(super) fn settle_close_lists(&mut self, host: &mut dyn Host) {
        let wait = Duration::from_secs(10);
        if let Some(rx) = self.closing.others.take() {
            let r = rx
                .recv_timeout(wait)
                .unwrap_or_else(|_| Err("no answer".into()));
            let (tx, rx) = mpsc::channel();
            let _ = tx.send(r);
            self.closing.others = Some(rx);
        }
        if let Some(all) = self.closing.all.as_mut()
            && let Some(rx) = all.rx.take()
        {
            let r = rx
                .recv_timeout(wait)
                .unwrap_or_else(|_| Err("no answer".into()));
            let (tx, rx) = mpsc::channel();
            let _ = tx.send(r);
            all.rx = Some(rx);
        }
        if let Some(rx) = self.closing.ending_all.take() {
            let r = rx
                .recv_timeout(wait)
                .unwrap_or_else(|_| Err("no answer".into()));
            let (tx, rx) = mpsc::channel();
            let _ = tx.send(r);
            self.closing.ending_all = Some(rx);
        }
        self.close_wake(host);
    }
}

impl AllAsk {
    /// The confirmation as it reads now.
    fn prompt(&self) -> CloseAllPrompt {
        let mut ending: Vec<SessionLine> = Vec::new();
        let mut kept: Vec<String> = Vec::new();
        let mut count = None;
        let remote = self.windows.iter().filter(|w| w.remote_session).count();
        let list = match &self.listed {
            None => SessionList::Looking,
            Some(Err(e)) => SessionList::Failed(format!(
                "The sessions on this computer could not be listed: {}.",
                sentence(e)
            )),
            Some(Ok(list)) => {
                ending.extend(list.iter().map(summary_line));
                count = Some(list.len() + remote);
                SessionList::Listed(Vec::new())
            }
        };
        for w in &self.windows {
            if let Some(l) = &w.line {
                ending.push(l.clone());
            }
            if let Some(k) = &w.kept {
                kept.push(k.clone());
            }
        }
        kept.push(
            "Sessions on other computers that no window here shows are not touched.".to_owned(),
        );
        let ending = match list {
            SessionList::Listed(_) => SessionList::Listed(ending),
            other => other,
        };
        let (tick, accept) = match count {
            None => (
                "I understand that every session and what runs in it will end".to_owned(),
                "End all sessions".to_owned(),
            ),
            Some(1) => (
                "I understand that 1 session and what runs in it will end".to_owned(),
                "End 1 session".to_owned(),
            ),
            Some(n) => (
                format!("I understand that {n} sessions and what runs in them will end"),
                format!("End all {n} sessions"),
            ),
        };
        CloseAllPrompt {
            title: "End all sessions?".into(),
            detail: "Every session ends with the programs that run in it, and every window of \
                     this program closes. Programs in windows that are not sessions end too."
                .into(),
            ending,
            kept,
            count,
            tick,
            accept,
            cancel: "Cancel".into(),
        }
    }
}

/// The way to the daemons the questions list. Tests give their own for
/// their thread and never reach the process's.
fn connector() -> Option<Arc<dyn SessionConnector>> {
    #[cfg(test)]
    {
        TEST_CONNECTOR.with(|c| c.borrow().clone())
    }
    #[cfg(not(test))]
    {
        crate::instance::session_connector()
    }
}

#[cfg(test)]
thread_local! {
    /// The connector of this test thread ([`connector`]).
    pub(super) static TEST_CONNECTOR: std::cell::RefCell<Option<Arc<dyn SessionConnector>>> =
        const { std::cell::RefCell::new(None) };
}

/// "pane" or "tab".
fn part_word(target: CloseTarget) -> &'static str {
    match target {
        CloseTarget::Pane(_) => "pane",
        _ => "tab",
    }
}

/// The hand-over's part for a pane or a tab; `None` for anything else.
fn part_of(target: CloseTarget) -> Option<super::promote::Part> {
    match target {
        CloseTarget::Pane(p) => Some(super::promote::Part::Pane(p)),
        CloseTarget::Tab(t) => Some(super::promote::Part::Tab(t)),
        _ => None,
    }
}

/// A reason from elsewhere, cleaned, for the middle of a sentence.
fn sentence(why: &str) -> String {
    super::strip_controls(why.trim())
        .trim_end_matches('.')
        .to_owned()
}

/// "runs vim, cargo and 2 more", "a program is running", "nothing is
/// running".
fn runs_text(programs: &[String], running: bool) -> String {
    if programs.is_empty() {
        return if running {
            "a program is running".into()
        } else {
            "nothing is running".into()
        };
    }
    let shown: Vec<&str> = programs.iter().take(NAMED).map(String::as_str).collect();
    let more = programs.len().saturating_sub(NAMED);
    let mut out = format!("runs {}", shown.join(", "));
    if more > 0 {
        out.push_str(&format!(" and {more} more"));
    }
    out
}

/// Where a session is, from what its daemon says of who shows it.
fn place_text(s: &SessionSummary) -> String {
    let Some(views) = &s.views else {
        return match s.info.clients {
            0 => "detached".into(),
            1 => "attached in 1 place".into(),
            n => format!("attached in {n} places"),
        };
    };
    let me = crate::session::process_tag();
    let (mut here, mut windows, mut terminals, mut phones, mut accounts) = (0, 0, 0, 0, 0);
    for v in views.iter().filter(|v| v.connected) {
        if v.who == RosterWho::Account {
            accounts += 1;
            continue;
        }
        match v.kind {
            ClientKind::Gui if v.process == Some(me) => here += 1,
            ClientKind::Gui => windows += 1,
            ClientKind::Tui => terminals += 1,
            ClientKind::Mobile => phones += 1,
            _ => {}
        }
    }
    let mut parts: Vec<String> = Vec::new();
    let some = |n: usize, one: &str, many: String| if n == 1 { one.to_owned() } else { many };
    if here > 0 {
        parts.push(some(
            here,
            "open in a window here",
            format!("open in {here} windows here"),
        ));
    }
    if windows > 0 {
        parts.push(some(
            windows,
            "open in a window of another program",
            format!("open in {windows} windows of other programs"),
        ));
    }
    if terminals > 0 {
        parts.push(some(
            terminals,
            "open in a terminal",
            format!("open in {terminals} terminals"),
        ));
    }
    if phones > 0 {
        parts.push(some(
            phones,
            "open on a phone",
            format!("open on {phones} phones"),
        ));
    }
    if accounts > 0 {
        parts.push(some(
            accounts,
            "another account is attached",
            format!("{accounts} other accounts are attached"),
        ));
    }
    if parts.is_empty() {
        "detached".into()
    } else {
        parts.join(", ")
    }
}

/// One listed session as a question shows it.
fn summary_line(s: &SessionSummary) -> SessionLine {
    let mut programs: Vec<String> = Vec::new();
    for p in &s.programs {
        let p = crate::notify::sanitize(p, 32);
        if !p.is_empty() && !programs.contains(&p) {
            programs.push(p);
        }
    }
    SessionLine {
        name: crate::notify::sanitize(&s.info.name, 64),
        runs: runs_text(&programs, s.info.running),
        place: place_text(s),
    }
}

/// What Close all could not end, one line each with the reason.
fn leftover_lines(r: &Result<EndAll, String>) -> Vec<String> {
    let e = match r {
        Ok(e) => e,
        Err(why) => {
            return vec![format!(
                "The sessions on this computer could not be ended: {}.",
                sentence(why)
            )];
        }
    };
    let mut out = Vec::new();
    for (info, why) in &e.refused {
        out.push(format!(
            "{}: {}.",
            crate::notify::sanitize(&info.name, 64),
            sentence(why)
        ));
    }
    for info in &e.appeared {
        out.push(format!(
            "{}: it was started while the others were being ended, so it was left running.",
            crate::notify::sanitize(&info.name, 64)
        ));
    }
    out
}

#[cfg(test)]
#[path = "close_tests.rs"]
mod tests;
