//! A hostile daemon against an attached session: one test per control-lane
//! cap of spec 6.13 (and the stream-lane rows the link applies itself).
//! The daemon is untrusted input for the client (threat model B2, client
//! view): a violation closes with `Error{Protocol}`; the caps marked "drop
//! and count" or "refuse doc" leave the connection up.

mod support;

use std::time::Duration;

use crabitty_core::session::{ConnectionState, SessionLink, SessionUpdate};
use crabitty_session_client::AttachedSession;
use crabitty_session_proto::ids::{Instance, PaneId, TabId};
use crabitty_session_proto::intent::IntentOutcome;
use crabitty_session_proto::layout::{LayoutDoc, Node, PaneMetaDoc, TaskStateDoc, TrayDoc};
use crabitty_session_proto::msg::Role;
use crabitty_session_proto::msg::{
    ClipboardKind, ConfirmPrompt, ControlMsg, ErrorAbout, ErrorCode, Notification, StreamMsg,
};
use crabitty_session_proto::{FLAG_MORE, FLAG_ZSTD, Lane, Message, features};
use support::{FakeDaemon, attach, doc, facts, fragments, frame, raw_control, wait_for};

const T: Duration = Duration::from_secs(5);

/// The link closed for a protocol violation: the daemon got
/// `Error{Protocol}` and the transport was closed.
fn assert_violation(link: &AttachedSession, d: &mut FakeDaemon) {
    let e = d.recv_control(T, |c| matches!(c, ControlMsg::Error { .. }));
    assert!(
        matches!(
            e,
            Some(ControlMsg::Error {
                code: ErrorCode::Protocol,
                ..
            })
        ),
        "{e:?}"
    );
    assert!(d.closed_by_client(T), "the client closes the connection");
    let mut seen = Vec::new();
    wait_for(
        link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Connection(ConnectionState::Closed(t)) if t.contains("protocol")),
    );
    assert!(link.stats().first_violation.is_some());
}

fn hostile(f: u64, bytes: &[u8]) {
    let (link, mut d, _w) = attach(f, doc(1, 1), Role::ReadWrite);
    d.send_raw(bytes);
    assert_violation(&link, &mut d);
}

fn raw(c: &ControlMsg) -> Vec<u8> {
    let (kind, body) = raw_control(c);
    frame(Lane::Control, kind, 0, &body)
}

/// The link is still connected and uses a newer layout.
fn still_up(link: &AttachedSession, d: &mut FakeDaemon, rev: u64) {
    d.control(ControlMsg::LayoutUpdate { doc: doc(rev, 1) });
    let mut seen = Vec::new();
    wait_for(
        link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Layout(v) if v.rev == rev),
    );
    assert!(matches!(
        link.info().state,
        ConnectionState::Connected { .. }
    ));
}

/// Pseudo-random bytes over `symbols` values (compressible by about
/// 8 / log2(symbols)).
fn noise(n: usize, symbols: u8) -> Vec<u8> {
    let mut x: u32 = 0x1234_5678;
    (0..n)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((x >> 24) as u8) % symbols
        })
        .collect()
}

// ---------------------------------------------------------- frames and size

#[test]
fn a_frame_over_the_negotiated_max_frame_closes() {
    // Negotiated: 1 MiB. Only the header is needed.
    let h = crabitty_session_proto::FrameHeader {
        len: (1 << 20) + 1,
        lane: Lane::Control,
        kind: raw_control(&ControlMsg::Done).0,
        flags: 0,
    };
    hostile(0, &h.to_bytes());
}

#[test]
fn a_control_message_over_64_kib_closes() {
    let (kind, _) = raw_control(&ControlMsg::Ping { nonce: 1 });
    hostile(
        0,
        &fragments(Lane::Control, kind, &vec![0; 70 << 10], 16 << 10),
    );
}

#[test]
fn a_large_control_message_over_1_mib_closes() {
    let (kind, _) = raw_control(&ControlMsg::LayoutUpdate { doc: doc(1, 1) });
    hostile(
        0,
        &fragments(Lane::Control, kind, &vec![0; (1 << 20) + 10], 256 << 10),
    );
}

#[test]
fn a_clipboard_write_over_1_mib_closes_and_never_reaches_the_window() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    let (kind, body) = raw_control(&ControlMsg::ClipboardWrite {
        pane: PaneId(100),
        kind: ClipboardKind::Clipboard,
        data: vec![b'a'; (1 << 20) + 1],
    });
    d.send_raw(&fragments(Lane::Control, kind, &body, 256 << 10));
    assert_violation(&link, &mut d);
    let all = link.take_updates();
    assert!(
        !all.iter()
            .any(|u| matches!(u, SessionUpdate::ClipboardWrite { .. }))
    );
}

#[test]
fn a_fragment_of_another_kind_closes() {
    let (k1, _) = raw_control(&ControlMsg::Ping { nonce: 1 });
    let (k2, _) = raw_control(&ControlMsg::Pong { nonce: 1 });
    let mut b = frame(Lane::Control, k1, FLAG_MORE, &[1]);
    b.extend(frame(Lane::Control, k2, 0, &[1]));
    hostile(0, &b);
}

// ------------------------------------------------------------------ zstd

#[test]
fn compression_without_the_feature_closes() {
    let (kind, body) = raw_control(&ControlMsg::Ping { nonce: 1 });
    let z = crabitty_session_proto::compress_body(&body);
    hostile(0, &frame(Lane::Control, kind, FLAG_ZSTD, &z));
}

#[test]
fn a_zstd_ratio_over_256_closes() {
    let (kind, _) = raw_control(&ControlMsg::LayoutUpdate { doc: doc(1, 1) });
    let z = crabitty_session_proto::compress_body(&vec![0u8; 1 << 20]);
    assert!(z.len() * 256 < 1 << 20, "the bomb is compressible enough");
    hostile(features::ZSTD, &frame(Lane::Control, kind, FLAG_ZSTD, &z));
}

#[test]
fn zstd_output_over_the_kinds_cap_closes() {
    // A 4 KiB random block repeated: about 50:1, so the ratio is fine but
    // 200 KiB exceeds a Ping's 64 KiB.
    let (kind, _) = raw_control(&ControlMsg::Ping { nonce: 1 });
    let block = noise(4 << 10, 255);
    let body: Vec<u8> = block.iter().copied().cycle().take(200 << 10).collect();
    let z = crabitty_session_proto::compress_body(&body);
    assert!(z.len() < 64 << 10 && z.len() * 256 > 200 << 10);
    hostile(features::ZSTD, &frame(Lane::Control, kind, FLAG_ZSTD, &z));
}

// --------------------------------------------------------------- strings

#[test]
fn strings_over_their_caps_close() {
    let n = |title: &str| ControlMsg::Notify {
        delivery: Notification {
            event_id: "01".into(),
            title: title.into(),
            body: String::new(),
            urgency: 1,
            session: None,
            pane: None,
            plugin: None,
        },
    };
    hostile(0, &raw(&n(&"t".repeat(257))));
    hostile(
        0,
        &raw(&ControlMsg::Error {
            code: ErrorCode::Failed,
            message: "m".repeat(4097),
            about: ErrorAbout::Request,
        }),
    );
    hostile(
        0,
        &raw(&ControlMsg::IntentResult {
            id: 1,
            outcome: IntentOutcome::Failed("m".repeat(4097)),
        }),
    );
    hostile(
        0,
        &raw(&ControlMsg::ConfirmRequest(ConfirmPrompt {
            id: 1,
            plugin: "p".into(),
            title: "t".into(),
            detail: "d".repeat(4097),
            accept: "a".into(),
            destructive: false,
            always: false,
        })),
    );
    hostile(
        features::TRAY_PREVIEW,
        &raw(&ControlMsg::TrayPreview {
            pane: PaneId(100),
            lines: vec![String::new(); 21],
        }),
    );
    hostile(
        features::TRAY_PREVIEW,
        &raw(&ControlMsg::TrayPreview {
            pane: PaneId(100),
            lines: vec!["x".repeat(257)],
        }),
    );
}

#[test]
fn displayed_strings_lose_control_and_bidi_characters() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    d.control(ControlMsg::Notify {
        delivery: Notification {
            event_id: "01".into(),
            title: "\x1b]52;c;AAAA\x07ok\u{202E}".into(),
            body: "b\u{2067}ody\r\n".into(),
            urgency: 2,
            session: None,
            pane: None,
            plugin: Some("p\x1b".into()),
        },
    });
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Notify(_))
    });
    let Some(SessionUpdate::Notify(n)) =
        seen.iter().find(|u| matches!(u, SessionUpdate::Notify(_)))
    else {
        unreachable!()
    };
    assert_eq!(n.title, "]52;c;AAAAok");
    assert_eq!(n.body, "body");
    assert_eq!(n.plugin.as_deref(), Some("p"));
}

// ---------------------------------------------------------- layout docs

fn tray_doc(rev: u64, parked: u64) -> LayoutDoc {
    let mut d = doc(rev, 1);
    for i in 0..parked {
        let p = PaneId(500 + i);
        d.tray.push(TrayDoc {
            pane: p,
            from_tab: TabId(10),
            parked_ms: 1,
            started_ms: 1,
            state: TaskStateDoc::Running,
            bell: false,
            activity: false,
            unseen: false,
            title: "t".into(),
        });
        d.panes.push(facts(p));
    }
    d
}

fn balanced(panes: &[PaneId]) -> Node {
    if panes.len() == 1 {
        return Node::Leaf(panes[0]);
    }
    let (a, b) = panes.split_at(panes.len() / 2);
    Node::Split {
        axis: crabitty_session_proto::intent::Axis::Horizontal,
        ratio_bits: 0.5f32.to_bits(),
        first: Box::new(balanced(a)),
        second: Box::new(balanced(b)),
    }
}

fn wide_doc(rev: u64, n: u64) -> LayoutDoc {
    let mut d = doc(rev, 1);
    let panes: Vec<PaneId> = (0..n).map(|i| PaneId(100 + i)).collect();
    d.tabs[0].root = balanced(&panes);
    d.panes = panes.iter().map(|p| facts(*p)).collect();
    d
}

fn many_tabs(rev: u64, n: u64) -> LayoutDoc {
    let mut d = doc(rev, 1);
    let tab = d.tabs[0].clone();
    d.tabs.clear();
    d.panes.clear();
    for i in 0..n {
        let mut t = tab.clone();
        t.id = TabId(10 + i);
        t.root = Node::Leaf(PaneId(100 + i));
        t.focused = PaneId(100 + i);
        d.tabs.push(t);
        d.panes.push(facts(PaneId(100 + i)));
    }
    d
}

#[test]
fn layout_documents_over_a_cap_are_refused_and_the_connection_stays() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    // Within the caps first (each accepted), then one over each cap.
    let ok = [
        tray_doc(2, 16),
        wide_doc(3, 1024),
        many_tabs(4, 512),
        doc(5, 64),
    ];
    let over = [
        tray_doc(10, 17),
        wide_doc(11, 1025),
        many_tabs(12, 513),
        doc(13, 65), // depth 65: refused by the decoder's pre-scan
        doc(14, 300),
    ];
    for x in ok {
        let rev = x.rev;
        d.control(ControlMsg::LayoutUpdate { doc: x });
        let mut seen = Vec::new();
        wait_for(
            &link,
            &mut seen,
            T,
            |u| matches!(u, SessionUpdate::Layout(v) if v.rev == rev),
        );
    }
    for x in over {
        let (kind, body) = raw_control(&ControlMsg::LayoutUpdate { doc: x });
        d.send_raw(&fragments(Lane::Control, kind, &body, 256 << 10));
    }
    // Structurally invalid documents too.
    let mut twice = doc(15, 2);
    twice.panes[1].pane = PaneId(100);
    let mut no_tabs = doc(16, 1);
    no_tabs.tabs.clear();
    let mut bad_name = doc(17, 1);
    bad_name.name = "a b\x1b".into();
    let mut bad_ratio = doc(18, 2);
    if let Node::Split { ratio_bits, .. } = &mut bad_ratio.tabs[0].root {
        *ratio_bits = f32::NAN.to_bits();
    }
    for x in [twice, no_tabs, bad_name, bad_ratio] {
        d.control(ControlMsg::LayoutUpdate { doc: x });
    }
    still_up(&link, &mut d, 19);
    assert_eq!(link.stats().layouts_refused, 9);
}

#[test]
fn a_layout_update_after_a_refused_one_is_still_gated_by_revision() {
    let (link, mut d, _w) = attach(0, doc(5, 1), Role::ReadWrite);
    let mut bad = doc(9, 1);
    bad.tabs.clear();
    d.control(ControlMsg::LayoutUpdate { doc: bad });
    // A refused document does not advance the gate: 6 is still newer.
    still_up(&link, &mut d, 6);
}

// ------------------------------------------------- daemon-to-client rates

#[test]
fn notify_is_capped_at_30_per_minute() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    for i in 0..35 {
        d.control(ControlMsg::Notify {
            delivery: Notification {
                event_id: format!("{i:02}"),
                title: "t".into(),
                body: String::new(),
                urgency: 0,
                session: None,
                pane: None,
                plugin: None,
            },
        });
    }
    assert!(support::eventually(T, || link.stats().notify_dropped == 5));
    let n = link
        .take_updates()
        .iter()
        .filter(|u| matches!(u, SessionUpdate::Notify(_)))
        .count();
    assert_eq!(n, 30);
    still_up(&link, &mut d, 2);
}

fn confirm(id: u64) -> ControlMsg {
    ControlMsg::ConfirmRequest(ConfirmPrompt {
        id,
        plugin: "p".into(),
        title: "t".into(),
        detail: String::new(),
        accept: "Allow".into(),
        destructive: false,
        always: false,
    })
}

#[test]
fn one_confirmation_at_a_time() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    d.control(confirm(1));
    d.control(confirm(2));
    assert!(support::eventually(T, || link.stats().confirm_dropped == 1));
    let shown: Vec<u64> = link
        .take_updates()
        .iter()
        .filter_map(|u| match u {
            SessionUpdate::Confirm(p) => Some(p.id),
            _ => None,
        })
        .collect();
    assert_eq!(shown, vec![1]);
    // An answer to the dropped one is not sent; the outstanding one is.
    link.answer(crabitty_core::session::ClientAnswer::Confirm {
        id: 2,
        choice: crabitty_session_proto::msg::ConfirmChoice::Accept,
    });
    link.answer(crabitty_core::session::ClientAnswer::Confirm {
        id: 1,
        choice: crabitty_session_proto::msg::ConfirmChoice::Decline,
    });
    let a = d.recv_control(T, |c| matches!(c, ControlMsg::ConfirmAnswer { .. }));
    assert!(matches!(a, Some(ControlMsg::ConfirmAnswer { id: 1, .. })));
    // The next one is shown again.
    d.control(confirm(3));
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Confirm(p) if p.id == 3),
    );
}

#[test]
fn a_read_only_link_shows_no_confirmation() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadOnly);
    d.control(confirm(1));
    assert!(support::eventually(T, || link.stats().confirm_dropped == 1));
}

#[test]
fn one_clipboard_read_at_a_time() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    for id in [1, 2] {
        d.control(ControlMsg::ClipboardRead {
            id,
            pane: PaneId(100),
            kind: ClipboardKind::Clipboard,
        });
    }
    assert!(support::eventually(T, || link
        .stats()
        .clipboard_read_dropped
        == 1));
    let reads = link
        .take_updates()
        .iter()
        .filter(|u| matches!(u, SessionUpdate::ClipboardRead { .. }))
        .count();
    assert_eq!(reads, 1);
}

#[test]
fn a_clipboard_read_for_an_unknown_pane_is_refused() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    d.control(ControlMsg::ClipboardRead {
        id: 1,
        pane: PaneId(999),
        kind: ClipboardKind::Clipboard,
    });
    assert_eq!(
        d.recv_control(T, |c| matches!(c, ControlMsg::ClipboardAnswer { .. })),
        Some(ControlMsg::ClipboardAnswer { id: 1, data: None })
    );
    assert!(
        !link
            .take_updates()
            .iter()
            .any(|u| matches!(u, SessionUpdate::ClipboardRead { .. }))
    );
}

// --------------------------------------------- kinds, features, postcard

#[test]
fn an_unknown_kind_closes_with_a_protocol_error() {
    hostile(0, &frame(Lane::Control, 0xFE, 0, &[]));
    hostile(0, &frame(Lane::Stream, 0xFE, 0, &[]));
}

#[test]
fn messages_of_unnegotiated_features_close() {
    hostile(0, &raw(&ControlMsg::EventNotice { json: "{}".into() }));
    hostile(
        0,
        &raw(&ControlMsg::TrayPreview {
            pane: PaneId(100),
            lines: vec![],
        }),
    );
    let m = Message::Plugin(crabitty_session_proto::msg::PluginMsg::ChannelOpened { chan: 1 });
    let (lane, kind, _) = crabitty_session_proto::kind_of(&m);
    let b = postcard::to_stdvec(&crabitty_session_proto::msg::PluginMsg::ChannelOpened { chan: 1 })
        .unwrap();
    hostile(0, &frame(lane, kind, 0, &b[1..]));
}

#[test]
fn trailing_or_truncated_postcard_closes() {
    let (kind, mut body) = raw_control(&ControlMsg::Ping { nonce: 1 });
    body.push(0);
    hostile(0, &frame(Lane::Control, kind, 0, &body));
    let (kind, body) = raw_control(&ControlMsg::SessionSize {
        cols: 1,
        rows: 1,
        policy: crabitty_session_proto::intent::SizePolicy::Smallest,
    });
    hostile(0, &frame(Lane::Control, kind, 0, &body[..body.len() - 1]));
}

#[test]
fn replies_and_requests_the_daemon_must_not_send_close() {
    hostile(0, &raw(&ControlMsg::Done));
    hostile(0, &raw(&ControlMsg::ListSessions { dormant: false }));
    let m = crabitty_session_proto::msg::InputMsg::Input {
        pane: PaneId(100),
        input_seq: 1,
        bytes: b"rm -rf ~\r".to_vec(),
    };
    let (lane, kind, _) = crabitty_session_proto::kind_of(&Message::Input(m.clone()));
    let b = postcard::to_stdvec(&m).unwrap();
    hostile(0, &frame(lane, kind, 0, &b[1..]));
}

#[test]
fn a_daemon_reported_protocol_error_closes() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    d.control(ControlMsg::Error {
        code: ErrorCode::Protocol,
        message: "you".into(),
        about: ErrorAbout::Request,
    });
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Connection(ConnectionState::Closed(_)))
    });
    assert!(d.closed_by_client(T));
}

// ------------------------------------------------------- pane messages

#[test]
fn invalid_pane_meta_is_refused() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    d.control(ControlMsg::PaneMeta {
        pane: PaneId(100),
        meta: PaneMetaDoc {
            hold_text: Some("\x1b[2Jgotcha".into()),
            jobs: vec![],
        },
    });
    d.control(ControlMsg::PaneMeta {
        pane: PaneId(4242),
        meta: PaneMetaDoc::default(),
    });
    assert!(support::eventually(T, || link.stats().meta_refused == 2));
    assert!(
        !link
            .take_updates()
            .iter()
            .any(|u| matches!(u, SessionUpdate::Meta { .. }))
    );
    still_up(&link, &mut d, 2);
}

#[test]
fn a_bad_record_stream_closes() {
    // Unknown tag.
    let m = StreamMsg::Output {
        pane: PaneId(100),
        instance: Instance(1),
        seq: 0,
        input_ack: 0,
        records: vec![9],
    };
    let (lane, kind, _) = crabitty_session_proto::kind_of(&Message::Stream(m.clone()));
    let b = postcard::to_stdvec(&m).unwrap();
    hostile(0, &frame(lane, kind, 0, &b[1..]));
    // A resize outside the engine's limits.
    let mut records = Vec::new();
    crabitty_session_proto::records::append(
        &mut records,
        &crabitty_session_proto::records::Record::Resized {
            cols: 0,
            rows: 24,
            cell_w: 8,
            cell_h: 16,
        },
    );
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    d.send(Message::Stream(StreamMsg::Output {
        pane: PaneId(100),
        instance: Instance(1),
        seq: 0,
        input_ack: 0,
        records,
    }));
    assert_violation(&link, &mut d);
}

#[test]
fn a_bad_snapshot_resyncs_once_then_closes() {
    let (link, mut d, _w) = attach(0, doc(1, 1), Role::ReadWrite);
    let bad = || {
        Message::Stream(StreamMsg::Snapshot {
            pane: PaneId(100),
            instance: Instance(1),
            seq: 0,
            mode: crabitty_session_proto::msg::SnapshotMode::Bytes,
            input_ack: 0,
            container: b"HMSSnot a container".to_vec(),
        })
    };
    d.send(bad());
    assert_eq!(
        d.recv_control(T, |c| matches!(c, ControlMsg::ResyncRequest { .. })),
        Some(ControlMsg::ResyncRequest { pane: PaneId(100) })
    );
    d.send(bad());
    assert_violation(&link, &mut d);
    assert_eq!(link.stats().snapshots_refused, 2);
}
