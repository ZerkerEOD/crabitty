//! Exit test 3 of spec 23.5, `exit_multi_client`: the real daemon on its
//! private socket with three real clients (`session-client`): a read-write
//! GUI-kind client 120×40, a read-write TUI-kind client 80×24 and a
//! read-only client. The session size follows `smallest`, then `active`;
//! focus and zoom changes by one appear for the other, and a focus asked
//! again sends the other no document; the read-only
//! client's input and intents are refused (by its own link and, through an
//! in-process read-only attachment, by the daemon); an independent view
//! navigates without changing the session; focus reports reach the program
//! only from following clients.
//!
//! Not covered (see the integration report): plugin channel data from the
//! read-only client (needs a test plugin offering a channel; the daemon's
//! refusal is covered by `sessiond`'s plugin tests).

mod support;

use std::time::Duration;

use crabitty_core::session::{Presence, SessionLink, ViewMode};
use crabitty_session_proto::ids::{PaneId, TabId};
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch, SizePolicy};
use crabitty_session_proto::msg::{ClientKind, ControlMsg, Role, SessionTarget};
use crabitty_sessiond::testing::{TestDaemon, TestEvent, TestOptions, attach_params, eventually};
use support::{Client, daemon_doc};

fn applied(o: &IntentOutcome) -> bool {
    matches!(o, IntentOutcome::Applied { .. })
}

#[test]
fn three_clients_share_one_session() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ..TestOptions::default()
    })
    .expect("daemon");
    let mut gui = Client::attach(&td, ClientKind::Gui, "multi", true, 120, 40, |_| {});
    let p1 = *td.scripts().started().last().expect("a pane");
    gui.wait("120x40", |c| c.size == Some((120, 40)));

    let mut tui = Client::attach(&td, ClientKind::Tui, "multi", false, 80, 24, |_| {});
    let mut ro = Client::attach(&td, ClientKind::Gui, "multi", false, 100, 30, |p| {
        p.role = Role::ReadOnly;
    });

    // `smallest`.
    gui.wait("smallest for the GUI", |c| c.size == Some((80, 24)));
    tui.wait("smallest for the TUI", |c| c.size == Some((80, 24)));

    // A split by the GUI and a focus change by the TUI appear for both.
    let c1 = gui.core_of(p1);
    let o = gui.intent(Intent::Split {
        pane: PaneId(c1.0),
        axis: Axis::Horizontal,
        launch: Launch::default(),
    });
    assert!(applied(&o), "{o:?}");
    let p2 = *td.scripts().started().last().expect("a pane");
    tui.wait("the split", |c| {
        c.view
            .as_ref()
            .is_some_and(|v| v.layout.pane_ids().len() == 2)
    });
    let tc1 = tui.core_of(p1);
    let o = tui.intent(Intent::FocusPane {
        pane: PaneId(tc1.0),
    });
    assert!(applied(&o), "{o:?}");
    let gc1 = gui.core_of(p1);
    gui.wait("the TUI's focus", |c| {
        c.view.as_ref().and_then(|v| v.layout.focused_pane()) == Some(gc1)
    });
    // The same focus asked again, as a window that follows the pointer
    // does: applied at the revision the session has, and the other client
    // gets no new document. Broken, the GUI's revision climbs by one for
    // each repeat.
    let g_rev = gui.view().rev;
    let t_rev = tui.view().rev;
    for _ in 0..3 {
        let o = tui.intent(Intent::FocusPane {
            pane: PaneId(tc1.0),
        });
        assert_eq!(o, IntentOutcome::Applied { rev: t_rev });
    }
    std::thread::sleep(Duration::from_millis(300));
    gui.pump();
    tui.pump();
    assert_eq!(gui.view().rev, g_rev, "a repeated focus reached the GUI");
    assert_eq!(
        tui.view().rev,
        t_rev,
        "a repeated focus came back as a document"
    );
    // Zoom by the GUI appears for the TUI and the read-only client.
    let tab = gui.view().layout.active_tab().expect("a tab");
    let o = gui.intent(Intent::ToggleZoom { tab: TabId(tab.0) });
    assert!(applied(&o), "{o:?}");
    let zoomed = |c: &Client| {
        c.view
            .as_ref()
            .is_some_and(|v| v.layout.tabs().iter().any(|t| t.tree().zoomed().is_some()))
    };
    tui.wait("the GUI's zoom", zoomed);
    ro.wait("the GUI's zoom (read-only)", zoomed);

    // The read-only client: its link refuses intents and drops input.
    let rc2 = ro.core_of(p2);
    let o = ro.intent(Intent::FocusPane {
        pane: PaneId(rc2.0),
    });
    assert_eq!(o, IntentOutcome::Forbidden);
    let sink = ro.link.input_sink(rc2).expect("a sink");
    sink.send(b"from read-only".to_vec());
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !td.scripts().written(p2).windows(4).any(|w| w == b"from"),
        "read-only input reached the program"
    );
    assert!(ro.link.stats().input_dropped >= 1);
    // The daemon refuses them too (an in-process read-only attachment
    // sends what a hostile read-only client would).
    {
        let c = td.connect();
        let mut p = attach_params(100, 30);
        p.role = Role::ReadOnly;
        c.send(ControlMsg::Attach {
            target: SessionTarget::Name("multi".into()),
            params: p,
        });
        let _ = c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
        assert!(
            c.input(p2, b"x").is_err(),
            "the daemon took read-only input"
        );
        c.send(ControlMsg::Intent {
            id: 9,
            rev: 0,
            intent: Intent::FocusPane { pane: p2 },
        });
        let r = c.expect("IntentResult", |m| {
            matches!(m, ControlMsg::IntentResult { .. })
        });
        assert!(
            matches!(
                r,
                ControlMsg::IntentResult {
                    outcome: IntentOutcome::Forbidden,
                    ..
                }
            ),
            "{r:?}"
        );
        let _ = c.drain(Duration::from_millis(50));
        c.close();
    }

    // `active`: the size follows the client with the latest input.
    let o = gui.intent(Intent::SetSizePolicy {
        policy: SizePolicy::Active,
    });
    assert!(applied(&o), "{o:?}");
    let gc2 = gui.core_of(p2);
    gui.link
        .input_sink(gc2)
        .expect("a sink")
        .send(b"g".to_vec());
    gui.wait("active: the GUI's size", |c| c.size == Some((120, 40)));
    let tc2 = tui.core_of(p2);
    tui.link
        .input_sink(tc2)
        .expect("a sink")
        .send(b"t".to_vec());
    tui.wait("active: the TUI's size", |c| c.size == Some((80, 24)));
    eventually("both inputs reached the program", || {
        let w = td.scripts().written(p2);
        w.contains(&b'g') && w.contains(&b't')
    });

    // Focus reports: the program asks for them; only following clients'
    // focus changes reach it.
    td.scripts().output(p1, b"\x1b[?1004h");
    std::thread::sleep(Duration::from_millis(100));
    let base = td.scripts().written(p1).len();
    ro.link.set_view(ViewMode::Independent);
    std::thread::sleep(Duration::from_millis(100));
    ro.link.presence(Presence {
        focused: true,
        ..Presence::default()
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        td.scripts().written(p1).len(),
        base,
        "an independent client's focus reached the program"
    );
    gui.link.presence(Presence {
        focused: true,
        ..Presence::default()
    });
    tui.link.presence(Presence::default());
    eventually("a follower's focus in", || {
        td.scripts().written(p1)[base..]
            .windows(3)
            .any(|w| w == b"\x1b[I")
    });

    // An independent view navigates without changing the session.
    let before = support::body(daemon_doc(&td, "multi", 80, 24));
    let rtab = ro.view().layout.active_tab().expect("a tab");
    let rc1 = ro.core_of(p1);
    ro.link.independent_focus(rtab, rc1);
    std::thread::sleep(Duration::from_millis(300));
    let after = support::body(daemon_doc(&td, "multi", 80, 24));
    assert_eq!(
        before.tabs, after.tabs,
        "independent focus changed the session"
    );

    // Nothing above closed a link.
    for (c, w) in [(&mut gui, "gui"), (&mut tui, "tui"), (&mut ro, "ro")] {
        c.pump();
        assert!(c.connected(), "{w}: {:?}", c.link.info().state);
    }
    let _ = TestEvent::Closed;
}
