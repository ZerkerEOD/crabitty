//! Fuzz target bodies (spec 23.4: `ws_frames`, `ws_handshake`), shared by
//! the cargo-fuzz binaries in `fuzz/` and the crate's stable replay test
//! over `fuzz/seeds/` and `fuzz/regressions/`, plus the scripted stream
//! and the unmasked server encoder the tests use. Each body must never
//! panic on any input; the assertions in them are the invariants.

use std::io::{self, ErrorKind, Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::conn::close_code_valid;
use crate::frame::{Frame, Opcode, decode};
use crate::{MAX_CONTROL_MESSAGE, MAX_MESSAGE, WsError, WsStream, handshake};

/// The `Sec-WebSocket-Key` bytes of the `ws_handshake` target (seeds carry
/// the matching accept value, [`FUZZ_ACCEPT`]).
pub const FUZZ_KEY: [u8; 16] = [0x5a; 16];
/// `Sec-WebSocket-Accept` for [`FUZZ_KEY`].
pub const FUZZ_ACCEPT: &str = "1nwQI3IBoftOh+fG2YorpTWcrHs=";
/// The request target of the `ws_handshake` target.
pub const FUZZ_PATH: &str = "/v1/daemon";

/// A scripted peer: reads hand out `input` in pieces of at most `chunk`
/// bytes (every other read answering `WouldBlock` when `stall` is set, as
/// a stream with a read timeout does), then end of stream; writes are
/// recorded (up to 4 MiB) in the shared buffer.
pub struct MockIo {
    input: Vec<u8>,
    pos: usize,
    chunk: usize,
    stall: bool,
    stalled: bool,
    written: Arc<Mutex<Vec<u8>>>,
}

impl MockIo {
    /// The stream and the buffer its writes land in.
    #[must_use]
    pub fn new(input: &[u8], chunk: usize, stall: bool) -> (Self, Arc<Mutex<Vec<u8>>>) {
        let written = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                input: input.to_vec(),
                pos: 0,
                chunk: chunk.max(1),
                stall,
                stalled: false,
                written: written.clone(),
            },
            written,
        )
    }
}

impl Read for MockIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stall {
            self.stalled = !self.stalled;
            if self.stalled {
                return Err(io::Error::new(ErrorKind::WouldBlock, "scripted stall"));
            }
        }
        let n = buf.len().min(self.chunk).min(self.input.len() - self.pos);
        buf[..n].copy_from_slice(&self.input[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Records `buf` in `written` (up to 4 MiB in all).
fn record(written: &Mutex<Vec<u8>>, buf: &[u8]) -> io::Result<usize> {
    let mut w = written.lock().map_err(|_| io::Error::other("poisoned"))?;
    if w.len() + buf.len() > 4 << 20 {
        return Err(io::Error::new(ErrorKind::BrokenPipe, "scripted peer full"));
    }
    w.extend_from_slice(buf);
    Ok(buf.len())
}

impl Write for MockIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        record(&self.written, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The write half of a split [`MockIo`]: writes land in the same buffer.
struct MockWriter(Arc<Mutex<Vec<u8>>>);

impl Write for MockWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        record(&self.0, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Splits a stream over a [`MockIo`] into its reader and a writer into the
/// same record (tests and the fuzz target's split mode).
pub fn split_mock(io: Box<dyn crate::ReadWrite>) -> io::Result<crate::SplitIo> {
    let any: Box<dyn std::any::Any + Send> = io;
    let mock = any
        .downcast::<MockIo>()
        .map_err(|_| io::Error::new(ErrorKind::Unsupported, "not a MockIo"))?;
    let writer = MockWriter(mock.written.clone());
    Ok(crate::SplitIo {
        reader: mock,
        writer: Box::new(writer),
        shutdown: crate::WsShutdown::new(|| {}),
    })
}

/// `f` as a server sends it: unmasked, minimal length encoding.
#[must_use]
pub fn encode_server(f: &Frame) -> Vec<u8> {
    let mut out = vec![if f.fin { 0x80 } else { 0 } | f.opcode.bits()];
    let n = f.payload.len();
    if n < 126 {
        out.push(n as u8);
    } else if let Ok(n16) = u16::try_from(n) {
        out.push(126);
        out.extend_from_slice(&n16.to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(n as u64).to_be_bytes());
    }
    out.extend_from_slice(&f.payload);
    out
}

/// Decodes one frame a client sent (masked; the server side of RFC 6455
/// 5.3): the frame, its mask and the bytes used, or `None` if `b` does not
/// start with a whole, valid, masked frame.
#[must_use]
pub fn decode_client(b: &[u8]) -> Option<(Frame, [u8; 4], usize)> {
    let (&b0, rest) = b.split_first()?;
    let (&b1, rest) = rest.split_first()?;
    if b0 & 0x70 != 0 || b1 & 0x80 == 0 {
        return None;
    }
    let opcode = Opcode::from_bits(b0 & 0x0f)?;
    let (len, rest) = match b1 & 0x7f {
        126 => {
            let (l, r) = rest.split_at_checked(2)?;
            (usize::from(u16::from_be_bytes([l[0], l[1]])), r)
        }
        127 => {
            let (l, r) = rest.split_at_checked(8)?;
            let mut a = [0; 8];
            a.copy_from_slice(l);
            (usize::try_from(u64::from_be_bytes(a)).ok()?, r)
        }
        n => (usize::from(n), rest),
    };
    let (m, rest) = rest.split_at_checked(4)?;
    let mask = [m[0], m[1], m[2], m[3]];
    let payload = rest.get(..len)?;
    let used = b.len() - rest.len() + len;
    let payload = payload
        .iter()
        .enumerate()
        .map(|(i, c)| c ^ mask[i % 4])
        .collect();
    Some((
        Frame {
            fin: b0 & 0x80 != 0,
            opcode,
            payload,
        },
        mask,
        used,
    ))
}

/// A [`WsStream`] over `io` with `leftover` already received (tests).
#[must_use]
pub fn stream(io: Box<dyn crate::ReadWrite>, leftover: Vec<u8>) -> WsStream {
    WsStream::new(io, leftover)
}

/// The handshake with a fixed key (tests and the fuzz target).
pub fn handshake_with_key(
    io: Box<dyn crate::ReadWrite>,
    host: &str,
    path: &str,
    headers: &[(String, String)],
    deadline: Instant,
    key: [u8; 16],
) -> Result<WsStream, WsError> {
    handshake::client_with_key(io, host, path, headers, deadline, key)
}

/// Read chunk sizes the selector byte picks from.
const CHUNKS: [usize; 8] = [1, 2, 3, 7, 64, 1000, 4096, 1 << 20];

/// The selector byte: bits 0-1 the decode cap, bit 2 the text view, bit 3
/// stalls, bits 4-6 the read chunk, bit 7 (`ws_frames`, byte-stream view
/// only) the split halves instead of the whole stream.
struct Sel {
    cap: usize,
    text: bool,
    stall: bool,
    chunk: usize,
    halves: bool,
}

fn sel(b: u8) -> Sel {
    Sel {
        cap: [MAX_MESSAGE, MAX_CONTROL_MESSAGE, 125, 0][usize::from(b & 3)],
        text: b & 4 != 0,
        stall: b & 8 != 0,
        chunk: CHUNKS[usize::from((b >> 4) & 7)],
        halves: b & 0x80 != 0,
    }
}

/// Reads `r` to its end; the payload bytes read.
fn drain_bytes(r: &mut impl Read) -> usize {
    let mut total = 0usize;
    let mut buf = [0u8; 4096];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                assert!(n <= buf.len());
                total += n;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
    }
    total
}

/// Drives `s` to its end: as a byte stream, or as the text view.
fn drain(mut s: WsStream, text: bool, input_len: usize) {
    let mut total = 0usize;
    if text {
        let Ok(mut t) = s.into_text() else {
            return;
        };
        loop {
            match t.recv() {
                Ok(m) => {
                    assert!(m.len() <= MAX_CONTROL_MESSAGE);
                    total += m.len();
                }
                Err(WsError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
        }
    } else {
        total = drain_bytes(&mut s);
    }
    assert!(total <= input_len, "more payload out than bytes in");
}

/// Every byte the client wrote after the handshake is whole, masked,
/// unfragmented control frames (it sends no data in these targets): pongs,
/// and at most one close, last, with an empty or valid two-byte status.
fn check_written(mut w: &[u8]) {
    let mut closed = false;
    while !w.is_empty() {
        let (f, _, n) = decode_client(w).expect("client wrote a malformed frame");
        assert!(f.fin, "client fragmented a control frame");
        assert!(!closed, "client sent a frame after its close");
        match f.opcode {
            Opcode::Pong => assert!(f.payload.len() <= 125),
            Opcode::Close => {
                closed = true;
                match f.payload[..] {
                    [] => {}
                    [a, b] => assert!(close_code_valid(u16::from_be_bytes([a, b]))),
                    _ => panic!("client close payload {:?}", f.payload),
                }
            }
            o => panic!("client sent {o:?}"),
        }
        w = &w[n..];
    }
}

/// Fuzz body `ws_frames`: the first byte selects the cap, the view, stalls
/// and the read size; the rest is what a server sends after the handshake.
/// The codec must re-encode every frame it accepts to the same bytes (the
/// minimal-length rule makes server frames canonical), and the stream and
/// text views must end cleanly, answering only with valid control frames.
pub fn ws_frames(data: &[u8]) {
    let Some((&b, rest)) = data.split_first() else {
        return;
    };
    let s = sel(b);
    let mut left = rest;
    while let Ok(Some((f, n))) = decode(left, s.cap) {
        assert!(n > 0 && n <= left.len());
        assert!(f.payload.len() <= s.cap);
        assert_eq!(encode_server(&f), left[..n]);
        left = &left[n..];
    }
    let (io, written) = MockIo::new(rest, s.chunk, s.stall);
    let ws = stream(Box::new(io), Vec::new());
    if s.halves && !s.text {
        // The reader half answers through the shared sending side; the
        // writer half sends nothing here. Dropping both says goodbye as
        // the whole stream does.
        let (mut r, w, _shutdown) = ws.into_halves_with(split_mock).expect("a MockIo splits");
        assert!(
            drain_bytes(&mut r) <= rest.len(),
            "more payload out than bytes in"
        );
        drop((r, w));
    } else {
        drain(ws, s.text, rest.len());
    }
    let w = written.lock().map(|w| w.clone()).unwrap_or_default();
    check_written(&w);
}

/// Fuzz body `ws_handshake`: the first byte as in [`ws_frames`]; the rest
/// is the server's whole answer to the handshake (head and first frames).
pub fn ws_handshake(data: &[u8]) {
    let Some((&b, rest)) = data.split_first() else {
        return;
    };
    let s = sel(b);
    let (io, written) = MockIo::new(rest, s.chunk, s.stall);
    let r = handshake_with_key(
        Box::new(io),
        "broker.invalid:8443",
        FUZZ_PATH,
        &[("Authorization".into(), "Grant fuzz".into())],
        Instant::now() + Duration::from_secs(60),
        FUZZ_KEY,
    );
    let ok = r.is_ok();
    if let Ok(ws) = r {
        drain(ws, s.text, rest.len());
    }
    let w = written.lock().map(|w| w.clone()).unwrap_or_default();
    let end = w
        .windows(4)
        .position(|x| x == b"\r\n\r\n")
        .expect("request head written whole")
        + 4;
    assert!(w.starts_with(b"GET /v1/daemon HTTP/1.1\r\n"));
    if ok {
        check_written(&w[end..]);
    } else {
        // A failed handshake writes nothing after the request.
        assert_eq!(end, w.len());
    }
}
