//! The inner TLS of the broker path (spec 8.1, 8.4) over a split
//! WebSocket: the device's `TlsTransport` runs over `WsStream::into_halves`
//! given to `session_tls::Duplex` (the full-duplex construction BROKERC
//! and BROKERD use), the daemon's over a scripted WebSocket server end
//! written here from RFC 6455 (it unmasks the client's binary frames and
//! sends its own unmasked). A megabyte goes each way at once through TLS
//! inside WebSocket messages; the exporters agree; a shutdown ends both.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use crabitty_crypto::{Identity, context};
use crabitty_session_tls::{
    ConnPolicy, Duplex, PinnedKeys, TlsTransport, client_config, server_config,
};
use crabitty_session_transport::{PeerKind, ShutdownHandle, Transport};
use crabitty_ws::client_handshake;
use crabitty_ws::frame::{Frame, Opcode};
use crabitty_ws::fuzz::{decode_client, encode_server};

const TIMEOUT: Duration = Duration::from_secs(10);
const MIB: usize = 1 << 20;

/// The server end's reader: the payload of the client's binary frames.
struct ServerReader {
    r: BufReader<TcpStream>,
    pending: Vec<u8>,
    pos: usize,
}

impl Read for ServerReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.pending.len() {
            let mut head = [0u8; 2];
            match self.r.read_exact(&mut head) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(0),
                Err(e) => return Err(e),
            }
            let extra = match head[1] & 0x7f {
                126 => 2,
                127 => 8,
                _ => 0,
            };
            let mut frame = head.to_vec();
            let mut ext = vec![0u8; extra];
            self.r.read_exact(&mut ext)?;
            frame.extend_from_slice(&ext);
            let len = match head[1] & 0x7f {
                126 => usize::from(u16::from_be_bytes([ext[0], ext[1]])),
                127 => usize::try_from(u64::from_be_bytes(ext[..8].try_into().unwrap())).unwrap(),
                n => usize::from(n),
            };
            let mut rest = vec![0u8; 4 + len];
            self.r.read_exact(&mut rest)?;
            frame.extend_from_slice(&rest);
            let (f, _, _) = decode_client(&frame).expect("a well-formed client frame");
            match f.opcode {
                Opcode::Binary => {
                    self.pending = f.payload;
                    self.pos = 0;
                }
                Opcode::Close => return Ok(0),
                o => panic!("client sent {o:?} on a data socket"),
            }
        }
        let n = buf.len().min(self.pending.len() - self.pos);
        buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// The server end's writer: one unmasked binary frame per write.
struct ServerWriter(TcpStream);

impl Write for ServerWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(crabitty_ws::MAX_MESSAGE);
        self.0.write_all(&encode_server(&Frame {
            fin: true,
            opcode: Opcode::Binary,
            payload: buf[..n].to_vec(),
        }))?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Accepts one WebSocket connection and answers its handshake; the
/// server end as a `Duplex`.
fn accept_ws(listener: &TcpListener) -> Duplex {
    let (sock, _) = listener.accept().unwrap();
    let mut r = BufReader::new(sock.try_clone().unwrap());
    let mut w = sock.try_clone().unwrap();
    let mut line = String::new();
    let mut key = String::new();
    r.read_line(&mut line).unwrap();
    loop {
        line.clear();
        r.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        if let Some(v) = line.trim_end().strip_prefix("Sec-WebSocket-Key: ") {
            key = v.to_string();
        }
    }
    let mut m = key.into_bytes();
    m.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let accept = STANDARD.encode(crabitty_crypto::sha1_legacy(&m));
    write!(
        w,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    )
    .unwrap();
    Duplex {
        reader: Box::new(ServerReader {
            r,
            pending: Vec::new(),
            pos: 0,
        }),
        writer: Box::new(ServerWriter(w)),
        shutdown: ShutdownHandle::new(move || {
            let _ = sock.shutdown(Shutdown::Both);
        }),
    }
}

/// The device's end: a WebSocket client split into halves, as a `Duplex`.
fn connect_ws(port: u16) -> Duplex {
    let sock = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    let ws = client_handshake(
        Box::new(sock),
        &format!("127.0.0.1:{port}"),
        "/v1/r/00112233445566778899aabbccddeeff",
        &[("Authorization".into(), "Ticket AQID".into())],
        Instant::now() + TIMEOUT,
    )
    .unwrap();
    let (reader, writer, stop) = ws.into_halves().unwrap();
    Duplex {
        reader: Box::new(reader),
        writer: Box::new(writer),
        shutdown: ShutdownHandle::new(move || stop.shutdown()),
    }
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(13).wrapping_add(seed))
        .collect()
}

/// Writes `data` through `w` while `r` reads as many bytes on another
/// thread; the bytes `r` read.
fn both_ways(
    w: Box<dyn Write + Send>,
    r: impl Read + Send + 'static,
    data: Vec<u8>,
) -> thread::JoinHandle<Vec<u8>> {
    let n = data.len();
    let writer = thread::spawn(move || {
        let mut w = w;
        for c in data.chunks(10_007) {
            w.write_all(c).unwrap();
        }
        w.flush().unwrap();
    });
    thread::spawn(move || {
        let mut r = r;
        let mut got = vec![0u8; n];
        r.read_exact(&mut got).unwrap();
        writer.join().unwrap();
        got
    })
}

#[test]
fn inner_tls_runs_full_duplex_over_split_websocket_halves() {
    let daemon = Arc::new(Identity::generate().unwrap());
    let device = Arc::new(Identity::generate().unwrap());
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let scfg = server_config(daemon.clone()).unwrap();
    let server = thread::spawn(move || {
        TlsTransport::accept_with(
            accept_ws(&listener),
            scfg,
            PeerKind::Broker,
            Instant::now() + TIMEOUT,
            ConnPolicy::default(),
        )
        .unwrap()
    });
    let ccfg = client_config(device.clone(), PinnedKeys::One(daemon.public())).unwrap();
    let client = TlsTransport::connect_with(
        connect_ws(port),
        ccfg,
        PeerKind::Broker,
        Instant::now() + TIMEOUT,
        ConnPolicy::default(),
    )
    .unwrap();
    let acc = server.join().unwrap();
    assert_eq!(acc.client_key, device.public());
    let s = acc.transport;
    assert_eq!(
        client.exporter(context::exporter::PAIR, None).unwrap(),
        s.exporter(context::exporter::PAIR, None).unwrap()
    );

    // A megabyte each way at the same time: a half-duplex WebSocket under
    // the TLS would deadlock once both socket buffers fill.
    let up = pattern(MIB, 1);
    let down = pattern(MIB, 2);
    let cw = client.split_writer().unwrap();
    let sw = s.split_writer().unwrap();
    let client_stop = client.shutdown_handle();
    let a = both_ways(cw, s, up.clone());
    let b = both_ways(sw, client, down.clone());
    assert!(a.join().unwrap() == up, "device to daemon bytes changed");
    assert!(b.join().unwrap() == down, "daemon to device bytes changed");
    // Ends both halves of the device's WebSocket (idempotent).
    client_stop.shutdown();
    client_stop.shutdown();
}
