//! A minimal HTTP/1.1 client over loopback TCP, implementing the relay
//! client's `Exchange` for the suite's runs against a real server (no TLS:
//! the server listens on 127.0.0.1). One connection per request
//! (`Connection: close`); the body is written from a second thread so a
//! server that answers before reading an oversized body (`413`) is still
//! heard.

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::time::Duration;

use hermitty_relay_client::{Exchange, ExchangeError, HttpRequest, HttpResponse};

/// Largest answer read.
const MAX_ANSWER: usize = 4 << 20;

/// An exchange to one `host:port`.
pub struct Http {
    pub addr: String,
}

fn find(h: &[u8], needle: &[u8]) -> Option<usize> {
    h.windows(needle.len()).position(|w| w == needle)
}

fn dechunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = find(b, b"\r\n")?;
        let size_text = std::str::from_utf8(&b[..eol]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        b = &b[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(b.get(..size)?);
        b = b.get(size + 2..)?;
    }
}

fn parse(raw: &[u8]) -> Option<HttpResponse> {
    let end = find(raw, b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..end]).ok()?;
    let mut lines = head.split("\r\n");
    let status: u16 = lines.next()?.split(' ').nth(1)?.parse().ok()?;
    let mut headers = Vec::new();
    for l in lines {
        let (n, v) = l.split_once(':')?;
        headers.push((n.trim().to_owned(), v.trim().to_owned()));
    }
    let rest = &raw[end + 4..];
    let get = |name: &str| {
        headers
            .iter()
            .find(|(n, _): &&(String, String)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    let body = if get("Transfer-Encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        dechunk(rest)?
    } else if let Some(n) = get("Content-Length") {
        rest.get(..n.parse::<usize>().ok()?)?.to_vec()
    } else {
        rest.to_vec()
    };
    Some(HttpResponse {
        status,
        headers,
        body,
    })
}

impl Exchange for Http {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        let target = r.target().to_owned();
        let s = TcpStream::connect(&self.addr)
            .map_err(|e| ExchangeError::Transport(e.to_string()))?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(30)));
        let mut head = format!(
            "{} {target} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
            r.method,
            self.addr,
            r.body.len()
        );
        for (n, v) in &r.headers {
            head.push_str(&format!("{n}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let mut w = s
            .try_clone()
            .map_err(|e| ExchangeError::Transport(e.to_string()))?;
        let body = r.body;
        let writer = std::thread::spawn(move || {
            let _ = w.write_all(head.as_bytes());
            let _ = w.write_all(&body);
            let _ = w.flush();
        });
        let mut raw = Vec::new();
        let mut buf = [0u8; 64 << 10];
        let mut rd = s;
        loop {
            match rd.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if raw.len() > MAX_ANSWER {
                        return Err(ExchangeError::Transport("answer too large".into()));
                    }
                }
                // A reset after the answer (the server closed without
                // reading the rest of an oversized body): keep what came.
                Err(_) => break,
            }
        }
        let _ = writer.join();
        parse(&raw).ok_or_else(|| ExchangeError::Transport("malformed HTTP answer".into()))
    }
}
