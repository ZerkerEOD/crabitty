//! The Windows transport end to end (spec 10.2, 21: "named-pipe IPC
//! between two processes" on Windows CI). Each test uses its own pipe
//! name (the session's real endpoint is never touched).

#![cfg(windows)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crabitty_ipc::{
    HELLO_TIMEOUT, InstanceRequest, IpcError, Listener, OpenRequest, OsBytes, Request, Response,
    connect_at,
};

const APP: &str = "9.9.9-test";

fn pipe_name(tag: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    PathBuf::from(format!(
        r"\\.\pipe\ipc-test-{}-{}-{tag}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ))
}

fn request() -> Request {
    Request::Open(OpenRequest {
        command: vec![OsBytes::from_os_str("cmd.exe".as_ref())],
        working_directory: Some(OsBytes::from_os_str(std::env::temp_dir().as_os_str())),
        profile: Some("pwsh".into()),
        as_tab: Some(true),
        activation_token: None,
    })
}

type Shared = Arc<Mutex<Option<crabitty_ipc::Server>>>;

fn serve(listener: Listener) -> (Shared, std::thread::JoinHandle<()>) {
    serve_slow(listener, Duration::ZERO)
}

/// As [`serve`], with a UI thread that is busy for `busy` before it
/// answers a request.
fn serve_slow(listener: Listener, busy: Duration) -> (Shared, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel::<()>();
    let tx = Mutex::new(tx);
    let server = Arc::new(Mutex::new(Some(
        listener
            .serve(APP, move || {
                let _ = tx.lock().unwrap().send(());
            })
            .unwrap(),
    )));
    let s2 = Arc::clone(&server);
    let ui = std::thread::spawn(move || {
        while rx.recv().is_ok() {
            let guard = s2.lock().unwrap();
            let Some(s) = guard.as_ref() else { break };
            while let Some(i) = s.try_next() {
                assert!(matches!(i.request, InstanceRequest::Open(_)));
                std::thread::sleep(busy);
                i.reply(Response::Done);
            }
        }
    });
    (server, ui)
}

#[test]
fn round_trip_second_bind_and_shutdown() {
    let name = pipe_name("rt");
    let listener = Listener::bind_at(&name).expect("bind");
    assert!(matches!(
        Listener::bind_at(&name),
        Err(IpcError::InstanceRunning)
    ));
    let (server, ui) = serve(listener);
    for _ in 0..3 {
        let t = Instant::now();
        assert_eq!(connect_at(&name, &request(), APP).unwrap(), Response::Done);
        assert!(t.elapsed() < Duration::from_millis(400));
    }
    assert!(matches!(
        connect_at(&name, &request(), "0.0.1-other"),
        Err(IpcError::Incompatible)
    ));
    let taken = server.lock().unwrap().take();
    taken.unwrap().shutdown();
    let _ = ui.join();
    // Connection threads close their instances right after their client
    // hung up; then the name is gone.
    let t = Instant::now();
    loop {
        match connect_at(&name, &request(), APP) {
            Err(IpcError::NoInstance) => break,
            r if t.elapsed() > Duration::from_secs(2) => panic!("still reachable: {r:?}"),
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Broken, this shows a second launch told "not confirmed in time" (and
/// ending with a failure) because the app was busy for a third of a second
/// when the request came.
#[test]
fn a_ui_that_is_busy_for_a_moment_still_confirms() {
    let name = pipe_name("busy");
    let listener = Listener::bind_at(&name).expect("bind");
    let (server, ui) = serve_slow(listener, Duration::from_millis(300));
    let t = Instant::now();
    assert_eq!(connect_at(&name, &request(), APP).unwrap(), Response::Done);
    assert!(
        t.elapsed() >= Duration::from_millis(300),
        "{:?}",
        t.elapsed()
    );
    let taken = server.lock().unwrap().take();
    taken.unwrap().shutdown();
    let _ = ui.join();
}

#[test]
fn an_unserved_pipe_is_unresponsive_within_the_hello_timeout() {
    let name = pipe_name("stuck");
    let _listener = Listener::bind_at(&name).unwrap();
    let t = Instant::now();
    let r = connect_at(&name, &request(), APP);
    assert!(matches!(r, Err(IpcError::Unresponsive)), "{r:?}");
    assert!(t.elapsed() < HELLO_TIMEOUT + Duration::from_millis(500));
}

#[test]
fn no_pipe_is_no_instance() {
    assert!(matches!(
        connect_at(&pipe_name("none"), &request(), APP),
        Err(IpcError::NoInstance)
    ));
}

/// Prints what the identity check sees on this machine (CI runs it with
/// `--nocapture`): the endpoint, and whether a client can reach a server
/// of the same identity. Elevated versus non-elevated is on the owner's
/// checklist (spec 22.3).
#[test]
fn observes_identity_and_endpoint() {
    let e = crabitty_ipc::endpoint().unwrap();
    println!("OBSERVED: endpoint {}", e.display());
    let name = pipe_name("ident");
    let listener = Listener::bind_at(&name).expect("bind");
    let (server, ui) = serve(listener);
    let r = connect_at(&name, &request(), APP);
    println!("OBSERVED: same-identity connect -> {r:?}");
    assert_eq!(r.unwrap(), Response::Done);
    let taken = server.lock().unwrap().take();
    taken.unwrap().shutdown();
    let _ = ui.join();
}

#[test]
fn the_session_endpoint_names_this_user() {
    let e = crabitty_ipc::endpoint().unwrap();
    let s = e.to_string_lossy();
    assert!(s.starts_with(r"\\.\pipe\"), "{s}");
    assert!(s.contains("-instance-S-1-"), "{s}");
}
