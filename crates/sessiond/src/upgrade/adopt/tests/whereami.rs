//! `WhereAmI` against the daemon of these tests: the peer's process is
//! placed in a pane by its ancestry, for panes a window handed over and
//! panes the daemon started alike, and only for a peer on the local
//! socket.

use super::*;
use crate::plugins::verify::{ProcFs, ProcTree};

/// A pane's program that leaves a grandchild behind and prints its
/// process id: the subshell is the program's child, the sleeper the
/// subshell's.
const FAMILY: &str = "(sleep 600 & echo \"kid=$!=end\"; wait) & wait";

/// The process id between `kid=` and `=end` in `text` (not the typed
/// command line a terminal echoes, which has no digits there).
fn kid_in(text: &str) -> Option<u32> {
    text.split("kid=")
        .skip(1)
        .find_map(|rest| rest.split_once("=end")?.0.parse().ok())
}

/// What the daemon answers a peer of `kind` whose process is `pid`.
fn asked(d: &Daemon, kind: PeerKind, pid: Option<u32>) -> ControlMsg {
    let c = d.conn_from(kind, pid);
    c.send(ControlMsg::WhereAmI);
    c.expect("an answer to WhereAmI", |m| {
        matches!(m, ControlMsg::Here { .. } | ControlMsg::Nowhere)
    })
}

fn here(session: u64, pane: u64) -> ControlMsg {
    ControlMsg::Here {
        session: SessionId(session),
        pane: PaneId(pane),
    }
}

/// A process of this test outside every pane, ended when dropped.
struct Outsider(std::process::Child);

impl Outsider {
    fn start() -> Self {
        Self(
            std::process::Command::new("/bin/sh")
                .args(["-c", SLEEP])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("a process outside the panes"),
        )
    }
}

impl Drop for Outsider {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_process_in_a_handed_over_pane_is_told_its_pane() {
    let d = Daemon::start();
    let mut w = Window::build(&d, "desk", &[2], 0, |i| {
        Some(if i == 0 { FAMILY } else { SLEEP })
    });
    w.panes[0].read_until("=end");
    let kid = kid_in(&text(&w.panes[0].term)).expect("the grandchild's process id");
    let (first, second) = (w.panes[0].pid, w.panes[1].pid);
    // Really two steps below the pane's program.
    let middle = ProcFs.parent(kid).expect("the grandchild's parent");
    assert_ne!(middle, first);
    assert_eq!(ProcFs.parent(middle), Some(first));
    let outside = Outsider::start();

    // Before the hand-over the daemon runs none of them.
    for pid in [first, kid, second] {
        assert_eq!(
            asked(&d, PeerKind::Local, Some(pid)),
            ControlMsg::Nowhere,
            "process {pid} before the hand-over"
        );
    }

    let (r, b) = w.hand_over(&d).expect("the window is bound");
    assert!(b.not_started.is_empty(), "{b:?}");
    let (s, one, two) = (r.session, r.pane_ids[0], r.pane_ids[1]);

    // The pane's program, a grandchild of it, and the other pane's.
    assert_eq!(asked(&d, PeerKind::Local, Some(first)), here(s, one));
    assert_eq!(asked(&d, PeerKind::Local, Some(kid)), here(s, one));
    assert_eq!(asked(&d, PeerKind::Local, Some(second)), here(s, two));
    // A process outside every pane, and this test itself (the parent of
    // the outsider and, the daemon running in it, of nothing in a pane).
    assert_eq!(
        asked(&d, PeerKind::Local, Some(outside.0.id())),
        ControlMsg::Nowhere
    );
    assert_eq!(
        asked(&d, PeerKind::Local, Some(std::process::id())),
        ControlMsg::Nowhere
    );
    // A local peer whose process the kernel did not name.
    assert_eq!(asked(&d, PeerKind::Local, None), ControlMsg::Nowhere);
    // A peer that is not on the local socket gets no pane, whatever
    // process stands behind its connection.
    for kind in [PeerKind::Ssh, PeerKind::Tls, PeerKind::Broker] {
        assert_eq!(
            asked(&d, kind, Some(first)),
            ControlMsg::Nowhere,
            "{kind:?}"
        );
        assert_eq!(asked(&d, kind, Some(kid)), ControlMsg::Nowhere, "{kind:?}");
    }
    assert!(w.nobody_was_signalled());
}

#[test]
fn a_process_in_a_pane_the_daemon_started_is_told_its_pane() {
    let d = Daemon::start();
    let c = d.conn();
    let ControlMsg::Created { session, .. } = c.new_session("own") else {
        panic!("the session was not created");
    };
    c.send(ControlMsg::Attach {
        target: SessionTarget::Id(session),
        params: attach_params(SIZE.0, SIZE.1),
    });
    let pane = match c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. })) {
        ControlMsg::Attached { layout, .. } => layout.panes[0].pane,
        _ => unreachable!(),
    };
    let h = d
        .handle
        .panes()
        .get(pane)
        .expect("the daemon runs the pane");
    eventually("the pane's shell runs", || h.pid().is_some());
    let shell = h.pid().expect("the shell's process id");

    // The shell itself, and a command started in it.
    assert_eq!(
        asked(&d, PeerKind::Local, Some(shell)),
        here(session.0, pane.0)
    );
    h.write(b"sleep 600 & echo \"kid=$!=end\"\n".to_vec());
    eventually("the shell started the command", || {
        kid_in(&d.view(pane.0).1).is_some()
    });
    let kid = kid_in(&d.view(pane.0).1).expect("the command's process id");
    assert_eq!(ProcFs.parent(kid), Some(shell));
    assert_eq!(
        asked(&d, PeerKind::Local, Some(kid)),
        here(session.0, pane.0)
    );
    // Not through another transport, and not for this test's own process.
    assert_eq!(asked(&d, PeerKind::Ssh, Some(kid)), ControlMsg::Nowhere);
    assert_eq!(
        asked(&d, PeerKind::Local, Some(std::process::id())),
        ControlMsg::Nowhere
    );
}
