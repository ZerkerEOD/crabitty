//! Shared by the Phase 7 exit tests (mobile spec 20.4): a phone built
//! from the real phone core (`MobileCore::with_clock`) with fake platform
//! objects (a software signer whose keys the test can read, a key store
//! whose entries the test can list, WebPKI trust, recording events), the
//! real daemon (`TestDaemon` with its loopback TLS listener), invitations,
//! and the Go services of the services repository built offline and run
//! on 127.0.0.1 (the broker with its tap, the fake entitlement server, the
//! relay with its `fake` push provider): a trimmed copy of the Phase 6
//! exit helpers (`sessiond/tests/exit6_go`, `exit6_common`), which this
//! crate cannot include because they name crates outside its graph.
//!
//! Skips: without the services checkout (`<ENV_PREFIX>_SERVICES_REPO`, else
//! the sibling checkout) or without Go, a test says why on a `skipping:`
//! line through `crabitty_sessiond::testing::skip` and returns. With both,
//! a failed build fails the test (the remote runner has both).

#![allow(
    dead_code,
    missing_docs,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

#[path = "../../../sync/conformance/http.rs"]
pub mod http;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::io::Read as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use crabitty_crypto::{Identity, PublicKey};
use crabitty_grant::{GrantOutcome, Service, ServiceUrl, Subject, SubjectClass};
use crabitty_mobile_core::api::rt::{Clock, SystemClock};
use crabitty_mobile_core::testing::{
    ManualClock, RecordingCoreEvents, RecordingTerminalEvents, TestTrust, config,
};
use crabitty_mobile_core::{
    AttachOptions, AttachTarget, HardwareLevel, HostSummary, MobileCore, PlatformError,
    PlatformKeyStore, PlatformSigner, TerminalSession,
};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{ControlMsg, DeviceRole, InviteVia, Platform, ServiceKind};
use crabitty_sessiond::testing::{TestConn, TestDaemon, TestOptions, private_root};

/// How long one step may take on a loaded CI host (a Go build, a service
/// start, a dial with its backoff).
pub const SLOW: Duration = Duration::from_secs(60);
/// A short step (an answer on loopback).
pub const T: Duration = Duration::from_secs(30);

// ------------------------------------------------------------ waiting

/// Polls `f` until it holds; panics with `what` after `limit`.
pub fn until(what: &str, limit: Duration, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + limit;
    while !f() {
        assert!(Instant::now() < end, "not within {limit:?}: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Polls `f` until it gives `Some`; panics with `what` after `limit`.
pub fn until_some<R>(what: &str, limit: Duration, mut f: impl FnMut() -> Option<R>) -> R {
    let end = Instant::now() + limit;
    loop {
        if let Some(r) = f() {
            return r;
        }
        assert!(Instant::now() < end, "not within {limit:?}: {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Runs one of the core's `async` methods to its end on this thread (the
/// core's pool does the work; the future only waits). Panics after
/// [`SLOW`].
pub fn wait<F: Future>(f: F) -> F::Output {
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut f = std::pin::pin!(f);
    let end = Instant::now() + SLOW;
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        assert!(
            Instant::now() < end,
            "a core call did not finish within {SLOW:?}"
        );
        std::thread::park_timeout(Duration::from_millis(50));
    }
}

/// Wall-clock milliseconds.
pub fn now_ms() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

/// Says why a test skips (the exit script reports it; never a pass).
pub fn skip(test: &str, why: &str) {
    crabitty_sessiond::testing::skip(test, why);
}

// ------------------------------------------------------- platform fakes

/// A `PlatformSigner` with software keys whose public halves the test can
/// read (the device key's id names the device to the daemon and in the
/// `fake` push token).
#[derive(Default)]
pub struct TestSigner {
    keys: Mutex<BTreeMap<String, Arc<Identity>>>,
}

impl TestSigner {
    /// The identity under `alias`, if it was made.
    pub fn identity(&self, alias: &str) -> Option<Arc<Identity>> {
        self.keys.lock().unwrap().get(alias).cloned()
    }

    /// The device key (`api::platform::DEVICE_KEY_ALIAS`).
    pub fn device(&self) -> Arc<Identity> {
        self.identity(crabitty_mobile_core::api::platform::DEVICE_KEY_ALIAS)
            .expect("the device key was made")
    }
}

fn failed(m: impl Into<String>) -> PlatformError {
    PlatformError::Failed { detail: m.into() }
}

impl PlatformSigner for TestSigner {
    fn ensure_key(&self, alias: String) -> Result<Vec<u8>, PlatformError> {
        let mut k = self.keys.lock().unwrap();
        if !k.contains_key(&alias) {
            let id = Identity::generate().map_err(|e| failed(e.to_string()))?;
            k.insert(alias.clone(), Arc::new(id));
        }
        Ok(k[&alias].public().sec1().to_vec())
    }

    fn sign(&self, alias: String, message: Vec<u8>) -> Result<Vec<u8>, PlatformError> {
        let id = self.identity(&alias).ok_or_else(|| failed("no such key"))?;
        let sig = id.try_sign(&message).map_err(|e| failed(e.to_string()))?;
        Ok(crabitty_mobile_core::api::platform::fixed_to_der(&sig))
    }

    fn delete_key(&self, alias: String) -> Result<(), PlatformError> {
        self.keys.lock().unwrap().remove(&alias);
        Ok(())
    }

    fn hardware_level(&self, _alias: String) -> HardwareLevel {
        HardwareLevel::Software
    }
}

/// A `PlatformKeyStore` in memory whose entries the test can list (E9:
/// every secret the phone holds is in here and nowhere else).
#[derive(Default)]
pub struct ListKeyStore {
    entries: Mutex<BTreeMap<(String, String), String>>,
}

impl ListKeyStore {
    /// Every `(service, name, value)`.
    pub fn entries(&self) -> Vec<(String, String, String)> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .map(|((s, n), v)| (s.clone(), n.clone(), v.clone()))
            .collect()
    }

    /// The value under `(service, name)`.
    pub fn value(&self, service: &str, name: &str) -> Option<String> {
        self.entries
            .lock()
            .unwrap()
            .get(&(service.to_owned(), name.to_owned()))
            .cloned()
    }
}

impl PlatformKeyStore for ListKeyStore {
    fn get(&self, service: String, name: String) -> Result<Option<String>, PlatformError> {
        Ok(self.entries.lock().unwrap().get(&(service, name)).cloned())
    }

    fn set(&self, service: String, name: String, value: String) -> Result<(), PlatformError> {
        self.entries.lock().unwrap().insert((service, name), value);
        Ok(())
    }

    fn delete(&self, service: String, name: String) -> Result<(), PlatformError> {
        self.entries.lock().unwrap().remove(&(service, name));
        Ok(())
    }

    fn purge(&self, service: String) -> Result<u32, PlatformError> {
        let mut e = self.entries.lock().unwrap();
        let before = e.len();
        e.retain(|(s, _), _| *s != service);
        Ok(u32::try_from(before - e.len()).unwrap_or(u32::MAX))
    }
}

// ------------------------------------------------------------- the phone

/// One phone: the real core with the fakes, its private directory.
pub struct Phone {
    pub core: Arc<MobileCore>,
    pub events: Arc<RecordingCoreEvents>,
    pub store: Arc<ListKeyStore>,
    pub signer: Arc<TestSigner>,
    /// The clock the core runs on when the test moves time.
    pub clock: Option<Arc<ManualClock>>,
    pub dir: PathBuf,
}

impl Drop for Phone {
    fn drop(&mut self) {
        self.core.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Phone {
    /// A phone on the system clock.
    pub fn new(name: &str) -> Self {
        Self::build(name, None)
    }

    /// A phone whose clock starts at the real wall clock and moves only
    /// when the test says so (ticket renewal at 6 h, expiry).
    pub fn with_manual_clock(name: &str) -> Self {
        Self::build(name, Some(Arc::new(ManualClock::new(now_ms()))))
    }

    fn build(name: &str, clock: Option<Arc<ManualClock>>) -> Self {
        let dir = private_root().expect("phone directory");
        let mut cfg = config(&dir);
        cfg.device_name = name.into();
        let events = Arc::new(RecordingCoreEvents::default());
        let store = Arc::new(ListKeyStore::default());
        let signer = Arc::new(TestSigner::default());
        let c: Arc<dyn Clock> = match &clock {
            Some(m) => m.clone(),
            None => Arc::new(SystemClock),
        };
        let core = MobileCore::with_clock(
            cfg,
            signer.clone(),
            store.clone(),
            Arc::new(TestTrust::new(&[])),
            events.clone(),
            c,
        )
        .expect("the phone core starts");
        Self {
            core,
            events,
            store,
            signer,
            clock,
            dir,
        }
    }

    /// The state directory (`CoreConfig::state_dir`).
    pub fn state_dir(&self) -> PathBuf {
        self.dir.join("state")
    }

    /// Pairs from a pairing URI (5.3).
    pub fn pair(&self, uri: &str) -> HostSummary {
        wait(self.core.pair(uri.to_owned())).expect("paired")
    }

    /// Attaches with the recording events.
    pub fn attach(
        &self,
        host: &str,
        target: AttachTarget,
        read_only: bool,
    ) -> Result<(Arc<TerminalSession>, Arc<RecordingTerminalEvents>), crabitty_mobile_core::CoreError>
    {
        let ev = Arc::new(RecordingTerminalEvents::default());
        let t = wait(self.core.attach(
            host.to_owned(),
            AttachOptions {
                target,
                read_only,
                follow: true,
                detach_others: false,
            },
            ev.clone(),
        ))?;
        Ok((t, ev))
    }

    /// The device key's id (hex), once the key exists.
    pub fn device_key_id(&self) -> String {
        self.core.device_fingerprint().expect("the device key");
        self.signer.device().key_id().hex()
    }

    /// Every file under the phone's directory with its bytes.
    pub fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
        files_under(&self.dir)
            .into_iter()
            .filter_map(|p| std::fs::read(&p).ok().map(|b| (p, b)))
            .collect()
    }
}

// ------------------------------------------------------------- the daemon

/// Loopback limits for tests that pair and connect many times a minute.
pub fn relaxed() -> crabitty_sessiond::listen::NetLimits {
    let r = crabitty_sessiond::listen::Rate {
        per_minute: 600,
        burst: 200,
    };
    crabitty_sessiond::listen::NetLimits {
        per_addr_handshakes: r,
        per_addr_unpaired: r,
        ..crabitty_sessiond::listen::NetLimits::default()
    }
}

/// A test daemon with scripted panes, its own services and registry, and
/// its TLS listener on loopback; `extra` adjusts the options.
pub fn tls_daemon(extra: impl FnOnce(&mut TestOptions)) -> TestDaemon {
    let mut o = TestOptions {
        scripted: true,
        services: true,
        tls_listen: Some("127.0.0.1:0".parse().expect("address")),
        net_limits: Some(relaxed()),
        ..TestOptions::default()
    };
    extra(&mut o);
    TestDaemon::start_with(o).expect("test daemon")
}

/// The wire role of the interface's role.
pub fn wire_role(r: crabitty_mobile_core::DeviceRole) -> DeviceRole {
    match r {
        crabitty_mobile_core::DeviceRole::ReadOnly => DeviceRole::ReadOnly,
        crabitty_mobile_core::DeviceRole::ReadWrite => DeviceRole::ReadWrite,
        crabitty_mobile_core::DeviceRole::Admin => DeviceRole::Admin,
    }
}

/// An invitation (`InviteCreate` from the local admin).
pub struct Inv {
    pub inv_id: [u8; 16],
    pub secret: [u8; 32],
    pub uri: String,
}

/// `InviteCreate` with these routes.
pub fn invite(
    admin: &TestConn,
    role: crabitty_mobile_core::DeviceRole,
    tls: bool,
    broker: bool,
    join: bool,
) -> Inv {
    admin.send(ControlMsg::InviteCreate {
        role: wire_role(role),
        ttl_s: 300,
        via: InviteVia { tls, broker },
        join,
    });
    match admin.expect("Invitation", |m| {
        matches!(m, ControlMsg::Invitation { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Invitation {
            inv_id,
            secret,
            uri,
            ..
        } => Inv {
            inv_id,
            secret,
            uri,
        },
        m => panic!("{m:?}"),
    }
}

/// A detached session named `name`; its id.
pub fn session(admin: &TestConn, name: &str) -> crabitty_session_proto::ids::SessionId {
    admin.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: None,
        attach: None,
    });
    match admin.expect("Created", |m| {
        matches!(m, ControlMsg::Created { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Created { session, .. } => session,
        m => panic!("{m:?}"),
    }
}

/// The newest scripted pane.
pub fn last_pane(td: &TestDaemon) -> crabitty_session_proto::ids::PaneId {
    *td.scripts().started().last().expect("a pane")
}

/// Whether `needle` occurs in `hay`.
pub fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// Every regular file under `dir`, recursively (links not followed).
pub fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(t) if t.is_file() => out.push(e.path()),
                _ => {}
            }
        }
    }
    out
}

// ------------------------------------------------------------ Go services

/// The services checkout: `<ENV_PREFIX>_SERVICES_REPO`, else a
/// `<dir>-services` beside an ancestor of this crate.
pub fn services_repo() -> Option<PathBuf> {
    let ok = |p: &Path| p.join("go.mod").is_file() && p.join("cmd").is_dir();
    let var = format!("{}_SERVICES_REPO", crabitty_brand::ENV_PREFIX);
    if let Some(p) = std::env::var_os(var) {
        return Some(PathBuf::from(p)).filter(|p| ok(p));
    }
    let dir = format!("{}-services", crabitty_brand::DIR_NAME);
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join(&dir))
        .find(|p| ok(p))
}

/// Whether `go` runs.
pub fn go_present() -> bool {
    Command::new("go")
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// `./cmd/<cmd>` of the services checkout (with `tags`), built offline
/// once per process. `Err(why)` to skip without the checkout or Go; with
/// both, a failed build panics.
pub fn go_binary(cmd: &str, tags: &str) -> Result<PathBuf, String> {
    static BUILT: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    let Some(repo) = services_repo() else {
        return Err(format!(
            "the services checkout was not found (set {}_SERVICES_REPO)",
            crabitty_brand::ENV_PREFIX
        ));
    };
    if !repo.join("cmd").join(cmd).is_dir() {
        return Err(format!("the services checkout has no cmd/{cmd}"));
    }
    if !go_present() {
        return Err("no Go toolchain on PATH".into());
    }
    let key = format!("{cmd}|{tags}");
    let mut built = BUILT
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(p) = built.get(&key) {
        return Ok(p.clone());
    }
    let dir = DIR.get_or_init(|| private_root().expect("build directory"));
    let out_dir = dir.join(if tags.is_empty() { "plain" } else { tags });
    std::fs::create_dir_all(&out_dir).expect("build directory");
    let bin = out_dir.join(cmd);
    let mut c = Command::new("go");
    c.args(["build", "-trimpath"]);
    if !tags.is_empty() {
        c.args(["-tags", tags]);
    }
    let out = c
        .arg("-o")
        .arg(&bin)
        .arg(format!("./cmd/{cmd}"))
        .current_dir(&repo)
        .env("GOPROXY", "off")
        .env("GOFLAGS", "")
        .env("GOTOOLCHAIN", "local")
        .env("CGO_ENABLED", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|e| panic!("go build ./cmd/{cmd}: {e}"));
    assert!(
        out.status.success() && bin.is_file(),
        "the services checkout is present but ./cmd/{cmd} did not build offline: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    built.insert(key, bin.clone());
    Ok(bin)
}

/// A private directory removed when dropped.
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new() -> Self {
        Self(private_root().expect("private directory"))
    }

    pub fn path(&self, s: &str) -> PathBuf {
        self.0.join(s)
    }
}

impl Default for Dir {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Writes `bytes` to a new file of mode 0600.
pub fn write_private(path: &Path, bytes: &[u8]) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(bytes))
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
}

/// A Go service on loopback, killed and its directory removed when
/// dropped.
pub struct GoService {
    child: Child,
    pub dir: Dir,
    pub addr: SocketAddr,
    pub log: PathBuf,
}

impl Drop for GoService {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl GoService {
    /// `http://127.0.0.1:<port>`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// The loopback exchange to it.
    pub fn http(&self) -> http::Http {
        http::Http {
            addr: self.addr.to_string(),
        }
    }

    /// Stops it now (SIGKILL).
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawns `bin args` in `dir` and waits for the first loopback address in
/// `ready`.
fn spawn_ready(bin: &Path, args: &[String], dir: Dir, ready: &Path) -> GoService {
    let log = dir.path("stderr.log");
    let child = Command::new(bin)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(&dir.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).expect("log"))
        .spawn()
        .unwrap_or_else(|e| panic!("{}: {e}", bin.display()));
    let mut s = GoService {
        child,
        dir,
        addr: "127.0.0.1:1".parse().expect("address"),
        log,
    };
    let end = Instant::now() + SLOW;
    loop {
        if let Ok(t) = std::fs::read_to_string(ready)
            && let Some(a) = t.lines().find_map(|l| {
                l.trim()
                    .trim_start_matches("http://")
                    .parse::<SocketAddr>()
                    .ok()
            })
        {
            assert!(a.ip().is_loopback(), "{a} is not loopback");
            s.addr = a;
            return s;
        }
        if let Ok(Some(st)) = s.child.try_wait() {
            panic!("{} exited ({st}): {}", bin.display(), s.log_text());
        }
        assert!(
            Instant::now() < end,
            "{} did not start: {}",
            bin.display(),
            s.log_text()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A new grant key in `dir` (`<service> grant-key new`).
fn grant_key(bin: &Path, dir: &Dir) -> PathBuf {
    let key = dir.path("grant.key");
    let st = Command::new(bin)
        .args(["grant-key", "new", "--out"])
        .arg(&key)
        .stdout(Stdio::null())
        .status()
        .expect("grant-key new");
    assert!(st.success(), "grant-key new");
    key
}

/// A per-run test key (the only credential format in either repository):
/// `TESTKEY-` and 32 random base64url characters.
pub fn test_key() -> String {
    let b: [u8; 24] = crabitty_crypto::random().expect("random");
    format!(
        "TESTKEY-{}",
        crabitty_relay_client::encoding::b64_encode(&b)
    )
}

fn sha256_hex(s: &str) -> String {
    crabitty_relay_client::encoding::hex_encode(&crabitty_crypto::sha256(s.as_bytes()))
}

/// The fake entitlement server with one active key for every service, no
/// device cap and no limits (a fixture is test data, never product
/// policy), its bearer file and request log.
pub struct Supporter {
    pub svc: GoService,
    pub bearer_file: PathBuf,
    pub key: String,
    pub request_log: PathBuf,
}

impl Supporter {
    /// `Err(why)` to skip.
    pub fn start() -> Result<Self, String> {
        let bin = go_binary("fake-entitlement", "")?;
        let dir = Dir::new();
        let key = test_key();
        let bearer = test_key();
        let bearer_file = dir.path("bearer");
        write_private(&bearer_file, bearer.as_bytes());
        let acct = crabitty_relay_client::encoding::hex_encode(
            &crabitty_crypto::random::<16>().expect("random"),
        );
        let svc = serde_json::json!({ "active": true, "reason": null, "limits": {} });
        let fixture = serde_json::json!({
            "bearer_sha256": sha256_hex(&bearer),
            "keys": [{
                "key_sha256": sha256_hex(&key),
                "account_ref": acct,
                "active": true,
                "period_end": null,
                "services": { "relay": svc, "sync": svc, "tunnel": svc },
                "max_devices": {},
            }],
            "faults": { "status": null, "delay_ms": 0, "malformed": false },
        });
        let f = dir.path("fixture.json");
        write_private(&f, fixture.to_string().as_bytes());
        let ready = dir.path("addr");
        let request_log = dir.path("requests.jsonl");
        let args: Vec<String> = vec![
            "--fixture".into(),
            f.display().to_string(),
            "--listen".into(),
            "127.0.0.1:0".into(),
            "--log".into(),
            request_log.display().to_string(),
            "--addr-file".into(),
            ready.display().to_string(),
        ];
        Ok(Self {
            svc: spawn_ready(&bin, &args, dir, &ready),
            bearer_file,
            key,
            request_log,
        })
    }

    /// The authorizer flags of a service using this fake (`remote`).
    pub fn authorizer_flags(&self) -> Vec<String> {
        vec![
            "--authorizer".into(),
            "remote".into(),
            "--entitlement-url".into(),
            format!("{}/api/entitlement", self.svc.url()),
            "--entitlement-bearer".into(),
            self.bearer_file.display().to_string(),
        ]
    }
}

/// The broker with `--authorizer remote` against `sup` (a `brokertap`
/// build recording every forwarded message to `<dir>/tap` with `tap`).
pub fn start_broker(sup: &Supporter, tap: bool) -> Result<GoService, String> {
    let bin = go_binary("broker", if tap { "brokertap" } else { "" })?;
    let dir = Dir::new();
    let key = grant_key(&bin, &dir);
    let ready = dir.path("ready");
    let mut args: Vec<String> = vec![
        "serve".into(),
        "--listen".into(),
        "127.0.0.1:0".into(),
        "--grant-key".into(),
        key.display().to_string(),
        "--db".into(),
        dir.path("broker.db").display().to_string(),
        "--ready-file".into(),
        ready.display().to_string(),
        "--log-ip=false".into(),
        "--upgrades-per-minute".into(),
        "0".into(),
    ];
    args.extend(sup.authorizer_flags());
    if tap {
        args.push("--tap-file".into());
        args.push(dir.path("tap").display().to_string());
    }
    Ok(spawn_ready(&bin, &args, dir, &ready))
}

/// The relay with `--authorizer remote` against `sup`, the `fake` push
/// provider recording each delivery to `<dir>/push.jsonl`, heartbeats down
/// to 1 s (`--dev`), no rate limit; `extra` flags appended.
pub fn start_relay(sup: &Supporter, extra: &[&str]) -> Result<GoService, String> {
    let bin = go_binary("relay", "")?;
    let dir = Dir::new();
    let key = grant_key(&bin, &dir);
    let ready = dir.path("ready");
    let mut args: Vec<String> = vec![
        "serve".into(),
        "--dev".into(),
        "--listen".into(),
        "127.0.0.1:0".into(),
        "--rate".into(),
        "0".into(),
        "--db".into(),
        dir.path("relay.db").display().to_string(),
        "--ready-file".into(),
        ready.display().to_string(),
        "--log-ip=false".into(),
        "--grant-key".into(),
        key.display().to_string(),
        "--push-providers".into(),
        "fake".into(),
        "--push-fake-record".into(),
        dir.path("push.jsonl").display().to_string(),
    ];
    args.extend(sup.authorizer_flags());
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    Ok(spawn_ready(&bin, &args, dir, &ready))
}

/// The relay's `fake` provider record: `(token, delivered bytes)` per
/// delivery.
pub fn relay_record(relay: &GoService) -> Vec<(String, Vec<u8>)> {
    std::fs::read_to_string(relay.dir.path("push.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).ok()?;
            Some((
                v["token"].as_str()?.to_owned(),
                crabitty_relay_client::encoding::b64_decode(v["payload"].as_str()?)?,
            ))
        })
        .collect()
}

fn kind_of(s: Service) -> ServiceKind {
    match s {
        Service::Relay => ServiceKind::Relay,
        Service::Sync => ServiceKind::Sync,
        Service::Tunnel => ServiceKind::Tunnel,
    }
}

fn grant_platform(p: Platform) -> crabitty_grant::Platform {
    match p {
        Platform::Linux => crabitty_grant::Platform::Linux,
        Platform::Windows => crabitty_grant::Platform::Windows,
        Platform::Macos => crabitty_grant::Platform::Macos,
        Platform::Ios => crabitty_grant::Platform::Ios,
        Platform::Android => crabitty_grant::Platform::Android,
        Platform::Other => crabitty_grant::Platform::Other,
    }
}

/// The grant flow of Phase 6 9.6 for the daemon, as a device holding the
/// credential runs it: `GrantNeeds`, `POST /v1/grant` to `service` with
/// `credential`, `GrantDeposit`. Returns the daemon key.
pub fn grant_and_deposit(
    admin: &TestConn,
    service: &GoService,
    svc: Service,
    credential: &str,
) -> PublicKey {
    admin.send(ControlMsg::GrantNeeds);
    let (install_id, key, platform) = match admin.expect("GrantNeedsReply", |m| {
        matches!(
            m,
            ControlMsg::GrantNeedsReply { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::GrantNeedsReply {
            install_id,
            daemon_key,
            platform,
            ..
        } => (install_id, daemon_key, platform),
        m => panic!("{m:?}"),
    };
    let key = PublicKey::from_sec1(&key).expect("daemon key");
    let url = ServiceUrl::parse(&format!("http://{credential}@{}", service.addr), svc)
        .expect("service URL");
    let out = crabitty_grant::request_grants(
        &service.http(),
        &url,
        &[Subject {
            key: key.clone(),
            class: SubjectClass::Daemon,
            platform: grant_platform(platform),
            install_id,
            name: None,
        }],
    )
    .unwrap_or_else(|e| panic!("POST /v1/grant: {e}\n{}", service.log_text()));
    let grant = match out.as_slice() {
        [GrantOutcome::Granted(g)] => g.clone(),
        o => panic!("no grant: {o:?}\n{}", service.log_text()),
    };
    admin.send(ControlMsg::GrantDeposit {
        service: kind_of(svc),
        grant: grant.raw().to_owned(),
    });
    let r = admin.expect("Done", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    });
    assert_eq!(r, ControlMsg::Done, "GrantDeposit");
    key
}

/// Waits until the daemon's broker link is registered.
pub fn wait_registered(td: &TestDaemon, broker: &GoService) {
    let link = td
        .phase6()
        .and_then(|w| w.broker.clone())
        .expect("the daemon's broker link");
    let end = Instant::now() + SLOW;
    while !matches!(
        crabitty_sessiond::msg::BrokerPort::state(&*link),
        crabitty_session_proto::msg::BrokerState::Registered { .. }
    ) {
        assert!(
            Instant::now() < end,
            "not registered: {:?}\n{}",
            crabitty_sessiond::msg::BrokerPort::state(&*link),
            broker.log_text()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The Phase 6 exit tests' hosted world: the fake entitlement server, the
/// broker against it (a `brokertap` build with `tap`), a test daemon with
/// scripted panes whose broker link registered with the tunnel grant
/// obtained with the `TESTKEY-` credential (and its TLS listener with
/// `tls`).
pub struct Hosted {
    pub td: TestDaemon,
    pub admin: TestConn,
    pub daemon_key: PublicKey,
    pub broker: GoService,
    pub sup: Supporter,
}

impl Hosted {
    /// `None` (after saying why) when the Go services cannot be built.
    pub fn start(test: &str, tap: bool, tls: bool) -> Option<Self> {
        let sup = match Supporter::start() {
            Ok(s) => s,
            Err(why) => {
                skip(test, &why);
                return None;
            }
        };
        let broker = match start_broker(&sup, tap) {
            Ok(b) => b,
            Err(why) => {
                skip(test, &why);
                return None;
            }
        };
        let td = TestDaemon::start_with(TestOptions {
            scripted: true,
            services: true,
            tls_listen: tls.then(|| "127.0.0.1:0".parse().expect("address")),
            net_limits: Some(relaxed()),
            config_toml: format!(
                "[services]\ntunnel = \"{0}\"\n\n[broker]\nenabled = true\nallow_plain_private = true\n",
                broker.url()
            ),
            broker_url: Some(broker.url()),
            ..TestOptions::default()
        })
        .expect("test daemon");
        let admin = td.connect();
        let daemon_key = grant_and_deposit(&admin, &broker, Service::Tunnel, &sup.key);
        wait_registered(&td, &broker);
        Some(Self {
            td,
            admin,
            daemon_key,
            broker,
            sup,
        })
    }
}

// ------------------------------------------------------------ the tap

/// One message the broker forwarded.
pub struct Tapped {
    /// Towards the daemon (else towards the client).
    pub to_daemon: bool,
    pub bytes: Vec<u8>,
}

/// Reads a brokertap record (`direction ‖ length u32 BE ‖ message`).
pub fn read_tap(path: &Path) -> Vec<Tapped> {
    let mut raw = Vec::new();
    if let Ok(mut f) = std::fs::File::open(path) {
        f.read_to_end(&mut raw).expect("tap file");
    }
    let mut out = Vec::new();
    let mut b = raw.as_slice();
    while b.len() >= 5 {
        let len = u32::from_be_bytes([b[1], b[2], b[3], b[4]]) as usize;
        if b.len() < 5 + len {
            break;
        }
        out.push(Tapped {
            to_daemon: b[0] == 1,
            bytes: b[5..5 + len].to_vec(),
        });
        b = &b[5 + len..];
    }
    out
}

// ------------------------------------------------------------ canaries

/// `n` random 32-character canaries of letters and digits (printable, so
/// they can be typed, printed and searched for).
pub fn canaries(n: usize) -> Vec<Vec<u8>> {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    (0..n)
        .map(|_| {
            let r: [u8; 32] = crabitty_crypto::random().expect("random");
            r.iter().map(|b| A[usize::from(*b) % A.len()]).collect()
        })
        .collect()
}

/// Finds needles (at least 16 bytes each) and their first 16 bytes in a
/// byte string: raw, in base64 runs of either alphabet, in hex runs and in
/// zstd frames (the Phase 6 exit tests' procedure).
pub struct Search {
    needles: Vec<Vec<u8>>,
    prefixes: HashSet<[u8; 16]>,
}

/// A hit: which needle, in which view of what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub needle: usize,
    pub prefix_only: bool,
    pub view: &'static str,
    pub what: String,
}

fn b64_val(c: u8) -> Option<u32> {
    Some(u32::from(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' | b'-' => 62,
        b'/' | b'_' => 63,
        _ => return None,
    }))
}

fn b64_lenient(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &c in s {
        let Some(v) = b64_val(c) else { break };
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

fn hex_val(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

impl Search {
    /// Needles shorter than 16 bytes are refused (they would match by
    /// chance).
    pub fn new(needles: &[Vec<u8>]) -> Self {
        assert!(
            needles.iter().all(|n| n.len() >= 16),
            "needles of 16 bytes or more"
        );
        Self {
            needles: needles.to_vec(),
            prefixes: needles
                .iter()
                .map(|c| c[..16].try_into().expect("16 bytes"))
                .collect(),
        }
    }

    fn raw(&self, hay: &[u8], view: &'static str, what: &str, hits: &mut Vec<Hit>) {
        if hay.len() < 16 {
            return;
        }
        for i in 0..=hay.len() - 16 {
            let w: [u8; 16] = hay[i..i + 16].try_into().expect("16 bytes");
            if !self.prefixes.contains(&w) {
                continue;
            }
            for (n, c) in self.needles.iter().enumerate() {
                if c[..16] == w {
                    hits.push(Hit {
                        needle: n,
                        prefix_only: hay.get(i..i + c.len()) != Some(c.as_slice()),
                        view,
                        what: format!("{what} at {i}"),
                    });
                }
            }
        }
    }

    /// Every view of `hay`.
    pub fn scan(&self, hay: &[u8], what: &str) -> Vec<Hit> {
        let mut hits = Vec::new();
        self.raw(hay, "raw", what, &mut hits);
        let mut i = 0;
        while i < hay.len() {
            if b64_val(hay[i]).is_none() {
                i += 1;
                continue;
            }
            let start = i;
            while i < hay.len() && b64_val(hay[i]).is_some() {
                i += 1;
            }
            if i - start >= 22 {
                for off in 0..4 {
                    if start + off < i {
                        let d = b64_lenient(&hay[start + off..i]);
                        self.raw(&d, "base64", what, &mut hits);
                    }
                }
            }
        }
        let mut i = 0;
        while i < hay.len() {
            if hex_val(hay[i]).is_none() {
                i += 1;
                continue;
            }
            let start = i;
            while i < hay.len() && hex_val(hay[i]).is_some() {
                i += 1;
            }
            if i - start >= 32 {
                for off in 0..2 {
                    let d: Vec<u8> = hay[start + off..i]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|p| hex_val(p[0]).unwrap_or(0) << 4 | hex_val(p[1]).unwrap_or(0))
                        .collect();
                    self.raw(&d, "hex", what, &mut hits);
                }
            }
        }
        const MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
        for (pos, _) in hay
            .windows(4)
            .enumerate()
            .filter(|(_, w)| *w == MAGIC.as_slice())
        {
            let mut out = Vec::new();
            let _ =
                crabitty_session_proto::decompress_bounded(&hay[pos..], 8 << 20, 4096, &mut out);
            self.raw(&out, "zstd", what, &mut hits);
        }
        hits
    }
}

// ------------------------------------------------------------ binaries

/// A workspace binary built beside the tests (`cargo build --workspace
/// --bins`, which `scripts/phase7/exit.sh` runs first).
pub fn workspace_binary(name: &str) -> Result<PathBuf, String> {
    crabitty_sessiond::testing::built_binary(name).ok_or_else(|| {
        format!("{name} is not built beside the tests (cargo build --workspace --bins)")
    })
}

/// A clock for the daemon's device registry (`TestOptions::device_clock`)
/// that runs `back` milliseconds behind the wall clock; the test moves
/// `back`.
pub fn lagging_clock(back: Arc<AtomicU64>) -> crabitty_sessiond::devices::WallClock {
    Arc::new(move || now_ms().saturating_sub(back.load(Ordering::SeqCst)))
}

// ------------------------------------------------------- the agents plugin

/// The agents service plugin's directory in this repository.
pub fn agents_plugin_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/agents")
}

/// The plugin's id, read from its manifest.
pub fn agents_plugin_id() -> String {
    let m = std::fs::read_to_string(agents_plugin_dir().join("plugin.toml")).expect("manifest");
    m.lines()
        .find_map(|l| {
            l.strip_prefix("id = \"")
                .and_then(|r| r.strip_suffix('"'))
                .map(str::to_owned)
        })
        .expect("the manifest's id")
}

/// A daemon running the bundled agents plugin for real (the plugin tool's
/// sandbox launcher, the plugin's own executable, a private `~`), staged
/// as the bundled plugins are (`<bundled>/<id>/plugin.toml`, `bin/agents`).
pub struct AgentsWorld {
    pub td: Option<TestDaemon>,
    pub dir: Dir,
    pub home: PathBuf,
    pub id: String,
}

impl AgentsWorld {
    pub fn td(&self) -> &TestDaemon {
        self.td.as_ref().expect("the daemon runs")
    }

    /// The `plugin:<id>/<name>` events the `test` channel `t` received.
    pub fn events(&self, name: &str) -> Vec<serde_json::Value> {
        let ty = format!("plugin:{}/{name}", self.id);
        std::fs::read_to_string(
            self.td()
                .state_dir()
                .join("sessiond")
                .join("test-channels")
                .join("t.jsonl"),
        )
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == ty.as_str())
        .map(|v| v["data"].clone())
        .collect()
    }
}

impl Drop for AgentsWorld {
    fn drop(&mut self) {
        drop(self.td.take());
    }
}

/// Starts it; `scripted` panes or real shell panes; `settings` is the
/// plugin's TOML table body. `None` (after saying why) without the built
/// binaries.
pub fn agents_world(test: &str, scripted: bool, settings: &str) -> Option<AgentsWorld> {
    let bins = workspace_binary(crabitty_brand::PLUGIN_TOOL_BINARY_NAME)
        .and_then(|t| Ok((t, workspace_binary("agents")?)));
    let (tool, agents) = match bins {
        Ok(b) => b,
        Err(why) => {
            skip(test, &why);
            return None;
        }
    };
    let id = agents_plugin_id();
    let dir = Dir::new();
    let bundled = dir.path("bundled");
    let out = bundled.join(&id);
    std::fs::create_dir_all(out.join("bin")).expect("staging");
    std::fs::copy(
        agents_plugin_dir().join("plugin.toml"),
        out.join("plugin.toml"),
    )
    .expect("manifest");
    let entry = out.join("bin/agents");
    std::fs::copy(&agents, &entry).expect("entry");
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).expect("mode");
    }
    let home = dir.path("home");
    std::fs::create_dir_all(home.join(".claude/projects/-home-user-parser")).expect("home");
    std::fs::create_dir_all(dir.path("w")).expect("work");
    let root = dir.path("root");
    std::fs::create_dir_all(&root).expect("root");
    let notify = r#"
[notify]
default_rules = false
[[notify.channel]]
name = "t"
kind = "test"
rate_limit = "10000/s"
burst = 1000
[[notify.rule]]
name = "plugins"
events = ["plugin:*"]
channels = ["t"]
"#;
    let td = TestDaemon::start_with(TestOptions {
        scripted,
        services: true,
        tls_listen: Some("127.0.0.1:0".parse().expect("address")),
        net_limits: Some(relaxed()),
        config_toml: format!("{notify}\n[plugin.\"{id}\"]\n{settings}\n"),
        root: Some(root),
        plugin_tool: Some(tool),
        plugin_service_home: Some(home.clone()),
        plugin_bundled: Some(bundled),
        ..TestOptions::default()
    })
    .expect("test daemon");
    Some(AgentsWorld {
        td: Some(td),
        dir,
        home,
        id,
    })
}

/// Refusals that mean this machine cannot sandbox a service plugin (no
/// unprivileged user namespaces, Landlock or seccomp in a container).
pub fn sandbox_unavailable(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    ["namespace", "sandbox", "landlock", "seccomp"]
        .iter()
        .any(|w| m.contains(w))
}

/// Opens the phone's agents channel without an attachment, asking again
/// while the plugin host is still starting ("no such plugin"). `Err(why)`
/// when the sandbox cannot start the plugin here.
pub fn open_agents(
    phone: &Phone,
    host: &str,
    events: Arc<crabitty_mobile_core::testing::RecordingAgentsEvents>,
) -> Result<Arc<crabitty_mobile_core::AgentsChannel>, String> {
    let end = Instant::now() + SLOW;
    loop {
        match wait(phone.core.agents(host.to_owned(), events.clone())) {
            Ok(c) => return Ok(c),
            Err(e) => {
                let text = e.to_string();
                if sandbox_unavailable(&text) {
                    return Err(format!("the service plugin cannot start here: {text}"));
                }
                assert!(
                    Instant::now() < end,
                    "the agents channel did not open: {text}"
                );
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}
