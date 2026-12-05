//! The daemon endpoint on Linux and macOS (spec 4.1, 7.1): the security
//! cases the single-instance endpoint's tests cover
//! (`crates/ipc/tests/transport.rs`), repeated for the session listener,
//! plus connections, peers, hostile clients and the stopper. Every test
//! makes its own private runtime directory under `/tmp` (a socket address
//! holds at most 107 bytes, 103 on macOS); the session's `XDG_RUNTIME_DIR`
//! is never touched. A peer of another uid cannot be made without root:
//! that check is the ipc crate's `peer_allowed`, unit-tested there, on the
//! same accept path. Written to run unchanged on both systems; only Linux
//! has run it so far.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use crabitty_session_transport::{
    Autostart, Endpoint, Listener, PeerKind, Role, Transport, TransportError, connect_local,
    preamble,
};

/// A private runtime directory (0700) with the endpoint inside it.
struct Runtime {
    dir: PathBuf,
    endpoint: Endpoint,
}

impl Runtime {
    fn new(tag: &str) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = Path::new("/tmp").join(format!(
            "st-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let endpoint = Endpoint {
            path: dir.join(crabitty_brand::DIR_NAME).join("sessiond.sock"),
        };
        Self { dir, endpoint }
    }

    fn endpoint_dir(&self) -> &Path {
        self.endpoint.path.parent().unwrap()
    }

    fn make_endpoint_dir(&self, mode: u32) {
        std::fs::DirBuilder::new()
            .mode(mode)
            .create(self.endpoint_dir())
            .unwrap();
        std::fs::set_permissions(self.endpoint_dir(), std::fs::Permissions::from_mode(mode))
            .unwrap();
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        let _ =
            std::fs::set_permissions(self.endpoint_dir(), std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn never(e: &Endpoint) -> Result<Box<dyn Transport>, TransportError> {
    connect_local(e, Autostart::Never)
}

fn unsafe_path(r: Result<impl Sized, TransportError>) -> PathBuf {
    match r {
        Err(TransportError::Unsafe(p)) => p,
        Err(e) => panic!("expected Unsafe, got {e:?}"),
        Ok(_) => panic!("expected Unsafe, got a value"),
    }
}

/// Accepts on a thread; returns the accepted transports.
fn serve(mut l: Listener, n: usize) -> std::thread::JoinHandle<Vec<Box<dyn Transport>>> {
    std::thread::spawn(move || (0..n).map(|_| l.accept().expect("accept")).collect())
}

#[test]
fn directory_socket_and_lock_are_private() {
    let rt = Runtime::new("modes");
    let l = Listener::bind(&rt.endpoint).expect("bind");
    let dir = std::fs::symlink_metadata(rt.endpoint_dir()).unwrap();
    assert!(dir.is_dir());
    assert_eq!(dir.mode() & 0o777, 0o700);
    let sock = std::fs::symlink_metadata(&rt.endpoint.path).unwrap();
    assert_eq!(sock.mode() & 0o777, 0o600, "socket private");
    let lock = std::fs::metadata(rt.endpoint.path.with_extension("lock")).unwrap();
    assert_eq!(lock.mode() & 0o077, 0, "lock file private");
    drop(l);
    assert!(
        !rt.endpoint.path.exists(),
        "dropping the listener removes the socket"
    );
}

#[test]
fn a_shared_endpoint_directory_is_refused_by_both_sides() {
    let rt = Runtime::new("mode755");
    rt.make_endpoint_dir(0o755);
    assert_eq!(unsafe_path(Listener::bind(&rt.endpoint)), rt.endpoint_dir());
    // A socket someone put there is never connected to.
    let _l = UnixListener::bind(&rt.endpoint.path).unwrap();
    assert_eq!(unsafe_path(never(&rt.endpoint)), rt.endpoint_dir());
    // Autostart does not change that.
    assert_eq!(
        unsafe_path(connect_local(
            &rt.endpoint,
            Autostart::Spawn {
                session_binary: "/bin/false".into()
            }
        )),
        rt.endpoint_dir()
    );
    // Group-only bits are refused too.
    std::fs::set_permissions(rt.endpoint_dir(), std::fs::Permissions::from_mode(0o710)).unwrap();
    assert_eq!(unsafe_path(never(&rt.endpoint)), rt.endpoint_dir());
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
    assert_eq!(unsafe_path(Listener::bind(&rt.endpoint)), rt.endpoint_dir());
    assert_eq!(unsafe_path(never(&rt.endpoint)), rt.endpoint_dir());
    assert!(
        std::fs::read_dir(&real).unwrap().next().is_none(),
        "nothing created through the link"
    );
}

#[test]
fn symlinked_lock_files_are_refused() {
    let rt = Runtime::new("locklink");
    rt.make_endpoint_dir(0o700);
    let target = rt.dir.join("victim");
    let lock = rt.endpoint.path.with_extension("lock");
    std::os::unix::fs::symlink(&target, &lock).unwrap();
    assert_eq!(unsafe_path(Listener::bind(&rt.endpoint)), lock);
    assert!(!target.exists(), "the link target was not created");
    // The starters' lock too.
    let start = rt.endpoint.path.with_extension("start.lock");
    std::os::unix::fs::symlink(&target, &start).unwrap();
    assert_eq!(
        unsafe_path(connect_local(
            &rt.endpoint,
            Autostart::Spawn {
                session_binary: "/bin/false".into()
            }
        )),
        start
    );
    assert!(!target.exists());
}

#[test]
fn a_shared_runtime_directory_is_refused() {
    let rt = Runtime::new("rt777");
    std::fs::set_permissions(&rt.dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(unsafe_path(Listener::bind(&rt.endpoint)), rt.dir);
    assert_eq!(unsafe_path(never(&rt.endpoint)), rt.dir);
    assert!(!rt.endpoint_dir().exists(), "nothing created in it");
    // `/tmp` itself (sticky, world-writable) as the runtime directory.
    let tmp = Endpoint {
        path: Path::new("/tmp")
            .join(format!("st-shared-{}", std::process::id()))
            .join("sessiond.sock"),
    };
    assert_eq!(unsafe_path(Listener::bind(&tmp)), Path::new("/tmp"));
    assert!(!tmp.path.parent().unwrap().exists());
}

#[test]
fn not_running_cases() {
    let rt = Runtime::new("none");
    // No directory yet.
    assert!(matches!(
        never(&rt.endpoint),
        Err(TransportError::NotRunning)
    ));
    // Directory, no socket.
    rt.make_endpoint_dir(0o700);
    assert!(matches!(
        never(&rt.endpoint),
        Err(TransportError::NotRunning)
    ));
    // A stale socket (bound, then the process "crashed": std leaves the
    // file): connection refused.
    drop(UnixListener::bind(&rt.endpoint.path).unwrap());
    assert!(rt.endpoint.path.exists());
    assert!(matches!(
        never(&rt.endpoint),
        Err(TransportError::NotRunning)
    ));
}

#[test]
fn something_else_at_the_socket_path_is_refused() {
    let rt = Runtime::new("notsock");
    rt.make_endpoint_dir(0o700);
    std::fs::write(&rt.endpoint.path, b"not a socket").unwrap();
    assert_eq!(unsafe_path(never(&rt.endpoint)), rt.endpoint.path);
    std::fs::remove_file(&rt.endpoint.path).unwrap();
    std::os::unix::fs::symlink("/dev/null", &rt.endpoint.path).unwrap();
    assert_eq!(unsafe_path(never(&rt.endpoint)), rt.endpoint.path);
}

#[test]
fn a_stale_socket_is_replaced_and_drop_removes_the_socket() {
    let rt = Runtime::new("stale");
    rt.make_endpoint_dir(0o700);
    drop(UnixListener::bind(&rt.endpoint.path).unwrap());
    let l = Listener::bind(&rt.endpoint).expect("stale socket replaced");
    let server = serve(l, 1);
    let mut c = never(&rt.endpoint).expect("connect");
    c.write_all(b"x").unwrap();
    let accepted = server.join().unwrap();
    drop(accepted);
    // The listener moved into the thread and dropped with it.
    assert!(!rt.endpoint.path.exists(), "drop removes the socket");
    let again = Listener::bind(&rt.endpoint).expect("rebind after release");
    drop(again);
}

#[test]
fn a_second_daemon_finds_the_endpoint_held() {
    let rt = Runtime::new("twice");
    let first = Listener::bind(&rt.endpoint).unwrap();
    match Listener::bind(&rt.endpoint) {
        Err(TransportError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse),
        other => panic!("{other:?}"),
    }
    // The loser did not remove the winner's socket.
    assert!(rt.endpoint.path.exists());
    drop(first);
}

#[test]
fn concurrent_binds_end_with_exactly_one_daemon() {
    let rt = Runtime::new("race");
    let barrier = Arc::new(Barrier::new(8));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let (b, e) = (Arc::clone(&barrier), rt.endpoint.clone());
            std::thread::spawn(move || {
                b.wait();
                Listener::bind(&e)
            })
        })
        .collect();
    let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    assert!(results.iter().all(|r| match r {
        Ok(_) => true,
        Err(TransportError::Io(e)) => e.kind() == std::io::ErrorKind::AddrInUse,
        Err(_) => false,
    }));
}

#[test]
fn connections_carry_bytes_and_peer_facts() {
    let rt = Runtime::new("conn");
    let server = serve(Listener::bind(&rt.endpoint).unwrap(), 1);
    let mut client = never(&rt.endpoint).expect("connect");
    let mut daemon_side = server.join().unwrap().pop().unwrap();
    let me = std::process::id();
    let uid = std::fs::metadata(&rt.dir).unwrap().uid();
    for p in [client.peer(), daemon_side.peer()] {
        assert_eq!(p.kind, PeerKind::Local);
        assert!(p.admin);
        assert_eq!(p.pid, Some(me));
        assert_eq!(p.uid, Some(uid));
        assert_eq!(p.bridge_addr, None);
        assert_eq!(p.device, None);
        assert_eq!(p.role_ceiling, Role::ReadWrite);
    }
    // A writer on another thread while this side reads.
    let mut w = client.split_writer().unwrap();
    let t = std::thread::spawn(move || w.write_all(&[7u8; 100_000]).unwrap());
    let mut got = vec![0u8; 100_000];
    daemon_side.read_exact(&mut got).unwrap();
    t.join().unwrap();
    assert!(got.iter().all(|&b| b == 7));
    daemon_side.write_all(b"pong").unwrap();
    let mut pong = [0u8; 4];
    client.read_exact(&mut pong).unwrap();
    assert_eq!(&pong, b"pong");
    // Shutdown makes a pending read on the other side end, and is
    // idempotent.
    let reader = std::thread::spawn(move || {
        let mut b = [0u8; 1];
        daemon_side.read(&mut b).unwrap()
    });
    std::thread::sleep(Duration::from_millis(50));
    client.shutdown();
    client.shutdown();
    assert_eq!(reader.join().unwrap(), 0);
}

/// Peers that send garbage, stall inside the preamble or vanish never
/// delay the next accept: the listener reads nothing, and the bytes reach
/// the daemon's reader unchanged (which owns the preamble deadline).
#[test]
fn hostile_peers_do_not_block_accept() {
    let rt = Runtime::new("hostile");
    let mut l = Listener::bind(&rt.endpoint).unwrap();
    let raw = || UnixStream::connect(&rt.endpoint.path).unwrap();

    let mut garbage = raw();
    garbage.write_all(&[0xff; 4096]).unwrap();
    let mut staller = raw();
    staller
        .write_all(&crabitty_brand::BRIDGE_PREAMBLE_MAGIC[..5])
        .unwrap();
    let mut bad_preamble = raw();
    let mut p = preamble::encode(Some("192.0.2.1 1 2 3"));
    p[9] = 7; // unknown kind
    bad_preamble.write_all(&p).unwrap();
    drop(raw()); // connects and closes at once
    let mut good = never(&rt.endpoint).expect("good client");
    // The client that closed at once: on Linux it is handed out and reads
    // the end at once. On macOS the system does not always still tell who
    // it was: runs showed the lookup failing (the listener then closes the
    // connection unread and goes on with the next one) and the lookup
    // answering with the user id and no process id (the connection is then
    // handed out, as on Linux). Both are right, so on macOS the fourth
    // connection is the gone one when it reads the end, and the good
    // client's when it reads what that client wrote.

    // Accepted on a thread, so that a listener that stops handing out
    // connections fails the test instead of hanging it.
    let t = Instant::now();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || while tx.send(l.accept()).is_ok() {});
    let mut accepted: Vec<Box<dyn Transport>> = Vec::new();
    for n in 0..4 {
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(t) => accepted.push(t.unwrap()),
            Err(_) => panic!("only {n} of the first 4 connections were accepted"),
        }
    }
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());

    let mut first = [0u8; 8];
    accepted[0].read_exact(&mut first).unwrap();
    assert_eq!(first, [0xff; 8]);
    let mut part = [0u8; 5];
    accepted[1].read_exact(&mut part).unwrap();
    assert_eq!(&part, &crabitty_brand::BRIDGE_PREAMBLE_MAGIC[..5]);
    let mut whole = [0u8; preamble::PREAMBLE_LEN];
    accepted[2].read_exact(&mut whole).unwrap();
    assert_eq!(
        preamble::parse(&whole),
        None,
        "the daemon's reader closes it"
    );
    good.write_all(b"ok").unwrap();
    let mut ok = [0u8; 2];
    let n = accepted[3].read(&mut ok).unwrap();
    if n == 0 {
        // The gone client was handed out: the good one is the next.
        println!("OBSERVED: the client that closed at once was handed out and read the end");
        let mut last = match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(t) => t.unwrap(),
            Err(_) => panic!("the good client was not accepted after the gone one"),
        };
        last.read_exact(&mut ok).unwrap();
    } else {
        if cfg!(target_os = "linux") {
            panic!("on Linux a client that closed at once is handed out");
        }
        println!("OBSERVED: the client that closed at once was closed unread by the listener");
        if n < ok.len() {
            accepted[3].read_exact(&mut ok[n..]).unwrap();
        }
    }
    assert_eq!(&ok, b"ok");
    drop((garbage, staller, bad_preamble));
}

/// A reader thread that owns the transport and is blocked in `read`
/// returns promptly when another thread uses the shutdown handle (on
/// either side); a writer blocked on a full socket fails; shutting down
/// twice, and after the transport is gone, is harmless.
#[test]
fn the_shutdown_handle_unblocks_a_reader_and_a_writer() {
    let rt = Runtime::new("shuthandle");
    let server = serve(Listener::bind(&rt.endpoint).unwrap(), 2);
    let client = never(&rt.endpoint).expect("connect");
    let other_client = never(&rt.endpoint).expect("connect");
    let mut accepted = server.join().unwrap();
    let other_daemon_side = accepted.pop().unwrap();
    let daemon_side = accepted.pop().unwrap();
    // The client side (its peer kept open and unread), then a daemon side.
    for (t, _peer) in [(client, daemon_side), (other_daemon_side, other_client)] {
        let handle = t.shutdown_handle();
        let mut t = t;
        let mut w = t.split_writer().unwrap();
        let reader = std::thread::spawn(move || {
            let mut b = [0u8; 16];
            let r = t.read(&mut b).map_err(|e| e.kind());
            (r, t)
        });
        // Nobody reads the peer side: the writer fills the socket buffer
        // and blocks.
        let writer = std::thread::spawn(move || {
            let chunk = [0u8; 64 * 1024];
            loop {
                if let Err(e) = w.write_all(&chunk) {
                    return e.kind();
                }
            }
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(!reader.is_finished() && !writer.is_finished());
        let at = Instant::now();
        handle.shutdown();
        handle.clone().shutdown();
        let (r, mut t) = reader.join().unwrap();
        assert_eq!(r, Ok(0), "end of file");
        assert_eq!(writer.join().unwrap(), std::io::ErrorKind::BrokenPipe);
        assert!(at.elapsed() < Duration::from_secs(2), "{:?}", at.elapsed());
        // Later reads and writes on the transport end too.
        let mut b = [0u8; 1];
        assert_eq!(t.read(&mut b).unwrap(), 0);
        assert!(t.write_all(b"x").is_err());
        t.shutdown();
        drop(t);
        handle.shutdown();
    }
}

/// `accept` answers `Local`; after a valid bridge preamble the daemon's
/// reader derives the SSH peer (spec 4.2 item 3, 7.2).
#[test]
fn the_ssh_peer_is_derived_from_the_preamble() {
    let rt = Runtime::new("viabridge");
    let server = serve(Listener::bind(&rt.endpoint).unwrap(), 1);
    let _client = never(&rt.endpoint).expect("connect");
    let accepted = server.join().unwrap().pop().unwrap();
    let local = accepted.peer().clone();
    assert_eq!(local.kind, PeerKind::Local);
    let p = preamble::parse(&preamble::encode(Some("192.0.2.7 50022 198.51.100.1 22"))).unwrap();
    let ssh = local.via_bridge(&p);
    assert_eq!(ssh.kind, PeerKind::Ssh);
    assert_eq!(ssh.bridge_addr.as_deref(), Some("192.0.2.7"));
    assert_eq!(
        (ssh.admin, ssh.pid, ssh.uid, &ssh.device, ssh.role_ceiling),
        (
            local.admin,
            local.pid,
            local.uid,
            &local.device,
            local.role_ceiling
        )
    );
    let empty = preamble::parse(&preamble::encode(None)).unwrap();
    assert_eq!(local.via_bridge(&empty).bridge_addr, None);
    assert_eq!(local.via_bridge(&empty).role_ceiling, Role::ReadWrite);
}

/// A network peer whose first bytes look like a bridge preamble stays what
/// it is (supporter-services spec 6.6: never an SSH peer).
#[test]
fn a_network_peer_never_becomes_an_ssh_peer() {
    let p = preamble::parse(&preamble::encode(Some("192.0.2.7 50022 198.51.100.1 22"))).unwrap();
    for kind in [PeerKind::Tls, PeerKind::Broker, PeerKind::Ssh] {
        let peer = crabitty_session_transport::PeerInfo {
            kind,
            admin: false,
            pid: None,
            uid: None,
            bridge_addr: Some("203.0.113.9:4000".into()),
            device: Some(crabitty_session_transport::DeviceRef {
                key_id: "00".repeat(16),
            }),
            role_ceiling: Role::ReadOnly,
            scope: crabitty_session_transport::Scope::All,
            account: None,
            account_id: None,
            integrity: None,
        };
        assert_eq!(peer.via_bridge(&p), peer, "{kind:?}");
    }
}

#[test]
fn the_stopper_ends_accept_now_and_later() {
    let rt = Runtime::new("stop");
    let mut l = Listener::bind(&rt.endpoint).unwrap();
    let stop = l.stopper();
    let t = std::thread::spawn(move || {
        let r = l.accept().map(|_| ());
        let again = l.accept().map(|_| ());
        (r, again)
    });
    std::thread::sleep(Duration::from_millis(50));
    stop.stop();
    let (r, again) = t.join().unwrap();
    for r in [r, again] {
        match r {
            Err(TransportError::Io(e)) => {
                assert_eq!(e.kind(), std::io::ErrorKind::ConnectionAborted)
            }
            other => panic!("{other:?}"),
        }
    }
    // A default stopper does nothing.
    crabitty_session_transport::ListenerStopper::default().stop();
}

#[test]
fn the_override_variable_names_a_private_endpoint() {
    let rt = Runtime::new("override");
    let dirs = crabitty_config::dirs::AppDirs {
        data: rt.dir.join("data"),
        state: rt.dir.join("state"),
        cache: rt.dir.join("cache"),
        config: rt.dir.join("config"),
        bundled: None,
        runtime: None,
    };
    let path = rt.endpoint.path.clone();
    let e = Endpoint::from_lookup(&dirs, &|k| {
        (k == Endpoint::env_var()).then(|| path.clone().into_os_string())
    })
    .unwrap();
    assert_eq!(e, rt.endpoint);
    let server = serve(Listener::bind(&e).unwrap(), 1);
    // Kept open until it is accepted: a client that is gone before that
    // is never handed out on macOS (its credentials cannot be read).
    let client = never(&e).expect("connect");
    server.join().unwrap();
    drop(client);
    // Its directory is checked when the variable is read.
    std::fs::set_permissions(rt.endpoint_dir(), std::fs::Permissions::from_mode(0o750)).unwrap();
    let path = rt.endpoint.path.clone();
    assert_eq!(
        unsafe_path(Endpoint::from_lookup(&dirs, &|k| {
            (k == Endpoint::env_var()).then(|| path.clone().into_os_string())
        })),
        rt.endpoint_dir()
    );
    // Without a runtime directory: `<state>/run-<host hash>/`.
    let fallback = Endpoint::for_user(&dirs).unwrap();
    assert!(fallback.path.starts_with(rt.dir.join("state")));
    let l = Listener::bind(&fallback).expect("the state fallback binds");
    let state = std::fs::metadata(rt.dir.join("state")).unwrap();
    assert_eq!(state.mode() & 0o077, 0, "created private");
    drop(l);
}

#[test]
fn an_overlong_socket_path_is_an_error() {
    let rt = Runtime::new("long");
    let e = Endpoint {
        path: rt.endpoint_dir().join(format!("{}.sock", "s".repeat(150))),
    };
    assert!(Listener::bind(&e).is_err());
    assert!(never(&e).is_err());
}

/// macOS takes at most 103 bytes of socket path: a longer one is refused
/// by the listener, the client and the starter alike, with a sentence
/// that names the folder, before any folder is made or any service
/// started.
#[cfg(target_os = "macos")]
#[test]
fn an_overlong_socket_path_names_its_folder_on_macos() {
    let rt = Runtime::new("long-mac");
    let dir = rt.dir.join("f".repeat(100));
    let e = Endpoint {
        path: dir.join("sessiond.sock"),
    };
    let start = Autostart::Spawn {
        session_binary: "/bin/false".into(),
    };
    for r in [
        Listener::bind(&e).map(|_| ()),
        never(&e).map(|_| ()),
        connect_local(&e, start).map(|_| ()),
    ] {
        match r {
            Err(TransportError::Io(err)) => {
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
                let said = err.to_string();
                assert!(said.contains(&dir.display().to_string()), "{said}");
                assert!(said.contains("macOS allows at most 103"), "{said}");
            }
            Err(other) => panic!("{other:?}"),
            Ok(()) => panic!("an over-long path was taken"),
        }
    }
    assert!(!dir.exists(), "nothing made");
}
