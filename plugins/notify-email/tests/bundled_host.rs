//! The e-mail channel as a bundled service plugin in the real plugin host
//! (remote-sessions 14.2, 16.1): the test kit installs the workspace's
//! `notify-email` binary with the shipped manifest at trust level
//! Bundled, except that its `net.connect` grant names the test's SMTP
//! server on 127.0.0.1 (a literal loopback address, the only way the
//! broker admits one). The host activates it through the real
//! `sandbox-exec` launcher, and its `NotifyKinds` (what the rule engines
//! call) validates and delivers: the broker connects the socket and
//! passes it, and the sandboxed plugin speaks SMTP and starts TLS on it.
//!
//! The shipped binary trusts only the Mozilla roots, so the handshake with
//! a local server cannot complete here; the full STARTTLS and AUTH path
//! with a trusted throwaway certificate is `src/service/tests.rs`. This
//! test shows the sandboxed process gets the socket, refuses to go on
//! without STARTTLS, and sends a TLS ClientHello after it (ring's random
//! source works inside the sandbox). Needs the workspace binaries (`just
//! test` builds them).

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crabitty_core::plugins::{NotifyDelivery, PluginBridge, PluginState};
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_testkit::Testkit;

const MANIFEST: &str = include_str!("../plugin.toml");

#[derive(Debug, Default)]
struct Seen {
    lines: Vec<String>,
    after_starttls: Vec<u8>,
}

/// A plain SMTP server (RFC 5321, RFC 3207): offers STARTTLS or not, and
/// records what follows `220 Ready to start TLS`.
fn server(starttls: bool) -> (SocketAddr, Arc<Mutex<Seen>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s2 = seen.clone();
    thread::spawn(move || {
        while let Ok((tcp, _)) = l.accept() {
            tcp.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut w = tcp.try_clone().unwrap();
            let mut r = BufReader::new(tcp);
            let _ = w.write_all(b"220 fake.example ESMTP\r\n");
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 0 {
                let l = line.trim_end().to_owned();
                line.clear();
                s2.lock().unwrap().lines.push(l.clone());
                if l.starts_with("EHLO") {
                    let ext = if starttls {
                        "250 STARTTLS\r\n"
                    } else {
                        "250 8BITMIME\r\n"
                    };
                    let _ = w.write_all(format!("250-fake.example\r\n{ext}").as_bytes());
                } else if l == "STARTTLS" {
                    let _ = w.write_all(b"220 2.0.0 Ready to start TLS\r\n");
                    let mut buf = [0u8; 5];
                    if r.read_exact(&mut buf).is_ok() {
                        s2.lock().unwrap().after_starttls = buf.to_vec();
                    }
                    break;
                } else {
                    let _ = w.write_all(b"530 5.7.0 Must issue a STARTTLS command first\r\n");
                }
            }
        }
    });
    (addr, seen)
}

fn kit(port: u16) -> Testkit {
    assert!(
        crabitty_plugin_testkit::default_tool().is_some(),
        "the plugin tool is missing: build the workspace binaries first"
    );
    let manifest = MANIFEST
        .lines()
        .map(|l| {
            if l.starts_with("  \"net.connect:") {
                format!("  \"net.connect:127.0.0.1:{port}\",")
            } else {
                l.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(manifest.contains(&format!("127.0.0.1:{port}")));
    // Each harness of this process has its own root, counted. A root
    // named after the port was shared: one test grants the port next to
    // its server's, and the system can give the next test's server that
    // very port (macOS hands out ephemeral ports in sequence), so one
    // test removed the other's root while that host started, and the
    // start failed with "No such file or directory".
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("notify-email-host-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    Testkit::load_service(env!("CARGO_BIN_EXE_notify-email"))
        .manifest(manifest)
        .trust(TrustLevel::Bundled)
        .grant_all()
        .root(root)
        .start()
        .expect("the host starts")
}

fn delivery(port: u16) -> NotifyDelivery {
    NotifyDelivery {
        event_id: "01JD3K7Q8W2N5X0V6B9C4M1R7T".into(),
        channel: "mail".into(),
        kind: "email".into(),
        options_json: serde_json::json!({
            "host": "127.0.0.1", "port": port, "from": "a@example.org",
            "to": ["b@example.org"], "username": "a@example.org",
        })
        .to_string(),
        secret: Some("pass-word-123".into()),
        text: "bell · s/p · host".into(),
        envelope_json: "{}".into(),
        attempt: 1,
        allow_private_host: None,
        endpoint_grant: None,
    }
}

#[test]
fn the_sandboxed_plugin_gets_the_brokers_socket_and_starts_tls() {
    let (addr, seen) = server(true);
    let mut kit = kit(addr.port());
    let kinds = kit
        .host()
        .notify_kinds()
        .expect("the host serves channel kinds");
    assert!(kinds.kinds().iter().any(|(k, _)| k == "email"));
    assert!(kinds.validate("email", r#"{"host":"h"}"#).is_err());
    assert!(
        kinds
            .validate("email", &delivery(addr.port()).options_json)
            .is_ok()
    );
    let e = kinds.deliver(delivery(addr.port())).unwrap_err();
    // The shipped roots do not vouch for anything a local server has.
    assert!(e.message.contains("TLS"), "{e:?}");
    assert!(!e.message.contains("pass-word-123"));
    thread::sleep(Duration::from_millis(100));
    let s = seen.lock().unwrap();
    assert_eq!(s.lines, ["EHLO localhost", "STARTTLS"]);
    // A TLS handshake record (content type 22, version 3.x).
    assert_eq!(&s.after_starttls[..2], &[0x16, 0x03], "{s:?}");
    drop(s);
    kit.wait_for("still active", |k| k.state() == Some(PluginState::Active));
}

#[test]
fn without_starttls_nothing_is_sent_in_plain_text() {
    let (addr, seen) = server(false);
    let mut kit = kit(addr.port());
    let kinds = kit.host().notify_kinds().unwrap();
    let e = kinds.deliver(delivery(addr.port())).unwrap_err();
    assert!(!e.retryable && e.message.contains("STARTTLS"), "{e:?}");
    thread::sleep(Duration::from_millis(100));
    assert_eq!(seen.lock().unwrap().lines, ["EHLO localhost"]);
}

#[test]
fn a_target_the_grant_does_not_name_is_refused_by_the_broker() {
    let (addr, seen) = server(true);
    let mut kit = kit(addr.port());
    let kinds = kit.host().notify_kinds().unwrap();
    let mut d = delivery(addr.port());
    d.options_json = d.options_json.replace("127.0.0.1", "smtp.example.org");
    let e = kinds.deliver(d).unwrap_err();
    assert!(!e.retryable && e.message.contains("denied"), "{e:?}");
    assert!(seen.lock().unwrap().lines.is_empty());
}

#[test]
fn the_channels_own_server_is_admitted_for_its_call_only() {
    let (addr, seen) = server(true);
    // The manifest grants another port only.
    let other = addr.port().checked_add(1).unwrap_or(addr.port() - 1);
    let mut kit = kit(other);
    let kinds = kit.host().notify_kinds().unwrap();
    let grant = format!("net.connect:127.0.0.1:{}", addr.port());
    let e = kinds.deliver(delivery(addr.port())).unwrap_err();
    assert!(e.message.contains("denied"), "{e:?}");
    // The call's grant names a private address: that still needs the
    // channel's allow_private.
    let mut d = delivery(addr.port());
    d.endpoint_grant = Some(grant.clone());
    let e = kinds.deliver(d).unwrap_err();
    assert!(e.message.contains("denied"), "{e:?}");
    assert!(seen.lock().unwrap().lines.is_empty());
    // With both, the server is reached (and the shipped roots refuse its
    // certificate, as above).
    let mut d = delivery(addr.port());
    d.endpoint_grant = Some(grant);
    d.allow_private_host = Some("127.0.0.1".into());
    let e = kinds.deliver(d).unwrap_err();
    assert!(e.message.contains("TLS"), "{e:?}");
    thread::sleep(Duration::from_millis(100));
    assert_eq!(seen.lock().unwrap().lines, ["EHLO localhost", "STARTTLS"]);
    // The next call has no grant again.
    let e = kinds.deliver(delivery(addr.port())).unwrap_err();
    assert!(e.message.contains("denied"), "{e:?}");
}
