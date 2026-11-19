//! Test support for the broker client's integration tests: a test CA for
//! the outer `wss` (rcgen, keys from aws-lc-rs, generated per run), an
//! in-process fake broker written from the Go broker's `WIRE.md`, and the
//! real Go broker built offline from the services checkout.
//!
//! The Go broker is found as the other cross-checks find the services
//! checkout (`<ENV_PREFIX>_SERVICES_REPO`, else `<DIR_NAME>-services`
//! beside an ancestor of this crate). Absent checkout: the Go runs skip
//! with a message. Present checkout but no Go toolchain or a failed
//! offline build: the tests fail (the gate's container has both).

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use crabitty_broker_client::{
    AddressPolicy, BrokerUrl, ControlMsg, LinkClock, LinkTiming, LinkWake, Ticket, TrustRoots,
};
use crabitty_crypto::{PublicKey, context};
use crabitty_ws::frame::{Frame, Opcode};
use crabitty_ws::fuzz::{decode_client, encode_server};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

pub const WAIT: Duration = Duration::from_secs(10);

pub fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// Polls `f` until it holds or `WAIT` passes.
pub fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while Instant::now() < end {
        if f() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for: {what}");
}

/// Test timings: the specification's, with short backoff and poll so the
/// tests run in seconds (the logic is the same).
pub fn quick_timing() -> LinkTiming {
    LinkTiming {
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(400),
        poll: Duration::from_millis(100),
        connect: Duration::from_secs(5),
        data_open: Duration::from_secs(5),
        ..LinkTiming::default()
    }
}

// ------------------------------------------------------------------ test CA

struct AwsKey {
    kp: EcdsaKeyPair,
    pkcs8: Vec<u8>,
}

impl AwsKey {
    fn generate() -> Self {
        let rng = SystemRandom::new();
        let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let pkcs8 = doc.as_ref().to_vec();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8).unwrap();
        Self { kp, pkcs8 }
    }
}

impl rcgen::PublicKeyData for AwsKey {
    fn der_bytes(&self) -> &[u8] {
        self.kp.public_key().as_ref()
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl rcgen::SigningKey for AwsKey {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        self.kp
            .sign(&SystemRandom::new(), msg)
            .map(|s| s.as_ref().to_vec())
            .map_err(|_| rcgen::Error::RemoteKeyError)
    }
}

fn pem(label: &str, der: &[u8]) -> String {
    let b = STANDARD.encode(der);
    let mut s = format!("-----BEGIN {label}-----\n");
    for line in b.as_bytes().chunks(64) {
        s.push_str(std::str::from_utf8(line).unwrap());
        s.push('\n');
    }
    s.push_str(&format!("-----END {label}-----\n"));
    s
}

/// A random positive serial number.
fn serial() -> rcgen::SerialNumber {
    let mut b: [u8; 8] = crabitty_crypto::random().unwrap();
    b[0] &= 0x7f;
    b[0] |= 0x01;
    rcgen::SerialNumber::from(b.to_vec())
}

/// A throw-away CA and a server certificate for `localhost` and
/// 127.0.0.1, generated per run.
pub struct TestCa {
    pub root: CertificateDer<'static>,
    pub leaf: CertificateDer<'static>,
    pub leaf_key_pkcs8: Vec<u8>,
}

impl TestCa {
    pub fn new() -> Self {
        let ca_key = AwsKey::generate();
        let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca.distinguished_name
            .push(rcgen::DnType::CommonName, "throwaway broker test CA");
        ca.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        ca.not_before = rcgen::date_time_ymd(2020, 1, 1);
        ca.not_after = rcgen::date_time_ymd(2099, 1, 1);
        ca.serial_number = Some(serial());
        let ca_cert = ca.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::new(ca, &ca_key);
        let leaf_key = AwsKey::generate();
        let mut leaf = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        leaf.subject_alt_names
            .push(rcgen::SanType::IpAddress([127, 0, 0, 1].into()));
        leaf.distinguished_name
            .push(rcgen::DnType::CommonName, "throwaway broker test server");
        leaf.is_ca = rcgen::IsCa::NoCa;
        leaf.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        leaf.not_before = rcgen::date_time_ymd(2020, 1, 1);
        leaf.not_after = rcgen::date_time_ymd(2099, 1, 1);
        leaf.serial_number = Some(serial());
        let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();
        Self {
            root: ca_cert.der().clone(),
            leaf: leaf_cert.der().clone(),
            leaf_key_pkcs8: leaf_key.pkcs8.clone(),
        }
    }

    /// A policy trusting exactly this CA.
    pub fn policy(&self) -> AddressPolicy {
        AddressPolicy {
            roots: TrustRoots::Only(Arc::new(vec![self.root.clone()])),
            ..Default::default()
        }
    }

    pub fn server_config(&self) -> Arc<rustls::ServerConfig> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![self.leaf.clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.leaf_key_pkcs8.clone())),
            )
            .unwrap();
        Arc::new(cfg)
    }

    /// Writes the server certificate and key as PEM files (for the Go
    /// broker's `--tls-cert` and `--tls-key`).
    pub fn write_pem(&self, dir: &Path) -> (PathBuf, PathBuf) {
        let cert = dir.join("tls.crt");
        let key = dir.join("tls.key");
        std::fs::write(&cert, pem("CERTIFICATE", &self.leaf)).unwrap();
        write_private(&key, pem("PRIVATE KEY", &self.leaf_key_pkcs8).as_bytes());
        (cert, key)
    }
}

fn write_private(path: &Path, bytes: &[u8]) {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path).unwrap().write_all(bytes).unwrap();
}

// ------------------------------------------------------------ a fake clock

/// A clock whose sleeps return at once and are recorded; after `limit`
/// sleeps it really waits (until the link is stopped).
pub struct FakeClock {
    base: Instant,
    offset: Mutex<Duration>,
    pub sleeps: Mutex<Vec<Duration>>,
    jitter: Mutex<Vec<f64>>,
    limit: usize,
    pub nows: AtomicU64,
}

impl FakeClock {
    pub fn new(jitter: Vec<f64>, limit: usize) -> Self {
        Self {
            base: Instant::now(),
            offset: Mutex::new(Duration::ZERO),
            sleeps: Mutex::new(Vec::new()),
            jitter: Mutex::new(jitter),
            limit,
            nows: AtomicU64::new(0),
        }
    }
}

impl LinkClock for FakeClock {
    fn now(&self) -> Instant {
        self.nows.fetch_add(1, Ordering::Relaxed);
        self.base + *self.offset.lock().unwrap()
    }

    fn sleep(&self, d: Duration, wake: &LinkWake) {
        let n = {
            let mut s = self.sleeps.lock().unwrap();
            s.push(d);
            s.len()
        };
        *self.offset.lock().unwrap() += d;
        if n >= self.limit {
            wake.wait_timeout(Duration::from_secs(30));
        }
    }

    fn jitter(&self) -> f64 {
        let mut j = self.jitter.lock().unwrap();
        if j.is_empty() { 0.0 } else { j.remove(0) }
    }
}

// --------------------------------------------------------- the fake broker

/// What the fake does (set before or during a test).
#[derive(Clone, Debug, Default)]
pub struct Script {
    /// Answer `/v1/daemon` with this HTTP status instead of upgrading.
    pub refuse_daemon_upgrade: Option<u16>,
    /// Require `Authorization: Grant <this>` on `/v1/daemon` (else 401).
    pub require_grant: Option<String>,
    /// Instead of `ok`: send this text (if any), then close with the code.
    pub refuse_registration: Option<(Option<String>, u16)>,
    /// After `ok`: send this text (if any), then close with the code.
    pub end_after_ok: Option<(Option<String>, u16)>,
    /// The limits in `ok`.
    pub limits: BTreeMap<String, u64>,
    /// Do not answer pings (a broker gone silent).
    pub ignore_pings: bool,
    /// Never open... the data side: leave rendezvous unanswered by not
    /// sending them.
    pub drop_rendezvous: bool,
    /// Upgrade every client socket (no ticket check) and then never read
    /// from it again, until the fake stops: a peer whose receive buffer
    /// fills.
    pub stall_clients: bool,
}

enum Msg {
    Bin(Vec<u8>),
    Text(String),
    Close(u16),
}

struct Daemon {
    key: PublicKey,
    id: u64,
    tx: Sender<Msg>,
}

struct Pending {
    accept: [u8; 16],
    /// Frames for the client.
    to_client: Sender<Msg>,
    /// Where the client's thread finds its peer once the data socket came.
    peer: Arc<Mutex<Option<Sender<Msg>>>>,
}

/// What the fake observed, and its routing state.
#[derive(Default)]
pub struct Observed {
    pub daemon_upgrades: usize,
    pub registrations: Vec<([u8; 16], PublicKey)>,
    pub denies: Vec<Vec<[u8; 16]>>,
    pub pings: usize,
    pub upgrade_times: Vec<Instant>,
    pub grants_seen: Vec<Option<String>>,
}

struct State {
    script: Script,
    obs: Observed,
    daemons: HashMap<[u8; 16], Daemon>,
    pending: HashMap<[u8; 16], Pending>,
    denied: HashSet<[u8; 16]>,
    spent: HashSet<[u8; 16]>,
    live: HashMap<[u8; 16], Vec<Sender<Msg>>>,
    next_id: u64,
}

struct FShared {
    st: Mutex<State>,
    tls: Option<Arc<rustls::ServerConfig>>,
    stop: AtomicBool,
}

/// An in-process broker speaking the Go broker's wire (`WIRE.md`): enough
/// of it for the client's tests (registration with the signature check,
/// pings, deny, rendezvous and splice, the same 401 for every ticket
/// failure, single-use tickets, 4409 on a newer registration), plus a
/// script for refusals.
pub struct FakeBroker {
    pub addr: SocketAddr,
    sh: Arc<FShared>,
}

impl FakeBroker {
    pub fn start(tls: Option<Arc<rustls::ServerConfig>>, script: Script) -> Self {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = l.local_addr().unwrap();
        let sh = Arc::new(FShared {
            st: Mutex::new(State {
                script,
                obs: Observed::default(),
                daemons: HashMap::new(),
                pending: HashMap::new(),
                denied: HashSet::new(),
                spent: HashSet::new(),
                live: HashMap::new(),
                next_id: 0,
            }),
            tls,
            stop: AtomicBool::new(false),
        });
        let s2 = sh.clone();
        thread::spawn(move || {
            for c in l.incoming() {
                if s2.stop.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(c) = c else { continue };
                let s3 = s2.clone();
                thread::spawn(move || {
                    let _ = handle(&s3, c);
                });
            }
        });
        Self { addr, sh }
    }

    pub fn url(&self) -> BrokerUrl {
        let scheme = if self.sh.tls.is_some() { "wss" } else { "ws" };
        BrokerUrl::parse(&format!("{scheme}://127.0.0.1:{}", self.addr.port()), false).unwrap()
    }

    pub fn script(&self, f: impl FnOnce(&mut Script)) {
        f(&mut self.sh.st.lock().unwrap().script);
    }

    pub fn observed<T>(&self, f: impl FnOnce(&Observed) -> T) -> T {
        f(&self.sh.st.lock().unwrap().obs)
    }

    /// Closes every registered daemon's control socket with `code`.
    pub fn kick_daemons(&self, code: u16) {
        for d in self.sh.st.lock().unwrap().daemons.values() {
            let _ = d.tx.send(Msg::Close(code));
        }
    }
}

impl Drop for FakeBroker {
    fn drop(&mut self) {
        self.sh.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        let st = self.sh.st.lock().unwrap();
        for d in st.daemons.values() {
            let _ = d.tx.send(Msg::Close(1001));
        }
    }
}

trait Rw: Read + Write + Send {}
impl<T: Read + Write + Send> Rw for T {}

/// One server-side WebSocket connection, polled with a short read
/// timeout.
struct Conn {
    io: Box<dyn Rw>,
    buf: Vec<u8>,
}

impl Conn {
    fn read_more(&mut self) -> io::Result<bool> {
        let mut b = [0u8; 16 << 10];
        match self.io.read(&mut b) {
            Ok(0) => Err(ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                self.buf.extend_from_slice(&b[..n]);
                Ok(true)
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The next frame, `None` after a quiet poll.
    fn frame(&mut self) -> io::Result<Option<Frame>> {
        loop {
            if let Some((f, _, used)) = decode_client(&self.buf) {
                self.buf.drain(..used);
                return Ok(Some(f));
            }
            if self.buf.len() > (64 << 10) + 14 {
                return Err(ErrorKind::InvalidData.into());
            }
            if !self.read_more()? {
                return Ok(None);
            }
        }
    }

    fn send(&mut self, opcode: Opcode, payload: &[u8]) -> io::Result<()> {
        self.io.write_all(&encode_server(&Frame {
            fin: true,
            opcode,
            payload: payload.to_vec(),
        }))?;
        self.io.flush()
    }

    fn close(&mut self, code: u16) {
        let _ = self.send(Opcode::Close, &code.to_be_bytes());
    }

    fn status(&mut self, code: u16) {
        let _ = write!(
            self.io,
            "HTTP/1.1 {code} Refused\r\nContent-Length: 0\r\n\r\n"
        );
        let _ = self.io.flush();
    }
}

struct Request {
    path: String,
    key: String,
    auth: Vec<String>,
}

fn read_request(c: &mut Conn) -> io::Result<Request> {
    let end = Instant::now() + WAIT;
    let head = loop {
        if let Some(i) = c.buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&c.buf[..i]).into_owned();
            c.buf.drain(..i + 4);
            break head;
        }
        if c.buf.len() > 8 << 10 || Instant::now() > end {
            return Err(ErrorKind::InvalidData.into());
        }
        c.read_more()?;
    };
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let path = first.split(' ').nth(1).unwrap_or_default().to_owned();
    let mut key = String::new();
    let mut auth = Vec::new();
    for l in lines {
        if let Some((n, v)) = l.split_once(':') {
            let v = v.trim().to_owned();
            if n.eq_ignore_ascii_case("sec-websocket-key") {
                key = v;
            } else if n.eq_ignore_ascii_case("authorization") {
                auth.push(v);
            }
        }
    }
    Ok(Request { path, key, auth })
}

fn upgrade(c: &mut Conn, key: &str) -> io::Result<()> {
    let mut m = key.as_bytes().to_vec();
    m.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let accept = STANDARD.encode(crabitty_crypto::sha1_legacy(&m));
    write!(
        c.io,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    )?;
    c.io.flush()
}

fn unhex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut o = [0u8; 16];
    for (i, x) in o.iter_mut().enumerate() {
        *x = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(o)
}

fn token<'a>(auth: &'a [String], scheme: &str) -> Option<&'a str> {
    if auth.len() != 1 {
        return None;
    }
    auth[0].strip_prefix(scheme)?.strip_prefix(' ')
}

fn handle(sh: &Arc<FShared>, sock: TcpStream) -> io::Result<()> {
    sock.set_read_timeout(Some(Duration::from_millis(20)))?;
    sock.set_write_timeout(Some(WAIT))?;
    let io: Box<dyn Rw> = match &sh.tls {
        Some(cfg) => Box::new(rustls::StreamOwned::new(
            rustls::ServerConnection::new(cfg.clone()).map_err(io::Error::other)?,
            sock,
        )),
        None => Box::new(sock),
    };
    let mut c = Conn {
        io,
        buf: Vec::new(),
    };
    let req = read_request(&mut c)?;
    if req.path == "/v1/daemon" {
        return daemon(sh, c, &req);
    }
    if let Some(rid) = req.path.strip_prefix("/v1/r/") {
        if sh.st.lock().unwrap().script.stall_clients {
            upgrade(&mut c, &req.key)?;
            while !sh.stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(20));
            }
            return Ok(());
        }
        return client(sh, c, &req, unhex16(rid));
    }
    if let Some(conn) = req.path.strip_prefix("/v1/d/") {
        return data(sh, c, &req, unhex16(conn));
    }
    c.status(404);
    Ok(())
}

fn daemon(sh: &Arc<FShared>, mut c: Conn, req: &Request) -> io::Result<()> {
    let script = {
        let mut st = sh.st.lock().unwrap();
        st.obs.daemon_upgrades += 1;
        st.obs.upgrade_times.push(Instant::now());
        st.obs
            .grants_seen
            .push(token(&req.auth, "Grant").map(str::to_owned));
        st.script.clone()
    };
    if let Some(s) = script.refuse_daemon_upgrade {
        c.status(s);
        return Ok(());
    }
    if let Some(g) = &script.require_grant
        && token(&req.auth, "Grant") != Some(g.as_str())
    {
        c.status(401);
        return Ok(());
    }
    upgrade(&mut c, &req.key)?;
    let nonce: [u8; 32] = crabitty_crypto::random().unwrap();
    let ch = ControlMsg::Challenge {
        nonce,
        time_ms: now_ms(),
    };
    c.send(Opcode::Text, ch.to_json().as_bytes())?;
    let end = Instant::now() + WAIT;
    let reg = loop {
        if Instant::now() > end {
            c.close(1002);
            return Ok(());
        }
        match c.frame()? {
            None => {}
            Some(f) if f.opcode == Opcode::Text => break f.payload,
            Some(f) if f.opcode == Opcode::Ping => c.send(Opcode::Pong, &f.payload)?,
            Some(_) => {
                c.close(1002);
                return Ok(());
            }
        }
    };
    let Ok(ControlMsg::Register {
        key,
        routing_id,
        sig,
    }) = ControlMsg::parse(&String::from_utf8_lossy(&reg))
    else {
        c.close(1002);
        return Ok(());
    };
    let Ok(pk) = PublicKey::from_sec1(&key) else {
        c.close(1008);
        return Ok(());
    };
    let mut m = context::ctx(context::sig::BROKER_REGISTER);
    m.push(0);
    m.extend_from_slice(&nonce);
    m.extend_from_slice(&routing_id);
    if !crabitty_crypto::verify(&pk, &m, &sig) {
        c.close(1008);
        return Ok(());
    }
    if let Some((text, code)) = &script.refuse_registration {
        if let Some(t) = text {
            c.send(Opcode::Text, t.as_bytes())?;
        }
        c.close(*code);
        return Ok(());
    }
    let (tx, rx) = mpsc::channel();
    let id = {
        let mut st = sh.st.lock().unwrap();
        if let Some(d) = st.daemons.get(&routing_id)
            && d.key != pk
        {
            drop(st);
            c.send(Opcode::Text, br#"{"t":"refused","reason":"conflict"}"#)?;
            c.close(1008);
            return Ok(());
        }
        st.next_id += 1;
        let id = st.next_id;
        if let Some(old) = st.daemons.insert(
            routing_id,
            Daemon {
                key: pk.clone(),
                id,
                tx,
            },
        ) {
            let _ = old.tx.send(Msg::Close(4409));
        }
        st.obs.registrations.push((routing_id, pk));
        id
    };
    let ok = ControlMsg::Ok {
        limits: script.limits.clone(),
    };
    c.send(Opcode::Text, ok.to_json().as_bytes())?;
    if let Some((text, code)) = &script.end_after_ok {
        if let Some(t) = text {
            c.send(Opcode::Text, t.as_bytes())?;
        }
        c.close(*code);
        remove_daemon(sh, routing_id, id);
        return Ok(());
    }
    let r = serve_daemon(sh, &mut c, &rx, routing_id);
    remove_daemon(sh, routing_id, id);
    r
}

fn remove_daemon(sh: &FShared, rid: [u8; 16], id: u64) {
    let mut st = sh.st.lock().unwrap();
    if st.daemons.get(&rid).is_some_and(|d| d.id == id) {
        st.daemons.remove(&rid);
    }
}

fn serve_daemon(sh: &FShared, c: &mut Conn, rx: &Receiver<Msg>, rid: [u8; 16]) -> io::Result<()> {
    let _ = rid;
    loop {
        if sh.stop.load(Ordering::Relaxed) {
            c.close(1001);
            return Ok(());
        }
        loop {
            match rx.try_recv() {
                Ok(Msg::Text(t)) => c.send(Opcode::Text, t.as_bytes())?,
                Ok(Msg::Close(code)) => {
                    c.close(code);
                    return Ok(());
                }
                Ok(Msg::Bin(_)) | Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        let Some(f) = c.frame()? else { continue };
        match f.opcode {
            Opcode::Ping => {
                let ignore = {
                    let mut st = sh.st.lock().unwrap();
                    st.obs.pings += 1;
                    st.script.ignore_pings
                };
                if !ignore {
                    c.send(Opcode::Pong, &f.payload)?;
                }
            }
            Opcode::Pong => {}
            Opcode::Close => return Ok(()),
            Opcode::Text => match ControlMsg::parse(&String::from_utf8_lossy(&f.payload)) {
                Ok(ControlMsg::Deny { tids }) => {
                    let mut st = sh.st.lock().unwrap();
                    for t in &tids {
                        st.denied.insert(*t);
                        for tx in st.live.remove(t).unwrap_or_default() {
                            let _ = tx.send(Msg::Close(1008));
                        }
                    }
                    st.obs.denies.push(tids);
                }
                _ => {
                    c.close(1002);
                    return Ok(());
                }
            },
            _ => {
                c.close(1002);
                return Ok(());
            }
        }
    }
}

fn client(sh: &Arc<FShared>, mut c: Conn, req: &Request, rid: Option<[u8; 16]>) -> io::Result<()> {
    let now = now_ms();
    // Every failure: the same empty 401 (8.4).
    let ok = (|| {
        let rid = rid?;
        let t = Ticket::from_base64(token(&req.auth, "Ticket")?).ok()?;
        let mut st = sh.st.lock().unwrap();
        let d = st.daemons.get(&rid)?;
        let key = d.key.clone();
        let dtx = d.tx.clone();
        if t.routing_id != rid
            || !t.verify(&key)
            || t.exp_ms <= now
            || t.exp_ms > now + 24 * 3_600_000 + 60_000
            || st.denied.contains(&t.ticket_id)
            || (t.single_use() && !st.spent.insert(t.ticket_id))
        {
            return None;
        }
        Some((t, dtx, st.script.drop_rendezvous))
    })();
    let Some((t, dtx, drop_rv)) = ok else {
        c.status(401);
        return Ok(());
    };
    upgrade(&mut c, &req.key)?;
    let conn: [u8; 16] = crabitty_crypto::random().unwrap();
    let accept: [u8; 16] = crabitty_crypto::random().unwrap();
    let (to_client, rx) = mpsc::channel();
    let peer = Arc::new(Mutex::new(None));
    {
        let mut st = sh.st.lock().unwrap();
        st.pending.insert(
            conn,
            Pending {
                accept,
                to_client: to_client.clone(),
                peer: peer.clone(),
            },
        );
        st.live.entry(t.ticket_id).or_default().push(to_client);
    }
    if !drop_rv {
        let _ = dtx.send(Msg::Text(ControlMsg::Rendezvous { conn, accept }.to_json()));
    }
    splice(sh, &mut c, &rx, &peer, Some(conn))
}

fn data(sh: &Arc<FShared>, mut c: Conn, req: &Request, conn: Option<[u8; 16]>) -> io::Result<()> {
    let p = (|| {
        let conn = conn?;
        let tok = token(&req.auth, "Accept")?;
        let mut st = sh.st.lock().unwrap();
        let p = st.pending.get(&conn)?;
        if b64url(&p.accept) != tok {
            return None;
        }
        st.pending.remove(&conn)
    })();
    let Some(p) = p else {
        c.status(401);
        return Ok(());
    };
    upgrade(&mut c, &req.key)?;
    let (to_data, rx) = mpsc::channel();
    *p.peer.lock().unwrap() = Some(to_data);
    let peer = Arc::new(Mutex::new(Some(p.to_client)));
    splice(sh, &mut c, &rx, &peer, None)
}

fn b64url(b: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// Forwards binary messages between this socket and its peer's channel;
/// a client without a data socket after `WAIT` is closed 1013.
fn splice(
    sh: &FShared,
    c: &mut Conn,
    rx: &Receiver<Msg>,
    peer: &Mutex<Option<Sender<Msg>>>,
    pending: Option<[u8; 16]>,
) -> io::Result<()> {
    let start = Instant::now();
    let mut held: Vec<Vec<u8>> = Vec::new();
    loop {
        if sh.stop.load(Ordering::Relaxed) {
            c.close(1001);
            return Ok(());
        }
        let p = peer.lock().unwrap().clone();
        if p.is_none() && start.elapsed() > WAIT {
            if let Some(conn) = pending {
                sh.st.lock().unwrap().pending.remove(&conn);
            }
            c.close(1013);
            return Ok(());
        }
        if let Some(p) = &p {
            for m in held.drain(..) {
                let _ = p.send(Msg::Bin(m));
            }
        }
        loop {
            match rx.try_recv() {
                Ok(Msg::Bin(b)) => c.send(Opcode::Binary, &b)?,
                Ok(Msg::Text(_)) => {}
                Ok(Msg::Close(code)) => {
                    c.close(code);
                    return Ok(());
                }
                Err(_) => break,
            }
        }
        let f = match c.frame() {
            Ok(Some(f)) => f,
            Ok(None) => continue,
            Err(_) => {
                if let Some(p) = &p {
                    let _ = p.send(Msg::Close(1000));
                }
                return Ok(());
            }
        };
        match f.opcode {
            Opcode::Binary | Opcode::Continuation if !f.payload.is_empty() => match &p {
                Some(p) => {
                    let _ = p.send(Msg::Bin(f.payload));
                }
                None => held.push(f.payload),
            },
            Opcode::Ping => c.send(Opcode::Pong, &f.payload)?,
            Opcode::Close => {
                let code = if f.payload.len() >= 2 {
                    u16::from_be_bytes([f.payload[0], f.payload[1]])
                } else {
                    1000
                };
                if let Some(p) = &p {
                    let _ = p.send(Msg::Close(code));
                }
                return Ok(());
            }
            _ => {
                c.close(1002);
                if let Some(p) = &p {
                    let _ = p.send(Msg::Close(1000));
                }
                return Ok(());
            }
        }
    }
}

// ------------------------------------------------------- the Go broker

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

/// The Go broker binary, built offline once per test process; `None` when
/// the services checkout is absent (the caller skips with a message).
/// Panics when the checkout is present but the build fails: the gate's
/// container has the services tree and Go, so a skip there would hide a
/// failure.
pub fn go_broker_binary() -> Option<PathBuf> {
    static BUILT: OnceLock<Option<Result<PathBuf, String>>> = OnceLock::new();
    let r = BUILT.get_or_init(|| {
        let repo = services_repo()?;
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("broker-client-go");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return Some(Err(e.to_string()));
        }
        let tmp = dir.join(format!(
            "{}.{}",
            crabitty_brand::BROKER_BINARY_NAME,
            std::process::id()
        ));
        let out = Command::new("go")
            .args(["build", "-trimpath", "-o"])
            .arg(&tmp)
            .arg("./cmd/broker")
            .current_dir(&repo)
            .env("GOPROXY", "off")
            .env("GOFLAGS", "")
            .env("GOTOOLCHAIN", "local")
            .env("CGO_ENABLED", "0")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output();
        let out = match out {
            Ok(o) => o,
            Err(e) => return Some(Err(format!("no Go toolchain ({e})"))),
        };
        if !out.status.success() || !tmp.is_file() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Some(Err(format!(
                "the Go broker did not build offline: {}",
                err.lines().take(5).collect::<Vec<_>>().join(" | ")
            )));
        }
        // Renamed into place: another test process running the previous
        // binary keeps its file.
        let fin = dir.join(crabitty_brand::BROKER_BINARY_NAME);
        if let Err(e) = std::fs::rename(&tmp, &fin) {
            return Some(Err(e.to_string()));
        }
        Some(Ok(fin))
    });
    match r {
        None => None,
        Some(Ok(p)) => Some(p.clone()),
        Some(Err(e)) => panic!("the services checkout is present but {e}"),
    }
}

pub fn skip_go(test: &str) {
    let why = format!(
        "the Go broker run: the services checkout was not found (set {}_SERVICES_REPO); \
         the in-process fake ran instead",
        crabitty_brand::ENV_PREFIX
    );
    eprintln!("skipping: {test}: {why}");
    log_skip(test, &why);
}

/// Records a skip in the gate's skip log (`<ENV_PREFIX>_TEST_SKIP_LOG`,
/// `scripts/phase5/gate-skips.sh`; the same format as
/// `crabitty_sessiond::testing::skip`), so a gate run without the services
/// checkout lists this test instead of passing it silently.
fn log_skip(test: &str, why: &str) {
    if let Some(p) = std::env::var_os(format!("{}_TEST_SKIP_LOG", crabitty_brand::ENV_PREFIX)) {
        use std::io::Write as _;
        let line = format!("{test}\t{}\n", why.replace(['\n', '\t'], " "));
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

/// How to run the Go broker.
#[derive(Default)]
pub struct GoOptions {
    /// `static` with this 32-byte Ed25519 seed as the grant key, else
    /// `none`.
    pub grant_seed: Option<[u8; 32]>,
    /// Serve TLS with this CA's server certificate.
    pub tls: Option<Arc<TestCa>>,
}

/// A running Go broker on loopback, killed when dropped.
pub struct GoBroker {
    child: Child,
    pub addr: SocketAddr,
    pub dir: PathBuf,
    tls: bool,
}

static UNIQUE: AtomicU64 = AtomicU64::new(0);

/// The PKCS#8 form of an Ed25519 seed (RFC 8410).
fn ed25519_pkcs8(seed: &[u8; 32]) -> Vec<u8> {
    let mut d = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    d.extend_from_slice(seed);
    d
}

impl GoBroker {
    pub fn start(bin: &Path, o: &GoOptions) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "broker-run-{}-{}",
            std::process::id(),
            UNIQUE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let key = dir.join("grant.key");
        let ready = dir.join("ready");
        let mut args: Vec<String> = vec![
            "serve".into(),
            "--listen".into(),
            "127.0.0.1:0".into(),
            "--grant-key".into(),
            key.display().to_string(),
            "--ready-file".into(),
            ready.display().to_string(),
            "--log-ip=false".into(),
            "--upgrades-per-minute".into(),
            "0".into(),
        ];
        match &o.grant_seed {
            Some(seed) => {
                write_private(&key, pem("PRIVATE KEY", &ed25519_pkcs8(seed)).as_bytes());
                let creds = dir.join("credentials");
                write_private(&creds, b"# no credentials: grants are minted by the test\n");
                args.extend([
                    "--authorizer".into(),
                    "static".into(),
                    "--credentials".into(),
                    creds.display().to_string(),
                ]);
            }
            None => {
                let st = Command::new(bin)
                    .args(["grant-key", "new", "--out"])
                    .arg(&key)
                    .stdout(Stdio::null())
                    .status()
                    .unwrap();
                assert!(st.success(), "grant-key new");
                args.extend(["--authorizer".into(), "none".into()]);
            }
        }
        if let Some(ca) = &o.tls {
            let (c, k) = ca.write_pem(&dir);
            args.extend([
                "--tls-cert".into(),
                c.display().to_string(),
                "--tls-key".into(),
                k.display().to_string(),
            ]);
        }
        let log = std::fs::File::create(dir.join("stderr.log")).unwrap();
        let mut child = Command::new(bin)
            .args(&args)
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let end = Instant::now() + WAIT;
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
            thread::sleep(Duration::from_millis(20));
        };
        Self {
            child,
            addr,
            dir,
            tls: o.tls.is_some(),
        }
    }

    pub fn url(&self) -> BrokerUrl {
        let scheme = if self.tls { "wss" } else { "ws" };
        BrokerUrl::parse(&format!("{scheme}://127.0.0.1:{}", self.addr.port()), false).unwrap()
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("stderr.log")).unwrap_or_default()
    }
}

impl Drop for GoBroker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
