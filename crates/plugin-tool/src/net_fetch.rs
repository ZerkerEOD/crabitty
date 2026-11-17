//! `net-fetch` (internal): one `net.fetch` exchange for the GUI's network
//! broker (ADR 0127 amendment "Plugin network fetches out of the GUI
//! process"). Reads one request in `hermitty_plugin_host::net_helper`'s
//! format from standard input, performs it with the registry's HTTPS
//! transport (platform TLS and roots, the system proxy setting, never a
//! redirect: the broker checks and follows them), connecting only to the
//! addresses the broker resolved and checked, and writes the answer to
//! standard output. Plain `http` only to loopback, as the transport allows,
//! or, when the request sets `plain_http_private` (the relay's
//! `relay.allow_http_private`, remote-sessions spec 15.4; off by default),
//! also to private and link-local addresses: that exchange is a minimal
//! HTTP/1.1 request over a direct connection (no proxy), and a public
//! address among the checked ones refuses it.

use std::io::{Read as _, Write as _};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_plugin_host::net::Url;
use hermitty_plugin_host::net_helper::{HelperErrorKind, HelperRequest, HelperResponse, MAX_BODY};
use hermitty_plugin_registry::http::{PlainHttp, ProxyMode};
use hermitty_plugin_registry::{ErrorKind, HttpOptions, HttpRequest, HttpsTransport};

/// Largest response head (status line and headers) of a plain exchange.
const MAX_HEAD: usize = 64 << 10;

fn exchange(req: &HelperRequest) -> HelperResponse {
    if req.addrs.is_empty() {
        return HelperResponse::Err(HelperErrorKind::Refused, "no checked address".into());
    }
    if req.plain_http_private
        && let Ok(url) = Url::parse(&req.url)
        && url.scheme == "http"
        && !req.addrs.iter().all(|a| a.ip().is_loopback())
    {
        return plain_private(req, &url);
    }
    let pinned = req.addrs.clone();
    let timeout = Duration::from_millis(req.timeout_ms.clamp(1, 60_000));
    let options = HttpOptions {
        connect_timeout: timeout.min(Duration::from_secs(10)),
        timeout,
        max_body: req.max_body.min(MAX_BODY as u64),
        proxy: ProxyMode::FromEnvironment,
        plain_http: PlainHttp::LoopbackOnly,
        // Only the addresses the broker checked: a second lookup that
        // answers differently cannot redirect the connection.
        address_policy: Some(Arc::new(move |a| pinned.contains(a))),
    };
    let t = HttpsTransport::new(options);
    let r = HttpRequest {
        method: req.method.clone(),
        url: req.url.clone(),
        headers: req.headers.clone(),
        body: req.body.clone(),
        timeout: Some(timeout),
        max_body: Some(req.max_body.min(MAX_BODY as u64)),
    };
    match t.send(&r) {
        Ok(resp) => HelperResponse::Ok {
            status: resp.status,
            headers: resp.headers,
            body: resp.body,
        },
        Err(e) => {
            let kind = match e.kind {
                ErrorKind::Refused | ErrorKind::InvalidUrl => HelperErrorKind::Refused,
                ErrorKind::TooLarge => HelperErrorKind::TooLarge,
                _ => HelperErrorKind::Failed,
            };
            HelperResponse::Err(kind, e.message)
        }
    }
}

/// Loopback, private (RFC 1918, IPv6 unique local) or link-local: the
/// addresses `plain_http_private` admits.
fn is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_loopback() || a.is_private() || a.is_link_local(),
        IpAddr::V6(a) => {
            if let Some(v4) = a.to_ipv4_mapped() {
                return is_lan(IpAddr::V4(v4));
            }
            let s = a.segments();
            a.is_loopback() || (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80
        }
    }
}

fn token_ok(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.!#$%&'*+^`|~".contains(&b))
}

/// The request bytes of a plain exchange (`Connection: close`).
fn plain_request(req: &HelperRequest, url: &Url) -> Result<Vec<u8>, String> {
    if !token_ok(&req.method) || url.path.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err("bad request line".into());
    }
    let host = if url.host.contains(':') {
        format!("[{}]", url.host)
    } else {
        url.host.clone()
    };
    let host = if url.port == 80 {
        host
    } else {
        format!("{host}:{}", url.port)
    };
    let path = if url.path.is_empty() { "/" } else { &url.path };
    let mut out = format!(
        "{} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n",
        req.method
    );
    for (k, v) in &req.headers {
        if !token_ok(k) || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err(format!("bad header {k:?}"));
        }
        let l = k.to_ascii_lowercase();
        if matches!(
            l.as_str(),
            "host" | "connection" | "content-length" | "transfer-encoding"
        ) {
            continue;
        }
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    if !req.body.is_empty() || !matches!(req.method.as_str(), "GET" | "HEAD") {
        out.push_str(&format!("Content-Length: {}\r\n", req.body.len()));
    }
    out.push_str("\r\n");
    let mut b = out.into_bytes();
    b.extend_from_slice(&req.body);
    Ok(b)
}

/// Parses a complete plain response (read to the end of the connection).
fn plain_response(
    raw: &[u8],
    max_body: usize,
) -> Result<HelperResponse, (HelperErrorKind, String)> {
    let failed = |m: &str| (HelperErrorKind::Failed, m.to_owned());
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| failed("no response head"))?;
    if end > MAX_HEAD {
        return Err((
            HelperErrorKind::TooLarge,
            "response head over 64 KiB".into(),
        ));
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
        .and_then(|s| (s.len() == 3).then(|| s.parse().ok()).flatten())
        .filter(|s| (100..=599).contains(s))
        .ok_or_else(|| failed("bad status"))?;
    let mut headers = Vec::new();
    for l in lines {
        let (k, v) = l.split_once(':').ok_or_else(|| failed("bad header line"))?;
        if headers.len() >= 256 {
            return Err(failed("too many headers"));
        }
        headers.push((k.trim().to_owned(), v.trim().to_owned()));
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
        let n: usize = n.parse().map_err(|_| failed("bad content length"))?;
        if n > max_body {
            return Err((
                HelperErrorKind::TooLarge,
                "response body over the limit".into(),
            ));
        }
        rest.get(..n)
            .ok_or_else(|| failed("truncated body"))?
            .to_vec()
    } else {
        if rest.len() > max_body {
            return Err((
                HelperErrorKind::TooLarge,
                "response body over the limit".into(),
            ));
        }
        rest.to_vec()
    };
    Ok(HelperResponse::Ok {
        status,
        headers,
        body,
    })
}

fn dechunk(mut b: &[u8], max_body: usize) -> Result<Vec<u8>, (HelperErrorKind, String)> {
    let failed = |m: &str| (HelperErrorKind::Failed, m.to_owned());
    let mut out = Vec::new();
    loop {
        let eol = b
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| failed("bad chunk"))?;
        let size_text = std::str::from_utf8(&b[..eol]).map_err(|_| failed("bad chunk"))?;
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        if size_text.is_empty() || size_text.len() > 8 {
            return Err(failed("bad chunk size"));
        }
        let size = usize::from_str_radix(size_text, 16).map_err(|_| failed("bad chunk size"))?;
        b = &b[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if out.len() + size > max_body {
            return Err((
                HelperErrorKind::TooLarge,
                "response body over the limit".into(),
            ));
        }
        let data = b.get(..size).ok_or_else(|| failed("truncated chunk"))?;
        out.extend_from_slice(data);
        b = b.get(size..).ok_or_else(|| failed("truncated chunk"))?;
        b = b
            .strip_prefix(b"\r\n")
            .ok_or_else(|| failed("bad chunk end"))?;
    }
}

/// Plain `http` to private and link-local addresses (spec 15.4).
fn plain_private(req: &HelperRequest, url: &Url) -> HelperResponse {
    if let Some(a) = req.addrs.iter().find(|a| !is_lan(a.ip())) {
        return HelperResponse::Err(
            HelperErrorKind::Refused,
            format!("plain http only to private addresses, not {}", a.ip()),
        );
    }
    let bytes = match plain_request(req, url) {
        Ok(b) => b,
        Err(m) => return HelperResponse::Err(HelperErrorKind::Refused, m),
    };
    let timeout = Duration::from_millis(req.timeout_ms.clamp(1, 60_000));
    let end = Instant::now() + timeout;
    let max_body = (req.max_body as usize).min(MAX_BODY);
    match send_plain(&req.addrs, &bytes, end, max_body) {
        Ok(raw) => match plain_response(&raw, max_body) {
            Ok(r) => r,
            Err((k, m)) => HelperResponse::Err(k, m),
        },
        Err(m) => HelperResponse::Err(HelperErrorKind::Failed, m),
    }
}

/// Connect, request and the whole response share one deadline (`end`):
/// every connect, write and read gets only the time that is left, so a
/// server that trickles bytes just inside each timeout cannot hold the
/// helper past it.
fn send_plain(
    addrs: &[SocketAddr],
    request: &[u8],
    end: Instant,
    max_body: usize,
) -> Result<Vec<u8>, String> {
    let left = || {
        let l = end.saturating_duration_since(Instant::now());
        if l.is_zero() {
            Err(String::from("timed out"))
        } else {
            Ok(l)
        }
    };
    let mut last = String::from("no address");
    for a in addrs {
        let mut s = match TcpStream::connect_timeout(a, left()?.min(Duration::from_secs(10))) {
            Ok(s) => s,
            Err(e) => {
                last = e.to_string();
                continue;
            }
        };
        let mut written = 0;
        while written < request.len() {
            s.set_write_timeout(Some(left()?))
                .map_err(|e| e.to_string())?;
            match s.write(&request[written..]) {
                Ok(0) => return Err("connection closed while sending".into()),
                Ok(n) => written += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(timed_out_or(e)),
            }
        }
        let cap = MAX_HEAD + max_body + 64 * 1024;
        let mut raw = Vec::new();
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            s.set_read_timeout(Some(left()?))
                .map_err(|e| e.to_string())?;
            let want = buf.len().min(cap - raw.len());
            if want == 0 {
                break;
            }
            match s.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(timed_out_or(e)),
            }
        }
        left()?;
        return Ok(raw);
    }
    Err(last)
}

/// A socket timeout reads as "timed out"; other errors as they are.
fn timed_out_or(e: std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => "timed out".into(),
        _ => e.to_string(),
    }
}

/// `net-fetch`: request on standard input, answer on standard output.
pub fn main(args: &[String]) -> ExitCode {
    if !args.is_empty() {
        eprintln!("usage: net-fetch < request");
        return ExitCode::from(2);
    }
    let mut input = Vec::new();
    let cap = (MAX_BODY + (1 << 20)) as u64;
    if std::io::stdin().take(cap).read_to_end(&mut input).is_err() {
        return ExitCode::from(1);
    }
    let answer = match HelperRequest::decode(&input) {
        Ok(req) => exchange(&req),
        Err(e) => HelperResponse::Err(HelperErrorKind::Refused, format!("bad request: {e}")),
    };
    let mut out = std::io::stdout().lock();
    if out
        .write_all(&answer.encode())
        .and_then(|()| out.flush())
        .is_err()
    {
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn req(url: &str, addrs: Vec<SocketAddr>, private: bool) -> HelperRequest {
        HelperRequest {
            method: "POST".into(),
            url: url.into(),
            addrs,
            headers: vec![("X-Test".into(), "1".into())],
            body: b"hi".to_vec(),
            timeout_ms: 5000,
            max_body: 1024,
            plain_http_private: private,
        }
    }

    #[test]
    fn lan_addresses() {
        for a in [
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.0.1",
            "127.0.0.1",
            "fd00::1",
            "fe80::1",
            "::1",
            "::ffff:192.168.1.1",
        ] {
            assert!(is_lan(a.parse().unwrap()), "{a}");
        }
        for a in [
            "93.184.216.34",
            "100.64.0.1",
            "2606:2800:220:1::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_lan(a.parse().unwrap()), "{a}");
        }
    }

    #[test]
    fn plain_http_to_a_public_address_is_refused_even_with_the_flag() {
        let r = exchange(&req(
            "http://relay.example/x",
            vec!["93.184.216.34:80".parse().unwrap()],
            true,
        ));
        assert!(
            matches!(r, HelperResponse::Err(HelperErrorKind::Refused, _)),
            "{r:?}"
        );
    }

    #[test]
    fn plain_http_exchange_over_a_local_listener() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = vec![0u8; 4096];
            let n = s.read(&mut buf).unwrap();
            let text = String::from_utf8_lossy(&buf[..n]).into_owned();
            s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-A: b\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n")
                .unwrap();
            text
        });
        let url = Url::parse(&format!("http://lan.example:{}/p?q=1", addr.port())).unwrap();
        // The loopback listener stands in for a LAN address (is_lan covers
        // both); the request is built and parsed by the same code.
        let r = plain_private(&req(&url.to_url_string(), vec![addr], true), &url);
        let sent = server.join().unwrap();
        assert!(sent.starts_with("POST /p?q=1 HTTP/1.1\r\n"), "{sent}");
        assert!(sent.contains(&format!("Host: lan.example:{}\r\n", addr.port())));
        assert!(sent.contains("Content-Length: 2\r\n"));
        assert!(sent.ends_with("\r\n\r\nhi"));
        match r {
            HelperResponse::Ok {
                status,
                headers,
                body,
            } => {
                assert_eq!(status, 200);
                assert_eq!(body, b"abcde");
                assert!(headers.iter().any(|(k, v)| k == "X-A" && v == "b"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_trickling_server_cannot_hold_the_exchange_past_its_deadline() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = s.read(&mut buf);
            // One byte every 50 ms, each well inside any per-read timeout,
            // for up to 10 s; stops when the client hangs up.
            let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n";
            let started = Instant::now();
            for i in 0.. {
                let b = resp.get(i).copied().unwrap_or(b'x');
                if s.write_all(&[b]).is_err() || started.elapsed() > Duration::from_secs(10) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let url = Url::parse(&format!("http://lan.example:{}/slow", addr.port())).unwrap();
        let mut r = req(&url.to_url_string(), vec![addr], true);
        r.timeout_ms = 600;
        r.max_body = 1 << 20;
        let started = Instant::now();
        let answer = plain_private(&r, &url);
        let took = started.elapsed();
        assert!(
            matches!(&answer, HelperResponse::Err(HelperErrorKind::Failed, m) if m == "timed out"),
            "{answer:?}"
        );
        assert!(
            took < Duration::from_millis(600 + 400),
            "the exchange took {took:?} against a 600 ms deadline"
        );
        server.join().unwrap();
    }

    #[test]
    fn hostile_responses_are_refused_not_trusted() {
        assert!(plain_response(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabc", 100).is_err());
        assert!(plain_response(b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n", 100).is_err());
        assert!(plain_response(b"SSH-2.0\r\n\r\n", 100).is_err());
        assert!(plain_response(b"HTTP/1.1 2000 OK\r\n\r\n", 100).is_err());
        assert!(
            plain_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nfffffffff\r\n",
                100
            )
            .is_err()
        );
        assert!(
            plain_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n80\r\nab",
                1000
            )
            .is_err()
        );
        assert!(plain_response(b"HTTP/1.1 200 OK\r\nno colon\r\n\r\n", 100).is_err());
        let ok = plain_response(b"HTTP/1.1 204 No Content\r\n\r\n", 100).unwrap();
        assert!(matches!(ok, HelperResponse::Ok { status: 204, .. }));
        // Header injection in a request is refused.
        let mut r = req("http://a/", vec![], true);
        r.headers = vec![("X".into(), "a\r\nEvil: 1".into())];
        assert!(plain_request(&r, &Url::parse("http://a/").unwrap()).is_err());
        r.headers.clear();
        r.method = "GET /x".into();
        assert!(plain_request(&r, &Url::parse("http://a/").unwrap()).is_err());
    }
}
