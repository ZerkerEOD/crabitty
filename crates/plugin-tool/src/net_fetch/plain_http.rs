//! The response parser of `net-fetch`'s plain-HTTP-to-private path
//! (remote-sessions spec 15.4): a complete HTTP/1.1 response, read to the
//! end of the connection, from a server the user only allowed by address.
//! Standard library only, so the cargo-fuzz project (`fuzz/`, target
//! `plain_response`) includes this file as it is, and the stable replay
//! (`tests/plain_http_fuzz_replay.rs`) runs the same body.

/// Largest response head (status line and headers).
pub const MAX_HEAD: usize = 64 << 10;

/// Most header lines a response may carry.
pub const MAX_HEADERS: usize = 256;

/// A parsed response.
#[derive(Debug, PartialEq, Eq)]
pub struct Response {
    /// Status code, 100 to 599.
    pub status: u16,
    /// Header lines as sent (name and value trimmed).
    pub headers: Vec<(String, String)>,
    /// The body, de-chunked.
    pub body: Vec<u8>,
}

/// Why a response was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum ParseError {
    /// The head or the body is over its limit.
    TooLarge(String),
    /// Not a well-formed response.
    Failed(String),
}

fn failed(m: &str) -> ParseError {
    ParseError::Failed(m.to_owned())
}

fn too_large(m: &str) -> ParseError {
    ParseError::TooLarge(m.to_owned())
}

/// An HTTP token (RFC 9110 5.6.2).
fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.!#$%&'*+^`|~".contains(&b))
}

/// Parses a complete response; the body is at most `max_body` bytes.
pub fn parse_response(raw: &[u8], max_body: usize) -> Result<Response, ParseError> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| failed("no response head"))?;
    if end > MAX_HEAD {
        return Err(too_large("response head over 64 KiB"));
    }
    let head = std::str::from_utf8(&raw[..end]).map_err(|_| failed("response head not UTF-8"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(failed("not an HTTP/1 response"));
    }
    let status: u16 = parts
        .next()
        .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse().ok())
        .filter(|s| (100..=599).contains(s))
        .ok_or_else(|| failed("bad status"))?;
    let mut headers = Vec::new();
    for l in lines {
        let (k, v) = l.split_once(':').ok_or_else(|| failed("bad header line"))?;
        if headers.len() >= MAX_HEADERS {
            return Err(failed("too many headers"));
        }
        let (k, v) = (k.trim(), v.trim());
        // A bare CR or LF, a NUL or another control character inside a
        // line is refused, not handed on (no header smuggling through the
        // broker).
        if !is_token(k) || v.chars().any(|c| c.is_control() && c != '\t') {
            return Err(failed("bad header line"));
        }
        headers.push((k.to_owned(), v.to_owned()));
    }
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    let rest = &raw[end + 4..];
    let body = if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        dechunk(rest, max_body)?
    } else if let Some(n) = header("content-length") {
        if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
            return Err(failed("bad content length"));
        }
        let n: usize = n
            .parse()
            .map_err(|_| too_large("response body over the limit"))?;
        if n > max_body {
            return Err(too_large("response body over the limit"));
        }
        rest.get(..n)
            .ok_or_else(|| failed("truncated body"))?
            .to_vec()
    } else {
        if rest.len() > max_body {
            return Err(too_large("response body over the limit"));
        }
        rest.to_vec()
    };
    Ok(Response {
        status,
        headers,
        body,
    })
}

/// Decodes a chunked body (RFC 9112 7.1); trailers after the last chunk
/// are ignored.
pub fn dechunk(mut b: &[u8], max_body: usize) -> Result<Vec<u8>, ParseError> {
    let mut out = Vec::new();
    loop {
        let eol = b
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| failed("bad chunk"))?;
        let size_text = std::str::from_utf8(&b[..eol]).map_err(|_| failed("bad chunk"))?;
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        if size_text.is_empty()
            || size_text.len() > 8
            || !size_text.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err(failed("bad chunk size"));
        }
        let size = usize::from_str_radix(size_text, 16).map_err(|_| failed("bad chunk size"))?;
        b = &b[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if size > max_body.saturating_sub(out.len()) {
            return Err(too_large("response body over the limit"));
        }
        let data = b.get(..size).ok_or_else(|| failed("truncated chunk"))?;
        out.extend_from_slice(data);
        b = &b[size..];
        b = b
            .strip_prefix(b"\r\n")
            .ok_or_else(|| failed("bad chunk end"))?;
    }
}

/// The fuzz body (target `plain_response`): the first two bytes are the
/// body limit, the rest the response. Parsing never panics and is
/// deterministic; an accepted response has a status from 100 to 599, at
/// most `MAX_HEADERS` headers whose names are tokens and whose values
/// carry no control character but tab, and a body within the limit; a
/// head over `MAX_HEAD` is never accepted.
#[allow(dead_code)]
pub fn fuzz_check(data: &[u8]) {
    let Some((limit, raw)) = data.split_first_chunk::<2>() else {
        return;
    };
    let max_body = usize::from(u16::from_le_bytes(*limit));
    let first = parse_response(raw, max_body);
    assert_eq!(first, parse_response(raw, max_body), "not deterministic");
    let Ok(r) = first else { return };
    assert!((100..=599).contains(&r.status), "status {}", r.status);
    assert!(r.body.len() <= max_body, "body over the limit");
    assert!(r.headers.len() <= MAX_HEADERS, "too many headers");
    for (k, v) in &r.headers {
        assert!(is_token(k), "header name {k:?}");
        assert!(
            !v.chars().any(|c| c.is_control() && c != '\t'),
            "header value {v:?}"
        );
    }
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n");
    assert!(end.is_some_and(|e| e <= MAX_HEAD), "head over the limit");
}
