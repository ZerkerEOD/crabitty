//! The Unix transport end to end (spec 10.2 to 10.5, 21): real sockets in
//! a private runtime directory made for each test (never the session's
//! `XDG_RUNTIME_DIR`), servers in this process and in child processes
//! (this test binary re-executed with `IPC_TEST_ROLE`). Written to run
//! unchanged on Linux and macOS; only Linux has run it so far.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_ipc::{
    ClientHello, HELLO_TIMEOUT, InstanceRequest, IpcError, Listener, MAX_FRAME_BYTES, OpenRequest,
    OsBytes, PROTOCOL_VERSION, Request, Response, ServerHello, connect_at, endpoint_from,
    read_frame, write_frame,
};

const APP: &str = "9.9.9-test";

/// A private runtime directory (0700) and the endpoint inside it.
struct Runtime {
    dir: PathBuf,
    endpoint: PathBuf,
}

impl Runtime {
    fn new(name: &str) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        // Under /tmp itself: a socket address holds at most 107 bytes (103
        // on macOS).
        let dir = Path::new("/tmp").join(format!(
            "ipc-t-{}-{}-{name}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .expect("runtime dir");
        let endpoint = endpoint_in(&dir);
        Self { dir, endpoint }
    }

    fn endpoint_dir(&self) -> &Path {
        self.endpoint.parent().unwrap()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ =
            std::fs::set_permissions(self.endpoint_dir(), std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn endpoint_in(runtime: &Path) -> PathBuf {
    let runtime = runtime.as_os_str().to_owned();
    endpoint_from(&move |k| match k {
        "XDG_RUNTIME_DIR" => Some(runtime.clone()),
        "WAYLAND_DISPLAY" => Some(OsString::from("wayland-test")),
        _ => None,
    })
    .expect("endpoint")
}

fn open_request() -> Request {
    Request::Open(OpenRequest {
        command: vec![OsBytes(b"htop".to_vec()), OsBytes(b"-d 10".to_vec())],
        working_directory: Some(OsBytes(b"/".to_vec())),
        profile: Some("fish".into()),
        as_tab: Some(true),
        activation_token: Some("token-42".into()),
    })
}

/// A server whose "UI thread" answers each request with `answer` and
/// records it.
type Seen = Arc<Mutex<Vec<(InstanceRequest, Option<u32>)>>>;

struct TestServer {
    server: Arc<Mutex<Option<crabitty_ipc::Server>>>,
    seen: Seen,
    ui: Option<std::thread::JoinHandle<()>>,
}

impl TestServer {
    fn start(listener: Listener, answer: Option<Response>) -> Self {
        Self::start_slow(listener, answer, Duration::ZERO)
    }

    /// As [`TestServer::start`], with a UI thread that is busy for `busy`
    /// before it answers a request.
    fn start_slow(listener: Listener, answer: Option<Response>, busy: Duration) -> Self {
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let wake_tx = Mutex::new(wake_tx);
        let server = listener
            .serve(APP, move || {
                let _ = wake_tx.lock().unwrap().send(());
            })
            .expect("serve");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let server = Arc::new(Mutex::new(Some(server)));
        let (s2, seen2) = (Arc::clone(&server), Arc::clone(&seen));
        let ui = std::thread::spawn(move || {
            // Ends when the wake function (owned by the accept thread) is
            // dropped at shutdown.
            while wake_rx.recv().is_ok() {
                let guard = s2.lock().unwrap();
                let Some(server) = guard.as_ref() else { break };
                while let Some(incoming) = server.try_next() {
                    seen2
                        .lock()
                        .unwrap()
                        .push((incoming.request.clone(), incoming.peer_pid));
                    std::thread::sleep(busy);
                    match &answer {
                        Some(r) => incoming.reply(r.clone()),
                        // Never answer (but keep the request alive).
                        None => std::mem::forget(incoming),
                    }
                }
            }
        });
        Self {
            server,
            seen,
            ui: Some(ui),
        }
    }

    fn requests(&self) -> Vec<(InstanceRequest, Option<u32>)> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let s = self.server.lock().unwrap().take();
        if let Some(s) = s {
            s.shutdown();
        }
        if let Some(ui) = self.ui.take() {
            let _ = ui.join();
        }
    }
}

#[test]
fn open_request_reaches_the_ui_thread_and_done_comes_back() {
    let rt = Runtime::new("open");
    let server = TestServer::start(
        Listener::bind_at(&rt.endpoint).expect("bind"),
        Some(Response::Done),
    );
    let t = Instant::now();
    let r = connect_at(&rt.endpoint, &open_request(), APP).expect("connect");
    assert_eq!(r, Response::Done);
    assert!(
        t.elapsed() < Duration::from_millis(400),
        "{:?}",
        t.elapsed()
    );
    let seen = server.requests();
    assert_eq!(seen.len(), 1);
    let (InstanceRequest::Open(w), pid) = &seen[0] else {
        panic!("{seen:?}")
    };
    assert_eq!(*pid, Some(std::process::id()), "the peer's pid");
    assert_eq!(w.command, [OsString::from("htop"), "-d 10".into()]);
    assert_eq!(w.working_directory.as_deref(), Some(Path::new("/")));
    assert_eq!(w.profile.as_deref(), Some("fish"));
    assert_eq!(w.as_tab, Some(true));
    assert_eq!(w.activation_token.as_deref(), Some("token-42"));

    let r = connect_at(
        &rt.endpoint,
        &Request::Activate {
            activation_token: None,
        },
        APP,
    )
    .unwrap();
    assert_eq!(r, Response::Done);
    assert_eq!(server.requests().len(), 2);
}

#[test]
fn directory_and_socket_are_private() {
    use std::os::unix::fs::MetadataExt as _;
    let rt = Runtime::new("modes");
    let listener = Listener::bind_at(&rt.endpoint).expect("bind");
    let dir = std::fs::symlink_metadata(rt.endpoint_dir()).unwrap();
    assert!(dir.is_dir());
    assert_eq!(dir.mode() & 0o777, 0o700);
    let lock = std::fs::metadata(rt.endpoint.with_extension("lock")).unwrap();
    assert_eq!(lock.mode() & 0o077, 0, "lock file private");
    drop(listener);
}

#[test]
fn a_shared_endpoint_directory_is_refused_by_both_sides() {
    let rt = Runtime::new("mode755");
    std::fs::DirBuilder::new()
        .mode(0o755)
        .create(rt.endpoint_dir())
        .unwrap();
    std::fs::set_permissions(rt.endpoint_dir(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        Listener::bind_at(&rt.endpoint),
        Err(IpcError::Untrusted(_))
    ));
    // A socket someone put there is never connected to.
    let _l = UnixListener::bind(&rt.endpoint).unwrap();
    assert!(matches!(
        connect_at(&rt.endpoint, &open_request(), APP),
        Err(IpcError::Untrusted(_))
    ));
    // Group-only bits are refused too.
    std::fs::set_permissions(rt.endpoint_dir(), std::fs::Permissions::from_mode(0o710)).unwrap();
    assert!(matches!(
        connect_at(&rt.endpoint, &open_request(), APP),
        Err(IpcError::Untrusted(_))
    ));
}

#[test]
fn a_symlinked_endpoint_directory_is_refused() {
    let rt = Runtime::new("symlink");
    let real = rt.dir.join("elsewhere");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&real)
        .unwrap();
    std::os::unix::fs::symlink(&real, rt.endpoint_dir()).unwrap();
    assert!(matches!(
        Listener::bind_at(&rt.endpoint),
        Err(IpcError::Untrusted(_))
    ));
    assert!(matches!(
        connect_at(&rt.endpoint, &open_request(), APP),
        Err(IpcError::Untrusted(_))
    ));
    assert!(
        std::fs::read_dir(&real).unwrap().next().is_none(),
        "nothing created through the link"
    );
}

#[test]
fn a_symlinked_lock_file_is_refused() {
    let rt = Runtime::new("locklink");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(rt.endpoint_dir())
        .unwrap();
    let target = rt.dir.join("victim");
    std::os::unix::fs::symlink(&target, rt.endpoint.with_extension("lock")).unwrap();
    assert!(matches!(
        Listener::bind_at(&rt.endpoint),
        Err(IpcError::Untrusted(_))
    ));
    assert!(!target.exists(), "the link target was not created");
}

#[test]
fn a_shared_runtime_directory_means_no_single_instance() {
    let rt = Runtime::new("rt777");
    std::fs::set_permissions(&rt.dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(matches!(
        Listener::bind_at(&rt.endpoint),
        Err(IpcError::Unsupported)
    ));
    std::fs::set_permissions(&rt.dir, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn no_instance_cases() {
    let rt = Runtime::new("none");
    // No directory yet.
    assert!(matches!(
        connect_at(&rt.endpoint, &open_request(), APP),
        Err(IpcError::NoInstance)
    ));
    // Directory, no socket.
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(rt.endpoint_dir())
        .unwrap();
    assert!(matches!(
        connect_at(&rt.endpoint, &open_request(), APP),
        Err(IpcError::NoInstance)
    ));
    // A stale socket (bound, then the process "crashed": std leaves the
    // file): connection refused.
    drop(UnixListener::bind(&rt.endpoint).unwrap());
    assert!(rt.endpoint.exists());
    // Other tests of this process start helper processes: between their
    // fork and exec a child holds a copy of the listener just dropped, and
    // for that moment the socket still accepts. Wait for it to pass.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match connect_at(&rt.endpoint, &open_request(), APP) {
            Err(IpcError::NoInstance) => break,
            other if std::time::Instant::now() >= deadline => {
                panic!("a stale socket is no instance, got {other:?}")
            }
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

#[test]
fn a_stale_socket_is_replaced_and_shutdown_removes_the_socket() {
    let rt = Runtime::new("stale");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(rt.endpoint_dir())
        .unwrap();
    drop(UnixListener::bind(&rt.endpoint).unwrap());
    // As in `no_instance_cases`: a helper process of another test may hold
    // a copy of the dropped listener between its fork and exec, and for
    // that moment the stale socket accepts (InstanceRunning). Retry.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let listener = loop {
        match Listener::bind_at(&rt.endpoint) {
            Ok(l) => break l,
            Err(e) if std::time::Instant::now() >= deadline => {
                panic!("stale socket replaced: {e:?}")
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let server = TestServer::start(listener, Some(Response::Done));
    assert_eq!(
        connect_at(&rt.endpoint, &open_request(), APP).unwrap(),
        Response::Done
    );
    drop(server);
    assert!(!rt.endpoint.exists(), "shutdown removes the socket");
    // The lock is released: a new server binds. (Retried briefly: another
    // test of this binary may be between `fork` and `exec` of a helper
    // process, and the forked child holds a duplicate of every descriptor,
    // the lock's included, until its `exec` closes them.)
    let t = Instant::now();
    let again = loop {
        match Listener::bind_at(&rt.endpoint) {
            Err(IpcError::InstanceRunning) if t.elapsed() < Duration::from_secs(2) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            r => break r.expect("rebind"),
        }
    };
    drop(again);
    assert!(!rt.endpoint.exists(), "dropping an unserved listener too");
}

#[test]
fn a_second_bind_finds_the_instance_running() {
    let rt = Runtime::new("twice");
    let first = Listener::bind_at(&rt.endpoint).unwrap();
    assert!(matches!(
        Listener::bind_at(&rt.endpoint),
        Err(IpcError::InstanceRunning)
    ));
    // The loser's attempt did not remove the winner's socket.
    assert!(rt.endpoint.exists());
    drop(first);
}

#[test]
fn concurrent_binds_end_with_exactly_one_server() {
    let rt = Runtime::new("race");
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let (b, p) = (Arc::clone(&barrier), rt.endpoint.clone());
            std::thread::spawn(move || {
                b.wait();
                Listener::bind_at(&p)
            })
        })
        .collect();
    let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    let winners = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(winners, 1, "{results:?}");
    assert!(
        results
            .iter()
            .all(|r| r.is_ok() || matches!(r, Err(IpcError::InstanceRunning)))
    );
}

#[test]
fn an_unaccepted_endpoint_is_unresponsive_within_the_hello_timeout() {
    let rt = Runtime::new("stuck");
    // Bound but never served: like an instance stuck before its first frame.
    let _listener = Listener::bind_at(&rt.endpoint).unwrap();
    let t = Instant::now();
    let r = connect_at(&rt.endpoint, &open_request(), APP);
    let took = t.elapsed();
    assert!(matches!(r, Err(IpcError::Unresponsive)), "{r:?}");
    assert!(
        took >= HELLO_TIMEOUT - Duration::from_millis(20),
        "{took:?}"
    );
    assert!(
        took < HELLO_TIMEOUT + Duration::from_millis(300),
        "{took:?}"
    );
}

#[test]
fn a_ui_that_does_not_answer_gets_failed_after_the_reply_timeout() {
    let rt = Runtime::new("slowui");
    let server = TestServer::start(Listener::bind_at(&rt.endpoint).unwrap(), None);
    let t = Instant::now();
    let r = connect_at(&rt.endpoint, &open_request(), APP).unwrap();
    assert!(matches!(r, Response::Failed(_)), "{r:?}");
    let took = t.elapsed();
    assert!(
        took >= crabitty_ipc::REPLY_TIMEOUT
            && took < crabitty_ipc::REPLY_TIMEOUT + Duration::from_millis(400),
        "{took:?}"
    );
    assert_eq!(server.requests().len(), 1, "still queued for the UI");
}

/// Broken, this shows a second launch told "not confirmed in time" (and
/// ending with a failure) because the app was busy for a third of a second
/// when the request came: its first window still starting, or a slow
/// machine.
#[test]
fn a_ui_that_is_busy_for_a_moment_still_confirms() {
    let rt = Runtime::new("busyui");
    let _server = TestServer::start_slow(
        Listener::bind_at(&rt.endpoint).unwrap(),
        Some(Response::Done),
        Duration::from_millis(300),
    );
    let t = Instant::now();
    let r = connect_at(&rt.endpoint, &open_request(), APP).unwrap();
    assert_eq!(r, Response::Done);
    assert!(
        t.elapsed() >= Duration::from_millis(300),
        "{:?}",
        t.elapsed()
    );
}

#[test]
fn other_versions_are_incompatible() {
    let rt = Runtime::new("version");
    let _server = TestServer::start(
        Listener::bind_at(&rt.endpoint).unwrap(),
        Some(Response::Done),
    );
    assert!(matches!(
        connect_at(&rt.endpoint, &open_request(), "0.0.1-other"),
        Err(IpcError::Incompatible)
    ));
    // A client speaking only a future protocol version.
    let mut s = UnixStream::connect(&rt.endpoint).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let hello = ClientHello {
        versions: vec![PROTOCOL_VERSION + 1, PROTOCOL_VERSION + 2],
        ..ClientHello::current(APP)
    };
    write_frame(&mut s, &hello).unwrap();
    assert_eq!(
        read_frame::<ServerHello>(&mut s).unwrap(),
        ServerHello::Incompatible
    );
}

#[test]
fn invalid_requests_fail_without_reaching_the_ui() {
    let rt = Runtime::new("invalid");
    let server = TestServer::start(
        Listener::bind_at(&rt.endpoint).unwrap(),
        Some(Response::Done),
    );
    let bad = Request::Open(OpenRequest {
        working_directory: Some(OsBytes(b"relative".to_vec())),
        ..OpenRequest::default()
    });
    let r = connect_at(&rt.endpoint, &bad, APP).unwrap();
    assert!(
        matches!(r, Response::Failed(ref m) if m.contains("absolute")),
        "{r:?}"
    );
    assert!(server.requests().is_empty());
}

/// Raw bytes against the server: it closes the connection on each and
/// keeps serving well-formed clients.
#[test]
fn hostile_clients_do_not_disturb_the_server() {
    let rt = Runtime::new("hostile");
    let server = TestServer::start(
        Listener::bind_at(&rt.endpoint).unwrap(),
        Some(Response::Done),
    );
    let raw = |bytes: &[u8]| {
        let mut s = UnixStream::connect(&rt.endpoint).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let _ = s.write_all(bytes);
        let mut rest = Vec::new();
        let _ = s.read_to_end(&mut rest);
        rest
    };
    let mut cases: Vec<Vec<u8>> = vec![
        vec![],
        vec![0xff; 3],
        (MAX_FRAME_BYTES + 1).to_le_bytes().to_vec(),
        u32::MAX.to_le_bytes().to_vec(),
        0u32.to_le_bytes().to_vec(),
        [&8u32.to_le_bytes()[..], b"CRBTIPC\0"].concat(),
    ];
    // Wrong magic in an otherwise valid hello.
    let mut wrong = Vec::new();
    write_frame(
        &mut wrong,
        &ClientHello {
            magic: *b"NOTOURS\0",
            ..ClientHello::current(APP)
        },
    )
    .unwrap();
    cases.push(wrong);
    // A valid hello, then garbage as the request.
    let mut garbage = Vec::new();
    write_frame(&mut garbage, &ClientHello::current(APP)).unwrap();
    garbage.extend(5u32.to_le_bytes());
    garbage.extend([9, 9, 9, 9, 9]);
    cases.push(garbage);
    // A valid hello and a request with a trailing byte inside the frame.
    let mut trailing = Vec::new();
    write_frame(&mut trailing, &ClientHello::current(APP)).unwrap();
    let mut body = Vec::new();
    write_frame(&mut body, &open_request()).unwrap();
    let n = u32::from_le_bytes(body[..4].try_into().unwrap()) + 1;
    trailing.extend(n.to_le_bytes());
    trailing.extend(&body[4..]);
    trailing.push(0);
    cases.push(trailing);
    for case in &cases {
        let reply = raw(case);
        // At most a ServerHello came back; never a Response::Done.
        let mut r = reply.as_slice();
        if !reply.is_empty() {
            let _ = read_frame::<ServerHello>(&mut r).expect("only a hello");
            assert!(r.is_empty(), "no response after a bad request");
        }
    }
    // A client that connects and says nothing costs the server at most
    // the hello timeout; a good client right behind it is served.
    let _silent = UnixStream::connect(&rt.endpoint).unwrap();
    let t = Instant::now();
    assert_eq!(
        connect_at(&rt.endpoint, &open_request(), APP).unwrap_or(Response::Failed(String::new())),
        Response::Done,
        "served after the silent client timed out (took {:?})",
        t.elapsed()
    );
    assert!(server.requests().len() == 1, "{:?}", server.requests());
}

// Two processes -------------------------------------------------------------

const ROLE: &str = "IPC_TEST_ROLE";
const ENDPOINT: &str = "IPC_TEST_ENDPOINT";

fn spawn_role(role: &str, endpoint: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROLE, role)
        .env(ENDPOINT, endpoint)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn helper")
}

/// The helper's next `ROLE:` line (the test harness prints its own lines
/// around it), without the prefix; empty at end of output.
fn read_line(child: &mut Child) -> String {
    let out = child.stdout.as_mut().unwrap();
    loop {
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        let mut eof = true;
        while out.read(&mut b).map(|n| n == 1).unwrap_or(false) {
            eof = false;
            if b[0] == b'\n' {
                break;
            }
            line.push(b[0]);
        }
        let line = String::from_utf8_lossy(&line).into_owned();
        if let Some(at) = line.find("ROLE:") {
            return line[at + 5..].to_owned();
        }
        if eof {
            return String::new();
        }
    }
}

/// Not a test of its own: the body of the helper processes.
#[test]
fn helper_process() {
    let Some(role) = std::env::var_os(ROLE) else {
        return;
    };
    let endpoint = PathBuf::from(std::env::var_os(ENDPOINT).unwrap());
    match role.to_str().unwrap() {
        "server" => {
            let server =
                TestServer::start(Listener::bind_at(&endpoint).unwrap(), Some(Response::Done));
            println!("ROLE:ready");
            std::thread::sleep(Duration::from_secs(30));
            drop(server);
        }
        "race" => match Listener::bind_at(&endpoint) {
            Ok(l) => {
                println!("ROLE:bound");
                std::thread::sleep(Duration::from_secs(2));
                drop(l);
            }
            Err(IpcError::InstanceRunning) => println!("ROLE:running"),
            Err(e) => println!("ROLE:error {e}"),
        },
        other => panic!("unknown role {other}"),
    }
}

#[test]
fn a_stopped_server_process_makes_the_client_give_up_in_time() {
    let rt = Runtime::new("sigstop");
    let mut child = spawn_role("server", &rt.endpoint);
    assert_eq!(read_line(&mut child), "ready");
    assert_eq!(
        connect_at(&rt.endpoint, &open_request(), APP).unwrap(),
        Response::Done
    );
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-STOP", &pid])
            .status()
            .unwrap()
            .success()
    );
    let t = Instant::now();
    let r = connect_at(&rt.endpoint, &open_request(), APP);
    let took = t.elapsed();
    let _ = Command::new("kill").args(["-CONT", &pid]).status();
    assert!(matches!(r, Err(IpcError::Unresponsive)), "{r:?}");
    assert!(took < Duration::from_secs(1), "{took:?}");
    // Resumed, it serves again (the stalled connection was dropped).
    assert_eq!(
        connect_at(&rt.endpoint, &open_request(), APP).unwrap(),
        Response::Done
    );
    let _ = child.kill();
    let _ = child.wait();
    // Killed: the socket stays (no destructor ran) but it is stale.
    assert!(matches!(
        connect_at(&rt.endpoint, &open_request(), APP),
        Err(IpcError::NoInstance)
    ));
    let replacement = Listener::bind_at(&rt.endpoint).expect("stale socket replaced");
    drop(replacement);
}

#[test]
fn processes_racing_at_start_up_end_with_one_server() {
    let rt = Runtime::new("prace");
    let mut children: Vec<Child> = (0..6).map(|_| spawn_role("race", &rt.endpoint)).collect();
    let lines: Vec<String> = children.iter_mut().map(read_line).collect();
    for c in &mut children {
        let _ = c.wait();
    }
    assert_eq!(
        lines.iter().filter(|l| *l == "bound").count(),
        1,
        "{lines:?}"
    );
    assert!(
        lines.iter().all(|l| l == "bound" || l == "running"),
        "{lines:?}"
    );
}
