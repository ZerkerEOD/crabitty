//! Handshake benchmark (`docs/specs/supporter-services.md` 22: loopback,
//! both sides P-256 software keys, X25519MLKEM768; budget ≤ 8 ms median,
//! ≤ 15 ms p95 on the reference machine). Ignored by default; run in a
//! release build, from `crates/session-tls`:
//!
//! ```text
//! cargo test --release --test handshake_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The figures are printed, not asserted: they depend on the machine and
//! its load. One handshake is: TCP connect, the full mutual handshake on
//! both ends (each on its own thread, as in the daemon and the dialler),
//! and one 1-byte round trip so the server has verified the client.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crabitty_crypto::Identity;
use crabitty_session_tls::{
    ConnPolicy, Duplex, PinnedKeys, TlsTransport, client_config, server_config,
};
use crabitty_session_transport::PeerKind;

const N: usize = 300;
const WARMUP: usize = 20;

#[test]
#[ignore = "benchmark; run with --ignored in a release build"]
fn loopback_handshake() {
    let daemon = Arc::new(Identity::generate().unwrap());
    let device = Arc::new(Identity::generate().unwrap());
    let scfg = server_config(daemon.clone()).unwrap();
    let ccfg = client_config(device, PinnedKeys::One(daemon.public())).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        for _ in 0..N + WARMUP {
            let (sock, _) = listener.accept().unwrap();
            sock.set_nodelay(true).unwrap();
            let mut t = TlsTransport::accept_with(
                Duplex::tcp(sock).unwrap(),
                scfg.clone(),
                PeerKind::Tls,
                Instant::now() + Duration::from_secs(10),
                ConnPolicy::default(),
            )
            .unwrap()
            .transport;
            let mut b = [0u8; 1];
            t.read_exact(&mut b).unwrap();
            t.write_all(&b).unwrap();
            t.flush().unwrap();
        }
    });
    let mut times = Vec::with_capacity(N);
    for i in 0..N + WARMUP {
        let t0 = Instant::now();
        let sock = TcpStream::connect(addr).unwrap();
        sock.set_nodelay(true).unwrap();
        let mut c = TlsTransport::connect_with(
            Duplex::tcp(sock).unwrap(),
            ccfg.clone(),
            PeerKind::Tls,
            Instant::now() + Duration::from_secs(10),
            ConnPolicy::default(),
        )
        .unwrap();
        c.write_all(b"x").unwrap();
        c.flush().unwrap();
        let mut b = [0u8; 1];
        c.read_exact(&mut b).unwrap();
        if i >= WARMUP {
            times.push(t0.elapsed());
        }
    }
    server.join().unwrap();
    times.sort();
    let pct = |p: usize| times[(times.len() * p / 100).min(times.len() - 1)];
    println!(
        "TLS handshake (loopback, mutual P-256 RPK, X25519MLKEM768), {N} runs: \
         median {:?}, p95 {:?}, min {:?}, max {:?} (budget: median 8 ms, p95 15 ms)",
        pct(50),
        pct(95),
        times[0],
        times[times.len() - 1]
    );
}
