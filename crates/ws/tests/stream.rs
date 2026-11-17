//! `WsStream` and `WsText` against a scripted server (spec 8.2): binary
//! messages as a byte stream, masking of everything the client sends,
//! control frames, caps, and hostile frame sequences.

use std::io::{ErrorKind, Read, Write};
use std::sync::{Arc, Mutex};

use hermitty_ws::frame::{Frame, Opcode};
use hermitty_ws::fuzz::{MockIo, decode_client, encode_server, stream};
use hermitty_ws::{MAX_CONTROL_MESSAGE, MAX_MESSAGE, WsError, WsStream};

fn f(fin: bool, opcode: Opcode, payload: &[u8]) -> Vec<u8> {
    encode_server(&Frame {
        fin,
        opcode,
        payload: payload.to_vec(),
    })
}

fn close(code: u16, reason: &[u8]) -> Vec<u8> {
    let mut p = code.to_be_bytes().to_vec();
    p.extend_from_slice(reason);
    f(true, Opcode::Close, &p)
}

fn server(frames: &[Vec<u8>], chunk: usize, stall: bool) -> (WsStream, Arc<Mutex<Vec<u8>>>) {
    let (io, w) = MockIo::new(&frames.concat(), chunk, stall);
    (stream(Box::new(io), Vec::new()), w)
}

/// The frames the client wrote, each checked to be masked and whole.
fn written(w: &Arc<Mutex<Vec<u8>>>) -> Vec<(Frame, [u8; 4])> {
    let w = w.lock().unwrap().clone();
    let mut out = Vec::new();
    let mut b = &w[..];
    while !b.is_empty() {
        let (fr, mask, n) = decode_client(b).expect("a whole masked client frame");
        out.push((fr, mask));
        b = &b[n..];
    }
    out
}

fn close_code(fr: &Frame) -> Option<u16> {
    (fr.opcode == Opcode::Close && fr.payload.len() >= 2)
        .then(|| u16::from_be_bytes([fr.payload[0], fr.payload[1]]))
}

fn read_all(s: &mut WsStream) -> (Vec<u8>, Option<std::io::Error>) {
    let mut out = Vec::new();
    let mut buf = [0u8; 1000];
    loop {
        match s.read(&mut buf) {
            Ok(0) => return (out, None),
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => return (out, Some(e)),
        }
    }
}

fn ws_error(e: &std::io::Error) -> &WsError {
    e.get_ref()
        .and_then(|e| e.downcast_ref::<WsError>())
        .expect("a WsError inside")
}

#[test]
fn binary_messages_read_as_one_byte_stream() {
    for (chunk, stall) in [
        (1, false),
        (3, true),
        (7, false),
        (1 << 20, false),
        (1 << 20, true),
    ] {
        let big: Vec<u8> = (0..MAX_MESSAGE).map(|i| (i * 7) as u8).collect();
        let frames = vec![
            f(true, Opcode::Binary, b"abc"),
            f(false, Opcode::Binary, b"de"),
            f(true, Opcode::Ping, b"keepalive"),
            f(false, Opcode::Continuation, b""),
            f(true, Opcode::Continuation, b"fg"),
            f(true, Opcode::Binary, b""),
            f(true, Opcode::Pong, b"unsolicited"),
            f(true, Opcode::Binary, &big),
            close(1000, b"bye"),
        ];
        let (mut s, w) = server(&frames, chunk, stall);
        let (got, err) = read_all(&mut s);
        assert!(err.is_none(), "{err:?}");
        let mut want = b"abcdefg".to_vec();
        want.extend_from_slice(&big);
        assert_eq!(got, want, "chunk {chunk}");
        // After the close, reads keep answering the end.
        assert_eq!(s.read(&mut [0; 8]).unwrap(), 0);
        let out = written(&w);
        assert_eq!(out.len(), 2, "a pong and the close answer");
        assert_eq!(out[0].0.opcode, Opcode::Pong);
        assert_eq!(out[0].0.payload, b"keepalive");
        assert_eq!(close_code(&out[1].0), Some(1000));
        assert!(out.iter().all(|(fr, _)| fr.fin));
        // Writing after the peer's close fails; dropping sends nothing more.
        assert!(s.write(b"x").is_err());
        drop(s);
        assert_eq!(written(&w).len(), 2);
    }
}

#[test]
fn writes_are_masked_binary_messages_of_at_most_64_kib() {
    let (mut s, w) = server(&[], 1, false);
    assert_eq!(s.write(b"").unwrap(), 0);
    assert_eq!(s.write(b"hello").unwrap(), 5);
    assert_eq!(s.write(b"hello").unwrap(), 5);
    let big = vec![0x55u8; MAX_MESSAGE + 10];
    assert_eq!(s.write(&big).unwrap(), MAX_MESSAGE);
    s.flush().unwrap();
    s.close(4000).unwrap();
    s.close(4001).unwrap();
    assert!(s.write(b"late").is_err());
    drop(s);
    let out = written(&w);
    assert_eq!(out.len(), 4, "three messages and one close");
    for (fr, _) in &out[..3] {
        assert!(fr.fin);
        assert_eq!(fr.opcode, Opcode::Binary);
    }
    assert_eq!(out[0].0.payload, b"hello");
    assert_eq!(out[2].0.payload.len(), MAX_MESSAGE);
    // A fresh key per frame (equal by chance with probability 2^-32 per pair).
    assert_ne!(out[0].1, out[1].1);
    assert_ne!(out[1].1, out[2].1);
    // The bytes on the wire are not the payload.
    let raw = w.lock().unwrap().clone();
    assert!(!raw.windows(5).any(|x| x == b"hello"));
    assert_eq!(close_code(&out[3].0), Some(4000));
}

#[test]
fn drop_says_goodbye_once() {
    let (s, w) = server(&[], 1, false);
    drop(s);
    let out = written(&w);
    assert_eq!(out.len(), 1);
    assert_eq!(close_code(&out[0].0), Some(1000));
}

#[test]
fn a_client_sends_only_valid_close_codes() {
    let (mut s, w) = server(&[], 1, false);
    for code in [0, 999, 1004, 1005, 1006, 1015, 1016, 2999, 5000, u16::MAX] {
        assert!(matches!(s.close(code), Err(WsError::Protocol(_))), "{code}");
    }
    assert!(written(&w).is_empty());
}

/// Feeds `frames`, reads to the end, and returns the error and the close
/// code the client answered with.
fn fails(frames: &[Vec<u8>]) -> (WsError, Option<u16>) {
    let (mut s, w) = server(frames, 1 << 20, false);
    let (_, err) = read_all(&mut s);
    let err = err.expect("the read fails");
    let e = match err.get_ref().and_then(|e| e.downcast_ref::<WsError>()) {
        Some(WsError::Protocol(p)) => WsError::Protocol(p),
        Some(WsError::TooLarge) => WsError::TooLarge,
        Some(WsError::Closed(c)) => WsError::Closed(*c),
        _ => WsError::Io(err),
    };
    // A failed stream stays failed and sends nothing more.
    assert!(s.read(&mut [0; 4]).is_err());
    assert!(s.write(b"x").is_err());
    drop(s);
    let out = written(&w);
    let closes: Vec<_> = out
        .iter()
        .filter(|(fr, _)| fr.opcode == Opcode::Close)
        .collect();
    assert!(closes.len() <= 1);
    (e, closes.first().and_then(|(fr, _)| close_code(fr)))
}

#[test]
fn hostile_data_socket_frames_close_with_1002_or_1009() {
    let proto = |frames: &[Vec<u8>]| {
        let (e, code) = fails(frames);
        assert!(matches!(e, WsError::Protocol(_)), "{e:?}");
        code
    };
    // Text on a data socket.
    assert_eq!(proto(&[f(true, Opcode::Text, b"hi")]), Some(1002));
    // Reserved bits, reserved opcode, a masked server frame.
    assert_eq!(proto(&[vec![0xc2, 0x01, 0x00]]), Some(1002));
    assert_eq!(proto(&[vec![0x83, 0x00]]), Some(1002));
    assert_eq!(proto(&[vec![0x82, 0x81, 1, 2, 3, 4, 5]]), Some(1002));
    // Fragmentation errors.
    assert_eq!(proto(&[f(true, Opcode::Continuation, b"x")]), Some(1002));
    assert_eq!(
        proto(&[
            f(false, Opcode::Binary, b"x"),
            f(true, Opcode::Binary, b"y")
        ]),
        Some(1002)
    );
    assert_eq!(proto(&[vec![0x09, 0x00]]), Some(1002));
    // Non-minimal length.
    assert_eq!(proto(&[vec![0x82, 126, 0, 5, 1, 2, 3, 4, 5]]), Some(1002));
    // Over 64 KiB: one frame (refused from its header), or fragments.
    let (e, code) = fails(&[vec![0x82, 127, 0, 0, 0, 0, 0, 1, 0, 1]]);
    assert!(matches!(e, WsError::TooLarge));
    assert_eq!(code, Some(1009));
    let half = vec![0u8; MAX_MESSAGE / 2 + 1];
    let (e, code) = fails(&[
        f(false, Opcode::Binary, &half),
        f(true, Opcode::Continuation, &half),
    ]);
    assert!(matches!(e, WsError::TooLarge));
    assert_eq!(code, Some(1009));
    // Exactly 64 KiB in fragments is fine.
    let (mut s, _) = server(
        &[
            f(false, Opcode::Binary, &vec![1; MAX_MESSAGE - 1]),
            f(true, Opcode::Continuation, &[2]),
        ],
        1 << 20,
        false,
    );
    let (got, err) = read_all(&mut s);
    assert!(err.is_none());
    assert_eq!(got.len(), MAX_MESSAGE);
}

#[test]
fn close_frames_from_the_server() {
    // Normal codes and none read as the end; others fail with the code.
    for (frame, eof, echo) in [
        (close(1000, b""), true, Some(1000)),
        (close(1001, b"going"), true, Some(1001)),
        (f(true, Opcode::Close, b""), true, None),
        (close(1013, b""), false, Some(1013)),
        (close(4429, b"limit"), false, Some(4429)),
    ] {
        let (mut s, w) = server(&[f(true, Opcode::Binary, b"data"), frame], 1 << 20, false);
        let (got, err) = read_all(&mut s);
        assert_eq!(got, b"data");
        if eof {
            assert!(err.is_none());
        } else {
            let err = err.unwrap();
            assert_eq!(err.kind(), ErrorKind::ConnectionAborted);
            assert!(matches!(ws_error(&err), WsError::Closed(c) if Some(*c) == echo));
        }
        drop(s);
        let out = written(&w);
        assert_eq!(out.len(), 1, "exactly one close answer");
        assert_eq!(out[0].0.opcode, Opcode::Close);
        assert_eq!(close_code(&out[0].0), echo);
    }
    // A one-byte payload, invalid codes, a reason that is not UTF-8.
    assert_eq!(fails(&[f(true, Opcode::Close, &[3])]).1, Some(1002));
    for code in [0, 999, 1004, 1005, 1006, 1015, 2000, 5000] {
        assert_eq!(fails(&[close(code, b"")]).1, Some(1002), "{code}");
    }
    assert_eq!(fails(&[close(1000, &[0xff, 0xfe])]).1, Some(1007));
    // A close inside a fragmented message is not a clean end.
    let (e, _) = fails(&[f(false, Opcode::Binary, b"x"), close(1000, b"")]);
    assert!(matches!(e, WsError::Closed(1000)));
}

#[test]
fn the_end_of_the_stream() {
    // At a frame boundary: the end.
    let (mut s, _) = server(&[f(true, Opcode::Binary, b"ab")], 1, false);
    let (got, err) = read_all(&mut s);
    assert_eq!((got.as_slice(), err.is_none()), (&b"ab"[..], true));
    // Inside a frame, or inside a fragmented message: unexpected.
    for frames in [
        vec![f(true, Opcode::Binary, b"ab")[..3].to_vec()],
        vec![f(false, Opcode::Binary, b"ab")],
    ] {
        let (mut s, _) = server(&frames, 1, false);
        let (_, err) = read_all(&mut s);
        assert_eq!(err.unwrap().kind(), ErrorKind::UnexpectedEof);
    }
}

#[test]
fn a_read_timeout_keeps_the_state() {
    // Every other read of the scripted stream answers WouldBlock: each
    // comes back to the caller, and the next read goes on where it was.
    let (mut s, _) = server(
        &[
            f(false, Opcode::Binary, b"hello "),
            f(true, Opcode::Continuation, b"world"),
        ],
        2,
        true,
    );
    let mut stalls = 0;
    let mut got = Vec::new();
    let mut buf = [0u8; 64];
    loop {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) => {
                assert_eq!(e.kind(), ErrorKind::WouldBlock);
                stalls += 1;
            }
        }
    }
    assert_eq!(got, b"hello world");
    assert!(stalls > 3);
}

#[test]
fn into_text_refuses_unread_binary_data() {
    let (mut s, _) = server(&[f(true, Opcode::Binary, b"abcd")], 1 << 20, false);
    let mut one = [0u8; 1];
    assert_eq!(s.read(&mut one).unwrap(), 1);
    assert!(matches!(s.into_text(), Err(WsError::Protocol(_))));
}

#[test]
fn text_socket_messages() {
    let snow = "snow \u{2603} man";
    let bytes = snow.as_bytes();
    // A multi-byte character split across fragments, a ping in between.
    let frames = vec![
        f(true, Opcode::Text, br#"{"t":"challenge"}"#),
        f(false, Opcode::Text, &bytes[..7]),
        f(true, Opcode::Ping, b"p"),
        f(true, Opcode::Continuation, &bytes[7..]),
        f(true, Opcode::Text, &vec![b'a'; MAX_CONTROL_MESSAGE]),
        f(true, Opcode::Pong, b""),
        close(4001, b""),
    ];
    for (chunk, stall) in [(1, true), (1 << 20, false)] {
        let (s, w) = server(&frames, chunk, stall);
        let mut t = s.into_text().unwrap();
        let mut recv = || loop {
            match t.recv() {
                Err(WsError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                r => return r,
            }
        };
        assert_eq!(recv().unwrap(), r#"{"t":"challenge"}"#);
        assert_eq!(recv().unwrap(), snow);
        assert_eq!(recv().unwrap().len(), MAX_CONTROL_MESSAGE);
        assert!(matches!(recv(), Err(WsError::Closed(4001))));
        assert!(matches!(t.recv(), Err(WsError::Closed(4001))));
        assert!(t.send("late").is_err());
        drop(t);
        let out = written(&w);
        assert_eq!(out.len(), 2);
        assert_eq!(
            (out[0].0.opcode, &out[0].0.payload[..]),
            (Opcode::Pong, &b"p"[..])
        );
        assert_eq!(close_code(&out[1].0), Some(4001));
    }
}

#[test]
fn text_socket_sends() {
    let (s, w) = server(&[], 1, false);
    let mut t = s.into_text().unwrap();
    t.send(r#"{"t":"register"}"#).unwrap();
    t.ping().unwrap();
    let long = "x".repeat(MAX_CONTROL_MESSAGE + 1);
    assert!(matches!(t.send(&long), Err(WsError::TooLarge)));
    t.send(&long[1..]).unwrap();
    t.close(1000).unwrap();
    drop(t);
    let out = written(&w);
    let kinds: Vec<_> = out
        .iter()
        .map(|(fr, _)| (fr.opcode, fr.payload.len()))
        .collect();
    assert_eq!(
        kinds,
        [
            (Opcode::Text, 16),
            (Opcode::Ping, 0),
            (Opcode::Text, MAX_CONTROL_MESSAGE),
            (Opcode::Close, 2)
        ]
    );
    assert_eq!(out[0].0.payload, br#"{"t":"register"}"#);
}

fn text_fails(frames: &[Vec<u8>]) -> (WsError, Option<u16>) {
    let (s, w) = server(frames, 1 << 20, false);
    let mut t = s.into_text().unwrap();
    let e = t.recv().unwrap_err();
    assert!(t.recv().is_err());
    drop(t);
    let out = written(&w);
    let code = out.iter().find_map(|(fr, _)| close_code(fr));
    (e, code)
}

#[test]
fn hostile_control_socket_messages() {
    let (e, code) = text_fails(&[f(true, Opcode::Binary, b"{}")]);
    assert!(matches!(e, WsError::Protocol(_)));
    assert_eq!(code, Some(1002));
    let (e, code) = text_fails(&[f(true, Opcode::Text, &vec![b'a'; MAX_CONTROL_MESSAGE + 1])]);
    assert!(matches!(e, WsError::TooLarge));
    assert_eq!(code, Some(1009));
    let (e, code) = text_fails(&[
        f(false, Opcode::Text, &vec![b'a'; MAX_CONTROL_MESSAGE]),
        f(true, Opcode::Continuation, b"a"),
    ]);
    assert!(matches!(e, WsError::TooLarge));
    assert_eq!(code, Some(1009));
    let (e, code) = text_fails(&[f(true, Opcode::Text, &[0x7b, 0xc3, 0x28, 0x7d])]);
    assert!(matches!(e, WsError::Protocol(_)));
    assert_eq!(code, Some(1007));
    let (e, code) = text_fails(&[f(false, Opcode::Text, b"{"), f(true, Opcode::Text, b"}")]);
    assert!(matches!(e, WsError::Protocol(_)));
    assert_eq!(code, Some(1002));
    let (e, _) = text_fails(&[f(true, Opcode::Text, b"{")[..2].to_vec()]);
    assert!(matches!(e, WsError::Io(ref e) if e.kind() == ErrorKind::UnexpectedEof));
    let (e, _) = text_fails(&[]);
    assert!(matches!(e, WsError::Io(ref e) if e.kind() == ErrorKind::UnexpectedEof));
}
