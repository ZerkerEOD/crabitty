//! Whether a program runs in a pane (`PaneFacts::program_running`), kept
//! fresh in the documents the clients get.
//!
//! The fact is read from the operating system when a document is built.
//! Nothing raises an event when a shell gives the terminal to a program or
//! takes it back, so a document would only carry a change when something
//! else changed. A window decides with this fact whether closing it asks,
//! so the actor reads it again where it already looks at output: in the
//! output pass (at most every `PREVIEW_INTERVAL` after output), for each
//! pane that printed, and once more one pass later for the panes that
//! printed in the pass before (a program started after the echo of its
//! command line may print nothing). A session whose fact differs from its
//! last published document is published again.
//!
//! No pane that prints nothing costs a wake-up: the extra pass is owed
//! only after output.

use std::collections::BTreeSet;

use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::layout::LayoutDoc;

use super::Actor;

impl Actor {
    /// The output pass saw output from `printed`. Reads the fact again
    /// for them and for the panes that printed in the pass before;
    /// returns the sessions whose fact differs from what their last
    /// published document said.
    pub(super) fn running_changed(&mut self, printed: BTreeSet<PaneId>) -> BTreeSet<SessionId> {
        let before = std::mem::replace(&mut self.running_watch, printed);
        let mut changed = BTreeSet::new();
        for p in self.running_watch.iter().chain(&before) {
            let Some(st) = self.panes.get(p) else {
                continue;
            };
            let Some(sid) = st.session else { continue };
            if st.exited.is_some() {
                continue;
            }
            let now = self.h.panes().get(*p).and_then(|h| h.program_running());
            if now != st.running_sent {
                changed.insert(sid);
            }
        }
        changed
    }

    /// `doc` was published: what it says of each pane is what the clients
    /// know.
    pub(super) fn running_published(&mut self, doc: &LayoutDoc) {
        for f in &doc.panes {
            if let Some(st) = self.panes.get_mut(&f.pane) {
                st.running_sent = f.program_running;
            }
        }
    }

    /// The pass that reads the fact once more after output is owed.
    pub(super) fn running_owed(&self) -> bool {
        !self.running_watch.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crabitty_session_proto::ids::PaneId;
    use crabitty_session_proto::intent::Launch;
    use crabitty_session_proto::msg::{ControlMsg, Message};

    use crate::testing::{TestConn, TestDaemon, TestEvent, TestOptions, attach_params};

    const Q: Duration = Duration::from_millis(150);

    fn daemon() -> TestDaemon {
        TestDaemon::start_with(TestOptions {
            scripted: true,
            listen: false,
            ..TestOptions::default()
        })
        .unwrap()
    }

    /// A new session "s", attached; its one pane.
    fn attached(c: &TestConn) -> PaneId {
        c.send(ControlMsg::NewSession {
            name: Some("s".into()),
            launch: Launch::default(),
            size: None,
            attach: Some(attach_params(80, 24)),
        });
        match c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. })) {
            ControlMsg::Attached { layout, .. } => layout.panes[0].pane,
            _ => unreachable!(),
        }
    }

    /// The next document that says `want` of `p`.
    fn says(c: &TestConn, p: PaneId, want: Option<bool>) {
        c.expect("a document with the new fact", |m| {
            matches!(m, ControlMsg::LayoutUpdate { doc }
                if doc.panes.iter().any(|f| f.pane == p && f.program_running == want))
        });
    }

    /// The actor's output passes so far, and the number of the last one
    /// that found output.
    fn passes(td: &TestDaemon) -> (u64, u64) {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = td.handle().post(crate::msg::ActorMsg::TestPasses(tx));
        rx.recv_timeout(Duration::from_secs(10))
            .expect("the actor answers")
    }

    /// Documents among `events`.
    fn documents(events: &[TestEvent]) -> usize {
        events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    TestEvent::Msg(Message::Control(ControlMsg::LayoutUpdate { .. }))
                )
            })
            .count()
    }

    #[test]
    fn a_program_that_starts_and_ends_with_output_is_published() {
        let td = daemon();
        let c = td.connect();
        let p = attached(&c);
        let _ = c.drain(Q);
        td.scripts().set_program_running(p, Some(true));
        td.scripts().output(p, b"working\r\n");
        says(&c, p, Some(true));
        td.scripts().set_program_running(p, Some(false));
        td.scripts().output(p, b"$ ");
        says(&c, p, Some(false));
    }

    #[test]
    fn a_program_that_starts_after_the_last_output_is_published_one_pass_later() {
        let td = daemon();
        let c = td.connect();
        let p = attached(&c);
        let _ = c.drain(Q);
        // The shell echoes the command line; the program it starts then
        // prints nothing.
        td.scripts().output(p, b"sleep 60\r\n");
        std::thread::sleep(Duration::from_millis(60));
        td.scripts().set_program_running(p, Some(true));
        says(&c, p, Some(true));
    }

    #[test]
    fn without_output_nothing_is_read_again_and_nothing_is_sent() {
        let td = daemon();
        let c = td.connect();
        let p = attached(&c);
        let (_, before) = passes(&td);
        td.scripts().output(p, b"$ ");
        // The pass that found the output and the one after it are over.
        crate::testing::eventually("the pass after the output and the next one", || {
            let (n, printed) = passes(&td);
            printed > before && n > printed
        });
        let _ = c.drain(Q);
        td.scripts().set_program_running(p, Some(true));
        let sent = c.drain(Duration::from_millis(700));
        assert_eq!(documents(&sent), 0, "{sent:?}");
        // The same fact again after output: nothing to send either.
        td.scripts().set_program_running(p, None);
        td.scripts().output(p, b"x");
        let sent = c.drain(Duration::from_millis(700));
        assert_eq!(documents(&sent), 0, "{sent:?}");
    }
}
