//! The programs that control a session window's session through the
//! control API (session-control 4.4): the mark in the strip beside the
//! sharing pill while the daemon's list is not empty and for
//! [`crate::calm::HOLD`] after (the hold: a program that reads a pane for
//! a moment every few seconds is one steady mark), the list, and the
//! "Disconnect" action for a window that may manage the session.
//!
//! The mark shows a plug and the most programs attached at once during the
//! hold; "can type", in the warning tone, when one of them could. With
//! `tabs.status_pills = "words"` it says "read by a program" while none
//! can type and "controlled by a program · can type" when one can. Its
//! tooltip and its list say who is attached now.
//!
//! The list is reached from the mark, from the palette's
//! "Sessions: Programs in Control…" and from the session picker of a
//! session window. It is a pick list of the core's own, one line per
//! program ([`row_text`]); the window keeps the control ids of the rows as
//! they were when the list opened, so a list that changes while it is
//! open can never make a pick reach another program: the id sent is the
//! id of the row the person picked, and a program that has gone meanwhile
//! is answered "not found" by the daemon. A pick asks first, then sends
//! `ControlKick`; only the daemon's answer counts.
//!
//! No toast for every change (the list changes with every write); one
//! quiet toast when the list goes from empty to not empty on one's own
//! session, never for the list that arrives with the attach.

use std::time::{Duration, Instant};

use crabitty_render::ChromeIcon;

use super::{BannerKind, Pending, TerminalWindow};
use crate::Host;
use crate::calm::PillKey;
use crate::chrome::{PillIcon, StatusChrome};
use crate::palette::Palette;
use crate::plugins::Tone;
use crate::session::controls::{
    DISCONNECT_DETAIL, KickShown, KickStanding, kick_refusal, mark_words, may_type, row_text,
};
use crate::session::{ControlMember, KickOutcome};
use crate::shown_time::ShownZone;
use crate::status_bar::count_text;

/// The prompt id of the list's pick list (the session picker's is 1).
pub(super) const PROGRAMS: u64 = 2;

/// The toast that programs began to control the session is said only
/// when none did during this long before (a script that connects in a
/// loop, or a tool that looks at every session at once, would otherwise
/// say it again and again). The mark always shows the list as it is.
pub(super) const TOAST_QUIET: Duration = Duration::from_secs(10 * 60);

/// Most lines the mark's tooltip shows.
const TOOLTIP_LINES: usize = 8;

/// The list's header for a window that may disconnect programs.
pub(super) const HEADER_MANAGE: &str =
    "Programs controlling this session (pick one to disconnect it)";
/// The list's header for any other window.
pub(super) const HEADER_VIEW: &str =
    "Programs controlling this session (this window may not disconnect them)";
/// After a disconnect the daemon carried out.
pub(super) const DISCONNECTED: &str = "The program was disconnected";

/// What the list says when no program is attached now (the mark may
/// still be held).
pub(super) const NONE_ATTACHED: &str = "No program is attached to this session now.";

/// The mark's tooltip while it is held and no program is attached.
pub(super) const HELD_TOOLTIP: &str = "No program is attached now. The last one left a moment ago.";

/// What the list remembers while it is open.
#[derive(Debug)]
pub(super) struct ProgramsUi {
    /// The control id and the line of each row, as they were when the
    /// list opened.
    rows: Vec<(u64, String)>,
    /// The zone the rows' times are shown in: the machine's own.
    pub(super) zone: ShownZone,
}

impl Default for ProgramsUi {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            zone: ShownZone::machine(),
        }
    }
}

impl TerminalWindow {
    /// The programs that control this window's session now; empty for a
    /// plain window, a guest window, and a link that has ended.
    pub(super) fn controls(&self) -> &[ControlMember] {
        match &self.session {
            Some(s) if s.end.is_none() && s.link.guest_of().is_none() => &s.controls,
            _ => &[],
        }
    }

    /// The mark, while programs are attached to the session and for the
    /// hold after the last one left ([`crate::calm::ProgramsHold`]).
    pub(super) fn controls_mark(&self) -> Option<StatusChrome> {
        let held = self.calm.held?;
        let text = if self.icons() {
            count_text(held.count, held.can_type)
        } else {
            mark_words(held.count, held.can_type)
        };
        Some(StatusChrome {
            text,
            tone: if held.can_type {
                Tone::Warning
            } else {
                Tone::Accent
            },
            icon: Some(PillIcon::plain(ChromeIcon::Plug)),
            right: false,
            priority: i16::MAX - 2,
            clickable: true,
            width: crate::chrome::StatusWidth::Plugin,
            key: Some(PillKey::Programs),
            min_width: 0,
        })
    }

    /// Whether the strip shows the mark now: the strip is visible and its
    /// status area holds the mark (what a shell's end-to-end test reads).
    pub fn shows_controls_mark(&self) -> bool {
        let model = self.chrome_model();
        model.visible
            && self.controls_mark().is_some()
            && model
                .status
                .iter()
                .any(|s| s.key == Some(PillKey::Programs))
    }

    /// Whether the status item at `index` is the mark.
    pub(super) fn is_controls_mark(&self, index: usize) -> bool {
        self.controls_mark().is_some() && index == self.session_status().len() - 1
    }

    /// The mark's tooltip: who is attached now in a sentence ("read by"
    /// while none of them can type, "controlled by" when one can), then
    /// the first lines of the list; while the mark is held with nobody
    /// attached, a sentence that says so.
    pub(super) fn controls_tooltip(&self, index: usize) -> Option<String> {
        if !self.is_controls_mark(index) {
            return None;
        }
        let list = self.controls();
        if list.is_empty() {
            return Some(HELD_TOOLTIP.to_owned());
        }
        let n = list.len();
        let head = match (n, list.iter().any(may_type)) {
            (1, false) => "Read by 1 program.".to_owned(),
            (n, false) => format!("Read by {n} programs."),
            (1, true) => "Controlled by 1 program, which can type.".to_owned(),
            (n, true) => format!("Controlled by {n} programs, and at least one can type."),
        };
        let zone = &self.programs_ui.zone;
        let mut lines: Vec<String> = std::iter::once(head)
            .chain(list.iter().take(TOOLTIP_LINES).map(|m| row_text(m, zone)))
            .collect();
        if list.len() > TOOLTIP_LINES {
            lines.push(format!("and {} more", list.len() - TOOLTIP_LINES));
        }
        Some(lines.join("\n"))
    }

    /// A click on the status item at `index`: the mark opens the list.
    /// `false` when it was not the mark.
    pub(super) fn controls_clicked(&mut self, host: &mut dyn Host, index: usize) -> bool {
        if !self.is_controls_mark(index) {
            return false;
        }
        self.open_programs(host);
        true
    }

    /// Opens the list (`open_palette:session_programs`, the mark, the
    /// session picker's row).
    pub(super) fn open_programs(&mut self, host: &mut dyn Host) {
        if self.session.is_none() {
            self.show_banner(
                "This window is not attached to a session.".into(),
                BannerKind::Warning,
            );
            host.request_redraw();
            return;
        }
        let rows: Vec<(u64, String)> = self
            .controls()
            .iter()
            .map(|m| (m.control, row_text(m, &self.programs_ui.zone)))
            .collect();
        if rows.is_empty() {
            self.show_banner(NONE_ATTACHED.into(), BannerKind::Warning);
            host.request_redraw();
            return;
        }
        let header = if self.may_disconnect() {
            HEADER_MANAGE
        } else {
            HEADER_VIEW
        };
        let titles: Vec<(String, String)> = rows
            .iter()
            .map(|(_, line)| (line.clone(), String::new()))
            .collect();
        self.programs_ui.rows = rows;
        self.palette = Some(super::PaletteState {
            palette: Palette::core_pick(header, PROGRAMS, &titles),
            previewing: false,
        });
        self.preedit = None;
        host.request_redraw();
    }

    /// Whether this window may disconnect a program: it may manage the
    /// session (the daemon decides; this keeps the window from offering
    /// what it would refuse).
    fn may_disconnect(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.may_manage())
    }

    /// A row of the list was picked: the question before a disconnect,
    /// for the program of that row as it was when the list opened.
    pub(super) fn program_picked(&mut self, host: &mut dyn Host, id: &str) {
        let rows = std::mem::take(&mut self.programs_ui.rows);
        let Some((control, line)) = id.parse::<usize>().ok().and_then(|i| rows.get(i)).cloned()
        else {
            return;
        };
        if !self.may_disconnect() {
            return;
        }
        let pid = crate::PromptId(self.next_token);
        self.next_token += 1;
        let request = crate::ConfirmRequest {
            title: "Disconnect this program?".into(),
            detail: format!("{line}\n\n{DISCONNECT_DETAIL}"),
            accept: "Disconnect".into(),
            destructive: true,
        };
        if host.confirm(pid, &request) {
            self.closes.insert(pid, Pending::DisconnectProgram(control));
        }
    }

    /// The person confirmed: the daemon is asked to disconnect `control`.
    pub(super) fn disconnect_program(&mut self, host: &mut dyn Host, control: u64) {
        let asked = self
            .session
            .as_ref()
            .filter(|s| s.may_manage())
            .is_some_and(|s| s.link.control_kick(control));
        if !asked {
            self.show_banner(
                "This window cannot disconnect a program from the session.".into(),
                BannerKind::Warning,
            );
            host.request_redraw();
        }
    }

    /// The daemon's answer to a disconnect.
    pub(super) fn control_kicked(
        &mut self,
        host: &mut dyn Host,
        outcome: &KickOutcome,
        now: Instant,
    ) -> bool {
        let me = self.session.as_ref().map_or(
            KickStanding {
                read_only: false,
                admin: true,
            },
            |s| KickStanding {
                read_only: s.info.role == crabitty_session_proto::msg::Role::ReadOnly,
                admin: s.link.admin(),
            },
        );
        match kick_refusal(outcome, me, KickShown::Window) {
            None => self.show_toast(host, DISCONNECTED.to_owned(), now),
            Some(sentence) => {
                self.show_banner(sentence, BannerKind::Warning);
                host.request_redraw();
            }
        }
        true
    }

    /// A new list from the daemon: kept for the mark and the list; a
    /// toast when programs began to control one's own session after none
    /// did for [`TOAST_QUIET`] (not for the list the attach or a reconnect
    /// brought).
    pub(super) fn session_controls(
        &mut self,
        host: &mut dyn Host,
        list: Vec<ControlMember>,
        now: Instant,
    ) -> bool {
        // Another account's session: the daemon sends a guest no list,
        // and a window as a guest shows none that comes all the same.
        if self.is_guest() {
            return false;
        }
        let Some(s) = self.session.as_mut() else {
            return false;
        };
        let mut list = list;
        list.truncate(crate::session::CONTROLS_MAX);
        let was_empty = s.controls.is_empty();
        let first = !std::mem::replace(&mut s.controlled, true);
        // The list was not empty until now: that is its last such moment.
        if !was_empty {
            s.controlled_at = Some(now);
        }
        let quiet = s
            .controlled_at
            .is_none_or(|at| now.saturating_duration_since(at) >= TOAST_QUIET);
        s.controls = list;
        if !s.controls.is_empty() {
            s.controlled_at = Some(now);
        }
        let began = !first && was_empty && !s.controls.is_empty() && quiet;
        let toast = began.then(|| super::toast::controls_began(&s.info.name));
        if let Some(t) = toast {
            self.show_toast(host, t, now);
        }
        // The mark follows at once (it grows at once and is held after).
        self.hold_observe(now);
        host.chrome_changed();
        true
    }
}
