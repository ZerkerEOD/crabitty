//! The agents channel's real path against `sessiond`'s `TestDaemon`
//! (host-only; mobile spec 9, 18.1, 18.3): the phone pairs over the
//! daemon's loopback TLS listener as a read-write device, then
//! `MobileCore::agents` dials through the device agent and opens the
//! agents channel on a connection without an attachment. A scripted
//! plugin host stands in for the agents plugin: it greets the channel
//! with a `hello` that claims `can_decide` (as a plugin that ignored the
//! admin flag would), so only the phone's own check keeps a device that
//! is not an admin from deciding.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::plugins::{
    BridgeError, BridgeFactory, BridgeStart, ChannelOpen, Contributions, CoreEvent, Invocation,
    PluginBridge, PluginRequest, PluginsConfig, RemoteRequest, UiEvent,
};
use crabitty_session_proto::msg::{ControlMsg, DeviceRole, InviteVia};
use crabitty_sessiond::testing::{TestDaemon, TestOptions, private_root};

use super::{AGENTS_CHANNEL, AGENTS_PLUGIN};
use crate::api::{CoreError, MobileCore};
use crate::testing::{
    AgentsEvent, MemoryKeyStore, RecordingAgentsEvents, RecordingCoreEvents, SoftwareSigner,
    TestTrust, config,
};

const T: Duration = Duration::from_secs(30);

const HELLO_CLAIMING_ADMIN: &str =
    r#"{"type":"hello","schema":1,"read_only":false,"demo":false,"can_decide":true}"#;

#[derive(Default)]
struct Seen {
    opens: Vec<ChannelOpen>,
    data: Vec<(u64, Vec<u8>)>,
}

/// The scripted plugin host: accepts the agents channel and greets it.
#[derive(Clone, Default)]
struct Plugin {
    seen: Arc<Mutex<Seen>>,
    remote: Arc<Mutex<Vec<RemoteRequest>>>,
    waker: Arc<Mutex<Option<Arc<dyn crabitty_core::Waker>>>>,
}

impl Plugin {
    fn wake(&self) {
        if let Some(w) = self.waker.lock().unwrap().as_ref() {
            w.wake();
        }
    }
}

impl PluginBridge for Plugin {
    fn start(&mut self, start: BridgeStart) -> Result<(), BridgeError> {
        *self.waker.lock().unwrap() = Some(start.waker);
        Ok(())
    }
    fn contributions(&self) -> Arc<Contributions> {
        Arc::default()
    }
    fn run_action(
        &mut self,
        a: &crabitty_config::ActionRef,
        _: Invocation,
    ) -> Result<(), crabitty_core::action::ActionError> {
        Err(crabitty_core::action::ActionError::Unknown(a.id().into()))
    }
    fn ui_event(&mut self, _: &str, _: UiEvent) {}
    fn core_event(&mut self, _: CoreEvent) {}
    fn set_enabled(&mut self, _: &str, _: bool) {}
    fn take_requests(&mut self) -> Vec<PluginRequest> {
        Vec::new()
    }
    fn shutdown(&mut self) {}
    fn channel_open(&mut self, open: ChannelOpen) -> Result<(), String> {
        if open.plugin != AGENTS_PLUGIN || open.name != AGENTS_CHANNEL {
            return Err("no such channel".into());
        }
        let chan = open.chan;
        self.seen.lock().unwrap().opens.push(open);
        {
            let mut r = self.remote.lock().unwrap();
            r.push(RemoteRequest::ChannelOpened { chan });
            r.push(RemoteRequest::ChannelData {
                chan,
                bytes: HELLO_CLAIMING_ADMIN.as_bytes().to_vec(),
            });
        }
        self.wake();
        Ok(())
    }
    fn channel_data(&mut self, chan: u64, bytes: Vec<u8>) {
        self.seen.lock().unwrap().data.push((chan, bytes));
    }
    fn channel_close(&mut self, _: u64) {}
    fn take_remote_requests(&mut self) -> Vec<RemoteRequest> {
        std::mem::take(&mut *self.remote.lock().unwrap())
    }
}

impl BridgeFactory for Plugin {
    fn create(&self, _: &PluginsConfig) -> Box<dyn PluginBridge> {
        Box::new(self.clone())
    }
}

fn until(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + T;
    while !f() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_agents_channel_opens_without_an_attachment_and_a_non_admin_cannot_decide() {
    let plugin = Plugin::default();
    let td = match TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        tls_listen: Some("127.0.0.1:0".parse().expect("address")),
        plugin_factory: Some(Arc::new(plugin.clone())),
        ..TestOptions::default()
    }) {
        Ok(td) => td,
        Err(e) => {
            crabitty_sessiond::testing::skip("agents daemon test", &format!("{e:?}"));
            return;
        }
    };
    // A read-write invitation over TLS from the daemon's own admin client.
    let admin = td.connect();
    admin.send(ControlMsg::InviteCreate {
        role: DeviceRole::ReadWrite,
        ttl_s: 120,
        via: InviteVia {
            tls: true,
            broker: false,
        },
        join: false,
    });
    let uri = match admin.expect("Invitation", |m| {
        matches!(m, ControlMsg::Invitation { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Invitation { uri, .. } => uri,
        m => panic!("{m:?}"),
    };
    let dir = private_root().expect("phone directory");
    let core = MobileCore::new(
        config(&dir),
        Arc::new(SoftwareSigner::default()),
        Arc::new(MemoryKeyStore::default()),
        Arc::new(TestTrust::new(&[])),
        Arc::new(RecordingCoreEvents::default()),
    )
    .expect("core");
    let host = crate::hosts::pair(core.ctx(), uri)
        .wait(T)
        .expect("paired")
        .id;
    let events = Arc::new(RecordingAgentsEvents::default());
    let ch = crate::agents::agents(core.ctx(), host, events.clone())
        .wait(T)
        .expect("the agents channel opened without an attachment");
    // The daemon told the plugin this device is not an admin (18.3).
    until("the channel open", || {
        !plugin.seen.lock().unwrap().opens.is_empty()
    });
    {
        let s = plugin.seen.lock().unwrap();
        assert!(!s.opens[0].admin, "a read-write device is not an admin");
        assert!(!s.opens[0].read_only);
    }
    // The plugin's hello reached the phone (plugin → phone).
    assert!(
        events
            .0
            .wait_for(T, |e| matches!(e, AgentsEvent::Sessions(_)))
            .is_some(),
        "the hello arrived"
    );
    // Phone → plugin.
    ch.subscribe("claude:0b8c".into());
    until("a message reached the plugin", || {
        !plugin.seen.lock().unwrap().data.is_empty()
    });
    // The hello claimed `can_decide`; the phone still refuses: it was
    // paired read-write, not as an admin, and nothing is sent.
    assert!(!ch.can_decide());
    assert!(matches!(
        ch.decide("1".into(), true),
        Err(CoreError::Refused { .. })
    ));
    std::thread::sleep(Duration::from_millis(200));
    let sent: Vec<String> = plugin
        .seen
        .lock()
        .unwrap()
        .data
        .iter()
        .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
        .collect();
    assert!(
        !sent.iter().any(|m| m.contains("decide")),
        "no answer reached the plugin: {sent:?}"
    );
    ch.close_channel();
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
