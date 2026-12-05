//! Codec unit tests: fragmentation, lanes and priority, compression, and
//! the caps of spec 6.13 that the decoder enforces. Golden bytes for every
//! kind are in `tests/golden.rs`.

use super::*;
use crate::ids::{ChanId, SessionId};
use crate::msg::{BulkMsg, ControlMsg, InputMsg, PluginMsg};

const ALL: u64 = features::ALL_V1;

fn dec() -> Decoder {
    let mut d = Decoder::new(Limits::default());
    d.set_features(ALL);
    d
}

fn decode_all(d: &mut Decoder, bytes: &[u8]) -> Vec<Message> {
    d.push(bytes).unwrap();
    let mut v = Vec::new();
    while let Some(m) = d.next().unwrap() {
        v.push(m);
    }
    v
}

fn input(pane: u64, n: usize) -> Message {
    Message::Input(InputMsg::Input {
        pane: PaneId(pane),
        input_seq: 1,
        bytes: vec![b'x'; n],
    })
}

fn output(pane: u64, n: usize) -> Message {
    Message::Stream(StreamMsg::Output {
        pane: PaneId(pane),
        instance: Instance(1),
        seq: 0,
        input_ack: 0,
        records: (0..n).map(|i| (i % 251) as u8).collect(),
    })
}

fn blob(n: usize) -> Message {
    Message::Bulk(BulkMsg::HistoryPage {
        pane: PaneId(1),
        epoch: 0,
        first_row: 0,
        stale: false,
        container: (0..n).map(|i| (i * 7 % 256) as u8).collect(),
    })
}

fn ping(n: u64) -> Message {
    Message::Control(ControlMsg::Ping { nonce: n })
}

/// Splits a byte stream into its frame headers.
fn headers(mut b: &[u8]) -> Vec<FrameHeader> {
    let mut v = Vec::new();
    while !b.is_empty() {
        let h = FrameHeader::parse(b.first_chunk().unwrap()).unwrap();
        v.push(h);
        b = &b[FRAME_HEADER_LEN + h.len as usize..];
    }
    v
}

fn frame(lane: Lane, kind: u8, flags: u8, body: &[u8]) -> Vec<u8> {
    let mut v = FrameHeader {
        len: body.len() as u32,
        lane,
        kind,
        flags,
    }
    .to_bytes()
    .to_vec();
    v.extend_from_slice(body);
    v
}

#[test]
fn fragments_are_bounded_per_lane_and_reassemble() {
    let mut e = Encoder::new(1 << 20, false);
    for (m, frag) in [
        (blob(100_000), 16 << 10),
        (output(1, 200_000), 64 << 10),
        (input(1, 60_000), 1 << 20),
    ] {
        let mut out = Vec::new();
        e.encode(&m, &mut out).unwrap();
        let hs = headers(&out);
        assert!(hs.iter().all(|h| h.len as usize <= frag), "{hs:?}");
        let (last, rest) = hs.split_last().unwrap();
        assert!(rest.iter().all(|h| h.flags & FLAG_MORE != 0));
        assert_eq!(last.flags & FLAG_MORE, 0);
        // Byte by byte, to exercise partial headers and bodies.
        let mut d = dec();
        let mut got = Vec::new();
        for b in &out {
            d.push(std::slice::from_ref(b)).unwrap();
            while let Some(m) = d.next().unwrap() {
                got.push(m);
            }
        }
        assert_eq!(got, [m]);
    }
    // A small max_frame bounds every lane.
    let mut e = Encoder::new(crate::MIN_MAX_FRAME, false);
    let mut out = Vec::new();
    e.encode(&input(1, 65_000), &mut out).unwrap();
    assert!(headers(&out).iter().all(|h| h.len <= crate::MIN_MAX_FRAME));
}

#[test]
fn an_empty_body_is_one_frame() {
    let mut out = Vec::new();
    Encoder::new(1 << 16, true)
        .encode(&Message::Control(ControlMsg::Done), &mut out)
        .unwrap();
    assert_eq!(out, frame(Lane::Control, 0x08, 0, &[]));
    assert_eq!(
        decode_all(&mut dec(), &out),
        [Message::Control(ControlMsg::Done)]
    );
}

#[test]
fn strict_priority_and_contiguous_fragments() {
    let mut e = Encoder::new(1 << 20, false);
    e.queue(&blob(100_000)).unwrap();
    e.queue(&output(1, 150_000)).unwrap();
    e.queue(&ping(1)).unwrap();
    let mut out = Vec::new();
    // Control first, then stream (all of its fragments before anything
    // lower), then bulk.
    assert_eq!(e.next_frame(&mut out), Some(Lane::Control));
    assert_eq!(e.next_frame(&mut out), Some(Lane::Stream));
    // A keystroke queued now overtakes the rest of the stream message.
    e.queue(&input(1, 3)).unwrap();
    assert_eq!(e.next_frame(&mut out), Some(Lane::Input));
    let mut lanes = Vec::new();
    while let Some(l) = e.next_frame(&mut out) {
        lanes.push(l);
    }
    assert!(e.is_idle());
    assert_eq!(e.pending(Lane::Bulk), 0);
    let first_bulk = lanes.iter().position(|l| *l == Lane::Bulk).unwrap();
    assert!(lanes[..first_bulk].iter().all(|l| *l == Lane::Stream));
    assert!(lanes[first_bulk..].iter().all(|l| *l == Lane::Bulk));
    // Interleaved lanes reassemble.
    let got = decode_all(&mut dec(), &out);
    assert_eq!(
        got,
        [ping(1), input(1, 3), output(1, 150_000), blob(100_000)]
    );
}

#[test]
fn a_keystroke_waits_behind_at_most_one_bulk_fragment() {
    let mut e = Encoder::new(1 << 20, false);
    e.queue(&blob(1 << 20)).unwrap();
    let mut out = Vec::new();
    assert_eq!(e.next_frame(&mut out), Some(Lane::Bulk));
    let before = out.len();
    e.queue(&input(1, 1)).unwrap();
    assert_eq!(e.next_frame(&mut out), Some(Lane::Input));
    assert!(before <= FRAME_HEADER_LEN + (16 << 10));
    assert!(e.pending(Lane::Bulk) > 0);
}

#[test]
fn stream_lane_is_round_robin_across_panes() {
    let mut e = Encoder::new(1 << 20, false);
    for _ in 0..3 {
        e.queue(&output(1, 10)).unwrap();
    }
    e.queue(&output(2, 10)).unwrap();
    e.queue(&output(3, 10)).unwrap();
    e.queue(&output(2, 10)).unwrap();
    let mut out = Vec::new();
    while e.next_frame(&mut out).is_some() {}
    let panes: Vec<u64> = decode_all(&mut dec(), &out)
        .into_iter()
        .map(|m| match m {
            Message::Stream(StreamMsg::Output { pane, .. }) => pane.0,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(panes, [1, 2, 3, 1, 2, 1]);
}

#[test]
fn compression_is_used_when_negotiated_and_worth_it() {
    let big = output(1, 0);
    let Message::Stream(StreamMsg::Output { records, .. }) = &big else {
        unreachable!()
    };
    assert!(records.is_empty());
    let text = Message::Stream(StreamMsg::Output {
        pane: PaneId(1),
        instance: Instance(1),
        seq: 0,
        input_ack: 0,
        records: b"total 0\r\ndrwxr-xr-x 2 user user 4096 .\r\n".repeat(500),
    });
    let mut plain = Vec::new();
    Encoder::new(1 << 20, false)
        .encode(&text, &mut plain)
        .unwrap();
    let mut packed = Vec::new();
    Encoder::new(1 << 20, true)
        .encode(&text, &mut packed)
        .unwrap();
    assert!(
        packed.len() < plain.len() / 10,
        "{} {}",
        packed.len(),
        plain.len()
    );
    assert_ne!(headers(&packed)[0].flags & FLAG_ZSTD, 0);
    assert_eq!(decode_all(&mut dec(), &packed), std::slice::from_ref(&text));

    // Without the feature negotiated, a compressed frame is refused.
    let mut d = Decoder::new(Limits::default());
    d.set_features(ALL & !features::ZSTD);
    assert_eq!(d.push(&packed), Err(ProtoError::Feature(features::ZSTD)));
    assert!(d.failed().is_some());
    assert!(d.next().is_err());

    // Small bodies and incompressible ones go plain.
    let mut out = Vec::new();
    Encoder::new(1 << 20, true)
        .encode(&ping(1), &mut out)
        .unwrap();
    assert_eq!(headers(&out)[0].flags, 0);
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let noise: Vec<u8> = (0..5000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect();
    let m = Message::Input(InputMsg::Input {
        pane: PaneId(1),
        input_seq: 0,
        bytes: noise,
    });
    let mut out = Vec::new();
    Encoder::new(1 << 20, true).encode(&m, &mut out).unwrap();
    assert_eq!(headers(&out)[0].flags & FLAG_ZSTD, 0);
}

#[test]
fn the_encoder_never_exceeds_the_ratio_the_decoder_refuses() {
    // 1 MiB of one byte compresses far beyond 1:256; it goes plain.
    let m = Message::Stream(StreamMsg::Output {
        pane: PaneId(1),
        instance: Instance(1),
        seq: 0,
        input_ack: 0,
        records: vec![b' '; 1 << 20],
    });
    let mut out = Vec::new();
    Encoder::new(1 << 20, true).encode(&m, &mut out).unwrap();
    assert_eq!(decode_all(&mut dec(), &out), [m]);
}

#[test]
fn zstd_bomb_in_a_frame_is_refused() {
    // A Ping body claimed to be compressed: 512 KiB from 22 bytes.
    let bomb = zstd::tests_support_rle_bomb(4);
    let mut d = dec();
    d.push(&frame(Lane::Control, 0x04, FLAG_ZSTD, &bomb))
        .unwrap();
    assert_eq!(d.next(), Err(ProtoError::Compression));
    // The decoder stays usable after a message error.
    d.push(&frame(Lane::Control, 0x04, 0, &[5])).unwrap();
    assert_eq!(d.next(), Ok(Some(ping(5))));
}

// ------------------------------------------------------------- 6.13 caps

#[test]
fn oversize_frame_closes() {
    let mut d = dec();
    d.set_max_frame(crate::MIN_MAX_FRAME);
    let h = FrameHeader {
        len: crate::MIN_MAX_FRAME + 1,
        lane: Lane::Input,
        kind: 1,
        flags: 0,
    };
    assert!(matches!(
        d.push(&h.to_bytes()),
        Err(ProtoError::TooLarge { what: "frame", .. })
    ));
    assert!(d.push(&[]).is_err());
}

#[test]
fn oversize_hello_closes() {
    let hello = Message::Control(ControlMsg::ClientHello {
        magic: crabitty_brand::SESSION_PROTO_MAGIC,
        versions: [1, 1],
        app_version: "1".into(),
        client_kind: crate::msg::ClientKind::Test,
        features: 0,
        conformance_rev: 1,
        saved_state_versions: vec![6],
        max_frame: 1 << 16,
        resume: false,
    });
    let mut out = Vec::new();
    Encoder::new(1 << 16, false)
        .encode(&hello, &mut out)
        .unwrap();
    assert_eq!(
        decode_all(&mut Decoder::new(Limits::default()), &out),
        [hello]
    );
    // A body over 4 KiB in a hello frame closes before it is decoded.
    let mut d = Decoder::new(Limits::default());
    let body = vec![0u8; 4097];
    assert!(matches!(
        d.push(&frame(Lane::Control, 0x01, 0, &body)),
        Err(ProtoError::TooLarge { limit: 4096, .. })
    ));
}

#[test]
fn oversize_control_messages_close() {
    let l = Limits::default();
    // 64 KiB for an ordinary kind, across fragments.
    let mut d = dec();
    let body = vec![0u8; 40 << 10];
    d.push(&frame(Lane::Control, 0x49, FLAG_MORE, &body))
        .unwrap();
    assert!(matches!(
        d.push(&frame(Lane::Control, 0x49, 0, &body)),
        Err(ProtoError::TooLarge { limit, .. }) if limit == l.control_bytes as u64
    ));
    // 1 MiB for the large kinds: 1 MiB passes the frame stage, more closes.
    let mut d = dec();
    let chunk = vec![0u8; 256 << 10];
    for _ in 0..4 {
        d.push(&frame(Lane::Control, 0x11, FLAG_MORE, &chunk))
            .unwrap();
    }
    assert!(matches!(
        d.push(&frame(Lane::Control, 0x11, 0, &[0])),
        Err(ProtoError::TooLarge { limit, .. }) if limit == l.large_control_bytes as u64
    ));
    // The sender refuses too.
    let m = Message::Control(ControlMsg::EventNotice {
        json: "x".repeat(65 << 10),
    });
    assert!(
        Encoder::new(1 << 20, false)
            .encode(&m, &mut Vec::new())
            .is_err()
    );
}

/// Spec 16.3 allows a hook payload and reply of 1 MiB each: the whole
/// message, with the largest plugin id and arguments, must pass both the
/// sender and the receiver (it did not when the 1 MiB large-control cap
/// applied to the body), and one byte more of payload closes.
#[test]
fn hook_calls_and_replies_of_1_mib_fit() {
    let l = Limits::default();
    let call = |payload: usize| {
        Message::Control(ControlMsg::HookCall {
            plugin: "p".repeat(255),
            args: vec!["a".repeat(l.hook_arg_bytes); l.hook_args],
            payload: vec![7; payload],
            pane: Some(PaneId(u64::MAX)),
        })
    };
    let reply = Message::Control(ControlMsg::HookReply {
        reply: Some(vec![9; l.hook_payload_bytes]),
    });
    for m in [call(l.hook_payload_bytes), reply] {
        for max_frame in [64 << 10, 1 << 20] {
            let mut wire = Vec::new();
            Encoder::new(max_frame, false)
                .encode(&m, &mut wire)
                .unwrap();
            let mut d = dec();
            d.set_max_frame(max_frame);
            assert_eq!(decode_all(&mut d, &wire), vec![m.clone()]);
        }
    }
    let over = call(l.hook_payload_bytes + 1);
    assert!(
        Encoder::new(1 << 20, false)
            .encode(&over, &mut Vec::new())
            .is_err()
    );
}

#[test]
fn oversize_snapshot_is_refused_and_the_stream_goes_on() {
    let l = Limits {
        snapshot_bytes: 100_000,
        ..Limits::default()
    };
    let snap = |n: usize| {
        Message::Stream(StreamMsg::Snapshot {
            pane: PaneId(1),
            instance: Instance(1),
            seq: 0,
            mode: crate::msg::SnapshotMode::Bytes,
            input_ack: 0,
            container: vec![1; n],
        })
    };
    let mut big = Vec::new();
    Encoder::new(1 << 20, false)
        .encode(&snap(200_000), &mut big)
        .unwrap();
    let mut d = Decoder::new(l.clone());
    d.set_features(ALL);
    d.push(&big).unwrap();
    assert!(matches!(d.next(), Err(ProtoError::TooLarge { .. })));
    // Within the cap, the next one is delivered.
    let mut small = Vec::new();
    Encoder::new(1 << 20, false)
        .encode(&snap(90_000), &mut small)
        .unwrap();
    d.push(&small).unwrap();
    assert_eq!(d.next(), Ok(Some(snap(90_000))));
    // The field cap is exact: 64 bytes of slack are for the other fields.
    let mut d = Decoder::new(l);
    d.set_features(ALL);
    let mut out = Vec::new();
    Encoder::new(1 << 20, false)
        .encode(&snap(100_001), &mut out)
        .unwrap();
    d.push(&out).unwrap();
    assert!(matches!(
        d.next(),
        Err(ProtoError::TooLarge {
            what: "snapshot",
            ..
        })
    ));
}

#[test]
fn oversize_history_page_is_refused() {
    let l = Limits {
        history_bytes: 50_000,
        ..Limits::default()
    };
    let mut out = Vec::new();
    Encoder::new(1 << 20, false)
        .encode(&blob(60_000), &mut out)
        .unwrap();
    let mut d = Decoder::new(l);
    d.push(&out).unwrap();
    assert!(matches!(d.next(), Err(ProtoError::TooLarge { .. })));
    assert_eq!(d.next(), Ok(None));
    assert!(d.failed().is_none());
    // The row cap is checked on the request side and in decode_page
    // (snapshot tests).
    let req = Message::Control(ControlMsg::HistoryRequest {
        pane: PaneId(1),
        epoch: 0,
        before_row: 9,
        max_rows: 2001,
    });
    assert!(check::message(&req, &Limits::default()).is_err());
}

#[test]
fn oversize_blob_chunk_and_blob() {
    let l = Limits::default();
    let chunk = |offset: u64, total: u64, n: usize| {
        Message::Bulk(BulkMsg::BlobChunk {
            hash: [0; 32],
            offset,
            total,
            bytes: vec![0; n],
        })
    };
    assert!(check::message(&chunk(0, 10, 10), &l).is_ok());
    assert!(check::message(&chunk(0, 1 << 20, BLOB_CHUNK_MAX + 1), &l).is_err());
    assert!(check::message(&chunk(5, 10, 6), &l).is_err());
    assert!(check::message(&chunk(u64::MAX, 10, 1), &l).is_err());
    assert!(check::message(&chunk(0, l.blob_bytes + 1, 1), &l).is_err());
}

#[test]
fn oversize_input_output_and_channel_data() {
    let l = Limits::default();
    assert!(check::message(&input(1, l.input_bytes), &l).is_ok());
    assert!(check::message(&input(1, l.input_bytes + 1), &l).is_err());
    assert!(check::message(&output(1, l.output_bytes + 1), &l).is_err());
    let data = |n| {
        Message::Plugin(PluginMsg::ChannelData {
            chan: 1 as ChanId,
            bytes: vec![0; n],
        })
    };
    assert!(check::message(&data(l.channel_message_bytes), &l).is_ok());
    assert!(check::message(&data(l.channel_message_bytes + 1), &l).is_err());
}

#[test]
fn oversize_strings_and_lists() {
    use crate::text::{HOST_LABEL_MAX, MESSAGE_MAX, NAME_MAX};
    let l = Limits::default();
    let err = |m: ControlMsg| check::message(&Message::Control(m), &l).is_err();
    assert!(err(ControlMsg::Created {
        session: SessionId(1),
        name: "n".repeat(NAME_MAX + 1),
    }));
    assert!(!err(ControlMsg::Created {
        session: SessionId(1),
        name: "n".repeat(NAME_MAX),
    }));
    assert!(err(ControlMsg::Error {
        code: crate::msg::ErrorCode::Failed,
        message: "m".repeat(MESSAGE_MAX + 1),
        about: crate::msg::ErrorAbout::Request,
    }));
    assert!(err(ControlMsg::ServerHello {
        version: 1,
        app_version: "1".into(),
        daemon_epoch: 1,
        host_label: "h".repeat(HOST_LABEL_MAX + 1),
        daemon_key_id: None,
        conformance_rev: 1,
        saved_state_version: 6,
        features: 0,
        max_frame: 1 << 16,
        admin: true,
        role_ceiling: crate::msg::Role::ReadWrite,
        limits: crate::msg::LimitSummary::default(),
    }));
    assert!(err(ControlMsg::TrayPreview {
        pane: PaneId(1),
        lines: vec![String::new(); l.preview_lines + 1],
    }));
    assert!(err(ControlMsg::TrayPreview {
        pane: PaneId(1),
        lines: vec!["é".repeat(l.preview_line_chars + 1)],
    }));
    assert!(!err(ControlMsg::TrayPreview {
        pane: PaneId(1),
        lines: vec!["é".repeat(l.preview_line_chars)],
    }));
    assert!(err(ControlMsg::HookCall {
        plugin: "p".into(),
        args: vec![String::new(); l.hook_args + 1],
        payload: vec![],
        pane: None,
    }));
    assert!(err(ControlMsg::HookCall {
        plugin: "p".into(),
        args: vec!["a".repeat(l.hook_arg_bytes + 1)],
        payload: vec![],
        pane: None,
    }));
    assert!(err(ControlMsg::HookReply {
        reply: Some(vec![0; l.hook_payload_bytes + 1]),
    }));
    assert!(err(ControlMsg::ClipboardWrite {
        pane: PaneId(1),
        kind: crate::msg::ClipboardKind::Clipboard,
        data: vec![0; l.clipboard_bytes + 1],
    }));
    assert!(err(ControlMsg::Subscribe {
        panes: vec![PaneId(1); l.layout_panes + 1],
        mode: crate::msg::SubscribeMode::Auto,
    }));
    assert!(err(ControlMsg::IdentityKey {
        key_id: [0; 16],
        public: vec![4; 64],
    }));
    assert!(err(ControlMsg::Intent {
        id: 1,
        rev: 1,
        intent: crate::intent::Intent::DragDivider {
            tab: crate::ids::TabId(1),
            path: vec![false; l.layout_depth + 1],
            pos: 1,
        },
    }));
    assert!(err(ControlMsg::NewSession {
        name: None,
        launch: crate::intent::Launch {
            argv: Some(vec![String::new(); crate::text::ARGV_MAX + 1]),
            ..Default::default()
        },
        size: None,
        attach: None,
    }));
}

#[test]
fn unknown_kind_lane_flags_and_fragment_mixups_close() {
    for bytes in [
        frame(Lane::Control, 0x00, 0, &[]),
        // 0x7F is `RotateDeviceKey` since Phase 6, 0xB8 `PanePaste`, 0xB9
        // `NewSessionLayout2`, 0xBA `MoveIn`; 0xBE and 0xFF stay free.
        frame(Lane::Control, 0xBE, 0, &[]),
        frame(Lane::Control, 0xFF, 0, &[]),
        frame(Lane::Input, 0x02, 0, &[]),
        frame(Lane::Plugin, 0x06, 0, &[]),
    ] {
        assert_eq!(
            dec().push(&bytes),
            Err(ProtoError::Malformed("unknown kind"))
        );
    }
    let mut bad_lane = frame(Lane::Control, 0x04, 0, &[1]);
    bad_lane[4] = 5;
    assert!(dec().push(&bad_lane).is_err());
    let mut bad_flag = frame(Lane::Control, 0x04, 0, &[1]);
    bad_flag[6] = 4;
    assert!(dec().push(&bad_flag).is_err());
    let mut reserved = frame(Lane::Control, 0x04, 0, &[1]);
    reserved[7] = 1;
    assert!(dec().push(&reserved).is_err());

    let mut d = dec();
    d.push(&frame(Lane::Control, 0x04, FLAG_MORE, &[1]))
        .unwrap();
    assert_eq!(
        d.push(&frame(Lane::Control, 0x05, 0, &[1])),
        Err(ProtoError::Malformed("fragment of another kind"))
    );
    let mut d = dec();
    d.push(&frame(Lane::Control, 0x04, FLAG_MORE, &[1]))
        .unwrap();
    assert!(
        d.push(&frame(Lane::Control, 0x04, FLAG_ZSTD, &[1]))
            .is_err()
    );
}

#[test]
fn postcard_must_decode_exactly() {
    let mut d = dec();
    // Ping { nonce: 1 } is one byte; two is a trailing byte.
    d.push(&frame(Lane::Control, 0x04, 0, &[1, 0])).unwrap();
    assert_eq!(
        d.next(),
        Err(ProtoError::Malformed("trailing bytes in body"))
    );
    d.push(&frame(Lane::Control, 0x04, 0, &[0x80])).unwrap();
    assert_eq!(d.next(), Err(ProtoError::Malformed("body")));
    d.push(&frame(Lane::Control, 0x04, 0, &[1])).unwrap();
    assert_eq!(d.next(), Ok(Some(ping(1))));
}

#[test]
fn unnegotiated_features_are_refused() {
    let mut out = Vec::new();
    let m = Message::Plugin(PluginMsg::ChannelOpened { chan: 1 });
    Encoder::new(1 << 16, false).encode(&m, &mut out).unwrap();
    let mut d = Decoder::new(Limits::default());
    d.push(&out).unwrap();
    assert_eq!(
        d.next(),
        Err(ProtoError::Feature(features::PLUGIN_CHANNELS))
    );
    d.set_features(features::PLUGIN_CHANNELS);
    d.push(&out).unwrap();
    assert_eq!(d.next(), Ok(Some(m)));
}

#[test]
fn a_deep_layout_tree_is_refused_before_decoding() {
    // LayoutUpdate with a chain of 200 000 splits: decoding it with
    // postcard would overflow the stack.
    let mut body = vec![0, 0, 0, 1, b'a', 1, 1, 0, 1, 0, 0];
    for _ in 0..200_000 {
        body.extend_from_slice(&[1, 0, 0]);
    }
    let mut d = dec();
    let mut f = Vec::new();
    for (i, c) in body.chunks(200 << 10).enumerate() {
        let more = if (i + 1) * (200 << 10) < body.len() {
            FLAG_MORE
        } else {
            0
        };
        f.extend(frame(Lane::Control, 0x22, more, c));
    }
    d.push(&f).unwrap();
    assert_eq!(d.next(), Err(ProtoError::Layout("tree too deep")));
}

#[test]
fn credits_follow_the_windows() {
    let l = Limits {
        pane_window: 100,
        conn_window: 150,
        ..Limits::default()
    };
    let mut c = Credits::new(&l);
    let (a, b) = (PaneId(1), PaneId(2));
    assert_eq!(c.room(a), 0);
    c.start(a, Instance(1), 1000);
    c.start(b, Instance(1), 0);
    assert_eq!(c.room(a), 100);
    c.sent(a, 1100);
    assert_eq!(c.room(a), 0);
    assert_eq!(c.room(b), 50);
    c.sent(b, 50);
    assert_eq!(c.room(b), 0);
    assert_eq!(c.outstanding(), 150);
    // Stale instance and old positions are ignored; acks beyond are errors.
    assert_eq!(c.ack(a, Instance(2), 1050), Ok(false));
    assert_eq!(c.ack(a, Instance(1), 900), Ok(false));
    assert!(c.ack(a, Instance(1), 1101).is_err());
    assert_eq!(c.ack(a, Instance(1), 1060), Ok(true));
    assert_eq!(c.room(a), 60);
    assert_eq!(c.room(b), 50);
    c.stop(a);
    assert_eq!(c.outstanding(), 50);
    assert_eq!(c.room(b), 50);
    // A restart (fresh snapshot) clears what was outstanding.
    c.start(b, Instance(2), 500);
    assert_eq!(c.outstanding(), 0);
    assert_eq!(c.room(b), 100);
}

#[test]
fn a_tmux_pane_answer_names_both_or_neither() {
    let l = Limits::default();
    let ok = |session, pane| {
        check::message(
            &Message::Control(ControlMsg::TmuxPaneIs { session, pane }),
            &l,
        )
        .is_ok()
    };
    assert!(ok(None, None));
    assert!(ok(Some(SessionId(1)), Some(PaneId(2))));
    assert!(!ok(Some(SessionId(1)), None));
    assert!(!ok(None, Some(PaneId(2))));
}

/// Phase 6 kinds (supporter-services spec 6.4): each behind its feature
/// bit, and the fixed-length and capped fields refused outside their
/// bounds.
#[test]
fn phase6_kinds_need_their_feature_and_keep_their_caps() {
    use crate::msg::{DeviceRole, DialTarget, InviteVia, ServiceKind};
    for (m, bit) in [
        (ControlMsg::DaemonInfo, features::DEVICES),
        (ControlMsg::GrantNeeds, features::SERVICES),
        (ControlMsg::SyncStatus, features::SYNC),
    ] {
        let m = Message::Control(m);
        let mut out = Vec::new();
        Encoder::new(1 << 16, false).encode(&m, &mut out).unwrap();
        let mut d = dec();
        d.push(&out).unwrap();
        assert_eq!(d.next(), Err(ProtoError::Feature(bit)));
        let mut d = Decoder::new(Limits::default());
        d.set_features(features::OFFERED);
        d.push(&out).unwrap();
        assert_eq!(d.next(), Ok(Some(m)));
    }

    let l = Limits::default();
    let ok = |c: ControlMsg| check::message(&Message::Control(c), &l).is_ok();
    let key = |n: usize| vec![4u8; n];
    let invite = |ttl_s| ControlMsg::InviteCreate {
        role: DeviceRole::ReadWrite,
        ttl_s,
        via: InviteVia::default(),
        join: false,
    };
    assert!(ok(invite(30)) && ok(invite(600)));
    assert!(!ok(invite(29)) && !ok(invite(601)));
    let dial = |k: usize, t: usize| ControlMsg::Dial {
        target: DialTarget::Broker {
            url: "https://b.example".into(),
            routing_id: [0; 16],
            daemon_key: key(k),
            ticket: vec![1; t],
        },
    };
    assert!(ok(dial(65, 106)));
    assert!(!ok(dial(64, 106)) && !ok(dial(65, 105)) && !ok(dial(65, 107)));
    let wrap = |n| ControlMsg::JoinWrap { wrap: vec![0; n] };
    assert!(ok(wrap(256)) && !ok(wrap(257)));
    let set = |n| ControlMsg::ServiceSet {
        service: ServiceKind::Relay,
        url: "x".repeat(n),
    };
    assert!(ok(set(2048)) && !ok(set(2049)));
    let grant = |n| ControlMsg::GrantDeposit {
        service: ServiceKind::Tunnel,
        grant: "g".repeat(n),
    };
    assert!(ok(grant(2048)) && !ok(grant(2049)));
    let invitation = |n| ControlMsg::Invitation {
        inv_id: [0; 16],
        secret: [0; 32],
        expires_ms: 0,
        endpoints: vec!["127.0.0.1:1".into(); n],
        broker: None,
        uri: String::new(),
    };
    assert!(ok(invitation(4)) && !ok(invitation(5)));
    let doc = |n| ControlMsg::ManagedApply { doc: "#".repeat(n) };
    assert!(ok(doc(1 << 20)) && !ok(doc((1 << 20) + 1)));
    assert_eq!(
        Message::Control(doc(1)).size_cap(&l),
        l.large_control_bytes,
        "managed rules travel as a large control kind"
    );
}

/// Broken, this shows the sharing status that carries the digest of the
/// list the daemon applied written in other bytes than the wire document
/// gives it (a command and a daemon of different builds would then not read
/// each other), its kind not 0xD7, or a receiver taking it without all
/// three of its bits (a command of an older build, which never asks for
/// it, would be sent a kind it cannot read).
#[test]
fn the_sharing_status_with_the_applied_list_has_its_recorded_bytes() {
    use crate::sharing::{ShareAccountById, ShareAccountId, ShareSocket};
    let bits = features::SHARING | features::ACCOUNT_IDS | features::SHARE_APPLIED;
    assert_eq!(features::SHARE_APPLIED, 1 << 28);
    assert_ne!(features::OFFERED & features::SHARE_APPLIED, 0);
    let m = Message::Control(ControlMsg::SharingStatus3 {
        socket: ShareSocket::Off,
        accounts: vec![ShareAccountById {
            id: ShareAccountId::Uid(1001),
            connections: 1,
            attached: Vec::new(),
        }],
        applied: Some([0xAB; 32]),
    });
    assert_eq!(m.required_feature(), bits);
    // The socket off (variant 0); one account: a uid (variant 0) of 1001
    // (varint E9 07), one connection, no attachment; then the digest,
    // present (1), and its 32 bytes with no length in front.
    let mut body = vec![0x00, 0x01, 0x00, 0xE9, 0x07, 0x01, 0x00, 0x01];
    body.extend_from_slice(&[0xAB; 32]);
    let want = frame(Lane::Control, 0xD7, 0, &body);
    let mut out = Vec::new();
    Encoder::new(1 << 20, false).encode(&m, &mut out).unwrap();
    assert_eq!(out, want);
    let mut d = Decoder::new(Limits::default());
    d.set_features(bits);
    assert_eq!(decode_all(&mut d, &want), std::slice::from_ref(&m));
    // Not yet applied: the digest is absent (0) and nothing follows.
    let none = Message::Control(ControlMsg::SharingStatus3 {
        socket: ShareSocket::Off,
        accounts: Vec::new(),
        applied: None,
    });
    let mut out = Vec::new();
    Encoder::new(1 << 20, false)
        .encode(&none, &mut out)
        .unwrap();
    assert_eq!(out, frame(Lane::Control, 0xD7, 0, &[0x00, 0x00, 0x00]));
    // A digest one byte short is no message.
    let mut d = Decoder::new(Limits::default());
    d.set_features(bits);
    d.push(&frame(Lane::Control, 0xD7, 0, &body[..body.len() - 1]))
        .unwrap();
    assert!(d.next().is_err());
    // Without any one of the three bits the receiver refuses it.
    for missing in [
        features::SHARING,
        features::ACCOUNT_IDS,
        features::SHARE_APPLIED,
    ] {
        let mut d = Decoder::new(Limits::default());
        d.set_features(bits & !missing);
        d.push(&want).unwrap();
        assert_eq!(d.next(), Err(ProtoError::Feature(bits)), "{missing:#x}");
    }
}
