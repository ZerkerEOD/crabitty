//! Exit test 3's plugin-channel refusal through the connection reader
//! (spec 23.5 item 3, 6.12): the real daemon's own connection server on
//! its private socket, a raw protocol client (as a hostile read-only
//! client would be: the client library already drops read-only data
//! itself) and a recording plugin port in place of the headless plugin
//! host. A read-only attachment may open a channel (the plugin host
//! decides whether it is an `observe` channel, and it learns the role), but
//! the data it sends never reaches the plugin host; a read-write
//! attachment's data does.

mod support;

use std::io::{Read as _, Write as _};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, Message, PluginMsg, Role, SessionTarget, Subscription,
};
use crabitty_session_proto::{Decoder, Encoder, Limits, features};
use crabitty_session_transport::{Autostart, Transport, connect_local};
use crabitty_sessiond::actor::Ports;
use crabitty_sessiond::msg::{ChannelMsg, HookCall, HookReplyTx, PluginsPort};
use crabitty_sessiond::testing::{TestDaemon, TestOptions, attach_params};
use support::Client;

/// Records what the connection readers route to the plugin host.
#[derive(Default)]
struct Recorder(Mutex<Vec<ChannelMsg>>);

impl PluginsPort for Recorder {
    fn hook(&self, _c: HookCall, _reply: HookReplyTx) {}
    fn channel(&self, m: ChannelMsg) {
        self.0.lock().unwrap().push(m);
    }
    fn bus_events(&self, _e: &[crabitty_notify::Event]) {}
}

/// A raw client: frames out, messages in.
struct Raw {
    t: Box<dyn Transport>,
    enc: Encoder,
    dec: Decoder,
}

impl Raw {
    fn connect(td: &TestDaemon) -> Self {
        let t = connect_local(&td.endpoint(), Autostart::Never).expect("connect");
        let mut me = Self {
            t,
            enc: Encoder::new(crabitty_session_proto::DEFAULT_MAX_FRAME, false),
            dec: Decoder::new(Limits::default()),
        };
        me.send(&Message::Control(ControlMsg::ClientHello {
            magic: crabitty_brand::SESSION_PROTO_MAGIC,
            versions: [1, 1],
            app_version: "0.0.0".into(),
            client_kind: ClientKind::Gui,
            features: features::OFFERED & !features::ZSTD,
            conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: vec![crabitty_vt_core::snapshot::SAVED_STATE_VERSION],
            max_frame: crabitty_session_proto::DEFAULT_MAX_FRAME,
            resume: false,
        }));
        let hello = me.expect("ServerHello", |m| {
            matches!(m, Message::Control(ControlMsg::ServerHello { .. }))
        });
        // What was negotiated: the daemon sends kinds of those bits (the
        // list of control attachments, for one).
        if let Message::Control(ControlMsg::ServerHello { features: f, .. }) = hello {
            me.dec.set_features(f);
        }
        me
    }

    fn send(&mut self, m: &Message) {
        let mut out = Vec::new();
        self.enc.encode(m, &mut out).expect("encode");
        self.t.write_all(&out).expect("write");
    }

    fn expect(&mut self, what: &str, f: impl Fn(&Message) -> bool) -> Message {
        let end = Instant::now() + support::T;
        let mut buf = [0u8; 16 << 10];
        loop {
            while let Some(m) = self.dec.next().expect("a well-formed message") {
                if f(&m) {
                    return m;
                }
            }
            assert!(Instant::now() < end, "no {what}");
            let n = self.t.read(&mut buf).expect("read");
            assert!(n > 0, "the daemon closed the connection before {what}");
            self.dec.push(&buf[..n]).expect("frames");
        }
    }

    fn attach(&mut self, name: &str, role: Role) {
        let mut p = attach_params(80, 24);
        p.role = role;
        p.subscribe = Subscription::None;
        self.send(&Message::Control(ControlMsg::Attach {
            target: SessionTarget::Name(name.into()),
            params: p,
        }));
        self.expect("Attached", |m| {
            matches!(m, Message::Control(ControlMsg::Attached { .. }))
        });
    }

    /// A round trip on the control lane: everything sent before it was
    /// read and handled by the connection reader.
    fn sync(&mut self) {
        self.send(&Message::Control(ControlMsg::ListSessions {
            dormant: false,
        }));
        self.expect("SessionList", |m| {
            matches!(m, Message::Control(ControlMsg::SessionList { .. }))
        });
    }
}

#[test]
fn read_only_channel_data_never_reaches_the_plugin_host() {
    let rec = Arc::new(Recorder::default());
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ports: Ports {
            plugins: Some(rec.clone() as Arc<dyn PluginsPort>),
            ..Ports::default()
        },
        ..TestOptions::default()
    })
    .expect("daemon");
    let _owner = Client::attach(&td, ClientKind::Gui, "chan", true, 80, 24, |_| {});

    let opens = |role: Role| {
        rec.0
            .lock()
            .unwrap()
            .iter()
            .filter(|m| matches!(m, ChannelMsg::Open { role: r, .. } if *r == role))
            .count()
    };
    let data = || {
        rec.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|m| match m {
                ChannelMsg::Data { bytes, .. } => Some(bytes.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    // Read-only: the open is routed with its role, the data is not.
    let mut ro = Raw::connect(&td);
    ro.attach("chan", Role::ReadOnly);
    ro.send(&Message::Plugin(PluginMsg::ChannelOpen {
        chan: 1,
        plugin: "io.example.channel-test".into(),
        name: "c".into(),
    }));
    ro.sync();
    assert_eq!(
        opens(Role::ReadOnly),
        1,
        "the read-only open was not routed"
    );
    ro.send(&Message::Plugin(PluginMsg::ChannelData {
        chan: 1,
        bytes: b"from read-only".to_vec(),
    }));
    ro.sync();
    std::thread::sleep(Duration::from_millis(100));
    assert!(data().is_empty(), "read-only data reached the plugin host");

    // Read-write: the same data goes through.
    let mut rw = Raw::connect(&td);
    rw.attach("chan", Role::ReadWrite);
    rw.send(&Message::Plugin(PluginMsg::ChannelOpen {
        chan: 1,
        plugin: "io.example.channel-test".into(),
        name: "c".into(),
    }));
    rw.send(&Message::Plugin(PluginMsg::ChannelData {
        chan: 1,
        bytes: b"from read-write".to_vec(),
    }));
    rw.sync();
    let end = Instant::now() + support::T;
    while data().is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(data(), vec![b"from read-write".to_vec()]);
    assert_eq!(opens(Role::ReadWrite), 1);
}
