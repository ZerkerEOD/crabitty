//! Panes connected with ssh (0xCC, feature `REMOTE_MARKS`): the number and
//! the bit, a peer without the bit never taking the kind, an intent that
//! does not open a pane refused, and every fact at its cap and one over in
//! the sender and in the receiver. The golden bytes of the sample are in
//! `golden.rs` with every other kind.
#![cfg(feature = "codec")]

#[allow(dead_code)] // the golden test uses the rest
mod support;

use crabitty_session_proto::ids::TabId;
use crabitty_session_proto::intent::{Intent, Launch};
use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_proto::remote::{
    ALIAS_MAX, DISTRO_MAX, GROUP_MAX, JUMP_MAX, RemoteSpawn, SOURCE_MAX, SshMarks, TARGET_MAX,
};
use crabitty_session_proto::{
    Decoder, Encoder, FrameHeader, Lane, Limits, MAX_MAX_FRAME, Message, ProtoError, features,
    kind_of,
};

use support::samples;

fn body(c: &ControlMsg) -> Vec<u8> {
    let b = postcard::to_stdvec(c).unwrap();
    let idx_len = b.iter().position(|x| x & 0x80 == 0).unwrap() + 1;
    b[idx_len..].to_vec()
}

fn raw(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut w = FrameHeader {
        len: u32::try_from(body.len()).unwrap(),
        lane: Lane::Control,
        kind,
        flags: 0,
    }
    .to_bytes()
    .to_vec();
    w.extend_from_slice(body);
    w
}

fn decode(wire: &[u8], features: u64) -> Result<Option<Message>, ProtoError> {
    let mut d = Decoder::new(Limits::default());
    d.set_features(features);
    d.set_max_frame(MAX_MAX_FRAME);
    d.push(wire)?;
    d.next()
}

fn passes(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let mut out = Vec::new();
    if Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut out)
        .is_err()
    {
        return false;
    }
    decode(&out, features::REMOTE_MARKS) == Ok(Some(m))
}

fn refused(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let sender = Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut Vec::new())
        .is_err();
    let k = kind_of(&m).1;
    let receiver = matches!(
        decode(&raw(k, &body(c)), features::REMOTE_MARKS),
        Err(ProtoError::TooLarge { .. } | ProtoError::Malformed(_))
    );
    sender && receiver
}

fn spawn() -> RemoteSpawn {
    RemoteSpawn {
        alias: "web".into(),
        wsl_distro: None,
        marks: SshMarks::Posix,
        target: None,
        jump: None,
        group: None,
        source: "dev.example.ssh".into(),
    }
}

fn with(remote: RemoteSpawn) -> ControlMsg {
    ControlMsg::IntentSsh {
        id: 1,
        rev: 0,
        intent: Intent::NewTab(Launch::default()),
        remote,
    }
}

/// Broken, this shows a kind under another number or name than
/// `WIRE.md` gives it, behind another bit, the bit not offered by this
/// build on some system, the intent given the 1 MiB cap, or the layout's
/// connections (one per pane of a whole window) not given it.
#[test]
fn the_kinds_have_their_numbers_and_bit() {
    assert_eq!(features::REMOTE_MARKS, 1 << 33);
    assert_ne!(features::OFFERED & features::REMOTE_MARKS, 0);
    let all = samples::remote_marks();
    assert_eq!(all.len(), 2);
    let l = Limits::default();
    let want = [
        ((Lane::Control, 0xCC, "IntentSsh"), l.control_bytes),
        (
            (Lane::Control, 0xCD, "LayoutRemotes"),
            l.large_control_bytes,
        ),
    ];
    for (c, (kind, cap)) in all.iter().zip(want) {
        let m = Message::Control(c.clone());
        assert_eq!(kind_of(&m), kind);
        assert_eq!(m.required_feature(), features::REMOTE_MARKS);
        assert_eq!(m.size_cap(&l), cap);
        assert!(passes(c));
    }
}

/// Broken, this shows a layout's connections taken with more entries
/// than a layout has launches, a launch index past them, or a connection
/// over its caps.
#[test]
fn the_layouts_connections_are_capped() {
    use crabitty_session_proto::remote::LAYOUT_REMOTES_MAX;
    let list = |remotes: Vec<(u32, RemoteSpawn)>| ControlMsg::LayoutRemotes { remotes };
    let last = u32::try_from(LAYOUT_REMOTES_MAX - 1).unwrap();
    assert!(passes(&list(vec![(0, spawn()), (last, spawn())])));
    let full: Vec<(u32, RemoteSpawn)> = (0..LAYOUT_REMOTES_MAX)
        .map(|i| (u32::try_from(i).unwrap(), spawn()))
        .collect();
    assert!(passes(&list(full.clone())));
    let mut more = full;
    more.push((0, spawn()));
    assert!(refused(&list(more)));
    assert!(refused(&list(vec![(last + 1, spawn())])));
    let bad = RemoteSpawn {
        alias: String::new(),
        ..spawn()
    };
    assert!(refused(&list(vec![(0, bad)])));
}

/// Broken, this shows a peer without the bit (an older daemon) taking the
/// kind: a window of this build would then send a message the daemon
/// closes the connection on, instead of opening plain ssh. The stream goes
/// on after the refusal.
#[test]
fn a_peer_without_the_bit_never_takes_the_kind() {
    for c in samples::remote_marks() {
        let m = Message::Control(c.clone());
        let wire = raw(kind_of(&m).1, &body(&c));
        let without = features::OFFERED & !features::REMOTE_MARKS;
        assert!(!m.feature_negotiated(without), "{m:?}");
        let mut d = Decoder::new(Limits::default());
        d.set_features(without);
        d.set_max_frame(MAX_MAX_FRAME);
        d.push(&wire).unwrap();
        d.push(&raw(0x04, &[7])).unwrap();
        assert_eq!(d.next(), Err(ProtoError::Feature(features::REMOTE_MARKS)));
        assert_eq!(
            d.next(),
            Ok(Some(Message::Control(ControlMsg::Ping { nonce: 7 }))),
            "the stream goes on"
        );
    }
}

/// Broken, this shows an ssh intent that opens no pane accepted (the
/// facts would then attach to a pane the daemon picks some other way), or
/// a split refused.
#[test]
fn only_an_intent_that_opens_a_pane_is_taken() {
    assert!(passes(&ControlMsg::IntentSsh {
        id: 1,
        rev: 0,
        intent: Intent::Split {
            pane: crabitty_session_proto::ids::PaneId(4),
            axis: crabitty_session_proto::intent::Axis::Vertical,
            launch: Launch::default(),
        },
        remote: spawn(),
    }));
    for i in [
        Intent::GotoTab { tab: TabId(1) },
        Intent::RespawnPane {
            pane: crabitty_session_proto::ids::PaneId(4),
        },
        Intent::DuplicateTab { tab: TabId(1) },
    ] {
        let c = ControlMsg::IntentSsh {
            id: 1,
            rev: 0,
            intent: i,
            remote: spawn(),
        };
        assert!(refused(&c), "{c:?}");
    }
}

/// Broken, this shows a fact of any length taken (a daemon would hold it
/// whole and build a command line from it), a NUL let through, or one at
/// its cap refused.
#[test]
fn every_fact_is_capped() {
    let at = RemoteSpawn {
        alias: "a".repeat(ALIAS_MAX),
        wsl_distro: Some("d".repeat(DISTRO_MAX)),
        marks: SshMarks::PowerShell,
        target: Some("t".repeat(TARGET_MAX)),
        jump: Some("j".repeat(JUMP_MAX)),
        group: Some("g".repeat(GROUP_MAX)),
        source: "s".repeat(SOURCE_MAX),
    };
    assert!(passes(&with(at.clone())));
    let over = [
        RemoteSpawn {
            alias: "a".repeat(ALIAS_MAX + 1),
            ..at.clone()
        },
        RemoteSpawn {
            alias: String::new(),
            ..at.clone()
        },
        RemoteSpawn {
            wsl_distro: Some("d".repeat(DISTRO_MAX + 1)),
            ..at.clone()
        },
        RemoteSpawn {
            target: Some("t".repeat(TARGET_MAX + 1)),
            ..at.clone()
        },
        RemoteSpawn {
            jump: Some("j".repeat(JUMP_MAX + 1)),
            ..at.clone()
        },
        RemoteSpawn {
            group: Some("g".repeat(GROUP_MAX + 1)),
            ..at.clone()
        },
        RemoteSpawn {
            source: "s".repeat(SOURCE_MAX + 1),
            ..at.clone()
        },
        RemoteSpawn {
            alias: "we\0b".into(),
            ..at.clone()
        },
    ];
    for r in over {
        assert!(refused(&with(r.clone())), "{r:?}");
    }
}
