//! Test doubles of the broker service (supporter-services 23.3): a fake
//! link and connector (no network), a routing-id store, a registry with
//! revocation listeners and a deny list, a service agent holding a grant,
//! an in-process splice standing in for the broker's data path, and the
//! Go broker built offline from the services checkout when it is present.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crabitty_broker_client::{BrokerState, BrokerUrl, RendezvousSink};
use crabitty_crypto::{KeyId, PublicKey};
use crabitty_grant::Grant;
use crabitty_session_proto::msg::{ControlMsg, RotationStep};
use crabitty_session_transport::{PeerInfo, Role};
use crabitty_ws::WsStream;
use crabitty_ws::frame::{Frame, Opcode};

use super::RoutingIds;
use super::link::{Connector, Link, LinkStart, ReconnectHook};
use crate::listen::testkit::FakeDevices;
use crate::msg::{ConnId, DevicesPort, ExporterSource, ServicesPort};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ------------------------------------------------------------ the link

/// A link that records what the service did with it.
pub struct FakeLink {
    pub state: Mutex<BrokerState>,
    pub denies: Mutex<Vec<Vec<[u8; 16]>>>,
    pub grants: Mutex<Vec<Option<String>>>,
    pub refusal: Mutex<Option<(String, Option<String>)>>,
    pub stopped: Mutex<bool>,
    pub start_grant: Option<String>,
    pub key: PublicKey,
    pub rid: [u8; 16],
    pub url: BrokerUrl,
    pub hook: ReconnectHook,
    pub sink: Arc<dyn RendezvousSink>,
}

impl FakeLink {
    /// Every id queued so far, in order.
    pub fn denied(&self) -> Vec<[u8; 16]> {
        lock(&self.denies).iter().flatten().copied().collect()
    }

    pub fn register(&self) {
        *lock(&self.state) = BrokerState::Registered {
            routing_id: self.rid,
        };
    }

    pub fn is_stopped(&self) -> bool {
        *lock(&self.stopped)
    }
}

impl Link for FakeLink {
    fn state(&self) -> BrokerState {
        if self.is_stopped() {
            return BrokerState::Off;
        }
        lock(&self.state).clone()
    }
    fn deny(&self, tids: Vec<[u8; 16]>) {
        lock(&self.denies).push(tids);
    }
    fn set_grant(&self, grant: Option<String>) {
        lock(&self.grants).push(grant);
    }
    fn last_refusal(&self) -> Option<(String, Option<String>)> {
        lock(&self.refusal).clone()
    }
    fn limits(&self) -> BTreeMap<String, u64> {
        BTreeMap::new()
    }
    fn counters(&self) -> (u64, u64) {
        (0, 0)
    }
    fn stop(&self) {
        *lock(&self.stopped) = true;
    }
}

/// Starts [`FakeLink`]s and keeps them.
#[derive(Default)]
pub struct FakeConnector {
    pub links: Mutex<Vec<Arc<FakeLink>>>,
}

impl FakeConnector {
    pub fn count(&self) -> usize {
        lock(&self.links).len()
    }

    pub fn last(&self) -> Arc<FakeLink> {
        lock(&self.links)
            .last()
            .cloned()
            .expect("a link was started")
    }
}

impl Connector for FakeConnector {
    fn start(&self, s: LinkStart) -> Arc<dyn Link> {
        let l = Arc::new(FakeLink {
            state: Mutex::new(BrokerState::Connecting),
            denies: Mutex::new(Vec::new()),
            grants: Mutex::new(Vec::new()),
            refusal: Mutex::new(None),
            stopped: Mutex::new(false),
            start_grant: s.grant,
            key: s.key.public(),
            rid: s.routing_id,
            url: s.url,
            hook: s.before_reconnect,
            sink: s.sink,
        });
        lock(&self.links).push(Arc::clone(&l));
        l
    }
}

// ------------------------------------------------------------ routing ids

/// A routing-id store in memory.
#[derive(Default)]
pub struct FakeRoutes {
    pub rid: Mutex<Option<[u8; 16]>>,
    pub rotations: AtomicU64,
}

impl RoutingIds for FakeRoutes {
    fn routing_id(&self) -> Result<[u8; 16], String> {
        let mut g = lock(&self.rid);
        if g.is_none() {
            *g = Some(crabitty_crypto::random().map_err(|e| e.to_string())?);
        }
        Ok(g.unwrap_or_default())
    }

    fn rotate_routing_id(&self) -> Result<[u8; 16], String> {
        let r: [u8; 16] = crabitty_crypto::random().map_err(|e| e.to_string())?;
        *lock(&self.rid) = Some(r);
        self.rotations.fetch_add(1, Ordering::SeqCst);
        Ok(r)
    }
}

// ------------------------------------------------------------ registry

/// A revocation listener.
pub type RevokeFn = Box<dyn Fn(KeyId) + Send + Sync>;

/// The listener's fake registry with revocation listeners, a deny list and
/// a refusal switch.
pub struct Devices {
    pub inner: Arc<FakeDevices>,
    pub listeners: Mutex<Vec<RevokeFn>>,
    pub denied: Mutex<Vec<([u8; 16], u64)>>,
    pub refused: Mutex<Option<String>>,
}

impl Devices {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: FakeDevices::accepting(),
            listeners: Mutex::new(Vec::new()),
            denied: Mutex::new(Vec::new()),
            refused: Mutex::new(None),
        })
    }

    /// Removes a device and runs the listeners (4.4).
    pub fn revoke(&self, id: KeyId) {
        // FakeDevices has no removal: a revoked key is modelled by the
        // listeners seeing an id that is not registered.
        for f in lock(&self.listeners).iter() {
            f(id);
        }
    }
}

impl DevicesPort for Devices {
    fn lookup(&self, key: &PublicKey) -> Option<(Role, bool)> {
        self.inner.lookup(key)
    }
    fn answer(
        &self,
        peer: &PeerInfo,
        conn: ConnId,
        c: ControlMsg,
        tls: Option<&dyn ExporterSource>,
    ) -> ControlMsg {
        self.inner.answer(peer, conn, c, tls)
    }
    fn on_revoke(&self, f: Box<dyn Fn(KeyId) + Send + Sync>) {
        lock(&self.listeners).push(f);
    }
    fn pair(
        &self,
        key: &PublicKey,
        peer: &PeerInfo,
        c: ControlMsg,
        tls: &dyn ExporterSource,
    ) -> (ControlMsg, Option<PeerInfo>) {
        self.inner.pair(key, peer, c, tls)
    }
    fn refused(&self) -> Option<String> {
        lock(&self.refused).clone()
    }
    fn registered(&self, id: &KeyId) -> bool {
        self.inner.registered(id)
    }
    fn denied_tickets(&self) -> Vec<([u8; 16], u64)> {
        lock(&self.denied).clone()
    }
    fn daemon_rotation(&self) -> Option<ControlMsg> {
        None
    }
    fn set_push(
        &self,
        id: &KeyId,
        push: Option<crabitty_pairing::PushEntry>,
    ) -> Result<(), String> {
        self.inner.set_push(id, push)
    }
    fn set_notify_epoch(&self, id: &KeyId, epoch: u32) -> Result<(), String> {
        self.inner.set_notify_epoch(id, epoch)
    }
    fn rotate_daemon(&self, step: RotationStep) -> ControlMsg {
        self.inner.rotate_daemon(step)
    }
}

// ------------------------------------------------------------ service agent

/// A service agent that holds one tunnel grant (or none).
#[derive(Default)]
pub struct FakeServices {
    pub grant: Mutex<Option<String>>,
    pub asked: AtomicU64,
}

impl ServicesPort for FakeServices {
    fn answer(&self, _peer: &PeerInfo, _c: ControlMsg) -> ControlMsg {
        ControlMsg::Done
    }
    fn tunnel_grant(&self) -> Option<Grant> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        lock(&self.grant)
            .as_deref()
            .and_then(|g| Grant::parse(g).ok())
    }
    fn reconfigure(&self, _cfg: &crabitty_config::Config) {}
    fn stop(&self) {}
}

/// A tunnel grant for `sub` signed by a throw-away test key.
pub fn tunnel_grant(key: &crabitty_grant::testing::TestGrantKey, sub: KeyId) -> String {
    let now = crate::persist::now_ms() / 1000;
    key.sign(&crabitty_grant::testing::Claims {
        svc: crabitty_grant::Service::Tunnel,
        sub,
        acct: [0; 16],
        iat: now,
        exp: now + 3600,
        lim: BTreeMap::new(),
    })
}

// ------------------------------------------------------------ splice

/// Two client-side WebSocket streams joined by an in-process splice that
/// forwards each side's messages to the other (as the broker does, 8.1):
/// the first for the daemon, the second for the device.
pub fn ws_pair() -> (WsStream, WsStream) {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
    let addr = l.local_addr().expect("addr");
    let a = TcpStream::connect(addr).expect("connect");
    let (a_srv, _) = l.accept().expect("accept");
    let b = TcpStream::connect(addr).expect("connect");
    let (b_srv, _) = l.accept().expect("accept");
    for (from, to) in [
        (
            a_srv.try_clone().expect("clone"),
            b_srv.try_clone().expect("clone"),
        ),
        (b_srv, a_srv),
    ] {
        std::thread::spawn(move || relay(from, to));
    }
    (
        crabitty_ws::fuzz::stream(Box::new(a), Vec::new()),
        crabitty_ws::fuzz::stream(Box::new(b), Vec::new()),
    )
}

/// Reads masked client frames from `from`, writes them unmasked to `to`.
fn relay(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 64 << 10];
    loop {
        while let Some((f, _, used)) = crabitty_ws::fuzz::decode_client(&buf) {
            buf.drain(..used);
            let close = f.opcode == Opcode::Close;
            let out = crabitty_ws::fuzz::encode_server(&Frame {
                fin: f.fin,
                opcode: f.opcode,
                payload: f.payload,
            });
            if to.write_all(&out).is_err() || close {
                let _ = to.shutdown(std::net::Shutdown::Write);
                return;
            }
        }
        match from.read(&mut chunk) {
            Ok(0) | Err(_) => {
                let _ = to.shutdown(std::net::Shutdown::Both);
                return;
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

// ------------------------------------------------------------ the Go broker

fn services_repo() -> Option<PathBuf> {
    let var = format!("{}_SERVICES_REPO", crabitty_brand::ENV_PREFIX);
    if let Some(repo) = std::env::var_os(&var) {
        return Some(PathBuf::from(repo)).filter(|p| p.join("cmd/broker").is_dir());
    }
    let dir = format!("{}-services", crabitty_brand::DIR_NAME);
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join(&dir))
        .find(|p| p.join("cmd/broker").is_dir())
}

fn scratch() -> PathBuf {
    std::env::temp_dir().join(format!(
        "{}-sessiond-broker-{}",
        crabitty_brand::DIR_NAME,
        std::process::id()
    ))
}

/// The Go broker binary, built offline once per test process; `None` when
/// the services checkout is absent (the test skips with a message).
///
/// # Panics
/// When the checkout is present but the offline build fails (the gate's
/// container has both, so a skip there would hide a failure).
pub fn go_broker() -> Option<PathBuf> {
    static BUILT: OnceLock<Option<Result<PathBuf, String>>> = OnceLock::new();
    let r = BUILT.get_or_init(|| {
        let repo = services_repo()?;
        let dir = scratch();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return Some(Err(e.to_string()));
        }
        let bin = dir.join(crabitty_brand::BROKER_BINARY_NAME);
        let out = Command::new("go")
            .args(["build", "-trimpath", "-o"])
            .arg(&bin)
            .arg("./cmd/broker")
            .current_dir(&repo)
            .env("GOPROXY", "off")
            .env("GOFLAGS", "")
            .env("GOTOOLCHAIN", "local")
            .env("CGO_ENABLED", "0")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output();
        match out {
            Err(e) => Some(Err(format!("no Go toolchain ({e})"))),
            Ok(o) if !o.status.success() || !bin.is_file() => Some(Err(format!(
                "the Go broker did not build offline: {}",
                String::from_utf8_lossy(&o.stderr)
                    .lines()
                    .take(5)
                    .collect::<Vec<_>>()
                    .join(" | ")
            ))),
            Ok(_) => Some(Ok(bin)),
        }
    });
    match r {
        None => None,
        Some(Ok(p)) => Some(p.clone()),
        Some(Err(e)) => panic!("the services checkout is present but {e}"),
    }
}

/// Says why a Go run is skipped.
pub fn skip_go(test: &str) {
    // Through the shared skip (standard error and the gate's skip log).
    crate::testing::skip(
        test,
        &format!(
            "the Go broker run: the services checkout was not found (set {}_SERVICES_REPO)",
            crabitty_brand::ENV_PREFIX
        ),
    );
}

static UNIQUE: AtomicU64 = AtomicU64::new(0);

/// A Go broker on loopback (authorizer `none`), killed when dropped.
pub struct GoBroker {
    child: Child,
    pub addr: SocketAddr,
    dir: PathBuf,
}

impl GoBroker {
    /// Starts one on `listen` (`127.0.0.1:0` for any port).
    ///
    /// # Panics
    /// When it does not start.
    pub fn start(bin: &Path, listen: &str) -> Self {
        let dir = scratch().join(format!("run-{}", UNIQUE.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("run dir");
        #[cfg(unix)]
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("run dir mode");
        let key = dir.join("grant.key");
        let st = Command::new(bin)
            .args(["grant-key", "new", "--out"])
            .arg(&key)
            .stdout(Stdio::null())
            .status()
            .expect("grant-key new");
        assert!(st.success(), "grant-key new");
        let ready = dir.join("ready");
        let log = std::fs::File::create(dir.join("stderr.log")).expect("log");
        let mut child = Command::new(bin)
            .args(["serve", "--listen", listen, "--grant-key"])
            .arg(&key)
            .arg("--ready-file")
            .arg(&ready)
            .args([
                "--log-ip=false",
                "--upgrades-per-minute",
                "0",
                "--authorizer",
                "none",
            ])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("spawn the Go broker");
        let end = Instant::now() + Duration::from_secs(10);
        let addr = loop {
            if let Ok(s) = std::fs::read_to_string(&ready)
                && let Some(l) = s.lines().next()
                && let Ok(a) = l.trim().parse::<SocketAddr>()
            {
                break a;
            }
            if let Ok(Some(st)) = child.try_wait() {
                panic!(
                    "the Go broker exited {st}: {}",
                    std::fs::read_to_string(dir.join("stderr.log")).unwrap_or_default()
                );
            }
            assert!(Instant::now() < end, "the Go broker did not get ready");
            std::thread::sleep(Duration::from_millis(20));
        };
        Self { child, addr, dir }
    }

    /// Its URL in the tunnel service form (plain, to loopback).
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }
}

impl Drop for GoBroker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
