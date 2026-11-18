//! The hosted channel end to end inside one test (the substance of exit
//! test 1 without the grant flow, which needs SERVICES; supporter-services
//! 23.5): a real daemon (`TestDaemon` with its registry and actor), this
//! service wired to it as `run_daemon` wires it, the Go broker; a device
//! pairs through the broker with an invitation's single-use ticket, then
//! attaches and types; a revocation closes its connection and its tickets
//! are refused at the broker. Skips with a message without the services
//! checkout.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use hermitty_broker_client::{
    AddressPolicy, BrokerError, BrokerUrl, Ticket, connect_client, duplex,
};
use hermitty_crypto::{Identity, KeySigner};
use hermitty_session_proto::msg::{
    ClientKind, ControlMsg, DeviceRole, InviteVia, Platform, SessionTarget,
};
use hermitty_session_proto::{
    DEFAULT_MAX_FRAME, Decoder, Encoder, FRAME_HEADER_LEN, FrameHeader, Limits, Message, features,
};
use hermitty_session_tls::{ConnPolicy, PinnedKeys, TlsTransport};
use hermitty_session_transport::{PeerKind, ShutdownHandle, Transport as _};

use super::testkit::{FakeRoutes, GoBroker, go_broker, skip_go};
use super::{BrokerOptions, BrokerService, SystemConnector};
use crate::listen::{NetLimits, Rate};
use crate::msg::{BrokerPort, BrokerState, DevicesPort};
use crate::testing::{TestDaemon, TestOptions, attach_params};

const T: Duration = Duration::from_secs(10);

fn wait(mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + T;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// A device's attach-protocol connection through the broker.
struct Dev {
    w: Box<dyn Write + Send>,
    enc: Encoder,
    rx: Receiver<Message>,
    stop: ShutdownHandle,
    exporter: hermitty_session_tls::ExporterHandle,
    seq: u32,
}

impl Drop for Dev {
    fn drop(&mut self) {
        self.stop.shutdown();
    }
}

fn through_broker(
    url: &BrokerUrl,
    t: &Ticket,
    dev: &Arc<Identity>,
    pin: PinnedKeys,
) -> Result<Dev, String> {
    let ws = connect_client(
        url,
        t.routing_id,
        t,
        &AddressPolicy::default(),
        Instant::now() + T,
    )
    .map_err(|e| e.to_string())?;
    let cfg = hermitty_session_tls::client_config(dev.clone() as Arc<dyn KeySigner>, pin)
        .map_err(|e| format!("{e:?}"))?;
    let mut tls = TlsTransport::connect_with(
        duplex(ws).map_err(|e| e.to_string())?,
        cfg,
        PeerKind::Broker,
        Instant::now() + T,
        ConnPolicy::default(),
    )
    .map_err(|e| format!("{e:?}"))?;
    let w = tls.split_writer().map_err(|e| e.to_string())?;
    let stop = tls.shutdown_handle();
    let exporter = tls.exporter_handle();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut dec = Decoder::new(Limits::default());
        dec.set_max_frame(hermitty_session_proto::MAX_MAX_FRAME);
        loop {
            let mut head = [0u8; FRAME_HEADER_LEN];
            if tls.read_exact(&mut head).is_err() {
                return;
            }
            let Some(h) = FrameHeader::parse(&head) else {
                return;
            };
            let mut f = vec![0u8; FRAME_HEADER_LEN + h.len as usize];
            f[..FRAME_HEADER_LEN].copy_from_slice(&head);
            if tls.read_exact(&mut f[FRAME_HEADER_LEN..]).is_err() || dec.push(&f).is_err() {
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
    });
    Ok(Dev {
        w,
        enc: Encoder::new(DEFAULT_MAX_FRAME, false),
        rx,
        stop,
        exporter,
        seq: 0,
    })
}

impl Dev {
    fn send(&mut self, m: Message) {
        let mut out = Vec::new();
        self.enc.encode(&m, &mut out).expect("encodes");
        let _ = self.w.write_all(&out).and_then(|()| self.w.flush());
    }

    fn expect(&self, what: &str, f: impl Fn(&ControlMsg) -> bool) -> ControlMsg {
        let end = Instant::now() + T;
        loop {
            match self
                .rx
                .recv_timeout(end.saturating_duration_since(Instant::now()))
            {
                Ok(Message::Control(c)) if f(&c) => return c,
                Ok(_) => {}
                Err(e) => panic!("no {what}: {e:?}"),
            }
        }
    }

    fn closed_within(&self, t: Duration) -> bool {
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

    fn hello(&mut self) {
        self.send(Message::Control(ControlMsg::ClientHello {
            magic: hermitty_brand::SESSION_PROTO_MAGIC,
            versions: [1, 1],
            app_version: "test".into(),
            client_kind: ClientKind::Mobile,
            features: features::OFFERED & !features::ZSTD,
            conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: vec![hermitty_vt_core::snapshot::SAVED_STATE_VERSION],
            max_frame: DEFAULT_MAX_FRAME,
            resume: false,
        }));
        self.expect("ServerHello", |m| {
            matches!(m, ControlMsg::ServerHello { .. })
        });
    }
}

#[test]
fn a_device_pairs_attaches_and_is_revoked_through_the_go_broker() {
    let Some(bin) = go_broker() else {
        skip_go("a_device_pairs_attaches_and_is_revoked_through_the_go_broker");
        return;
    };
    let go = GoBroker::start(&bin, "127.0.0.1:0");
    let relaxed = NetLimits {
        per_addr_handshakes: Rate {
            per_minute: 600,
            burst: 200,
        },
        per_addr_unpaired: Rate {
            per_minute: 600,
            burst: 200,
        },
        ..NetLimits::default()
    };
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        net_limits: Some(relaxed),
        // Once the integration wiring is in, the daemon's own link uses it
        // and the registry takes that link (its `set_broker` comes first);
        // before, it is unused and this test's service is the registry's.
        broker_url: Some(go.url()),
        ..TestOptions::default()
    })
    .expect("test daemon");
    let devices = td.device_service().expect("registry");
    // The daemon identity, from the daemon's own loader (a second loader
    // over the same key store could create a second key while the grant
    // agent's thread creates the first).
    let daemon_key = (td.phase6().expect("wiring").key_loader())().expect("daemon key");
    // Wired as `daemon_ports` and `run_daemon` wire it (the routing id
    // store is the registry's after integration; a fake here).
    let mut o = BrokerOptions::new(
        {
            let k = Arc::clone(&daemon_key);
            Arc::new(move || {
                let k: Arc<dyn KeySigner> = k.clone();
                Ok(k)
            })
        },
        Some(devices.clone() as Arc<dyn DevicesPort>),
        Some(Arc::new(FakeRoutes::default())),
        Arc::new(|_: &str| {}),
    );
    o.limits = relaxed;
    o.connector = Arc::new(SystemConnector {
        policy: AddressPolicy::default(),
        timing: hermitty_broker_client::LinkTiming {
            backoff_min: Duration::from_millis(50),
            backoff_max: Duration::from_millis(400),
            poll: Duration::from_millis(100),
            ..hermitty_broker_client::LinkTiming::default()
        },
    });
    o.tick = Duration::from_millis(50);
    let broker = BrokerService::new(o);
    devices.set_broker(broker.clone() as Arc<dyn BrokerPort>);
    let mut c = hermitty_config::Config::default();
    c.broker.enabled = true;
    c.services.tunnel = go.url();
    broker.attach(
        Arc::new(crate::listen::ActorSink {
            handle: td.handle().clone(),
            server: Arc::new(crate::conn::StreamServer::new(64)),
        }),
        &c,
    );
    assert!(
        wait(|| matches!(broker.state(), BrokerState::Registered { .. })),
        "registered: {:?}",
        broker.state()
    );

    // An invitation offering the hosted channel carries a single-use
    // ticket of 10 minutes (8.4).
    let admin = td.connect();
    admin.send(ControlMsg::InviteCreate {
        role: DeviceRole::ReadWrite,
        ttl_s: 120,
        via: InviteVia {
            tls: false,
            broker: true,
        },
        join: false,
    });
    let uri = match admin.expect("Invitation", |m| {
        matches!(m, ControlMsg::Invitation { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Invitation { uri, .. } => uri,
        m => panic!("{m:?}"),
    };
    let uri = hermitty_pairing::PairUri::parse(&uri).expect("pairing URI");
    let (burl, inv_ticket) = uri
        .broker
        .clone()
        .expect("a broker route in the invitation");
    assert_eq!(inv_ticket.flags, hermitty_broker_client::FLAG_SINGLE_USE);
    assert!(inv_ticket.verify(&daemon_key.public()));
    let burl = BrokerUrl::parse(&burl, false).expect("broker URL");

    // Pairing through the broker (7.3 over 8.4): the unpaired path.
    let dev = Arc::new(Identity::generate().expect("key"));
    let mut d = through_broker(
        &burl,
        &inv_ticket,
        &dev,
        PinnedKeys::KeyId(uri.daemon_key_id),
    )
    .expect("through the broker");
    d.hello();
    let proof = hermitty_pairing::pair_proof(
        uri.secret.as_bytes(),
        &uri.inv_id,
        &dev.public(),
        &d.exporter.exporter("pair v1", None).expect("exporter"),
    );
    d.send(Message::Control(ControlMsg::PairRequest {
        inv_id: uri.inv_id,
        name: "phone".into(),
        platform: Platform::Android,
        install_id: [0x42; 16],
        proof,
    }));
    let paired_ticket = match d.expect("Paired", |m| {
        matches!(m, ControlMsg::Paired { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Paired { ticket, .. } => {
            Ticket::from_bytes(&ticket.expect("a device ticket in Paired")).expect("ticket")
        }
        m => panic!("{m:?}"),
    };
    assert_eq!(paired_ticket.flags, 0);
    // The invitation's ticket was single-use.
    assert!(matches!(
        connect_client(
            &burl,
            inv_ticket.routing_id,
            &inv_ticket,
            &AddressPolicy::default(),
            Instant::now() + T
        ),
        Err(BrokerError::Refused(401))
    ));

    // Attach and type, on the same connection.
    admin.send(ControlMsg::NewSession {
        name: Some("hosted".into()),
        launch: hermitty_session_proto::intent::Launch::default(),
        size: None,
        attach: None,
    });
    admin.expect("Created", |m| matches!(m, ControlMsg::Created { .. }));
    d.send(Message::Control(ControlMsg::Attach {
        target: SessionTarget::Name("hosted".into()),
        params: attach_params(80, 24),
    }));
    let pane = match d.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { panes, .. } => panes[0].pane,
        m => panic!("{m:?}"),
    };
    d.seq += 1;
    let seq = d.seq;
    d.send(Message::Input(
        hermitty_session_proto::msg::InputMsg::Input {
            pane,
            input_seq: seq,
            bytes: b"uptime\r".to_vec(),
        },
    ));
    assert!(wait(|| td.scripts().written(pane) == b"uptime\r"));

    // A second connection with the device's own ticket (`TicketRenew`).
    let mut d2 = through_broker(
        &burl,
        &paired_ticket,
        &dev,
        PinnedKeys::One(daemon_key.public()),
    )
    .expect("with the paired ticket");
    d2.hello();
    d2.send(Message::Control(ControlMsg::TicketRenew));
    let renewed = match d2.expect("TicketIssued", |m| {
        matches!(
            m,
            ControlMsg::TicketIssued { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::TicketIssued { ticket, broker_url } => {
            assert_eq!(
                BrokerUrl::parse(&broker_url, false).ok(),
                Some(burl.clone())
            );
            Ticket::from_bytes(&ticket).expect("ticket")
        }
        // Until the integration pass puts this service into the actor's
        // ports, the actor answers `Unsupported`; the renewal is then the
        // call the actor makes (`BrokerPort::ticket` for the peer's key).
        ControlMsg::Error {
            code: hermitty_session_proto::msg::ErrorCode::Unsupported,
            ..
        } => broker.ticket(&dev.key_id()).expect("a renewed ticket").0,
        m => panic!("{m:?}"),
    };

    // Revocation (4.4): both connections close, and both tickets (the
    // registry's and the renewed one only this service knew) are refused.
    admin.send(ControlMsg::DeviceRevoke {
        key_id: dev.key_id().0,
    });
    admin.expect("Done", |m| matches!(m, ControlMsg::Done));
    assert!(d.closed_within(T) && d2.closed_within(T));
    for t in [&paired_ticket, &renewed] {
        assert!(
            wait(|| matches!(
                connect_client(
                    &burl,
                    t.routing_id,
                    t,
                    &AddressPolicy::default(),
                    Instant::now() + T
                ),
                Err(BrokerError::Refused(401))
            )),
            "a revoked device's ticket still reaches the daemon"
        );
    }
    broker.stop();
    drop(go);
}
