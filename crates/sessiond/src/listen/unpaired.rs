//! The unpaired path (supporter-services spec 5.1, 6.3, 7.3): a TLS peer
//! whose key is not in the registry may send its `ClientHello` and then
//! exactly one `PairRequest`, within the unpaired lifetime (10 s); anything
//! else closes the connection, after a refusal that says the key is not
//! paired: a hello that resumes is answered `Refused{Forbidden}` (no
//! pairing resumes), and any first request other than `PairRequest`
//! `Error{Forbidden}`, so a client stops instead of reconnecting forever.
//! Unknown and revoked keys get the same answers (one code path, 5.1).
//! The device registry answers the request
//! (`DevicesPort::pair`, with the key the handshake proved and this
//! connection's exporter); after `Paired` the connection goes on as an
//! ordinary attach connection with the `PeerInfo` the registry returned
//! (the caller hands it to the connection layer with the hello replayed).
//!
//! The deadline is the caller's: it shuts the transport down, which ends
//! the reads here.

use std::io::{Read, Write};

use crabitty_crypto::PublicKey;
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode, RefuseReason};
use crabitty_session_proto::{
    Decoder, Encoder, FRAME_HEADER_LEN, FrameHeader, Lane, Limits, Message, kind_of,
};
use crabitty_session_transport::PeerInfo;

use crate::conn::{HelloOutcome, ServerInfo, check_hello_header, negotiate};
use crate::msg::{DevicesPort, ExporterSource};

/// What a peer that is not pairing is told: its key is not (or no longer)
/// in the registry. The same for a key never paired and a revoked one.
pub(crate) const NOT_PAIRED: &str = "this device is not paired with this host";

/// The largest `PairRequest` body accepted (its fields are at most about
/// 140 bytes; our bound).
pub(crate) const PAIR_REQUEST_MAX: u32 = 1024;

/// How the unpaired exchange ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The registry answered `Paired`: the `ClientHello` frame to replay
    /// and the connection's new peer.
    Paired {
        /// The hello frame (header and body).
        hello: Vec<u8>,
        /// The paired peer (role ceiling and admin from the registry).
        peer: Box<PeerInfo>,
    },
    /// The registry refused the proof (its `Error` was sent).
    Refused,
    /// Closed: end of file, deadline, a malformed or forbidden message, or
    /// a refused hello.
    Closed(&'static str),
}

fn read_exact(t: &mut dyn Read, b: &mut [u8]) -> Result<(), Outcome> {
    t.read_exact(b)
        .map_err(|_| Outcome::Closed("closed or timed out"))
}

fn send(t: &mut dyn Write, m: ControlMsg, max_frame: u32) -> Result<(), Outcome> {
    let mut out = Vec::new();
    Encoder::new(max_frame, false)
        .encode(&Message::Control(m), &mut out)
        .map_err(|_| Outcome::Closed("an answer that does not encode"))?;
    t.write_all(&out)
        .and_then(|()| t.flush())
        .map_err(|_| Outcome::Closed("closed while answering"))
}

fn pair_request_kind() -> u8 {
    kind_of(&Message::Control(ControlMsg::PairRequest {
        inv_id: [0; 16],
        name: String::new(),
        platform: crabitty_session_proto::msg::Platform::Other,
        install_id: [0; 16],
        proof: [0; 32],
    }))
    .1
}

/// Runs the exchange on `t` (an unpaired TLS connection whose peer grants
/// nothing) whose handshake proved `key`.
pub(crate) fn run<T: Read + Write>(
    t: &mut T,
    key: &PublicKey,
    server: &ServerInfo,
    peer: &PeerInfo,
    devices: &dyn DevicesPort,
    exporter: &dyn ExporterSource,
) -> Outcome {
    match exchange(t, key, server, peer, devices, exporter) {
        Ok(o) | Err(o) => o,
    }
}

fn exchange<T: Read + Write>(
    t: &mut T,
    key: &PublicKey,
    server: &ServerInfo,
    peer: &PeerInfo,
    devices: &dyn DevicesPort,
    exporter: &dyn ExporterSource,
) -> Result<Outcome, Outcome> {
    let limits = Limits::default();
    // The hello, as the connection layer reads it (6.3 caps).
    let mut head = [0u8; FRAME_HEADER_LEN];
    read_exact(t, &mut head)?;
    let len = check_hello_header(&head, &limits).map_err(|_| Outcome::Closed("not a hello"))?;
    let mut hello = vec![0u8; FRAME_HEADER_LEN + len];
    hello[..FRAME_HEADER_LEN].copy_from_slice(&head);
    read_exact(t, &mut hello[FRAME_HEADER_LEN..])?;
    let mut dec = Decoder::new(limits.clone());
    dec.push(&hello)
        .map_err(|_| Outcome::Closed("a malformed hello"))?;
    let msg = match dec.next() {
        Ok(Some(Message::Control(m))) => m,
        _ => return Err(Outcome::Closed("a malformed hello")),
    };
    let info = match negotiate(&msg, server, peer) {
        // A client resumes only a connection it had as a paired device
        // (our pairing clients never set `resume`): refused at the hello.
        HelloOutcome::Accept(info, _) if info.resume => {
            let _ = send(
                t,
                ControlMsg::Refused {
                    reason: RefuseReason::Forbidden,
                    daemon_versions: [crabitty_session_proto::PROTO_VERSION.0; 2],
                    message: NOT_PAIRED.to_owned(),
                },
                crabitty_session_proto::MIN_MAX_FRAME,
            );
            return Err(Outcome::Closed("a resume from a key that is not paired"));
        }
        HelloOutcome::Accept(info, reply) => {
            send(t, reply, info.max_frame)?;
            info
        }
        HelloOutcome::Refuse(m) => {
            let _ = send(t, m, crabitty_session_proto::MIN_MAX_FRAME);
            return Err(Outcome::Closed("hello refused"));
        }
        HelloOutcome::Close(_) => return Err(Outcome::Closed("not a hello")),
    };
    // Exactly one `PairRequest`, whole in one small frame.
    read_exact(t, &mut head)?;
    let h = FrameHeader::parse(&head).ok_or(Outcome::Closed("a malformed frame"))?;
    if h.lane != Lane::Control
        || h.flags != 0
        || h.kind != pair_request_kind()
        || h.len > PAIR_REQUEST_MAX
    {
        // Not pairing: say so before closing (the frame is not read).
        let _ = send(
            t,
            ControlMsg::Error {
                code: ErrorCode::Forbidden,
                message: NOT_PAIRED.to_owned(),
                about: ErrorAbout::Request,
            },
            info.max_frame,
        );
        return Err(Outcome::Closed(
            "only PairRequest on an unpaired connection",
        ));
    }
    let mut frame = vec![0u8; FRAME_HEADER_LEN + h.len as usize];
    frame[..FRAME_HEADER_LEN].copy_from_slice(&head);
    read_exact(t, &mut frame[FRAME_HEADER_LEN..])?;
    let mut dec = Decoder::new(limits);
    dec.set_features(info.features);
    dec.set_max_frame(info.max_frame);
    dec.push(&frame)
        .map_err(|_| Outcome::Closed("a malformed PairRequest"))?;
    let req = match dec.next() {
        Ok(Some(Message::Control(m @ ControlMsg::PairRequest { .. }))) => m,
        _ => return Err(Outcome::Closed("a malformed PairRequest")),
    };
    let (answer, paired) = devices.pair(key, peer, req, exporter);
    let paired = paired.filter(|_| matches!(answer, ControlMsg::Paired { .. }));
    send(t, answer, info.max_frame)?;
    Ok(match paired {
        Some(p) => Outcome::Paired {
            hello,
            peer: Box::new(p),
        },
        None => Outcome::Refused,
    })
}
