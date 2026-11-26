//! Who is attached (0xD3, feature `ROSTER`): the number and bit, the caps
//! of a roster, its worst case against its byte budget, and the variant
//! indices `WIRE.md` gives `RosterWho`. The round trip of the sample and
//! the refusal without the bit are in `phase6.rs`, with the other kinds
//! from 0x70.
#![cfg(feature = "codec")]

use crabitty_session_proto::ids::{ClientId, PaneId, SessionId};
use crabitty_session_proto::msg::{ClientKind, ControlMsg, Role};
use crabitty_session_proto::sharing::{
    ROSTER_BYTES_MAX, ROSTER_ENTRIES_MAX, ROSTER_LABEL_MAX, RosterEntry, RosterWho,
};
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

/// The largest entry there can be: every number at its widest, the
/// longest label.
fn widest(label: usize) -> RosterEntry {
    RosterEntry {
        client: ClientId(u64::MAX),
        me: false,
        who: RosterWho::Account,
        label: "l".repeat(label),
        kind: ClientKind::Mobile,
        role: Role::ReadOnly,
        focused: Some(PaneId(u64::MAX)),
        typing: true,
    }
}

fn roster(entries: usize, label: usize) -> ControlMsg {
    ControlMsg::Roster {
        session: SessionId(u64::MAX),
        entries: (0..entries).map(|_| widest(label)).collect(),
    }
}

/// The sender takes `c`, and the receiver gets it back from its frame.
fn passes(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let mut out = Vec::new();
    if Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut out)
        .is_err()
    {
        return false;
    }
    decode(&out, features::ROSTER) == Ok(Some(m))
}

/// The sender refuses `c`, and the receiver refuses its raw frame.
fn refused(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let sender = Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut Vec::new())
        .is_err();
    let k = kind_of(&m).1;
    let receiver = matches!(
        decode(&raw(k, &body(c)), features::ROSTER),
        Err(ProtoError::TooLarge { .. })
    );
    sender && receiver
}

#[test]
fn the_kind_and_its_bit_are_the_numbers_of_the_wire_document() {
    let m = Message::Control(roster(1, 4));
    assert_eq!(kind_of(&m), (Lane::Control, 0xD3, "Roster"));
    assert_eq!(features::ROSTER, 1 << 25);
    assert_eq!(m.required_feature(), features::ROSTER);
    assert!(!m.feature_negotiated(features::OFFERED & !features::ROSTER));
    // Sharing's own bit does not carry it, nor the other way round.
    assert!(!m.feature_negotiated(features::SHARING));
    assert!(decode(&raw(0xD3, &body(&roster(1, 4))), features::SHARING).is_err());
    assert_eq!(
        decode(&raw(0xD3, &body(&roster(1, 4))), features::ROSTER),
        Ok(Some(m))
    );
}

#[test]
fn a_full_roster_fits_its_budget_and_every_cap_holds_at_its_edge() {
    // Twenty-four entries, each as wide as it can be: one message, under
    // 4 KiB with room to spare.
    let full = roster(ROSTER_ENTRIES_MAX, ROSTER_LABEL_MAX);
    assert!(passes(&full));
    let len = body(&full).len();
    assert!(len <= ROSTER_BYTES_MAX, "{len} bytes");
    // An empty roster is a roster (the session's last client left while
    // the message was made).
    assert!(passes(&roster(0, 0)));
    // One over, field by field.
    assert!(refused(&roster(ROSTER_ENTRIES_MAX + 1, 1)));
    assert!(refused(&roster(1, ROSTER_LABEL_MAX + 1)));
}

#[test]
fn the_entry_has_the_fields_and_indices_of_the_wire_document() {
    // `RosterWho`: 0 `Owner`, 1 `Device`, 2 `Account`.
    let first = |w: RosterWho| postcard::to_stdvec(&w).unwrap()[0];
    assert_eq!(first(RosterWho::Owner), 0);
    assert_eq!(first(RosterWho::Device), 1);
    assert_eq!(first(RosterWho::Account), 2);
    // The fields in order: client, me, who, label, kind, role, focused,
    // typing. Nothing else: no time, no count, no size, no number of an
    // account or a process.
    let e = RosterEntry {
        client: ClientId(5),
        me: true,
        who: RosterWho::Device,
        label: "ab".into(),
        kind: ClientKind::Tui,
        role: Role::ReadOnly,
        focused: Some(PaneId(9)),
        typing: true,
    };
    assert_eq!(
        postcard::to_stdvec(&e).unwrap(),
        [5, 1, 1, 2, b'a', b'b', 1, 1, 1, 9, 1]
    );
    let none = RosterEntry {
        focused: None,
        typing: false,
        ..e
    };
    assert_eq!(
        postcard::to_stdvec(&none).unwrap(),
        [5, 1, 1, 2, b'a', b'b', 1, 1, 0, 0]
    );
    // A hostile count is refused before anything is allocated for it.
    let mut b = vec![7u8]; // session 7
    b.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F]);
    assert!(decode(&raw(0xD3, &b), features::ROSTER).is_err());
}
