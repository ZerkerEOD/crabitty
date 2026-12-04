//! The tree of sessions with every pane's process facts (feature
//! `AUTOMATION`; `TreeRequest2`, answered `SessionTree2`): what
//! `TreeRequest` answers, with each pane's process id, how its program
//! ended and whether the pane is held. Answered within the connection's
//! scope, as the overview's tree: every session for the owner's
//! connections, the sessions of its entry for a peer from another account.
//! Such a peer is never told a process id or a folder of the owner's
//! machine. The rate is the tree's (`conn.rs`).
//!
//! A tree is not an attachment: nothing is written to the access log and
//! no window is told of it, as for `TreeRequest`.
//!
//! The process facts come from the functions the overview and `running`
//! already use (`/proc` on Linux, the process table on macOS, a process
//! snapshot and the process's parameters on Windows, where the foreground
//! program is the youngest descendant of the pane's program that is not a
//! console host). Where the system tells nothing, the fact is left out
//! (`None`, an empty name), never guessed.

use crabitty_session_proto::automation::{TreePane2, TreeSession2, TreeTab2};
use crabitty_session_proto::features;
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode};
use crabitty_session_proto::overview::{TREE_BYTES_MAX, TreePane, TreeTab};

use super::Actor;
use super::overview::tree_of_doc;
use crate::msg::ConnId;

/// The answer to a request of a connection that did not negotiate the bit
/// (its reader refuses the kind before it gets here).
const NOT_NEGOTIATED: &str = "the commands of programs that drive sessions were not negotiated";

/// The tree within `max` encoded bytes, and whether anything was left out:
/// as the overview's tree, every pane's folder and program name first,
/// then whole sessions from the end of the list.
pub(super) fn fit2(mut sessions: Vec<TreeSession2>, max: usize) -> (Vec<TreeSession2>, bool) {
    let len = |s: &[TreeSession2]| crabitty_session_proto::automation::tree2_body_len(s, true);
    if len(&sessions) <= max {
        return (sessions, false);
    }
    sessions.retain(|s| !s.info.dormant);
    if len(&sessions) <= max {
        return (sessions, true);
    }
    for s in &mut sessions {
        for p in s
            .tabs
            .iter_mut()
            .flat_map(|t| t.panes.iter_mut())
            .chain(s.parked.iter_mut())
        {
            p.pane.cwd = None;
            p.pane.program.clear();
        }
    }
    while !sessions.is_empty() && len(&sessions) > max {
        sessions.pop();
    }
    (sessions, true)
}

/// The tab of a [`TreeTab`] with each pane's facts from `facts`.
fn tab2(t: TreeTab, facts: &dyn Fn(TreePane) -> TreePane2) -> TreeTab2 {
    TreeTab2 {
        tab: t.tab,
        name: t.name,
        active: t.active,
        panes: t.panes.into_iter().map(facts).collect(),
    }
}

impl Actor {
    /// What a live pane's process says of it, on top of what the overview
    /// knows; `guest`: the caller is a peer from another account, which is
    /// told neither the process id nor the folder.
    fn pane_facts2(&self, mut p: TreePane, guest: bool) -> TreePane2 {
        let st = self.panes.get(&p.pane);
        let h = self.h.panes().get(p.pane);
        let exit = st.and_then(|s| s.exited);
        // The overview counts a pane whose state the system does not tell
        // as running (a window then asks before it closes); here that is
        // said as unknown.
        let told = exit.is_some()
            || st.is_some_and(|s| s.command_since_ms.is_some())
            || h.as_ref()
                .and_then(crate::panes::PaneHandle::program_running)
                .is_some();
        if !told {
            p.running = None;
        }
        // The name of the program in the foreground now. When the system
        // does not tell it, the started program's name stands only where
        // it is a fact: nothing else runs, or the program ended.
        let started = || {
            st.filter(|_| exit.is_some() || p.running == Some(false))
                .map(|s| s.program.clone())
        };
        let program = if exit.is_some() {
            started()
        } else {
            h.as_ref()
                .and_then(crate::panes::PaneHandle::foreground_name)
                .or_else(started)
        };
        // Cleaned and cut with the rest of the session (`sanitize`).
        p.program = program.unwrap_or_default();
        // The folder the service would save for the pane: its program's
        // own when it can be used, else the one kept (where it started, or
        // what it last reported), as a restore of the session would use.
        p.cwd = if guest {
            None
        } else {
            self.pane_folder(p.pane)
                .map(|c| c.to_string_lossy().into_owned())
        };
        TreePane2 {
            // Once the program ended its id may be another process's.
            pid: if guest || exit.is_some() {
                None
            } else {
                h.as_ref().and_then(crate::panes::PaneHandle::pid)
            },
            exit,
            // A pane whose program ended and that is still listed is kept
            // with its last screen (closing it would have removed it).
            held: exit.is_some(),
            pane: p,
        }
    }

    /// `TreeRequest2`: the sessions `conn` may list, live ones first, then
    /// (asked for, and never for a guest) the dormant ones, with every
    /// pane's process facts; cut to the cap.
    pub(super) fn tree_request2(&mut self, conn: ConnId, dormant: bool) {
        let negotiated = self
            .h
            .port(conn)
            .is_some_and(|i| i.features & features::AUTOMATION != 0);
        if !negotiated {
            self.error(
                conn,
                ErrorCode::Unsupported,
                NOT_NEGOTIATED,
                ErrorAbout::Request,
            );
            return;
        }
        let guest = self.is_guest(conn);
        let mut sessions: Vec<TreeSession2> = Vec::new();
        for s in self.sessions.values() {
            if !self.overview_sees(conn, s) {
                continue;
            }
            let Some(doc) = self.doc(s.id) else { continue };
            let info = self.overview_info(s);
            let tree = tree_of_doc(info, &doc, &|p, f, focused| {
                self.overview_pane(p, f, focused)
            });
            let facts = |p: TreePane| self.pane_facts2(p, guest);
            let mut s2 = TreeSession2 {
                info: tree.info,
                tabs: tree.tabs.into_iter().map(|t| tab2(t, &facts)).collect(),
                parked: tree.parked.into_iter().map(&facts).collect(),
            };
            s2.sanitize();
            sessions.push(s2);
        }
        if dormant && !guest {
            for d in self.dormant.values() {
                let tree = tree_of_doc(d.info(), &d.saved.doc, &super::overview::dormant_pane);
                // A dormant session runs nothing: no process, no folder.
                let saved = |p: TreePane| {
                    let exit = d
                        .saved
                        .doc
                        .panes
                        .iter()
                        .find(|f| f.pane == p.pane)
                        .and_then(|f| f.exited);
                    TreePane2 {
                        pane: p,
                        pid: None,
                        exit,
                        held: exit.is_some(),
                    }
                };
                sessions.push(TreeSession2 {
                    info: tree.info,
                    tabs: tree.tabs.into_iter().map(|t| tab2(t, &saved)).collect(),
                    parked: tree.parked.into_iter().map(&saved).collect(),
                });
            }
        }
        let (sessions, truncated) = fit2(sessions, TREE_BYTES_MAX);
        self.send(
            conn,
            ControlMsg::SessionTree2 {
                sessions,
                truncated,
            },
        );
    }
}

#[cfg(test)]
mod tests;
