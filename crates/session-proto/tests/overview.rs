//! The overview (0x1D, 0x1E, 0x38, 0x39; feature `OVERVIEW`): the numbers
//! and the bit, the caps of a tree and of a peek's container at their
//! edges, in the sender and in the receiver. The golden bytes are in
//! `golden.rs` with every other kind.
#![cfg(feature = "codec")]

use crabitty_session_proto::ids::{Instance, PaneId, SessionId, TabId};
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::msg::{ControlMsg, SessionInfo};
use crabitty_session_proto::overview::{
    PEEK_CONTAINER_MAX, PROGRAM_MAX, TREE_BYTES_MAX, TreePane, TreeSession, TreeTab, tree_body_len,
};
use crabitty_session_proto::text::{PATH_MAX, TITLE_MAX};
use crabitty_session_proto::{
    Decoder, Encoder, FrameHeader, Lane, Limits, MAX_MAX_FRAME, Message, ProtoError, features,
    kind_of,
};

fn body(c: &ControlMsg) -> Vec<u8> {
    let b = postcard::to_stdvec(c).unwrap();
    let idx_len = b.iter().position(|x| x & 0x80 == 0).unwrap() + 1;
    b[idx_len..].to_vec()
}

/// One frame of `body`, or as many as the 1 MiB frame cap needs.
fn raw(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut w = Vec::new();
    let chunks: Vec<&[u8]> = if body.is_empty() {
        vec![body]
    } else {
        body.chunks(MAX_MAX_FRAME as usize).collect()
    };
    for (i, c) in chunks.iter().enumerate() {
        let more = i + 1 < chunks.len();
        w.extend_from_slice(
            &FrameHeader {
                len: u32::try_from(c.len()).unwrap(),
                lane: Lane::Control,
                kind,
                flags: u8::from(more),
            }
            .to_bytes(),
        );
        w.extend_from_slice(c);
    }
    w
}

fn decode(wire: &[u8], features: u64) -> Result<Option<Message>, ProtoError> {
    let mut d = Decoder::new(Limits::default());
    d.set_features(features);
    d.set_max_frame(MAX_MAX_FRAME);
    d.push(wire)?;
    d.next()
}

fn info(name: &str) -> SessionInfo {
    SessionInfo {
        id: SessionId(1),
        name: name.into(),
        tabs: 1,
        panes: 1,
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
        clients: 0,
        created_ms: 1,
        last_attached_ms: None,
        dormant: false,
        tmux: false,
        last_active_ms: None,
        running: false,
    }
}

fn pane(p: u64, title: usize, cwd: usize, program: usize) -> TreePane {
    TreePane {
        pane: PaneId(p),
        title: "t".repeat(title),
        cwd: Some("c".repeat(cwd)),
        program: "p".repeat(program),
        cols: 80,
        rows: 24,
        focused: false,
        running: None,
        exited: false,
        command_since_ms: None,
    }
}

fn tree(sessions: Vec<TreeSession>) -> ControlMsg {
    ControlMsg::SessionTree {
        sessions,
        truncated: false,
    }
}

fn one(tabs: Vec<TreeTab>, parked: Vec<TreePane>) -> ControlMsg {
    tree(vec![TreeSession {
        info: info("work"),
        tabs,
        parked,
    }])
}

fn tab(id: u64, panes: Vec<TreePane>) -> TreeTab {
    TreeTab {
        tab: TabId(id),
        name: None,
        active: false,
        panes,
    }
}

/// The sender takes `c`, and the receiver gets it back from its frames.
fn passes(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let mut out = Vec::new();
    if Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut out)
        .is_err()
    {
        return false;
    }
    decode(&out, features::OVERVIEW) == Ok(Some(m))
}

/// The sender refuses `c`, and the receiver refuses its raw frames.
fn refused(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let sender = Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut Vec::new())
        .is_err();
    let k = kind_of(&m).1;
    let receiver = matches!(
        decode(&raw(k, &body(c)), features::OVERVIEW),
        Err(ProtoError::TooLarge { .. })
    );
    sender && receiver
}

fn peeked(len: usize) -> ControlMsg {
    ControlMsg::PanePeeked {
        call: u32::MAX,
        pane: PaneId(u64::MAX),
        instance: Instance(u32::MAX),
        cols: u16::MAX,
        rows: u16::MAX,
        container: vec![0xA5; len],
    }
}

#[test]
fn overview_kinds_need_the_bit() {
    assert_eq!(features::OVERVIEW, 1 << 18);
    assert_eq!(
        features::OFFERED & features::OVERVIEW,
        features::OVERVIEW,
        "offered on every platform"
    );
    let all = [
        (
            ControlMsg::TreeRequest { dormant: false },
            0x1D,
            "TreeRequest",
        ),
        (one(vec![], vec![]), 0x1E, "SessionTree"),
        (
            ControlMsg::PanePeek {
                call: 1,
                session: SessionId(1),
                pane: PaneId(2),
            },
            0x38,
            "PanePeek",
        ),
        (peeked(8), 0x39, "PanePeeked"),
    ];
    for (c, kind, name) in all {
        let m = Message::Control(c.clone());
        assert_eq!(kind_of(&m), (Lane::Control, kind, name));
        assert_eq!(m.required_feature(), features::OVERVIEW, "{name}");
        assert!(m.feature_negotiated(features::OVERVIEW), "{name}");
        assert!(
            !m.feature_negotiated(features::OFFERED & !features::OVERVIEW),
            "{name}"
        );
        // A receiver that did not negotiate the bit closes on the kind;
        // one that did takes it.
        let wire = raw(kind, &body(&c));
        assert_eq!(
            decode(&wire, features::OFFERED & !features::OVERVIEW),
            Err(ProtoError::Feature(features::OVERVIEW)),
            "{name}"
        );
        assert_eq!(decode(&wire, features::OVERVIEW), Ok(Some(m)), "{name}");
    }
    // The answers are large control kinds (1 MiB), the requests are not.
    let l = Limits::default();
    assert_eq!(
        Message::Control(one(vec![], vec![])).size_cap(&l),
        l.large_control_bytes
    );
    assert_eq!(
        Message::Control(peeked(0)).size_cap(&l),
        l.large_control_bytes
    );
    assert_eq!(
        Message::Control(ControlMsg::TreeRequest { dormant: true }).size_cap(&l),
        l.control_bytes
    );
    assert_eq!(TREE_BYTES_MAX, l.large_control_bytes);
}

#[test]
fn tree_caps_are_checked() {
    let l = Limits::default();
    // Every string at its cap passes; one byte more is refused.
    assert!(passes(&one(
        vec![TreeTab {
            name: Some("n".repeat(TITLE_MAX)),
            ..tab(1, vec![pane(1, TITLE_MAX, PATH_MAX, PROGRAM_MAX)])
        }],
        vec![],
    )));
    for p in [
        pane(1, TITLE_MAX + 1, 1, 1),
        pane(1, 1, PATH_MAX + 1, 1),
        pane(1, 1, 1, PROGRAM_MAX + 1),
    ] {
        assert!(refused(&one(vec![tab(1, vec![p.clone()])], vec![])));
        assert!(refused(&one(vec![], vec![p])));
    }
    assert!(refused(&one(
        vec![TreeTab {
            name: Some("n".repeat(TITLE_MAX + 1)),
            ..tab(1, vec![])
        }],
        vec![],
    )));
    assert!(refused(&tree(vec![TreeSession {
        info: info(&"s".repeat(65)),
        tabs: vec![],
        parked: vec![],
    }])));
    // Tabs per session: `layout_tabs`.
    let tabs = |n: u64| (0..n).map(|i| tab(i, vec![])).collect::<Vec<_>>();
    assert!(passes(&one(tabs(l.layout_tabs as u64), vec![])));
    assert!(refused(&one(tabs(l.layout_tabs as u64 + 1), vec![])));
    // Parked panes: `layout_tray`.
    let parked = |n: u64| (0..n).map(|i| pane(i, 0, 0, 0)).collect::<Vec<_>>();
    assert!(passes(&one(vec![], parked(l.layout_tray as u64))));
    assert!(refused(&one(vec![], parked(l.layout_tray as u64 + 1))));
    // Panes over the tabs and the tray together: `layout_panes`.
    let full = l.layout_panes - l.layout_tray;
    let split = |extra: usize| {
        one(
            vec![
                tab(1, parked((full / 2) as u64)),
                tab(2, parked((full - full / 2 + extra) as u64)),
            ],
            parked(l.layout_tray as u64),
        )
    };
    assert!(passes(&split(0)));
    assert!(refused(&split(1)));
}

#[test]
fn peek_container_is_capped() {
    assert_eq!(PEEK_CONTAINER_MAX, 983_040);
    let full = peeked(PEEK_CONTAINER_MAX);
    // The widest body still fits the large control cap.
    assert!(body(&full).len() <= Limits::default().large_control_bytes);
    assert!(passes(&full));
    assert!(refused(&peeked(PEEK_CONTAINER_MAX + 1)));
}

#[test]
fn the_tree_body_length_is_what_the_codec_sends() {
    let c = one(
        vec![tab(1, vec![pane(1, 10, 10, 10)])],
        vec![pane(2, 3, 3, 3)],
    );
    let ControlMsg::SessionTree {
        sessions,
        truncated,
    } = &c
    else {
        unreachable!()
    };
    assert_eq!(tree_body_len(sessions, *truncated), body(&c).len());
}
