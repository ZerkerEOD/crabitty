//! A window as a session (0x6F, 0x9E, 0x9F, 0xB7; feature `CLIENT_ENV`;
//! and 0xB9, feature `PRELUDE`): the numbers and the bits, and the caps at
//! their edges in the sender and in the receiver. The golden bytes of one sample of each kind are in
//! `golden.rs` with every other kind.
#![cfg(feature = "codec")]

#[allow(dead_code)] // the golden test uses the rest
mod support;

use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_proto::window_session::{
    ENV_NAME_MAX, ENV_TOTAL_MAX, ENV_VALUE_MAX, ENV_VARS_MAX,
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
    decode(&out, features::CLIENT_ENV) == Ok(Some(m))
}

/// The sender refuses `c`, and the receiver refuses its raw frames.
fn refused(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let sender = Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut Vec::new())
        .is_err();
    let k = kind_of(&m).1;
    let receiver = matches!(
        decode(&raw(k, &body(c)), features::CLIENT_ENV),
        Err(ProtoError::TooLarge { .. } | ProtoError::Malformed(_))
    );
    sender && receiver
}

fn env(vars: Vec<(String, String)>) -> ControlMsg {
    ControlMsg::ClientEnv { vars }
}

#[test]
fn the_kinds_have_their_numbers_and_need_the_bit() {
    assert_eq!(features::CLIENT_ENV, 1 << 20);
    assert_eq!(
        features::OFFERED & features::CLIENT_ENV,
        features::CLIENT_ENV,
        "offered on every platform"
    );
    let want: &[(u8, &str)] = &[
        (0x6F, "ClientEnv"),
        (0x9E, "NewSessionLayout"),
        (0x9F, "SessionBuilt"),
        (0xB7, "BreakTab"),
    ];
    let all = samples::window_session();
    assert_eq!(all.len(), want.len());
    let l = Limits::default();
    for (c, (kind, name)) in all.iter().zip(want) {
        let m = Message::Control(c.clone());
        assert_eq!(kind_of(&m), (Lane::Control, *kind, *name));
        assert_eq!(m.required_feature(), features::CLIENT_ENV, "{name}");
        let wire = raw(*kind, &body(c));
        assert_eq!(
            decode(&wire, features::OFFERED & !features::CLIENT_ENV),
            Err(ProtoError::Feature(features::CLIENT_ENV)),
            "{name}"
        );
        assert_eq!(
            decode(&wire, features::CLIENT_ENV),
            Ok(Some(m.clone())),
            "{name}"
        );
        // The environment and a whole layout are large control kinds.
        let large = ["ClientEnv", "NewSessionLayout"].contains(name);
        assert_eq!(
            m.size_cap(&l) == l.large_control_bytes,
            large,
            "{name}: its cap"
        );
    }
}

#[test]
fn an_environment_holds_at_most_its_variables_and_bytes() {
    let n = |count: usize| -> Vec<(String, String)> {
        (0..count).map(|i| (format!("V{i}"), "x".into())).collect()
    };
    assert!(passes(&env(n(ENV_VARS_MAX))));
    assert!(refused(&env(n(ENV_VARS_MAX + 1))));
    assert!(passes(&env(vec![("N".repeat(ENV_NAME_MAX), "v".into())])));
    assert!(refused(&env(vec![(
        "N".repeat(ENV_NAME_MAX + 1),
        "v".into()
    )])));
    assert!(passes(&env(vec![("A".into(), "v".repeat(ENV_VALUE_MAX))])));
    assert!(refused(&env(vec![(
        "A".into(),
        "v".repeat(ENV_VALUE_MAX + 1)
    )])));
    // Every name and value together: exactly the limit, then one byte
    // more in a variable of its own.
    let per = ENV_TOTAL_MAX / 8;
    let mut all: Vec<(String, String)> = (0..8u8)
        .map(|i| (char::from(b'A' + i).to_string(), "v".repeat(per - 1)))
        .collect();
    assert!(passes(&env(all.clone())));
    all.push(("Z".into(), String::new()));
    assert!(refused(&env(all)));
    // Forbidden bytes refuse the whole message, wherever they are.
    for (k, v) in [("", "v"), ("A=B", "v"), ("A\0", "v"), ("A", "v\0")] {
        let mut vars = n(3);
        vars.push((k.into(), v.into()));
        assert!(refused(&env(vars)), "{k:?}={v:?}");
    }
    // An empty environment is a valid one.
    assert!(passes(&env(Vec::new())));
}

#[test]
fn a_layout_request_and_its_answer_hold_at_most_their_lists() {
    let l = Limits::default();
    let most = l.layout_panes + l.layout_tray;
    let layout_req = |launches: usize, name: Option<String>| ControlMsg::NewSessionLayout {
        layout: samples::layout(),
        name,
        free_name: false,
        launches: vec![Launch::default(); launches],
    };
    // The codec bounds the list; the daemon checks it against the
    // document.
    assert!(passes(&layout_req(most, None)));
    assert!(refused(&layout_req(most + 1, None)));
    assert!(passes(&layout_req(1, Some("n".repeat(64)))));
    assert!(refused(&layout_req(1, Some("n".repeat(65)))));
    let bad_launch = ControlMsg::NewSessionLayout {
        layout: samples::layout(),
        name: None,
        free_name: true,
        launches: vec![Launch {
            profile: Some("p".repeat(65)),
            ..Launch::default()
        }],
    };
    assert!(refused(&bad_launch));
    let built = |tabs: usize, panes: usize| ControlMsg::SessionBuilt {
        session: SessionId(1),
        name: "s".into(),
        tabs: vec![TabId(1); tabs],
        panes: vec![PaneId(1); panes],
    };
    assert!(passes(&built(l.layout_tabs, most)));
    assert!(refused(&built(l.layout_tabs + 1, 1)));
    assert!(refused(&built(1, most + 1)));
    let brk = |name: &str| ControlMsg::BreakTab {
        tab: TabId(1),
        name: Some(name.into()),
        free_name: false,
    };
    assert!(passes(&brk(&"n".repeat(64))));
    assert!(refused(&brk(&"n".repeat(65))));
}

#[test]
fn a_layout_request_too_deep_is_refused_before_it_is_decoded() {
    use crabitty_session_proto::intent::Axis;
    use crabitty_session_proto::layout::Node;
    let mut doc = samples::layout();
    let mut node = Node::Leaf(PaneId(3));
    for _ in 0..(Limits::default().layout_depth + 1) {
        node = Node::Split {
            axis: Axis::Vertical,
            ratio_bits: 0.5f32.to_bits(),
            first: Box::new(Node::Leaf(PaneId(3))),
            second: Box::new(node),
        };
    }
    doc.tabs[1].root = node;
    let c = ControlMsg::NewSessionLayout {
        layout: doc,
        name: None,
        free_name: false,
        launches: Vec::new(),
    };
    assert_eq!(
        decode(&raw(0x9E, &body(&c)), features::CLIENT_ENV),
        Err(ProtoError::Layout("tree too deep"))
    );
}

#[test]
fn an_environment_is_redacted_in_debug() {
    let c = env(vec![("API_TOKEN".into(), "TESTKEY-secret-value".into())]);
    let text = format!("{c:?}");
    assert!(!text.contains("TESTKEY-secret-value"), "{text}");
    assert!(!text.contains("API_TOKEN"), "{text}");
}

#[test]
fn a_layout_with_first_lines_has_its_number_its_bit_and_its_cap() {
    use crabitty_session_proto::window_session::PRELUDES_TOTAL_MAX;
    assert_eq!(features::PRELUDE, 1 << 22);
    assert_eq!(features::OFFERED & features::PRELUDE, features::PRELUDE);
    let all = samples::prelude();
    assert_eq!(all.len(), 1);
    let c = &all[0];
    let m = Message::Control(c.clone());
    assert_eq!(kind_of(&m), (Lane::Control, 0xB9, "NewSessionLayout2"));
    assert_eq!(m.required_feature(), features::PRELUDE);
    let l = Limits::default();
    assert_eq!(m.size_cap(&l), l.large_control_bytes);
    let wire = raw(0xB9, &body(c));
    assert_eq!(
        decode(&wire, features::OFFERED & !features::PRELUDE),
        Err(ProtoError::Feature(features::PRELUDE))
    );
    assert_eq!(decode(&wire, features::PRELUDE), Ok(Some(m)));
    // The first lines together: exactly the limit passes, one byte more
    // does not, in the sender and in the receiver.
    let with = |preludes: Vec<Vec<u8>>| ControlMsg::NewSessionLayout2 {
        layout: samples::layout(),
        name: None,
        free_name: true,
        launches: vec![Launch::default(); preludes.len()],
        preludes,
    };
    let fits = with(vec![vec![b'x'; PRELUDES_TOTAL_MAX / 2]; 2]);
    let wire = raw(0xB9, &body(&fits));
    assert_eq!(
        decode(&wire, features::PRELUDE),
        Ok(Some(Message::Control(fits.clone())))
    );
    let over = with(vec![
        vec![b'x'; PRELUDES_TOTAL_MAX / 2],
        vec![b'x'; PRELUDES_TOTAL_MAX / 2 + 1],
    ]);
    assert!(
        Encoder::new(MAX_MAX_FRAME, false)
            .encode(&Message::Control(over.clone()), &mut Vec::new())
            .is_err()
    );
    assert!(matches!(
        decode(&raw(0xB9, &body(&over)), features::PRELUDE),
        Err(ProtoError::TooLarge { .. })
    ));
    // The kept text is redacted in debug output, as a screen is.
    let text = format!("{c:?}");
    assert!(text.contains("preludes: <redacted>"), "{text}");
}
