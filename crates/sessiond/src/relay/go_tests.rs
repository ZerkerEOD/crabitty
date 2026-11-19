//! The relay service against the real Go relay (the services repository,
//! `cmd/relay`) through the real `net-fetch` helper, on 127.0.0.1 with a
//! temporary database: enrolment, heartbeats, a watch, `host.unreachable`
//! when the host stops without `bye`, `host.recovered` when it comes back,
//! and no alert after a clean stop. Skipped, with a message, when the
//! sibling checkout, a Go toolchain with the relay's modules already in its
//! cache (or vendored), or the plugin tool is missing. Nothing leaves this machine: the
//! relay listens on loopback and the build runs with `GOPROXY=off`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_crypto::MemoryKeyStore;
use crabitty_notify::{EventKind, HostRef};
use crabitty_session_proto::msg::{ControlMsg, HeartbeatResult, WatchRequest};

use super::tests::{Captured, TempDir, wait_for};
use super::{RelayOptions, RelayService};
use crate::msg::Bus;

/// `<ENV_PREFIX>_SERVICES_REPO`, else the sibling checkout
/// `<repository>/../<binary>-services`.
fn services_repo() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(format!("{}_SERVICES_REPO", crabitty_brand::ENV_PREFIX)) {
        return Some(PathBuf::from(p));
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let p = manifest
        .parent()?
        .parent()?
        .parent()?
        .join(format!("{}-services", crabitty_brand::BINARY_NAME));
    p.join("cmd/relay").is_dir().then_some(p)
}

fn plugin_tool() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let p = exe
        .parent()?
        .parent()?
        .join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME);
    p.is_file().then_some(p)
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

/// Builds the relay offline; `Err(why)` to skip.
fn build_relay(repo: &Path, out: &Path) -> Result<PathBuf, String> {
    let bin = out.join(crabitty_brand::RELAY_BINARY_NAME);
    let child = Command::new("go")
        .args(["build", "-trimpath", "-o"])
        .arg(&bin)
        .arg("./cmd/relay")
        .current_dir(repo)
        .env("GOPROXY", "off")
        // A `vendor/` directory, when the checkout has one, is used as is.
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

struct Relay {
    child: Child,
    url: String,
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_relay(bin: &Path, dir: &Path) -> Relay {
    use std::os::unix::fs::PermissionsExt as _;
    let tokens = dir.join("tokens.txt");
    std::fs::write(&tokens, "go-token-1\ngo-token-2\n").unwrap();
    std::fs::set_permissions(&tokens, std::fs::Permissions::from_mode(0o600)).unwrap();
    let ready = dir.join("ready");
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
        .arg("--enroll-tokens")
        .arg(&tokens)
        .arg("--ready-file")
        .arg(&ready)
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(dir.join("relay.log")).unwrap())
        .spawn()
        .unwrap();
    let mut relay = Relay {
        child,
        url: String::new(),
    };
    wait_for("the relay to listen", Duration::from_secs(30), || {
        std::fs::read_to_string(&ready)
            .ok()
            .and_then(|s| s.lines().next().map(str::to_string))
            .is_some_and(|a| {
                relay.url = format!("http://{a}");
                !a.is_empty()
            })
    });
    relay
}

struct Node {
    store: Arc<MemoryKeyStore>,
    bus: Arc<Captured>,
    svc: Arc<RelayService>,
    host: HostRef,
    dir: PathBuf,
}

fn node(tool: &Path, dir: &Path, name: &str, store: Arc<MemoryKeyStore>) -> Node {
    let dir = dir.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let host = HostRef {
        id: if name == "host" {
            "1111111111111111".into()
        } else {
            "2222222222222222".into()
        },
        label: name.into(),
        tags: vec![],
    };
    // This test only: plain http to the loopback relay needs no opt-in,
    // but the opt-in path must not break it.
    let config = crabitty_config::remote::Relay {
        interval: crabitty_config::units::Duration::from_secs(1),
        deadline: crabitty_config::units::Duration::from_secs(3),
        allow_http_private: true,
        ..Default::default()
    };
    let bus = Arc::new(Captured::default());
    let mut o = RelayOptions::new(
        dir.clone(),
        Some(Arc::clone(&store) as Arc<dyn crabitty_crypto::KeyStore>),
        host.clone(),
        config,
    );
    o.tool = Some(tool.to_path_buf());
    o.bus = Some(Arc::clone(&bus) as Arc<dyn Bus>);
    o.poll_wait_s = 1;
    Node {
        store,
        bus,
        svc: RelayService::start(o).unwrap(),
        host,
        dir,
    }
}

#[test]
fn against_the_go_relay() {
    const TEST: &str = "relay::go_tests::against_the_go_relay";
    let Some(repo) = services_repo() else {
        crate::testing::skip(
            TEST,
            "the services repository is not checked out beside this one",
        );
        return;
    };
    let Some(tool) = plugin_tool() else {
        crate::testing::skip(
            TEST,
            &format!(
                "{} is not built beside the tests (`cargo build --bins`)",
                crabitty_brand::PLUGIN_TOOL_BINARY_NAME
            ),
        );
        return;
    };
    let tmp = TempDir::new("go");
    let bin = match build_relay(&repo, &tmp.0) {
        Ok(b) => b,
        Err(why) => {
            crate::testing::skip(TEST, &why);
            return;
        }
    };
    let relay = start_relay(&bin, &tmp.0);
    let host_store = Arc::new(MemoryKeyStore::default());
    let host = node(&tool, &tmp.0, "host", Arc::clone(&host_store));
    let watcher = node(
        &tool,
        &tmp.0,
        "watcher",
        Arc::new(MemoryKeyStore::default()),
    );
    // Enrolment through the helper.
    let r = host.svc.answer(
        true,
        ControlMsg::RelayEnroll {
            url: relay.url.clone(),
            token: "go-token-1".into(),
        },
    );
    assert_eq!(r, ControlMsg::Done, "{r:?}");
    wait_for("a heartbeat accepted", Duration::from_secs(10), || {
        matches!(
            crate::msg::RelayPort::status(&*host.svc)
                .enrollment
                .map(|e| e.last),
            Some(HeartbeatResult::Ok { .. })
        )
    });
    // The watch handshake.
    let ControlMsg::IdentityKey { public, .. } =
        watcher.svc.answer(true, ControlMsg::IdentityRequest)
    else {
        panic!("no identity");
    };
    let ControlMsg::WatchGranted(g) = host.svc.answer(
        true,
        ControlMsg::WatchRequest(WatchRequest {
            device_key: public,
            watcher_label: "desk".into(),
        }),
    ) else {
        panic!("no grant");
    };
    assert_eq!(g.deadline_s, 3);
    assert_eq!(
        watcher
            .svc
            .answer(true, ControlMsg::WatchInstall { granted: g }),
        ControlMsg::Done
    );
    // The helper sends the inbox's request-targets (with their query)
    // unchanged: the watcher's half runs for real.
    assert!(
        helper_passes_queries(&tool, &relay.url),
        "the net-fetch helper refuses a request-target with a query"
    );
    let relay_log = || std::fs::read_to_string(tmp.0.join("relay.log")).unwrap_or_default();
    let fired = |kind: &str| {
        relay_log()
            .lines()
            .filter(|l| l.contains(&format!("\"msg\":\"{kind}\"")))
            .count()
    };
    // Some polls of an empty inbox.
    std::thread::sleep(Duration::from_secs(3));
    assert!(watcher.bus.0.lock().unwrap().is_empty());
    // The host stops without `bye` (as when its network dies).
    host.svc.stop(false);
    drop(host);
    wait_for(
        "the watcher's host.unreachable",
        Duration::from_secs(3 + 1 + 10),
        || !watcher.bus.of(EventKind::HostUnreachable).is_empty(),
    );
    assert_eq!(fired("unreachable"), 1, "{}", relay_log());
    let e = &watcher.bus.of(EventKind::HostUnreachable)[0];
    assert_eq!(
        (e.host.id.as_str(), e.host.label.as_str()),
        ("1111111111111111", "host")
    );
    // The watcher's status shows it too.
    assert!(
        crate::msg::RelayPort::status(&*watcher.svc)
            .watching
            .iter()
            .any(|w| w.unreachable && w.host_id == "1111111111111111"),
        "{:?}",
        crate::msg::RelayPort::status(&*watcher.svc)
    );
    // It comes back: its next life heartbeats from the stored state and
    // the watcher raises `host.recovered`.
    let host = node(&tool, &tmp.0, "host", Arc::clone(&host_store));
    wait_for(
        "the watcher's host.recovered",
        Duration::from_secs(15),
        || !watcher.bus.of(EventKind::HostRecovered).is_empty(),
    );
    let e = &watcher.bus.of(EventKind::HostRecovered)[0];
    assert_eq!(e.host.id.as_str(), "1111111111111111");
    // A clean stop sends `bye`: no alert after the deadline.
    host.svc.stop(true);
    std::thread::sleep(Duration::from_secs(3 + 3));
    assert_eq!(fired("unreachable"), 1, "{}", relay_log());
    assert_eq!(watcher.bus.of(EventKind::HostUnreachable).len(), 1);
    assert_eq!(watcher.bus.of(EventKind::HostRecovered).len(), 1);
    let _ = (&host.store, &host.host, &host.dir);
    watcher.svc.stop(true);
    drop(relay);
}

/// Whether the helper sends a request-target with a query (the inbox's).
fn helper_passes_queries(tool: &Path, url: &str) -> bool {
    use crabitty_relay_client::{Exchange as _, ExchangeError, HttpRequest, RelayUrl};
    let ex = super::HelperExchange {
        tool: tool.to_path_buf(),
        policy: super::AddressPolicy {
            origin: RelayUrl::parse(url).unwrap(),
            allow_http_private: false,
            resolver: Arc::new(super::SystemResolver),
        },
        timeout: Duration::from_secs(5),
        cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        max_body: crate::relay::exchange::MAX_ANSWER_BODY,
    };
    let r = ex.exchange(HttpRequest {
        method: "GET".into(),
        url: format!("{url}/v1/inbox?after=0&wait=0"),
        headers: vec![],
        body: vec![],
    });
    !matches!(r, Err(ExchangeError::Policy(ref m)) if m.contains("query"))
}
