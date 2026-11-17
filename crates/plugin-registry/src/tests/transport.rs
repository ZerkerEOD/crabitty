//! The transport against hostile servers.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::http::{HttpOptions, HttpRequest, HttpsTransport, PlainHttp, is_public};
use crate::test_support::{LeafKey, Reply, Server, TestPki, not_found, ok, redirect};
use crate::transport::{ErrorKind, Fetched, Transport, Validators};

fn pki() -> TestPki {
    TestPki::new(&["localhost"], true)
}

fn client(p: &TestPki) -> HttpsTransport {
    HttpsTransport::with_test_roots(HttpOptions::default(), std::slice::from_ref(&p.ca_der))
}

fn client_with(p: &TestPki, o: HttpOptions) -> HttpsTransport {
    HttpsTransport::with_test_roots(o, std::slice::from_ref(&p.ca_der))
}

#[test]
fn trusted_test_root_works() {
    let p = pki();
    let s = Server::start(Some(&p), |_| ok("hello"));
    let r = client(&p).send(&HttpRequest::get(s.url("/x"))).unwrap();
    assert_eq!((r.status, r.body.as_slice()), (200, &b"hello"[..]));
}

#[test]
fn both_server_key_types_work() {
    for k in [LeafKey::Generated, LeafKey::Rsa] {
        if cfg!(windows) && k == LeafKey::Generated {
            continue; // SChannel's PKCS#8 import takes RSA keys only.
        }
        let p = TestPki::with_leaf(&["localhost"], true, k);
        let s = Server::start(Some(&p), |_| ok("hello"));
        let r = client(&p).send(&HttpRequest::get(s.url("/x"))).unwrap();
        assert_eq!(r.body, b"hello", "{k:?}");
    }
}

#[test]
fn untrusted_certificate_is_refused_by_the_platform_store() {
    let p = pki();
    let s = Server::start(Some(&p), |_| ok("secret"));
    let t = HttpsTransport::new(HttpOptions::default());
    let e = t.send(&HttpRequest::get(s.url("/x"))).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Tls, "{e}");
    assert!(
        s.seen().is_empty(),
        "no request may be sent over an untrusted connection"
    );
}

#[test]
fn certificate_for_another_name_is_refused() {
    let p = TestPki::new(&["registry.invalid"], false);
    let s = Server::start(Some(&p), |_| ok("x"));
    let e = client(&p).send(&HttpRequest::get(s.url("/x"))).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Tls, "{e}");
    assert!(s.seen().is_empty());
}

#[test]
fn certificate_from_another_ca_is_refused() {
    let p = pki();
    let other = pki();
    let s = Server::start(Some(&p), |_| ok("x"));
    let e = client(&other)
        .send(&HttpRequest::get(s.url("/x")))
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Tls, "{e}");
}

#[test]
fn plain_http_only_to_loopback_when_allowed() {
    let s = Server::start(None, |_| ok("plain"));
    let t = HttpsTransport::new(HttpOptions::default());
    assert_eq!(
        t.send(&HttpRequest::get(s.url("/"))).unwrap_err().kind,
        ErrorKind::Refused
    );
    let lo = HttpsTransport::new(HttpOptions {
        plain_http: PlainHttp::LoopbackOnly,
        ..HttpOptions::default()
    });
    assert_eq!(
        lo.send(&HttpRequest::get(s.url("/"))).unwrap().body,
        b"plain"
    );
    assert_eq!(s.seen().len(), 1);
}

#[test]
fn nothing_ambient_is_sent() {
    let p = pki();
    let s = Server::start(Some(&p), |_| {
        Reply::Ok(
            b"x".to_vec(),
            vec![("Set-Cookie".into(), "session=1; Path=/".into())],
        )
    });
    let t = client(&p);
    t.send(&HttpRequest::get(s.url("/a"))).unwrap();
    t.send(&HttpRequest::get(s.url("/b"))).unwrap();
    for r in s.seen() {
        let names: Vec<&str> = r.headers.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["host"], "only Host may be sent, got {names:?}");
    }
}

#[test]
fn framing_headers_and_user_info_are_refused() {
    let p = pki();
    let s = Server::start(Some(&p), |_| ok("x"));
    let t = client(&p);
    for h in ["Host", "content-length", "Transfer-Encoding", "Connection"] {
        let mut r = HttpRequest::get(s.url("/"));
        r.headers.push((h.into(), "1".into()));
        assert_eq!(t.send(&r).unwrap_err().kind, ErrorKind::Refused, "{h}");
    }
    let e = t
        .send(&HttpRequest::get(format!(
            "https://u:p@127.0.0.1:{}/",
            s.port
        )))
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::InvalidUrl);
    assert!(s.seen().is_empty());
}

#[test]
fn oversized_body_is_refused() {
    let p = pki();
    // Declared too large: refused from the header.
    let s = Server::start(Some(&p), |_| ok(vec![b'a'; 4096]));
    let t = client_with(
        &p,
        HttpOptions {
            max_body: 1024,
            ..HttpOptions::default()
        },
    );
    assert_eq!(
        t.send(&HttpRequest::get(s.url("/"))).unwrap_err().kind,
        ErrorKind::TooLarge
    );
    // Not declared (closes after the body): refused while reading.
    let s = Server::start(Some(&p), |_| {
        let mut r = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        r.extend(vec![b'a'; 4096]);
        Reply::Raw(r)
    });
    assert_eq!(
        t.send(&HttpRequest::get(s.url("/"))).unwrap_err().kind,
        ErrorKind::TooLarge
    );
    // Chunked: the same.
    let s = Server::start(Some(&p), |_| {
        let mut r =
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for _ in 0..8 {
            r.extend(b"200\r\n");
            r.extend(vec![b'a'; 512]);
            r.extend(b"\r\n");
        }
        r.extend(b"0\r\n\r\n");
        Reply::Raw(r)
    });
    assert_eq!(
        t.send(&HttpRequest::get(s.url("/"))).unwrap_err().kind,
        ErrorKind::TooLarge
    );
    // A per-request cap below the transport's.
    let s = Server::start(Some(&p), |_| ok(vec![b'a'; 600]));
    let mut r = HttpRequest::get(s.url("/"));
    r.max_body = Some(512);
    assert_eq!(t.send(&r).unwrap_err().kind, ErrorKind::TooLarge);
}

#[test]
fn slow_drip_hits_the_deadline() {
    let p = pki();
    let s = Server::start(Some(&p), |_| {
        Reply::Drip(
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 1000\r\n\r\n".to_vec(),
            vec![b'a'; 1000],
            Duration::from_millis(50),
        )
    });
    let t = client_with(
        &p,
        HttpOptions {
            timeout: Duration::from_millis(800),
            ..HttpOptions::default()
        },
    );
    let start = Instant::now();
    let e = t.send(&HttpRequest::get(s.url("/"))).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Timeout, "{e}");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    // A dripping header block too.
    let s = Server::start(Some(&p), |_| {
        Reply::Drip(
            Vec::new(),
            b"HTTP/1.1 200 OK\r\nX-Slow: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n\r\n".to_vec(),
            Duration::from_millis(50),
        )
    });
    let e = t.send(&HttpRequest::get(s.url("/"))).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Timeout, "{e}");
}

#[test]
fn truncated_body_is_an_error() {
    let p = pki();
    let s = Server::start(Some(&p), |_| {
        let mut r = b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 100\r\n\r\n".to_vec();
        r.extend(vec![b'a'; 40]);
        Reply::Raw(r)
    });
    let e = client(&p).send(&HttpRequest::get(s.url("/"))).unwrap_err();
    assert!(
        matches!(e.kind, ErrorKind::Protocol | ErrorKind::Other),
        "{:?}: {e}",
        e.kind
    );
}

#[test]
fn bad_content_length_is_an_error() {
    let p = pki();
    for bad in [
        "Content-Length: abc\r\n",
        "Content-Length: -1\r\n",
        "Content-Length: 5\r\nContent-Length: 7\r\n",
        "Content-Length: 99999999999999999999999\r\n",
    ] {
        let s = Server::start(Some(&p), move |_| {
            Reply::Raw(
                format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{bad}\r\nhello").into_bytes(),
            )
        });
        let r = client(&p).send(&HttpRequest::get(s.url("/")));
        assert!(r.is_err(), "{bad:?} accepted: {r:?}");
    }
}

#[test]
fn redirects_are_not_followed_by_send() {
    let p = pki();
    let s = Server::start(Some(&p), |r| {
        if r.path == "/a" {
            redirect(302, "/b")
        } else {
            ok("b")
        }
    });
    let r = client(&p).send(&HttpRequest::get(s.url("/a"))).unwrap();
    assert_eq!(r.status, 302);
    assert_eq!(r.redirect_location(), Some("/b"));
    assert_eq!(s.paths(), ["/a"]);
}

#[test]
fn registry_fetch_follows_same_origin_only() {
    let p = pki();
    let other = Server::start(Some(&p), |_| ok("elsewhere"));
    let other_port = other.port;
    let s = Server::start(Some(&p), move |r| match r.path.as_str() {
        "/same" => redirect(301, "/target"),
        "/target" => ok("here"),
        // `localhost` is another origin than 127.0.0.1 even on one machine.
        "/host" => redirect(302, &format!("https://localhost:{other_port}/x")),
        "/port" => redirect(302, &format!("https://127.0.0.1:{other_port}/x")),
        "/http" => redirect(302, "http://127.0.0.1:1/x"),
        "/scheme-relative" => redirect(302, "//127.0.0.1/x"),
        "/loop1" => redirect(302, "/loop2"),
        "/loop2" => redirect(302, "/loop1"),
        p if p.starts_with("/chain") => {
            let n: u32 = p[6..].parse().unwrap_or(0);
            redirect(302, &format!("/chain{}", n + 1))
        }
        _ => not_found(),
    });
    let t = client(&p);
    let get = |path: &str| t.fetch(&s.url(path), 1024, &Validators::default());
    assert!(matches!(get("/same").unwrap(), Fetched::Body { bytes, .. } if bytes == b"here"));
    for (path, kind) in [
        ("/host", ErrorKind::Refused),
        ("/port", ErrorKind::Refused),
        ("/http", ErrorKind::Refused),
        ("/scheme-relative", ErrorKind::Refused),
        ("/loop1", ErrorKind::TooManyRedirects),
        ("/chain0", ErrorKind::TooManyRedirects),
        ("/missing", ErrorKind::NotFound),
    ] {
        assert_eq!(get(path).unwrap_err().kind, kind, "{path}");
    }
    assert!(
        other.seen().is_empty(),
        "a refused redirect target was contacted"
    );
}

#[test]
fn caller_policy_decides_and_credentials_do_not_cross_origins() {
    let p = pki();
    let target = Server::start(Some(&p), |_| ok("target"));
    let tport = target.port;
    let s = Server::start(Some(&p), move |_| {
        redirect(307, &format!("https://localhost:{tport}/t"))
    });
    let t = client(&p);
    let mut req = HttpRequest::get(s.url("/"));
    req.headers
        .push(("Authorization".into(), "Bearer abc".into()));
    req.headers.push(("X-Plugin".into(), "1".into()));
    let mut asked = Vec::new();
    let r = t
        .send_following(req, 3, &mut |from, to| {
            asked.push((from.to_string(), to.to_string()));
            true
        })
        .unwrap();
    assert_eq!(r.body, b"target");
    assert_eq!(asked.len(), 1);
    let seen = target.seen();
    assert_eq!(seen[0].header("authorization"), None);
    assert_eq!(seen[0].header("x-plugin"), Some("1"));
    // 303 after a POST continues as GET without the body.
    let s2 = Server::start(Some(&p), |r| {
        if r.method == "POST" {
            redirect(303, "/done")
        } else {
            ok(r.method.clone())
        }
    });
    let mut post = HttpRequest::get(s2.url("/form"));
    post.method = "POST".into();
    post.body = b"a=1".to_vec();
    let r = t.send_following(post, 3, &mut |_, _| true).unwrap();
    assert_eq!(r.body, b"GET");
}

#[test]
fn conditional_requests() {
    let p = pki();
    let s = Server::start(Some(&p), |r| {
        if r.header("if-none-match") == Some("\"v1\"") {
            Reply::Status(304, Vec::new(), Vec::new())
        } else {
            Reply::Ok(
                b"index".to_vec(),
                vec![
                    ("ETag".into(), "\"v1\"".into()),
                    (
                        "Last-Modified".into(),
                        "Mon, 16 Nov 2026 00:00:00 GMT".into(),
                    ),
                ],
            )
        }
    });
    let t = client(&p);
    let Fetched::Body { bytes, validators } =
        t.fetch(&s.url("/i"), 100, &Validators::default()).unwrap()
    else {
        panic!("expected a body")
    };
    assert_eq!(bytes, b"index");
    assert_eq!(validators.etag.as_deref(), Some("\"v1\""));
    assert_eq!(
        t.fetch(&s.url("/i"), 100, &validators).unwrap(),
        Fetched::NotModified
    );
    let seen = s.seen();
    assert_eq!(
        seen[1].header("if-modified-since"),
        Some("Mon, 16 Nov 2026 00:00:00 GMT")
    );
    // A 304 to an unconditional request is not "not modified".
    let s304 = Server::start(Some(&p), |_| Reply::Status(304, Vec::new(), Vec::new()));
    assert_eq!(
        t.fetch(&s304.url("/i"), 100, &Validators::default())
            .unwrap_err()
            .kind,
        ErrorKind::Status(304)
    );
}

#[test]
fn address_policy_is_applied_before_connecting() {
    let p = pki();
    let s = Server::start(Some(&p), |_| ok("x"));
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let t = client_with(
        &p,
        HttpOptions {
            address_policy: Some(Arc::new(move |a| {
                c.fetch_add(1, Ordering::Relaxed);
                is_public(&a.ip())
            })),
            ..HttpOptions::default()
        },
    );
    let e = t.send(&HttpRequest::get(s.url("/"))).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Refused, "{e}");
    assert!(calls.load(Ordering::Relaxed) >= 1);
    assert!(s.seen().is_empty());
}

#[test]
fn per_request_timeout_is_capped_by_the_transport() {
    let p = pki();
    let s = Server::start(Some(&p), |_| {
        Reply::Drip(
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 100\r\n\r\n".to_vec(),
            vec![b'a'; 100],
            Duration::from_millis(50),
        )
    });
    let mut r = HttpRequest::get(s.url("/"));
    r.timeout = Some(Duration::from_millis(300));
    let start = Instant::now();
    assert_eq!(client(&p).send(&r).unwrap_err().kind, ErrorKind::Timeout);
    assert!(start.elapsed() < Duration::from_secs(3));
}

#[test]
fn transport_get_reports_messages() {
    let p = pki();
    let s = Server::start(Some(&p), |_| not_found());
    let e = client(&p).get(&s.url("/nope"), 10).unwrap_err();
    assert!(e.contains("not found"), "{e}");
}

#[test]
fn a_checked_query_reaches_the_server_unchanged() {
    // The relay inbox's request-targets (remote-sessions 15.3.1) carry a
    // query; the signature covers the exact target, so it must arrive as
    // written, over TLS and over plain loopback.
    let p = pki();
    let s = Server::start(Some(&p), |_| ok("inbox"));
    let target = "/v1/inbox?after=17&wait=25";
    let r = client(&p).send(&HttpRequest::get(s.url(target))).unwrap();
    assert_eq!(r.body, b"inbox");
    assert_eq!(s.paths(), [target]);

    let plain = Server::start(None, |_| ok("plain"));
    let lo = HttpsTransport::new(HttpOptions {
        plain_http: PlainHttp::LoopbackOnly,
        ..HttpOptions::default()
    });
    let r = lo
        .send(&HttpRequest::get(plain.url("/v1/inbox?through=9")))
        .unwrap();
    assert_eq!(r.body, b"plain");
    assert_eq!(plain.paths(), ["/v1/inbox?through=9"]);

    // A bad query is refused before any connection.
    let e = client(&p)
        .send(&HttpRequest::get(s.url("/v1/inbox?a#b")))
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::InvalidUrl, "{e}");
    assert_eq!(s.paths().len(), 1);
}

#[test]
fn registry_fetches_still_refuse_a_query() {
    let p = pki();
    let s = Server::start(Some(&p), |_| ok("x"));
    let e = client(&p)
        .fetch(&s.url("/index.json?x=1"), 1024, &Validators::default())
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::InvalidUrl, "{e}");
    assert!(s.seen().is_empty(), "a refused registry URL was contacted");
}
