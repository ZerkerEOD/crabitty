//! Shared by the Phase 6 exit tests that run the Go services
//! (supporter-services 23.5 tests 1, 2, 3 and the hosted half of 6): the
//! services repository's programs built offline (`cmd/broker`, with the
//! `brokertap` tag for test 2, `cmd/fake-entitlement`, `cmd/sync`,
//! `cmd/relay`), each run on 127.0.0.1 in a private directory; a loopback
//! HTTP exchange (the sync conformance suite's); the grant flow of 9.6 as
//! a test device runs it (`GrantNeeds`, `POST /v1/grant` with the
//! `TESTKEY-` credential, `GrantDeposit`); a session-client dialer through
//! the broker; the brokertap record reader and the canary search of 1.2.
//!
//! Skips: without the services checkout (`<ENV_PREFIX>_SERVICES_REPO`, else
//! the sibling checkout) or without a Go toolchain, a test says why on a
//! `skipping:` line (and in the gate's skip log) and returns. With both, a
//! build failure fails the test: the gate's container has both, so a skip
//! there would hide a failure.

#![allow(dead_code)] // each test file uses part of it

#[path = "../../../sync/conformance/http.rs"]
pub mod http;

use std::collections::{BTreeMap, HashSet};
use std::io::Read as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hermitty_broker_client::{AddressPolicy, BrokerUrl, Ticket, connect_client, duplex};
use hermitty_core::session::SessionLink as _;
use hermitty_crypto::{Identity, KeySigner, PublicKey};
use hermitty_grant::{GrantOutcome, Service, ServiceUrl, Subject, SubjectClass};
use hermitty_session_proto::msg::{ControlMsg, Platform, ServiceKind};
use hermitty_session_tls::{ConnPolicy, PinnedKeys, TlsTransport};
use hermitty_session_transport::{PeerKind, Transport, TransportError};
use hermitty_sessiond::testing::{TestConn, private_root};

/// How long a step may take on a loaded CI host (a Go build, a service
/// start, a registration with its first backoff).
pub const SLOW: Duration = Duration::from_secs(60);

// ------------------------------------------------------------ waiting

/// Polls `f` until it holds or `limit` passes (a condition with a
/// deadline, never a fixed sleep).
pub fn wait_for(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ------------------------------------------------------------ the build

/// The services checkout: `<ENV_PREFIX>_SERVICES_REPO`, else a
/// `<dir>-services` beside an ancestor of this crate.
pub fn services_repo() -> Option<PathBuf> {
    let ok = |p: &Path| p.join("go.mod").is_file() && p.join("cmd").join("broker").is_dir();
    let var = format!("{}_SERVICES_REPO", hermitty_brand::ENV_PREFIX);
    if let Some(repo) = std::env::var_os(&var) {
        return Some(PathBuf::from(repo)).filter(|p| ok(p));
    }
    let dir = format!("{}-services", hermitty_brand::DIR_NAME);
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join(&dir))
        .find(|p| ok(p))
}

fn build_dir() -> PathBuf {
    std::env::temp_dir().join(format!(
        "{}-exit6-go-{}",
        hermitty_brand::DIR_NAME,
        std::process::id()
    ))
}

static BUILT: Mutex<BTreeMap<String, PathBuf>> = Mutex::new(BTreeMap::new());

/// `go build` of `./cmd/<cmd>` (with `tags`, if any) into a per-process
/// directory, once per process; `Err(why)` to skip (no checkout, no Go).
///
/// # Panics
/// When the checkout and Go are present but the offline build fails.
pub fn go_build(cmd: &str, tags: &str, out_name: &str) -> Result<PathBuf, String> {
    let Some(repo) = services_repo() else {
        return Err(format!(
            "the services checkout was not found (set {}_SERVICES_REPO)",
            hermitty_brand::ENV_PREFIX
        ));
    };
    if Command::new("go")
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_err()
    {
        return Err("no Go toolchain on PATH".into());
    }
    let key = format!("{cmd}|{tags}");
    let mut built = BUILT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(p) = built.get(&key) {
        return Ok(p.clone());
    }
    let dir = build_dir().join(if tags.is_empty() { "plain" } else { tags });
    std::fs::create_dir_all(&dir).expect("build directory");
    let bin = dir.join(out_name);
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
        .expect("go build");
    assert!(
        out.status.success() && bin.is_file(),
        "the services checkout is present but ./cmd/{cmd} did not build offline: {}",
        String::from_utf8_lossy(&out.stderr)
            .lines()
            .take(5)
            .collect::<Vec<_>>()
            .join(" | ")
    );
    built.insert(key, bin.clone());
    Ok(bin)
}

/// The broker (`brokertap` adds the recording tap of exit test 2).
pub fn broker_bin(tap: bool) -> Result<PathBuf, String> {
    go_build(
        "broker",
        if tap { "brokertap" } else { "" },
        hermitty_brand::BROKER_BINARY_NAME,
    )
}

/// The fake entitlement server (9.7).
pub fn fake_bin() -> Result<PathBuf, String> {
    go_build("fake-entitlement", "", "fake-entitlement")
}

/// The sync server.
pub fn sync_bin() -> Result<PathBuf, String> {
    go_build("sync", "", hermitty_brand::SYNC_BINARY_NAME)
}

/// The relay.
pub fn relay_bin() -> Result<PathBuf, String> {
    go_build("relay", "", hermitty_brand::RELAY_BINARY_NAME)
}

// ------------------------------------------------------------ processes

/// A private directory removed when dropped.
pub struct Dir(pub PathBuf);

impl Dir {
    /// A fresh one (mode 0700).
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

/// A child process killed when dropped.
pub struct Proc(pub Child);

impl Proc {
    pub fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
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
        .expect("private file");
}

/// A Go service on loopback, killed and its directory removed when
/// dropped.
pub struct GoService {
    pub proc: Proc,
    pub dir: Dir,
    pub addr: SocketAddr,
    /// Its standard error (the services log there).
    pub log: PathBuf,
}

impl GoService {
    /// Its base URL (`http://127.0.0.1:<port>`).
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// The exchange to it.
    pub fn http(&self) -> http::Http {
        http::Http {
            addr: self.addr.to_string(),
        }
    }
}

/// Spawns `bin args` in `dir` (cleared environment) and waits for the
/// first loopback address in `ready`.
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
        .expect("spawn a Go service");
    let mut proc = Proc(child);
    let mut addr = None;
    let ok = wait_for(SLOW, || {
        if let Ok(s) = std::fs::read_to_string(ready)
            && let Some(a) = s.lines().find_map(|l| l.trim().parse::<SocketAddr>().ok())
        {
            addr = Some(a);
            return true;
        }
        matches!(proc.0.try_wait(), Ok(Some(_)))
    });
    let Some(addr) = addr.filter(|_| ok) else {
        panic!(
            "{} did not start: {}",
            bin.display(),
            std::fs::read_to_string(&log).unwrap_or_default()
        );
    };
    assert!(addr.ip().is_loopback(), "{addr} is not loopback");
    GoService {
        proc,
        dir,
        addr,
        log,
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

/// A new operator credential (`<service> credential new`): the
/// credential and the hash line the static authorizer's file holds.
pub fn credential_new(bin: &Path) -> (String, String) {
    let out = Command::new(bin)
        .args(["credential", "new"])
        .output()
        .expect("credential new");
    assert!(out.status.success(), "credential new");
    let text = String::from_utf8(out.stdout).expect("text");
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name))
            .map(|v| v.trim().to_owned())
            .expect("credential new output")
    };
    (field("credential:"), field("hash:"))
}

/// Who may obtain grants from a service (9.3).
pub enum Authorizer {
    /// `none`.
    None,
    /// `static` with these hash lines (from [`credential_new`]).
    Static(Vec<String>),
    /// `remote` against this fake entitlement server.
    Remote(String, String),
}

impl Authorizer {
    /// The flags, writing their files into `dir`.
    fn flags(&self, dir: &Dir) -> Vec<String> {
        match self {
            Self::None => vec!["--authorizer".into(), "none".into()],
            Self::Static(lines) => {
                let f = dir.path("credentials");
                write_private(&f, format!("{}\n", lines.join("\n")).as_bytes());
                vec![
                    "--authorizer".into(),
                    "static".into(),
                    "--credentials".into(),
                    f.display().to_string(),
                ]
            }
            Self::Remote(url, bearer) => {
                let f = dir.path("entitlement-bearer");
                write_private(&f, format!("{bearer}\n").as_bytes());
                vec![
                    "--authorizer".into(),
                    "remote".into(),
                    "--entitlement-url".into(),
                    url.clone(),
                    "--entitlement-bearer".into(),
                    f.display().to_string(),
                ]
            }
        }
    }
}

/// The broker with its database; `tap` (a brokertap build) records every
/// forwarded message to `<dir>/tap`.
pub fn start_broker(bin: &Path, auth: &Authorizer, tap: bool) -> GoService {
    let dir = Dir::new();
    let key = grant_key(bin, &dir);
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
        // Every test connects from loopback many times a minute.
        "--upgrades-per-minute".into(),
        "0".into(),
    ];
    args.extend(auth.flags(&dir));
    if tap {
        args.push("--tap-file".into());
        args.push(dir.path("tap").display().to_string());
    }
    spawn_ready(bin, &args, dir, &ready)
}

/// The sync server with its data directory.
pub fn start_sync(bin: &Path, auth: &Authorizer) -> GoService {
    let dir = Dir::new();
    let key = grant_key(bin, &dir);
    let ready = dir.path("ready");
    let mut args: Vec<String> = vec![
        "serve".into(),
        "--listen".into(),
        "127.0.0.1:0".into(),
        "--rate".into(),
        "0".into(),
        "--grant-key".into(),
        key.display().to_string(),
        "--data".into(),
        dir.path("data").display().to_string(),
        "--ready-file".into(),
        ready.display().to_string(),
    ];
    args.extend(auth.flags(&dir));
    spawn_ready(bin, &args, dir, &ready)
}

/// The relay (`--dev`: heartbeat intervals down to 1 s) with enrolment
/// tokens (`tokens`) and, with `auth`, its grant endpoints.
pub fn start_relay(bin: &Path, auth: Option<&Authorizer>, tokens: &[&str]) -> GoService {
    let dir = Dir::new();
    let ready = dir.path("ready");
    let toks = dir.path("tokens.txt");
    write_private(&toks, format!("{}\n", tokens.join("\n")).as_bytes());
    let mut args: Vec<String> = vec![
        "serve".into(),
        "--dev".into(),
        "--listen".into(),
        "127.0.0.1:0".into(),
        "--rate".into(),
        "0".into(),
        "--db".into(),
        dir.path("relay.db").display().to_string(),
        "--enroll-tokens".into(),
        toks.display().to_string(),
        "--ready-file".into(),
        ready.display().to_string(),
        "--log-ip=false".into(),
    ];
    if let Some(a) = auth {
        let key = grant_key(bin, &dir);
        args.push("--grant-key".into());
        args.push(key.display().to_string());
        args.extend(a.flags(&dir));
    }
    spawn_ready(bin, &args, dir, &ready)
}

// ------------------------------------------------------------ the fake

/// A per-run test key (9.7: the only credential format in either
/// repository): `TESTKEY-` and 32 random base64url characters.
pub fn test_key() -> String {
    let b: [u8; 24] = hermitty_crypto::random().expect("random");
    format!(
        "TESTKEY-{}",
        hermitty_relay_client::encoding::b64_encode(&b)
    )
}

fn sha256_hex(s: &str) -> String {
    hermitty_relay_client::encoding::hex_encode(&hermitty_crypto::sha256(s.as_bytes()))
}

/// The fake entitlement server, its bearer and the key it knows.
pub struct Fake {
    pub svc: GoService,
    pub bearer: String,
    pub key: String,
    pub request_log: PathBuf,
}

impl Fake {
    /// Started with one active key for every service, no device cap and
    /// no limits (a fixture is test data, never product policy).
    pub fn start(bin: &Path) -> Self {
        let dir = Dir::new();
        let key = test_key();
        let bearer = format!(
            "bearer-{}",
            hermitty_relay_client::encoding::hex_encode(
                &hermitty_crypto::random::<16>().expect("random")
            )
        );
        let acct = hermitty_relay_client::encoding::hex_encode(
            &hermitty_crypto::random::<16>().expect("random"),
        );
        let svc = r#"{"active": true, "reason": null, "limits": {}}"#;
        let fixture = format!(
            r#"{{"bearer_sha256": "{}", "keys": [{{"key_sha256": "{}", "account_ref": "{acct}",
                "active": true, "period_end": null,
                "services": {{"relay": {svc}, "sync": {svc}, "tunnel": {svc}}},
                "max_devices": {{}}}}],
              "faults": {{"status": null, "delay_ms": 0, "malformed": false}}}}"#,
            sha256_hex(&bearer),
            sha256_hex(&key)
        );
        let f = dir.path("fixture.json");
        write_private(&f, fixture.as_bytes());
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
        Self {
            svc: spawn_ready(bin, &args, dir, &ready),
            bearer,
            key,
            request_log,
        }
    }

    /// `remote` against this fake.
    pub fn authorizer(&self) -> Authorizer {
        Authorizer::Remote(
            format!("{}/api/entitlement", self.svc.url()),
            self.bearer.clone(),
        )
    }

    /// The request log (spec 9.7, 14.5): one JSON object per request.
    pub fn requests(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(&self.request_log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// The SHA-256 hex of the key (what the fake's log holds).
    pub fn key_hash(&self) -> String {
        sha256_hex(&self.key)
    }
}

// ------------------------------------------------------------ grant flow

fn grant_platform(p: Platform) -> hermitty_grant::Platform {
    match p {
        Platform::Linux => hermitty_grant::Platform::Linux,
        Platform::Windows => hermitty_grant::Platform::Windows,
        Platform::Macos => hermitty_grant::Platform::Macos,
        Platform::Ios => hermitty_grant::Platform::Ios,
        Platform::Android => hermitty_grant::Platform::Android,
        Platform::Other => hermitty_grant::Platform::Other,
    }
}

fn kind_of(s: Service) -> ServiceKind {
    match s {
        Service::Relay => ServiceKind::Relay,
        Service::Sync => ServiceKind::Sync,
        Service::Tunnel => ServiceKind::Tunnel,
    }
}

/// The grant flow of 9.6 for one daemon, as a device holding the
/// credential runs it: `GrantNeeds` on `admin` (the daemon must want
/// `svc`), `POST /v1/grant` to `service` with `credential` (if any) for
/// the daemon's subject, `GrantDeposit` of the grant on `admin`. Returns
/// the daemon key.
pub fn grant_and_deposit(
    admin: &TestConn,
    service: &GoService,
    svc: Service,
    credential: Option<&str>,
) -> PublicKey {
    admin.send(ControlMsg::GrantNeeds);
    let (install_id, key, platform, wanted) = match admin.expect("GrantNeedsReply", |m| {
        matches!(
            m,
            ControlMsg::GrantNeedsReply { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::GrantNeedsReply {
            install_id,
            daemon_key,
            platform,
            wanted,
        } => (install_id, daemon_key, platform, wanted),
        m => panic!("{m:?}"),
    };
    assert!(
        wanted.contains(&kind_of(svc)),
        "the daemon wants a {} grant: {wanted:?}",
        svc.as_str()
    );
    let key = PublicKey::from_sec1(&key).expect("daemon key");
    let url = match credential {
        Some(c) => format!("http://{c}@{}", service.addr),
        None => service.url(),
    };
    let url = ServiceUrl::parse(&url, svc).expect("service URL");
    let out = hermitty_grant::request_grants(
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
    assert_eq!(grant.svc, svc);
    assert_eq!(grant.sub, key.key_id());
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

// ------------------------------------------------------------ the device

/// A device's attach connection through the broker: the outer WebSocket
/// with `ticket`, the inner TLS of section 5 pinned to `pin`.
pub fn through_broker(
    url: &BrokerUrl,
    ticket: &Ticket,
    dev: &Arc<Identity>,
    pin: PinnedKeys,
) -> Result<TlsTransport, String> {
    let ws = connect_client(
        url,
        ticket.routing_id,
        ticket,
        &AddressPolicy::default(),
        Instant::now() + Duration::from_secs(10),
    )
    .map_err(|e| e.to_string())?;
    let cfg = hermitty_session_tls::client_config(dev.clone() as Arc<dyn KeySigner>, pin)
        .map_err(|e| format!("{e:?}"))?;
    TlsTransport::connect_with(
        duplex(ws).map_err(|e| e.to_string())?,
        cfg,
        PeerKind::Broker,
        Instant::now() + Duration::from_secs(10),
        ConnPolicy::default(),
    )
    .map_err(|e| format!("{e:?}"))
}

/// A session-client dialer through the broker with a paired device's
/// ticket (reconnections dial again with it).
pub struct BrokerDialer {
    pub url: BrokerUrl,
    pub ticket: Ticket,
    pub dev: Arc<Identity>,
    pub daemon: PublicKey,
    /// Dials so far.
    pub dials: std::sync::atomic::AtomicUsize,
}

impl hermitty_session_client::Dialer for BrokerDialer {
    fn dial(&self) -> Result<Box<dyn Transport>, TransportError> {
        self.dials
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        through_broker(
            &self.url,
            &self.ticket,
            &self.dev,
            PinnedKeys::One(self.daemon.clone()),
        )
        .map(|t| Box::new(t) as Box<dyn Transport>)
        .map_err(|e| TransportError::Io(std::io::Error::other(e)))
    }
}

// ------------------------------------------------------------ the tap

/// One message the broker forwarded.
pub struct Tapped {
    /// Towards the daemon (else towards the client).
    pub to_daemon: bool,
    pub bytes: Vec<u8>,
}

/// Reads a brokertap record (`direction ‖ length u32 BE ‖ message`, the
/// services' `cmd/broker/tap.go`).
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
            break; // a record being written
        }
        out.push(Tapped {
            to_daemon: b[0] == 1,
            bytes: b[5..5 + len].to_vec(),
        });
        b = &b[5 + len..];
    }
    out
}

/// What a TLS 1.3 `ClientHello` record at the start of `m` offers: its key
/// share groups. `None` when `m` does not start with a whole ClientHello.
pub fn client_hello_key_shares(m: &[u8]) -> Option<Vec<u16>> {
    // Record: type 22, legacy version, length; handshake type 1.
    if m.len() < 9 || m[0] != 22 || m[1] != 3 {
        return None;
    }
    let rlen = usize::from(u16::from_be_bytes([m[3], m[4]]));
    let rec = m.get(5..5 + rlen)?;
    if rec[0] != 1 {
        return None;
    }
    let hlen = (usize::from(rec[1]) << 16) | (usize::from(rec[2]) << 8) | usize::from(rec[3]);
    let h = rec.get(4..4 + hlen)?;
    // legacy_version (2), random (32), session id, cipher suites,
    // compression methods, extensions.
    let mut i = 34;
    let sid = usize::from(*h.get(i)?);
    i += 1 + sid;
    let cs = usize::from(u16::from_be_bytes([*h.get(i)?, *h.get(i + 1)?]));
    i += 2 + cs;
    let cm = usize::from(*h.get(i)?);
    i += 1 + cm;
    let elen = usize::from(u16::from_be_bytes([*h.get(i)?, *h.get(i + 1)?]));
    i += 2;
    let ext = h.get(i..i + elen)?;
    let mut j = 0;
    while j + 4 <= ext.len() {
        let ty = u16::from_be_bytes([ext[j], ext[j + 1]]);
        let len = usize::from(u16::from_be_bytes([ext[j + 2], ext[j + 3]]));
        let body = ext.get(j + 4..j + 4 + len)?;
        if ty == 0x0033 {
            // key_share: client_shares<0..2^16-1> of (group, key_exchange).
            let total = usize::from(u16::from_be_bytes([*body.first()?, *body.get(1)?]));
            let mut shares = body.get(2..2 + total)?;
            let mut groups = Vec::new();
            while shares.len() >= 4 {
                groups.push(u16::from_be_bytes([shares[0], shares[1]]));
                let kl = usize::from(u16::from_be_bytes([shares[2], shares[3]]));
                shares = shares.get(4 + kl..)?;
            }
            return Some(groups);
        }
        j += 4 + len;
    }
    Some(Vec::new())
}

// ------------------------------------------------------------ canaries

/// `n` random 32-byte canaries of letters and digits (printable, so the
/// same canary can be typed, printed, set as a title or copied).
pub fn canaries(n: usize) -> Vec<Vec<u8>> {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    (0..n)
        .map(|_| {
            let r: [u8; 32] = hermitty_crypto::random().expect("random");
            r.iter().map(|b| A[usize::from(*b) % A.len()]).collect()
        })
        .collect()
}

/// Finds canaries and their first 16 bytes in byte strings, in the raw
/// bytes and in every base64 (standard and URL alphabets), hex and zstd
/// view of them (spec 1.2's procedure).
pub struct Search {
    canaries: Vec<Vec<u8>>,
    prefixes: HashSet<[u8; 16]>,
}

/// A hit: which canary, in which view of what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub canary: usize,
    /// Only its first 16 bytes were found.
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

/// Decodes base64 of either alphabet leniently (no padding, trailing bits
/// ignored).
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
    pub fn new(canaries: &[Vec<u8>]) -> Self {
        Self {
            canaries: canaries.to_vec(),
            prefixes: canaries
                .iter()
                .map(|c| c[..16].try_into().expect("32-byte canary"))
                .collect(),
        }
    }

    /// Canaries (or their prefixes) in `hay` as it is.
    fn raw(&self, hay: &[u8], view: &'static str, what: &str, hits: &mut Vec<Hit>) {
        if hay.len() < 16 {
            return;
        }
        for i in 0..=hay.len() - 16 {
            let w: [u8; 16] = hay[i..i + 16].try_into().expect("16 bytes");
            if !self.prefixes.contains(&w) {
                continue;
            }
            for (n, c) in self.canaries.iter().enumerate() {
                if c[..16] == w {
                    hits.push(Hit {
                        canary: n,
                        prefix_only: hay.get(i..i + c.len()) != Some(c.as_slice()),
                        view,
                        what: format!("{what} at {i}"),
                    });
                }
            }
        }
    }

    /// Every view of `hay`: raw, base64 runs (4 alignments), hex runs (2
    /// alignments), and every zstd frame start decompressed (bounded; a
    /// malformed or trailing part ends that view, what came before counts).
    pub fn scan(&self, hay: &[u8], what: &str) -> Vec<Hit> {
        let mut hits = Vec::new();
        self.raw(hay, "raw", what, &mut hits);
        // base64: maximal runs of either alphabet, at least 22 characters
        // (16 bytes).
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
        // hex: runs of at least 32 digits.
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
        // zstd: every frame magic.
        const MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
        for (pos, _) in hay
            .windows(4)
            .enumerate()
            .filter(|(_, w)| *w == MAGIC.as_slice())
        {
            let mut out = Vec::new();
            let _ =
                hermitty_session_proto::decompress_bounded(&hay[pos..], 8 << 20, 4096, &mut out);
            self.raw(&out, "zstd", what, &mut hits);
        }
        hits
    }
}

/// Every regular file under `dir`, recursively.
pub fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(p),
                Ok(t) if t.is_file() => out.push(p),
                _ => {}
            }
        }
    }
    out
}

/// Whether `needle` occurs in `hay`.
pub fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

// ------------------------------------------------------------ raw device

/// A device's attach-protocol connection over a [`TlsTransport`] (the
/// pairing step, and the raw checks of revocation), with a reader thread.
pub struct Dev {
    w: Box<dyn std::io::Write + Send>,
    enc: hermitty_session_proto::Encoder,
    rx: std::sync::mpsc::Receiver<hermitty_session_proto::Message>,
    stop: hermitty_session_transport::ShutdownHandle,
    pub exporter: hermitty_session_tls::ExporterHandle,
    seq: u32,
}

impl Drop for Dev {
    fn drop(&mut self) {
        self.stop.shutdown();
    }
}

impl Dev {
    pub fn new(mut t: TlsTransport) -> Self {
        use hermitty_session_proto::{Decoder, FRAME_HEADER_LEN, FrameHeader, Limits, Message};
        let w = t.split_writer().expect("split writer");
        let stop = t.shutdown_handle();
        let exporter = t.exporter_handle();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("exit6-dev".into())
            .spawn(move || {
                let mut dec = Decoder::new(Limits::default());
                dec.set_max_frame(hermitty_session_proto::MAX_MAX_FRAME);
                loop {
                    let mut head = [0u8; FRAME_HEADER_LEN];
                    if t.read_exact(&mut head).is_err() {
                        return;
                    }
                    let Some(h) = FrameHeader::parse(&head) else {
                        return;
                    };
                    let mut f = vec![0u8; FRAME_HEADER_LEN + h.len as usize];
                    f[..FRAME_HEADER_LEN].copy_from_slice(&head);
                    if t.read_exact(&mut f[FRAME_HEADER_LEN..]).is_err() || dec.push(&f).is_err() {
                        return;
                    }
                    while let Ok(Some(m)) = dec.next() {
                        if let Message::Control(ControlMsg::ServerHello { features, .. }) = &m {
                            dec.set_features(*features);
                        }
                        if tx.send(m).is_err() {
                            return;
                        }
                    }
                }
            })
            .expect("reader thread");
        Self {
            w,
            enc: hermitty_session_proto::Encoder::new(
                hermitty_session_proto::DEFAULT_MAX_FRAME,
                false,
            ),
            rx,
            stop,
            exporter,
            seq: 0,
        }
    }

    pub fn send(&mut self, m: hermitty_session_proto::Message) {
        let mut out = Vec::new();
        self.enc.encode(&m, &mut out).expect("encodes");
        let _ = self.w.write_all(&out).and_then(|()| self.w.flush());
    }

    pub fn control(&mut self, c: ControlMsg) {
        self.send(hermitty_session_proto::Message::Control(c));
    }

    /// Skips messages until one matches; panics on a close or after 30 s.
    pub fn expect(&self, what: &str, f: impl Fn(&ControlMsg) -> bool) -> ControlMsg {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            match self
                .rx
                .recv_timeout(end.saturating_duration_since(Instant::now()))
            {
                Ok(hermitty_session_proto::Message::Control(c)) if f(&c) => return c,
                Ok(_) => {}
                Err(e) => panic!("no {what}: {e:?}"),
            }
        }
    }

    /// Whether the connection ended within `t` (messages skipped).
    pub fn closed_within(&self, t: Duration) -> bool {
        let end = Instant::now() + t;
        loop {
            match self
                .rx
                .recv_timeout(end.saturating_duration_since(Instant::now()))
            {
                Ok(_) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return true,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return false,
            }
        }
    }

    /// `ClientHello` (Mobile) and the daemon's answer; `resume` asks to
    /// resume.
    pub fn hello(&mut self, resume: bool) -> ControlMsg {
        use hermitty_session_proto::{DEFAULT_MAX_FRAME, features};
        self.control(ControlMsg::ClientHello {
            magic: hermitty_brand::SESSION_PROTO_MAGIC,
            versions: [1, 1],
            app_version: "exit6".into(),
            client_kind: hermitty_session_proto::msg::ClientKind::Mobile,
            features: features::OFFERED & !features::ZSTD,
            conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: vec![hermitty_vt_core::snapshot::SAVED_STATE_VERSION],
            max_frame: DEFAULT_MAX_FRAME,
            resume,
        });
        self.expect("ServerHello", |m| {
            matches!(
                m,
                ControlMsg::ServerHello { .. } | ControlMsg::Refused { .. }
            )
        })
    }

    /// Attaches to `target`: the first pane.
    pub fn attach(
        &mut self,
        target: hermitty_session_proto::msg::SessionTarget,
        params: hermitty_session_proto::msg::AttachParams,
    ) -> hermitty_session_proto::ids::PaneId {
        self.control(ControlMsg::Attach { target, params });
        match self.expect("Attached", |m| {
            matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
        }) {
            ControlMsg::Attached { panes, .. } => panes[0].pane,
            m => panic!("{m:?}"),
        }
    }

    /// Types `bytes` into `pane`.
    pub fn type_into(&mut self, pane: hermitty_session_proto::ids::PaneId, bytes: &[u8]) {
        self.seq += 1;
        let input_seq = self.seq;
        self.send(hermitty_session_proto::Message::Input(
            hermitty_session_proto::msg::InputMsg::Input {
                pane,
                input_seq,
                bytes: bytes.to_vec(),
            },
        ));
    }
}

/// Pairs `dev` through the broker by an invitation's URI (7.2, 7.3 over
/// 8.4): the device pins the daemon by the URI's key id and proves the
/// invitation on this TLS session. Returns the connection, the role, the
/// paired device's ticket and the broker URL.
pub fn pair_through_broker(
    uri: &str,
    dev: &Arc<Identity>,
) -> (
    Dev,
    hermitty_session_proto::msg::DeviceRole,
    Ticket,
    BrokerUrl,
) {
    let uri = hermitty_pairing::PairUri::parse(uri).expect("pairing URI");
    let (burl, inv) = uri.broker.clone().expect("a broker route in the URI");
    assert_eq!(inv.flags, hermitty_broker_client::FLAG_SINGLE_USE);
    let burl = BrokerUrl::parse(&burl, false).expect("broker URL");
    let t = through_broker(&burl, &inv, dev, PinnedKeys::KeyId(uri.daemon_key_id))
        .expect("through the broker");
    let mut d = Dev::new(t);
    assert!(matches!(d.hello(false), ControlMsg::ServerHello { .. }));
    let proof = hermitty_pairing::pair_proof(
        uri.secret.as_bytes(),
        &uri.inv_id,
        &dev.public(),
        &d.exporter.exporter("pair v1", None).expect("exporter"),
    );
    d.control(ControlMsg::PairRequest {
        inv_id: uri.inv_id,
        name: "exit6 phone".into(),
        platform: Platform::Android,
        install_id: [0x42; 16],
        proof,
    });
    match d.expect("Paired", |m| {
        matches!(m, ControlMsg::Paired { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Paired { role, ticket, .. } => {
            let t =
                Ticket::from_bytes(&ticket.expect("a device ticket in Paired")).expect("ticket");
            assert_eq!(t.flags, 0, "a paired device's ticket is multi-use");
            (d, role, t, burl)
        }
        m => panic!("{m:?}"),
    }
}

/// `InviteCreate` offering the hosted channel (and TLS when `tls`); the
/// URI.
pub fn invite_broker(
    admin: &TestConn,
    role: hermitty_session_proto::msg::DeviceRole,
    tls: bool,
) -> String {
    admin.send(ControlMsg::InviteCreate {
        role,
        ttl_s: 120,
        via: hermitty_session_proto::msg::InviteVia { tls, broker: true },
        join: false,
    });
    match admin.expect("Invitation", |m| {
        matches!(m, ControlMsg::Invitation { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Invitation { uri, .. } => uri,
        m => panic!("{m:?}"),
    }
}

// ------------------------------------------------------------ the setup

/// Loopback limits for tests that pair and connect many times a minute
/// (the spec's own limits are exit test 12's subject).
pub fn relaxed() -> hermitty_sessiond::listen::NetLimits {
    let r = hermitty_sessiond::listen::Rate {
        per_minute: 600,
        burst: 200,
    };
    hermitty_sessiond::listen::NetLimits {
        per_addr_handshakes: r,
        per_addr_unpaired: r,
        ..hermitty_sessiond::listen::NetLimits::default()
    }
}

/// Waits until the daemon's broker link is registered.
pub fn wait_registered(td: &hermitty_sessiond::testing::TestDaemon, broker: &GoService) {
    let link = td
        .phase6()
        .and_then(|w| w.broker.clone())
        .expect("the daemon's broker link");
    assert!(
        wait_for(SLOW, || matches!(
            hermitty_sessiond::msg::BrokerPort::state(&*link),
            hermitty_session_proto::msg::BrokerState::Registered { .. }
        )),
        "not registered: {:?}\n{}",
        hermitty_sessiond::msg::BrokerPort::state(&*link),
        broker.log_text()
    );
}

/// A test daemon (scripted panes, its own registry, loopback TLS with
/// `tls`) whose broker link registers with `broker`.
pub fn broker_daemon(broker: &GoService, tls: bool) -> hermitty_sessiond::testing::TestDaemon {
    hermitty_sessiond::testing::TestDaemon::start_with(hermitty_sessiond::testing::TestOptions {
        scripted: true,
        services: true,
        tls_listen: tls.then(|| "127.0.0.1:0".parse().expect("address")),
        net_limits: Some(relaxed()),
        // The tunnel URL in the configuration (so the grant agent wants a
        // tunnel grant) and for the broker link.
        config_toml: format!(
            "[services]\ntunnel = \"{0}\"\n\n[broker]\nenabled = true\nallow_plain_private = true\n",
            broker.url()
        ),
        broker_url: Some(broker.url()),
        ..hermitty_sessiond::testing::TestOptions::default()
    })
    .expect("test daemon")
}

/// Exit tests 1, 2 and 6's world: the fake entitlement server, the broker
/// with `--authorizer remote` against it (a brokertap build with `tap`), a
/// test daemon whose broker link registered with the tunnel grant a device
/// obtained with the `TESTKEY-` credential and deposited (9.6).
pub struct Hosted {
    pub td: hermitty_sessiond::testing::TestDaemon,
    pub admin: TestConn,
    pub daemon_key: PublicKey,
    pub broker: GoService,
    pub fake: Fake,
}

impl Hosted {
    /// `None` (after saying why) when the Go services cannot be built.
    pub fn start(test: &str, tap: bool, tls: bool) -> Option<Self> {
        let bins = broker_bin(tap).and_then(|b| Ok((b, fake_bin()?)));
        let (broker_bin, fake_bin) = match bins {
            Ok(b) => b,
            Err(why) => {
                hermitty_sessiond::testing::skip(test, &why);
                return None;
            }
        };
        let fake = Fake::start(&fake_bin);
        let broker = start_broker(&broker_bin, &fake.authorizer(), tap);
        let td = broker_daemon(&broker, tls);
        let admin = td.connect();
        let daemon_key = grant_and_deposit(&admin, &broker, Service::Tunnel, Some(&fake.key));
        wait_registered(&td, &broker);
        Some(Self {
            td,
            admin,
            daemon_key,
            broker,
            fake,
        })
    }

    /// The broker as the daemon's link sees it.
    pub fn link_state(&self) -> hermitty_session_proto::msg::BrokerState {
        let link = self
            .td
            .phase6()
            .and_then(|w| w.broker.clone())
            .expect("the daemon's broker link");
        hermitty_sessiond::msg::BrokerPort::state(&*link)
    }
}

// ------------------------------------------------------------ client lib

/// One client of the real client library (session-client's
/// `AttachedSession`) and what it received (the Phase 5 exit tests'
/// `support::Client`, over any dialer).
pub struct Remote {
    pub link: hermitty_session_client::AttachedSession,
    pub panes: BTreeMap<hermitty_core::layout::PaneId, Box<hermitty_core::Pane>>,
    pub view: Option<Box<hermitty_core::session::LayoutView>>,
    pub size: Option<(u16, u16)>,
    pub metas: BTreeMap<hermitty_core::layout::PaneId, hermitty_session_proto::layout::PaneMetaDoc>,
    pub clip_writes: Vec<Vec<u8>>,
    pub other: Vec<String>,
}

struct NoWake;

impl hermitty_core::Waker for NoWake {
    fn wake(&self) {}
}

/// Full history (vt-core spec 8).
pub const FULL: hermitty_vt_core::snapshot::SaveOptions =
    hermitty_vt_core::snapshot::SaveOptions { history_rows: None };

impl Remote {
    /// Attaches to session `name` (it exists) through `dialer` as `kind`.
    pub fn attach(
        dialer: Arc<dyn hermitty_session_client::Dialer>,
        kind: hermitty_session_proto::msg::ClientKind,
        name: &str,
        cols: u16,
        rows: u16,
    ) -> Self {
        let timing = hermitty_session_client::Timing {
            hello: Duration::from_secs(10),
            request: Duration::from_secs(30),
            ping_after: Duration::from_secs(5),
            lost_after: Duration::from_secs(15),
            backoff_first: Duration::from_millis(50),
            backoff_max: Duration::from_millis(500),
            prompt_expiry: Duration::from_secs(5),
        };
        let c = hermitty_session_client::Connection::dial(
            dialer,
            hermitty_session_client::HelloOptions::new(kind, "0.0.0"),
            timing,
        )
        .expect("hello through the broker");
        let link = c
            .attach(
                hermitty_session_client::AttachRequest {
                    kind: hermitty_session_client::AttachKind::Existing(
                        hermitty_session_proto::msg::SessionTarget::Name(name.into()),
                    ),
                    params: hermitty_sessiond::testing::attach_params(cols, rows),
                    detach_others: false,
                },
                Arc::new(NoWake),
            )
            .expect("attach through the broker");
        let mut me = Self {
            link,
            panes: BTreeMap::new(),
            view: None,
            size: None,
            metas: BTreeMap::new(),
            clip_writes: Vec::new(),
            other: Vec::new(),
        };
        me.wait("the first layout", |c| c.view.is_some());
        me
    }

    pub fn pump(&mut self) {
        use hermitty_core::session::SessionUpdate;
        for u in self.link.take_updates() {
            match u {
                SessionUpdate::Layout(v) => self.view = Some(v),
                SessionUpdate::PaneAdded { pane, handle } => {
                    self.panes.insert(pane, handle);
                }
                SessionUpdate::PaneGone { pane, .. } => {
                    self.panes.remove(&pane);
                }
                SessionUpdate::Size { cols, rows, .. } => self.size = Some((cols, rows)),
                SessionUpdate::Meta { pane, meta } => {
                    self.metas.insert(pane, meta);
                }
                SessionUpdate::ClipboardWrite { data, .. } => self.clip_writes.push(data),
                u => self.other.push(format!("{u:?}")),
            }
        }
    }

    /// Pumps until `f` holds; panics after [`SLOW`].
    pub fn wait(&mut self, what: &str, f: impl Fn(&Self) -> bool) {
        let until = Instant::now() + SLOW;
        loop {
            self.pump();
            if f(self) {
                return;
            }
            assert!(
                Instant::now() < until,
                "{what}: not within {SLOW:?}; other updates {:?}",
                self.other
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn view(&self) -> &hermitty_core::session::LayoutView {
        self.view.as_deref().expect("a layout")
    }

    /// This process's id of wire pane `w`.
    pub fn core_of(&self, w: hermitty_session_proto::ids::PaneId) -> hermitty_core::layout::PaneId {
        self.view()
            .facts
            .iter()
            .find(|(_, f)| f.pane == w)
            .map(|(p, _)| *p)
            .unwrap_or_else(|| panic!("no pane {w:?} in the client's layout"))
    }

    /// Types `bytes` into wire pane `w`.
    pub fn type_into(&self, w: hermitty_session_proto::ids::PaneId, bytes: &[u8]) {
        self.link
            .input_sink(self.core_of(w))
            .expect("an input sink")
            .send(bytes.to_vec());
    }
}

/// The daemon's pane `w`: its full saved state.
pub fn daemon_state(
    td: &hermitty_sessiond::testing::TestDaemon,
    w: hermitty_session_proto::ids::PaneId,
) -> hermitty_vt_core::snapshot::SavedState {
    let h = td.handle().panes().get(w).expect("the daemon's pane");
    h.snapshot(&FULL).0
}

/// Asks the client for all of `w`'s history, then waits until the
/// client's pane equals the daemon's exactly (the Phase 5 equality check,
/// remote-sessions 23.5 test 1).
pub fn assert_pane_equal(
    td: &hermitty_sessiond::testing::TestDaemon,
    c: &mut Remote,
    w: hermitty_session_proto::ids::PaneId,
    what: &str,
) {
    let core = c.core_of(w);
    c.wait(&format!("{what}: pane {w:?} mirrored"), |c| {
        c.panes.contains_key(&core)
    });
    c.link.want_history(core, 0);
    let until = Instant::now() + SLOW;
    let mut asked = Instant::now();
    loop {
        c.pump();
        let theirs = daemon_state(td, w);
        if c.panes[&core].lock().save_state(&FULL) == theirs {
            return;
        }
        if asked.elapsed() > Duration::from_millis(500) {
            c.link.want_history(core, 0);
            asked = Instant::now();
        }
        assert!(
            Instant::now() < until,
            "{what}: pane {w:?} differs from the daemon's"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The daemon's layout document of session `name` (an in-process
/// independent read-only attachment), with the header fields a client
/// fills from other messages cleared.
pub fn daemon_doc_body(
    td: &hermitty_sessiond::testing::TestDaemon,
    name: &str,
    cols: u16,
    rows: u16,
) -> (u64, hermitty_session_proto::layout::LayoutDoc) {
    use hermitty_session_proto::msg::{Role, SessionTarget, Subscription, ViewMode};
    let c = td.connect();
    let mut p = hermitty_sessiond::testing::attach_params(cols, rows);
    p.role = Role::ReadOnly;
    p.view = ViewMode::Independent;
    p.subscribe = Subscription::None;
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name(name.into()),
        params: p,
    });
    let ControlMsg::Attached { layout, .. } =
        c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    c.close();
    let rev = layout.rev;
    (rev, doc_body(layout))
}

/// The parts of a layout document a client and the daemon must agree on.
pub fn doc_body(
    mut d: hermitty_session_proto::layout::LayoutDoc,
) -> hermitty_session_proto::layout::LayoutDoc {
    d.rev = 0;
    d.daemon_now_ms = 0;
    d.session = hermitty_session_proto::ids::SessionId(0);
    d.name.clear();
    d.cols = 0;
    d.rows = 0;
    d.policy = hermitty_session_proto::intent::SizePolicy::default();
    d.panes.sort_by_key(|f| f.pane.0);
    d
}

/// The client's layout equals the daemon's at the same revision (the
/// daemon may publish a change after the output that caused it, so the
/// client waits for the daemon's revision).
pub fn assert_layout_equal(
    td: &hermitty_sessiond::testing::TestDaemon,
    c: &mut Remote,
    name: &str,
    what: &str,
) {
    let until = Instant::now() + SLOW;
    loop {
        let (cols, rows) = c.size.unwrap_or((80, 24));
        let (rev, d) = daemon_doc_body(td, name, cols, rows);
        c.wait(&format!("{what} at revision {rev}"), |c| {
            c.view.as_ref().is_some_and(|v| v.rev >= rev)
        });
        if c.view().rev == rev {
            assert_eq!(doc_body(c.link.wire_doc(c.view())), d, "{what}");
            return;
        }
        assert!(
            Instant::now() < until,
            "{what}: the daemon's revision kept moving"
        );
    }
}
