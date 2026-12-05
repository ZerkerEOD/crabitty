//! Programs that drive sessions (0x63 to 0x6E, 0x99 to 0x9D; feature
//! `AUTOMATION`): the numbers and the bit, the caps at their edges in the
//! sender and in the receiver, and the variant indices of every nested
//! enum (pinned by `tests/fixtures/nested-automation.bin`). The golden
//! bytes of one sample of each kind are in `golden.rs` with every other
//! kind.
#![cfg(feature = "codec")]

#[allow(dead_code)] // the golden test uses the rest
mod support;

use std::path::Path;

use crabitty_session_proto::automation::{
    INPUT_ITEMS_MAX, INPUT_TEXT_MAX, InputItem, Key, KeyMods, KeyPress, PART_ROWS_MAX,
    PART_TEXT_MAX, ScreenPart, StyledRow, WATCH_PANES_MAX, WatchTarget,
};
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_proto::{
    Decoder, Encoder, FrameHeader, Lane, Limits, MAX_MAX_FRAME, MIN_MAX_FRAME, Message, ProtoError,
    features, kind_of,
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
    decode(&out, features::AUTOMATION) == Ok(Some(m))
}

/// The sender refuses `c`, and the receiver refuses its raw frames.
fn refused(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let sender = Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut Vec::new())
        .is_err();
    let k = kind_of(&m).1;
    let receiver = matches!(
        decode(&raw(k, &body(c)), features::AUTOMATION),
        Err(ProtoError::TooLarge { .. } | ProtoError::Malformed(_))
    );
    sender && receiver
}

#[test]
fn the_kinds_have_their_numbers_and_need_the_bit() {
    assert_eq!(features::AUTOMATION, 1 << 19);
    assert_eq!(
        features::OFFERED & features::AUTOMATION,
        features::AUTOMATION,
        "offered on every platform"
    );
    let want: &[(u8, &str)] = &[
        (0x63, "ManageLayout"),
        (0x64, "ManageDone"),
        (0x65, "TreeRequest2"),
        (0x66, "SessionTree2"),
        (0x67, "PaneCapture2"),
        (0x68, "PaneCaptured2"),
        (0x69, "NewSession2"),
        (0x6A, "Created2"),
        (0x6B, "ForgetDormant"),
        (0x6C, "ForgetDone"),
        (0x6D, "PaneInput"),
        (0x6E, "PaneInputDone"),
        (0x99, "ScreenWatch"),
        (0x9A, "ScreenAck"),
        (0x9B, "ScreenFrame"),
        (0x9C, "ScreenGone"),
        (0x9D, "ScreenUnwatch"),
    ];
    let all = samples::automation();
    assert_eq!(all.len(), want.len());
    let l = Limits::default();
    for (c, (kind, name)) in all.iter().zip(want) {
        let m = Message::Control(c.clone());
        assert_eq!(kind_of(&m), (Lane::Control, *kind, *name));
        assert_eq!(m.required_feature(), features::AUTOMATION, "{name}");
        assert!(m.feature_negotiated(features::AUTOMATION), "{name}");
        assert!(
            !m.feature_negotiated(features::OFFERED & !features::AUTOMATION),
            "{name}"
        );
        let wire = raw(*kind, &body(c));
        assert_eq!(
            decode(&wire, features::OFFERED & !features::AUTOMATION),
            Err(ProtoError::Feature(features::AUTOMATION)),
            "{name}"
        );
        assert_eq!(
            decode(&wire, features::AUTOMATION),
            Ok(Some(m.clone())),
            "{name}"
        );
        // The tree, a capture and a frame are large control kinds.
        let large = ["SessionTree2", "PaneCaptured2", "ScreenFrame"].contains(name);
        assert_eq!(
            m.size_cap(&l) == l.large_control_bytes,
            large,
            "{name}: its cap"
        );
    }
    // The numbers kept free stay unknown kinds (0x6F, 0x9E and 0x9F went
    // to a window as a session: `tests/window_session.rs`; 0xB8 to one
    // large paste: `tests/paste.rs`; 0xB9 to a restored window's first
    // lines: `tests/window_session.rs`; 0xBA to 0xBD to bring here:
    // `tests/move_shown_stats.rs`).
    for free in [0xBE, 0xBF] {
        assert!(
            matches!(
                decode(&raw(free, &[]), features::OFFERED),
                Err(ProtoError::Malformed(_))
            ),
            "0x{free:02X}"
        );
    }
}

fn row(text: usize, ansi: Option<usize>) -> StyledRow {
    StyledRow {
        text: "t".repeat(text),
        wrapped: false,
        ansi: ansi.map(|n| "a".repeat(n)),
    }
}

fn captured(part: ScreenPart) -> ControlMsg {
    ControlMsg::PaneCaptured2 {
        call: 1,
        pane: PaneId(1),
        instance: crabitty_session_proto::ids::Instance(1),
        epoch: 1,
        first: 0,
        cursor_row: 0,
        part,
        truncated: false,
        next: crabitty_session_proto::control::ReadCursor {
            instance: crabitty_session_proto::ids::Instance(1),
            epoch: 1,
            row: 0,
        },
    }
}

#[test]
fn a_capture_holds_at_most_its_rows_and_its_text() {
    // Rows and history together.
    let mut p = ScreenPart {
        rows: vec![row(1, None); PART_ROWS_MAX - 10],
        history: vec![row(1, Some(1)); 10],
        ..ScreenPart::default()
    };
    assert!(passes(&captured(p.clone())));
    p.history.push(row(0, None));
    assert!(refused(&captured(p)));
    // Text and colours together.
    let half = PART_TEXT_MAX / 2;
    let p = ScreenPart {
        rows: vec![row(half, Some(PART_TEXT_MAX - half))],
        ..ScreenPart::default()
    };
    assert!(passes(&captured(p)));
    let p = ScreenPart {
        rows: vec![row(half, Some(PART_TEXT_MAX - half + 1))],
        ..ScreenPart::default()
    };
    assert!(refused(&captured(p)));
}

#[test]
fn an_input_holds_at_most_its_items_and_its_text() {
    let input = |items| ControlMsg::PaneInput {
        call: 1,
        pane: PaneId(1),
        items,
    };
    let enter = InputItem::Key(KeyPress {
        key: Key::Enter,
        mods: KeyMods(KeyMods::KNOWN),
    });
    assert!(passes(&input(vec![enter.clone(); INPUT_ITEMS_MAX])));
    assert!(refused(&input(vec![enter; INPUT_ITEMS_MAX + 1])));
    assert!(refused(&input(Vec::new())));
    assert!(passes(&input(vec![InputItem::Text(
        "x".repeat(INPUT_TEXT_MAX)
    )])));
    assert!(refused(&input(vec![
        InputItem::Text("x".repeat(INPUT_TEXT_MAX)),
        InputItem::Paste("y".into()),
    ])));
    // Unknown modifier bits and function keys out of range.
    for key in [
        KeyPress {
            key: Key::Enter,
            mods: KeyMods(1 << 3),
        },
        KeyPress {
            key: Key::F(0),
            mods: KeyMods(0),
        },
        KeyPress {
            key: Key::F(13),
            mods: KeyMods(0),
        },
    ] {
        assert!(refused(&input(vec![InputItem::Key(key)])), "{key:?}");
    }
}

#[test]
fn a_watch_names_at_most_its_panes() {
    let watch = |n: usize| ControlMsg::ScreenWatch {
        watch: 1,
        panes: vec![
            WatchTarget {
                session: SessionId(1),
                pane: PaneId(2),
            };
            n
        ],
        styled: false,
        history: 0,
        interval_ms: 0,
    };
    assert!(passes(&watch(WATCH_PANES_MAX)));
    assert!(refused(&watch(WATCH_PANES_MAX + 1)));
}

#[test]
fn what_carries_screen_text_or_keys_is_redacted_in_debug() {
    for c in samples::automation() {
        let text = format!("{c:?}");
        for secret in ["$ ls", "older", "echo hi"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

/// Every variant of every nested enum, pinned by a fixture of its own so
/// the earlier fixtures stay as they were.
#[test]
fn nested_automation_enums_are_pinned_and_round_trip() {
    let mut bytes = Vec::new();
    let mut e = Encoder::new(MIN_MAX_FRAME, false);
    for c in samples::automation_nested() {
        e.encode(&Message::Control(c), &mut bytes).unwrap();
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nested-automation.bin");
    if std::env::var_os("SESSION_PROTO_BLESS").is_some() {
        std::fs::write(&path, &bytes).unwrap();
    }
    let want = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert!(want == bytes, "{} differs", path.display());
    let mut d = Decoder::new(Limits::default());
    d.set_features(features::AUTOMATION);
    d.push(&want).unwrap();
    for c in samples::automation_nested() {
        assert_eq!(d.next(), Ok(Some(Message::Control(c))));
    }
    assert_eq!(d.next(), Ok(None));
}
