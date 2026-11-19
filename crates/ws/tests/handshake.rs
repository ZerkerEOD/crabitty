//! The client handshake (RFC 6455 4.1, 4.2.2; spec 8.7) against scripted
//! server answers: the RFC's own key and accept value, the exact request,
//! and hostile or broken responses.

use std::io::{self, ErrorKind, Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_ws::frame::Opcode;
use crabitty_ws::fuzz::{FUZZ_ACCEPT, FUZZ_KEY, MockIo, decode_client, handshake_with_key};
use crabitty_ws::{MAX_RESPONSE_HEAD, WsError, WsStream};

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

fn auth() -> Vec<(String, String)> {
    vec![("Authorization".into(), "Ticket AQID".into())]
}

/// A 101 answer for [`FUZZ_KEY`] with extra header lines.
fn ok_head(extra: &str) -> String {
    format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {FUZZ_ACCEPT}\r\n{extra}\r\n"
    )
}

fn run(response: &[u8], chunk: usize, stall: bool) -> (Result<WsStream, WsError>, Vec<u8>) {
    let (io, w) = MockIo::new(response, chunk, stall);
    let r = handshake_with_key(
        Box::new(io),
        "broker.test:8443",
        "/v1/daemon",
        &auth(),
        soon(),
        FUZZ_KEY,
    );
    let w = w.lock().unwrap().clone();
    (r, w)
}

fn protocol(response: &str) -> &'static str {
    match run(response.as_bytes(), 1 << 20, false).0 {
        Err(WsError::Protocol(p)) => p,
        Err(e) => panic!("{e:?} for {response:?}"),
        Ok(_) => panic!("accepted {response:?}"),
    }
}

#[test]
fn the_rfc_6455_key_and_accept() {
    // RFC 6455 1.3 and 4.2.2: the key "dGhlIHNhbXBsZSBub25jZQ==" (the 16
    // bytes "the sample nonce") is answered with this accept value.
    let response = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                    Connection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";
    let (io, w) = MockIo::new(response.as_bytes(), 1 << 20, false);
    let r = handshake_with_key(
        Box::new(io),
        "server.example.com",
        "/chat",
        &[],
        soon(),
        *b"the sample nonce",
    );
    assert!(r.is_ok());
    let req = String::from_utf8(w.lock().unwrap().clone()).unwrap();
    assert!(req.contains("\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"));
}

#[test]
fn the_request_is_exactly_this() {
    let (r, w) = run(ok_head("").as_bytes(), 1 << 20, false);
    assert!(r.is_ok());
    assert_eq!(
        String::from_utf8(w).unwrap(),
        "GET /v1/daemon HTTP/1.1\r\nHost: broker.test:8443\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: WlpaWlpaWlpaWlpaWlpaWg==\r\n\
         Sec-WebSocket-Version: 13\r\nAuthorization: Ticket AQID\r\n\r\n"
    );
}

#[test]
fn frames_after_the_head_are_kept_whatever_the_read_size() {
    let mut response = ok_head("Server: test\r\nDate: today\r\n").into_bytes();
    response.extend_from_slice(&[0x82, 0x03, b'a', b'b', b'c', 0x89, 0x00, 0x82, 0x01, b'd']);
    for (chunk, stall) in [
        (1, false),
        (1, true),
        (5, true),
        (100, false),
        (1 << 20, false),
    ] {
        let (r, _) = run(&response, chunk, stall);
        let mut s = r.unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 16];
        loop {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(got, b"abcd", "chunk {chunk}");
    }
}

#[test]
fn header_names_and_tokens_are_case_insensitive() {
    let response = format!(
        "HTTP/1.1 101 OK\r\nupgrade: WebSocket\r\nCONNECTION: keep-alive, upgrade\r\n\
         sec-websocket-accept:{FUZZ_ACCEPT}  \r\nSec-WebSocket-Extensions:\r\n\r\n"
    );
    assert!(run(response.as_bytes(), 1 << 20, false).0.is_ok());
    // `Connection` split over two lines.
    let response = format!(
        "HTTP/1.1 101\r\nUpgrade: websocket\r\nConnection: keep-alive\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Accept: {FUZZ_ACCEPT}\r\n\r\n"
    );
    assert!(run(response.as_bytes(), 1 << 20, false).0.is_ok());
}

#[test]
fn other_statuses_are_returned_and_redirects_not_followed() {
    for (head, code) in [
        ("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n", 200),
        (
            "HTTP/1.1 301 Moved\r\nLocation: ws://elsewhere.test/\r\n\r\n",
            301,
        ),
        (
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\n\r\n",
            302,
        ),
        ("HTTP/1.1 401 Unauthorized\r\n\r\n", 401),
        (
            "HTTP/1.1 426 Upgrade Required\r\nSec-WebSocket-Version: 13\r\n\r\n",
            426,
        ),
        ("HTTP/1.1 100 Continue\r\n\r\n", 100),
        ("HTTP/1.1 503\r\n\r\n", 503),
    ] {
        let (r, w) = run(head.as_bytes(), 1 << 20, false);
        assert!(
            matches!(r, Err(WsError::Status(c)) if c == code),
            "{head:?}"
        );
        // Exactly one request was written: nothing was followed.
        assert_eq!(w.windows(4).filter(|x| x == b"GET ").count(), 1);
    }
}

#[test]
fn a_wrong_or_missing_accept_fails() {
    let wrong = "HTTP/1.1 101 x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";
    assert_eq!(protocol(wrong), "Sec-WebSocket-Accept missing or wrong");
    let missing = "HTTP/1.1 101 x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
    assert_eq!(protocol(missing), "Sec-WebSocket-Accept missing or wrong");
    let lower = ok_head("").replace(FUZZ_ACCEPT, &FUZZ_ACCEPT.to_lowercase());
    assert_eq!(protocol(&lower), "Sec-WebSocket-Accept missing or wrong");
    let twice = ok_head(&format!("Sec-WebSocket-Accept: {FUZZ_ACCEPT}\r\n"));
    assert_eq!(protocol(&twice), "Sec-WebSocket-Accept repeated");
}

#[test]
fn upgrade_connection_extensions_and_subprotocols() {
    let head = |upgrade: &str, connection: &str, extra: &str| {
        format!(
            "HTTP/1.1 101 x\r\n{upgrade}{connection}Sec-WebSocket-Accept: {FUZZ_ACCEPT}\r\n{extra}\r\n"
        )
    };
    let up = "Upgrade: websocket\r\n";
    let conn = "Connection: Upgrade\r\n";
    assert_eq!(protocol(&head("", conn, "")), "no Upgrade: websocket");
    assert_eq!(
        protocol(&head("Upgrade: h2c\r\n", conn, "")),
        "Upgrade is not websocket"
    );
    assert_eq!(
        protocol(&head(up, conn, "Upgrade: websocket2\r\n")),
        "Upgrade is not websocket"
    );
    assert_eq!(protocol(&head(up, "", "")), "no Connection: Upgrade");
    assert_eq!(
        protocol(&head(up, "Connection: keep-alive, upgraded\r\n", "")),
        "no Connection: Upgrade"
    );
    for extra in [
        "Sec-WebSocket-Extensions: permessage-deflate\r\n",
        "Sec-WebSocket-Protocol: chat\r\n",
    ] {
        assert_eq!(
            protocol(&head(up, conn, extra)),
            "server chose an extension or subprotocol"
        );
    }
}

#[test]
fn malformed_heads_fail() {
    for (response, why) in [
        ("HTTP/1.0 101 x\r\n\r\n", "malformed status line"),
        ("HTTP/2 101\r\n\r\n", "malformed status line"),
        ("HTTP/1.1 1010 x\r\n\r\n", "malformed status line"),
        ("HTTP/1.1 10 x\r\n\r\n", "malformed status line"),
        ("HTTP/1.1 1x1 x\r\n\r\n", "malformed status line"),
        ("HTTP/1.1  101 x\r\n\r\n", "malformed status line"),
        ("http/1.1 101 x\r\n\r\n", "malformed status line"),
        ("HTTP/1.1 101 x\u{1}\r\n\r\n", "malformed status line"),
        ("\r\n\r\n", "malformed status line"),
        (
            "HTTP/1.1 101 x\nUpgrade: websocket\r\n\r\n",
            "bare CR or LF in the response head",
        ),
        (
            "HTTP/1.1 101 x\r\nUpgrade: web\rsocket\r\n\r\n",
            "bare CR or LF in the response head",
        ),
    ] {
        assert_eq!(protocol(response), why, "{response:?}");
    }
    for (line, why) in [
        (" folded: yes\r\n", "folded header line"),
        ("\tfolded: yes\r\n", "folded header line"),
        ("no colon here\r\n", "header line without a colon"),
        (": empty name\r\n", "invalid header name"),
        ("bad name: x\r\n", "invalid header name"),
        ("bad(name): x\r\n", "invalid header name"),
        ("X-Nul: a\u{0}b\r\n", "control character in a header value"),
        (
            "X-Esc: a\u{1b}[31mb\r\n",
            "control character in a header value",
        ),
        ("X-Del: a\u{7f}\r\n", "control character in a header value"),
    ] {
        assert_eq!(protocol(&ok_head(line)), why, "{line:?}");
    }
    // Bytes over 0x7f in a value (obs-text) and a tab are allowed.
    let mut ok = ok_head("X-Tab: a\tb\r\n").into_bytes();
    let at = ok.len() - 2;
    ok.splice(at..at, b"X-Latin: caf\xe9\r\n".iter().copied());
    assert!(run(&ok, 1 << 20, false).0.is_ok());
}

#[test]
fn the_head_is_capped_at_8_kib() {
    // A head of exactly the cap (terminator included) is read.
    let base = ok_head("X-Pad: \r\n");
    let pad = MAX_RESPONSE_HEAD - base.len();
    let exact = ok_head(&format!("X-Pad: {}\r\n", "p".repeat(pad)));
    assert_eq!(exact.len(), MAX_RESPONSE_HEAD);
    assert!(run(exact.as_bytes(), 1 << 20, false).0.is_ok());
    assert!(run(exact.as_bytes(), 3, true).0.is_ok());
    // One byte more is refused, however it arrives.
    let over = ok_head(&format!("X-Pad: {}\r\n", "p".repeat(pad + 1)));
    for chunk in [1, 4096, 1 << 20] {
        assert!(matches!(
            run(over.as_bytes(), chunk, false).0,
            Err(WsError::TooLarge)
        ));
    }
    // A server that never ends its head: refused after at most the cap and
    // one read, not read to its end.
    let endless = format!("HTTP/1.1 101 x\r\n{}", "X-A: b\r\n".repeat(1 << 16));
    let (io, _) = MockIo::new(endless.as_bytes(), 1 << 20, false);
    let read = Arc::new(Mutex::new(0));
    let counted = Counting {
        inner: io,
        read: read.clone(),
    };
    let r = handshake_with_key(Box::new(counted), "h", "/", &[], soon(), FUZZ_KEY);
    assert!(matches!(r, Err(WsError::TooLarge)));
    assert!(*read.lock().unwrap() <= MAX_RESPONSE_HEAD + 4096);
}

#[test]
fn the_end_of_the_stream_inside_the_head() {
    for response in [
        "",
        "HTTP/1.1 101 x\r\n",
        "HTTP/1.1 101 x\r\nUpgrade: websocket\r\n\r",
    ] {
        match run(response.as_bytes(), 1, false).0 {
            Err(WsError::Io(e)) => assert_eq!(e.kind(), ErrorKind::UnexpectedEof),
            r => panic!("{:?}", r.err()),
        }
    }
}

/// A stream whose reads always time out.
struct Silent;

impl Read for Silent {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        std::thread::sleep(Duration::from_millis(5));
        Err(io::Error::new(ErrorKind::WouldBlock, "read timeout"))
    }
}

impl Write for Silent {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn the_deadline_ends_a_silent_handshake() {
    let start = Instant::now();
    let r = handshake_with_key(
        Box::new(Silent),
        "h",
        "/",
        &[],
        start + Duration::from_millis(100),
        FUZZ_KEY,
    );
    match r {
        Err(WsError::Io(e)) => assert_eq!(e.kind(), ErrorKind::TimedOut),
        r => panic!("{:?}", r.err()),
    }
    assert!(start.elapsed() < Duration::from_secs(10));
    // A deadline already passed: nothing is written.
    let (io, w) = MockIo::new(ok_head("").as_bytes(), 1, false);
    let r = handshake_with_key(Box::new(io), "h", "/", &[], Instant::now(), FUZZ_KEY);
    assert!(matches!(r, Err(WsError::Io(ref e)) if e.kind() == ErrorKind::TimedOut));
    assert!(w.lock().unwrap().is_empty());
}

#[test]
fn bad_arguments_are_refused_before_anything_is_sent() {
    let h = |name: &str, value: &str| vec![(name.to_string(), value.to_string())];
    for (host, path, headers) in [
        ("", "/", vec![]),
        ("a b", "/", vec![]),
        ("evil/x", "/", vec![]),
        ("user@host", "/", vec![]),
        ("host\r\nX: y", "/", vec![]),
        ("h", "", vec![]),
        ("h", "v1", vec![]),
        ("h", "/a b", vec![]),
        ("h", "/a#frag", vec![]),
        ("h", "/a\r\nX: y", vec![]),
        ("h", "/", h("", "x")),
        ("h", "/", h("Bad Name", "x")),
        ("h", "/", h("X", "a\r\nInjected: yes")),
        ("h", "/", h("X", "a\u{0}")),
        ("h", "/", h("X", "caf\u{e9}")),
        ("h", "/", h("Host", "other")),
        ("h", "/", h("sec-websocket-key", "x")),
        (
            "h",
            "/",
            h("Sec-WebSocket-Extensions", "permessage-deflate"),
        ),
        ("h", "/", h("CONNECTION", "close")),
    ] {
        let (io, w) = MockIo::new(ok_head("").as_bytes(), 1, false);
        let r = handshake_with_key(Box::new(io), host, path, &headers, soon(), FUZZ_KEY);
        assert!(
            matches!(r, Err(WsError::Protocol(_))),
            "{host:?} {path:?} {headers:?}"
        );
        assert!(w.lock().unwrap().is_empty());
    }
    // An IPv6 literal with a port and a query are fine.
    let (io, _) = MockIo::new(ok_head("").as_bytes(), 1, false);
    let r = handshake_with_key(
        Box::new(io),
        "[::1]:8080",
        "/v1/r/00ff?x=1",
        &[],
        soon(),
        FUZZ_KEY,
    );
    assert!(r.is_ok());
}

#[test]
fn a_stream_after_the_handshake_masks_and_answers() {
    let mut response = ok_head("").into_bytes();
    response.extend_from_slice(&[0x89, 0x02, b'h', b'i']);
    let (io, w) = MockIo::new(&response, 1 << 20, false);
    let mut s = handshake_with_key(Box::new(io), "h", "/", &[], soon(), FUZZ_KEY).unwrap();
    s.write_all(b"payload").unwrap();
    assert_eq!(s.read(&mut [0; 8]).unwrap(), 0);
    drop(s);
    let w = w.lock().unwrap().clone();
    let end = w.windows(4).position(|x| x == b"\r\n\r\n").unwrap() + 4;
    let mut b = &w[end..];
    let mut kinds = Vec::new();
    while !b.is_empty() {
        let (f, _, n) = decode_client(b).unwrap();
        kinds.push((f.opcode, f.payload));
        b = &b[n..];
    }
    assert_eq!(
        kinds,
        [
            (Opcode::Binary, b"payload".to_vec()),
            (Opcode::Pong, b"hi".to_vec()),
            (Opcode::Close, 1000u16.to_be_bytes().to_vec())
        ]
    );
}

/// Counts the bytes read through it.
struct Counting {
    inner: MockIo,
    read: Arc<Mutex<usize>>,
}

impl Read for Counting {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        *self.read.lock().unwrap() += n;
        Ok(n)
    }
}

impl Write for Counting {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.inner.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
