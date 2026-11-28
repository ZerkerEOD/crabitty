//! Exit test 1 of spec 23.5, `exit_reattach_exact`: the real daemon (its
//! own connection server on a private socket, scripted panes so the output
//! is exact) and the real client library. A session with two tabs (one
//! split three ways with a zoomed pane, one with an image-producing pane)
//! and a parked pane printing a counter; corpus output; client A attaches
//! and detaches; more output and a resize while detached; client B (a
//! different size) and then client C (the session's size) attach. Every
//! streamed pane's full state with all history paged in equals the
//! daemon's, and the client's layout document equals the daemon's.
//!
//! Byte mode through the client library. Not covered here (see the
//! integration report): screen mode through the client library (the client
//! enters it only when its build cannot replay the daemon's engine, which
//! a same-build test cannot provoke), the in-terminal client's outer-engine
//! comparison, and a jobs report (needs shell integration in a real shell).

mod support;

use crabitty_session_proto::ids::{PaneId, TabId};
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch, ParkReason, SizePolicy};
use crabitty_session_proto::layout::Node;
use crabitty_session_proto::msg::{ClientKind, ControlMsg, SessionTarget};
use crabitty_sessiond::testing::{TestDaemon, TestOptions};
use support::{Client, assert_pane_equal, body, corpus_lines, daemon_doc, image};

fn applied(o: &IntentOutcome) -> bool {
    matches!(o, IntentOutcome::Applied { .. })
}

/// Asserts that client `c`'s layout document equals the daemon's at the
/// same revision. The daemon publishes some changes after the output that
/// caused them (activity markers, at most every preview interval), so the
/// client may still have such an update in flight when its panes already
/// match: wait for the client to reach the daemon's revision, and fetch the
/// daemon's document again when it moved on meanwhile.
fn assert_layout_equal(td: &TestDaemon, c: &mut Client, cols: u16, rows: u16, what: &str) {
    let until = std::time::Instant::now() + support::T;
    loop {
        let d = daemon_doc(td, "exact", cols, rows);
        let rev = d.rev;
        c.wait(&format!("{what} at revision {rev}"), |c| {
            c.view.as_ref().is_some_and(|v| v.rev >= rev)
        });
        if c.view().rev == rev {
            assert_eq!(body(c.doc()), body(d), "{what}");
            return;
        }
        assert!(
            std::time::Instant::now() < until,
            "{what}: the daemon's revision kept moving (last {rev}, client {})",
            c.view().rev
        );
    }
}

/// The wire id of the pane the daemon started last.
fn last_started(td: &TestDaemon) -> PaneId {
    *td.scripts().started().last().expect("a pane")
}

#[test]
fn reattach_is_exact_in_byte_mode() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ..TestOptions::default()
    })
    .expect("daemon");

    // Client A creates the session.
    let mut a = Client::attach(&td, ClientKind::Gui, "exact", true, 100, 30, |_| {});
    let p1 = last_started(&td);

    // Tab 1: split three ways, then zoom.
    let c1 = a.core_of(p1);
    let o = a.intent(Intent::Split {
        pane: PaneId(c1.0),
        axis: Axis::Horizontal,
        launch: Launch::default(),
    });
    assert!(applied(&o), "{o:?}");
    let p2 = last_started(&td);
    let c2 = a.core_of(p2);
    let o = a.intent(Intent::Split {
        pane: PaneId(c2.0),
        axis: Axis::Vertical,
        launch: Launch::default(),
    });
    assert!(applied(&o), "{o:?}");
    let p3 = last_started(&td);
    let tab1 = a.view().layout.active_tab().expect("a tab");
    let o = a.intent(Intent::ToggleZoom { tab: TabId(tab1.0) });
    assert!(applied(&o), "{o:?}");

    // Tab 2: an image-producing pane, and a pane that is parked and keeps
    // printing a counter.
    let o = a.intent(Intent::NewTab(Launch::default()));
    assert!(applied(&o), "{o:?}");
    let p4 = last_started(&td);
    let c4 = a.core_of(p4);
    let o = a.intent(Intent::Split {
        pane: PaneId(c4.0),
        axis: Axis::Vertical,
        launch: Launch::default(),
    });
    assert!(applied(&o), "{o:?}");
    let p5 = last_started(&td);
    let c5 = a.core_of(p5);
    let started = td.scripts().started().len();
    let o = a.intent(Intent::Park {
        pane: PaneId(c5.0),
        reason: ParkReason::User,
    });
    assert!(applied(&o), "{o:?}");
    // A pane parked from a split tab leaves it: p4 takes the whole tab and
    // no shell is started in p5's place.
    assert_eq!(a.doc().tabs[1].root, Node::Leaf(p4));
    assert_eq!(td.scripts().started().len(), started);

    // The corpus: long history in p1, colours and wide text everywhere,
    // an alternate screen in p3, images in p4.
    let s = td.scripts();
    s.output(p1, &corpus_lines(0, 700));
    s.output(p2, &corpus_lines(0, 50));
    s.output(
        p3,
        b"\x1b[?1049h\x1b[2J\x1b[Hfull screen app\x1b[5;5H\x1b[7mreverse\x1b[m",
    );
    s.output(p4, &image(7, 24, 12, 3));
    s.output(p4, b"\r\nunder the image\r\n");
    for i in 0..20 {
        s.output(p5, format!("count {i}\r\n").as_bytes());
    }

    for (p, w) in [(p1, "p1"), (p2, "p2"), (p3, "p3"), (p4, "p4")] {
        assert_pane_equal(&td, &mut a, p, &format!("client A {w}"));
    }
    let size = a.size.expect("a session size");
    assert_layout_equal(&td, &mut a, size.0, size.1, "client A's layout");

    // A detaches; more output and a resize while nobody is attached.
    drop(a);
    std::thread::sleep(std::time::Duration::from_millis(100));
    s.output(p1, &corpus_lines(700, 120));
    s.output(p2, b"\x1b[31mafter detach\x1b[m\r\n");
    s.output(p4, &image(8, 10, 10, 9));
    for i in 20..40 {
        s.output(p5, format!("count {i}\r\n").as_bytes());
    }
    {
        let (mut c, _d) = support::connect(&td, ClientKind::Ctl);
        let r = c.control(ControlMsg::SetSizePolicy {
            target: SessionTarget::Name("exact".into()),
            policy: SizePolicy::Fixed { cols: 90, rows: 26 },
        });
        assert!(matches!(r, Ok(ControlMsg::Done)), "{r:?}");
        let r = c.control(ControlMsg::SetSizePolicy {
            target: SessionTarget::Name("exact".into()),
            policy: SizePolicy::Smallest,
        });
        assert!(matches!(r, Ok(ControlMsg::Done)), "{r:?}");
    }
    s.output(p1, &corpus_lines(820, 30));

    // Client B: another size.
    let mut b = Client::attach(&td, ClientKind::Tui, "exact", false, 120, 40, |_| {});
    b.wait("B's session size", |c| c.size == Some((120, 40)));
    for (p, w) in [(p1, "p1"), (p2, "p2"), (p3, "p3"), (p4, "p4")] {
        assert_pane_equal(&td, &mut b, p, &format!("client B {w}"));
    }
    assert_layout_equal(&td, &mut b, 120, 40, "client B's layout");
    // The tray keeps the parked pane, and B does not stream it.
    assert_eq!(b.doc().tray.len(), 1);
    assert_eq!(b.doc().tray[0].pane, p5);
    drop(b);
    std::thread::sleep(std::time::Duration::from_millis(100));

    // Client C: the session's current size, after more output.
    s.output(p2, &corpus_lines(50, 40));
    let mut c = Client::attach(&td, ClientKind::Gui, "exact", false, 120, 40, |_| {});
    for (p, w) in [(p1, "p1"), (p2, "p2"), (p3, "p3"), (p4, "p4")] {
        assert_pane_equal(&td, &mut c, p, &format!("client C {w}"));
    }
    assert_layout_equal(&td, &mut c, 120, 40, "client C's layout");
}
