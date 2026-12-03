//! Closing a whole window: what happens to its programs.
//!
//! `sessions.on_close` decides. `ask` shows one question with three
//! answers when something runs in the window: Detach keeps the programs
//! running in a session (a plain window is handed to the session daemon
//! first, under a name taken from its folder that the person may change;
//! a session window just lets go of its session), Close ends them (a
//! session window ends its session), Cancel does nothing. A tick box
//! stores the answer in the key. When nothing runs a plain window ends
//! and a session window lets go, without a question; a session window
//! asks when the daemon has not said whether something runs.
//! `detach` and `close` act without a question, and only where the
//! question would have been about something running: with `detach` a
//! plain window where nothing runs ends as it would with `ask`, and with
//! `close` a session window where nothing is known to run lets go of its
//! session. A stored answer never asks, `tabs.confirm_close = "always"`
//! or not.
//!
//! Everything that decides is here, so that both shells only show the
//! question: [`TerminalWindow::close_step`] says what a close request
//! does, [`prompt`] writes the text, and [`quit_plan`] turns the windows
//! of an application that quits into at most one question for all of
//! them.
//!
//! Closing a tab or a pane does not come through here
//! (`tabs.confirm_close`), nor does a window whose last program exits.
//! A plain window that cannot be handed over (no session daemon, a pane
//! that is not a local program, any platform but Linux) keeps the
//! confirmation it always had.

use crabitty_config::edit::Edit;
use crabitty_config::model::{ConfirmClose, OnClose, OnIdleClose};

use super::{Banner, BannerKind, CloseTarget, Pending, TerminalWindow};
use crate::action::ActionError;
use crate::session::ConnectionState;
use crate::{CloseAnswer, CloseChoice, ClosePrompt, ConfirmRequest, Host, PromptId};

/// Names a question lists before it says "and N more".
const NAMED: usize = 3;

pub(super) const ENDING: &str = "Ending the session\u{2026}";

/// The session name rule, as the name field shows it.
pub(super) const NAME_RULE: &str = "A session name is 1 to 64 letters, digits, '.', '_' or '-'.";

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
    /// The yes/no confirmation of a window that cannot be detached.
    Confirm,
    /// A hand-over runs: the window closes when the session is made.
    Wait,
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
}

/// What an application that quits asks, once for all its windows.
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
    let (title, detail) = match windows {
        [w] if w.session => (
            "Close this window?".to_owned(),
            format!(
                "This window shows the session {}. Detach leaves the session running. {} \
                 Close ends the session and every program in it.",
                w.name,
                come_back(&w.attach)
            ),
        ),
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
        ),
        _ => return several(windows, &[]),
    };
    ClosePrompt {
        title,
        detail,
        detach: "Detach".into(),
        close: "Close".into(),
        remember: "Do not ask again".into(),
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
        remember: "Do not ask again".into(),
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
            // A session that is the window's own only (it came with the
            // window because new windows are kept running) where nothing
            // runs: `sessions.on_idle_close` decides. Under `on_close =
            // "ask"`, `tabs.confirm_close = "always"` still asks.
            if let Some(idle) = self.idle_close() {
                return match idle {
                    _ if policy == OnClose::Ask && self.always_asks() => Step::Ask,
                    OnIdleClose::End => Step::EndSession,
                    OnIdleClose::Keep => Step::Leave,
                    OnIdleClose::Ask => Step::Ask,
                };
            }
            return match policy {
                // Asked when something runs or it is not known.
                OnClose::Ask if self.always_asks() || self.session_runs() != Some(false) => {
                    Step::Ask
                }
                // The stored answer acts only where something runs or
                // that is not known: an idle session keeps running.
                OnClose::Close if self.session_runs() != Some(false) => Step::EndSession,
                OnClose::Ask | OnClose::Detach | OnClose::Close => Step::Leave,
            };
        }
        if self.handover_transfers() {
            return Step::Wait;
        }
        if !(self.has_live_program() && self.handover_ready()) {
            // Nothing to keep, or no way to keep it: what closing a
            // window always did, whatever the key says. `close` answers
            // the question between Detach and Close, and that question
            // does not exist here; it must not also switch off
            // `tabs.confirm_close` on a platform that never detaches.
            return if self.needs_confirmation(CloseTarget::Window) {
                Step::Confirm
            } else {
                Step::End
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
        CloseState {
            step,
            session,
            detaches: session || matches!(step, Step::Wait) || (live && self.handover_ready()),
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
        }
    }

    /// A request to close the whole window (the title bar's button,
    /// `close_window`). `true`: it closes now and the caller closes it;
    /// `false`: a question is open or the window closes later by itself
    /// ([`Host::close`]).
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
                if self.closes.values().any(|p| *p == Pending::CloseWindow) {
                    // The question is already open.
                    return false;
                }
                let id = PromptId(self.next_token);
                self.next_token += 1;
                let prompt = prompt(&[self.close_state()], !self.is_session());
                if host.ask_close(id, &prompt) {
                    self.closes.insert(id, Pending::CloseWindow);
                    return false;
                }
                // A shell without the question: what closing did before
                // it existed.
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
        }
    }

    /// The user answered the question of [`Host::ask_close`].
    pub fn answer_close(&mut self, host: &mut dyn Host, id: PromptId, answer: CloseAnswer) {
        if self.closes.get(&id) != Some(&Pending::CloseWindow) {
            return;
        }
        self.closes.remove(&id);
        if answer.choice == CloseChoice::Cancel {
            return;
        }
        // The name field's text: refused when it breaks the rule (the
        // shell should not have let it through), else the next free one.
        let name = match answer.name.as_deref().map(str::trim) {
            Some(n) if answer.choice == CloseChoice::Detach && !self.is_session() => {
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
        if answer.remember && !self.remember_close(host, answer.choice) {
            return;
        }
        match answer.choice {
            CloseChoice::Detach if self.is_session() => {
                self.keep_session(super::auto::Kept::Detached);
                self.detach_session();
                host.close(None);
            }
            CloseChoice::Detach => self.detach_window(host, name),
            CloseChoice::Close => self.end_window(host),
            CloseChoice::Cancel => {}
        }
    }

    /// Stores an answer in `sessions.on_close` of the user's config file,
    /// the way the settings screen writes a key. `false`: it could not be
    /// stored; a banner says why and the window should stay, so that the
    /// banner is seen.
    pub fn remember_close(&mut self, host: &mut dyn Host, choice: CloseChoice) -> bool {
        let (value, policy) = match choice {
            CloseChoice::Detach => ("detach", OnClose::Detach),
            CloseChoice::Close => ("close", OnClose::Close),
            CloseChoice::Cancel => return true,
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
    /// programs end, as the question said.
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
            c => c,
        };
        if choice != Some(CloseChoice::Cancel) {
            // Before anything closes: the windows open now are what the
            // next start brings back.
            self.record_quitting();
        }
        match choice {
            Some(CloseChoice::Cancel) => {}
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

    /// After the session's updates were read: a window that waits for
    /// its session to end closes once the link says it is over.
    pub(super) fn close_wake(&mut self, host: &mut dyn Host) {
        if self.closing.ending && self.session.as_ref().is_none_or(|s| s.end.is_some()) {
            self.closing.ending = false;
            self.detach_session();
            host.close(None);
        }
    }
}

#[cfg(test)]
#[path = "close_tests.rs"]
mod tests;
