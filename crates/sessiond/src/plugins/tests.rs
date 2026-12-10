//! The daemon side of plugins: lazy start, hook ingress (fail open, pane
//! verification, limits), channel routing with roles, prompts routed to
//! read-write clients and denied with none, plugin events onto the bus.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex};

use crabitty_core::ConfirmRequest;
use crabitty_core::plugins::{
    BridgeError, BridgeFactory, BridgeStart, BusEvent, ChannelEnd, ChannelOpen, Contributions,
    CoreEvent, HookReplier, HookRequest, Invocation, PaneAccess, PaneAccessError, PaneSnapshot,
    PluginBridge, PluginRequest, PluginsConfig, RemoteRequest, UiEvent,
};
use crabitty_session_proto::ids::{ClientId, PaneId};
use crabitty_session_proto::msg::{
    ConfirmChoice, ControlMsg, Message, PluginMsg as ProtoPluginMsg, Role,
};

use super::*;
use crate::msg::{ChannelMsg, ConnId, HookCall, HookReplyTx, PluginsPort};

#[derive(Default)]
struct Seen {
    starts: usize,
    hooks: Vec<HookRequest>,
    opens: Vec<ChannelOpen>,
    data: Vec<(u64, Vec<u8>)>,
    closes: Vec<u64>,
    ui: Vec<(String, UiEvent)>,
    sessions: Vec<u64>,
    bus: Vec<BusEvent>,
}

#[derive(Clone, Default)]
struct Fake {
    seen: Arc<Mutex<Seen>>,
    requests: Arc<Mutex<Vec<PluginRequest>>>,
    remote: Arc<Mutex<Vec<RemoteRequest>>>,
    refuse: bool,
    answer: Option<Vec<u8>>,
    /// `start` fails.
    fail_start: bool,
}

impl PluginBridge for Fake {
    fn start(&mut self, _start: BridgeStart) -> Result<(), BridgeError> {
        self.seen.lock().unwrap().starts += 1;
        if self.fail_start {
            return Err(BridgeError::Other("no plugin host here".into()));
        }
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
    fn ui_event(&mut self, plugin: &str, event: UiEvent) {
        self.seen.lock().unwrap().ui.push((plugin.into(), event));
    }
    fn core_event(&mut self, _: CoreEvent) {}
    fn set_enabled(&mut self, _: &str, _: bool) {}
    fn take_requests(&mut self) -> Vec<PluginRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
    fn shutdown(&mut self) {}
    fn hook(&mut self, call: HookRequest, reply: HookReplier) {
        self.seen.lock().unwrap().hooks.push(call);
        reply.send(self.answer.clone());
    }
    fn channel_open(&mut self, open: ChannelOpen) -> Result<(), String> {
        self.seen.lock().unwrap().opens.push(open);
        if self.refuse {
            Err("no such channel".into())
        } else {
            Ok(())
        }
    }
    fn channel_data(&mut self, chan: u64, bytes: Vec<u8>) {
        self.seen.lock().unwrap().data.push((chan, bytes));
    }
    fn channel_close(&mut self, chan: u64) {
        self.seen.lock().unwrap().closes.push(chan);
    }
    fn bus_events(&mut self, events: &[BusEvent]) {
        self.seen.lock().unwrap().bus.extend_from_slice(events);
    }
    fn session_activity(&mut self, session: u64) {
        self.seen.lock().unwrap().sessions.push(session);
    }
    fn take_remote_requests(&mut self) -> Vec<RemoteRequest> {
        std::mem::take(&mut *self.remote.lock().unwrap())
    }
}

impl BridgeFactory for Fake {
    fn create(&self, _: &PluginsConfig) -> Box<dyn PluginBridge> {
        Box::new(self.clone())
    }
}

/// Pane 3's shell is pid 100.
struct Panes;

impl PaneAccess for Panes {
    fn panes(&self) -> Vec<PaneSnapshot> {
        Vec::new()
    }
    fn read_rows(
        &self,
        _: crabitty_core::layout::PaneId,
        _: u32,
        _: u32,
        _: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        Err(PaneAccessError::Gone)
    }
    fn pane_pid(&self, pane: crabitty_core::layout::PaneId) -> Option<u32> {
        (pane.0 == 3).then_some(100)
    }
}

/// 300 → 200 → 100 (pane 3's shell) → 1; 400 → 1.
struct Tree;

impl verify::ProcTree for Tree {
    fn parent(&self, pid: u32) -> Option<u32> {
        match pid {
            300 => Some(200),
            200 => Some(100),
            100 | 400 => Some(1),
            _ => None,
        }
    }
}

struct Wake;
impl crabitty_core::Waker for Wake {
    fn wake(&self) {}
}

fn plugins(fake: &Fake) -> DaemonPlugins {
    DaemonPlugins::with_tree(
        DaemonPluginsOptions {
            factory: Arc::new(fake.clone()),
            config: PluginsConfig::default(),
            panes: Arc::new(Panes),
            commands: Arc::new(crabitty_core::events::CommandLog::new()),
            waker: Arc::new(Wake),
            host: crabitty_notify::HostRef {
                id: "00112233445566aa".into(),
                label: "box".into(),
                tags: Vec::new(),
            },
        },
        Box::new(Tree),
    )
}

#[derive(Default)]
struct Clients {
    target: Option<ConnId>,
    sent: Mutex<Vec<(ConnId, Message)>>,
    raised: Mutex<Vec<crabitty_notify::Event>>,
    notified: Mutex<Vec<String>>,
    writes: Mutex<Vec<PluginSend>>,
}

impl DaemonClients for Clients {
    fn prompt_target(&self) -> Option<ConnId> {
        self.target
    }
    fn send(&self, conn: ConnId, m: Message) {
        self.sent.lock().unwrap().push((conn, m));
    }
    fn notify(&self, plugin: &str, title: &str, _: &str, _: u8) {
        self.notified
            .lock()
            .unwrap()
            .push(format!("{plugin}: {title}"));
    }
    fn open_pane(
        &self,
        _: Option<u64>,
        _: Option<String>,
        _: Option<Vec<String>>,
        _: Option<String>,
    ) -> Result<u64, String> {
        Err("no".into())
    }
    fn send_text(&self, w: PluginSend) {
        self.writes.lock().unwrap().push(w);
    }
    fn raise(&self, e: crabitty_notify::Event) {
        self.raised.lock().unwrap().push(e);
    }
    fn log(&self, _: &str) {}
}

fn call(
    args: &[&str],
    pane: Option<u64>,
    pid: Option<u32>,
) -> (HookCall, Receiver<Option<Vec<u8>>>) {
    let (tx, rx) = sync_channel(1);
    let _ = HookReplyTx(tx.clone());
    (
        HookCall {
            conn: ConnId(9),
            plugin: "dev.example.agents".into(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            payload: b"{}".to_vec(),
            pane: pane.map(PaneId),
            verified: true,
            pid,
        },
        {
            drop(tx);
            rx
        },
    )
}

fn hook(p: &DaemonPlugins, c: HookCall) -> Option<Option<Vec<u8>>> {
    let (tx, rx) = sync_channel(1);
    p.hook(c, HookReplyTx(tx));
    rx.try_recv().ok()
}

#[test]
fn the_host_starts_lazily() {
    let fake = Fake::default();
    let p = plugins(&fake);
    assert!(!p.is_started());
    p.conn_closed(ConnId(1));
    p.command_started(crabitty_core::plugins::CommandStart {
        window: crabitty_core::layout::WindowId(1),
        tab: crabitty_core::layout::TabId(1),
        pane: crabitty_core::layout::PaneId(1),
        command_line: None,
        cwd: None,
        started_at: std::time::SystemTime::UNIX_EPOCH,
        facts: Default::default(),
    });
    p.serve(&Clients::default());
    assert!(!p.is_started(), "nothing that needs a plugin happened");
    assert_eq!(fake.seen.lock().unwrap().starts, 0);
    let (c, _) = call(&["claude"], None, None);
    hook(&p, c);
    assert!(p.is_started());
    assert_eq!(fake.seen.lock().unwrap().starts, 1);
    let (c, _) = call(&["claude"], None, None);
    hook(&p, c);
    assert_eq!(fake.seen.lock().unwrap().starts, 1, "started once");
}

#[test]
fn hooks_split_the_name_verify_the_pane_and_fail_open() {
    let fake = Fake {
        answer: Some(b"{\"decision\":1}".to_vec()),
        ..Fake::default()
    };
    let p = plugins(&fake);
    // Below pane 3's shell: verified.
    let (c, _) = call(&["claude", "PreToolUse", "x"], Some(3), Some(300));
    assert_eq!(hook(&p, c), Some(Some(b"{\"decision\":1}".to_vec())));
    // The reader's flag is not trusted: not below the shell, another pane,
    // no pid, no pane.
    for (pane, pid) in [
        (Some(3), Some(400)),
        (Some(4), Some(300)),
        (Some(3), None),
        (None, Some(300)),
    ] {
        let (c, _) = call(&["claude"], pane, pid);
        hook(&p, c);
    }
    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen.hooks[0].hook, "claude");
    assert_eq!(
        seen.hooks[0].args,
        vec!["PreToolUse".to_owned(), "x".to_owned()]
    );
    assert!(seen.hooks[0].verified);
    assert_eq!(seen.hooks[0].pane, Some(crabitty_core::layout::PaneId(3)));
    assert!(seen.hooks[1..].iter().all(|h| !h.verified));
}

#[test]
fn hook_limits_drop_the_reply() {
    let fake = Fake {
        answer: Some(vec![1]),
        ..Fake::default()
    };
    let p = plugins(&fake);
    let refused = [
        call(&[], None, None).0,
        {
            let (mut c, _) = call(&["claude"], None, None);
            c.payload = vec![0; (1 << 20) + 1];
            c
        },
        {
            let (mut c, _) = call(&["claude"], None, None);
            c.args = vec!["a".into(); 17];
            c
        },
        {
            let (mut c, _) = call(&["claude"], None, None);
            c.args.push("x".repeat(4097));
            c
        },
        {
            let (mut c, _) = call(&["claude"], None, None);
            c.plugin = String::new();
            c
        },
    ];
    for c in refused {
        assert_eq!(hook(&p, c), None, "no answer: no decision");
    }
    assert!(fake.seen.lock().unwrap().hooks.is_empty());
    // A reply over 1 MiB becomes no decision.
    let big = Fake {
        answer: Some(vec![0; (1 << 20) + 1]),
        ..Fake::default()
    };
    let p = plugins(&big);
    let (c, _) = call(&["claude"], None, None);
    assert_eq!(hook(&p, c), Some(None));
}

#[test]
fn hooks_are_rate_limited_per_daemon() {
    let fake = Fake {
        answer: Some(vec![1]),
        ..Fake::default()
    };
    let p = plugins(&fake);
    let mut answered = 0;
    for _ in 0..150 {
        let (c, _) = call(&["claude"], None, None);
        if hook(&p, c).is_some() {
            answered += 1;
        }
    }
    assert!((100..=102).contains(&answered), "{answered}");
}

/// Mobile spec 18.3: every channel open carries its connection's
/// `PeerInfo.admin` to the host. The local desktop window's connection is
/// an admin peer (as every local and SSH peer), so its channels stay admin;
/// a device paired read-write is not; without the lookup nobody is.
#[test]
fn channel_opens_carry_the_peers_admin_flag() {
    let fake = Fake::default();
    let p = plugins(&fake);
    p.channel(open(1, 1, Role::ReadWrite));
    // Connection 1: the local window (admin); 2: a phone paired read-write.
    p.set_peer_admin(Arc::new(|conn: ConnId| conn == ConnId(1)));
    p.channel(open(1, 2, Role::ReadWrite));
    p.channel(open(2, 1, Role::ReadWrite));
    p.channel(open(1, 3, Role::ReadOnly));
    let s = fake.seen.lock().unwrap();
    let flags: Vec<(u64, bool, bool)> = s
        .opens
        .iter()
        .map(|o| (o.client, o.read_only, o.admin))
        .collect();
    assert_eq!(
        flags,
        vec![
            // Before the lookup is set: fail closed.
            (1, false, false),
            (1, false, true),
            (2, false, false),
            // Admin and read-only are separate facts; the plugin decides
            // what needs both.
            (1, true, true),
        ]
    );
}

/// A served channel's `peers`: every open carries its connection's
/// transport kind to the host; devices over TLS or the broker are one
/// kind, and an unknown connection counts as the least trusted (fail
/// closed).
#[test]
fn the_daemon_passes_the_peer_kind() {
    use crabitty_core::plugins::ChannelPeer;
    use crabitty_session_transport::PeerKind;
    let fake = Fake::default();
    let p = plugins(&fake);
    p.channel(open(1, 1, Role::ReadWrite));
    p.set_peer_kind(Arc::new(|conn: ConnId| match conn.0 {
        1 => Some(PeerKind::Local),
        2 => Some(PeerKind::Ssh),
        3 => Some(PeerKind::Tls),
        4 => Some(PeerKind::Broker),
        5 => Some(PeerKind::Shared),
        _ => None,
    }));
    for conn in 1..=6 {
        p.channel(open(conn, 2, Role::ReadWrite));
    }
    let s = fake.seen.lock().unwrap();
    let kinds: Vec<ChannelPeer> = s.opens.iter().map(|o| o.peer).collect();
    assert_eq!(
        kinds,
        vec![
            ChannelPeer::Shared,
            ChannelPeer::Local,
            ChannelPeer::Ssh,
            ChannelPeer::Device,
            ChannelPeer::Device,
            ChannelPeer::Shared,
            ChannelPeer::Shared,
        ]
    );
}

fn open(conn: u64, chan: u32, role: Role) -> ChannelMsg {
    ChannelMsg::Open {
        conn: ConnId(conn),
        client: ClientId(conn),
        role,
        chan,
        plugin: "dev.example.agents".into(),
        name: "agents".into(),
    }
}

#[test]
fn channels_route_by_connection_with_roles() {
    let fake = Fake::default();
    let p = plugins(&fake);
    let clients = Clients::default();
    // Two clients both use their channel id 1.
    p.channel(open(1, 1, Role::ReadWrite));
    p.channel(open(2, 1, Role::ReadOnly));
    let (id1, id2) = {
        let s = fake.seen.lock().unwrap();
        assert_eq!(s.opens.len(), 2);
        assert!(!s.opens[0].read_only);
        assert!(s.opens[1].read_only);
        assert_ne!(s.opens[0].chan, s.opens[1].chan);
        (s.opens[0].chan, s.opens[1].chan)
    };
    p.channel(ChannelMsg::Data {
        conn: ConnId(1),
        chan: 1,
        bytes: b"rw".to_vec(),
    });
    // Read-only: dropped and counted.
    p.channel(ChannelMsg::Data {
        conn: ConnId(2),
        chan: 1,
        bytes: b"ro".to_vec(),
    });
    // A connection cannot write to a channel id it never opened.
    p.channel(ChannelMsg::Data {
        conn: ConnId(3),
        chan: 1,
        bytes: b"x".to_vec(),
    });
    assert_eq!(fake.seen.lock().unwrap().data, vec![(id1, b"rw".to_vec())]);
    assert_eq!(p.dropped_channel_messages(), 1);
    // The plugin's messages reach the right connection with its own id.
    fake.remote.lock().unwrap().extend([
        RemoteRequest::ChannelOpened { chan: id2 },
        RemoteRequest::ChannelData {
            chan: id2,
            bytes: b"view".to_vec(),
        },
        RemoteRequest::ChannelClosed {
            chan: id1,
            reason: ChannelEnd::PluginGone,
        },
    ]);
    p.serve(&clients);
    let sent = clients.sent.lock().unwrap();
    assert_eq!(
        *sent,
        vec![
            (
                ConnId(2),
                Message::Plugin(ProtoPluginMsg::ChannelOpened { chan: 1 })
            ),
            (
                ConnId(2),
                Message::Plugin(ProtoPluginMsg::ChannelData {
                    chan: 1,
                    bytes: b"view".to_vec()
                })
            ),
            (
                ConnId(1),
                Message::Plugin(ProtoPluginMsg::ChannelClose {
                    chan: 1,
                    reason: crabitty_session_proto::msg::ChannelCloseReason::PluginGone
                })
            ),
        ]
    );
    drop(sent);
    // The connection going away closes its channels in the host.
    p.conn_closed(ConnId(2));
    assert_eq!(fake.seen.lock().unwrap().closes, vec![id2]);
}

// Broken, this would show a channel whose plugin is switched off answered
// with the sentence of a rule's refusal ("the plugin refused the
// channel"), so a window reading that computer says "not allowed" where
// the audit log is only switched off; or the two sentences swapped.
#[test]
fn a_plugin_that_is_not_running_has_its_own_sentence() {
    for (reason, want) in [
        (ChannelEnd::NotRunning, "the plugin is not running"),
        (ChannelEnd::Refused, "the plugin refused the channel"),
    ] {
        let fake = Fake::default();
        let p = plugins(&fake);
        let clients = Clients::default();
        p.channel(open(1, 5, Role::ReadWrite));
        let id = fake.seen.lock().unwrap().opens[0].chan;
        fake.remote
            .lock()
            .unwrap()
            .push(RemoteRequest::ChannelClosed { chan: id, reason });
        p.serve(&clients);
        let sent = clients.sent.lock().unwrap();
        assert!(
            matches!(
                sent.as_slice(),
                [(
                    ConnId(1),
                    Message::Plugin(ProtoPluginMsg::ChannelRefused { chan: 5, message })
                )] if message == want
            ),
            "{reason:?}: {sent:?}"
        );
    }
}

#[test]
fn channel_refusals_and_the_per_client_limit() {
    let fake = Fake {
        refuse: true,
        ..Fake::default()
    };
    let p = plugins(&fake);
    let clients = Clients::default();
    p.channel(open(1, 5, Role::ReadWrite));
    p.serve(&clients);
    assert!(matches!(
        clients.sent.lock().unwrap().as_slice(),
        [(
            ConnId(1),
            Message::Plugin(ProtoPluginMsg::ChannelRefused { chan: 5, .. })
        )]
    ));
    let ok = Fake::default();
    let p = plugins(&ok);
    for chan in 0..16 {
        p.channel(open(1, chan, Role::ReadWrite));
    }
    p.channel(open(1, 16, Role::ReadWrite));
    p.channel(open(1, 3, Role::ReadWrite));
    let clients = Clients::default();
    p.serve(&clients);
    assert_eq!(ok.seen.lock().unwrap().opens.len(), 16);
    assert_eq!(clients.sent.lock().unwrap().len(), 2, "limit and id in use");
}

fn confirm(prompt: u64) -> PluginRequest {
    PluginRequest::Confirm {
        plugin: "dev.example.agents".into(),
        prompt,
        window: None,
        request: ConfirmRequest {
            title: "Allow?".into(),
            detail: "d".into(),
            accept: "Allow".into(),
            destructive: false,
        },
    }
}

#[test]
fn prompts_go_to_a_read_write_client_or_are_denied() {
    // The daemon's `prompt_target` picks only admin peers (13.3; tested in
    // `actor::tests` and over TLS in `exit6_vpn_attach`); here the host
    // also refuses an approval from a non-admin or read-only answer.
    let fake = Fake::default();
    let p = plugins(&fake);
    let (c, _) = call(&["claude"], None, None);
    hook(&p, c);
    // No read-write client: denied at once and counted.
    fake.requests.lock().unwrap().push(confirm(1));
    p.serve(&Clients::default());
    assert_eq!(p.denied_prompts(), 1);
    assert_eq!(
        fake.seen.lock().unwrap().ui,
        vec![(
            "dev.example.agents".to_owned(),
            UiEvent::Confirmed(1, false)
        )]
    );
    // With one: asked; only that client's read-write answer counts.
    let clients = Clients {
        target: Some(ConnId(4)),
        ..Clients::default()
    };
    fake.requests
        .lock()
        .unwrap()
        .extend([confirm(2), confirm(3), confirm(6), confirm(5)]);
    p.serve(&clients);
    assert!(matches!(
        clients.sent.lock().unwrap().first(),
        Some((ConnId(4), Message::Control(ControlMsg::ConfirmRequest(c)))) if c.id == 2 && !c.always
    ));
    p.confirm_answer(ConnId(7), Role::ReadWrite, true, 2, ConfirmChoice::Accept);
    assert_eq!(
        fake.seen.lock().unwrap().ui.len(),
        1,
        "another client's answer is ignored"
    );
    p.confirm_answer(ConnId(4), Role::ReadWrite, true, 2, ConfirmChoice::Accept);
    // A read-write answer from a peer that is not an admin is a refusal.
    p.confirm_answer(ConnId(4), Role::ReadWrite, false, 3, ConfirmChoice::Accept);
    p.confirm_answer(ConnId(4), Role::ReadOnly, true, 6, ConfirmChoice::Accept);
    p.conn_closed(ConnId(4));
    let ui = fake.seen.lock().unwrap().ui.clone();
    assert_eq!(
        ui[1..],
        [
            ("dev.example.agents".to_owned(), UiEvent::Confirmed(2, true)),
            (
                "dev.example.agents".to_owned(),
                UiEvent::Confirmed(3, false)
            ),
            (
                "dev.example.agents".to_owned(),
                UiEvent::Confirmed(6, false)
            ),
            (
                "dev.example.agents".to_owned(),
                UiEvent::Confirmed(5, false)
            ),
        ]
    );
}

#[test]
fn ui_requests_are_cancelled_and_notices_become_deliveries() {
    let fake = Fake::default();
    let p = plugins(&fake);
    let (c, _) = call(&["claude"], None, None);
    hook(&p, c);
    fake.requests.lock().unwrap().extend([
        PluginRequest::TextPrompt {
            plugin: "dev.example.agents".into(),
            prompt: 8,
            window: None,
            label: "l".into(),
            initial: String::new(),
            secret: true,
        },
        PluginRequest::Notify {
            plugin: "dev.example.agents".into(),
            title: "Done".into(),
            body: "b".into(),
            urgency: 1,
        },
    ]);
    let clients = Clients::default();
    p.serve(&clients);
    assert_eq!(
        fake.seen.lock().unwrap().ui,
        vec![("dev.example.agents".to_owned(), UiEvent::Cancelled(8))]
    );
    assert_eq!(
        *clients.notified.lock().unwrap(),
        vec!["dev.example.agents: Done"]
    );
}

#[test]
fn emitted_events_are_plugin_events_with_untrusted_data() {
    let fake = Fake::default();
    let p = plugins(&fake);
    let (c, _) = call(&["claude"], None, None);
    hook(&p, c);
    fake.remote.lock().unwrap().extend([
        RemoteRequest::Emit {
            plugin: "dev.example.agents".into(),
            id: "01J00000000000000000000000".into(),
            event_type: "plugin:dev.example.agents/waiting".into(),
            data_json: "{\"agent\":\"claude\"}".into(),
            time_ms: 5,
        },
        // Another plugin's namespace: dropped.
        RemoteRequest::Emit {
            plugin: "dev.example.agents".into(),
            id: "01J00000000000000000000001".into(),
            event_type: "plugin:dev.example.other/waiting".into(),
            data_json: "{}".into(),
            time_ms: 5,
        },
    ]);
    let clients = Clients::default();
    p.serve(&clients);
    let raised = clients.raised.lock().unwrap();
    assert_eq!(raised.len(), 1);
    let e = &raised[0];
    assert_eq!(e.kind.as_type(), "plugin:dev.example.agents/waiting");
    assert_eq!(e.origin.to_string(), "plugin:dev.example.agents");
    assert_eq!(e.id, "01J00000000000000000000000");
    assert!(
        e.untrusted.iter().any(|u| u.starts_with("data")),
        "{:?}",
        e.untrusted
    );
    assert!(plugin_event(&e.host, "a", "x", "plugin:a/x", "[1]", 0).is_none());
}

#[test]
fn bus_events_start_the_host_and_session_creation_activates() {
    let fake = Fake::default();
    let p = plugins(&fake);
    let mut e = crabitty_notify::Event::new(
        crabitty_notify::EventKind::SessionCreated,
        crabitty_notify::Origin::Daemon,
        crabitty_notify::HostRef::default(),
        1,
    );
    e.session = Some(crabitty_notify::SessionRef {
        id: 42,
        name: "main".into(),
    });
    p.bus_events(&[e]);
    let s = fake.seen.lock().unwrap();
    assert_eq!(s.sessions, vec![42]);
    assert_eq!(s.bus.len(), 1);
    assert_eq!(s.bus[0].event_type, "session.created");
    assert_eq!(s.bus[0].origin, "daemon");
    let _: HashMap<(), ()> = HashMap::new();
}

#[test]
fn quiet_events_never_start_the_host_and_reach_one_that_runs() {
    let fake = Fake::default();
    let p = plugins(&fake);
    let quiet = |kind| {
        crabitty_notify::Event::new(
            kind,
            crabitty_notify::Origin::Daemon,
            crabitty_notify::HostRef::default(),
            1,
        )
    };
    let all: Vec<_> = crabitty_notify::EventKind::QUIET
        .into_iter()
        .map(quiet)
        .collect();
    p.bus_events(&all);
    p.bus_events(&all[..1]);
    assert!(!p.is_started(), "a prompt is no reason to start plugins");
    assert_eq!(fake.seen.lock().unwrap().starts, 0);
    assert!(fake.seen.lock().unwrap().bus.is_empty());

    // Something else started it: from now on it hears them.
    p.bus_events(&[quiet(crabitty_notify::EventKind::Bell)]);
    assert!(p.is_started());
    p.bus_events(&all);
    let s = fake.seen.lock().unwrap();
    let types: Vec<&str> = s.bus.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(
        types,
        [
            "bell",
            "shell.prompt",
            "shell.command_started",
            "shell.command_ended"
        ]
    );
    assert!(s.sessions.is_empty());
}

#[test]
fn a_finished_command_goes_to_the_command_log_and_starts_nothing() {
    let fake = Fake::default();
    let p = plugins(&fake);
    let now = std::time::Instant::now();
    let record = crabitty_core::events::CommandRecord {
        window: crabitty_core::layout::WindowId(7),
        tab: crabitty_core::layout::TabId(8),
        pane: crabitty_core::layout::PaneId(9),
        input_started: None,
        output_started: Some(now),
        finished: now,
        duration: Some(std::time::Duration::from_millis(5)),
        finished_at: std::time::SystemTime::UNIX_EPOCH,
        exit_code: Some(3),
        cwd: Some("/srv/app".into()),
        command: Some("make".into()),
        facts: Default::default(),
        outcome: Default::default(),
    };
    // Nobody reads the log: the record is counted, not kept.
    p.command_finished(record.clone());
    assert!(!p.is_started());
    let log = p.options.commands.clone();
    log.attach();
    p.command_finished(record.clone());
    assert!(!p.is_started());
    assert_eq!(
        log.drain(),
        [
            crabitty_core::events::CommandEvent::Gap { missed: 1 },
            crabitty_core::events::CommandEvent::Finished(record)
        ]
    );
}

#[test]
fn the_fuzz_body_survives_its_seeds() {
    for seed in [
        &b""[..],
        b"\x05abc)d",
        b"\x00dev.example.x\0claude\0\0{\"a\":1}",
        &[0xff; 300],
    ] {
        fuzz_hook_payload(seed);
    }
}

/// The connection's backstop never cuts a hook the manifest may declare
/// (timeouts up to 600 s; a permission hook holds for minutes): the plugin
/// host answers at the declared timeout, the connection waits longer.
#[test]
fn the_hook_backstop_outlasts_every_declarable_timeout() {
    assert_eq!(
        crate::conn::MAX_HOOK_TIMEOUT_S,
        u64::from(crabitty_plugin_api::manifest::MAX_HOOK_TIMEOUT_S)
    );
    assert!(
        crate::conn::HOOK_REPLY_DEADLINE
            > std::time::Duration::from_secs(u64::from(
                crabitty_plugin_api::manifest::MAX_HOOK_TIMEOUT_S
            ))
    );
}

#[test]
fn a_plugins_write_goes_to_the_actor_with_its_id_and_its_token() {
    let fake = Fake::default();
    let p = plugins(&fake);
    p.session_activity(1);
    assert!(p.is_started());
    fake.requests.lock().unwrap().push(PluginRequest::SendText {
        plugin: "dev.example.x\u{1b}[2J".into(),
        pane: crabitty_core::layout::PaneId(9),
        text: "make\r".into(),
        paste: false,
        reply: Some(41),
    });
    let clients = Clients::default();
    p.serve(&clients);
    let w = clients.writes.lock().unwrap().clone();
    assert_eq!(w.len(), 1);
    assert_eq!(w[0].plugin, "dev.example.x\u{1b}[2J");
    assert_eq!(
        (w[0].pane, w[0].text.as_str(), w[0].paste),
        (9, "make\r", false)
    );
    assert_eq!(w[0].reply, Some(41));
    // Its text never goes into a debug print.
    assert!(!format!("{:?}", w[0]).contains("make"));
}

/// "Run plugins for sessions" off switches the daemon's plugins off as a
/// whole; on, `[plugins]` decides as in the window.
#[test]
fn run_plugins_for_sessions_off_switches_the_daemons_plugins_off() {
    let mut config = crabitty_config::Config::default();
    assert!(config.sessiond.plugins && config.plugins.enabled);
    assert!(config_of(&config).plugins.enabled);
    config.sessiond.plugins = false;
    let p = config_of(&config);
    assert!(!p.plugins.enabled);
    assert_eq!(p.tables, PluginsConfig::of(&config).tables);
    config.sessiond.plugins = true;
    config.plugins.enabled = false;
    assert!(!config_of(&config).plugins.enabled);
}

/// A daemon pane's command as the actor reports it: `begin`, the 1.0
/// record, `end`.
fn daemon_command(p: &DaemonPlugins, capture: u64, line: &str) {
    use crabitty_core::events::{CommandFacts, CommandOutcome, CommandRecord};
    use crabitty_core::layout::{PaneId as CorePane, TabId, WindowId};
    use crabitty_core::plugins::{CaptureEvent, CommandStart};
    let facts = CommandFacts {
        capture,
        cmd: capture,
        session: Some(1),
        ..CommandFacts::default()
    };
    p.capture(CaptureEvent::Begin(Box::new(CommandStart {
        window: WindowId(1),
        tab: TabId(1),
        pane: CorePane(3),
        command_line: Some(line.into()),
        cwd: None,
        started_at: std::time::SystemTime::UNIX_EPOCH,
        facts: facts.clone(),
    })));
    let now = std::time::Instant::now();
    let record = CommandRecord {
        window: WindowId(1),
        tab: TabId(1),
        pane: CorePane(3),
        input_started: None,
        output_started: Some(now),
        finished: now,
        duration: Some(std::time::Duration::ZERO),
        finished_at: std::time::SystemTime::UNIX_EPOCH,
        exit_code: Some(0),
        cwd: None,
        command: Some(line.into()),
        facts,
        outcome: CommandOutcome::default(),
    };
    p.command_finished(record.clone());
    p.capture(CaptureEvent::End(Box::new(record)));
}

#[test]
fn a_command_before_the_plugin_host_has_started_its_plugins_is_kept_for_them() {
    // Broken, this shows what a release daemon did: the first command of a
    // new session, run while the plugin host's thread was still reading
    // its plugins, was only counted (a gap of one command in the audit
    // log) instead of reaching the plugin with its begin and end.
    use crabitty_core::events::CommandEvent;
    use crabitty_core::plugins::CaptureEvent;
    let fake = Fake::default();
    let p = plugins(&fake);
    let log = p.command_log();
    assert!(!log.is_attached(), "a daemon with no session holds nothing");
    // `new`: the session is created, the host starts; its thread has not
    // run yet. Then `run "echo second"` begins and ends.
    p.session_activity(1);
    assert!(p.is_started());
    assert!(log.is_attached() && log.is_held());
    assert!(p.listening(), "the looks for elevated rights are taken too");
    daemon_command(&p, 2, "echo second");
    // The host's thread starts: it takes the log over, and its plugin
    // runs and is given what was kept.
    assert!(log.claim());
    log.hold(false);
    let capture = log.drain_capture();
    let kinds: Vec<(&str, u64)> = capture
        .events
        .iter()
        .map(|e| match e {
            CaptureEvent::Begin(b) => ("begin", b.facts.capture),
            CaptureEvent::End(r) => ("end", r.facts.capture),
            _ => ("other", 0),
        })
        .collect();
    assert_eq!(kinds, [("begin", 2), ("end", 2)]);
    assert_eq!((capture.lost, capture.held_lost), (0, 0));
    let records: Vec<String> = log
        .drain()
        .iter()
        .map(|e| match e {
            CommandEvent::Finished(r) => r.command.clone().unwrap_or_default(),
            CommandEvent::Gap { missed } => format!("gap of {missed}"),
        })
        .collect();
    assert_eq!(records, ["echo second"], "no gap");
}

#[test]
fn a_daemon_whose_plugin_host_does_not_start_holds_nothing() {
    // Broken, this shows the log kept attached and held (memory and a
    // false listener) for a host that never started, or for a daemon with
    // plugins switched off.
    let fake = Fake {
        fail_start: true,
        ..Fake::default()
    };
    let p = plugins(&fake);
    p.session_activity(1);
    assert!(!p.is_started());
    let log = p.command_log();
    assert!(!log.is_attached() && !log.is_held());
    let mut options = DaemonPluginsOptions {
        factory: Arc::new(Fake::default()),
        config: PluginsConfig::default(),
        panes: Arc::new(Panes),
        commands: Arc::new(crabitty_core::events::CommandLog::new()),
        waker: Arc::new(Wake),
        host: crabitty_notify::HostRef::default(),
    };
    options.config.plugins.enabled = false;
    let off = DaemonPlugins::new(options);
    off.session_activity(1);
    assert!(!off.command_log().is_attached());
}
