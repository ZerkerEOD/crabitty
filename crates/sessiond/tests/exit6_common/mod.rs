//! Shared by the Phase 6 exit tests 4 and 5 (supporter-services 23.5,
//! first runs at J2): a real daemon (`TestDaemon` with its own services:
//! the device registry with `devices.json`, the identity loader, the TLS
//! listener on loopback) and a scripted device that speaks the attach
//! protocol over a real TLS connection.

#![allow(dead_code)] // each test file uses part of it

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use crabitty_crypto::{Identity, KeySigner, PublicKey};
use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, DeviceRole, InviteVia, Platform, Role, SessionTarget,
};
use crabitty_session_proto::{
    DEFAULT_MAX_FRAME, Decoder, Encoder, FRAME_HEADER_LEN, FrameHeader, Limits, Message, features,
};
use crabitty_session_tls::{ConnPolicy, Duplex, PinnedKeys, TlsError, TlsTransport};
use crabitty_session_transport::{PeerKind, ShutdownHandle, Transport as _};
use crabitty_sessiond::listen::{NetLimits, Rate};
use crabitty_sessiond::testing::{TestConn, TestDaemon, TestOptions, attach_params};

pub const T: Duration = Duration::from_secs(10);

/// Limits for a test that pairs many times a minute from loopback (the
/// spec's own limits are exit test 12's subject).
pub fn relaxed() -> NetLimits {
    NetLimits {
        per_addr_handshakes: Rate {
            per_minute: 600,
            burst: 200,
        },
        per_addr_unpaired: Rate {
            per_minute: 600,
            burst: 200,
        },
        ..NetLimits::default()
    }
}

/// A daemon with its real registry and a loopback TLS listener.
pub fn daemon() -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        tls_listen: Some("127.0.0.1:0".parse().expect("address")),
        net_limits: Some(relaxed()),
        ..TestOptions::default()
    })
    .expect("test daemon")
}

/// An invitation as the admin got it.
pub struct Inv {
    pub inv_id: [u8; 16],
    pub secret: [u8; 32],
    pub uri: String,
    pub endpoints: Vec<String>,
}

/// `InviteCreate` from an admin connection.
pub fn invite(admin: &TestConn, role: DeviceRole) -> Inv {
    admin.send(ControlMsg::InviteCreate {
        role,
        ttl_s: 120,
        via: InviteVia {
            tls: true,
            broker: false,
        },
        join: false,
    });
    match admin.expect("Invitation", |m| {
        matches!(m, ControlMsg::Invitation { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Invitation {
            inv_id,
            secret,
            uri,
            endpoints,
            ..
        } => Inv {
            inv_id,
            secret,
            uri,
            endpoints,
        },
        m => panic!("{m:?}"),
    }
}

/// A device's TLS connection with an attach-protocol reader on a thread.
pub struct Net {
    /// The device end's local TCP address (its socket's state is read
    /// from `/proc/net/tcp`, [`tcp_established`]).
    pub local_addr: SocketAddr,
    pub tls_exporter: crabitty_session_tls::ExporterHandle,
    pub peer_key: PublicKey,
    w: Box<dyn Write + Send>,
    enc: Encoder,
    rx: Receiver<Message>,
    stop: ShutdownHandle,
    input_seq: u32,
}

impl Drop for Net {
    fn drop(&mut self) {
        self.stop.shutdown();
    }
}

/// Connects to `addr` as `dev`, verifying the daemon by `pin`.
pub fn connect(addr: SocketAddr, dev: &Arc<Identity>, pin: PinnedKeys) -> Result<Net, TlsError> {
    let sock = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    let local_addr = sock.local_addr()?;
    let cfg = crabitty_session_tls::client_config(dev.clone() as Arc<dyn KeySigner>, pin)?;
    let mut t = TlsTransport::connect_with(
        Duplex::tcp(sock)?,
        cfg,
        PeerKind::Tls,
        Instant::now() + T,
        ConnPolicy::default(),
    )?;
    let w = t.split_writer()?;
    let stop = t.shutdown_handle();
    let tls_exporter = t.exporter_handle();
    let peer_key = t.peer_key();
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("exit6-reader".into())
        .spawn(move || {
            let mut dec = Decoder::new(Limits::default());
            dec.set_max_frame(crabitty_session_proto::MAX_MAX_FRAME);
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
    Ok(Net {
        local_addr,
        tls_exporter,
        peer_key,
        w,
        enc: Encoder::new(DEFAULT_MAX_FRAME, false),
        rx,
        stop,
        input_seq: 0,
    })
}

impl Net {
    pub fn send(&mut self, m: Message) {
        let mut out = Vec::new();
        self.enc.encode(&m, &mut out).expect("encodes");
        let _ = self.w.write_all(&out).and_then(|()| self.w.flush());
    }

    pub fn control(&mut self, c: ControlMsg) {
        self.send(Message::Control(c));
    }

    /// The next control message within `t`; `None` when the daemon closed
    /// or nothing came.
    pub fn recv(&self, t: Duration) -> Option<ControlMsg> {
        let end = Instant::now() + t;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(Message::Control(c)) => return Some(c),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }

    /// Skips messages until one matches; panics on a close or a timeout.
    pub fn expect(&self, what: &str, f: impl Fn(&ControlMsg) -> bool) -> ControlMsg {
        let end = Instant::now() + T;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(Message::Control(c)) if f(&c) => return c,
                Ok(_) => {}
                Err(e) => panic!("no {what}: {e:?}"),
            }
        }
    }

    /// Whether the daemon closed the connection within `t` (messages before
    /// the close are skipped).
    pub fn closed_within(&self, t: Duration) -> bool {
        let end = Instant::now() + t;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => return true,
                Err(RecvTimeoutError::Timeout) => return false,
            }
        }
    }

    /// `ClientHello` and the daemon's `ServerHello`: `(admin, ceiling,
    /// granted features)`.
    pub fn hello(&mut self, kind: ClientKind) -> (bool, Role, u64) {
        self.control(ControlMsg::ClientHello {
            magic: crabitty_brand::SESSION_PROTO_MAGIC,
            versions: [1, 1],
            app_version: "exit6".into(),
            client_kind: kind,
            features: features::OFFERED & !features::ZSTD,
            conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: vec![crabitty_vt_core::snapshot::SAVED_STATE_VERSION],
            max_frame: DEFAULT_MAX_FRAME,
            resume: false,
        });
        match self.expect("ServerHello", |m| {
            matches!(
                m,
                ControlMsg::ServerHello { .. } | ControlMsg::Refused { .. }
            )
        }) {
            ControlMsg::ServerHello {
                admin,
                role_ceiling,
                features,
                ..
            } => (admin, role_ceiling, features),
            m => panic!("{m:?}"),
        }
    }

    /// `PairRequest` with this proof; the daemon's answer.
    pub fn pair_request(&mut self, inv_id: [u8; 16], proof: [u8; 32]) -> ControlMsg {
        self.control(ControlMsg::PairRequest {
            inv_id,
            name: "test phone".into(),
            platform: Platform::Android,
            install_id: [0x42; 16],
            proof,
        });
        self.expect("Paired or Error", |m| {
            matches!(m, ControlMsg::Paired { .. } | ControlMsg::Error { .. })
        })
    }

    /// This connection's `pair v1` exporter.
    pub fn pair_exporter(&self) -> [u8; 32] {
        self.tls_exporter
            .exporter("pair v1", None)
            .expect("exporter")
    }

    /// Attaches to `target` (or creates a session with `name`): the first
    /// pane.
    pub fn attach(&mut self, target: SessionTarget) -> crabitty_session_proto::ids::PaneId {
        self.control(ControlMsg::Attach {
            target,
            params: attach_params(80, 24),
        });
        match self.expect("Attached", |m| {
            matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
        }) {
            ControlMsg::Attached { panes, .. } => panes[0].pane,
            m => panic!("{m:?}"),
        }
    }

    /// Types `bytes` into `pane`.
    pub fn type_into(&mut self, pane: crabitty_session_proto::ids::PaneId, bytes: &[u8]) {
        self.input_seq += 1;
        self.send(Message::Input(
            crabitty_session_proto::msg::InputMsg::Input {
                pane,
                input_seq: self.input_seq,
                bytes: bytes.to_vec(),
            },
        ));
    }
}

/// Pairs `dev` by the pairing URI an admin's invitation built (7.2, 7.3):
/// the device pins the daemon by the URI's key id, proves the invitation on
/// this TLS session and goes on as an attach connection. Returns the
/// connection and the `Paired` role.
pub fn pair_by_uri(td: &TestDaemon, inv: &Inv, dev: &Arc<Identity>) -> (Net, DeviceRole) {
    let uri = crabitty_pairing::PairUri::parse(&inv.uri).expect("pairing URI");
    assert_eq!(uri.inv_id, inv.inv_id);
    assert_eq!(uri.endpoints, inv.endpoints);
    let addr: SocketAddr = uri.endpoints[0].parse().expect("endpoint");
    assert_eq!(
        Some(addr),
        td.tls_addr(),
        "the invitation offers the listener"
    );
    let mut n = connect(addr, dev, PinnedKeys::KeyId(uri.daemon_key_id)).expect("TLS");
    assert_eq!(n.peer_key.key_id(), uri.daemon_key_id);
    let (admin, ceiling, f) = n.hello(ClientKind::Mobile);
    assert!(
        !admin && ceiling == Role::ReadOnly,
        "unpaired grants nothing"
    );
    assert_ne!(f & features::DEVICES, 0);
    let proof = crabitty_pairing::pair_proof(
        uri.secret.as_bytes(),
        &uri.inv_id,
        &dev.public(),
        &n.pair_exporter(),
    );
    match n.pair_request(uri.inv_id, proof) {
        ControlMsg::Paired { role, .. } => (n, role),
        m => panic!("{m:?}"),
    }
}

/// A session with one scripted pane, made by the admin.
pub fn session(admin: &TestConn, name: &str) -> crabitty_session_proto::ids::SessionId {
    admin.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: crabitty_session_proto::intent::Launch::default(),
        size: None,
        attach: None,
    });
    match admin.expect("Created", |m| matches!(m, ControlMsg::Created { .. })) {
        ControlMsg::Created { session, .. } => session,
        _ => unreachable!(),
    }
}

/// Whether the IPv4 TCP socket bound to `local` is still `ESTABLISHED`
/// (Linux `/proc/net/tcp`). Once the peer shut the connection down, the
/// socket is in `CLOSE_WAIT` (or gone after this side closed it too), so a
/// `false` read at some moment proves the peer's close came before it. On
/// loopback the peer's FIN reaches this socket before its `shutdown(2)`
/// returns.
pub fn tcp_established(local: SocketAddr) -> bool {
    let SocketAddr::V4(v4) = local else {
        panic!("an IPv4 loopback socket was expected: {local}");
    };
    let want = format!(
        "{:08X}:{:04X}",
        u32::from_le_bytes(v4.ip().octets()),
        v4.port()
    );
    let table = std::fs::read_to_string("/proc/net/tcp").expect("/proc/net/tcp");
    table.lines().skip(1).any(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        f.len() > 3 && f[1] == want && f[3] == "01"
    })
}

/// Waits until `f` holds, at most [`T`].
pub fn wait_until(mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + T;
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

/// The daemon key the listener presents.
pub fn daemon_key(td: &TestDaemon) -> PublicKey {
    td.tls_key().expect("tls listener")
}

pub fn fresh_device() -> Arc<Identity> {
    Arc::new(Identity::generate().expect("key"))
}

/// Reads whatever the stream has (for unix-socket helpers).
pub fn drain(s: &mut dyn Read) {
    let mut b = [0u8; 4096];
    let _ = s.read(&mut b);
}

/// The loopback HTTP/1.1 client of the sync conformance suite (an
/// `Exchange` to one `host:port`), for the Go services in exit tests 7 to
/// 11 (EXIT6 half B).
#[path = "../../../sync/conformance/http.rs"]
pub mod sync_http;

/// Helpers of exit tests 7 to 11 and the additions to 4 and 5 (EXIT6 half
/// B): the Go services built offline from the services checkout, the
/// plugin tool's `net-fetch` helper, `TESTKEY-` credentials made per run,
/// the `test` channels, searches over state trees, and an attach-protocol
/// wire over any transport (a dialled one included).
pub mod half_b {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use crabitty_relay_client::{Exchange, HttpRequest, HttpResponse, RelayUrl};
    use crabitty_session_proto::msg::{ClientKind, ControlMsg, Role, SessionTarget};
    use crabitty_session_proto::{
        DEFAULT_MAX_FRAME, Decoder, Encoder, FRAME_HEADER_LEN, FrameHeader, Limits, Message,
        features,
    };
    use crabitty_session_transport::{ShutdownHandle, Transport};
    use crabitty_sessiond::relay::Exchanges;
    use crabitty_sessiond::testing::{attach_params, built_binary, private_root};

    use super::T;

    /// Says why a test skips (the gate lists it).
    pub fn skip(test: &str, why: &str) {
        crabitty_sessiond::testing::skip(test, why);
    }

    /// A private temporary directory, removed on drop.
    #[derive(Debug)]
    pub struct TempDir(pub PathBuf);

    impl TempDir {
        pub fn new() -> Self {
            Self(private_root().expect("temporary directory"))
        }
    }

    impl Default for TempDir {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Writes a new file with mode 0600.
    pub fn write_private(path: &Path, bytes: &[u8]) {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true).mode(0o600);
        o.open(path)
            .and_then(|mut f| f.write_all(bytes))
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    }

    /// A `TESTKEY-` credential made for this run (27.1: the only
    /// credential format in either repository).
    pub fn test_key() -> String {
        let r: [u8; 24] = crabitty_crypto::random().expect("random");
        format!(
            "TESTKEY-{}",
            crabitty_relay_client::encoding::b64_encode(&r)
        )
    }

    /// Lowercase hex.
    pub fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// `<ENV_PREFIX>_SERVICES_REPO`, else a `<dir>-services` checkout
    /// beside an ancestor of this crate (the gate places it there).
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

    /// `./cmd/<cmd>` of the services checkout, built once per process
    /// offline (`GOPROXY=off`, vendored modules or the Go cache).
    /// `Err(why)` to skip when the checkout or Go is missing; with both, a
    /// failed build fails the test.
    pub fn go_binary(cmd: &str) -> Result<PathBuf, String> {
        static BUILT: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
        static DIR: OnceLock<TempDir> = OnceLock::new();
        let Some(repo) = services_repo() else {
            return Err(format!(
                "the services checkout was not found (set {}_SERVICES_REPO)",
                crabitty_brand::ENV_PREFIX
            ));
        };
        if !repo.join("cmd").join(cmd).is_dir() {
            return Err(format!("the services checkout has no cmd/{cmd}"));
        }
        if Command::new("go")
            .arg("version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return Err("no Go toolchain on PATH".into());
        }
        let built = BUILT.get_or_init(|| Mutex::new(HashMap::new()));
        let mut built = built
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(p) = built.get(cmd) {
            return Ok(p.clone());
        }
        let dir = DIR.get_or_init(TempDir::new);
        let bin = dir.0.join(cmd);
        let out = Command::new("go")
            .args(["build", "-trimpath", "-o"])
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
            "cmd/{cmd} did not build offline: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        built.insert(cmd.to_owned(), bin.clone());
        Ok(bin)
    }

    /// The plugin tool (its `net-fetch` helper makes the daemon's relay,
    /// grant and sync exchanges), built by `cargo build --workspace
    /// --bins` (`just test`). `Err(why)` to skip.
    pub fn plugin_tool() -> Result<PathBuf, String> {
        built_binary(crabitty_brand::PLUGIN_TOOL_BINARY_NAME).ok_or_else(|| {
            format!(
                "{} is not built (cargo build --workspace --bins)",
                crabitty_brand::PLUGIN_TOOL_BINARY_NAME
            )
        })
    }

    /// An Ed25519 private key in PKCS#8 PEM (the Go services' grant-key
    /// format) from a seed made for this run.
    pub fn ed25519_pem(seed: &[u8; 32]) -> String {
        const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut der = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        der.extend_from_slice(seed);
        let mut s = String::new();
        for c in der.chunks(3) {
            let n = u32::from(c[0]) << 16
                | u32::from(*c.get(1).unwrap_or(&0)) << 8
                | u32::from(*c.get(2).unwrap_or(&0));
            for (i, sh) in [18, 12, 6, 0].into_iter().enumerate() {
                s.push(if i <= c.len() {
                    char::from(A[(n >> sh & 63) as usize])
                } else {
                    '='
                });
            }
        }
        format!("-----BEGIN PRIVATE KEY-----\n{s}\n-----END PRIVATE KEY-----\n")
    }

    /// A Go service process on loopback; killed on drop.
    pub struct GoProc {
        child: Child,
        /// Its private directory (database, data, log, ready file).
        pub dir: TempDir,
        /// The address it listens on (`host:port`).
        pub addr: String,
        /// Its standard error.
        pub log: PathBuf,
    }

    impl std::fmt::Debug for GoProc {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("GoProc").field("addr", &self.addr).finish()
        }
    }

    impl Drop for GoProc {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl GoProc {
        /// Starts `bin args…` in `dir` and waits for the first line of
        /// `ready` (the address).
        pub fn start(bin: &Path, args: Vec<OsString>, dir: TempDir, ready: &Path) -> Self {
            let log = dir.0.join("stderr.log");
            let child = Command::new(bin)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(&log).expect("log file"))
                .spawn()
                .unwrap_or_else(|e| panic!("{}: {e}", bin.display()));
            let mut p = Self {
                child,
                dir,
                addr: String::new(),
                log,
            };
            let end = Instant::now() + Duration::from_secs(30);
            loop {
                if let Ok(t) = std::fs::read_to_string(ready)
                    && let Some(a) = t.lines().next()
                    && !a.trim().is_empty()
                {
                    p.addr = a.trim().trim_start_matches("http://").to_owned();
                    return p;
                }
                if let Ok(Some(st)) = p.child.try_wait() {
                    panic!("{} exited ({st}): {}", bin.display(), p.log_tail());
                }
                assert!(
                    Instant::now() < end,
                    "{} did not start: {}",
                    bin.display(),
                    p.log_tail()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// The last lines of its log.
        pub fn log_tail(&self) -> String {
            let t = std::fs::read_to_string(&self.log).unwrap_or_default();
            let l: Vec<&str> = t.lines().collect();
            l[l.len().saturating_sub(15)..].join("\n")
        }

        /// `http://addr`.
        pub fn url(&self) -> String {
            format!("http://{}", self.addr)
        }

        /// Stops it (SIGKILL) now.
        pub fn kill(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// One request to a loopback HTTP server: `(status, body)`.
    pub fn http(
        addr: &str,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, Vec<u8>) {
        let r = super::sync_http::Http {
            addr: addr.to_owned(),
        }
        .exchange(HttpRequest {
            method: method.into(),
            url: format!("http://{addr}{path}"),
            headers: headers
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
            body: body.to_vec(),
        })
        .unwrap_or_else(|e| panic!("{method} {path}: {e}"));
        (r.status, r.body)
    }

    /// The fake supporter service (`cmd/fake-entitlement`, spec 9.7) with
    /// one fixture; its server bearer and request log.
    #[derive(Debug)]
    pub struct Supporter {
        pub proc: GoProc,
        /// The server bearer (a `TESTKEY-` value made for this run).
        pub bearer: String,
        /// A 0600 file holding it (`--entitlement-bearer`).
        pub bearer_file: PathBuf,
        /// The request log (JSON lines).
        pub request_log: PathBuf,
    }

    impl Supporter {
        /// Starts the fake with these `keys` (fixture objects, 9.7).
        /// `Err(why)` to skip.
        pub fn start(keys: &serde_json::Value) -> Result<Self, String> {
            let bin = go_binary("fake-entitlement")?;
            let dir = TempDir::new();
            let bearer = test_key();
            let bearer_file = dir.0.join("bearer");
            write_private(&bearer_file, bearer.as_bytes());
            let fixture = serde_json::json!({
                "bearer_sha256": hex(&crabitty_crypto::sha256(bearer.as_bytes())),
                "keys": keys,
                "faults": { "status": null, "delay_ms": 0, "malformed": false },
            });
            let fx = dir.0.join("fixture.json");
            write_private(&fx, fixture.to_string().as_bytes());
            let ready = dir.0.join("addr");
            let request_log = dir.0.join("requests.jsonl");
            let args = vec![
                "--fixture".into(),
                fx.into_os_string(),
                "--listen".into(),
                "127.0.0.1:0".into(),
                "--log".into(),
                request_log.clone().into_os_string(),
                "--addr-file".into(),
                ready.clone().into_os_string(),
            ];
            let proc = GoProc::start(&bin, args, dir, &ready);
            Ok(Self {
                proc,
                bearer,
                bearer_file,
                request_log,
            })
        }

        /// The entitlement endpoint (`--entitlement-url`).
        pub fn url(&self) -> String {
            format!("http://{}/api/entitlement", self.proc.addr)
        }

        fn put(&self, path: &str, v: &serde_json::Value) {
            let auth = format!("Bearer {}", self.bearer);
            let (st, b) = http(
                &self.proc.addr,
                "PUT",
                path,
                &[
                    ("Authorization", &auth),
                    ("Content-Type", "application/json"),
                ],
                v.to_string().as_bytes(),
            );
            assert!(
                (200..300).contains(&st),
                "PUT {path}: {st} {}",
                String::from_utf8_lossy(&b)
            );
        }

        /// Replaces the injected faults (an outage starts or ends).
        pub fn set_faults(&self, v: &serde_json::Value) {
            self.put("/_fake/faults", v);
        }

        /// Adds or replaces a key (support ends, a cap changes).
        pub fn put_key(&self, v: &serde_json::Value) {
            self.put("/_fake/key", v);
        }

        /// The request log's lines.
        pub fn requests(&self) -> Vec<serde_json::Value> {
            std::fs::read_to_string(&self.request_log)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect()
        }
    }

    /// A fixture key object (9.7) for `credential`, active for every
    /// service with these named `limits` (test data, never product
    /// policy) and device caps, and a `level` and `tier` the services
    /// must ignore.
    pub fn fixture_key(
        credential: &str,
        limits: &serde_json::Value,
        max_devices: &serde_json::Value,
        period_end: Option<&str>,
    ) -> serde_json::Value {
        let svc = serde_json::json!({ "active": true, "reason": null, "limits": limits });
        serde_json::json!({
            "key_sha256": hex(&crabitty_crypto::sha256(credential.as_bytes())),
            "account_ref": hex(&crabitty_crypto::random::<16>().expect("random")),
            "active": true,
            "period_end": period_end,
            "services": { "relay": svc, "sync": svc, "tunnel": svc },
            "max_devices": max_devices,
            "level": 7,
            "tier": "TESTTIER",
        })
    }

    /// A Go service's grant key: a fresh seed and its PEM file in `dir`.
    pub fn grant_key_file(dir: &Path) -> ([u8; 32], PathBuf) {
        let seed: [u8; 32] = crabitty_crypto::random().expect("random");
        let p = dir.join("grant-key.pem");
        write_private(&p, ed25519_pem(&seed).as_bytes());
        (seed, p)
    }

    /// The Go relay (`cmd/relay serve`) on loopback with the `remote`
    /// authorizer against `sup`, the fake push provider recording to
    /// `<dir>/push.jsonl`, heartbeats down to 1 s (`--dev`), no rate
    /// limit and no client addresses in its log; `extra` flags are
    /// appended. `Err(why)` to skip.
    pub fn go_relay(sup: &Supporter, extra: &[&str]) -> Result<GoProc, String> {
        let bin = go_binary("relay")?;
        let dir = TempDir::new();
        let (_, key) = grant_key_file(&dir.0);
        let ready = dir.0.join("ready");
        let mut args: Vec<OsString> = vec![
            "serve".into(),
            "--listen".into(),
            "127.0.0.1:0".into(),
            "--db".into(),
            dir.0.join("relay.db").into_os_string(),
            "--ready-file".into(),
            ready.clone().into_os_string(),
            "--dev".into(),
            "--rate".into(),
            "0".into(),
            "--log-ip=false".into(),
            "--authorizer".into(),
            "remote".into(),
            "--entitlement-url".into(),
            sup.url().into(),
            "--entitlement-bearer".into(),
            sup.bearer_file.clone().into_os_string(),
            "--grant-key".into(),
            key.into_os_string(),
            "--push-providers".into(),
            "fake".into(),
            "--push-fake-record".into(),
            dir.0.join("push.jsonl").into_os_string(),
        ];
        args.extend(extra.iter().map(OsString::from));
        Ok(GoProc::start(&bin, args, dir, &ready))
    }

    /// The Go sync server (`cmd/sync serve`) on loopback with the `none`
    /// authorizer and a private data directory (`<dir>/data`).
    /// `Err(why)` to skip.
    pub fn go_sync() -> Result<GoProc, String> {
        let bin = go_binary("sync")?;
        let dir = TempDir::new();
        let (_, key) = grant_key_file(&dir.0);
        let ready = dir.0.join("ready");
        let args: Vec<OsString> = vec![
            "serve".into(),
            "--listen".into(),
            "127.0.0.1:0".into(),
            "--rate".into(),
            "0".into(),
            "--grant-key".into(),
            key.into_os_string(),
            "--data".into(),
            dir.0.join("data").into_os_string(),
            "--ready-file".into(),
            ready.clone().into_os_string(),
            "--authorizer".into(),
            "none".into(),
        ];
        Ok(GoProc::start(&bin, args, dir, &ready))
    }

    /// Exchanges over the loopback HTTP client to one Go server (the
    /// sync agent's `sync_exchanges`): every origin is that server.
    pub struct LoopbackExchanges(pub String);

    impl Exchanges for LoopbackExchanges {
        fn pinned(&self, _origin: &RelayUrl, _timeout: Duration) -> Arc<dyn Exchange> {
            Arc::new(super::sync_http::Http {
                addr: self.0.clone(),
            })
        }
    }

    /// Exchanges that all go to one in-process server (`FakeSyncServer`).
    pub struct SharedExchanges(pub Arc<dyn Exchange>);

    impl Exchanges for SharedExchanges {
        fn pinned(&self, _origin: &RelayUrl, _timeout: Duration) -> Arc<dyn Exchange> {
            Arc::clone(&self.0)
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

    /// An exchange answered by a closure (an in-process fake).
    pub struct FnExchange(pub Box<dyn Fn(HttpRequest) -> HttpResponse + Send + Sync>);

    impl Exchange for FnExchange {
        fn exchange(
            &self,
            r: HttpRequest,
        ) -> Result<HttpResponse, crabitty_relay_client::ExchangeError> {
            Ok((self.0)(r))
        }
    }

    // ------------------------------------------------------------ channels

    /// The lines a `test` channel wrote (`<state>/sessiond/test-channels`).
    pub fn channel_lines(state: &Path, ch: &str) -> Vec<String> {
        std::fs::read_to_string(
            state
                .join("sessiond")
                .join("test-channels")
                .join(format!("{ch}.jsonl")),
        )
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
    }

    /// The lines of type `ty` on channel `ch`.
    pub fn of_type(state: &Path, ch: &str, ty: &str) -> Vec<String> {
        let needle = format!("\"type\":\"{ty}\"");
        channel_lines(state, ch)
            .into_iter()
            .filter(|l| l.contains(&needle))
            .collect()
    }

    /// Waits until channel `ch` has `n` lines of type `ty` (within `t`).
    pub fn wait_channel(state: &Path, ch: &str, ty: &str, n: usize, t: Duration) -> Vec<String> {
        let end = Instant::now() + t;
        loop {
            let l = of_type(state, ch, ty);
            if l.len() >= n {
                return l;
            }
            if Instant::now() >= end {
                let log = std::fs::read_to_string(state.join("sessiond").join("events.log"))
                    .unwrap_or_default();
                panic!(
                    "{ch}: no {n} × {ty} within {t:?}; got {:#?}\nevents.log:\n{log}",
                    channel_lines(state, ch)
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until `f` gives `Some`, at most `t`.
    pub fn wait_for<R>(what: &str, t: Duration, mut f: impl FnMut() -> Option<R>) -> R {
        let end = Instant::now() + t;
        loop {
            if let Some(r) = f() {
                return r;
            }
            assert!(Instant::now() < end, "not within {t:?}: {what}");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    // ------------------------------------------------------------ searches

    /// Every regular file below `root` (links not followed).
    pub fn files(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let Ok(ft) = e.file_type() else { continue };
                if ft.is_dir() {
                    stack.push(e.path());
                } else if ft.is_file() {
                    out.push(e.path());
                }
            }
        }
        out
    }

    /// The files below `root` holding any of `needles`, with the needle.
    pub fn holding(root: &Path, needles: &[&[u8]]) -> Vec<(PathBuf, String)> {
        let mut out = Vec::new();
        for p in files(root) {
            let Ok(b) = std::fs::read(&p) else { continue };
            for n in needles {
                if !n.is_empty() && b.windows(n.len()).any(|w| w == *n) {
                    out.push((p.clone(), String::from_utf8_lossy(n).into_owned()));
                }
            }
        }
        out
    }

    // ------------------------------------------------------------ the wire

    /// The attach protocol over any transport (a dialled splice, a
    /// session-client transport): a reader thread decodes, the test
    /// writes.
    pub struct Wire {
        w: Box<dyn std::io::Write + Send>,
        enc: Encoder,
        rx: Receiver<Message>,
        stop: ShutdownHandle,
        input_seq: u32,
    }

    impl Drop for Wire {
        fn drop(&mut self) {
            self.stop.shutdown();
        }
    }

    impl Wire {
        pub fn over(mut t: Box<dyn Transport>) -> Self {
            let w = t.split_writer().expect("writer");
            let stop = t.shutdown_handle();
            let (tx, rx) = channel();
            std::thread::Builder::new()
                .name("exit6b-reader".into())
                .spawn(move || {
                    let mut dec = Decoder::new(Limits::default());
                    dec.set_max_frame(crabitty_session_proto::MAX_MAX_FRAME);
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
                        if t.read_exact(&mut f[FRAME_HEADER_LEN..]).is_err()
                            || dec.push(&f).is_err()
                        {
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
                enc: Encoder::new(DEFAULT_MAX_FRAME, false),
                rx,
                stop,
                input_seq: 0,
            }
        }

        pub fn send(&mut self, m: Message) {
            let mut out = Vec::new();
            self.enc.encode(&m, &mut out).expect("encodes");
            let _ = self.w.write_all(&out).and_then(|()| self.w.flush());
        }

        pub fn control(&mut self, c: ControlMsg) {
            self.send(Message::Control(c));
        }

        /// Skips messages until one matches; panics on a close or after
        /// [`T`].
        pub fn expect(&self, what: &str, f: impl Fn(&ControlMsg) -> bool) -> ControlMsg {
            let end = Instant::now() + T;
            loop {
                let left = end.saturating_duration_since(Instant::now());
                match self.rx.recv_timeout(left) {
                    Ok(Message::Control(c)) if f(&c) => return c,
                    Ok(_) => {}
                    Err(e) => panic!("no {what}: {e:?}"),
                }
            }
        }

        /// Whether the peer closed within `t`.
        pub fn closed_within(&self, t: Duration) -> bool {
            let end = Instant::now() + t;
            loop {
                let left = end.saturating_duration_since(Instant::now());
                match self.rx.recv_timeout(left) {
                    Ok(_) => {}
                    Err(RecvTimeoutError::Disconnected) => return true,
                    Err(RecvTimeoutError::Timeout) => return false,
                }
            }
        }

        /// `ClientHello` and the `ServerHello`: `(admin, ceiling,
        /// features)`.
        pub fn hello(&mut self, kind: ClientKind) -> (bool, Role, u64) {
            self.control(ControlMsg::ClientHello {
                magic: crabitty_brand::SESSION_PROTO_MAGIC,
                versions: [1, 1],
                app_version: "exit6b".into(),
                client_kind: kind,
                features: features::OFFERED & !features::ZSTD,
                conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
                saved_state_versions: vec![crabitty_vt_core::snapshot::SAVED_STATE_VERSION],
                max_frame: DEFAULT_MAX_FRAME,
                resume: false,
            });
            match self.expect("ServerHello", |m| {
                matches!(
                    m,
                    ControlMsg::ServerHello { .. } | ControlMsg::Refused { .. }
                )
            }) {
                ControlMsg::ServerHello {
                    admin,
                    role_ceiling,
                    features,
                    ..
                } => (admin, role_ceiling, features),
                m => panic!("{m:?}"),
            }
        }

        /// Attaches to `target`: the first pane.
        pub fn attach(&mut self, target: SessionTarget) -> crabitty_session_proto::ids::PaneId {
            self.control(ControlMsg::Attach {
                target,
                params: attach_params(80, 24),
            });
            match self.expect("Attached", |m| {
                matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
            }) {
                ControlMsg::Attached { panes, .. } => panes[0].pane,
                m => panic!("{m:?}"),
            }
        }

        /// Types `bytes` into `pane`.
        pub fn type_into(&mut self, pane: crabitty_session_proto::ids::PaneId, bytes: &[u8]) {
            self.input_seq += 1;
            self.send(Message::Input(
                crabitty_session_proto::msg::InputMsg::Input {
                    pane,
                    input_seq: self.input_seq,
                    bytes: bytes.to_vec(),
                },
            ));
        }
    }
}
