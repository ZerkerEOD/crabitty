//! Exit test 2, `exit_broker_blind` (supporter-services 1.2 and 23.5):
//! the hosted channel's server is provably unable to read a session.
//!
//! As exit test 1 (the fake entitlement server, the Go broker with
//! `--authorizer remote`, the grant flow, a test daemon registered with
//! its deposited grant, a device paired through the broker, the real
//! client library attached through it), with the broker built with
//! `-tags brokertap`: its tap appends every message it forwards, both
//! directions, to a file. 64 random 32-byte canaries cross the session as
//! input (typed through the client library), as program output, as a pane
//! title (OSC 2), as a clipboard write (OSC 52, delivered to the client)
//! and in history pages (the client pages in all history). Then:
//!
//! - the tap's record (each message, and each direction's messages
//!   joined) and every base64, hex and zstd-decompressed view of it holds
//!   no canary and no canary's first 16 bytes;
//! - the broker's log and every file of its state (the SQLite database and
//!   its journal) hold none either;
//! - structure: every TLS record that starts a client message is a TLS 1.3
//!   ClientHello whose only key share is X25519MLKEM768 (0x11EC), and no
//!   key of the device or of the daemon appears in the forwarded bytes (TLS
//!   1.3 encrypts both raw public keys);
//! - positive control of 23.5 (`the_canaries_are_found_when_tls_is_turned_off`):
//!   attach-protocol `Input` messages carrying the canaries cross a
//!   brokertap broker over `TlsTransport::plaintext_duplex_for_tests`
//!   (`session-tls/insecure-test-plaintext`, enabled only by this
//!   package's dev-dependency; `just session-guards` refuses it in every
//!   product graph and checks that it sees it in this test build), and the
//!   same search finds every canary;
//! - the search's own control (`the_canary_search_finds_canaries_sent_in_clear`):
//!   canaries sent without TLS are found in each view (raw, base64, hex,
//!   zstd).
//!
//! Not here: a plugin channel message (needs a plugin with a channel in
//! the test daemon).

#![cfg(target_os = "linux")]

mod exit6_go;

use std::io::{Read as _, Write as _};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_broker_client::{
    AddressPolicy, BrokerUrl, DaemonLink, LinkOptions, RendezvousSink, Ticket, connect_client,
    duplex,
};
use crabitty_crypto::{Identity, KeySigner};
use crabitty_session_proto::msg::{ClientKind, ControlMsg, DeviceRole};
use exit6_go::{
    Authorizer, BrokerDialer, Hosted, Remote, Search, assert_pane_equal, canaries,
    client_hello_key_shares, contains, files_under, read_tap, wait_for,
};

const TEST: &str = "exit6_broker_blind";
/// X25519MLKEM768 (5.1).
const HYBRID: u16 = 0x11EC;

/// The tap's records, each, and each direction joined.
fn tap_views(path: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let recs = read_tap(path);
    let mut out = Vec::new();
    let (mut up, mut down) = (Vec::new(), Vec::new());
    for (i, r) in recs.iter().enumerate() {
        out.push((format!("tap message {i}"), r.bytes.clone()));
        if r.to_daemon {
            up.extend_from_slice(&r.bytes);
        } else {
            down.extend_from_slice(&r.bytes);
        }
    }
    out.push(("tap, to the daemon, joined".into(), up));
    out.push(("tap, to the client, joined".into(), down));
    out
}

/// The tap's size once it stops growing (the broker records a message as
/// it forwards it).
fn settled_tap(path: &std::path::Path) -> u64 {
    let size = || std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut last = size();
    let mut since = Instant::now();
    assert!(
        wait_for(exit6_go::SLOW, || {
            let now = size();
            if now != last {
                last = now;
                since = Instant::now();
            }
            since.elapsed() > Duration::from_millis(300)
        }),
        "the tap kept growing"
    );
    last
}

#[test]
fn the_broker_sees_no_canary_and_only_hybrid_client_hellos() {
    let Some(h) = Hosted::start(TEST, true, false) else {
        return;
    };
    let cans = canaries(64);
    let search = Search::new(&cans);

    h.admin.send(ControlMsg::NewSession {
        name: Some("blind".into()),
        launch: crabitty_session_proto::intent::Launch::default(),
        size: None,
        attach: None,
    });
    h.admin
        .expect("Created", |m| matches!(m, ControlMsg::Created { .. }));
    let p = *h.td.scripts().started().last().expect("a pane");

    let dev = Arc::new(Identity::generate().expect("key"));
    let uri = exit6_go::invite_broker(&h.admin, DeviceRole::ReadWrite, false);
    let (pairing, _, ticket, burl) = exit6_go::pair_through_broker(&uri, &dev);
    drop(pairing);
    let dialer = Arc::new(BrokerDialer {
        url: burl,
        ticket,
        dev: dev.clone(),
        daemon: h.daemon_key.clone(),
        dials: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut c = Remote::attach(dialer, ClientKind::Mobile, "blind", 100, 30);

    // Input: every canary typed through the client library.
    for k in &cans {
        let mut line = k.clone();
        line.push(b'\r');
        c.type_into(p, &line);
    }
    assert!(
        wait_for(exit6_go::SLOW, || {
            let w = h.td.scripts().written(p);
            cans.iter().all(|k| contains(&w, k))
        }),
        "every typed canary reached the program"
    );
    // Output, a title and a clipboard write; then enough output that the
    // canaries are in history, paged in by the client.
    let s = h.td.scripts();
    for k in &cans {
        let mut line = b"out ".to_vec();
        line.extend_from_slice(k);
        line.extend_from_slice(b"\r\n");
        s.output(p, &line);
    }
    let mut title = b"\x1b]2;".to_vec();
    title.extend_from_slice(&cans[0]);
    title.push(0x07);
    s.output(p, &title);
    let mut osc52 = b"\x1b]52;c;".to_vec();
    osc52.extend_from_slice(crabitty_relay_client::encoding::b64_encode(&cans[1]).as_bytes());
    osc52.push(0x07);
    s.output(p, &osc52);
    for i in 0..200 {
        s.output(p, format!("filler {i}\r\n").as_bytes());
    }
    c.wait("the clipboard write", |c| {
        c.clip_writes.iter().any(|d| d == &cans[1])
    });
    assert_pane_equal(&h.td, &mut c, p, "the client through the tapped broker");
    drop(c);

    // The tap.
    let tap = h.broker.dir.path("tap");
    assert!(settled_tap(&tap) > 10_000, "the tap recorded the session");
    let views = tap_views(&tap);
    let mut hits = Vec::new();
    for (what, bytes) in &views {
        hits.extend(search.scan(bytes, what));
    }
    // The broker's log and its state files (database, journal, the rest).
    let mut state_files = files_under(&h.broker.dir.0);
    state_files.retain(|f| f != &tap);
    assert!(
        state_files
            .iter()
            .any(|f| f.file_name().is_some_and(|n| n == "broker.db")),
        "the broker's database exists: {state_files:?}"
    );
    for f in &state_files {
        let bytes = std::fs::read(f).expect("a broker file");
        hits.extend(search.scan(&bytes, &f.display().to_string()));
    }
    assert!(hits.is_empty(), "the broker saw canaries: {hits:#?}");

    // Structure: the client's ClientHellos offer only the hybrid group,
    // and neither raw public key crosses in clear.
    let recs = read_tap(&tap);
    let hellos: Vec<Vec<u16>> = recs
        .iter()
        .filter(|r| r.to_daemon)
        .filter_map(|r| client_hello_key_shares(&r.bytes))
        .collect();
    assert!(
        hellos.len() >= 2,
        "the pairing's and the client's ClientHellos are in the tap ({})",
        hellos.len()
    );
    for g in &hellos {
        assert_eq!(g, &[HYBRID], "a ClientHello's key shares");
    }
    let first = recs.iter().find(|r| r.to_daemon).expect("a first message");
    assert!(
        client_hello_key_shares(&first.bytes).is_some(),
        "the first bytes from the client are a TLS ClientHello"
    );
    let all: Vec<u8> = recs.iter().flat_map(|r| r.bytes.iter().copied()).collect();
    for (who, key) in [
        ("the device's", dev.public().sec1()),
        ("the daemon's", h.daemon_key.sec1()),
    ] {
        assert!(
            !contains(&all, &key) && !contains(&all, &key[1..33]),
            "{who} public key crossed the broker in clear"
        );
    }
}

/// The positive control's daemon end: echoes every data socket.
struct Echo;

impl RendezvousSink for Echo {
    fn data_socket(&self, ws: crabitty_ws::WsStream) {
        std::thread::spawn(move || {
            let Ok(mut d) = duplex(ws) else { return };
            let mut buf = vec![0u8; 64 << 10];
            loop {
                match d.reader.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        if d.writer
                            .write_all(&buf[..n])
                            .and_then(|()| d.writer.flush())
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            }
        });
    }
}

#[test]
fn the_canary_search_finds_canaries_sent_in_clear() {
    let bin = match exit6_go::broker_bin(true) {
        Ok(b) => b,
        Err(why) => {
            crabitty_sessiond::testing::skip("exit6_broker_blind_positive_control", &why);
            return;
        }
    };
    let broker = exit6_go::start_broker(&bin, &Authorizer::None, true);
    let burl = BrokerUrl::parse(&broker.url(), false).expect("broker URL");
    let daemon = Arc::new(Identity::generate().expect("key"));
    let rid: [u8; 16] = crabitty_crypto::random().expect("random");
    let link = DaemonLink::start(
        LinkOptions::new(
            burl.clone(),
            daemon.clone() as Arc<dyn KeySigner>,
            rid,
            None,
            AddressPolicy::default(),
        ),
        Arc::new(Echo),
    );
    assert!(
        wait_for(exit6_go::SLOW, || matches!(
            link.state(),
            crabitty_session_proto::msg::BrokerState::Registered { .. }
        )),
        "the control's link registered: {:?}\n{}",
        link.state(),
        broker.log_text()
    );
    let exp = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_millis(),
    )
    .expect("ms")
        + 600_000;
    let ticket = Ticket::sign(&*daemon, 0, rid, exp).expect("ticket");
    let ws = connect_client(
        &burl,
        rid,
        &ticket,
        &AddressPolicy::default(),
        Instant::now() + Duration::from_secs(10),
    )
    .expect("through the broker");
    let mut d = duplex(ws).expect("duplex");

    // Four sets of canaries, each sent in clear in one encoding.
    let cans = canaries(16);
    let search = Search::new(&cans);
    let mut sent = 0usize;
    for (i, k) in cans.iter().enumerate() {
        let msg = match i % 4 {
            0 => k.clone(),
            1 => {
                // Standard base64 with padding, as a careless client would.
                let s = crabitty_relay_client::encoding::b64_encode(k)
                    .replace('-', "+")
                    .replace('_', "/");
                format!("{s}{}", "=".repeat((4 - s.len() % 4) % 4)).into_bytes()
            }
            2 => crabitty_relay_client::encoding::hex_encode(k).into_bytes(),
            _ => crabitty_session_proto::compress_body(k),
        };
        let mut framed = b"clear:".to_vec();
        framed.extend_from_slice(&msg);
        d.writer.write_all(&framed).expect("send");
        d.writer.flush().expect("flush");
        sent += framed.len();
    }
    // The echo came back (so both directions crossed the tap).
    let mut got = 0usize;
    let mut buf = vec![0u8; 64 << 10];
    while got < sent {
        let n = d.reader.read(&mut buf).expect("echo");
        assert!(n > 0, "the echo ended early");
        got += n;
    }
    let tap = broker.dir.path("tap");
    settled_tap(&tap);
    let mut hits = Vec::new();
    for (what, bytes) in tap_views(&tap) {
        hits.extend(search.scan(&bytes, &what));
    }
    for (i, _) in cans.iter().enumerate() {
        let view = ["raw", "base64", "hex", "zstd"][i % 4];
        assert!(
            hits.iter()
                .any(|h| h.canary == i && h.view == view && !h.prefix_only),
            "canary {i} sent as {view} was not found in the tap's {view} view"
        );
    }
    link.stop();
}

/// The plaintext control's daemon end: the attach protocol's bytes over
/// `TlsTransport::plaintext_duplex_for_tests`, echoed.
struct PlainEcho(crabitty_crypto::PublicKey);

impl RendezvousSink for PlainEcho {
    fn data_socket(&self, ws: crabitty_ws::WsStream) {
        let device = self.0.clone();
        std::thread::spawn(move || {
            let Ok(d) = duplex(ws) else { return };
            let mut t =
                crabitty_session_tls::TlsTransport::plaintext_duplex_for_tests(d, peer(), device);
            let mut buf = vec![0u8; 64 << 10];
            loop {
                match t.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        if t.write_all(&buf[..n]).and_then(|()| t.flush()).is_err() {
                            return;
                        }
                    }
                }
            }
        });
    }
}

fn peer() -> crabitty_session_transport::PeerInfo {
    crabitty_session_transport::PeerInfo {
        kind: crabitty_session_transport::PeerKind::Broker,
        admin: false,
        pid: None,
        uid: None,
        bridge_addr: None,
        device: None,
        role_ceiling: crabitty_session_transport::Role::ReadOnly,
        scope: crabitty_session_transport::Scope::All,
        account: None,
        account_id: None,
        integrity: None,
    }
}

/// The positive control of 1.2 with the test-only build flag that turns
/// TLS off (`session-tls/insecure-test-plaintext`, a dev-dependency
/// feature of this package): attach-protocol `Input` messages carrying the
/// canaries go through the tapped broker over the plaintext transport and
/// back; the same search finds every canary.
#[test]
fn the_canaries_are_found_when_tls_is_turned_off() {
    let bin = match exit6_go::broker_bin(true) {
        Ok(b) => b,
        Err(why) => {
            crabitty_sessiond::testing::skip("exit6_broker_blind_plaintext_control", &why);
            return;
        }
    };
    let broker = exit6_go::start_broker(&bin, &Authorizer::None, true);
    let burl = BrokerUrl::parse(&broker.url(), false).expect("broker URL");
    let daemon = Arc::new(Identity::generate().expect("key"));
    let device = Arc::new(Identity::generate().expect("key"));
    let rid: [u8; 16] = crabitty_crypto::random().expect("random");
    let link = DaemonLink::start(
        LinkOptions::new(
            burl.clone(),
            daemon.clone() as Arc<dyn KeySigner>,
            rid,
            None,
            AddressPolicy::default(),
        ),
        Arc::new(PlainEcho(device.public())),
    );
    assert!(
        wait_for(exit6_go::SLOW, || matches!(
            link.state(),
            crabitty_session_proto::msg::BrokerState::Registered { .. }
        )),
        "the control's link registered"
    );
    let exp = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_millis(),
    )
    .expect("ms")
        + 600_000;
    let ticket = Ticket::sign(&*daemon, 0, rid, exp).expect("ticket");
    let ws = connect_client(
        &burl,
        rid,
        &ticket,
        &AddressPolicy::default(),
        Instant::now() + Duration::from_secs(10),
    )
    .expect("through the broker");
    let mut t = crabitty_session_tls::TlsTransport::plaintext_duplex_for_tests(
        duplex(ws).expect("duplex"),
        peer(),
        daemon.public(),
    );
    let cans = canaries(64);
    let mut enc =
        crabitty_session_proto::Encoder::new(crabitty_session_proto::DEFAULT_MAX_FRAME, false);
    let mut out = Vec::new();
    for (i, k) in cans.iter().enumerate() {
        enc.encode(
            &crabitty_session_proto::Message::Input(crabitty_session_proto::msg::InputMsg::Input {
                pane: crabitty_session_proto::ids::PaneId(1),
                input_seq: u32::try_from(i).expect("seq") + 1,
                bytes: k.clone(),
            }),
            &mut out,
        )
        .expect("encodes");
    }
    t.write_all(&out).and_then(|()| t.flush()).expect("send");
    let mut back = vec![0u8; out.len()];
    t.read_exact(&mut back).expect("echo");
    assert_eq!(back, out);
    let tap = broker.dir.path("tap");
    settled_tap(&tap);
    let search = Search::new(&cans);
    let mut hits = Vec::new();
    for (what, bytes) in tap_views(&tap) {
        hits.extend(search.scan(&bytes, &what));
    }
    for i in 0..cans.len() {
        assert!(
            hits.iter()
                .any(|h| h.canary == i && h.view == "raw" && !h.prefix_only),
            "canary {i} sent without TLS was not found in the tap"
        );
    }
    link.stop();
}
