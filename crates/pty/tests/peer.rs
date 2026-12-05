//! Who is at the other end of a Unix socket ([`crabitty_pty::peer_cred`]),
//! on the two systems with an implementation: Linux (`SO_PEERCRED`) and
//! macOS (`getpeereid` and `LOCAL_PEERPID`). Written to run unchanged on
//! both, and run on both: on Linux, and on macOS 15 (Apple silicon) in the
//! project's macOS workflow, where all three tests passed. The other
//! process is this test executable started again with `PEER_TEST_ROLE`
//! set.
//!
//! A peer that wrote and exited before the server asked is known by its
//! uid on both systems; its pid may then be absent (macOS).
//!
//! What these tests do not cover on a Mac: a socket pair whose other end
//! was handed to a child. There `LOCAL_PEERPID` names the last process
//! that used the other end (the creator until the child writes, nothing
//! once the child has exited), so no caller may compare it with a parent
//! or child before that child's first message; decisions use the uid,
//! which `getpeereid` gives right on both ends. A peer of another account
//! is not covered here either.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crabitty_pty::peer_cred;

const ROLE: &str = "PEER_TEST_ROLE";
const SOCKET: &str = "PEER_TEST_SOCKET";

fn our_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// A private folder for one test under `/tmp` (a socket path is short
/// there on both systems), removed when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        let p = Path::new("/tmp").join(format!("pty-peer-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::DirBuilder::new().mode(0o700).create(&p).unwrap();
        Self(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_socket_pair_reports_this_process_on_both_ends() {
    let (a, b) = UnixStream::pair().unwrap();
    for s in [&a, &b] {
        let c = peer_cred(s).unwrap();
        assert_eq!(c.pid, Some(std::process::id()));
        assert_eq!(c.uid, our_uid());
    }
}

/// A client in another process: the server sees that process's pid and
/// our uid, and the client sees the server's (this process's) pid.
#[test]
fn each_side_of_a_connection_sees_the_other_process() {
    let dir = Dir::new("two");
    let path = dir.0.join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROLE, "client")
        .env(SOCKET, &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (server_side, _) = listener.accept().unwrap();
    let c = peer_cred(&server_side).unwrap();
    assert_eq!(
        c.pid,
        Some(child.id()),
        "the server sees the client's process"
    );
    assert_eq!(c.uid, our_uid());
    // The client's view of the server, printed as one line.
    let out = BufReader::new(child.stdout.take().unwrap());
    let line = out
        .lines()
        .map_while(Result::ok)
        .find_map(|l| l.find("ROLE:").map(|at| l[at + 5..].to_owned()))
        .expect("the helper's answer");
    assert_eq!(
        line,
        format!("pid={} uid={}", std::process::id(), our_uid()),
        "the client sees the server's process"
    );
    // Let the helper go: it waits for its standard input to close.
    drop(child.stdin.take());
    drop(server_side);
    let _ = child.wait();
}

/// A peer that went away: the credentials were recorded at connect time,
/// so asking still answers (or fails cleanly); it never hangs or panics.
#[test]
fn asking_after_the_peer_closed_does_not_hang() {
    let (a, b) = UnixStream::pair().unwrap();
    drop(b);
    if let Ok(c) = peer_cred(&a) {
        assert_eq!(c.uid, our_uid());
    }
}

/// A short command: the client connects, writes one request and exits
/// before the server asks who it was, as every endpoint asks: right after
/// the accept, before it reads. Linux recorded the credentials at the
/// connect and always answers. macOS does not always still tell who a
/// peer was once it is gone: runs showed the user id answered with no
/// process id (a client that closed at once), and the whole lookup
/// failing with "Invalid argument" (asked after the request had been read
/// to its end); an endpoint then closes the connection unread, which is
/// the safe answer. So here the lookup answers with our uid and the
/// client's pid or none, or, on macOS only, fails. Broken: another uid or
/// another process's pid, a failure on Linux, or a request that is gone.
#[test]
fn a_peer_that_wrote_and_exited_is_known_by_its_uid_or_not_at_all() {
    let dir = Dir::new("gone");
    let path = dir.0.join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROLE, "short")
        .env(SOCKET, &path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (mut server_side, _) = listener.accept().unwrap();
    let client = child.id();
    // The client has exited (and been reaped) before anything is asked.
    assert!(child.wait().unwrap().success(), "the helper ran");
    match peer_cred(&server_side) {
        Ok(c) => {
            assert_eq!(c.uid, our_uid());
            assert!(
                c.pid.is_none_or(|p| p == client),
                "the pid is the client's or absent, not {:?}",
                c.pid
            );
            println!(
                "OBSERVED: a peer that wrote and exited: uid known, pid {:?}",
                c.pid
            );
        }
        Err(e) => {
            if !cfg!(target_os = "macos") {
                panic!("the lookup of a peer that exited failed: {e}");
            }
            println!("OBSERVED: a peer that wrote and exited: the lookup failed: {e}");
        }
    }
    let mut request = Vec::new();
    server_side
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    server_side.read_to_end(&mut request).unwrap();
    assert_eq!(request, b"request", "the request is still there to read");
}

/// Not a test of its own: the body of the helper process.
#[test]
fn helper_process() {
    let Some(role) = std::env::var_os(ROLE) else {
        return;
    };
    let path = PathBuf::from(std::env::var_os(SOCKET).unwrap());
    if role == "short" {
        // Writes one request and exits at once, as a short command does.
        let mut s = UnixStream::connect(&path).unwrap();
        s.write_all(b"request").unwrap();
        return;
    }
    assert_eq!(role, "client");
    let s = UnixStream::connect(&path).unwrap();
    let c = peer_cred(&s).unwrap();
    let pid = c
        .pid
        .map_or_else(|| "unknown".to_owned(), |p| p.to_string());
    println!("ROLE:pid={pid} uid={}", c.uid);
    let _ = std::io::stdout().flush();
    // Stay connected until the test is done with this side.
    let mut rest = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut rest);
    s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
}
