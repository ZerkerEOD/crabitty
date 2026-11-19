//! The public API over a real loopback TCP socket against a scripted
//! server thread written here from RFC 6455 (the server side: it reads the
//! request, checks the key is 16 random bytes in base64, answers 101 with
//! the accept value, unmasks the client's frames and echoes binary
//! messages back unmasked, cut differently).

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use crabitty_ws::frame::{Frame, Opcode};
use crabitty_ws::fuzz::{decode_client, encode_server};
use crabitty_ws::{MAX_MESSAGE, WsError, client_handshake};

/// Reads one whole client frame from `r`.
fn read_client_frame(r: &mut impl Read) -> Option<Frame> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if let Some((f, _, n)) = decode_client(&buf) {
            assert_eq!(n, buf.len());
            return Some(f);
        }
        if r.read(&mut byte).ok()? == 0 {
            return None;
        }
        buf.push(byte[0]);
        // Read the payload in one go once the header is known.
        if buf.len() >= 2 {
            let hdr = match buf[1] & 0x7f {
                126 => 8,
                127 => 14,
                _ => 6,
            };
            if buf.len() == hdr {
                let len = match buf[1] & 0x7f {
                    126 => usize::from(u16::from_be_bytes([buf[2], buf[3]])),
                    127 => {
                        usize::try_from(u64::from_be_bytes(buf[2..10].try_into().unwrap())).unwrap()
                    }
                    n => usize::from(n),
                };
                let mut p = vec![0u8; len];
                r.read_exact(&mut p).ok()?;
                buf.extend_from_slice(&p);
            }
        }
    }
}

/// The scripted server: one connection. Returns the key the client sent.
fn serve(listener: &TcpListener) -> String {
    let (sock, _) = listener.accept().unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut r = BufReader::new(sock.try_clone().unwrap());
    let mut w = sock;
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    assert_eq!(line, "GET /v1/r/00112233 HTTP/1.1\r\n");
    let mut key = String::new();
    let mut auth = false;
    loop {
        line.clear();
        r.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.trim_end().split_once(": ").unwrap();
        match name {
            "Sec-WebSocket-Key" => key = value.to_string(),
            "Authorization" => auth = value == "Ticket AQID",
            "Sec-WebSocket-Version" => assert_eq!(value, "13"),
            _ => {}
        }
    }
    assert!(auth);
    assert_eq!(STANDARD.decode(&key).unwrap().len(), 16);
    let mut m = key.clone().into_bytes();
    m.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let accept = STANDARD.encode(crabitty_crypto::sha1_legacy(&m));
    write!(
        w,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    )
    .unwrap();
    // A ping first; the pong must come back before the echo starts.
    w.write_all(&encode_server(&Frame {
        fin: true,
        opcode: Opcode::Ping,
        payload: b"are you there".to_vec(),
    }))
    .unwrap();
    while let Some(f) = read_client_frame(&mut r) {
        match f.opcode {
            Opcode::Binary => {
                // Echo, cut into two fragments.
                let cut = f.payload.len() / 2;
                for (fin, opcode, part) in [
                    (false, Opcode::Binary, &f.payload[..cut]),
                    (true, Opcode::Continuation, &f.payload[cut..]),
                ] {
                    w.write_all(&encode_server(&Frame {
                        fin,
                        opcode,
                        payload: part.to_vec(),
                    }))
                    .unwrap();
                }
            }
            Opcode::Pong => assert_eq!(f.payload, b"are you there"),
            Opcode::Close => {
                // Answer the close with the same code, then end.
                w.write_all(&encode_server(&f)).unwrap();
                break;
            }
            o => panic!("client sent {o:?}"),
        }
    }
    key
}

fn connect(port: u16) -> crabitty_ws::WsStream {
    let sock = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    client_handshake(
        Box::new(sock),
        &format!("127.0.0.1:{port}"),
        "/v1/r/00112233",
        &[("Authorization".into(), "Ticket AQID".into())],
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap()
}

#[test]
fn a_byte_stream_round_trips_through_a_loopback_server() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || (serve(&listener), serve(&listener)));
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    for _ in 0..2 {
        let mut ws = connect(port);
        // write_all cuts a buffer into messages of at most 64 KiB; each
        // piece's echo is read before the next is sent, so neither side
        // waits on a full socket buffer.
        for piece in [
            &data[..1],
            &data[1..MAX_MESSAGE + 1],
            &data[MAX_MESSAGE + 1..],
        ] {
            ws.write_all(piece).unwrap();
            let mut back = vec![0u8; piece.len()];
            ws.read_exact(&mut back).unwrap();
            assert_eq!(back, piece);
        }
        ws.close(1000).unwrap();
        // The server's answering close ends the stream.
        let mut rest = Vec::new();
        assert_eq!(ws.read_to_end(&mut rest).unwrap(), 0);
        assert!(matches!(ws.write(b"x"), Err(e) if e.kind() == ErrorKind::BrokenPipe));
    }
    let (k1, k2) = server.join().unwrap();
    assert_ne!(k1, k2, "a fresh random key per handshake");
}

#[test]
fn a_refusing_server_answers_its_status() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut buf = [0u8; 1024];
        let _ = sock.read(&mut buf);
        sock.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
    });
    let sock = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    let r = client_handshake(
        Box::new(sock),
        "127.0.0.1",
        "/v1/r/00",
        &[],
        Instant::now() + Duration::from_secs(10),
    );
    assert!(matches!(r, Err(WsError::Status(401))));
    server.join().unwrap();
}
