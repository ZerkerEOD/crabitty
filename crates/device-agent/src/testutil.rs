//! Test helpers: private directories, agents over a memory key store, and
//! a fake daemon speaking the session protocol over real TLS 1.3 on
//! loopback (the daemon key is a test identity; its answers are scripted).

#![allow(dead_code)] // each test uses part of it

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hermitty_crypto::{Identity, KeySigner, MemoryKeyStore, PublicKey};
use hermitty_session_proto::msg::{ClientKind, ControlMsg, Role};
use hermitty_session_proto::{
    Decoder, Encoder, FRAME_HEADER_LEN, FrameHeader, Limits, MIN_MAX_FRAME, Message, features,
};
use hermitty_session_tls::{ConnPolicy, Duplex, ExporterHandle, TlsTransport};
use hermitty_session_transport::{PeerKind, ShutdownHandle, Transport as _};

use crate::{AgentConfig, DeviceAgent, Platform};

/// A private directory (0700), removed when dropped.
pub(crate) struct TempDir(pub PathBuf);

impl TempDir {
    pub(crate) fn new() -> Self {
        let r: [u8; 8] = hermitty_crypto::random().expect("random");
        let p = std::env::temp_dir().join(format!(
            "devagent-{}-{}",
            std::process::id(),
            r.iter().map(|b| format!("{b:02x}")).collect::<String>()
        ));
        #[cfg_attr(not(unix), allow(unused_mut))] // `mode` is Unix-only
        let mut d = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            d.mode(0o700);
        }
        d.create(&p).expect("private directory");
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn key() -> PublicKey {
    Identity::generate().expect("key").public()
}

/// An agent over `dir` with a fresh device key and memory key store.
pub(crate) struct TestAgent {
    pub agent: DeviceAgent,
    pub device: Arc<Identity>,
    pub keys: Arc<MemoryKeyStore>,
    pub dir: TempDir,
}

pub(crate) fn agent() -> TestAgent {
    agent_with_clock(None)
}

pub(crate) fn agent_with_clock(clock: Option<fn() -> u64>) -> TestAgent {
    let dir = TempDir::new();
    let device = Arc::new(Identity::generate().expect("device key"));
    let keys = Arc::new(MemoryKeyStore::default());
    let mut agent = DeviceAgent::new(
        AgentConfig {
            state_dir: dir.0.clone(),
            platform: Platform::Android,
            device_name: "test phone".into(),
            broker_policy: hermitty_broker_client::AddressPolicy {
                allow_plain_private: true,
                ..Default::default()
            },
            connect_step: Duration::from_secs(4),
        },
        device.clone() as Arc<dyn KeySigner>,
        keys.clone(),
    )
    .expect("agent");
    if let Some(c) = clock {
        agent.clock = c;
    }
    TestAgent {
        agent,
        device,
        keys,
        dir,
    }
}

/// The fake daemon's answers to one control message (in order).
pub(crate) type Script = Arc<dyn Fn(&ControlMsg) -> Vec<ControlMsg> + Send + Sync>;

/// One accepted connection, as the fake saw it.
pub(crate) struct Accepted {
    /// The server side's exporter (equal to the client's).
    pub exporter: ExporterHandle,
    /// The device key the client presented.
    pub client_key: PublicKey,
}

/// A daemon on 127.0.0.1 with a test identity: TLS 1.3 with raw public
/// keys (the product's server configuration), the hello, then the script.
pub(crate) struct FakeDaemon {
    pub addr: SocketAddr,
    pub key: Arc<Identity>,
    /// Every control message received after the hello.
    pub received: Arc<Mutex<Vec<ControlMsg>>>,
    pub accepted: Receiver<Accepted>,
    stops: Arc<Mutex<Vec<ShutdownHandle>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        for s in self.stops.lock().unwrap().drain(..) {
            s.shutdown();
        }
        // Wake the accept loop.
        let _ = std::net::TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
    }
}

impl FakeDaemon {
    /// Grants `granted & offered` in its hello; answers with `script`.
    pub(crate) fn start(key: Arc<Identity>, granted: u64, script: Script) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").expect("listener");
        let addr = l.local_addr().expect("address");
        let received = Arc::new(Mutex::new(Vec::new()));
        let stops = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, accepted) = channel();
        {
            let (key, received, stops, stop) =
                (key.clone(), received.clone(), stops.clone(), stop.clone());
            std::thread::spawn(move || {
                for s in l.incoming() {
                    if stop.load(std::sync::atomic::Ordering::Acquire) {
                        return;
                    }
                    let Ok(s) = s else { continue };
                    let (key, received, stops, script, tx) = (
                        key.clone(),
                        received.clone(),
                        stops.clone(),
                        script.clone(),
                        tx.clone(),
                    );
                    std::thread::spawn(move || {
                        serve(s, key, granted, script, received, stops, tx);
                    });
                }
            });
        }
        Self {
            addr,
            key,
            received,
            accepted,
            stops,
            stop,
        }
    }

    /// The endpoint text.
    pub(crate) fn endpoint(&self) -> String {
        self.addr.to_string()
    }
}

fn serve(
    s: std::net::TcpStream,
    key: Arc<Identity>,
    granted: u64,
    script: Script,
    received: Arc<Mutex<Vec<ControlMsg>>>,
    stops: Arc<Mutex<Vec<ShutdownHandle>>>,
    tx: Sender<Accepted>,
) {
    let Ok(cfg) = hermitty_session_tls::server_config(key.clone() as Arc<dyn KeySigner>) else {
        return;
    };
    let Ok(io) = Duplex::tcp(s) else { return };
    let Ok(a) = TlsTransport::accept_with(
        io,
        cfg,
        PeerKind::Tls,
        Instant::now() + Duration::from_secs(10),
        ConnPolicy::default(),
    ) else {
        return;
    };
    let mut t = a.transport;
    stops.lock().unwrap().push(t.shutdown_handle());
    let _ = tx.send(Accepted {
        exporter: t.exporter_handle(),
        client_key: a.client_key,
    });
    let Ok(mut w) = t.split_writer() else { return };
    let mut dec = Decoder::new(Limits::default());
    dec.set_max_frame(MIN_MAX_FRAME);
    let mut enc = Encoder::new(MIN_MAX_FRAME, false);
    let mut send = |m: ControlMsg| {
        let mut out = Vec::new();
        if enc.encode(&Message::Control(m), &mut out).is_ok() {
            let _ = w.write_all(&out).and_then(|()| w.flush());
        }
    };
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
            let Message::Control(c) = m else { continue };
            if let ControlMsg::ClientHello { features: f, .. } = &c {
                let f = f & granted;
                send(ControlMsg::ServerHello {
                    version: hermitty_session_proto::PROTO_VERSION.0,
                    app_version: "fake".into(),
                    daemon_epoch: Default::default(),
                    host_label: "fake host".into(),
                    daemon_key_id: Some(key.key_id().0),
                    conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
                    saved_state_version: hermitty_vt_core::snapshot::SAVED_STATE_VERSION,
                    features: f,
                    max_frame: MIN_MAX_FRAME,
                    admin: false,
                    role_ceiling: Role::ReadWrite,
                    limits: Default::default(),
                });
                dec.set_features(f);
                continue;
            }
            received.lock().unwrap().push(c.clone());
            for r in script(&c) {
                send(r);
            }
        }
    }
}

/// The features a phone offers (as `HelloOptions::new` does).
pub(crate) fn offered() -> u64 {
    features::OFFERED
}

/// `HelloOptions` of a phone's connection.
pub(crate) fn hello() -> hermitty_session_client::HelloOptions {
    hermitty_session_client::HelloOptions::new(ClientKind::Mobile, "test")
}
