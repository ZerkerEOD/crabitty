//! `net.fetch` out of the GUI process (ADR 0127 amendment of 2026-11-16):
//! the broker's checks in the host, one exchange per `hermitty-plugin
//! net-fetch` child, against a plain HTTP server this test starts on
//! 127.0.0.1 (an ephemeral port; plain HTTP is allowed to loopback only).
//! No other host is contacted.

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::Duration;

use hermitty_plugin_host::net::{
    FetchRequest, InFlight, NetError, NetRequest, NetTransport, SystemResolver, Url, fetch,
};
use hermitty_plugin_host::net_helper::ToolNetTransport;

fn tool() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.parent().and_then(Path::parent).unwrap().join(format!(
        "{}{}",
        hermitty_brand::PLUGIN_TOOL_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ))
}

/// Serves `n` connections: `/redirect` answers 302 to `/hello`, anything
/// else 200 "hello <path>".
fn server(n: usize) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for _ in 0..n {
            let Ok((mut s, _)) = l.accept() else { return };
            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = [0u8; 4096];
            let mut req = Vec::new();
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(k) => req.extend_from_slice(&buf[..k]),
                }
            }
            let line = String::from_utf8_lossy(&req);
            let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let resp = if path == "/redirect" {
                "HTTP/1.1 302 Found\r\nLocation: /hello\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            } else {
                let body = format!("hello {path}");
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            let _ = s.write_all(resp.as_bytes());
        }
    });
    addr
}

#[test]
fn one_exchange_through_the_helper_pinned_to_the_checked_address() {
    let addr = server(1);
    let t = ToolNetTransport { tool: tool() };
    let req = NetRequest {
        method: "GET".into(),
        url: Url::parse(&format!("http://127.0.0.1:{}/x", addr.port())).unwrap(),
        addrs: vec![addr],
        headers: vec![("accept".into(), "text/plain".into())],
        body: Vec::new(),
        timeout: Duration::from_secs(10),
    };
    let r = t.send(&req, 1024).expect("exchange");
    assert_eq!(r.status, 200);
    assert_eq!(r.body, b"hello /x");

    // An address the broker did not check is never connected to.
    let other: SocketAddr = format!("127.0.0.2:{}", addr.port()).parse().unwrap();
    let mut req2 = req.clone();
    req2.addrs = vec![other];
    assert!(t.send(&req2, 1024).is_err());
    // Nothing checked: refused before connecting.
    req2.addrs.clear();
    assert!(matches!(t.send(&req2, 1024), Err(NetError::Denied(_))));
}

#[test]
fn the_broker_follows_and_rechecks_redirects_with_the_helper() {
    let addr = server(2);
    let t = ToolNetTransport { tool: tool() };
    // The pattern names the loopback host literally, as the spec requires
    // for private addresses.
    let patterns = vec![format!("http://127.0.0.1:{}/*", addr.port())];
    let mut uses = Vec::new();
    let r = fetch(
        &patterns,
        FetchRequest {
            method: "GET".into(),
            url: format!("http://127.0.0.1:{}/redirect", addr.port()),
            timeout_ms: Some(10_000),
            ..FetchRequest::default()
        },
        &t,
        &SystemResolver,
        &InFlight::default(),
        &mut |u: &Url| uses.push(u.to_url_string()),
    )
    .expect("fetch");
    assert_eq!(r.status, 200);
    assert_eq!(r.body, b"hello /hello");
    assert_eq!(uses.len(), 2, "both hops checked and logged: {uses:?}");
    // Outside the pattern: denied in the host, no child started.
    let denied = fetch(
        &patterns,
        FetchRequest {
            method: "GET".into(),
            url: "http://127.0.0.1:1/elsewhere".into(),
            ..FetchRequest::default()
        },
        &t,
        &SystemResolver,
        &InFlight::default(),
        &mut |_| {},
    );
    assert!(matches!(denied, Err(NetError::Denied(_))));
}
