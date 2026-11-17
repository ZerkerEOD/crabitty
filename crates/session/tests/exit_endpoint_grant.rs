//! The per-delivery endpoint grant through the whole daemon (remote-sessions
//! spec 14.1, owner question 32): a test daemon with its own services runs
//! the bundled notification channels plugin (the committed component,
//! staged as the staging script lays it out) with the plugin tool built
//! beside the tests as its network transport. A self-hosted ntfy channel
//! names a loopback server the plugin's manifest does not list:
//! - with the channel's `allow_private` the delivery reaches it;
//! - without it the broker refuses it (no connection is made);
//! - a redirect to another origin is not followed;
//! - the grant ends with the call: a channel without `allow_private` for
//!   the same server is refused right after a successful delivery.
//!
//! The servers are this test's, on 127.0.0.1; nothing leaves the machine.

#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hermitty_session_proto::msg::{ControlMsg, ErrorCode};
use hermitty_sessiond::testing::{TestConn, TestDaemon, TestOptions, built_binary, private_root};

const ID: &str = "io.zerkersec.notify-channels";

/// The first delivery activates the plugin, which compiles the component
/// (Cranelift, in a debug build) on a loaded CI host.
const SLOW: Duration = Duration::from_secs(240);

fn plugin_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/notify-channels")
}

/// `<dir>/<id>/plugin.toml` and the component, as the staging script does.
fn stage(dir: &Path) {
    let out = dir.join(ID);
    std::fs::create_dir_all(&out).unwrap();
    for f in ["plugin.toml", "notify_channels.wasm"] {
        std::fs::copy(plugin_dir().join(f), out.join(f)).unwrap();
    }
}

/// A one-request-per-connection HTTP server on 127.0.0.1 answering every
/// request with `reply`; the request lines it saw.
struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start(reply: String) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(c) = c else { return };
                let s = s.clone();
                let reply = reply.clone();
                std::thread::spawn(move || serve(c, &reply, &s));
            }
        });
        Self { port, seen }
    }

    fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

fn serve(c: TcpStream, reply: &str, seen: &Mutex<Vec<String>>) {
    let _ = c.set_read_timeout(Some(Duration::from_secs(10)));
    let mut r = BufReader::new(c.try_clone().unwrap());
    let mut first = String::new();
    if r.read_line(&mut first).is_err() || first.is_empty() {
        return;
    }
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; len.min(1 << 20)];
    let _ = r.read_exact(&mut body);
    seen.lock().unwrap().push(first.trim().to_owned());
    let mut w = c;
    let _ = w.write_all(reply.as_bytes());
    let _ = w.flush();
}

fn ok_reply() -> String {
    let body = r#"{"id":"m1","event":"message","topic":"t"}"#;
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn redirect_to(port: u16) -> String {
    format!(
        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

fn channel(name: &str, port: u16, allow_private: bool) -> String {
    format!(
        "[[notify.channel]]\nname = \"{name}\"\nkind = \"ntfy\"\nallow_private = {allow_private}\n\
         rate_limit = \"1000/s\"\nburst = 100\n\
         options = {{ topic = \"t\", server = \"http://127.0.0.1:{port}\" }}\n"
    )
}

/// `notify test <channel>`: `Ok` for `Done`, the message of an error.
fn notify_test(c: &TestConn, name: &str) -> Result<(), String> {
    c.send(ControlMsg::NotifyTest {
        channel: name.into(),
    });
    let until = Instant::now() + SLOW;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        match c.recv_control(left) {
            Some(ControlMsg::Done) => return Ok(()),
            Some(ControlMsg::Error { code, message, .. }) => {
                assert_eq!(code, ErrorCode::Failed, "{message}");
                return Err(message);
            }
            Some(_) => {}
            None => panic!("no answer to notify test {name}"),
        }
    }
}

#[test]
fn a_channels_own_endpoint_is_granted_for_its_delivery_only() {
    let Some(tool) = built_binary(hermitty_brand::PLUGIN_TOOL_BINARY_NAME) else {
        hermitty_sessiond::testing::skip(
            "exit_endpoint_grant::a_channels_own_endpoint_is_granted_for_its_delivery_only",
            "the plugin tool is not built beside the tests \
             (`cargo build --workspace --bins`, as `just test` does)",
        );
        return;
    };
    let target = Server::start(ok_reply());
    let elsewhere = Server::start(ok_reply());
    let bouncer = Server::start(redirect_to(elsewhere.port));
    let root = private_root().unwrap();
    let bundled = root.join("bundled");
    stage(&bundled);
    let config = format!(
        "[notify]\ndefault_rules = false\n{}{}{}",
        channel("lan", target.port, true),
        channel("closed", target.port, false),
        channel("bounce", bouncer.port, true),
    );
    let td = TestDaemon::start_with(TestOptions {
        services: true,
        config_toml: config,
        root: Some(root.clone()),
        plugin_tool: Some(tool),
        plugin_service_home: Some(root.join("home")),
        plugin_bundled: Some(bundled),
        ..TestOptions::default()
    })
    .unwrap();
    let c = td.connect();
    // The manifest lists only public services: allow_private grants the
    // configured loopback server for the call.
    // (The first call may outlast the delivery timeout while the plugin
    // compiles: retried until it is ready, never past a denial.)
    let until = Instant::now() + SLOW;
    loop {
        match notify_test(&c, "lan") {
            Ok(()) => break,
            Err(e) if !e.contains("denied") && Instant::now() < until => {
                eprintln!("not yet: {e}");
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(e) => panic!("the delivery failed: {e}"),
        }
    }
    let seen = target.requests();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].starts_with("POST / "), "{seen:?}");
    // The same server without allow_private, right after: refused before
    // any connection (the grant ended with the call).
    let e = notify_test(&c, "closed").unwrap_err();
    assert!(e.contains("denied") || e.contains("private"), "{e}");
    assert_eq!(target.requests().len(), 1);
    // A redirect leaving the endpoint's origin is not followed.
    let e = notify_test(&c, "bounce").unwrap_err();
    assert!(e.contains("redirect") || e.contains("denied"), "{e}");
    assert_eq!(bouncer.requests().len(), 1);
    assert!(elsewhere.requests().is_empty());
    // And once more: the first channel still works, the second still not.
    notify_test(&c, "lan").unwrap();
    assert!(notify_test(&c, "closed").is_err());
    assert_eq!(target.requests().len(), 2);
    drop(c);
    drop(td);
    let _ = std::fs::remove_dir_all(&root);
}
