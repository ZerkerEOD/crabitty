//! `WsStream::into_halves`: a reader and a writer on two threads over one
//! loopback TCP connection, against a server written here from RFC 6455
//! whose own reading and writing run on two threads as well. Full duplex
//! (a megabyte each way at once), pings answered while a large write is in
//! progress, the close handshake started by either side, a failure in one
//! half ending the other, and the shutdown handle.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hermitty_ws::frame::{Frame, Opcode};
use hermitty_ws::fuzz::{decode_client, encode_server};
use hermitty_ws::{MAX_MESSAGE, SplitIo, WsError, WsShutdown, WsStream, client_handshake};

const MIB: usize = 1 << 20;

/// Reads one whole client frame from `r` (`None` at the end of the stream).
fn read_client_frame(r: &mut impl Read) -> Option<Frame> {
    let mut head = [0u8; 2];
    r.read_exact(&mut head).ok()?;
    let mut buf = head.to_vec();
    let extra = match head[1] & 0x7f {
        126 => 2,
        127 => 8,
        _ => 0,
    };
    let mut ext = vec![0u8; extra];
    r.read_exact(&mut ext).ok()?;
    buf.extend_from_slice(&ext);
    let len = match head[1] & 0x7f {
        126 => usize::from(u16::from_be_bytes([ext[0], ext[1]])),
        127 => usize::try_from(u64::from_be_bytes(ext[..8].try_into().unwrap())).unwrap(),
        n => usize::from(n),
    };
    // The mask and the payload.
    let mut rest = vec![0u8; 4 + len];
    r.read_exact(&mut rest).ok()?;
    buf.extend_from_slice(&rest);
    let (f, _, used) = decode_client(&buf).expect("a well-formed masked client frame");
    assert_eq!(used, buf.len());
    Some(f)
}

fn server_frame(opcode: Opcode, payload: &[u8]) -> Vec<u8> {
    encode_server(&Frame {
        fin: true,
        opcode,
        payload: payload.to_vec(),
    })
}

/// Accepts one connection and answers the handshake: the server's read
/// side (buffered) and write side.
fn accept(listener: &TcpListener) -> (BufReader<TcpStream>, TcpStream) {
    let (sock, _) = listener.accept().unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut r = BufReader::new(sock.try_clone().unwrap());
    let mut w = sock;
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
    let accept = STANDARD.encode(hermitty_crypto::sha1_legacy(&m));
    write!(
        w,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    )
    .unwrap();
    (r, w)
}

fn connect(port: u16) -> WsStream {
    let sock = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    client_handshake(
        Box::new(sock),
        &format!("127.0.0.1:{port}"),
        "/v1/d/00",
        &[],
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap()
}

fn listen() -> (TcpListener, u16) {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// Every client frame until a close (whose payload is returned with the
/// binary bytes and the pong payloads seen).
struct Seen {
    data: Vec<u8>,
    pongs: Vec<Vec<u8>>,
    close: Option<Vec<u8>>,
}

fn drain_client(r: &mut impl Read) -> Seen {
    let mut seen = Seen {
        data: Vec::new(),
        pongs: Vec::new(),
        close: None,
    };
    while let Some(f) = read_client_frame(r) {
        assert!(f.fin, "the client never fragments");
        match f.opcode {
            Opcode::Binary => {
                assert!(!f.payload.is_empty() && f.payload.len() <= MAX_MESSAGE);
                seen.data.extend_from_slice(&f.payload);
            }
            Opcode::Pong => seen.pongs.push(f.payload),
            Opcode::Close => {
                seen.close = Some(f.payload);
                break;
            }
            o => panic!("client sent {o:?}"),
        }
    }
    seen
}

#[test]
fn a_megabyte_each_way_at_once() {
    let (listener, port) = listen();
    let up = pattern(MIB, 7);
    let down = pattern(MIB, 99);
    let (up2, down2) = (up.clone(), down.clone());
    let server = thread::spawn(move || {
        let (mut r, mut w) = accept(&listener);
        // The server writes its megabyte on its own thread while this one
        // reads the client's: neither side reads first.
        let writer = thread::spawn(move || {
            for chunk in down2.chunks(40_000) {
                w.write_all(&server_frame(Opcode::Binary, chunk)).unwrap();
            }
            w
        });
        let seen = drain_client(&mut r);
        let mut w = writer.join().unwrap();
        assert_eq!(seen.data, up2);
        assert_eq!(seen.close.as_deref(), Some(&1000u16.to_be_bytes()[..]));
        // Answer the close.
        w.write_all(&server_frame(Opcode::Close, &1000u16.to_be_bytes()))
            .unwrap();
    });

    let (mut reader, mut writer, _shutdown) = connect(port).into_halves().unwrap();
    let rt = thread::spawn(move || {
        let mut got = vec![0u8; MIB];
        reader.read_exact(&mut got).unwrap();
        // Then the answer to our close ends the stream.
        let mut rest = Vec::new();
        assert_eq!(reader.read_to_end(&mut rest).unwrap(), 0);
        got
    });
    writer.write_all(&up).unwrap();
    writer.close(1000).unwrap();
    assert_eq!(rt.join().unwrap(), down);
    server.join().unwrap();
    // A write after the close fails without sending.
    assert_eq!(
        writer.write(b"x").unwrap_err().kind(),
        ErrorKind::BrokenPipe
    );
}

#[test]
fn a_ping_during_a_large_write_is_answered_between_whole_frames() {
    let (listener, port) = listen();
    // The server tells the writing side when the pong has arrived; until
    // then the client keeps writing whole messages of a known pattern, so
    // the pong necessarily comes while a large write is under way.
    let (pong_seen_tx, pong_seen_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut r, mut w) = accept(&listener);
        // Wait for the client's first message, so the write is under way,
        // then ping; every frame after it must still decode whole.
        let first = read_client_frame(&mut r).unwrap();
        assert_eq!(first.opcode, Opcode::Binary);
        w.write_all(&server_frame(Opcode::Ping, b"still there?"))
            .unwrap();
        let mut data = first.payload;
        let mut pongs = 0;
        loop {
            let f = read_client_frame(&mut r).expect("frames until the close");
            match f.opcode {
                Opcode::Binary => data.extend_from_slice(&f.payload),
                Opcode::Pong => {
                    assert_eq!(f.payload, b"still there?");
                    pongs += 1;
                    pong_seen_tx.send(()).unwrap();
                }
                Opcode::Close => break,
                o => panic!("client sent {o:?}"),
            }
        }
        assert_eq!(pongs, 1);
        assert_eq!(data, pattern(data.len(), 3));
        assert_eq!(data.len() % MAX_MESSAGE, 0);
        w.write_all(&server_frame(Opcode::Close, &1000u16.to_be_bytes()))
            .unwrap();
    });

    let (mut reader, mut writer, _shutdown) = connect(port).into_halves().unwrap();
    let rt = thread::spawn(move || {
        // The reader answers the ping while the writer is writing; it
        // reads nothing else until the server's close.
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap()
    });
    // The pattern repeats every 256 bytes, so every message is the same.
    let msg = pattern(MAX_MESSAGE, 3);
    let mut sent = 0usize;
    loop {
        writer.write_all(&msg).unwrap();
        sent += MAX_MESSAGE;
        if pong_seen_rx.try_recv().is_ok() {
            break;
        }
        assert!(sent < 64 * MIB, "no pong after {sent} bytes");
    }
    writer.close(1000).unwrap();
    assert_eq!(rt.join().unwrap(), 0);
    server.join().unwrap();
}

#[test]
fn a_close_from_the_server_ends_the_reader_and_stops_the_writer() {
    for (code, end_of_stream) in [(1000u16, true), (4429, false)] {
        let (listener, port) = listen();
        let server = thread::spawn(move || {
            let (mut r, mut w) = accept(&listener);
            w.write_all(&server_frame(Opcode::Close, &code.to_be_bytes()))
                .unwrap();
            // The client echoes the code.
            let seen = drain_client(&mut r);
            assert_eq!(seen.close.as_deref(), Some(&code.to_be_bytes()[..]));
        });
        let (mut reader, mut writer, _shutdown) = connect(port).into_halves().unwrap();
        let mut buf = [0u8; 16];
        let r = reader.read(&mut buf);
        if end_of_stream {
            assert_eq!(r.unwrap(), 0);
        } else {
            let e = r.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::ConnectionAborted);
            let inner = e.into_inner().unwrap().downcast::<WsError>().unwrap();
            assert!(matches!(*inner, WsError::Closed(4429)));
        }
        server.join().unwrap();
        // The reader answered the close, so the writer sends nothing more.
        assert_eq!(
            writer.write(b"late").unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
        // Closing again is a no-op.
        writer.close(1000).unwrap();
    }
}

#[test]
fn a_protocol_error_seen_by_the_reader_ends_the_writer_too() {
    let (listener, port) = listen();
    let server = thread::spawn(move || {
        let (mut r, mut w) = accept(&listener);
        // A text message on a data socket: 1002.
        w.write_all(&server_frame(Opcode::Text, b"hello")).unwrap();
        let seen = drain_client(&mut r);
        assert_eq!(seen.close.as_deref(), Some(&1002u16.to_be_bytes()[..]));
    });
    let (mut reader, mut writer, _shutdown) = connect(port).into_halves().unwrap();
    let e = reader.read(&mut [0u8; 8]).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidData);
    server.join().unwrap();
    assert!(writer.write(b"x").is_err());
    // The reader keeps answering the same failure.
    assert!(reader.read(&mut [0u8; 8]).is_err());
}

#[test]
fn a_write_failure_ends_the_reader_too() {
    let (listener, port) = listen();
    let server = thread::spawn(move || {
        let (r, w) = accept(&listener);
        drop((r, w));
    });
    let (mut reader, mut writer, shutdown) = connect(port).into_halves().unwrap();
    server.join().unwrap();
    // The peer is gone; writing fails sooner or later (a reset), and from
    // then on both halves answer an error.
    let data = pattern(MAX_MESSAGE, 1);
    let mut failed = false;
    for _ in 0..1000 {
        if writer.write(&data).is_err() {
            failed = true;
            break;
        }
    }
    assert!(failed, "writing to a closed peer must fail");
    assert!(reader.read(&mut [0u8; 8]).is_err());
    shutdown.shutdown();
}

#[test]
fn the_shutdown_handle_unblocks_a_blocked_reader() {
    let (listener, port) = listen();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (_r, _w) = accept(&listener);
        // Silent until the test ends.
        let _ = done_rx.recv_timeout(Duration::from_secs(30));
    });
    let (mut reader, _writer, shutdown) = connect(port).into_halves().unwrap();
    let (tx, rx) = mpsc::channel();
    let rt = thread::spawn(move || {
        let r = reader.read(&mut [0u8; 8]);
        tx.send(r.map_err(|e| e.kind())).unwrap();
    });
    // Whether the reader is already blocked or not, it returns: a shut
    // down socket reads as the end of the stream.
    shutdown.shutdown();
    shutdown.shutdown();
    let r = rx.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(r, Ok(0));
    rt.join().unwrap();
    done_tx.send(()).unwrap();
    server.join().unwrap();
}

/// This thread's id under `/proc/self/task`.
#[cfg(target_os = "linux")]
fn my_tid() -> String {
    std::fs::read_link("/proc/thread-self")
        .expect("/proc/thread-self")
        .file_name()
        .expect("a thread id")
        .to_string_lossy()
        .into_owned()
}

/// Whether thread `tid` of this process sleeps in the kernel (state `S`).
#[cfg(target_os = "linux")]
fn sleeping(tid: &str) -> bool {
    std::fs::read_to_string(format!("/proc/self/task/{tid}/stat"))
        .ok()
        .and_then(|s| s.rsplit_once(") ").map(|(_, rest)| rest.starts_with('S')))
        .unwrap_or(false)
}

/// The shutdown handle wakes a writer blocked on a full socket (the server
/// upgraded and never reads again): the write fails within a deadline.
/// The writer is shown asleep inside the write first (Linux: its thread's
/// state).
#[cfg(target_os = "linux")]
#[test]
fn the_shutdown_handle_unblocks_a_blocked_writer() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (listener, port) = listen();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (_r, _w) = accept(&listener);
        // Never reads, until the test ends.
        let _ = done_rx.recv_timeout(Duration::from_secs(60));
    });
    let (_reader, mut writer, shutdown) = connect(port).into_halves().unwrap();
    let inside = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&inside);
    let (tid_tx, tid_rx) = mpsc::channel();
    let (tx, rx) = mpsc::channel();
    let wt = thread::spawn(move || {
        tid_tx.send(my_tid()).unwrap();
        let chunk = pattern(32 << 10, 3);
        loop {
            flag.store(true, Ordering::SeqCst);
            let r = writer.write_all(&chunk).and_then(|()| writer.flush());
            flag.store(false, Ordering::SeqCst);
            if let Err(e) = r {
                tx.send(e.kind()).unwrap();
                return;
            }
        }
    });
    let tid = tid_rx.recv().unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    while !(inside.load(Ordering::SeqCst) && sleeping(&tid)) {
        assert!(Instant::now() < until, "the writer never blocked");
        thread::sleep(Duration::from_millis(1));
    }
    let at = Instant::now();
    shutdown.shutdown();
    let kind = rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the blocked write returned after the shutdown");
    assert!(at.elapsed() < Duration::from_secs(5), "{:?}", at.elapsed());
    assert_ne!(kind, ErrorKind::Interrupted);
    wt.join().unwrap();
    done_tx.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn dropping_both_halves_says_goodbye() {
    let (listener, port) = listen();
    let server = thread::spawn(move || {
        let (mut r, _w) = accept(&listener);
        drain_client(&mut r)
    });
    let (reader, mut writer, _shutdown) = connect(port).into_halves().unwrap();
    writer.write_all(b"last words").unwrap();
    drop(writer);
    // The reader still holds the sending side: nothing yet.
    drop(reader);
    let seen = server.join().unwrap();
    assert_eq!(seen.data, b"last words");
    assert_eq!(seen.close.as_deref(), Some(&1000u16.to_be_bytes()[..]));
}

#[test]
fn bytes_received_before_the_split_go_to_the_reader() {
    let (listener, port) = listen();
    let server = thread::spawn(move || {
        let (mut r, mut w) = accept(&listener);
        // Two messages; the client reads half of the first before it
        // splits.
        w.write_all(&server_frame(Opcode::Binary, b"0123456789"))
            .unwrap();
        w.write_all(&server_frame(Opcode::Binary, b"abc")).unwrap();
        drain_client(&mut r)
    });
    let mut ws = connect(port);
    let mut five = [0u8; 5];
    ws.read_exact(&mut five).unwrap();
    assert_eq!(&five, b"01234");
    let (mut reader, writer, _shutdown) = ws.into_halves().unwrap();
    let mut rest = [0u8; 8];
    reader.read_exact(&mut rest).unwrap();
    assert_eq!(&rest, b"56789abc");
    drop((reader, writer));
    server.join().unwrap();
}

#[test]
fn a_stream_that_is_not_tcp_needs_its_own_split() {
    // A stream over memory: into_halves refuses it.
    let io = std::io::Cursor::new(Vec::<u8>::new());
    let ws = hermitty_ws::fuzz::stream(Box::new(io), Vec::new());
    let e = ws.into_halves().err().unwrap();
    assert_eq!(e.kind(), ErrorKind::Unsupported);

    // A caller-provided split works over any stream it can divide: here a
    // TCP socket handed over as a plain `ReadWrite` and divided by the
    // caller.
    let (listener, port) = listen();
    let server = thread::spawn(move || {
        let (mut r, mut w) = accept(&listener);
        w.write_all(&server_frame(Opcode::Binary, b"hi")).unwrap();
        drain_client(&mut r)
    });
    let sock = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    let keep = sock.try_clone().unwrap();
    let ws = client_handshake(
        Box::new(sock),
        &format!("127.0.0.1:{port}"),
        "/v1/d/00",
        &[],
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    let (mut reader, mut writer, _shutdown) = ws
        .into_halves_with(move |io| {
            // The caller's own division; the original stream is dropped.
            drop(io);
            let reader = keep.try_clone()?;
            let stop = keep.try_clone()?;
            Ok(SplitIo {
                reader: Box::new(reader),
                writer: Box::new(keep),
                shutdown: WsShutdown::new(move || {
                    let _ = stop.shutdown(std::net::Shutdown::Both);
                }),
            })
        })
        .unwrap();
    let mut two = [0u8; 2];
    reader.read_exact(&mut two).unwrap();
    assert_eq!(&two, b"hi");
    writer.write_all(b"yo").unwrap();
    writer.close(1000).unwrap();
    let seen = server.join().unwrap();
    assert_eq!(seen.data, b"yo");
    assert_eq!(seen.close.as_deref(), Some(&1000u16.to_be_bytes()[..]));
}
