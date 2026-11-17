//! The RFC 6455 section 5 frame. The types and the client encoder are
//! complete (WP-0); [`decode`] is a stub (WP-WS).

use crate::{NOT_BUILT, WsError};

/// A frame's opcode (RFC 6455 5.2). Reserved opcodes are a protocol error
/// when decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Opcode {
    /// 0x0.
    Continuation,
    /// 0x1.
    Text,
    /// 0x2.
    Binary,
    /// 0x8.
    Close,
    /// 0x9.
    Ping,
    /// 0xA.
    Pong,
}

impl Opcode {
    /// The 4-bit wire value.
    #[must_use]
    pub fn bits(self) -> u8 {
        match self {
            Self::Continuation => 0x0,
            Self::Text => 0x1,
            Self::Binary => 0x2,
            Self::Close => 0x8,
            Self::Ping => 0x9,
            Self::Pong => 0xA,
        }
    }

    /// The opcode of a 4-bit value; `None` for a reserved one.
    #[must_use]
    pub fn from_bits(b: u8) -> Option<Self> {
        Some(match b {
            0x0 => Self::Continuation,
            0x1 => Self::Text,
            0x2 => Self::Binary,
            0x8 => Self::Close,
            0x9 => Self::Ping,
            0xA => Self::Pong,
            _ => return None,
        })
    }

    /// A control frame (close, ping, pong: payload at most 125 bytes, never
    /// fragmented).
    #[must_use]
    pub fn is_control(self) -> bool {
        matches!(self, Self::Close | Self::Ping | Self::Pong)
    }
}

/// One frame, unmasked payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// The final fragment of its message.
    pub fin: bool,
    /// Opcode.
    pub opcode: Opcode,
    /// Payload (unmasked).
    pub payload: Vec<u8>,
}

/// Decodes one frame a server sent from the start of `b`: `Ok(None)` when
/// more bytes are needed, else the frame and the bytes it used. A masked
/// server frame, a reserved bit or opcode, a fragmented or over-125-byte
/// control frame, a non-minimal length or a payload over `cap` is an
/// error. Stub (WP-WS).
pub fn decode(b: &[u8], cap: usize) -> Result<Option<(Frame, usize)>, WsError> {
    let _ = (b, cap);
    Err(WsError::Protocol(NOT_BUILT))
}

/// Appends `f` as a client frame (RFC 6455 5.2): FIN and opcode, the MASK
/// bit set, the minimal length encoding, `mask` and the masked payload.
/// The caller draws a fresh random `mask` per frame (5.3). Complete.
pub fn encode_client(f: &Frame, mask: [u8; 4], out: &mut Vec<u8>) {
    out.push(if f.fin { 0x80 } else { 0 } | f.opcode.bits());
    let n = f.payload.len();
    if n < 126 {
        // `n` < 126 fits the 7-bit field.
        out.push(0x80 | n as u8);
    } else if let Ok(n16) = u16::try_from(n) {
        out.push(0x80 | 126);
        out.extend_from_slice(&n16.to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(n as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    out.extend(f.payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rfc_6455_masked_hello() {
        // RFC 6455 5.7: a single-frame masked text message "Hello".
        let mut out = Vec::new();
        let f = Frame {
            fin: true,
            opcode: Opcode::Text,
            payload: b"Hello".to_vec(),
        };
        encode_client(&f, [0x37, 0xfa, 0x21, 0x3d], &mut out);
        assert_eq!(
            out,
            [
                0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58
            ]
        );
    }

    #[test]
    fn lengths_use_the_minimal_encoding() {
        for (n, header) in [(125, 2), (126, 4), (65_535, 4), (65_536, 10)] {
            let mut out = Vec::new();
            let f = Frame {
                fin: true,
                opcode: Opcode::Binary,
                payload: vec![0; n],
            };
            encode_client(&f, [1, 2, 3, 4], &mut out);
            assert_eq!(out.len(), header + 4 + n, "{n}");
        }
        for b in 0..16 {
            assert_eq!(Opcode::from_bits(b).map(Opcode::bits), {
                matches!(b, 0 | 1 | 2 | 8 | 9 | 10).then_some(b)
            });
        }
    }
}
