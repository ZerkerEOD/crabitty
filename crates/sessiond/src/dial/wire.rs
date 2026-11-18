//! Frame-level helpers of the dialler (supporter-services 6.5): whole
//! frames read from a stream (the 8-byte header of `session-proto`'s
//! `WIRE.md` 1), the lane-0 kind numbers the splice filters, and the few
//! messages the local daemon writes itself (`Dialed`, `Error`,
//! `RotationAck`, the `PairVia` hello and request).

use std::io::{self, Read, Write};
use std::sync::OnceLock;

use hermitty_session_proto::msg::{ClientKind, ControlMsg, ErrorAbout, ErrorCode};
use hermitty_session_proto::{
    Decoder, Encoder, FRAME_HEADER_LEN, FrameHeader, Lane, Limits, MAX_MAX_FRAME, MIN_MAX_FRAME,
    Message, kind_of, text,
};

/// One whole frame: its parsed header and its bytes (header and body), as
/// they are forwarded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    /// The parsed header.
    pub head: FrameHeader,
    /// The header and the body.
    pub bytes: Vec<u8>,
}

impl Frame {
    /// Whether more fragments of this message follow (`FLAG_MORE`).
    pub fn more(&self) -> bool {
        self.head.flags & hermitty_session_proto::FLAG_MORE != 0
    }

    /// Whether it is on the control lane.
    pub fn control(&self) -> bool {
        self.head.lane == Lane::Control
    }
}

/// Reads one whole frame whose body is at most `cap` bytes. `Ok(None)` at
/// the end of the stream on a frame boundary; a stream that ends inside a
/// frame, a malformed header or an oversized body is an error (the splice
/// then closes both sides).
pub(crate) fn read_frame(r: &mut dyn Read, cap: u32) -> io::Result<Option<Frame>> {
    let mut head = [0u8; FRAME_HEADER_LEN];
    let mut got = 0;
    while got < FRAME_HEADER_LEN {
        match r.read(&mut head[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the stream ended inside a frame header",
                ));
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let h = FrameHeader::parse(&head)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed frame header"))?;
    if h.len > cap.min(MAX_MAX_FRAME) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a frame over the negotiated cap",
        ));
    }
    let mut bytes = vec![0u8; FRAME_HEADER_LEN + h.len as usize];
    bytes[..FRAME_HEADER_LEN].copy_from_slice(&head);
    r.read_exact(&mut bytes[FRAME_HEADER_LEN..])?;
    Ok(Some(Frame { head: h, bytes }))
}

/// The lane-0 kind numbers the splice looks at (`WIRE.md` 4.1), taken
/// from the codec itself so they never drift.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Kinds {
    pub client_hello: u8,
    pub server_hello: u8,
    pub refused: u8,
    pub pong: u8,
    pub daemon_rotation: u8,
    pub notify_epoch: u8,
    pub rotation_ack: u8,
    pub notify_epoch_ack: u8,
    pub ticket_issued: u8,
    pub error: u8,
}

/// The kind numbers (computed once).
pub(crate) fn kinds() -> &'static Kinds {
    static K: OnceLock<Kinds> = OnceLock::new();
    K.get_or_init(|| {
        let k = |c: ControlMsg| kind_of(&Message::Control(c)).1;
        Kinds {
            client_hello: k(ControlMsg::ClientHello {
                magic: [0; 8],
                versions: [0; 2],
                app_version: String::new(),
                client_kind: ClientKind::Ctl,
                features: 0,
                conformance_rev: 0,
                saved_state_versions: Vec::new(),
                max_frame: 0,
                resume: false,
            }),
            server_hello: k(ControlMsg::ServerHello {
                version: 0,
                app_version: String::new(),
                daemon_epoch: Default::default(),
                host_label: String::new(),
                daemon_key_id: None,
                conformance_rev: 0,
                saved_state_version: 0,
                features: 0,
                max_frame: 0,
                admin: false,
                role_ceiling: hermitty_session_proto::msg::Role::ReadOnly,
                limits: Default::default(),
            }),
            refused: k(ControlMsg::Refused {
                reason: hermitty_session_proto::msg::RefuseReason::Limit,
                daemon_versions: [0; 2],
                message: String::new(),
            }),
            pong: k(ControlMsg::Pong { nonce: 0 }),
            daemon_rotation: k(ControlMsg::DaemonRotation {
                next_public: Vec::new(),
                sig_old: Vec::new(),
                sig_next: Vec::new(),
            }),
            notify_epoch: k(ControlMsg::NotifyEpoch { epoch: 0 }),
            rotation_ack: k(ControlMsg::RotationAck {
                next_key_id: [0; 16],
            }),
            notify_epoch_ack: k(ControlMsg::NotifyEpochAck { epoch: 0 }),
            ticket_issued: k(ControlMsg::TicketIssued {
                ticket: Vec::new(),
                broker_url: String::new(),
            }),
            error: k(ControlMsg::Error {
                code: hermitty_session_proto::msg::ErrorCode::Failed,
                message: String::new(),
                about: hermitty_session_proto::msg::ErrorAbout::Request,
            }),
        }
    })
}

/// Decodes one control message from whole frames, with the features and
/// `max_frame` in force (`ZSTD` bodies are decompressed within the caps).
pub(crate) fn decode(frames: &[u8], features: u64, max_frame: u32) -> Option<ControlMsg> {
    let mut d = Decoder::new(Limits::default());
    d.set_features(features);
    d.set_max_frame(max_frame);
    d.push(frames).ok()?;
    match d.next() {
        Ok(Some(Message::Control(c))) => Some(c),
        _ => None,
    }
}

/// One control message framed for a peer whose `max_frame` is
/// `max_frame` (never compressed: an uncompressed frame is valid whatever
/// was negotiated).
pub(crate) fn encode(m: ControlMsg, max_frame: u32) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    Encoder::new(max_frame.max(MIN_MAX_FRAME), false)
        .encode(&Message::Control(m), &mut out)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    Ok(out)
}

/// Writes one control message (the local connection's outer protocol;
/// its frames are small, so the smallest `max_frame` fits any client).
pub(crate) fn send(w: &mut dyn Write, m: ControlMsg) -> io::Result<()> {
    w.write_all(&encode(m, MIN_MAX_FRAME)?)?;
    w.flush()
}

/// An `Error` about the request.
pub(crate) fn error(code: ErrorCode, message: &str) -> ControlMsg {
    ControlMsg::Error {
        code,
        message: text::sanitize(message, text::MESSAGE_MAX),
        about: ErrorAbout::Request,
    }
}

/// Fuzz body (supporter-services 23.4; J4): the splice's frame reader over
/// hostile bytes. The first two bytes pick the cap (in KiB, at least 1)
/// and the features a decoded control frame is read with; the rest is the
/// stream. Every frame read is whole and within the cap; a control frame
/// that ends its message goes through the decoder the splice uses for
/// hellos and notices. Never panics.
#[doc(hidden)]
pub fn fuzz_splice_frames(data: &[u8]) {
    let [a, b, rest @ ..] = data else {
        return;
    };
    let cap = (u32::from(*a) + 1) << 10;
    let features = if b & 1 != 0 {
        hermitty_session_proto::features::ZSTD
    } else {
        0
    };
    let mut r = io::Cursor::new(rest);
    for _ in 0..256 {
        match read_frame(&mut r, cap) {
            Ok(Some(f)) => {
                assert!(f.head.len <= cap.min(MAX_MAX_FRAME));
                assert_eq!(f.bytes.len(), FRAME_HEADER_LEN + f.head.len as usize);
                if f.control() && !f.more() {
                    let _ = decode(&f.bytes, features, cap.max(MIN_MAX_FRAME));
                }
            }
            Ok(None) | Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_filtered_kinds_are_the_wire_numbers() {
        // `WIRE.md` 4.1 (supporter-services 6.5 names 0x80 and 0x85).
        let k = kinds();
        assert_eq!(k.daemon_rotation, 0x80);
        assert_eq!(k.notify_epoch, 0x85);
        assert_eq!(k.notify_epoch_ack, 0xB6);
        assert_ne!(k.rotation_ack, k.daemon_rotation);
        let all = [
            k.client_hello,
            k.server_hello,
            k.refused,
            k.pong,
            k.daemon_rotation,
            k.notify_epoch,
            k.rotation_ack,
            k.notify_epoch_ack,
        ];
        for (i, a) in all.iter().enumerate() {
            assert!(!all[..i].contains(a), "kind {a:#x} twice");
        }
    }

    #[test]
    fn frames_are_read_whole_and_checked() {
        let m = encode(ControlMsg::Pong { nonce: 7 }, MIN_MAX_FRAME).unwrap();
        let mut two = m.clone();
        two.extend_from_slice(&m);
        let mut r = &two[..];
        let f = read_frame(&mut r, MIN_MAX_FRAME).unwrap().unwrap();
        assert_eq!(f.bytes, m);
        assert!(f.control() && !f.more());
        assert!(read_frame(&mut r, MIN_MAX_FRAME).unwrap().is_some());
        assert!(read_frame(&mut r, MIN_MAX_FRAME).unwrap().is_none());
        // Cut inside the header, inside the body.
        assert!(read_frame(&mut &m[..3], MIN_MAX_FRAME).is_err());
        assert!(read_frame(&mut &m[..m.len() - 1], MIN_MAX_FRAME).is_err());
        // A header over the cap is refused before its body is read.
        let mut big = m.clone();
        big[..4].copy_from_slice(&(MIN_MAX_FRAME + 1).to_le_bytes());
        assert!(read_frame(&mut &big[..], MIN_MAX_FRAME).is_err());
        // A reserved byte set.
        let mut bad = m;
        bad[7] = 1;
        assert!(read_frame(&mut &bad[..], MIN_MAX_FRAME).is_err());
    }

    #[test]
    fn decode_round_trips_a_control_message() {
        let m = ControlMsg::NotifyEpoch { epoch: 3 };
        let b = encode(m.clone(), MIN_MAX_FRAME).unwrap();
        assert_eq!(
            decode(&b, hermitty_session_proto::features::DEVICES, MIN_MAX_FRAME),
            Some(m)
        );
        // Without the feature it needs, nothing decodes.
        assert_eq!(decode(&b, 0, MIN_MAX_FRAME), None);
    }
}
