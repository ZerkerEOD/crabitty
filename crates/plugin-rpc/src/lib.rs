//! Service-tier plugin RPC (ADR 0114 and its 2026-11-16 amendment;
//! `docs/specs/plugins.md` section 8).
//!
//! Layers, bottom up:
//! 1. **Channel**: one inherited, pre-connected duplex byte stream per
//!    plugin process (Unix: a `socketpair` end at fd 3; Windows: the client
//!    end of a single-instance named pipe passed in the handle list). No
//!    name, no listener. Descriptors travel beside frames (`SCM_RIGHTS`,
//!    `DuplicateHandle`), never inside them.
//! 2. **Frames** ([`Frame`], [`FrameDecoder`]): `u32` LE payload length,
//!    `u32` LE channel id, `u8` flags, payload. At most [`MAX_FRAME`] bytes
//!    of payload. Channel 0 is control; every call gets a fresh odd
//!    (host-initiated) or even (plugin-initiated) channel id.
//! 3. **Control** ([`Control`]): hello and ready (version and capability
//!    handshake), ping and pong, cancel, shutdown. Encoded with the small
//!    tagged format below so the Go SDK implements it without a codec
//!    library.
//! 4. **Calls** ([`call`], [`api`]): the WIT functions of the `service`
//!    world, payloads in the component-model value encoding as wRPC defines
//!    it ([`value`]; the ADR 0114 spike outcome: the encoding, not the wRPC
//!    crates). [`remote`] adds the API 1.1 shapes (remote sessions);
//!    [`views`] and [`capture`] add those of API 1.3 (views in a tab,
//!    capture of command output, channels to a host), [`place`] that of
//!    API 1.4, [`procs`] those of API 1.5 (folders listed with times,
//!    running programs by name), [`hosts`] those of API 1.6 (shares,
//!    quiet channels to a host, ssh panes), [`status`] that of API 1.7
//!    (an icon and a short text for a status item) and [`own`] those of
//!    API 1.8 (the plugin's own program in a pane, the state of a pane's
//!    repository, the icon `branch`).
//!
//! [`conn`] carries frames over the inherited channel, [`client`] is the
//! plugin side. `WIRE.md` next to this crate's manifest is the normative
//! byte-level description (for the Go SDK); `tests/fixtures/` pins it.
//!
//! Everything a plugin sends is hostile: lengths are checked before any
//! allocation and decoding never panics.

#![deny(unsafe_code)]

use std::fmt;

pub mod api;
pub mod call;
pub mod capture;
pub mod client;
pub mod conn;
#[doc(hidden)]
pub mod fuzz;
pub mod hosts;
pub mod own;
pub mod place;
pub mod procs;
pub mod remote;
pub mod status;
mod sys;
#[cfg(feature = "test-service")]
pub mod test_service;
pub mod value;
pub mod views;

/// Protocol major version; must match exactly.
pub const PROTOCOL_VERSION: u16 = 1;
/// Largest frame payload (ADR 0114: 1 MiB).
pub const MAX_FRAME: usize = 1 << 20;
/// Bytes before the payload.
pub const HEADER_LEN: usize = 9;
/// Largest control message.
pub const MAX_CONTROL: usize = 64 * 1024;
/// Most capabilities in a hello.
pub const MAX_GRANTS: usize = 256;
/// Environment variable naming the inherited descriptor on Unix.
pub const RPC_FD_ENV_SUFFIX: &str = "_RPC_FD";
/// Environment variable suffix naming the two inherited pipe handles on
/// Windows (`<read>,<write>`, decimal handle values).
pub const RPC_HANDLES_ENV_SUFFIX: &str = "_RPC_HANDLES";
/// The descriptor number on Unix.
pub const RPC_FD: i32 = 3;

/// Frame flags.
pub mod flags {
    /// First frame of a channel.
    pub const OPEN: u8 = 1;
    /// Last frame of a channel.
    pub const END: u8 = 2;
    /// The sender abandons the channel (cancel); no reply follows.
    pub const RESET: u8 = 4;
    /// A descriptor accompanies this frame (out of band).
    pub const HANDLE: u8 = 8;
    /// Every defined bit.
    pub const ALL: u8 = OPEN | END | RESET | HANDLE;
}

/// One frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Channel (0 = control).
    pub channel: u32,
    /// [`flags`].
    pub flags: u8,
    /// Payload, at most [`MAX_FRAME`] bytes.
    pub payload: Vec<u8>,
}

/// A protocol violation; the host kills the plugin on any of these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtocolError {
    /// A frame or control message over its limit.
    TooLarge(usize),
    /// Undefined flag bits.
    BadFlags(u8),
    /// A control message that does not decode.
    BadControl(&'static str),
    /// Protocol major versions differ.
    Version {
        /// Ours.
        ours: u16,
        /// Theirs.
        theirs: u16,
    },
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge(n) => write!(f, "frame of {n} bytes over the limit"),
            Self::BadFlags(b) => write!(f, "undefined frame flags {b:#04x}"),
            Self::BadControl(why) => write!(f, "bad control message: {why}"),
            Self::Version { ours, theirs } => {
                write!(f, "protocol version {theirs}, this host speaks {ours}")
            }
        }
    }
}

impl std::error::Error for ProtocolError {}

impl Frame {
    /// Appends the encoded frame to `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ProtocolError> {
        if self.payload.len() > MAX_FRAME {
            return Err(ProtocolError::TooLarge(self.payload.len()));
        }
        if self.flags & !flags::ALL != 0 {
            return Err(ProtocolError::BadFlags(self.flags));
        }
        out.extend_from_slice(&(self.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.channel.to_le_bytes());
        out.push(self.flags);
        out.extend_from_slice(&self.payload);
        Ok(())
    }
}

/// Incremental decoder: feed bytes as they arrive, take whole frames.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    /// Empty.
    pub fn new() -> Self {
        Self::default()
    }

    /// No buffered bytes (the stream may end here cleanly).
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Adds received bytes.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next whole frame, `Ok(None)` if more bytes are needed. A
    /// header announcing more than [`MAX_FRAME`] fails at once, before
    /// the payload is buffered.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, ProtocolError> {
        let Some(header) = self.buf.get(..HEADER_LEN) else {
            return Ok(None);
        };
        let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let channel = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        let fl = header[8];
        if len > MAX_FRAME {
            return Err(ProtocolError::TooLarge(len));
        }
        if fl & !flags::ALL != 0 {
            return Err(ProtocolError::BadFlags(fl));
        }
        if self.buf.len() < HEADER_LEN + len {
            return Ok(None);
        }
        let payload = self.buf[HEADER_LEN..HEADER_LEN + len].to_vec();
        self.buf.drain(..HEADER_LEN + len);
        Ok(Some(Frame {
            channel,
            flags: fl,
            payload,
        }))
    }
}

/// Control-channel messages (channel 0).
///
/// Encoding: one tag byte, then fields in order. `u16`/`u32`/`u64` are
/// little-endian; a string is a `u32` LE length then UTF-8 bytes; a list is
/// a `u32` LE count then its items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Control {
    /// Host → plugin, first message.
    Hello {
        /// [`PROTOCOL_VERSION`].
        protocol: u16,
        /// The WIT API version the host implements (`1.0.0-draft.1`).
        api: String,
        /// Granted capabilities (manifest strings), fixed for the process.
        granted: Vec<String>,
        /// Random value the plugin echoes in `Ready`.
        nonce: u64,
    },
    /// Plugin → host, reply to `Hello`.
    Ready {
        /// [`PROTOCOL_VERSION`].
        protocol: u16,
        /// The API version the plugin was built against.
        api: String,
        /// SDK name and version (`rust/0.1.0`, `go/0.1.0`), for logs.
        sdk: String,
        /// The `Hello` nonce.
        nonce: u64,
    },
    /// Liveness probe; answered with `Pong` of the same value.
    Ping(u64),
    /// Answer to `Ping`.
    Pong(u64),
    /// Abandon a call channel.
    Cancel(u32),
    /// Host → plugin: finish within the grace period, then exit.
    Shutdown,
}

const T_HELLO: u8 = 1;
const T_READY: u8 = 2;
const T_PING: u8 = 3;
const T_PONG: u8 = 4;
const T_CANCEL: u8 = 5;
const T_SHUTDOWN: u8 = 6;

impl Control {
    /// Encodes the message.
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Vec::new();
        let s = |o: &mut Vec<u8>, v: &str| {
            o.extend_from_slice(&(v.len() as u32).to_le_bytes());
            o.extend_from_slice(v.as_bytes());
        };
        match self {
            Self::Hello {
                protocol,
                api,
                granted,
                nonce,
            } => {
                o.push(T_HELLO);
                o.extend_from_slice(&protocol.to_le_bytes());
                s(&mut o, api);
                o.extend_from_slice(&(granted.len() as u32).to_le_bytes());
                for g in granted {
                    s(&mut o, g);
                }
                o.extend_from_slice(&nonce.to_le_bytes());
            }
            Self::Ready {
                protocol,
                api,
                sdk,
                nonce,
            } => {
                o.push(T_READY);
                o.extend_from_slice(&protocol.to_le_bytes());
                s(&mut o, api);
                s(&mut o, sdk);
                o.extend_from_slice(&nonce.to_le_bytes());
            }
            Self::Ping(v) => {
                o.push(T_PING);
                o.extend_from_slice(&v.to_le_bytes());
            }
            Self::Pong(v) => {
                o.push(T_PONG);
                o.extend_from_slice(&v.to_le_bytes());
            }
            Self::Cancel(c) => {
                o.push(T_CANCEL);
                o.extend_from_slice(&c.to_le_bytes());
            }
            Self::Shutdown => o.push(T_SHUTDOWN),
        }
        o
    }

    /// Decodes a message; never panics.
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() > MAX_CONTROL {
            return Err(ProtocolError::TooLarge(bytes.len()));
        }
        let mut r = Reader(bytes);
        let msg = match r.u8()? {
            T_HELLO => {
                let protocol = r.u16()?;
                let api = r.string()?;
                let n = r.u32()? as usize;
                if n > MAX_GRANTS {
                    return Err(ProtocolError::BadControl("too many capabilities"));
                }
                let mut granted = Vec::with_capacity(n);
                for _ in 0..n {
                    granted.push(r.string()?);
                }
                Self::Hello {
                    protocol,
                    api,
                    granted,
                    nonce: r.u64()?,
                }
            }
            T_READY => Self::Ready {
                protocol: r.u16()?,
                api: r.string()?,
                sdk: r.string()?,
                nonce: r.u64()?,
            },
            T_PING => Self::Ping(r.u64()?),
            T_PONG => Self::Pong(r.u64()?),
            T_CANCEL => Self::Cancel(r.u32()?),
            T_SHUTDOWN => Self::Shutdown,
            _ => return Err(ProtocolError::BadControl("unknown tag")),
        };
        if !r.0.is_empty() {
            return Err(ProtocolError::BadControl("trailing bytes"));
        }
        Ok(msg)
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], ProtocolError> {
        let (a, b) = self
            .0
            .split_at_checked(n)
            .ok_or(ProtocolError::BadControl("truncated"))?;
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, ProtocolError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, ProtocolError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, ProtocolError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64, ProtocolError> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_le_bytes(a))
    }
    fn string(&mut self) -> Result<String, ProtocolError> {
        let n = self.u32()? as usize;
        if n > 1024 {
            return Err(ProtocolError::BadControl("string over 1 KiB"));
        }
        String::from_utf8(self.take(n)?.to_vec())
            .map_err(|_| ProtocolError::BadControl("not UTF-8"))
    }
}

/// Checks a plugin's `Ready` against the host's `Hello` (ADR 0114
/// handshake): same protocol, same nonce, and an API the host serves
/// (`accepts` is the manifest range check of the plugin-api crate).
pub fn check_ready(
    hello_nonce: u64,
    ready: &Control,
    accepts: impl Fn(&str) -> bool,
) -> Result<(), ProtocolError> {
    match ready {
        Control::Ready {
            protocol,
            api,
            nonce,
            ..
        } => {
            if *protocol != PROTOCOL_VERSION {
                return Err(ProtocolError::Version {
                    ours: PROTOCOL_VERSION,
                    theirs: *protocol,
                });
            }
            if *nonce != hello_nonce {
                return Err(ProtocolError::BadControl("nonce mismatch"));
            }
            if !accepts(api) {
                return Err(ProtocolError::BadControl("API version not served"));
            }
            Ok(())
        }
        _ => Err(ProtocolError::BadControl("expected ready")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_in_pieces() {
        let frames = [
            Frame {
                channel: 0,
                flags: flags::OPEN,
                payload: b"hello".to_vec(),
            },
            Frame {
                channel: 7,
                flags: flags::END | flags::HANDLE,
                payload: vec![],
            },
        ];
        let mut wire = Vec::new();
        for f in &frames {
            f.encode_into(&mut wire).unwrap();
        }
        let mut d = FrameDecoder::new();
        let mut got = Vec::new();
        for b in &wire {
            d.push(std::slice::from_ref(b));
            while let Some(f) = d.next_frame().unwrap() {
                got.push(f);
            }
        }
        assert_eq!(got, frames);
    }

    #[test]
    fn oversized_header_fails_before_buffering() {
        let mut d = FrameDecoder::new();
        let mut h = ((MAX_FRAME + 1) as u32).to_le_bytes().to_vec();
        h.extend_from_slice(&[0, 0, 0, 0, 0]);
        d.push(&h);
        assert_eq!(d.next_frame(), Err(ProtocolError::TooLarge(MAX_FRAME + 1)));
        let mut d = FrameDecoder::new();
        d.push(&[0, 0, 0, 0, 1, 0, 0, 0, 0x80]);
        assert_eq!(d.next_frame(), Err(ProtocolError::BadFlags(0x80)));
    }

    #[test]
    fn control_round_trip_and_garbage() {
        let msgs = [
            Control::Hello {
                protocol: 1,
                api: "1.0.0-draft.1".into(),
                granted: vec!["process.spawn:ssh".into()],
                nonce: 42,
            },
            Control::Ready {
                protocol: 1,
                api: "1.0.0-draft.1".into(),
                sdk: "rust/0.0.0".into(),
                nonce: 42,
            },
            Control::Ping(9),
            Control::Pong(9),
            Control::Cancel(3),
            Control::Shutdown,
        ];
        for m in &msgs {
            assert_eq!(&Control::decode(&m.encode()).unwrap(), m);
            let e = m.encode();
            for cut in 0..e.len() {
                assert!(Control::decode(&e[..cut]).is_err());
            }
        }
        assert!(Control::decode(&[1, 1, 0, 255, 255, 255, 255]).is_err());
        let ready = &msgs[1];
        assert!(check_ready(42, ready, |a| a == "1.0.0-draft.1").is_ok());
        assert!(check_ready(41, ready, |_| true).is_err());
        assert!(check_ready(42, ready, |_| false).is_err());
    }
}
