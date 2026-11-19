//! The client handshake (RFC 6455 4.1, 4.2.2): the request, the response
//! head (capped at [`MAX_RESPONSE_HEAD`], no redirects), the
//! `Sec-WebSocket-Accept` check.
//!
//! The response is parsed strictly: status line `HTTP/1.1 <3 digits>`,
//! every line ended by CRLF (a bare CR or LF fails), no folded header
//! lines. A status other than 101 answers [`WsError::Status`] (a redirect
//! is never followed; the rest of the head is not looked at). With 101:
//! header names of token characters, no control character in a value but
//! HTAB, every `Upgrade` header is
//! `websocket`, some `Connection` header lists `Upgrade`, exactly one
//! `Sec-WebSocket-Accept` equals the value for our key, and no non-empty
//! `Sec-WebSocket-Extensions` or `Sec-WebSocket-Protocol` is present (we
//! offer neither).

use std::io::{self, ErrorKind};
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::{MAX_RESPONSE_HEAD, ReadWrite, WsError, WsStream};

/// RFC 6455 1.3: appended to the key before hashing.
const ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// The most bytes one read of the response head asks for.
const HEAD_CHUNK: usize = 4 << 10;

/// Request headers the handshake writes itself; a caller's header with one
/// of these names is refused.
const OWN_HEADERS: [&str; 6] = [
    "host",
    "upgrade",
    "connection",
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-extensions",
];

pub(crate) fn client(
    io: Box<dyn ReadWrite>,
    host: &str,
    path: &str,
    headers: &[(String, String)],
    deadline: Instant,
) -> Result<WsStream, WsError> {
    let key = crabitty_crypto::random::<16>()
        .map_err(|_| WsError::Io(io::Error::other("no random source for the WebSocket key")))?;
    client_with_key(io, host, path, headers, deadline, key)
}

/// [`client`] with a given key (the fuzz target and tests fix it so a
/// response can carry the matching accept value).
pub(crate) fn client_with_key(
    mut io: Box<dyn ReadWrite>,
    host: &str,
    path: &str,
    headers: &[(String, String)],
    deadline: Instant,
    key: [u8; 16],
) -> Result<WsStream, WsError> {
    let key = STANDARD.encode(key);
    let req = request(host, path, headers, &key)?;
    if Instant::now() >= deadline {
        return Err(timeout());
    }
    io.write_all(&req)?;
    io.flush()?;
    let (head, rest) = read_head(&mut *io, deadline)?;
    check_response(&head, &accept_for(&key))?;
    Ok(WsStream::new(io, rest))
}

/// `Sec-WebSocket-Accept` for a `Sec-WebSocket-Key` (RFC 6455 4.2.2 item
/// 5.4): base64 of SHA-1 of the key followed by the GUID.
pub(crate) fn accept_for(key_b64: &str) -> String {
    let mut m = Vec::with_capacity(key_b64.len() + ACCEPT_GUID.len());
    m.extend_from_slice(key_b64.as_bytes());
    m.extend_from_slice(ACCEPT_GUID.as_bytes());
    STANDARD.encode(crabitty_crypto::sha1_legacy(&m))
}

fn timeout() -> WsError {
    WsError::Io(io::Error::new(
        ErrorKind::TimedOut,
        "WebSocket handshake deadline passed",
    ))
}

/// RFC 7230 3.2.6 `tchar`.
fn is_tchar(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c)
}

fn request(
    host: &str,
    path: &str,
    headers: &[(String, String)],
    key: &str,
) -> Result<Vec<u8>, WsError> {
    // `host` is `host[:port]` as it goes into `Host` (an IPv6 literal in
    // brackets): visible ASCII without the URL delimiters.
    if host.is_empty()
        || !host
            .bytes()
            .all(|c| c.is_ascii_graphic() && !b"/?#@\\".contains(&c))
    {
        return Err(WsError::Protocol("invalid host"));
    }
    if !path.starts_with('/') || !path.bytes().all(|c| c.is_ascii_graphic() && c != b'#') {
        return Err(WsError::Protocol("invalid path"));
    }
    let mut out = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
    );
    for (name, value) in headers {
        if name.is_empty() || !name.bytes().all(is_tchar) {
            return Err(WsError::Protocol("invalid header name"));
        }
        if OWN_HEADERS.iter().any(|h| name.eq_ignore_ascii_case(h)) {
            return Err(WsError::Protocol("header set by the handshake itself"));
        }
        if !value
            .bytes()
            .all(|c| c == b'\t' || (b' '..=b'~').contains(&c))
        {
            return Err(WsError::Protocol("invalid header value"));
        }
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    Ok(out.into_bytes())
}

/// Reads up to and including the blank line ending the response head
/// (at most [`MAX_RESPONSE_HEAD`] bytes with it). Returns the head without
/// its final CRLF CRLF and the bytes read after it (the first frames).
fn read_head(io: &mut dyn ReadWrite, deadline: Instant) -> Result<(Vec<u8>, Vec<u8>), WsError> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut searched = 0;
    loop {
        // The terminator may straddle two reads: resume 3 bytes back.
        if let Some(i) = buf[searched..].windows(4).position(|w| w == b"\r\n\r\n") {
            let end = searched + i;
            if end + 4 > MAX_RESPONSE_HEAD {
                return Err(WsError::TooLarge);
            }
            let rest = buf.split_off(end + 4);
            buf.truncate(end);
            return Ok((buf, rest));
        }
        if buf.len() >= MAX_RESPONSE_HEAD {
            return Err(WsError::TooLarge);
        }
        searched = buf.len().saturating_sub(3);
        if Instant::now() >= deadline {
            return Err(timeout());
        }
        let have = buf.len();
        buf.resize(have + HEAD_CHUNK, 0);
        match io.read(&mut buf[have..]) {
            Ok(0) => {
                return Err(WsError::Io(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "stream ended inside the WebSocket handshake response",
                )));
            }
            Ok(n) => buf.truncate(have + n),
            // A read timeout set on the stream: try again until the deadline.
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                ) =>
            {
                buf.truncate(have);
            }
            Err(e) => return Err(WsError::Io(e)),
        }
    }
}

fn trim_ows(mut v: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', r @ ..] = v {
        v = r;
    }
    while let [r @ .., b' ' | b'\t'] = v {
        v = r;
    }
    v
}

/// The CRLF-separated lines of `head`; a line still holding a CR or LF
/// had a bare one and is an error.
fn crlf_lines(head: &[u8]) -> impl Iterator<Item = Result<&[u8], WsError>> {
    let mut rest = Some(head);
    std::iter::from_fn(move || {
        let r = rest?;
        let line = match r.windows(2).position(|w| w == b"\r\n") {
            Some(i) => {
                rest = Some(&r[i + 2..]);
                &r[..i]
            }
            None => {
                rest = None;
                r
            }
        };
        Some(if line.iter().any(|&c| c == b'\r' || c == b'\n') {
            Err(WsError::Protocol("bare CR or LF in the response head"))
        } else {
            Ok(line)
        })
    })
}

/// Checks a response head (without its final CRLF CRLF) for our key's
/// `expected` accept value.
fn check_response(head: &[u8], expected: &str) -> Result<(), WsError> {
    let mut lines = crlf_lines(head);
    let status = lines.next().unwrap_or(Ok(&[]))?;
    let code = match status {
        [b'H', b'T', b'T', b'P', b'/', b'1', b'.', b'1', b' ', d @ ..] if d.len() >= 3 => {
            let (digits, reason) = d.split_at(3);
            if !digits.iter().all(u8::is_ascii_digit)
                || !matches!(reason.first(), None | Some(b' '))
                || reason.iter().any(|&c| c != b'\t' && c.is_ascii_control())
            {
                return Err(WsError::Protocol("malformed status line"));
            }
            digits
                .iter()
                .fold(0u16, |n, d| n * 10 + u16::from(d - b'0'))
        }
        _ => return Err(WsError::Protocol("malformed status line")),
    };
    if code != 101 {
        // No redirect is followed: the caller sees the status, and the
        // rest of a refusal's head is not looked at.
        return Err(WsError::Status(code));
    }
    let mut upgrade = false;
    let mut connection = false;
    let mut accept_seen = false;
    let mut accept_ok = false;
    for line in lines {
        let line = line?;
        if matches!(line.first(), Some(b' ' | b'\t')) {
            return Err(WsError::Protocol("folded header line"));
        }
        let colon = line
            .iter()
            .position(|&c| c == b':')
            .ok_or(WsError::Protocol("header line without a colon"))?;
        let (name, value) = (&line[..colon], trim_ows(&line[colon + 1..]));
        if name.is_empty() || !name.iter().copied().all(is_tchar) {
            return Err(WsError::Protocol("invalid header name"));
        }
        if value.iter().any(|&c| c != b'\t' && c.is_ascii_control()) {
            return Err(WsError::Protocol("control character in a header value"));
        }
        let is = |n: &str| name.eq_ignore_ascii_case(n.as_bytes());
        if is("upgrade") {
            if !value.eq_ignore_ascii_case(b"websocket") {
                return Err(WsError::Protocol("Upgrade is not websocket"));
            }
            upgrade = true;
        } else if is("connection") {
            connection |= value
                .split(|&c| c == b',')
                .any(|t| trim_ows(t).eq_ignore_ascii_case(b"upgrade"));
        } else if is("sec-websocket-accept") {
            if accept_seen {
                return Err(WsError::Protocol("Sec-WebSocket-Accept repeated"));
            }
            accept_seen = true;
            accept_ok = value == expected.as_bytes();
        } else if (is("sec-websocket-extensions") || is("sec-websocket-protocol"))
            && !value.is_empty()
        {
            // 4.1 items 5 and 6: we asked for neither.
            return Err(WsError::Protocol(
                "server chose an extension or subprotocol",
            ));
        }
    }
    if !upgrade {
        return Err(WsError::Protocol("no Upgrade: websocket"));
    }
    if !connection {
        return Err(WsError::Protocol("no Connection: Upgrade"));
    }
    if !accept_ok {
        return Err(WsError::Protocol("Sec-WebSocket-Accept missing or wrong"));
    }
    Ok(())
}
