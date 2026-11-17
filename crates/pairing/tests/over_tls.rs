//! The pairing proofs (spec 7.3; the short form of 7.6) over a real TLS
//! handshake of the 5.1 profile (the `session-tls` crate), as integration
//! pass J1 asks (27.4): the device computes the proof from its end's
//! `pair v1` exporter, sends it through the TLS connection, and the daemon
//! checks it with its own end's exporter and the client key the handshake
//! presented. A proof made over one connection fails on another (the
//! exporter binds it to the connection), and fails for another device key.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use hermitty_crypto::{Identity, PublicKey, context, random};
use hermitty_pairing::{
    pair_proof, pair_proof_short, pair_proof_short_verify, pair_proof_verify, short_code_decode,
    short_code_encode, short_form, short_inv_id,
};
use hermitty_session_tls::{
    ConnPolicy, Duplex, PinnedKeys, TlsTransport, client_config, server_config,
};
use hermitty_session_transport::PeerKind;

const TIMEOUT: Duration = Duration::from_secs(10);

/// One connection's two ends after the handshake: the daemon's exporter
/// and the client key it saw, the device's exporter, and the proof bytes
/// the daemon received over the connection.
struct Conn {
    daemon_exporter: [u8; 32],
    device_key_seen: PublicKey,
    device_exporter: [u8; 32],
    received: [u8; 32],
}

/// A TLS connection from `device` to `daemon` over loopback TCP; the
/// device sends `make_proof(its exporter)` through it.
fn connect_and_send(
    daemon: &Arc<Identity>,
    device: &Arc<Identity>,
    make_proof: impl FnOnce(&[u8; 32]) -> [u8; 32],
) -> Conn {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let scfg = server_config(daemon.clone()).unwrap();
    let server = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        let acc = TlsTransport::accept_with(
            Duplex::tcp(sock).unwrap(),
            scfg,
            PeerKind::Tls,
            Instant::now() + TIMEOUT,
            ConnPolicy::default(),
        )
        .unwrap();
        // An unpaired connection: the daemon has not looked the key up.
        let exporter = acc
            .transport
            .exporter(context::exporter::PAIR, None)
            .unwrap();
        let mut t = acc.transport;
        let mut proof = [0u8; 32];
        t.read_exact(&mut proof).unwrap();
        (exporter, acc.client_key, proof)
    });
    let ccfg = client_config(device.clone(), PinnedKeys::One(daemon.public())).unwrap();
    let mut client = TlsTransport::connect_with(
        Duplex::tcp(TcpStream::connect(addr).unwrap()).unwrap(),
        ccfg,
        PeerKind::Tls,
        Instant::now() + TIMEOUT,
        ConnPolicy::default(),
    )
    .unwrap();
    let device_exporter = client.exporter(context::exporter::PAIR, None).unwrap();
    client.write_all(&make_proof(&device_exporter)).unwrap();
    client.flush().unwrap();
    let (daemon_exporter, device_key_seen, received) = server.join().unwrap();
    Conn {
        daemon_exporter,
        device_key_seen,
        device_exporter,
        received,
    }
}

#[test]
fn the_full_form_proof_binds_the_connection() {
    let daemon = Arc::new(Identity::generate().unwrap());
    let device = Arc::new(Identity::generate().unwrap());
    let secret: [u8; 32] = random().unwrap();
    let inv_id: [u8; 16] = random().unwrap();
    let dev_pub = device.public();

    let a = connect_and_send(&daemon, &device, |x| {
        pair_proof(&secret, &inv_id, &dev_pub, x)
    });
    // Both ends derive the same exporter; the daemon sees the device's key.
    assert_eq!(a.daemon_exporter, a.device_exporter);
    assert_eq!(a.device_key_seen, dev_pub);
    assert!(pair_proof_verify(
        &secret,
        &inv_id,
        &a.device_key_seen,
        &a.daemon_exporter,
        &a.received
    ));

    // The same proof replayed on a second connection of the same pair
    // fails: the exporter differs.
    let b = connect_and_send(&daemon, &device, |_| a.received);
    assert_ne!(a.daemon_exporter, b.daemon_exporter);
    assert!(!pair_proof_verify(
        &secret,
        &inv_id,
        &b.device_key_seen,
        &b.daemon_exporter,
        &b.received
    ));

    // A proof for another device key (a relay that swapped keys) fails.
    let other = Identity::generate().unwrap().public();
    assert!(!pair_proof_verify(
        &secret,
        &inv_id,
        &other,
        &a.daemon_exporter,
        &a.received
    ));
    // So does a proof under a wrong secret.
    let wrong: [u8; 32] = random().unwrap();
    assert!(!pair_proof_verify(
        &wrong,
        &inv_id,
        &a.device_key_seen,
        &a.daemon_exporter,
        &a.received
    ));
}

#[test]
fn the_short_form_proof_binds_the_connection() {
    let daemon = Arc::new(Identity::generate().unwrap());
    let device = Arc::new(Identity::generate().unwrap());
    // The daemon's open invitation.
    let secret: [u8; 32] = random().unwrap();
    let inv_id: [u8; 16] = random().unwrap();
    // What the user types on the device: the short code, decoded.
    let (prefix, s16) = short_form(&inv_id, &secret);
    let code = short_code_encode(prefix, &s16);
    let (prefix_typed, s16_typed) = short_code_decode(&code).unwrap();
    assert_eq!((prefix_typed, s16_typed), (prefix, s16));
    let dev_pub = device.public();
    let request_inv_id = short_inv_id(prefix_typed);

    let a = connect_and_send(&daemon, &device, |x| {
        pair_proof_short(&s16_typed, prefix_typed, &dev_pub, x)
    });
    assert_eq!(a.daemon_exporter, a.device_exporter);
    assert!(pair_proof_short_verify(
        &inv_id,
        &secret,
        &request_inv_id,
        &a.device_key_seen,
        &a.daemon_exporter,
        &a.received
    ));
    // The full-form check does not accept a short-form proof.
    assert!(!pair_proof_verify(
        &secret,
        &inv_id,
        &a.device_key_seen,
        &a.daemon_exporter,
        &a.received
    ));

    // Replayed on another connection: refused.
    let b = connect_and_send(&daemon, &device, |_| a.received);
    assert!(!pair_proof_short_verify(
        &inv_id,
        &secret,
        &request_inv_id,
        &b.device_key_seen,
        &b.daemon_exporter,
        &b.received
    ));
    // Checked against another open invitation with the same prefix but
    // another secret: refused.
    let mut other_secret = secret;
    other_secret[0] ^= 1;
    assert!(!pair_proof_short_verify(
        &inv_id,
        &other_secret,
        &request_inv_id,
        &a.device_key_seen,
        &a.daemon_exporter,
        &a.received
    ));
}
