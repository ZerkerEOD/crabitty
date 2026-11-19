//! A shutdown wakes a writer blocked on a full socket (spec 5.2, 8.2): the
//! client's data socket (`connect_client` and `duplex`) to a broker that
//! upgrades it and then never reads, over plain `ws` (the TCP branch) and
//! over the outer `wss` TLS. The writer is shown blocked in the kernel
//! (Linux: the thread sleeps inside the write) before the shutdown; the
//! write then fails within a deadline.

#![cfg(target_os = "linux")]

mod support;

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use crabitty_broker_client::{AddressPolicy, Ticket, connect_client, duplex};
use crabitty_crypto::Identity;
use support::{FakeBroker, Script, TestCa, WAIT, now_ms};

/// This thread's id under `/proc/self/task`.
fn my_tid() -> String {
    std::fs::read_link("/proc/thread-self")
        .expect("/proc/thread-self")
        .file_name()
        .expect("a thread id")
        .to_string_lossy()
        .into_owned()
}

/// Whether thread `tid` of this process sleeps in the kernel (state `S`).
fn sleeping(tid: &str) -> bool {
    std::fs::read_to_string(format!("/proc/self/task/{tid}/stat"))
        .ok()
        .and_then(|s| s.rsplit_once(") ").map(|(_, rest)| rest.starts_with('S')))
        .unwrap_or(false)
}

/// Writes into `w` on a thread of its own until a write fails; returns
/// once that thread sleeps inside a write (blocked on the full socket),
/// with the receiver of the failure.
fn blocked_writer(mut w: Box<dyn Write + Send>) -> Receiver<io::Error> {
    let inside = Arc::new(AtomicBool::new(false));
    let (tid_tx, tid_rx) = mpsc::channel();
    let (tx, rx) = mpsc::channel();
    let flag = Arc::clone(&inside);
    thread::spawn(move || {
        tid_tx.send(my_tid()).unwrap();
        let chunk = vec![0x5a; 32 << 10];
        loop {
            flag.store(true, Ordering::SeqCst);
            let r = w.write_all(&chunk).and_then(|()| w.flush());
            flag.store(false, Ordering::SeqCst);
            if let Err(e) = r {
                let _ = tx.send(e);
                return;
            }
        }
    });
    let tid = tid_rx.recv().unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    while !(inside.load(Ordering::SeqCst) && sleeping(&tid)) {
        assert!(Instant::now() < until, "the writer never blocked");
        thread::sleep(Duration::from_millis(1));
    }
    rx
}

fn stalled_broker(ca: Option<&TestCa>) -> FakeBroker {
    FakeBroker::start(
        ca.map(TestCa::server_config),
        Script {
            stall_clients: true,
            ..Script::default()
        },
    )
}

fn shutdown_wakes_the_blocked_writer(b: &FakeBroker, policy: &AddressPolicy) {
    let id = Identity::generate().unwrap();
    let rid = [7; 16];
    let t = Ticket::sign(&id, 0, rid, now_ms() + 60_000).unwrap();
    let ws = connect_client(&b.url(), rid, &t, policy, Instant::now() + WAIT).expect("upgraded");
    let d = duplex(ws).expect("halves");
    let failed = blocked_writer(d.writer);
    let at = Instant::now();
    d.shutdown.shutdown();
    let e = failed
        .recv_timeout(WAIT)
        .expect("the blocked write returned after the shutdown");
    assert!(at.elapsed() < Duration::from_secs(5), "{:?}", at.elapsed());
    assert_ne!(e.kind(), io::ErrorKind::Interrupted);
}

#[test]
fn a_shutdown_wakes_a_writer_blocked_on_a_plain_ws_data_socket() {
    let b = stalled_broker(None);
    let policy = AddressPolicy {
        allow_plain_private: true,
        ..AddressPolicy::default()
    };
    shutdown_wakes_the_blocked_writer(&b, &policy);
}

#[test]
fn a_shutdown_wakes_a_writer_blocked_on_a_wss_data_socket() {
    let ca = TestCa::new();
    let b = stalled_broker(Some(&ca));
    shutdown_wakes_the_blocked_writer(&b, &ca.policy());
}
