//! The approval prompt of a session window (session-control 6.3 step 3;
//! the rules are `crate::session::approval`'s): a request from the link
//! opens it through [`Host::show_approval`], the person's keys reach it
//! instead of the pane, the shell reports clicks and what its view of the
//! text shows, and the answer goes back on the same link once.
//!
//! What the window adds to the pure state:
//! - who is never asked: a guest window, a read-only attachment, a window
//!   whose link ended, a shell without the prompt, and any request that
//!   does not say all it asks (a token request without the name the
//!   program gave, or whose bytes do not decode, is neither shown nor
//!   answered);
//! - while it is open, keys, input-method text, clicks, the wheel and paste
//!   do not reach the panes (a key press that answers it does not reach the
//!   pane on its release either);
//! - the pane the request names is marked on the screen;
//! - closing the window, or detaching it, denies; a prompt the daemon
//!   closed, or one of a link that ended, goes away with one quiet line.

use std::time::Instant;

use crabitty_render::{ChromeItem, RectKind};
use crabitty_session_proto::control::{ApprovalChoice, ApprovalEnd};
use crabitty_vt_core::input::{Key, KeyEventKind, Modifiers, NamedKey};

use super::{BannerKind, TerminalWindow};
use crate::chrome::ChromeColors;
use crate::input::{ImeEvent, MouseInputKind};
use crate::session::approval::{
    ApprovalModel, ApprovalState, Control, Fit, Outcome, PromptKey, closed_line, is_shown,
};
use crate::session::{ApprovalPrompt, ClientAnswer, Role};
use crate::{Host, InputEvent};

/// The window's side of the prompt.
#[derive(Debug, Default)]
pub(super) struct ApprovalUi {
    /// The open prompt and what the shell was last given to draw.
    open: Option<(ApprovalState, ApprovalModel)>,
    /// The prompt went away where no host was at hand (a detach): the
    /// shell's is taken away on the next wake.
    hide: bool,
}

impl TerminalWindow {
    /// The open approval prompt, if any.
    pub fn approval(&self) -> Option<&ApprovalState> {
        self.approval.open.as_ref().map(|(s, _)| s)
    }

    /// What the shell was last given to draw for the open approval prompt.
    pub fn approval_model(&self) -> Option<&ApprovalModel> {
        self.approval.open.as_ref().map(|(_, m)| m)
    }

    /// The person clicked `control` of the prompt `id` at `now`.
    pub fn approval_click(&mut self, host: &mut dyn Host, id: u64, control: Control, now: Instant) {
        let Some((st, _)) = self.approval.open.as_mut().filter(|(s, _)| s.id() == id) else {
            return;
        };
        let out = st.click(control, now);
        self.approval_outcome(host, out, now);
    }

    /// What the shell's view of the text of prompt `id` shows now.
    pub fn approval_view(&mut self, host: &mut dyn Host, id: u64, fit: Fit, now: Instant) {
        let Some((st, _)) = self.approval.open.as_mut().filter(|(s, _)| s.id() == id) else {
            return;
        };
        let out = st.view(fit);
        self.approval_outcome(host, out, now);
    }

    /// A request from the link (`SessionUpdate::Approval`). Returns
    /// whether to redraw (the pane's mark).
    pub(super) fn approval_arrived(
        &mut self,
        host: &mut dyn Host,
        prompt: ApprovalPrompt,
        now: Instant,
    ) -> bool {
        let Some(s) = self.session.as_ref() else {
            return false;
        };
        // Nothing a window could allow, another account's session, an
        // attachment that may not write, a link that ended, a connection
        // that is no admin: not shown, not answered. One at a time.
        if !is_shown(&prompt)
            || s.link.guest_of().is_some()
            || s.info.role != Role::ReadWrite
            || s.end.is_some()
            || !s.link.admin()
            || self.approval.open.is_some()
        {
            return false;
        }
        let state = ApprovalState::new(prompt, now, self.focused);
        let model = self.approval_model_of(&state, now);
        if !host.show_approval(&model) {
            // A shell without the prompt never offered to show one.
            return false;
        }
        self.approval.hide = false;
        if let Some(at) = state.next_change(now) {
            host.schedule_wake(at);
        }
        self.approval.open = Some((state, model));
        true
    }

    /// The daemon closed the prompt `id` (`None`: the link lost the
    /// connection it was shown on).
    pub(super) fn approval_closed(
        &mut self,
        host: &mut dyn Host,
        id: u64,
        why: Option<ApprovalEnd>,
        now: Instant,
    ) -> bool {
        if self.approval().is_none_or(|s| s.id() != id) {
            return false;
        }
        self.approval.open = None;
        host.close_approval();
        if why != Some(ApprovalEnd::Answered) {
            self.approval_line(host, closed_line(why), now);
        }
        true
    }

    /// The link ended (detached, the session ended, closed): an open
    /// prompt goes, unanswered (there is nobody to answer).
    pub(super) fn approval_link_ended(&mut self, host: &mut dyn Host, now: Instant) {
        if self.approval.open.take().is_some() {
            host.close_approval();
            self.approval_line(host, closed_line(Some(ApprovalEnd::Ended)), now);
        }
    }

    /// The window detaches or closes: an open prompt is denied on the
    /// link, before the link goes.
    pub(super) fn approval_deny_on_close(&mut self) {
        let Some((mut st, _)) = self.approval.open.take() else {
            return;
        };
        self.approval.hide = true;
        if let (Some(choice), Some(s)) = (st.close(), self.session.as_ref()) {
            s.link.answer(ClientAnswer::Approval {
                id: st.id(),
                choice,
            });
        }
    }

    /// Routes `event` while a prompt is open. Returns whether it was
    /// taken (it then reaches nothing else). Focus goes on to the window
    /// as well.
    pub(super) fn approval_input(
        &mut self,
        host: &mut dyn Host,
        event: &InputEvent,
        now: Instant,
    ) -> bool {
        let Some((st, _)) = self.approval.open.as_mut() else {
            return false;
        };
        let out = match event {
            InputEvent::Key(k) => {
                let ev = &k.event;
                if ev.kind == KeyEventKind::Release {
                    // Its press went to the prompt, or it was held when the
                    // prompt opened: neither reaches the pane.
                    self.consumed_keys.remove(&ev.key);
                    return true;
                }
                self.consumed_keys.insert(ev.key);
                st.key(prompt_key(ev.key, ev.mods), now)
            }
            // Text from an input method is typing meant for a pane.
            InputEvent::Ime(ImeEvent::Commit(_)) => st.key(PromptKey::Other, now),
            InputEvent::Ime(_) => Outcome::Ignored,
            InputEvent::Mouse(m) => match m.kind {
                MouseInputKind::Press(_) => st.click(Control::Elsewhere, now),
                _ => Outcome::Ignored,
            },
            InputEvent::Scroll(_) => Outcome::Ignored,
            InputEvent::Focus(f) => {
                let out = st.focus(*f, now);
                self.approval_outcome(host, out, now);
                return false;
            }
        };
        self.approval_outcome(host, out, now);
        true
    }

    /// On every wake: the pauses that ended, the pane's mark, a prompt
    /// taken away without a host. Returns whether to redraw.
    pub(super) fn approval_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        if std::mem::take(&mut self.approval.hide) && self.approval.open.is_none() {
            host.close_approval();
            return true;
        }
        self.approval_refresh(host, now)
    }

    /// The mark of the pane a prompt names: a frame around it, drawn over
    /// everything in the content area.
    pub(super) fn approval_items(&self) -> Vec<ChromeItem> {
        let Some(pane) = self.approval().and_then(|s| s.prompt().pane) else {
            return Vec::new();
        };
        let Some((_, r)) = self.visible_rects().into_iter().find(|(p, _)| *p == pane) else {
            return Vec::new();
        };
        let colors = ChromeColors::from_config(&self.config.colors);
        let scale = self.renderer.geometry().surface.scale.0;
        let border = (3.0 * scale).round().max(2.0);
        vec![ChromeItem::Rect {
            rect: r.map(|v| v as f32),
            color: colors.warning,
            kind: RectKind::Hollow,
            border,
        }]
    }

    /// What the shell draws for `st` at `now`: the pane's mark as it is,
    /// the text in the terminal's font.
    fn approval_model_of(&self, st: &ApprovalState, now: Instant) -> ApprovalModel {
        let mut m = st.model(now, self.approval_pane_marked(st));
        m.font = self.config.font.family.first().cloned();
        m
    }

    fn approval_pane_marked(&self, st: &ApprovalState) -> bool {
        st.prompt()
            .pane
            .is_some_and(|p| self.visible_rects().iter().any(|(v, _)| *v == p))
    }

    /// Gives the shell the prompt again when it changed; schedules the
    /// next pause's end. Returns whether the prompt changed.
    fn approval_refresh(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        let Some((st, _)) = self.approval.open.as_ref() else {
            return false;
        };
        let model = self.approval_model_of(st, now);
        let next = st.next_change(now);
        let Some((_, shown)) = self.approval.open.as_mut() else {
            return false;
        };
        if let Some(at) = next {
            host.schedule_wake(at);
        }
        if *shown == model {
            return false;
        }
        host.show_approval(&model);
        *shown = model;
        true
    }

    fn approval_outcome(&mut self, host: &mut dyn Host, out: Outcome, now: Instant) {
        match out {
            Outcome::Ignored => {}
            Outcome::Changed => {
                self.approval_refresh(host, now);
            }
            Outcome::Answer(choice) => self.approval_answer(host, choice),
        }
    }

    /// The person answered: the answer goes on the link once, and the
    /// prompt goes.
    fn approval_answer(&mut self, host: &mut dyn Host, choice: ApprovalChoice) {
        let Some((st, _)) = self.approval.open.take() else {
            return;
        };
        if let Some(s) = self.session.as_ref() {
            s.link.answer(ClientAnswer::Approval {
                id: st.id(),
                choice,
            });
        }
        host.close_approval();
        host.request_redraw();
    }

    /// The one quiet line: a toast, or a short banner when toasts are off.
    fn approval_line(&mut self, host: &mut dyn Host, line: &str, now: Instant) {
        if self.config.window.toasts {
            self.show_toast(host, line.to_owned(), now);
        } else {
            self.show_banner(line.to_owned(), BannerKind::Warning);
            host.request_redraw();
        }
    }
}

/// A key press as the prompt reads it: a character only with no modifier
/// held (the lock keys do not count).
fn prompt_key(key: Key, mods: Modifiers) -> PromptKey {
    let held = [
        Modifiers::SHIFT,
        Modifiers::ALT,
        Modifiers::CTRL,
        Modifiers::SUPER,
        Modifiers::HYPER,
        Modifiers::META,
    ]
    .into_iter()
    .any(|m| mods.contains(m));
    match key {
        Key::Named(NamedKey::Enter) => PromptKey::Enter,
        Key::Named(NamedKey::Escape) => PromptKey::Escape,
        Key::Char(c) if !held => PromptKey::Char(c),
        _ => PromptKey::Other,
    }
}
