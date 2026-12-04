//! Idle time in the session list, and ending idle detached sessions
//! (remote-sessions spec 27).
//!
//! Nothing here ends a session on its own: `KillIdleSession` comes from a
//! person's yes, and the actor checks again, when it handles the request,
//! that the session is still idle and detached.

use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::msg::{
    ByeReason, ControlMsg, ErrorAbout, ErrorCode, SessionInfo, SessionTarget,
};

use super::{Actor, now_ms, wire_pane};
use crate::msg::{AccessAction, ConnId};
use crate::panes::mono_ms;

/// Why a session was kept: a client of any kind is attached (a window,
/// an in-terminal client, another account, a paired device, or one within
/// its resume grace).
pub(crate) const KEPT_CLIENT: &str = "a client is attached to it";
/// Why a session was kept: a pane runs a program, or the daemon cannot
/// tell for one.
pub(crate) const KEPT_RUNNING: &str = "a program runs in it";
/// Why a session was kept: a program reads or types through the commands.
pub(crate) const KEPT_CONTROLLED: &str = "a program is connected to it through the commands";
/// Why a session was kept: it mirrors a tmux session.
pub(crate) const KEPT_TMUX: &str = "it mirrors a tmux session";

/// Whether a pane's `argv` is a shell with no more than login or
/// interactive flags (the profile's shell when empty). For `cmd`, its
/// switches that only set how the shell behaves at its prompt count as
/// such flags (`/d`, `/q`, `/a`, `/u`, `/e:`, `/f:`, `/v:`, `/t:`); one
/// that runs a command (`/c`, `/k`, `/r`, `/s`) does not.
fn bare_shell(argv: &[String]) -> bool {
    let cmd = argv.first().is_some_and(|p| {
        let base = p.rsplit(['/', '\\']).next().unwrap_or(p);
        base.eq_ignore_ascii_case("cmd") || base.eq_ignore_ascii_case("cmd.exe")
    });
    crate::persist::argv_is_shell(argv)
        && argv
            .iter()
            .skip(1)
            .all(|a| matches!(a.as_str(), "-l" | "--login" | "-i") || (cmd && cmd_prompt_switch(a)))
}

/// Whether `a` is a switch of `cmd` that runs no command (`cmd /?`).
fn cmd_prompt_switch(a: &str) -> bool {
    let a = a.to_ascii_lowercase();
    matches!(a.as_str(), "/d" | "/q" | "/a" | "/u")
        || ["/e:", "/f:", "/v:", "/t:"]
            .iter()
            .any(|p| a.strip_prefix(p).is_some_and(|rest| !rest.is_empty()))
}

impl Actor {
    /// The activity facts of a session's list entry: its last activity and
    /// whether a program runs in it.
    pub(super) fn idle_facts(&self, sid: SessionId, info: &mut SessionInfo) {
        info.last_active_ms = self.session_last_active(sid);
        info.running = self.session_running(sid);
    }

    /// A session's last activity (wall clock ms), `None` when unknown.
    pub(super) fn session_last_active(&self, sid: SessionId) -> Option<u64> {
        let s = self.sessions.get(&sid)?;
        let panes = s
            .layout
            .pane_ids()
            .into_iter()
            .filter_map(|p| self.h.panes().get(wire_pane(p)))
            .map(|h| h.last_active_ms());
        s.last_active_ms(panes, now_ms(), mono_ms())
    }

    /// Whether any pane of the session, parked ones included, runs a
    /// program (when in doubt it does).
    pub(super) fn session_running(&self, sid: SessionId) -> bool {
        self.sessions.get(&sid).is_some_and(|s| {
            s.layout
                .pane_ids()
                .into_iter()
                .any(|p| self.pane_running(wire_pane(p)))
        })
    }

    /// A pane runs a program unless it has ended (or never started), or it
    /// runs a shell that the system says is in the foreground and whose
    /// integration reports no command in progress. A pane started with a
    /// program of its own (`new -- PROGRAM`, `sh -c …`) runs it until it
    /// ends. A pane the daemon cannot tell about runs one.
    pub(super) fn pane_running(&self, p: PaneId) -> bool {
        let st = self.panes.get(&p);
        if st.is_some_and(|s| s.exited.is_some() || s.failed) {
            return false;
        }
        let own_program = st
            .and_then(|s| s.launch.argv.as_deref())
            .is_some_and(|a| !bare_shell(a));
        if own_program {
            return true;
        }
        let command = st.is_some_and(|s| s.command_since_ms.is_some());
        match self.h.panes().get(p).map(|h| h.program_running()) {
            Some(Some(false)) => command,
            _ => true,
        }
    }

    /// Why `sid` is not idle and detached; `None` when it is.
    pub(super) fn kept_because(&self, sid: SessionId) -> Option<&'static str> {
        let s = self.sessions.get(&sid)?;
        if self.tmux.contains_key(&sid) {
            Some(KEPT_TMUX)
        } else if !s.clients.is_empty() {
            Some(KEPT_CLIENT)
        } else if self.controlled(sid) {
            Some(KEPT_CONTROLLED)
        } else if self.session_running(sid) {
            Some(KEPT_RUNNING)
        } else {
            None
        }
    }

    /// `KillIdleSession`: as `KillSession` (the same manage check, the
    /// same record), but only for a session that is idle and detached now;
    /// any other is kept and named with the reason.
    pub(super) fn kill_idle_session(&mut self, conn: ConnId, target: &SessionTarget) {
        if !self.manage_or_refuse(conn) {
            return;
        }
        let Some(sid) = self.resolve_or_error(conn, target) else {
            return;
        };
        if let Some(why) = self.kept_because(sid) {
            self.error(conn, ErrorCode::Invalid, why, ErrorAbout::Session(sid));
            return;
        }
        self.access(Some(conn), AccessAction::Kill, Some(sid), None);
        self.send(conn, ControlMsg::Done);
        self.killing = true;
        self.end_session(sid, ByeReason::SessionEnded);
        self.killing = false;
    }

    /// Hands a session's last activity to the layout file's next write.
    pub(super) fn note_active_for_save(&self, sid: SessionId) {
        if let Some(f) = &self.ports.files {
            f.set_active(sid, self.session_last_active(sid));
        }
    }

    /// A clean stop: every session's layout file gets its last activity.
    pub(super) fn save_activity(&mut self) {
        let sids: Vec<SessionId> = self.sessions.keys().copied().collect();
        for sid in sids {
            self.persist_layout(sid);
        }
    }
}

#[cfg(test)]
mod tests;
