//! The command-record kinds (0xE0 to 0xE3): the numbers, the bits, the
//! variant indices of the nested enums as `WIRE.md` gives them, the bounds
//! of a reply, and hostile bodies. The per-field caps and the round trips
//! of every kind are in `phase6.rs`, with the other kinds from 0x70.
#![cfg(feature = "codec")]

use crabitty_session_proto::command::{
    CALL_MESSAGE_MAX, COMMAND_TEXT_MAX, COMMAND_TEXT_TOTAL_MAX, CommandRec, CommandRows,
    CommandState, MarkLevel, RECORDS_MAX, Refusal, RowsLost,
};
use crabitty_session_proto::ids::{Instance, PaneId};
use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_proto::{
    Decoder, Encoder, FrameHeader, Lane, Limits, MAX_MAX_FRAME, Message, ProtoError, features,
    kind_of,
};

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

fn rec(id: u64, command: usize, cwd: usize) -> CommandRec {
    CommandRec {
        id,
        instance: Instance(1),
        state: CommandState::Finished,
        command: Some("c".repeat(command)),
        cwd: Some("d".repeat(cwd)),
        exit_code: Some(i32::MIN),
        started_ms: u64::MAX,
        ended_ms: Some(u64::MAX),
        duration_ms: Some(u64::MAX),
        alt_screen: true,
        rows: CommandRows::Known {
            epoch: u64::MAX,
            first: u64::MAX,
            end: u64::MAX,
            clipped: true,
        },
    }
}

fn reply(records: Vec<CommandRec>) -> ControlMsg {
    ControlMsg::CommandsReply {
        call: u32::MAX,
        pane: PaneId(u64::MAX),
        instance: Instance(u32::MAX),
        marks: MarkLevel::Full,
        at_prompt: true,
        running: Some(u64::MAX),
        oldest: u64::MAX,
        newest: u64::MAX,
        records,
    }
}

fn request() -> ControlMsg {
    ControlMsg::CommandsRequest {
        call: 1,
        pane: PaneId(2),
        after: 3,
        max: 4,
    }
}

fn error() -> ControlMsg {
    ControlMsg::CallError {
        call: 1,
        name: Refusal::NotFound,
        message: "no such pane".into(),
    }
}

#[test]
fn the_kinds_and_their_bits_are_the_numbers_of_the_wire_document() {
    let kind = |c: ControlMsg| {
        let m = Message::Control(c);
        (kind_of(&m).1, kind_of(&m).2, m.required_feature())
    };
    assert_eq!(
        kind(request()),
        (0xE0, "CommandsRequest", features::COMMANDS)
    );
    assert_eq!(
        kind(reply(Vec::new())),
        (0xE1, "CommandsReply", features::COMMANDS)
    );
    assert_eq!(kind(error()), (0xE2, "CallError", features::COMMANDS));
    assert_eq!(
        kind(ControlMsg::CallCancel { call: 1 }),
        (0xE3, "CallCancel", features::CONTROL)
    );
    assert_eq!((features::COMMANDS, features::CONTROL), (1 << 16, 1 << 17));
    assert_eq!((RECORDS_MAX, COMMAND_TEXT_MAX), (128, 4096));
    assert_eq!((COMMAND_TEXT_TOTAL_MAX, CALL_MESSAGE_MAX), (65_536, 256));
    let l = Limits::default();
    assert_eq!(
        Message::Control(reply(Vec::new())).size_cap(&l),
        l.large_control_bytes
    );
    assert_eq!(Message::Control(request()).size_cap(&l), l.control_bytes);
    assert_eq!(Message::Control(error()).size_cap(&l), l.control_bytes);
}

/// A peer that did not negotiate `COMMANDS` cannot send or be sent the
/// kinds: its decoder refuses them. `CallError` is the one kind two bits
/// allow: it also answers the calls of `CONTROL`. `CallCancel` needs
/// `CONTROL`.
#[test]
fn a_peer_without_the_bit_refuses_the_kinds() {
    let neither = features::OFFERED & !features::COMMANDS & !features::CONTROL;
    for c in [request(), reply(vec![rec(1, 3, 3)]), error()] {
        let k = kind_of(&Message::Control(c.clone())).1;
        let wire = raw(k, &body(&c));
        assert_eq!(
            decode(&wire, features::COMMANDS),
            Ok(Some(Message::Control(c.clone())))
        );
        for have in [0, features::ALL_V1, neither] {
            assert_eq!(
                decode(&wire, have),
                Err(ProtoError::Feature(features::COMMANDS)),
                "{c:?} with {have:#x}"
            );
        }
        let with_control = decode(&wire, features::CONTROL);
        if matches!(c, ControlMsg::CallError { .. }) {
            assert_eq!(with_control, Ok(Some(Message::Control(c.clone()))));
        } else {
            assert_eq!(
                with_control,
                Err(ProtoError::Feature(features::COMMANDS)),
                "{c:?}"
            );
        }
    }
    let cancel = ControlMsg::CallCancel { call: 9 };
    let wire = raw(0xE3, &body(&cancel));
    assert_eq!(
        decode(&wire, features::OFFERED & !features::CONTROL),
        Err(ProtoError::Feature(features::CONTROL))
    );
    assert_eq!(
        decode(&wire, features::CONTROL),
        Ok(Some(Message::Control(cancel)))
    );
}

fn enum_line(doc: &str, name: &str) -> Vec<(u8, String)> {
    let prefix = format!("- `{name}`: ");
    let line = doc
        .lines()
        .find_map(|l| l.strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("{name} not in WIRE.md 6"));
    line.split(", ")
        .map(|v| {
            let (i, n) = v.split_once(' ').unwrap();
            let n = n.strip_prefix('`').unwrap().strip_suffix('`').unwrap();
            (i.parse().unwrap(), n.to_string())
        })
        .collect()
}

fn indices<T: serde::Serialize + std::fmt::Debug>(all: &[T]) -> Vec<(u8, String)> {
    all.iter()
        .map(|v| (postcard::to_stdvec(v).unwrap()[0], format!("{v:?}")))
        .collect()
}

/// The order of the variants is the wire: each plain enum's indices are
/// the ones `WIRE.md` lists.
#[test]
fn the_enum_indices_are_the_documented_ones() {
    let doc = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/WIRE.md")).unwrap();
    assert_eq!(
        enum_line(&doc, "CommandState"),
        indices(&[
            CommandState::Running,
            CommandState::Finished,
            CommandState::Superseded,
            CommandState::PaneExited,
        ])
    );
    assert_eq!(
        enum_line(&doc, "RowsLost"),
        indices(&[RowsLost::Evicted, RowsLost::Erased, RowsLost::Untracked])
    );
    assert_eq!(
        enum_line(&doc, "MarkLevel"),
        indices(&[MarkLevel::None, MarkLevel::Prompt, MarkLevel::Full])
    );
    let refusals = enum_line(&doc, "Refusal");
    assert_eq!(refusals, indices(&Refusal::ALL));
    assert_eq!(refusals.len(), 21);
    for (i, r) in Refusal::ALL.iter().enumerate() {
        assert_eq!(usize::from(refusals[i].0), i, "{r:?}");
    }
    // `CommandRows`: 0 `Known`, 1 `Lost`.
    let known = CommandRows::Known {
        epoch: 1,
        first: 2,
        end: 3,
        clipped: true,
    };
    assert_eq!(postcard::to_stdvec(&known).unwrap(), [0, 1, 2, 3, 1]);
    assert_eq!(
        postcard::to_stdvec(&CommandRows::Lost(RowsLost::Untracked)).unwrap(),
        [1, 2]
    );
    // Every refusal travels and comes back.
    for r in Refusal::ALL {
        let c = ControlMsg::CallError {
            call: 5,
            name: r,
            message: r.name().into(),
        };
        assert_eq!(
            decode(&raw(0xE2, &body(&c)), features::COMMANDS),
            Ok(Some(Message::Control(c)))
        );
    }
}

/// The text of a whole reply is bounded as the text of one pane's ring is:
/// 64 KiB over `command` and `cwd` of every record.
#[test]
fn a_reply_holds_at_most_64_kib_of_text() {
    let ok = |c: &ControlMsg| {
        let m = Message::Control(c.clone());
        let mut out = Vec::new();
        Encoder::new(MAX_MAX_FRAME, false)
            .encode(&m, &mut out)
            .is_ok()
            && decode(&out, features::COMMANDS) == Ok(Some(m))
    };
    let no = |c: &ControlMsg| {
        let sender = Encoder::new(MAX_MAX_FRAME, false)
            .encode(&Message::Control(c.clone()), &mut Vec::new())
            .is_err();
        let got = decode(&raw(0xE1, &body(c)), features::COMMANDS);
        sender && matches!(got, Err(ProtoError::TooLarge { .. }))
    };
    // Eight records of 4096 + 4096 bytes: exactly 64 KiB.
    let full: Vec<CommandRec> = (0..8).map(|i| rec(i, 4096, 4096)).collect();
    assert!(ok(&reply(full.clone())));
    let mut over = full.clone();
    over.push(rec(9, 1, 0));
    assert!(no(&reply(over)));
    let mut over = full;
    over.push(rec(9, 0, 1));
    assert!(no(&reply(over)));
    // The most records, each with 512 bytes of text: 64 KiB again.
    let many: Vec<CommandRec> = (0..128).map(|i| rec(i, 256, 256)).collect();
    assert!(ok(&reply(many.clone())));
    let mut over = many;
    over[127] = rec(127, 257, 256);
    assert!(no(&reply(over)));
    // One record over the count, with no text at all.
    let mut none: Vec<CommandRec> = (0..129).map(|i| rec(i, 0, 0)).collect();
    assert!(no(&reply(none.clone())));
    none.pop();
    assert!(ok(&reply(none)));
    // A text field one byte over its own cap.
    assert!(no(&reply(vec![rec(1, 4097, 0)])));
    assert!(no(&reply(vec![rec(1, 0, 4097)])));
}

/// Out-of-range numbers in a request do not close the connection: the
/// daemon answers them. Every value of `max` and `after` decodes.
#[test]
fn a_request_with_any_numbers_decodes() {
    for (after, max) in [(0, 0), (u64::MAX, u16::MAX), (1, 129), (7, 1)] {
        let c = ControlMsg::CommandsRequest {
            call: u32::MAX,
            pane: PaneId(u64::MAX),
            after,
            max,
        };
        assert_eq!(
            decode(&raw(0xE0, &body(&c)), features::COMMANDS),
            Ok(Some(Message::Control(c)))
        );
    }
}

#[test]
fn hostile_bodies_are_refused_without_the_claimed_allocation() {
    let good = body(&reply(vec![rec(1, 2, 2)]));
    let mut cases: Vec<(&str, u8, Vec<u8>)> = Vec::new();
    // A record count far over the bytes that follow.
    let head = body(&reply(Vec::new()));
    for claimed in [129u32, 100_000, u32::MAX] {
        let mut b = head[..head.len() - 1].to_vec();
        b.extend_from_slice(&postcard::to_stdvec(&claimed).unwrap());
        cases.push(("record count", 0xE1, b));
    }
    // A message length over what follows.
    let mut b = postcard::to_stdvec(&(1u32, 2u8)).unwrap();
    b.extend_from_slice(&postcard::to_stdvec(&u32::MAX).unwrap());
    b.push(b'x');
    cases.push(("message length", 0xE2, b));
    // An unknown refusal, state, level and rows variant.
    cases.push(("refusal 21", 0xE2, vec![1, 21, 0]));
    for marks in [3u8, 0x7F] {
        // call, pane, instance, marks, ...
        let mut b = postcard::to_stdvec(&(1u32, 2u64, 3u32)).unwrap();
        b.push(marks);
        b.extend_from_slice(&[0, 0, 0, 0, 0]);
        cases.push(("mark level", 0xE1, b));
    }
    for state in [4u8, 0x7F] {
        // One record whose state index is unknown.
        let mut b = postcard::to_stdvec(&(1u32, 2u64, 3u32)).unwrap();
        b.extend_from_slice(&[2, 0, 0, 0, 0, 1]);
        b.extend_from_slice(&[1, 1, state, 0, 0, 0, 0, 0, 0, 0, 1, 2]);
        cases.push(("command state", 0xE1, b));
    }
    for rows in [[2u8, 0], [1, 3]] {
        let mut b = postcard::to_stdvec(&(1u32, 2u64, 3u32)).unwrap();
        b.extend_from_slice(&[2, 0, 0, 0, 0, 1]);
        b.extend_from_slice(&[1, 1, 1, 0, 0, 0, 0, 0, 0, 0]);
        b.extend_from_slice(&rows);
        cases.push(("rows", 0xE1, b));
    }
    // Text that is not UTF-8.
    let mut b = postcard::to_stdvec(&(1u32, 2u8)).unwrap();
    b.extend_from_slice(&[2, 0xFF, 0xFE]);
    cases.push(("message bytes", 0xE2, b));
    for (what, k, b) in cases {
        let r = decode(&raw(k, &b), features::COMMANDS | features::CONTROL);
        assert!(r.is_err(), "{what}: {r:?}");
    }
    // The well-formed twin of the hand-built bodies decodes, so the cases
    // above fail for the reason they name.
    let mut b = postcard::to_stdvec(&(1u32, 2u64, 3u32)).unwrap();
    b.extend_from_slice(&[2, 0, 0, 0, 0, 1]);
    b.extend_from_slice(&[1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 2]);
    assert!(matches!(
        decode(&raw(0xE1, &b), features::COMMANDS),
        Ok(Some(Message::Control(ControlMsg::CommandsReply { .. })))
    ));
    // Every cut of a good body, and one byte more, is refused.
    for cut in 0..good.len() {
        assert!(decode(&raw(0xE1, &good[..cut]), features::COMMANDS).is_err());
    }
    let mut more = good;
    more.push(0);
    assert!(decode(&raw(0xE1, &more), features::COMMANDS).is_err());
}
