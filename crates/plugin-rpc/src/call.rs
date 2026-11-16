//! Calls over the frame layer (`WIRE.md` section 4).
//!
//! A call is one **request message** on a fresh channel and one **response
//! message** on the same channel. A message is the concatenation of the
//! payloads of the frames from the first (flag `OPEN` on a request) to the
//! last (flag `END`). Host-initiated calls use odd channel ids, plugin
//! initiated calls even ids; ids increase and are never reused within a
//! connection. Either side abandons a call with a frame flagged `RESET`
//! (or `Control::Cancel`); nothing more is sent on that channel.
//!
//! Request payload: `string` function name (`fs.open`), then the
//! arguments in order (value encoding). Response payload: one status byte,
//! then for status 0 the function's result value (nothing for a function
//! without one), for status 1 a `string` saying why the callee could not run
//! the call at all (unknown function, malformed arguments).

use std::collections::HashMap;

use crate::value::{Reader, Value, ValueError, Writer};
use crate::{Frame, MAX_FRAME, ProtocolError, flags};

/// Largest request or response message: a 16 MiB `fs.replace` plus room for
/// its path and name.
pub const MAX_MESSAGE: usize = 17 << 20;
/// Calls in flight per direction; more is a protocol violation.
pub const MAX_OPEN_CHANNELS: usize = 64;
/// Longest function name.
pub const MAX_NAME: usize = 64;

/// Response status byte: the callee ran the function.
pub const STATUS_RETURNED: u8 = 0;
/// Response status byte: the callee could not run it.
pub const STATUS_FAILED: u8 = 1;

/// Who opened a channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// Odd ids.
    Host,
    /// Even ids (never 0).
    Plugin,
}

impl Side {
    /// Who opened `channel` (`None` for control).
    pub fn of(channel: u32) -> Option<Self> {
        match channel {
            0 => None,
            c if c % 2 == 1 => Some(Self::Host),
            _ => Some(Self::Plugin),
        }
    }
}

/// Hands out this side's channel ids.
#[derive(Debug)]
pub struct ChannelIds {
    next: u32,
}

impl ChannelIds {
    /// For `side`.
    pub fn new(side: Side) -> Self {
        Self {
            next: match side {
                Side::Host => 1,
                Side::Plugin => 2,
            },
        }
    }

    /// The next id; `None` once the id space is used up (the connection
    /// must then be restarted, after about two billion calls).
    pub fn next_id(&mut self) -> Option<u32> {
        let id = self.next;
        self.next = self.next.checked_add(2)?;
        Some(id)
    }
}

/// Encodes a request: name, then the already encoded arguments.
pub fn request_payload(name: &str, args: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(name.len() + args.len() + 2);
    p.string(name);
    p.extend_from_slice(args);
    p
}

/// Splits a request into its function name and argument bytes.
pub fn parse_request(payload: &[u8]) -> Result<(String, &[u8]), ValueError> {
    let mut r = Reader::new(payload);
    let name = r.string()?;
    if name.is_empty()
        || name.len() > MAX_NAME
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    {
        return Err(ValueError("bad function name"));
    }
    let used = payload.len() - r.remaining();
    Ok((name, &payload[used..]))
}

/// A response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Response {
    /// The function's encoded result.
    Returned(Vec<u8>),
    /// The callee could not run the call.
    Failed(String),
}

impl Response {
    /// Encodes it.
    pub fn payload(&self) -> Vec<u8> {
        let mut p = Vec::new();
        match self {
            Self::Returned(v) => {
                p.push(STATUS_RETURNED);
                p.extend_from_slice(v);
            }
            Self::Failed(why) => {
                p.push(STATUS_FAILED);
                p.string(why);
            }
        }
        p
    }

    /// Decodes it.
    pub fn parse(payload: &[u8]) -> Result<Self, ValueError> {
        let mut r = Reader::new(payload);
        match r.byte()? {
            STATUS_RETURNED => Ok(Self::Returned(payload[1..].to_vec())),
            STATUS_FAILED => {
                let why = r.string()?;
                r.finish()?;
                Ok(Self::Failed(why))
            }
            _ => Err(ValueError("unknown response status")),
        }
    }

    /// The typed result, or why there is none.
    pub fn into_value<T: Value>(self) -> Result<T, String> {
        match self {
            Self::Returned(b) => T::from_bytes(&b).map_err(|e| e.to_string()),
            Self::Failed(why) => Err(why),
        }
    }
}

/// Splits a message into frames: at most [`MAX_FRAME`] bytes each, `first`
/// flags on the first frame, `END` on the last, `handle_on_last` adds
/// `HANDLE` to the last frame (the descriptor travels with it).
pub fn frames(channel: u32, first: u8, payload: &[u8], handle_on_last: bool) -> Vec<Frame> {
    let mut out = Vec::new();
    let mut chunks = payload.chunks(MAX_FRAME).peekable();
    let mut fl = first;
    if chunks.peek().is_none() {
        let mut f = fl | flags::END;
        if handle_on_last {
            f |= flags::HANDLE;
        }
        out.push(Frame {
            channel,
            flags: f,
            payload: Vec::new(),
        });
        return out;
    }
    while let Some(c) = chunks.next() {
        let last = chunks.peek().is_none();
        let mut f = fl;
        if last {
            f |= flags::END;
            if handle_on_last {
                f |= flags::HANDLE;
            }
        }
        out.push(Frame {
            channel,
            flags: f,
            payload: c.to_vec(),
        });
        fl = 0;
    }
    out
}

/// A whole message taken off a channel.
#[derive(Debug, PartialEq, Eq)]
pub struct Message {
    /// Channel id.
    pub channel: u32,
    /// Concatenated payloads.
    pub payload: Vec<u8>,
    /// Frames of this message flagged `HANDLE`.
    pub handles: usize,
    /// The first frame carried `OPEN` (a request).
    pub request: bool,
}

/// What a frame on a call channel completed.
#[derive(Debug, PartialEq, Eq)]
pub enum Assembled {
    /// More frames are needed.
    Partial,
    /// A whole message.
    Message(Message),
    /// The peer abandoned the channel.
    Reset(u32),
}

#[derive(Debug, Default)]
struct Partial {
    payload: Vec<u8>,
    handles: usize,
    request: bool,
}

/// Reassembles messages from frames and enforces the channel rules: a
/// request starts with `OPEN` on a channel the peer may open and has not
/// used; a response continues a channel this side opened; nothing exceeds
/// [`MAX_MESSAGE`]; at most [`MAX_OPEN_CHANNELS`] are open at once.
#[derive(Debug)]
pub struct Assembler {
    peer: Side,
    open: HashMap<u32, Partial>,
    /// Highest request channel the peer opened so far.
    last_peer: u32,
}

impl Assembler {
    /// For the side that receives from `peer`.
    pub fn new(peer: Side) -> Self {
        Self {
            peer,
            open: HashMap::new(),
            last_peer: 0,
        }
    }

    /// Takes one frame (not control). `awaiting(channel)` says whether this
    /// side opened `channel` and still waits for its response.
    pub fn push(
        &mut self,
        frame: Frame,
        awaiting: impl Fn(u32) -> bool,
    ) -> Result<Assembled, ProtocolError> {
        let ch = frame.channel;
        let side = Side::of(ch).ok_or(ProtocolError::BadControl("control frame in a call"))?;
        if frame.flags & flags::RESET != 0 {
            self.open.remove(&ch);
            return Ok(Assembled::Reset(ch));
        }
        let opening = frame.flags & flags::OPEN != 0;
        if opening {
            if side != self.peer || ch <= self.last_peer {
                return Err(ProtocolError::BadControl(
                    "request on a channel the peer may not open",
                ));
            }
            if self.open.len() >= MAX_OPEN_CHANNELS {
                return Err(ProtocolError::BadControl("too many calls in flight"));
            }
            self.last_peer = ch;
            self.open.insert(
                ch,
                Partial {
                    request: true,
                    ..Partial::default()
                },
            );
        } else if !self.open.contains_key(&ch) {
            if side == self.peer || !awaiting(ch) {
                return Err(ProtocolError::BadControl(
                    "frame on a channel that is not open",
                ));
            }
            if self.open.len() >= MAX_OPEN_CHANNELS {
                return Err(ProtocolError::BadControl("too many calls in flight"));
            }
            self.open.insert(ch, Partial::default());
        }
        let p = self
            .open
            .get_mut(&ch)
            .ok_or(ProtocolError::BadControl("channel vanished"))?;
        if p.payload.len() + frame.payload.len() > MAX_MESSAGE {
            return Err(ProtocolError::TooLarge(
                p.payload.len() + frame.payload.len(),
            ));
        }
        p.payload.extend_from_slice(&frame.payload);
        if frame.flags & flags::HANDLE != 0 {
            p.handles += 1;
        }
        if frame.flags & flags::END == 0 {
            return Ok(Assembled::Partial);
        }
        let p = self
            .open
            .remove(&ch)
            .ok_or(ProtocolError::BadControl("channel vanished"))?;
        Ok(Assembled::Message(Message {
            channel: ch,
            payload: p.payload,
            handles: p.handles,
            request: p.request,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_responses_reassemble() {
        let big = vec![7u8; MAX_FRAME * 2 + 5];
        let req = request_payload("fs.replace", &big);
        let fr = frames(2, flags::OPEN, &req, false);
        assert_eq!(fr.len(), 3);
        let mut a = Assembler::new(Side::Plugin);
        let mut got = None;
        for f in fr {
            if let Assembled::Message(m) = a.push(f, |_| false).unwrap() {
                got = Some(m);
            }
        }
        let m = got.unwrap();
        assert!(m.request);
        let (name, args) = parse_request(&m.payload).unwrap();
        assert_eq!(name, "fs.replace");
        assert_eq!(args, &big[..]);

        // A response on a host channel the host is waiting for.
        let mut host = Assembler::new(Side::Plugin);
        let resp = Response::Returned(vec![0, 5]).payload();
        let fr = frames(3, 0, &resp, true);
        let Assembled::Message(m) = host.push(fr[0].clone(), |c| c == 3).unwrap() else {
            panic!()
        };
        assert_eq!(m.handles, 1);
        assert_eq!(
            Response::parse(&m.payload)
                .unwrap()
                .into_value::<Result<u32, String>>(),
            Ok(Ok(5))
        );
    }

    #[test]
    fn channel_rules() {
        let mut a = Assembler::new(Side::Plugin);
        let open = |ch| Frame {
            channel: ch,
            flags: flags::OPEN,
            payload: vec![],
        };
        // The plugin may not open odd channels.
        assert!(a.push(open(3), |_| false).is_err());
        assert_eq!(a.push(open(2), |_| false), Ok(Assembled::Partial));
        // Ids increase.
        assert!(a.push(open(2), |_| false).is_err());
        // A response nobody waits for.
        let mut b = Assembler::new(Side::Plugin);
        let stray = Frame {
            channel: 5,
            flags: flags::END,
            payload: vec![],
        };
        assert!(b.push(stray, |_| false).is_err());
        // Too many in flight.
        let mut c = Assembler::new(Side::Plugin);
        for i in 0..MAX_OPEN_CHANNELS as u32 {
            c.push(open(2 + 2 * i), |_| false).unwrap();
        }
        assert!(c.push(open(1000), |_| false).is_err());
        // Reset forgets.
        let reset = Frame {
            channel: 2,
            flags: flags::RESET,
            payload: vec![],
        };
        assert_eq!(c.push(reset, |_| false), Ok(Assembled::Reset(2)));
    }

    #[test]
    fn ids_alternate_parity() {
        let mut h = ChannelIds::new(Side::Host);
        let mut p = ChannelIds::new(Side::Plugin);
        assert_eq!((h.next_id(), h.next_id()), (Some(1), Some(3)));
        assert_eq!((p.next_id(), p.next_id()), (Some(2), Some(4)));
        assert_eq!(Side::of(0), None);
    }

    #[test]
    fn names_are_checked() {
        assert!(parse_request(&request_payload("fs.open", &[])).is_ok());
        assert!(parse_request(&request_payload("FS.open", &[])).is_err());
        assert!(parse_request(&request_payload("", &[])).is_err());
        assert!(parse_request(&request_payload(&"a".repeat(65), &[])).is_err());
    }
}
