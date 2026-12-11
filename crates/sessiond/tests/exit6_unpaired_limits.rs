//! Exit test 12, `exit_unpaired_limits` (supporter-services spec 23.5):
//! the handshake and unpaired rate limits, the ClientHello size cap, the
//! failure summary in the access log with no per-event records; plus the
//! unpaired path continuing as an attach connection through the daemon's
//! real connection layer, the bound on a device key's live connections,
//! and every descriptor closed after a storm of bad
//! clients. Loopback only (127.0.0.1, ports the OS picks). Most tests run
//! a listener over the listener's fake registry
//! (`listen::testkit::FakeDevices`) and a held clock for the rate
//! buckets, to count precisely whatever the machine's speed;
//! `the_daemons_wired_listener_limits_and_logs_one_summary` runs the same
//! limits against the daemon's own wired listener (`TestOptions.
//! tls_listen`: its device registry and its access-log file).
//!
//! The tests share one process-wide count of open descriptors, so they run
//! one at a time.

#![cfg(unix)]

use std::io::Write as _;
use std::net::TcpStream;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crabitty_session_proto::msg::{ClientKind, ControlMsg};
use crabitty_session_transport::{Role, Transport as _};
use crabitty_sessiond::conn::StreamServer;
use crabitty_sessiond::listen::testkit::{
    Deadline, FakeDevices, client_hello, closed_within, frame, identity, pair_request,
    read_control, send, tls_client, wait_until,
};
use crabitty_sessiond::listen::{ActorSink, Listen, ListenConfig, ListenDeps, NetLimits};
use crabitty_sessiond::msg::{AccessAction, AccessRecord};
use crabitty_sessiond::testing::{TestDaemon, TestOptions};

const T: Duration = Duration::from_secs(10);

fn serial() -> MutexGuard<'static, ()> {
    static M: Mutex<()> = Mutex::new(());
    M.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The listener's clock for its rate buckets, held still: time passes
/// for them only when a test moves it, so a slow machine gives no token
/// back during a test.
#[derive(Clone)]
struct Clock(Arc<Mutex<Instant>>);

impl Clock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn advance(&self, by: Duration) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) += by;
    }
}

struct Rig {
    _daemon: TestDaemon,
    listen: Listen,
    key: Arc<crabitty_crypto::Identity>,
    devices: Arc<FakeDevices>,
    records: Arc<Mutex<Vec<AccessRecord>>>,
    addr: std::net::SocketAddr,
    clock: Clock,
}

fn rig(limits: NetLimits) -> Rig {
    let daemon = TestDaemon::start_with(TestOptions {
        scripted: true,
        listen: false,
        ..TestOptions::default()
    })
    .expect("test daemon");
    let key = identity();
    let devices = FakeDevices::accepting();
    let records = Arc::new(Mutex::new(Vec::new()));
    let r = Arc::clone(&records);
    let clock = Clock(Arc::new(Mutex::new(Instant::now())));
    let held = clock.clone();
    let listen = Listen::new(ListenDeps {
        daemon_key: key.clone(),
        devices: devices.clone(),
        sink: Arc::new(ActorSink {
            handle: daemon.handle().clone(),
            server: Arc::new(StreamServer::new(16)),
        }),
        access: Some(Arc::new(move |a| {
            r.lock().unwrap_or_else(PoisonError::into_inner).push(a);
        })),
        alert: None,
        log: Arc::new(|_: &str| {}),
        limits,
        clock: Arc::new(move || held.now()),
    })
    .expect("listener");
    listen
        .reconfigure(&ListenConfig {
            address: Some("127.0.0.1:0".parse().expect("address")),
            allow_public: false,
        })
        .expect("listening");
    let addr = listen.local_addr().expect("bound");
    Rig {
        _daemon: daemon,
        listen,
        key,
        devices,
        records,
        addr,
        clock,
    }
}

/// What the listener shows now, for a failure message: its counters, its
/// live connections and handshakes, and the time since `start`.
fn seen(rig: &Rig, start: Instant) -> String {
    format!(
        "counters {:?}, {} live connections, {} handshakes running, {:?} since the test began",
        rig.listen.counters(),
        rig.listen.live_connections(),
        rig.listen.handshakes_running(),
        start.elapsed()
    )
}

impl Rig {
    fn client(
        &self,
        dev: &Arc<crabitty_crypto::Identity>,
    ) -> Result<crabitty_session_tls::TlsTransport, crabitty_session_tls::TlsError> {
        tls_client(self.addr, dev.clone(), self.key.public())
    }

    /// A device key the registry knows.
    fn paired(&self) -> Arc<crabitty_crypto::Identity> {
        let d = identity();
        self.devices.add(&d.public(), Role::ReadWrite, false);
        d
    }

    /// `n` handshakes from this source, each with a new paired key, all
    /// accepted.
    fn handshakes_pass(&self, n: usize, what: &str, start: Instant) {
        for i in 1..=n {
            let c = self.client(&self.paired());
            assert!(
                c.is_ok(),
                "{what}: handshake {i} of {n} failed: {:?}; {}",
                c.err(),
                seen(self, start)
            );
        }
    }

    /// One more handshake from this source, refused by the rate limit:
    /// the rate-limited count becomes `count`.
    fn handshake_refused(&self, count: u64, what: &str, start: Instant) {
        let c = self.client(&self.paired());
        assert!(
            c.is_err(),
            "{what}: the handshake succeeded; {}",
            seen(self, start)
        );
        let err = c.err();
        assert!(
            wait_until(T, || self.listen.counters().rate_limited == count),
            "{what}: refused ({err:?}), but the rate-limited count is not {count}; {}",
            seen(self, start)
        );
    }
}

#[test]
fn handshakes_per_source_follow_the_spec_burst() {
    // Broken, this shows a source given more (or fewer) than 20 handshakes
    // at once or more than 10 a minute after them, or a refusal the
    // listener does not count once.
    let _s = serial();
    let rig = rig(NetLimits::default());
    let start = Instant::now();
    // 6.3: per source address 10 a minute, burst 20. The listener's clock
    // stands still unless moved here, so the machine's speed gives no
    // token back. A new key for every connection: the per-device bound
    // (8 live connections) counts a closed connection until the daemon
    // has noticed its close, and is not what this test is about.
    rig.handshakes_pass(20, "the burst", start);
    rig.handshake_refused(1, "the 21st within the minute", start);
    rig.clock.advance(Duration::from_millis(5_900));
    rig.handshake_refused(2, "5.9 s after the burst", start);
    rig.clock.advance(Duration::from_millis(100));
    rig.handshakes_pass(1, "6 s after the burst: one token back", start);
    rig.handshake_refused(3, "right after it", start);
    // Ten idle minutes give the burst back, and no more than the burst.
    rig.clock.advance(Duration::from_secs(600));
    rig.handshakes_pass(20, "after ten idle minutes", start);
    rig.handshake_refused(4, "the 21st after ten idle minutes", start);
}

#[test]
fn a_device_key_holds_at_most_8_live_connections() {
    // Broken, this shows a device holding a ninth connection through the
    // daemon's connection layer, the ninth's close not counted as
    // rate-limited, or a place that does not come back when a connection
    // ends.
    let _s = serial();
    let rig = rig(NetLimits::default());
    let start = Instant::now();
    let dev = rig.paired();
    let mut held = Vec::new();
    for i in 1..=8 {
        let mut c = rig.client(&dev).expect("handshake");
        let d = Deadline::arm(c.shutdown_handle(), T);
        send(&mut c, &frame(client_hello(ClientKind::Mobile))).expect("hello");
        let got = read_control(&mut c);
        assert!(
            matches!(got, Some(ControlMsg::ServerHello { .. })),
            "connection {i} of the device: {got:?}; {}",
            seen(&rig, start)
        );
        held.push((c, d));
    }
    // The ninth passes its handshake, then the listener closes it.
    let mut ninth = rig.client(&dev).expect("the ninth's handshake");
    let _d = Deadline::arm(ninth.shutdown_handle(), T);
    let _ = send(&mut ninth, &frame(client_hello(ClientKind::Mobile)));
    let got = read_control(&mut ninth);
    assert_eq!(
        got,
        None,
        "the ninth live connection; {}",
        seen(&rig, start)
    );
    assert!(
        wait_until(T, || rig.listen.counters().rate_limited == 1),
        "the ninth is counted as rate-limited; {}",
        seen(&rig, start)
    );
    // One ends; once the daemon has noticed, its place is free again.
    drop(held.pop());
    assert!(
        wait_until(T, || rig.listen.live_connections() == 7),
        "one of eight closed; {}",
        seen(&rig, start)
    );
    let mut again = rig.client(&dev).expect("handshake");
    let _d2 = Deadline::arm(again.shutdown_handle(), T);
    send(&mut again, &frame(client_hello(ClientKind::Mobile))).expect("hello");
    let got = read_control(&mut again);
    assert!(
        matches!(got, Some(ControlMsg::ServerHello { .. })),
        "the place came back: {got:?}; {}",
        seen(&rig, start)
    );
    assert_eq!(
        rig.listen.counters().rate_limited,
        1,
        "{}",
        seen(&rig, start)
    );
}

#[test]
fn unpaired_connections_follow_the_spec_limits() {
    let _s = serial();
    let rig = rig(NetLimits::default());
    let start = Instant::now();
    // 6.3: per source 5 unpaired a minute; each may send only PairRequest.
    for i in 0..5 {
        let mut c = rig.client(&identity()).expect("handshake");
        let _d = Deadline::arm(c.shutdown_handle(), T);
        send(&mut c, &frame(client_hello(ClientKind::Mobile))).expect("hello");
        assert!(
            matches!(read_control(&mut c), Some(ControlMsg::ServerHello { .. })),
            "unpaired {i}"
        );
        send(&mut c, &frame(ControlMsg::DevicesList)).expect("request");
        assert!(
            matches!(
                read_control(&mut c),
                Some(ControlMsg::Error {
                    code: crabitty_session_proto::msg::ErrorCode::Forbidden,
                    ..
                })
            ),
            "refused: not paired"
        );
        assert_eq!(read_control(&mut c), None, "only PairRequest");
    }
    let mut c = rig.client(&identity()).expect("handshake");
    let _d = Deadline::arm(c.shutdown_handle(), T);
    let _ = send(&mut c, &frame(client_hello(ClientKind::Mobile)));
    assert_eq!(
        read_control(&mut c),
        None,
        "the sixth unpaired in a minute; {}",
        seen(&rig, start)
    );
    assert!(
        wait_until(T, || {
            let k = rig.listen.counters();
            k.rate_limited == 1 && k.unpaired_closed == 6
        }),
        "one refused, six closed unpaired; {}",
        seen(&rig, start)
    );
    // 12 s on the held clock: one unpaired connection more.
    rig.clock.advance(Duration::from_secs(12));
    let mut c = rig.client(&identity()).expect("handshake");
    let _d = Deadline::arm(c.shutdown_handle(), T);
    send(&mut c, &frame(client_hello(ClientKind::Mobile))).expect("hello");
    let got = read_control(&mut c);
    assert!(
        matches!(got, Some(ControlMsg::ServerHello { .. })),
        "12 s later: {got:?}; {}",
        seen(&rig, start)
    );
    assert_eq!(
        rig.listen.counters().rate_limited,
        1,
        "{}",
        seen(&rig, start)
    );
    assert!(rig.devices.seen().is_empty());
}

#[test]
fn a_paired_device_goes_on_as_an_attach_connection() {
    let _s = serial();
    let rig = rig(NetLimits::default());
    let mut c = rig.client(&identity()).expect("handshake");
    let _d = Deadline::arm(c.shutdown_handle(), T);
    send(&mut c, &frame(client_hello(ClientKind::Mobile))).expect("hello");
    assert!(matches!(
        read_control(&mut c),
        Some(ControlMsg::ServerHello { .. })
    ));
    send(&mut c, &frame(pair_request())).expect("pair");
    assert!(matches!(
        read_control(&mut c),
        Some(ControlMsg::Paired { .. })
    ));
    // The daemon's connection layer serves it now (no second ServerHello).
    send(&mut c, &frame(ControlMsg::Ping { nonce: 77 })).expect("ping");
    let mut got = None;
    for _ in 0..8 {
        match read_control(&mut c) {
            Some(ControlMsg::Pong { nonce }) => {
                got = Some(nonce);
                break;
            }
            Some(ControlMsg::ServerHello { .. }) => panic!("a second ServerHello"),
            Some(_) => {}
            None => break,
        }
    }
    assert_eq!(got, Some(77));
}

#[test]
fn a_client_hello_over_8_kib_closes() {
    let _s = serial();
    // A handshake deadline far beyond the wait below: a close within the
    // wait comes from the 8 KiB cap, not from the deadline.
    let rig = rig(NetLimits {
        handshake_timeout: Duration::from_secs(120),
        ..NetLimits::default()
    });
    let start = Instant::now();
    let mut sock = TcpStream::connect(rig.addr).expect("connect");
    sock.set_read_timeout(Some(T)).expect("timeout");
    sock.write_all(&[22, 3, 1, 0x40, 0x00, 1, 0, 0x3f, 0xfc])
        .expect("record header");
    for _ in 0..9 {
        if sock.write_all(&[0u8; 1024]).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(closed_within(sock, T));
    assert!(
        start.elapsed() < T,
        "closed by the cap, long before the 120 s handshake deadline"
    );
    assert!(
        wait_until(T, || rig.listen.counters().auth_failures == 1),
        "{:?}",
        rig.listen.counters()
    );
}

/// Exit test 12 against the daemon's wired listener: its registry, its
/// limits and its access-log file (`<state>/sessiond/access.log`).
#[test]
fn the_daemons_wired_listener_limits_and_logs_one_summary() {
    let _s = serial();
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        tls_listen: Some("127.0.0.1:0".parse().expect("address")),
        net_limits: Some(NetLimits {
            summary_every: Duration::from_millis(500),
            ..NetLimits::default()
        }),
        ..TestOptions::default()
    })
    .expect("test daemon");
    let addr = td.tls_addr().expect("listener");
    let listen = td.tls_listener_ref().expect("listener");
    // 6.3: 20 handshakes from one source (each fails: no TLS), then the
    // rate limit.
    for _ in 0..25 {
        let s = TcpStream::connect(addr).expect("connect");
        drop(s);
    }
    assert!(
        wait_until(T, || {
            let k = listen.counters();
            k.auth_failures == 20 && k.rate_limited == 5
        }),
        "{:?}",
        listen.counters()
    );
    let log = td
        .state_dir()
        .join(crabitty_sessiond::persist::SESSIOND_DIR)
        .join("access.log");
    let summaries = || {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("auth_failure_summary"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert!(wait_until(T, || !summaries().is_empty()));
    // Two more summary intervals: still one record (no per-event records,
    // and no summary while nothing failed).
    std::thread::sleep(Duration::from_millis(1200));
    let s = summaries();
    assert_eq!(s.len(), 1, "{s:?}");
    assert!(s[0].contains("20 failed authentications"), "{}", s[0]);
    assert!(s[0].contains("5 rate-limited"), "{}", s[0]);
}

#[test]
fn failures_reach_the_access_log_as_one_summary() {
    let _s = serial();
    let rig = rig(NetLimits {
        summary_every: Duration::from_millis(500),
        ..NetLimits::default()
    });
    // Failed handshakes, then more than the burst: rate-limited.
    for _ in 0..25 {
        let s = TcpStream::connect(rig.addr).expect("connect");
        s.set_read_timeout(Some(T)).expect("timeout");
        drop(s);
    }
    assert!(
        wait_until(T, || {
            let k = rig.listen.counters();
            k.auth_failures == 20 && k.rate_limited == 5
        }),
        "{:?}",
        rig.listen.counters()
    );
    assert!(wait_until(T, || !rig.records.lock().unwrap().is_empty()));
    std::thread::sleep(Duration::from_millis(1200));
    let recs = rig.records.lock().unwrap().clone();
    assert_eq!(recs.len(), 1, "one summary, no per-event records: {recs:?}");
    assert_eq!(recs[0].action, AccessAction::AuthFailureSummary);
    assert_eq!(recs[0].bridge_addr, None);
    let d = recs[0].detail.as_deref().expect("detail");
    assert!(d.contains("20 failed authentications"), "{d}");
    assert!(d.contains("5 rate-limited"), "{d}");
}

#[cfg(target_os = "linux")]
fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").map_or(0, Iterator::count)
}

#[cfg(target_os = "linux")]
#[test]
fn every_descriptor_is_closed_after_a_storm_of_bad_clients() {
    let _s = serial();
    let rig = rig(NetLimits {
        handshake_timeout: Duration::from_millis(700),
        unpaired_lifetime: Duration::from_millis(700),
        per_addr_handshakes: crabitty_sessiond::listen::Rate {
            per_minute: 600,
            burst: 200,
        },
        global_handshakes: crabitty_sessiond::listen::Rate {
            per_minute: 600,
            burst: 200,
        },
        per_addr_unpaired: crabitty_sessiond::listen::Rate {
            per_minute: 600,
            burst: 200,
        },
        ..NetLimits::default()
    });
    // Warm up (lazy threads and state of the TLS stack), then count.
    let dev = identity();
    rig.devices.add(&dev.public(), Role::ReadWrite, false);
    drop(rig.client(&dev).expect("warm-up"));
    assert!(wait_until(T, || rig.listen.live_connections() == 0));
    let before = open_fds();
    let mut held = Vec::new();
    // Connect and close at once.
    for _ in 0..40 {
        drop(TcpStream::connect(rig.addr).expect("connect"));
    }
    // Garbage instead of a ClientHello.
    for _ in 0..10 {
        let mut s = TcpStream::connect(rig.addr).expect("connect");
        let _ = s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
        held.push(s);
    }
    // Silent (held open past the handshake deadline).
    for _ in 0..10 {
        held.push(TcpStream::connect(rig.addr).expect("connect"));
    }
    // Oversize ClientHellos.
    for _ in 0..5 {
        let mut s = TcpStream::connect(rig.addr).expect("connect");
        let _ = s.write_all(&[22, 3, 1, 0x40, 0x00, 1, 0, 0x3f, 0xfc]);
        let _ = s.write_all(&[0u8; 9 * 1024]);
        held.push(s);
    }
    // Unpaired: silent, a wrong message, a hello only.
    let mut tls = Vec::new();
    for i in 0..9 {
        let Ok(mut c) = rig.client(&identity()) else {
            continue;
        };
        match i % 3 {
            0 => {}
            1 => {
                let _ = send(&mut c, &frame(client_hello(ClientKind::Mobile)));
                let _ = send(&mut c, &frame(ControlMsg::Ping { nonce: 1 }));
            }
            _ => {
                let _ = send(&mut c, &frame(client_hello(ClientKind::Mobile)));
            }
        }
        tls.push(c);
    }
    // Everything the daemon held is closed by its deadlines.
    assert!(wait_until(Duration::from_secs(15), || {
        rig.listen.handshakes_running() == 0 && rig.listen.live_connections() == 0
    }));
    drop(held);
    drop(tls);
    let ok = wait_until(Duration::from_secs(15), || open_fds() <= before);
    assert!(ok, "descriptors: {} before, {} after", before, open_fds());
    let k = rig.listen.counters();
    assert!(k.auth_failures >= 65, "{k:?}");
    assert_eq!(k.unpaired_closed, 9, "{k:?}");
}
