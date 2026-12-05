//! `TlsTransport` over loopback TCP (spec 5.1, 5.2; 23.1; the TLS row of
//! 27.3): pinning and rotation, an unknown client key left unpaired,
//! exporters equal on both ends, rekey after a lowered threshold, the 24 h
//! cap with a fake clock, full duplex, shutdown, the handshake deadline and
//! the ClientHello cap of 6.3.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crabitty_crypto::{Identity, KeySigner, context};
use crabitty_session_tls::{
    Accepted, Clock, ConnPolicy, Duplex, PinnedKeys, TlsError, TlsProfile, TlsTransport,
    client_config, server_config,
};
use crabitty_session_transport::{DeviceRef, PeerInfo, PeerKind, Role, Transport};

const TIMEOUT: Duration = Duration::from_secs(10);

fn identity() -> Arc<Identity> {
    Arc::new(Identity::generate().unwrap())
}

/// A clock the test moves.
struct FakeClock(Mutex<Instant>);

impl FakeClock {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(Instant::now())))
    }

    fn advance(&self, d: Duration) {
        *self.0.lock().unwrap() += d;
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
}

/// A handshake over loopback TCP: (client, server) results.
fn handshake(
    daemon: Arc<dyn KeySigner>,
    device: Arc<dyn KeySigner>,
    pin: PinnedKeys,
    client_policy: ConnPolicy,
    server_policy: ConnPolicy,
) -> (Result<TlsTransport, TlsError>, Result<Accepted, TlsError>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let scfg = server_config(daemon).unwrap();
    let server = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        TlsTransport::accept_with(
            Duplex::tcp(sock).unwrap(),
            scfg,
            PeerKind::Tls,
            Instant::now() + TIMEOUT,
            server_policy,
        )
    });
    let ccfg = client_config(device, pin).unwrap();
    let client = TlsTransport::connect_with(
        Duplex::tcp(TcpStream::connect(addr).unwrap()).unwrap(),
        ccfg,
        PeerKind::Tls,
        Instant::now() + TIMEOUT,
        client_policy,
    );
    // A failed client has dropped its socket, so the server's handshake
    // ends too.
    (client, server.join().unwrap())
}

fn pair() -> (TlsTransport, Accepted, Arc<Identity>, Arc<Identity>) {
    let daemon = identity();
    let device = identity();
    let (c, s) = handshake(
        daemon.clone(),
        device.clone(),
        PinnedKeys::One(daemon.public()),
        ConnPolicy::default(),
        ConnPolicy::default(),
    );
    (c.unwrap(), s.unwrap(), daemon, device)
}

/// Sends `n` bytes of a pattern from `w` while `r` reads them on another
/// thread; checks every byte and hands the reader back.
fn stream<R: Read + Send + 'static>(mut w: impl Write, mut r: R, n: usize) -> R {
    let reader = thread::spawn(move || {
        let mut got = vec![0u8; n];
        r.read_exact(&mut got).unwrap();
        (got, r)
    });
    let data: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
    for chunk in data.chunks(7_919) {
        w.write_all(chunk).unwrap();
    }
    w.flush().unwrap();
    let (got, r) = reader.join().unwrap();
    assert!(got == data, "bytes changed in transit");
    r
}

#[test]
fn both_directions_stream_at_once_through_split_writers() {
    let (c, s, _, _) = pair();
    let s = s.transport;
    let cw = c.split_writer().unwrap();
    let sw = s.split_writer().unwrap();
    // Each side writes 1 MiB while the other reads, in both directions at
    // the same time: a half-duplex transport would deadlock here.
    let a = thread::spawn(move || stream(cw, s, 1 << 20));
    let b = thread::spawn(move || stream(sw, c, 1 << 20));
    a.join().unwrap();
    b.join().unwrap();
}

#[test]
fn a_wrong_pinned_key_is_daemon_key_changed() {
    let daemon = identity();
    let other = identity().public();
    let (c, s) = handshake(
        daemon.clone(),
        identity(),
        PinnedKeys::One(other.clone()),
        ConnPolicy::default(),
        ConnPolicy::default(),
    );
    match c.unwrap_err() {
        TlsError::KeyChanged { pinned, presented } => {
            assert_eq!(pinned, other.key_id());
            assert_eq!(presented, daemon.key_id());
            let text = TlsError::KeyChanged { pinned, presented }.to_string();
            assert!(text.contains("daemon key changed"), "{text}");
        }
        e => panic!("expected KeyChanged, got {e:?}"),
    }
    assert!(s.is_err());
}

#[test]
fn during_a_rotation_the_current_and_the_next_key_are_accepted_and_nothing_else() {
    let daemon = identity();
    let a = identity().public();
    let b = identity().public();
    for pin in [
        PinnedKeys::Rotating {
            current: daemon.public(),
            next: a.clone(),
        },
        PinnedKeys::Rotating {
            current: a.clone(),
            next: daemon.public(),
        },
    ] {
        let (c, s) = handshake(
            daemon.clone(),
            identity(),
            pin,
            ConnPolicy::default(),
            ConnPolicy::default(),
        );
        assert_eq!(c.unwrap().peer_key(), daemon.public());
        assert!(s.is_ok());
    }
    let (c, _) = handshake(
        daemon.clone(),
        identity(),
        PinnedKeys::Rotating {
            current: a.clone(),
            next: b,
        },
        ConnPolicy::default(),
        ConnPolicy::default(),
    );
    assert!(matches!(
        c.unwrap_err(),
        TlsError::KeyChanged { pinned, presented }
            if pinned == a.key_id() && presented == daemon.key_id()
    ));
}

#[test]
fn an_unknown_client_key_completes_the_handshake_with_no_rights() {
    // The server knows no device at all: any P-256 key passes TLS and the
    // daemon decides after the handshake (5.1).
    let (c, s, daemon, device) = pair();
    assert_eq!(s.client_key, device.public());
    assert_eq!(c.peer_key(), daemon.public());
    let mut t = s.transport;
    assert_eq!(t.peer_key(), device.public());
    let unpaired = t.peer().clone();
    assert_eq!(
        unpaired,
        PeerInfo {
            kind: PeerKind::Tls,
            admin: false,
            pid: None,
            uid: None,
            bridge_addr: None,
            device: Some(DeviceRef {
                key_id: device.key_id().hex()
            }),
            role_ceiling: Role::ReadOnly,
            scope: crabitty_session_transport::Scope::All,
            account: None,
            account_id: None,
            integrity: None,
        }
    );
    // The client's view of the daemon carries no device and no rights.
    assert!(!c.peer().admin && c.peer().device.is_none());
    // The daemon fills it after its registry lookup.
    let paired = PeerInfo {
        admin: true,
        role_ceiling: Role::ReadWrite,
        bridge_addr: Some("127.0.0.1:1".into()),
        ..unpaired
    };
    t.set_peer(paired.clone());
    assert_eq!(t.peer(), &paired);
}

#[test]
fn exporters_are_equal_on_both_ends_and_distinct_per_label_and_context() {
    let (c, s, _, _) = pair();
    let s = s.transport;
    let handle = s.exporter_handle();
    let mut seen = Vec::new();
    for label in [
        context::exporter::PAIR,
        context::exporter::NOTIFY,
        context::exporter::JOIN,
        context::exporter::ROTATE,
    ] {
        for ctx in [
            None,
            Some(&7u32.to_be_bytes()[..]),
            Some(&8u32.to_be_bytes()[..]),
        ] {
            let a = c.exporter(label, ctx).unwrap();
            let b = s.exporter(label, ctx).unwrap();
            assert_eq!(a, b, "{label} {ctx:?}");
            // The detached handle answers the same from another thread.
            let h = handle.clone();
            let l = label.to_owned();
            let cx = ctx.map(<[u8]>::to_vec);
            let off = thread::spawn(move || h.exporter(&l, cx.as_deref()).unwrap())
                .join()
                .unwrap();
            assert_eq!(off, b);
            assert!(!seen.contains(&a), "{label} {ctx:?} repeats");
            seen.push(a);
        }
    }
    // Another connection derives other values.
    let (c2, _, _, _) = pair();
    assert_ne!(
        c2.exporter(context::exporter::PAIR, None).unwrap(),
        c.exporter(context::exporter::PAIR, None).unwrap()
    );
    // Only the labels of 27.2.2.
    for bad in ["", "pair v2", "notice v1", "sync blob v1"] {
        assert!(matches!(
            c.exporter(bad, None),
            Err(TlsError::Policy("unknown exporter label"))
        ));
    }
}

#[test]
fn keys_are_refreshed_after_a_lowered_byte_threshold() {
    let daemon = identity();
    let low = || ConnPolicy {
        rekey_bytes: 16 << 10,
        ..ConnPolicy::default()
    };
    let (c, s) = handshake(
        daemon.clone(),
        identity(),
        PinnedKeys::One(daemon.public()),
        low(),
        low(),
    );
    let c = c.unwrap();
    let s = s.unwrap().transport;
    let cw = c.split_writer().unwrap();
    let sw = s.split_writer().unwrap();
    // 1 MiB each way at the same time: each end refreshes whenever it has
    // sent or received 16 KiB since its last refresh, so about 64 to 128
    // times (the last crossing may come after the last byte); every record
    // after a refresh is under new keys and still decrypts (`stream` checks
    // every byte).
    let a = thread::spawn(move || stream(cw, s, 1 << 20));
    let b = thread::spawn(move || stream(sw, c, 1 << 20));
    let s = a.join().unwrap();
    let c = b.join().unwrap();
    for end in [c.stats(), s.stats()] {
        assert!((32..=160).contains(&end.key_updates), "{end:?}");
        assert_eq!(end.bytes_sent, 1 << 20);
        assert_eq!(end.bytes_received, 1 << 20);
    }
}

#[test]
fn a_one_way_stream_survives_hundreds_of_refreshes() {
    // rustls ends a connection after 32 key updates in a row without
    // application data in between: an end that only receives must never
    // refresh (policy.rs), and the sender's refreshes ride on its data.
    let daemon = identity();
    let low = || ConnPolicy {
        rekey_bytes: 8 << 10,
        ..ConnPolicy::default()
    };
    let (c, s) = handshake(
        daemon.clone(),
        identity(),
        PinnedKeys::One(daemon.public()),
        low(),
        low(),
    );
    let c = c.unwrap();
    let mut s = stream(c.split_writer().unwrap(), s.unwrap().transport, 2 << 20);
    assert_eq!(s.stats().key_updates, 0);
    // 2 MiB in writes of 7,919 bytes, a refresh before the first write past
    // each 8 KiB: about 130, far beyond rustls's 32.
    assert!(c.stats().key_updates >= 100, "{:?}", c.stats());
    // The receiver answers afterwards, and the sender reads it.
    s.write_all(b"done").unwrap();
    s.flush().unwrap();
    let mut c = c;
    let mut got = [0u8; 4];
    c.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"done");
}

#[test]
fn key_update_counters_and_the_time_threshold() {
    let daemon = identity();
    let clock = FakeClock::new();
    let policy = ConnPolicy {
        rekey_bytes: 4096,
        clock: clock.clone(),
        ..ConnPolicy::default()
    };
    let (c, s) = handshake(
        daemon.clone(),
        identity(),
        PinnedKeys::One(daemon.public()),
        policy.clone(),
        ConnPolicy::default(),
    );
    let mut c = c.unwrap();
    let mut s = s.unwrap().transport;
    let echo = |c: &mut TlsTransport, s: &mut TlsTransport, n: usize| {
        let data = vec![0x5a; n];
        c.write_all(&data).unwrap();
        c.flush().unwrap();
        let mut got = vec![0; n];
        s.read_exact(&mut got).unwrap();
        assert_eq!(got, data);
        s.write_all(&got).unwrap();
        s.flush().unwrap();
        c.read_exact(&mut got).unwrap();
        assert_eq!(got, data);
    };
    for _ in 0..5 {
        echo(&mut c, &mut s, 1000);
    }
    // 5,000 bytes each way, but the check comes before a write: none yet.
    assert_eq!(c.stats().key_updates, 0);
    // Past 4 KiB: the next write refreshes first, once.
    echo(&mut c, &mut s, 1000);
    assert_eq!(c.stats().key_updates, 1);
    // The server keeps the profile's 1 GiB: it never refreshed.
    assert_eq!(s.stats().key_updates, 0);
    // The time threshold (1 h by default) with a moved clock: one refresh
    // on the next write, then none until the next hour.
    clock.advance(TlsProfile::REKEY_AFTER);
    echo(&mut c, &mut s, 10);
    assert_eq!(c.stats().key_updates, 2);
    echo(&mut c, &mut s, 10);
    assert_eq!(c.stats().key_updates, 2);
    assert_eq!(c.stats().bytes_sent, 6_020);
    assert_eq!(c.stats().bytes_received, 6_020);
    assert_eq!(s.stats().bytes_received, 6_020);
}

#[test]
fn the_connection_closes_after_24_hours_by_a_fake_clock() {
    let daemon = identity();
    let clock = FakeClock::new();
    let policy = ConnPolicy {
        clock: clock.clone(),
        ..ConnPolicy::default()
    };
    let (c, s) = handshake(
        daemon.clone(),
        identity(),
        PinnedKeys::One(daemon.public()),
        policy,
        ConnPolicy::default(),
    );
    let mut c = c.unwrap();
    let mut s = s.unwrap().transport;
    assert_eq!(c.lifetime_left(), TlsProfile::MAX_LIFETIME);
    // A second short of 24 hours: still open (the rekey of the hour is
    // all that happens).
    clock.advance(TlsProfile::MAX_LIFETIME - Duration::from_secs(1));
    assert_eq!(c.lifetime_left(), Duration::from_secs(1));
    c.write_all(b"still here").unwrap();
    c.flush().unwrap();
    let mut got = [0u8; 10];
    s.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"still here");
    // At 24 hours the next write fails and closes the connection.
    clock.advance(Duration::from_secs(1));
    assert_eq!(c.lifetime_left(), Duration::ZERO);
    let e = c.write(b"too late").unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    let mut buf = [0u8; 8];
    assert_eq!(c.read(&mut buf).unwrap(), 0);
    assert!(c.write(b"x").is_err());
    // The daemon sees the end of the stream.
    assert_eq!(s.read(&mut buf).unwrap(), 0);
}

#[test]
fn a_read_alone_also_ends_at_the_lifetime() {
    let daemon = identity();
    let clock = FakeClock::new();
    let policy = ConnPolicy {
        clock: clock.clone(),
        ..ConnPolicy::default()
    };
    let (c, s) = handshake(
        daemon.clone(),
        identity(),
        PinnedKeys::One(daemon.public()),
        ConnPolicy::default(),
        policy,
    );
    let mut c = c.unwrap();
    let mut s = s.unwrap().transport;
    clock.advance(TlsProfile::MAX_LIFETIME);
    let mut buf = [0u8; 4];
    // The server's reader closes at once; the client sees the end.
    assert_eq!(s.read(&mut buf).unwrap(), 0);
    assert_eq!(c.read(&mut buf).unwrap(), 0);
}

/// This thread's id under `/proc/self/task`.
#[cfg(target_os = "linux")]
fn my_tid() -> String {
    std::fs::read_link("/proc/thread-self")
        .expect("/proc/thread-self")
        .file_name()
        .expect("a thread id")
        .to_string_lossy()
        .into_owned()
}

/// Whether thread `tid` of this process sleeps in the kernel (state `S`).
#[cfg(target_os = "linux")]
fn sleeping(tid: &str) -> bool {
    std::fs::read_to_string(format!("/proc/self/task/{tid}/stat"))
        .ok()
        .and_then(|s| s.rsplit_once(") ").map(|(_, rest)| rest.starts_with('S')))
        .unwrap_or(false)
}

/// A writer blocked on a full socket (the peer never reads) is woken by
/// the shutdown: its write fails within a deadline. The writer is shown
/// asleep inside the write first (Linux: its thread's state).
#[cfg(target_os = "linux")]
#[test]
fn shutdown_ends_a_write_blocked_on_a_peer_that_never_reads() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (c, s, _, _) = pair();
    let mut w = c.split_writer().unwrap();
    let stop = c.shutdown_handle();
    let inside = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&inside);
    let (tid_tx, tid_rx) = std::sync::mpsc::channel();
    let writer = thread::spawn(move || {
        tid_tx.send(my_tid()).unwrap();
        let chunk = vec![0x5a; 32 << 10];
        loop {
            flag.store(true, Ordering::SeqCst);
            let r = w.write_all(&chunk).and_then(|()| w.flush());
            flag.store(false, Ordering::SeqCst);
            if let Err(e) = r {
                return e;
            }
        }
    });
    let tid = tid_rx.recv().unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    while !(inside.load(Ordering::SeqCst) && sleeping(&tid)) {
        assert!(Instant::now() < until, "the writer never blocked");
        thread::sleep(Duration::from_millis(1));
    }
    let at = Instant::now();
    stop.shutdown();
    let (done_tx, done) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = done_tx.send(writer.join().unwrap());
    });
    let e = done
        .recv_timeout(TIMEOUT)
        .expect("the blocked write returned after the shutdown");
    assert!(at.elapsed() < Duration::from_secs(5), "{:?}", at.elapsed());
    assert_ne!(e.kind(), std::io::ErrorKind::Interrupted);
    // The peer was alive (never read) the whole time.
    drop(s);
    drop(c);
}

#[test]
fn shutdown_ends_a_blocked_read_and_later_writes() {
    let (c, s, _, _) = pair();
    let mut s = s.transport;
    let stop = s.shutdown_handle();
    let reader = thread::spawn(move || {
        let mut buf = [0u8; 16];
        let t0 = Instant::now();
        let n = s.read(&mut buf).unwrap();
        (n, t0.elapsed(), s)
    });
    thread::sleep(Duration::from_millis(100));
    stop.shutdown();
    let (n, waited, s) = reader.join().unwrap();
    assert_eq!(n, 0);
    assert!(waited < Duration::from_secs(5));
    let mut w = s.split_writer().unwrap();
    assert!(w.write(b"x").is_err());
    // Idempotent; the client sees the end of the stream.
    stop.shutdown();
    s.shutdown();
    let mut c = c;
    let mut buf = [0u8; 4];
    assert_eq!(c.read(&mut buf).unwrap(), 0);
}

#[test]
fn a_silent_peer_times_the_handshake_out() {
    // A client that connects and never speaks.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let silent = TcpStream::connect(addr).unwrap();
    let (sock, _) = listener.accept().unwrap();
    let t0 = Instant::now();
    let r = TlsTransport::accept_with(
        Duplex::tcp(sock).unwrap(),
        server_config(identity()).unwrap(),
        PeerKind::Tls,
        Instant::now() + Duration::from_millis(300),
        ConnPolicy::default(),
    );
    assert!(matches!(r, Err(TlsError::Timeout)), "{:?}", r.err());
    assert!(t0.elapsed() < Duration::from_secs(5));
    drop(silent);
    // A server that accepts and never answers.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hold = thread::spawn(move || listener.accept().unwrap());
    let daemon = identity();
    let t0 = Instant::now();
    let r = TlsTransport::connect_with(
        Duplex::tcp(TcpStream::connect(addr).unwrap()).unwrap(),
        client_config(identity(), PinnedKeys::One(daemon.public())).unwrap(),
        PeerKind::Tls,
        Instant::now() + Duration::from_millis(300),
        ConnPolicy::default(),
    );
    assert!(matches!(r, Err(TlsError::Timeout)), "{:?}", r.err());
    assert!(t0.elapsed() < Duration::from_secs(5));
    drop(hold.join());
    // A deadline already past.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let sock = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let r = TlsTransport::connect_with(
        Duplex::tcp(sock).unwrap(),
        client_config(identity(), PinnedKeys::One(daemon.public())).unwrap(),
        PeerKind::Tls,
        Instant::now(),
        ConnPolicy::default(),
    );
    assert!(matches!(r, Err(TlsError::Timeout)));
}

#[test]
fn a_client_hello_over_8_kib_is_refused() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        TlsTransport::accept_with(
            Duplex::tcp(sock).unwrap(),
            server_config(identity()).unwrap(),
            PeerKind::Tls,
            Instant::now() + TIMEOUT,
            ConnPolicy::default(),
        )
        .map(drop)
    });
    // A handshake record announcing 16 KiB of ClientHello, sent slowly:
    // the server stops after 8 KiB without waiting for the rest.
    let mut sock = TcpStream::connect(addr).unwrap();
    sock.write_all(&[22, 3, 1, 0x40, 0x00, 1, 0, 0x3f, 0xfc])
        .unwrap();
    for _ in 0..9 {
        if sock.write_all(&[0u8; 1024]).is_err() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let r = server.join().unwrap();
    assert!(
        matches!(r, Err(TlsError::Policy("ClientHello over 8 KiB"))),
        "{r:?}"
    );
}

#[test]
fn the_fixed_interface_constructors_work_half_duplex() {
    let daemon = identity();
    let device = identity();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let scfg = server_config(daemon.clone()).unwrap();
    let server = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        let mut a = TlsTransport::accept(
            Box::new(sock),
            scfg,
            PeerKind::Broker,
            Instant::now() + TIMEOUT,
        )
        .unwrap();
        let mut q = [0u8; 5];
        a.transport.read_exact(&mut q).unwrap();
        a.transport.write_all(b"answer").unwrap();
        a.transport.flush().unwrap();
        (a.client_key, a.transport.peer().kind)
    });
    let mut c = TlsTransport::connect(
        Box::new(TcpStream::connect(addr).unwrap()),
        client_config(device.clone(), PinnedKeys::One(daemon.public())).unwrap(),
        PeerKind::Broker,
        Instant::now() + TIMEOUT,
    )
    .unwrap();
    c.write_all(b"query").unwrap();
    c.flush().unwrap();
    let mut a = [0u8; 6];
    c.read_exact(&mut a).unwrap();
    assert_eq!(&a, b"answer");
    let (key, kind) = server.join().unwrap();
    assert_eq!(key, device.public());
    assert_eq!(kind, PeerKind::Broker);
    let n = c.negotiated().unwrap();
    assert_eq!(n.group, TlsProfile::GROUP);
    assert!(TlsProfile::CIPHER_SUITES.contains(&n.suite));
}

#[test]
fn debug_and_errors_carry_no_secrets() {
    let (c, s, _, device) = pair();
    let exp = c.exporter(context::exporter::PAIR, None).unwrap();
    let hex: String = exp.iter().map(|b| format!("{b:02x}")).collect();
    let text = format!(
        "{c:?} {:?} {:?} {:?}",
        s.transport,
        c.exporter_handle(),
        c.negotiated()
    );
    assert!(!text.contains(&hex));
    assert!(!text.contains(&format!("{:?}", &exp[..8]).trim_end_matches(']').to_owned()));
    assert!(text.contains(&device.key_id().hex()), "{text}");
}
