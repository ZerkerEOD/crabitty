//! The `insecure-test-plaintext` feature (spec 23.5 exit test 2's positive
//! control; 23.6; the TLS row of 27.3): its transport exists only behind
//! the feature, and the feature is off by default. `just session-guards`
//! checks that no product graph turns it on. A recording relay shows what
//! each transport puts on the wire: never the plaintext through TLS, the
//! plaintext itself through the test transport (the control that proves the
//! search works).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crabitty_crypto::Identity;
use crabitty_session_tls::{
    ConnPolicy, Duplex, PinnedKeys, TlsTransport, client_config, server_config,
};
use crabitty_session_transport::PeerKind;

const FEATURE: &str = "insecure-test-plaintext";
const GATE: &str = "#[cfg(feature = \"insecure-test-plaintext\")]";

/// Whether the item on `lines[i]` carries the feature gate among the
/// attributes and doc comments right above it.
fn gated(lines: &[&str], i: usize) -> bool {
    lines[..i]
        .iter()
        .rev()
        .map(|l| l.trim())
        .take_while(|l| l.starts_with("///") || l.starts_with("#[") || l.starts_with("//"))
        .any(|l| l == GATE)
}

#[test]
fn the_plaintext_transport_exists_only_behind_its_feature() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut items = 0;
    for entry in std::fs::read_dir(&src).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for (i, l) in lines.iter().enumerate() {
            let t = l.trim_start();
            // Every item and match arm of the plaintext path.
            let is_item = t.starts_with("pub fn plaintext")
                || t.starts_with("pub(crate) fn plaintext")
                || t.starts_with("fn plaintext")
                || t.starts_with("Plain {")
                || t.starts_with("Self::Plain");
            if is_item {
                items += 1;
                assert!(
                    gated(&lines, i),
                    "{}:{}: `{}` is not behind the {FEATURE} feature",
                    path.display(),
                    i + 1,
                    t
                );
            }
        }
    }
    // The constructors, the engine variant and its arms.
    assert!(items >= 8, "only {items} plaintext items found");
}

#[test]
fn the_feature_is_off_by_default_and_enables_nothing_else() {
    let manifest =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
    let features = manifest
        .split("[features]")
        .nth(1)
        .unwrap()
        .split("\n[")
        .next()
        .unwrap();
    let lines: Vec<&str> = features
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    assert_eq!(lines, [format!("{FEATURE} = []")]);
}

/// A relay between a client and a server that records both directions.
fn recording_relay(server: std::net::SocketAddr) -> (std::net::SocketAddr, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let tape = Arc::new(Mutex::new(Vec::new()));
    let t = tape.clone();
    thread::spawn(move || {
        let (client, _) = listener.accept().unwrap();
        let upstream = TcpStream::connect(server).unwrap();
        for (mut from, mut to) in [
            (client.try_clone().unwrap(), upstream.try_clone().unwrap()),
            (upstream, client),
        ] {
            let t = t.clone();
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match from.read(&mut buf) {
                        Ok(0) | Err(_) => {
                            let _ = to.shutdown(std::net::Shutdown::Write);
                            return;
                        }
                        Ok(n) => {
                            t.lock().unwrap().extend_from_slice(&buf[..n]);
                            if to.write_all(&buf[..n]).is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    (addr, tape)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

const CANARY_UP: &[u8] = b"canary-from-the-device-3f9c0a1e5b7d2c48";
const CANARY_DOWN: &[u8] = b"canary-from-the-daemon-8d7e6f5a4b3c2d1e";

/// Sends one canary each way and waits until both arrived.
fn exchange(mut c: TlsTransport, mut s: TlsTransport) {
    c.write_all(CANARY_UP).unwrap();
    c.flush().unwrap();
    let mut got = vec![0u8; CANARY_UP.len()];
    s.read_exact(&mut got).unwrap();
    assert_eq!(got, CANARY_UP);
    s.write_all(CANARY_DOWN).unwrap();
    s.flush().unwrap();
    let mut got = vec![0u8; CANARY_DOWN.len()];
    c.read_exact(&mut got).unwrap();
    assert_eq!(got, CANARY_DOWN);
}

#[test]
fn tls_puts_no_plaintext_on_the_wire() {
    let daemon = Arc::new(Identity::generate().unwrap());
    let device = Arc::new(Identity::generate().unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (relay, tape) = recording_relay(listener.local_addr().unwrap());
    let scfg = server_config(daemon.clone()).unwrap();
    let server = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        TlsTransport::accept_with(
            Duplex::tcp(sock).unwrap(),
            scfg,
            PeerKind::Tls,
            Instant::now() + Duration::from_secs(10),
            ConnPolicy::default(),
        )
        .unwrap()
    });
    let c = TlsTransport::connect_with(
        Duplex::tcp(TcpStream::connect(relay).unwrap()).unwrap(),
        client_config(device, PinnedKeys::One(daemon.public())).unwrap(),
        PeerKind::Tls,
        Instant::now() + Duration::from_secs(10),
        ConnPolicy::default(),
    )
    .unwrap();
    exchange(c, server.join().unwrap().transport);
    let tape = tape.lock().unwrap().clone();
    assert!(tape.len() > 2000, "the handshake was recorded");
    for canary in [CANARY_UP, CANARY_DOWN] {
        assert!(!contains(&tape, canary));
        assert!(!contains(&tape, &canary[..16]));
    }
}

#[cfg(feature = "insecure-test-plaintext")]
#[test]
fn the_plaintext_transport_puts_the_plaintext_on_the_wire() {
    use crabitty_session_transport::{PeerInfo, Role, Transport};

    let daemon = Identity::generate().unwrap().public();
    let device = Identity::generate().unwrap().public();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (relay, tape) = recording_relay(listener.local_addr().unwrap());
    let peer = PeerInfo {
        kind: PeerKind::Tls,
        admin: false,
        pid: None,
        uid: None,
        bridge_addr: None,
        device: None,
        role_ceiling: Role::ReadOnly,
        scope: crabitty_session_transport::Scope::All,
        account: None,
        account_id: None,
        integrity: None,
    };
    let p = peer.clone();
    let server = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        TlsTransport::plaintext_duplex_for_tests(Duplex::tcp(sock).unwrap(), p, device)
    });
    let c = TlsTransport::plaintext_for_tests(
        Box::new(TcpStream::connect(relay).unwrap()),
        peer.clone(),
        daemon.clone(),
    )
    .unwrap();
    let s = server.join().unwrap();
    assert_eq!(c.peer(), &peer);
    assert_eq!(c.peer_key(), daemon);
    assert!(c.negotiated().is_none());
    // Both ends derive the same (public, insecure) exporter values, so
    // pairing runs in the positive-control build.
    let label = crabitty_crypto::context::exporter::PAIR;
    assert_eq!(
        c.exporter(label, None).unwrap(),
        s.exporter(label, None).unwrap()
    );
    exchange(c, s);
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let tape = tape.lock().unwrap().clone();
        if contains(&tape, CANARY_UP) && contains(&tape, CANARY_DOWN) {
            break;
        }
        assert!(
            Instant::now() < until,
            "the canaries never crossed the relay"
        );
        thread::sleep(Duration::from_millis(10));
    }
}
