//! Attaching and the layout mirror (spec 5.6, 6.4, 6.9, 6.11, 6.12):
//! `AttachedSession` as the core's `SessionLink` against a fake daemon.

mod support;

use std::time::Duration;

use crabitty_core::session::{
    ClientAnswer, ConnectionState, IntentId, Presence, SessionLink, SessionUpdate, ViewMode,
};
use crabitty_session_client::{AttachKind, AttachRequest, ClientError, Connection};
use crabitty_session_proto::ids::{Instance, PaneId as WPane, TabId as WTab};
use crabitty_session_proto::intent::{Intent, IntentOutcome, Launch, SizePolicy};
use crabitty_session_proto::layout::{JobDoc, JobStateDoc, PaneMetaDoc};
use crabitty_session_proto::msg::{
    ByeReason, ClipboardKind, ConfirmChoice, ConfirmPrompt, ControlMsg, GoneReason, InputMsg,
    Notification, PluginMsg, Role, SessionTarget, StreamMsg,
};
use crabitty_session_proto::{Message, features};
use support::{attach, doc, output, snapshot, timing, wait_for};

const T: Duration = Duration::from_secs(5);

fn layout_panes(u: &[SessionUpdate]) -> Vec<crabitty_core::layout::PaneId> {
    u.iter()
        .rev()
        .find_map(|u| match u {
            SessionUpdate::Layout(v) => Some(v.layout.pane_ids()),
            _ => None,
        })
        .expect("a layout")
}

#[test]
fn attach_posts_connected_layout_and_size_in_this_process_ids() {
    let (link, mut d, waker) = attach(0, doc(3, 2), Role::ReadWrite);
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Size { .. })
    });
    assert!(waker.count() > 0);
    let info = link.info();
    assert_eq!(info.name, "work");
    assert_eq!(info.host, "testhost");
    assert_eq!(
        info.state,
        ConnectionState::Connected { screen_mode: false }
    );
    assert!(seen.iter().any(|u| matches!(
        u,
        SessionUpdate::Connection(ConnectionState::Connected { .. })
    )));
    let SessionUpdate::Layout(v) = seen
        .iter()
        .find(|u| matches!(u, SessionUpdate::Layout(_)))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(v.rev, 3);
    assert_eq!(v.daemon_now_ms, 1_000);
    assert_eq!(v.facts.len(), 2);
    // The facts are keyed by the layout's (this process's) pane ids.
    let mut ids = v.layout.pane_ids();
    let mut keyed: Vec<_> = v.facts.iter().map(|(p, _)| *p).collect();
    ids.sort_unstable();
    keyed.sort_unstable();
    assert_eq!(ids, keyed);
    assert!(seen.iter().any(|u| matches!(
        u,
        SessionUpdate::Size {
            cols: 80,
            rows: 24,
            policy: SizePolicy::Smallest
        }
    )));
    // A detach is sent and the transport closed.
    link.detach();
    assert!(
        d.recv_control(T, |c| matches!(c, ControlMsg::Detach))
            .is_some()
    );
    assert!(d.closed_by_client(T));
    // The worker closes the transport first and then posts the state, so
    // the daemon can see the close before the link reports it.
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Connection(ConnectionState::Closed(_)))
    });
    assert!(matches!(link.info().state, ConnectionState::Closed(_)));
}

#[test]
fn the_attach_carries_the_parameters_and_a_random_resume_token() {
    let (t, mut d) = support::pair();
    let h = std::thread::spawn(move || {
        d.accept(0);
        let p = d.expect_attach();
        d.attached(doc(1, 1), false);
        p
    });
    let c = Connection::open_with(t, support::hello(), timing()).unwrap();
    let w = std::sync::Arc::new(support::TestWaker::default());
    let r = AttachRequest {
        kind: AttachKind::New {
            name: Some("work".into()),
            launch: Launch::default(),
            size: None,
        },
        params: support::params(Role::ReadOnly),
        detach_others: false,
    };
    let link = c.attach(r, w).unwrap();
    let p = h.join().unwrap();
    assert_eq!(p.role, Role::ReadOnly);
    assert_eq!(p.cell_px, (8, 16));
    assert_ne!(p.resume_token, [0; 16]);
    assert!(p.resume.is_none());
    assert_eq!(link.info().role, Role::ReadOnly);
}

#[test]
fn an_attach_error_or_invalid_layout_fails_the_attach() {
    let (t, mut d) = support::pair();
    std::thread::spawn(move || {
        d.accept(0);
        d.expect_attach();
        d.control(ControlMsg::Error {
            code: crabitty_session_proto::msg::ErrorCode::NotFound,
            message: "no session".into(),
            about: crabitty_session_proto::msg::ErrorAbout::Request,
        });
        d
    });
    let c = Connection::open_with(t, support::hello(), timing()).unwrap();
    let r = c.attach(
        support::attach_request(Role::ReadWrite),
        std::sync::Arc::new(support::TestWaker::default()),
    );
    assert!(matches!(r, Err(ClientError::Daemon { .. })), "{r:?}");

    let (t, mut d) = support::pair();
    let h = std::thread::spawn(move || {
        d.accept(0);
        d.expect_attach();
        let mut bad = doc(1, 2);
        bad.panes.pop(); // facts do not match the panes
        d.attached(bad, false);
        d.recv_control(T, |c| matches!(c, ControlMsg::Error { .. }))
    });
    let c = Connection::open_with(t, support::hello(), timing()).unwrap();
    let r = c.attach(
        support::attach_request(Role::ReadWrite),
        std::sync::Arc::new(support::TestWaker::default()),
    );
    assert!(matches!(r, Err(ClientError::Protocol(_))), "{r:?}");
    assert!(h.join().unwrap().is_some(), "Error{{Protocol}} sent");
}

#[test]
fn newer_layouts_are_used_and_stale_ones_ignored() {
    let (link, mut d, _w) = attach(0, doc(5, 1), Role::ReadWrite);
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    d.control(ControlMsg::LayoutUpdate { doc: doc(5, 2) });
    d.control(ControlMsg::LayoutUpdate { doc: doc(4, 2) });
    d.control(ControlMsg::LayoutUpdate { doc: doc(6, 3) });
    seen.clear();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    let layouts: Vec<u64> = seen
        .iter()
        .filter_map(|u| match u {
            SessionUpdate::Layout(v) => Some(v.rev),
            _ => None,
        })
        .collect();
    assert_eq!(layouts, vec![6]);
    assert_eq!(layout_panes(&seen).len(), 3);
    assert_eq!(link.stats().layouts_stale, 2);
}

#[test]
fn intents_are_sent_in_wire_ids_and_results_come_back() {
    let (link, mut d, _w) = attach(0, doc(7, 2), Role::ReadWrite);
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    let SessionUpdate::Layout(v) = seen
        .iter()
        .find(|u| matches!(u, SessionUpdate::Layout(_)))
        .unwrap()
    else {
        unreachable!()
    };
    let second = v
        .facts
        .iter()
        .find(|(_, f)| f.pane == WPane(101))
        .unwrap()
        .0;
    let tab = v.layout.tabs()[0].id();
    let id = link.send_intent(Intent::FocusPane {
        pane: WPane(second.0),
    });
    let m = d
        .recv_control(T, |c| matches!(c, ControlMsg::Intent { .. }))
        .unwrap();
    let ControlMsg::Intent {
        id: wid,
        rev,
        intent,
    } = m
    else {
        unreachable!()
    };
    assert_eq!(wid, id.0);
    assert_eq!(rev, 7);
    assert_eq!(intent, Intent::FocusPane { pane: WPane(101) });
    let id2 = link.send_intent(Intent::ToggleZoom { tab: WTab(tab.0) });
    let m = d
        .recv_control(T, |c| matches!(c, ControlMsg::Intent { .. }))
        .unwrap();
    assert!(matches!(
        m,
        ControlMsg::Intent {
            intent: Intent::ToggleZoom { tab: WTab(10) },
            ..
        }
    ));
    d.control(ControlMsg::IntentResult {
        id: id.0,
        outcome: IntentOutcome::Failed("no\x1b[2J".into()),
    });
    seen.clear();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::IntentResult { .. })
    });
    assert!(seen.iter().any(|u| matches!(
        u,
        SessionUpdate::IntentResult { id: i, outcome: IntentOutcome::Failed(m) }
            if *i == id && m == "no[2J"
    )));
    // An intent naming a pane this session does not have is stale,
    // answered locally.
    let id3 = link.send_intent(Intent::FocusPane {
        pane: WPane(u64::MAX),
    });
    seen.clear();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::IntentResult { id, outcome: IntentOutcome::Stale } if *id == id3),
    );
    assert_ne!(id2, id3);
}

#[test]
fn a_read_only_link_refuses_intents_input_and_clipboard_reads_locally() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadOnly);
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    let pane = layout_panes(&seen)[0];
    let id = link.send_intent(Intent::ToggleTraySeen);
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::IntentResult { id: i, outcome: IntentOutcome::Forbidden } if *i == id),
    );
    link.input_sink(pane).unwrap().send(b"ls\r".to_vec());
    d.control(ControlMsg::ClipboardRead {
        id: 4,
        pane: WPane(100),
        kind: ClipboardKind::Clipboard,
    });
    let a = d
        .recv_control(T, |c| matches!(c, ControlMsg::ClipboardAnswer { .. }))
        .unwrap();
    assert_eq!(a, ControlMsg::ClipboardAnswer { id: 4, data: None });
    link.detach();
    let rest = d.drain(Duration::from_millis(500));
    assert!(!rest.iter().any(|m| matches!(m, Message::Input(_))));
    assert!(
        !rest
            .iter()
            .any(|m| matches!(m, Message::Control(ControlMsg::Intent { .. })))
    );
    let s = link.stats();
    assert_eq!(s.input_dropped, 1);
    assert_eq!(s.clipboard_read_refused, 1);
}

#[test]
fn area_presence_view_and_input_reach_the_daemon() {
    let (link, mut d, _w) = attach(
        features::INDEPENDENT_VIEW | features::INPUT_ACKS,
        doc(1, 2),
        Role::ReadWrite,
    );
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    let panes = layout_panes(&seen);
    link.report_area(100, 30, (9, 18));
    assert_eq!(
        d.recv_control(T, |c| matches!(c, ControlMsg::ClientArea { .. })),
        Some(ControlMsg::ClientArea {
            cols: 100,
            rows: 30,
            cell_px: (9, 18)
        })
    );
    link.presence(Presence {
        focused: true,
        idle_ms: 10,
        visible_panes: panes.clone(),
        tray_expanded: true,
    });
    let Some(ControlMsg::Presence(p)) = d.recv_control(T, |c| matches!(c, ControlMsg::Presence(_)))
    else {
        panic!()
    };
    let mut vis: Vec<u64> = p.visible_panes.iter().map(|p| p.0).collect();
    vis.sort_unstable();
    assert_eq!(vis, vec![100, 101]);
    assert!(p.focused && p.tray_expanded);
    link.set_view(ViewMode::Independent);
    assert_eq!(
        d.recv_control(T, |c| matches!(c, ControlMsg::ViewMode(_))),
        Some(ControlMsg::ViewMode(
            crabitty_session_proto::msg::ViewMode::Independent
        ))
    );
    assert_eq!(link.info().view, ViewMode::Independent);
    // Input: split at 64 KiB, numbered.
    let sink = link.input_sink(panes[0]).unwrap();
    sink.send(vec![b'x'; (64 << 10) + 1]);
    let mut got = Vec::new();
    while got.len() < 2 {
        if let Message::Input(InputMsg::Input {
            input_seq, bytes, ..
        }) = d.recv(T).expect("input")
        {
            got.push((input_seq, bytes.len()));
        }
    }
    assert_eq!(got, vec![(1, 64 << 10), (2, 1)]);
}

#[test]
fn set_view_without_the_feature_is_ignored() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    link.set_view(ViewMode::Independent);
    link.detach();
    let rest = d.drain(Duration::from_millis(500));
    assert!(
        !rest
            .iter()
            .any(|m| matches!(m, Message::Control(ControlMsg::ViewMode(_))))
    );
}

#[test]
fn meta_previews_notices_and_size_are_posted() {
    let (link, mut d, _w) = attach(
        features::TRAY_PREVIEW | features::EVENTS,
        doc(1, 1),
        Role::ReadWrite,
    );
    d.control(ControlMsg::PaneMeta {
        pane: WPane(100),
        meta: PaneMetaDoc {
            hold_text: None,
            jobs: vec![JobDoc {
                number: 1,
                state: JobStateDoc::Stopped,
                command: "vim".into(),
            }],
        },
    });
    d.control(ControlMsg::TrayPreview {
        pane: WPane(100),
        lines: vec!["a\x1b[1mb".into()],
    });
    d.control(ControlMsg::SessionSize {
        cols: 120,
        rows: 40,
        policy: SizePolicy::Largest,
    });
    d.control(ControlMsg::EventNotice { json: "{}".into() });
    d.control(ControlMsg::Notify {
        delivery: Notification {
            event_id: "01".into(),
            title: "t\x07".into(),
            body: "b".into(),
            urgency: 1,
            session: None,
            pane: None,
            plugin: None,
        },
    });
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Notify(_))
    });
    assert!(
        seen.iter()
            .any(|u| matches!(u, SessionUpdate::Meta { meta, .. } if meta.jobs.len() == 1))
    );
    assert!(seen.iter().any(|u| matches!(u, SessionUpdate::TrayPreview { lines, .. } if lines == &vec!["a[1mb".to_string()])));
    assert!(seen.iter().any(|u| matches!(
        u,
        SessionUpdate::Size {
            cols: 120,
            rows: 40,
            ..
        }
    )));
    assert!(
        seen.iter()
            .any(|u| matches!(u, SessionUpdate::Event(j) if j == "{}"))
    );
    assert!(
        seen.iter()
            .any(|u| matches!(u, SessionUpdate::Notify(n) if n.title == "t"))
    );
}

#[test]
fn clipboard_reads_are_always_prompted_and_answered_by_the_window() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    d.control(ControlMsg::ClipboardRead {
        id: 9,
        pane: WPane(100),
        kind: ClipboardKind::Primary,
    });
    d.control(ControlMsg::ClipboardWrite {
        pane: WPane(100),
        kind: ClipboardKind::Clipboard,
        data: b"copied".to_vec(),
    });
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::ClipboardWrite { .. })
    });
    assert!(seen.iter().any(|u| matches!(
        u,
        SessionUpdate::ClipboardRead {
            id: 9,
            kind: ClipboardKind::Primary,
            ..
        }
    )));
    // Nothing is answered until the window answers.
    assert!(
        d.recv_control(Duration::from_millis(200), |c| matches!(
            c,
            ControlMsg::ClipboardAnswer { .. }
        ))
        .is_none()
    );
    // An answer to an unknown id is dropped; the real one is sent.
    link.answer(ClientAnswer::Clipboard {
        id: 8,
        data: Some(b"no".to_vec()),
    });
    link.answer(ClientAnswer::Clipboard {
        id: 9,
        data: Some(b"yes".to_vec()),
    });
    assert_eq!(
        d.recv_control(T, |c| matches!(c, ControlMsg::ClipboardAnswer { .. })),
        Some(ControlMsg::ClipboardAnswer {
            id: 9,
            data: Some(b"yes".to_vec())
        })
    );
}

#[test]
fn confirmations_are_shown_and_answered() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    d.control(ControlMsg::ConfirmRequest(ConfirmPrompt {
        id: 3,
        plugin: "agents".into(),
        title: "Allow?".into(),
        detail: "d\x1b".into(),
        accept: "Allow".into(),
        destructive: false,
        always: true,
    }));
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Confirm(p) if p.id == 3 && p.detail == "d"),
    );
    link.answer(ClientAnswer::Confirm {
        id: 3,
        choice: ConfirmChoice::AcceptAlways,
    });
    assert_eq!(
        d.recv_control(T, |c| matches!(c, ControlMsg::ConfirmAnswer { .. })),
        Some(ControlMsg::ConfirmAnswer {
            id: 3,
            choice: ConfirmChoice::AcceptAlways
        })
    );
}

#[test]
fn plugin_channels_open_carry_data_and_close() {
    let (link, mut d, _w) = attach(features::PLUGIN_CHANNELS, doc(1, 1), Role::ReadWrite);
    let c = link.open_channel("agents", "agents").unwrap();
    let Some(Message::Plugin(PluginMsg::ChannelOpen { chan, plugin, name })) = d.recv(T) else {
        panic!()
    };
    assert_eq!(
        (chan, plugin.as_str(), name.as_str()),
        (c.0, "agents", "agents")
    );
    d.send(Message::Plugin(PluginMsg::ChannelOpened { chan }));
    d.send(Message::Plugin(PluginMsg::ChannelData {
        chan,
        bytes: b"hi".to_vec(),
    }));
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::ChannelData { .. })
    });
    assert!(
        seen.iter()
            .any(|u| matches!(u, SessionUpdate::ChannelOpened(x) if *x == c))
    );
    link.channel_send(c, b"yo".to_vec());
    assert_eq!(
        d.recv(T),
        Some(Message::Plugin(PluginMsg::ChannelData {
            chan,
            bytes: b"yo".to_vec()
        }))
    );
    d.send(Message::Plugin(PluginMsg::ChannelClose {
        chan,
        reason: crabitty_session_proto::msg::ChannelCloseReason::PluginGone,
    }));
    wait_for(&link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::ChannelClosed {
                cause: crabitty_core::session::ChannelCloseCause::PluginGone,
                ..
            }
        )
    });
    // Data for a closed or unknown channel is dropped.
    d.send(Message::Plugin(PluginMsg::ChannelData {
        chan: 77,
        bytes: b"x".to_vec(),
    }));
    assert!(support::eventually(T, || link.stats().unknown_dropped >= 1));
}

#[test]
fn plugin_channels_need_the_feature_and_are_capped() {
    let (link, _d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    assert!(link.open_channel("agents", "agents").is_err());
    let (link, _d, _w) = attach(features::PLUGIN_CHANNELS, doc(1, 1), Role::ReadWrite);
    for _ in 0..16 {
        link.open_channel("p", "c").unwrap();
    }
    assert!(link.open_channel("p", "c").is_err());
}

#[test]
fn keepalive_pings_and_answers_pings() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    d.control(ControlMsg::Ping { nonce: 42 });
    assert_eq!(
        d.recv_control(T, |c| matches!(c, ControlMsg::Pong { .. })),
        Some(ControlMsg::Pong { nonce: 42 })
    );
    // Silence from the client side: a Ping after `ping_after` (200 ms).
    assert!(
        d.recv_control(T, |c| matches!(c, ControlMsg::Ping { .. }))
            .is_some()
    );
    assert!(matches!(
        link.info().state,
        ConnectionState::Connected { .. }
    ));
}

#[test]
fn output_is_acknowledged_and_a_gap_asks_for_a_resync() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    d.send(snapshot(WPane(100), Instance(1), 1000));
    d.send(output(WPane(100), Instance(1), 1000, b"hello", 0));
    let ack = d.recv_control(T, |c| matches!(c, ControlMsg::Ack { .. }));
    // One Data record of 5 bytes is 10 bytes of stream.
    assert_eq!(
        ack,
        Some(ControlMsg::Ack {
            pane: WPane(100),
            instance: Instance(1),
            seq: 1010
        })
    );
    // A gap: the client asks for a fresh snapshot.
    d.send(output(WPane(100), Instance(1), 5000, b"x", 0));
    assert_eq!(
        d.recv_control(T, |c| matches!(c, ControlMsg::ResyncRequest { .. })),
        Some(ControlMsg::ResyncRequest { pane: WPane(100) })
    );
    // A previous instance's records are ignored quietly.
    d.send(output(WPane(100), Instance(0), 1010, b"x", 0));
    // The pane ends.
    d.send(Message::Stream(StreamMsg::PaneGone {
        pane: WPane(100),
        reason: GoneReason::Closed,
    }));
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::PaneGone {
                reason: GoneReason::Closed,
                ..
            }
        )
    });
}

#[test]
fn bye_reasons_close_the_link_with_a_text() {
    for (r, want) in [
        (ByeReason::SessionEnded, "the session ended"),
        (ByeReason::Kicked, "detached by another client"),
        (
            ByeReason::ServerExit,
            "the background session service stopped",
        ),
    ] {
        let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
        d.control(ControlMsg::Bye { reason: r });
        let mut seen = Vec::new();
        wait_for(
            &link,
            &mut seen,
            T,
            |u| matches!(u, SessionUpdate::Connection(ConnectionState::Closed(t)) if t == want),
        );
        assert!(d.closed_by_client(T));
        // A closed link answers intents at once.
        let id = link.send_intent(Intent::ToggleTraySeen);
        assert!(link.take_updates().iter().any(|u| matches!(
            u,
            SessionUpdate::IntentResult { id: i, .. } if *i == id
        )));
        assert_ne!(id, IntentId(0));
    }
}

/// I2c regression: a client the daemon detaches (`detach -s`, another
/// client's `attach -d`) is told it was detached before the link closes,
/// so `attach` exits 0 (spec 8.4) rather than as a failed link.
#[test]
fn a_daemon_detach_is_reported_before_the_close() {
    for (r, want) in [
        (ByeReason::Kicked, Some(true)),
        (ByeReason::Detach, Some(false)),
        (ByeReason::SessionEnded, None),
        (ByeReason::ServerExit, None),
    ] {
        let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
        d.control(ControlMsg::Bye { reason: r });
        let mut seen = Vec::new();
        wait_for(&link, &mut seen, T, |u| {
            matches!(u, SessionUpdate::Connection(ConnectionState::Closed(_)))
        });
        let detached: Vec<bool> = seen
            .iter()
            .filter_map(|u| match u {
                SessionUpdate::Detached { by_other } => Some(*by_other),
                _ => None,
            })
            .collect();
        assert_eq!(detached, want.into_iter().collect::<Vec<_>>(), "{r:?}");
    }
}

#[test]
fn dropping_the_link_detaches() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    drop(link);
    assert!(
        d.recv_control(T, |c| matches!(c, ControlMsg::Detach))
            .is_some()
    );
    assert!(d.closed_by_client(T));
}

#[test]
fn attach_to_a_named_session() {
    let (t, mut d) = support::pair();
    let h = std::thread::spawn(move || {
        d.accept(0);
        let m = d.recv_control(T, |c| matches!(c, ControlMsg::Attach { .. }));
        d.attached(doc(1, 1), false);
        m
    });
    let c = Connection::open_with(t, support::hello(), timing()).unwrap();
    let mut r = support::attach_request(Role::ReadWrite);
    r.kind = AttachKind::Existing(SessionTarget::Name("work".into()));
    let _link = c
        .attach(r, std::sync::Arc::new(support::TestWaker::default()))
        .unwrap();
    assert!(matches!(
        h.join().unwrap(),
        Some(ControlMsg::Attach {
            target: SessionTarget::Name(n),
            ..
        }) if n == "work"
    ));
}

#[test]
fn messages_arriving_with_attached_are_not_left_in_the_decoder() {
    let (t, mut d) = support::pair();
    let h = std::thread::spawn(move || {
        d.accept(0);
        d.expect_attach();
        // One write: Attached and a size change behind it.
        let lay = doc(1, 1);
        let mut b = Vec::new();
        let mut enc = crabitty_session_proto::Encoder::new(1 << 20, false);
        enc.encode(
            &Message::Control(ControlMsg::Attached {
                session: lay.session,
                client_id: crabitty_session_proto::ids::ClientId(5),
                layout: lay,
                panes: Vec::new(),
                resumed: false,
            }),
            &mut b,
        )
        .unwrap();
        enc.encode(
            &Message::Control(ControlMsg::SessionSize {
                cols: 132,
                rows: 50,
                policy: SizePolicy::Fixed {
                    cols: 132,
                    rows: 50,
                },
            }),
            &mut b,
        )
        .unwrap();
        d.send_raw(&b);
        d
    });
    let c = Connection::open_with(t, support::hello(), timing()).unwrap();
    let link = c
        .attach(
            support::attach_request(Role::ReadWrite),
            std::sync::Arc::new(support::TestWaker::default()),
        )
        .unwrap();
    let _d = h.join().unwrap();
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, Duration::from_secs(2), |u| {
        matches!(u, SessionUpdate::Size { cols: 132, .. })
    });
}
