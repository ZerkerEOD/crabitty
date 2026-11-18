//! Registration against the real Go relay (the services repository's
//! `cmd/relay`) with its `fake` provider, on 127.0.0.1 (mobile spec 8.2,
//! 20.1): `GET /v1/push/providers` and `/v1/push/vapid` when the relay
//! has the Phase 7 routes, the signed `POST /v1/push` and `DELETE`, and a
//! host told the `push_id`. Skipped, with a message, without the sibling
//! checkout or a Go toolchain with the relay's modules cached. Plain HTTP
//! to loopback through a test exchange (the phone's HTTPS exchange is
//! another package's and is tested there).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hermitty_relay_client::{Exchange, ExchangeError, HttpRequest, HttpResponse, RelayUrl};

use super::tests::{FakeBackend, FakeRelay, HostCall, world_at};
use super::*;
use crate::api::{PushProvider, PushRegistration};

fn skip(why: &str) {
    eprintln!("SKIPPED push::go_relay: {why}");
}

fn services_repo() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(format!("{}_SERVICES_REPO", hermitty_brand::ENV_PREFIX)) {
        return Some(PathBuf::from(p));
    }
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()?
        .parent()?
        .parent()?
        .join(format!("{}-services", hermitty_brand::BINARY_NAME));
    p.join("cmd/relay").is_dir().then_some(p)
}

fn wait_child(mut c: Child, limit: Duration) -> Option<bool> {
    let end = Instant::now() + limit;
    loop {
        match c.try_wait() {
            Ok(Some(s)) => return Some(s.success()),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = c.kill();
                let _ = c.wait();
                return None;
            }
        }
    }
}

fn build_relay(repo: &Path, out: &Path) -> Result<PathBuf, String> {
    let bin = out.join(hermitty_brand::RELAY_BINARY_NAME);
    let child = Command::new("go")
        .args(["build", "-trimpath", "-o"])
        .arg(&bin)
        .arg("./cmd/relay")
        .current_dir(repo)
        .env("GOPROXY", "off")
        .env("GOFLAGS", "")
        .env("GOTOOLCHAIN", "local")
        .env("CGO_ENABLED", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("no Go toolchain ({e})"))?;
    match wait_child(child, Duration::from_secs(600)) {
        Some(true) if bin.is_file() => Ok(bin),
        Some(_) => Err("the relay did not build offline (modules not in the Go cache?)".into()),
        None => Err("the relay build timed out".into()),
    }
}

struct Relay(Child);

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(bin: &Path, dir: &Path, extra: &[&str]) -> Option<(Relay, String)> {
    let ready = dir.join("ready");
    let _ = std::fs::remove_file(&ready);
    let child = Command::new(bin)
        .args([
            "serve",
            "--dev",
            "--listen",
            "127.0.0.1:0",
            "--rate",
            "0",
            "--db",
        ])
        .arg(dir.join("relay.db"))
        .arg("--ready-file")
        .arg(&ready)
        .args(extra)
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(dir.join("relay.log")).ok()?)
        .spawn()
        .ok()?;
    let relay = Relay(child);
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end {
        if let Some(a) = std::fs::read_to_string(&ready)
            .ok()
            .and_then(|s| s.lines().next().map(str::to_owned))
            .filter(|a| !a.is_empty())
        {
            return Some((relay, format!("http://{a}")));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

/// HTTP/1.1 to a loopback relay, one connection per request.
struct LoopbackExchange;

fn read_response(mut s: TcpStream) -> Result<HttpResponse, ExchangeError> {
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)
        .map_err(|e| ExchangeError::Transport(e.to_string()))?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| ExchangeError::Transport("no header end".into()))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| ExchangeError::Transport("bad status line".into()))?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
        .collect();
    if headers
        .iter()
        .any(|(n, v)| n.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked"))
    {
        let mut out = Vec::new();
        let mut rest = &body[..];
        while let Some(i) = rest.windows(2).position(|w| w == b"\r\n") {
            let n = usize::from_str_radix(String::from_utf8_lossy(&rest[..i]).trim(), 16)
                .map_err(|_| ExchangeError::Transport("bad chunk".into()))?;
            if n == 0 || rest.len() < i + 4 + n {
                break;
            }
            out.extend_from_slice(&rest[i + 2..i + 2 + n]);
            rest = &rest[i + 2 + n + 2..];
        }
        body = out;
    }
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

impl Exchange for LoopbackExchange {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        let rest = r
            .url
            .strip_prefix("http://")
            .ok_or(ExchangeError::Policy("loopback http only".into()))?;
        let host = rest.split('/').next().unwrap_or_default().to_owned();
        let mut s =
            TcpStream::connect(&host).map_err(|e| ExchangeError::Transport(e.to_string()))?;
        s.set_read_timeout(Some(Duration::from_secs(15))).ok();
        let mut req = format!(
            "{} {} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n",
            r.method,
            r.target()
        );
        for (n, v) in &r.headers {
            req.push_str(&format!("{n}: {v}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\n\r\n", r.body.len()));
        s.write_all(req.as_bytes())
            .and_then(|()| s.write_all(&r.body))
            .map_err(|e| ExchangeError::Transport(e.to_string()))?;
        read_response(s)
    }
}

struct GoBackend {
    hosts: FakeBackend,
}

impl Backend for GoBackend {
    fn link(
        &self,
        ctx: &Arc<Ctx>,
        host: &hermitty_crypto::KeyId,
    ) -> Result<Box<dyn HostLink>, LinkError> {
        self.hosts.link(ctx, host)
    }

    fn exchange(&self, _: &Arc<Ctx>, _: &RelayUrl) -> Box<dyn Exchange> {
        Box::new(LoopbackExchange)
    }
}

#[test]
fn registration_against_the_go_relay_with_the_fake_provider() {
    let Some(repo) = services_repo() else {
        skip("the services repository is not checked out beside this one");
        return;
    };
    let dir = std::env::temp_dir().join(format!("mpush-go-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = match build_relay(&repo, &dir) {
        Ok(b) => b,
        Err(why) => {
            skip(&why);
            return;
        }
    };
    let record = dir.join("push.jsonl");
    let rec = record.to_string_lossy().into_owned();
    let Some((_relay, url)) = start(
        &bin,
        &dir,
        &["--push-providers", "fake", "--push-fake-record", &rec],
    ) else {
        skip("the relay did not start");
        return;
    };
    let now = crate::api::rt::Clock::now_ms(&crate::api::rt::SystemClock);
    let w = world_at("go", FakeRelay::new(None), &["one"], now);
    for s in w.backend.hosts.lock().unwrap().values_mut() {
        s.relay_url = url.clone();
    }
    let backend = Arc::new(GoBackend {
        hosts: FakeBackend {
            relay: FakeRelay::new(None),
            hosts: Mutex::new(w.backend.hosts.lock().unwrap().clone()),
            calls: Arc::clone(&w.backend.calls),
        },
    });
    set_backend(w.core.ctx(), backend);
    let relay = RelayUrl::parse(&url).unwrap();
    // The Phase 7 routes, when this relay has them.
    match relay::providers(&LoopbackExchange, &relay).unwrap() {
        Some(p) => {
            assert_eq!(p, vec!["fake".to_owned()]);
            assert_eq!(relay::vapid(&LoopbackExchange, &relay).unwrap(), None);
        }
        None => skip("this relay predates GET /v1/push/providers (checked the rest)"),
    }
    push_register(
        w.core.ctx(),
        PushRegistration {
            provider: PushProvider::Fake,
            token: "fake:TESTKEY-phone".into(),
        },
    )
    .wait(Duration::from_secs(20))
    .unwrap();
    let f = index::load(w.core.ctx()).unwrap();
    assert_eq!(
        f.relays.len(),
        1,
        "registered: {:?}",
        std::fs::read_to_string(dir.join("relay.log"))
    );
    let push_id: [u8; 16] =
        hermitty_relay_client::encoding::hex_decode(&f.relays[0].push_id).unwrap();
    assert!(w.backend.calls.lock().unwrap().contains(&(
        w.hosts[0].clone(),
        HostCall::Target(push_id, url.clone(), true)
    )));
    assert_eq!(
        host_push_state(w.core.ctx(), &w.hosts[0]),
        crate::api::PushState::On
    );
    // A second signed request (seq above the first), then the delete.
    push_unregister(w.core.ctx())
        .wait(Duration::from_secs(20))
        .unwrap();
    assert!(index::load(w.core.ctx()).unwrap().relays.is_empty());
    let ex = LoopbackExchange;
    // Deleting again is answered not_found, which counts as done.
    relay::delete(w.core.ctx(), &ex, &relay, &push_id, None).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
