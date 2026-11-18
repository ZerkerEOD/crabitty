//! HTTP/1.1 for one exchange (spec 7.6): the request bytes
//! (`Connection: close`, no cookies, no proxy headers) and an incremental
//! parser of the answer from a server that is not trusted with anything
//! beyond its status, headers and a bounded body.

use hermitty_crypto::zeroize::Zeroizing;
use hermitty_relay_client::{HttpResponse, RelayUrl};

/// Largest response head (status line and headers).
pub(crate) const MAX_HEAD: usize = 64 << 10;
/// Most header lines a response may carry.
pub(crate) const MAX_HEADERS: usize = 256;
/// Most interim (1xx) heads skipped before the final one.
const MAX_INTERIM: usize = 4;

/// An HTTP token (RFC 9110 5.6.2).
pub(crate) fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.!#$%&'*+^`|~".contains(&b))
}

/// Request headers the exchange writes itself or never sends.
fn dropped(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "connection"
            | "content-length"
            | "transfer-encoding"
            | "cookie"
            | "proxy-authorization"
            | "proxy-connection"
            | "upgrade"
            | "te"
            | "trailer"
            | "keep-alive"
            | "expect"
    )
}

/// The request bytes. Header values are copied into the returned buffer
/// only (the caller wipes its own); refused when the method is not a
/// token or a header could split the head.
pub(crate) fn request(
    method: &str,
    origin: &RelayUrl,
    target: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<Zeroizing<Vec<u8>>, String> {
    if !is_token(method) {
        return Err("the request method is not a token".into());
    }
    let default = if origin.is_https() { 443 } else { 80 };
    let host = if origin.port() == default {
        origin.host().to_owned()
    } else {
        format!("{}:{}", origin.host(), origin.port())
    };
    let mut out = Zeroizing::new(Vec::with_capacity(512 + body.len()));
    out.extend_from_slice(method.as_bytes());
    out.push(b' ');
    out.extend_from_slice(target.as_bytes());
    out.extend_from_slice(b" HTTP/1.1\r\nHost: ");
    out.extend_from_slice(host.as_bytes());
    out.extend_from_slice(b"\r\nConnection: close\r\n");
    for (k, v) in headers {
        // The error names no header value (a token travels in one).
        if !is_token(k) || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err("a request header is malformed".into());
        }
        if dropped(k) {
            continue;
        }
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(v.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if !body.is_empty() || !matches!(method, "GET" | "HEAD") {
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    Ok(out)
}

/// Why an answer was refused.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The head or the body is over its limit.
    TooLarge,
    /// Not a well-formed answer.
    Failed(&'static str),
}

/// The state of a partly read answer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Parsed {
    /// More bytes are needed.
    Need,
    /// The whole answer.
    Done(HttpResponse),
}

/// Parses `raw`, the bytes read so far. `head_only`: the request was
/// `HEAD` (no body follows). `eof`: the server ended the stream cleanly,
/// so a body without a length ends here.
pub(crate) fn parse(
    raw: &[u8],
    max_body: usize,
    head_only: bool,
    eof: bool,
) -> Result<Parsed, Refused> {
    let mut raw = raw;
    for _ in 0..=MAX_INTERIM {
        let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            if raw.len() > MAX_HEAD {
                return Err(Refused::TooLarge);
            }
            return if eof {
                Err(Refused::Failed("no answer head"))
            } else {
                Ok(Parsed::Need)
            };
        };
        if end > MAX_HEAD {
            return Err(Refused::TooLarge);
        }
        let (status, headers) = head(&raw[..end])?;
        let rest = &raw[end + 4..];
        if status == 101 {
            return Err(Refused::Failed("the service switched protocols"));
        }
        if status < 200 {
            raw = rest;
            continue;
        }
        return body(status, headers, rest, max_body, head_only, eof);
    }
    Err(Refused::Failed("too many interim answers"))
}

fn head(head: &[u8]) -> Result<(u16, Vec<(String, String)>), Refused> {
    let head = std::str::from_utf8(head).map_err(|_| Refused::Failed("answer head not UTF-8"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(Refused::Failed("not an HTTP/1 answer"));
    }
    let status: u16 = parts
        .next()
        .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse().ok())
        .filter(|s| (100..=599).contains(s))
        .ok_or(Refused::Failed("bad status"))?;
    let mut headers = Vec::new();
    for l in lines {
        let (k, v) = l
            .split_once(':')
            .ok_or(Refused::Failed("bad header line"))?;
        if headers.len() >= MAX_HEADERS {
            return Err(Refused::Failed("too many headers"));
        }
        let (k, v) = (k.trim_end(), v.trim());
        // A bare CR or LF, a NUL or another control character inside a
        // line is refused, not handed on; so is a name with spaces.
        if !is_token(k) || v.chars().any(|c| c.is_control() && c != '\t') {
            return Err(Refused::Failed("bad header line"));
        }
        headers.push((k.to_owned(), v.to_owned()));
    }
    Ok((status, headers))
}

fn body(
    status: u16,
    headers: Vec<(String, String)>,
    rest: &[u8],
    max_body: usize,
    head_only: bool,
    eof: bool,
) -> Result<Parsed, Refused> {
    let done = |body: Vec<u8>| {
        Ok(Parsed::Done(HttpResponse {
            status,
            headers: headers.clone(),
            body,
        }))
    };
    if head_only || status == 204 || status == 304 {
        return done(Vec::new());
    }
    let named = |name: &str| -> Vec<&str> {
        headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    };
    let te = named("transfer-encoding");
    let cl = named("content-length");
    if !te.is_empty() {
        // Both framings at once is the classic smuggling shape: refused.
        if !cl.is_empty() {
            return Err(Refused::Failed("both a length and a transfer coding"));
        }
        if te.len() != 1 || !te[0].eq_ignore_ascii_case("chunked") {
            return Err(Refused::Failed("unsupported transfer coding"));
        }
        return match dechunk(rest, max_body)? {
            Some(b) => done(b),
            None if eof => Err(Refused::Failed("truncated chunked body")),
            None => Ok(Parsed::Need),
        };
    }
    if let Some(first) = cl.first() {
        if cl.iter().any(|v| v != first) {
            return Err(Refused::Failed("conflicting content lengths"));
        }
        if first.is_empty() || first.len() > 20 || !first.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Refused::Failed("bad content length"));
        }
        let n: usize = first.parse().map_err(|_| Refused::TooLarge)?;
        if n > max_body {
            return Err(Refused::TooLarge);
        }
        return match rest.get(..n) {
            Some(b) => done(b.to_vec()),
            None if eof => Err(Refused::Failed("truncated body")),
            None => Ok(Parsed::Need),
        };
    }
    if rest.len() > max_body {
        return Err(Refused::TooLarge);
    }
    if eof {
        done(rest.to_vec())
    } else {
        Ok(Parsed::Need)
    }
}

/// Decodes a chunked body (RFC 9112 7.1); `None` while incomplete.
/// Trailers after the last chunk are ignored (the connection closes).
pub(crate) fn dechunk(mut b: &[u8], max_body: usize) -> Result<Option<Vec<u8>>, Refused> {
    let mut out = Vec::new();
    loop {
        let Some(eol) = b.windows(2).position(|w| w == b"\r\n") else {
            if b.len() > 1024 {
                return Err(Refused::Failed("bad chunk"));
            }
            return Ok(None);
        };
        let line = std::str::from_utf8(&b[..eol]).map_err(|_| Refused::Failed("bad chunk"))?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        if size_text.is_empty()
            || size_text.len() > 8
            || !size_text.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err(Refused::Failed("bad chunk size"));
        }
        let size =
            usize::from_str_radix(size_text, 16).map_err(|_| Refused::Failed("bad chunk size"))?;
        b = &b[eol + 2..];
        if size == 0 {
            return Ok(Some(out));
        }
        if size > max_body.saturating_sub(out.len()) {
            return Err(Refused::TooLarge);
        }
        let Some(data) = b.get(..size) else {
            return Ok(None);
        };
        out.extend_from_slice(data);
        b = &b[size..];
        if b.len() < 2 {
            return Ok(None);
        }
        b = b
            .strip_prefix(b"\r\n")
            .ok_or(Refused::Failed("bad chunk end"))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done(raw: &[u8], max: usize) -> Result<HttpResponse, Refused> {
        match parse(raw, max, false, true)? {
            Parsed::Done(r) => Ok(r),
            Parsed::Need => Err(Refused::Failed("need")),
        }
    }

    #[test]
    fn request_bytes() {
        let o = RelayUrl::parse("https://relay.example:8443").unwrap();
        let h = vec![
            ("Authorization".to_owned(), "Bearer TESTKEY-x".to_owned()),
            ("Cookie".to_owned(), "a=b".to_owned()),
            ("Host".to_owned(), "evil".to_owned()),
            ("Content-Length".to_owned(), "99".to_owned()),
        ];
        let r = request("POST", &o, "/v1/a?b=c", &h, b"{}").unwrap();
        assert_eq!(
            std::str::from_utf8(&r).unwrap(),
            "POST /v1/a?b=c HTTP/1.1\r\nHost: relay.example:8443\r\nConnection: close\r\n\
             Authorization: Bearer TESTKEY-x\r\nContent-Length: 2\r\n\r\n{}"
        );
        let o = RelayUrl::parse("https://[::1]").unwrap();
        let r = request("GET", &o, "/", &[], b"").unwrap();
        assert_eq!(
            std::str::from_utf8(&r).unwrap(),
            "GET / HTTP/1.1\r\nHost: [::1]\r\nConnection: close\r\n\r\n"
        );
    }

    #[test]
    fn request_injection_is_refused_without_quoting_values() {
        let o = RelayUrl::parse("https://relay.example").unwrap();
        let bad = vec![("X".to_owned(), "TESTKEY-secret\r\nEvil: 1".to_owned())];
        let e = request("GET", &o, "/", &bad, b"").unwrap_err();
        assert!(!e.contains("TESTKEY"), "{e}");
        let bad = vec![("Bad Name".to_owned(), "1".to_owned())];
        assert!(request("GET", &o, "/", &bad, b"").is_err());
        assert!(request("GET /x", &o, "/", &[], b"").is_err());
    }

    #[test]
    fn complete_answers() {
        let r = done(
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nX-A: b\r\n\r\nabc",
            10,
        )
        .unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, &b"abc"[..]));
        assert_eq!(
            r.headers,
            vec![
                ("Content-Length".to_owned(), "3".to_owned()),
                ("X-A".to_owned(), "b".to_owned())
            ]
        );
        let r = done(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n",
            10,
        )
        .unwrap();
        assert_eq!(r.body, b"abcde");
        let r = done(
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n",
            10,
        )
        .unwrap();
        assert_eq!(r.status, 204);
        let r = done(b"HTTP/1.0 200 OK\r\n\r\nto the end", 10).unwrap();
        assert_eq!(r.body, b"to the end");
        assert_eq!(
            parse(
                b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n",
                10,
                true,
                false
            ),
            Ok(Parsed::Done(HttpResponse {
                status: 200,
                headers: vec![("Content-Length".to_owned(), "3".to_owned())],
                body: Vec::new()
            }))
        );
    }

    #[test]
    fn partial_answers_need_more() {
        for raw in [
            &b"HTTP/1.1 200 OK\r\nContent-Le"[..],
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nab",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nab",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n",
            b"HTTP/1.1 200 OK\r\n\r\nno length",
        ] {
            assert_eq!(parse(raw, 100, false, false), Ok(Parsed::Need), "{raw:?}");
            assert!(parse(raw, 100, false, true).is_err() || raw.ends_with(b"no length"));
        }
    }

    #[test]
    fn hostile_answers_are_refused() {
        let too_large = [
            &b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n"[..],
            b"HTTP/1.1 200 OK\r\nContent-Length: 99999999999999999999\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n200\r\n",
            b"HTTP/1.1 200 OK\r\n\r\n0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ];
        for raw in too_large {
            assert_eq!(
                parse(raw, 100, false, true),
                Err(Refused::TooLarge),
                "{raw:?}"
            );
        }
        let failed = [
            &b"SSH-2.0\r\n\r\n"[..],
            b"HTTP/2 200 OK\r\n\r\n",
            b"HTTP/1.1 2000 OK\r\n\r\n",
            b"HTTP/1.1 099 Low\r\n\r\n",
            b"HTTP/1.1 101 Switching\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nno colon\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nX: a\rEvil: 1\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nBad Name: 1\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: +1\r\n\r\na",
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab",
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n+1\r\na\r\n0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nfffffffff\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nab\r\n",
            b"HTTP/1.1 100 A\r\n\r\nHTTP/1.1 100 A\r\n\r\nHTTP/1.1 100 A\r\n\r\nHTTP/1.1 100 A\r\n\r\nHTTP/1.1 100 A\r\n\r\nHTTP/1.1 200 OK\r\n\r\n",
        ];
        for raw in failed {
            assert!(
                matches!(parse(raw, 100, false, true), Err(Refused::Failed(_))),
                "{:?}",
                String::from_utf8_lossy(raw)
            );
        }
        let mut big = b"HTTP/1.1 200 OK\r\n".to_vec();
        big.extend(std::iter::repeat_n(b'a', MAX_HEAD + 1));
        assert_eq!(parse(&big, 100, false, false), Err(Refused::TooLarge));
    }
}
