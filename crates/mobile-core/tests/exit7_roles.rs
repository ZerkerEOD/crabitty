//! Exit test E6, `exit7_roles` (mobile spec 20.4, 5.5, 9, 18.3; threats
//! P4, P11, P12): roles and policies as the real phone core enforces them
//! against the real daemon.
//! - `a_read_only_phone_is_refused_locally_and_by_the_daemon`: a phone
//!   paired read-only creates no session, its attachment reports
//!   `ReadOnly`, keys, text, deletes, paste and the intents (tab, pane,
//!   prompt answers) reach nothing; a connection the same device opens
//!   itself (its own key, through the device agent) gets the read-only
//!   ceiling from the daemon and a `NewSession` refused by it.
//! - `grant_prompts_reach_only_the_admin_phone`: a scripted plugin host in
//!   the daemon asks for a grant (13.3 of Phase 6) while a read-only, a
//!   read-write and an admin phone are attached: only the admin phone's
//!   `on_prompt` fires; the others' answers count for nothing; the admin's
//!   answer reaches the plugin.
//! - `a_stale_read_only_role_does_not_pin_the_first_fresh_attach` and
//!   `a_role_raised_above_the_pairing_shows_and_admin_prompts_arrive`:
//!   the host is authoritative over the role (supporter-services 7.3): a
//!   stale stored read-only role does not pin the first fresh attach
//!   after the host raised it, and a role raised above the pairing's is
//!   shown and used (admin prompts after a fresh attach).
//! - `osc52_writes_follow_the_policy_and_reads_are_never_answered`: under
//!   Ask the shell is asked (`allowed` false), under Allow it is told to
//!   write (`allowed` true), under Never nothing; a program's clipboard
//!   read gets no content back.
//! - `only_an_admin_phone_decides_agent_permissions`: with the real agents
//!   plugin in demo mode, a read-write phone's channel says `can_decide`
//!   false (the plugin's greeting for a peer the daemon called not admin)
//!   and its `decide` is refused before anything is sent; an admin
//!   phone's `decide` closes the demo request `allow` with a successful
//!   `decide` result. Skips without the built plugin binaries or where the
//!   sandbox cannot start a service plugin.
//!
//! Not covered: a `decide` that reaches the plugin from a non-admin peer
//! (the phone never sends one; AGENTADM's plugin tests cover the plugin's
//! own refusal).

// `testing`: the fakes of 11.5 (`cargo test --all-features`, as `just test` runs).
#![cfg(all(target_os = "linux", feature = "testing"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod exit7_common;

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use exit7_common::{
    Phone, SLOW, T, agents_world, invite, last_pane, open_agents, session, skip, tls_daemon, until,
    until_some, wait,
};
use hermitty_crypto::KeySigner;
use hermitty_mobile_core::testing::{AgentsEvent, RecordingAgentsEvents, TerminalEvent};
use hermitty_mobile_core::{
    AttachTarget, CoreError, DeviceRole, KeyCode, KeyEvent, Modifiers, Osc52Policy, PasteOutcome,
    PermissionOutcome,
};
use hermitty_session_client::{Connection, HelloOptions};
use hermitty_session_proto::ids::PaneId;
use hermitty_session_proto::intent::Launch;
use hermitty_session_proto::msg::{ClientKind, ControlMsg, Role};
use hermitty_sessiond::testing::TestConn;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent {
        code,
        modifiers: Modifiers::default(),
        repeat: false,
        release: false,
        hardware: false,
    }
}

// ----------------------------------------------------------- read-only

#[test]
fn a_read_only_phone_is_refused_locally_and_by_the_daemon() {
    let td = tls_daemon(|_| {});
    let admin = td.connect();
    session(&admin, "shared");
    let pane = last_pane(&td);
    let inv = invite(&admin, DeviceRole::ReadOnly, true, false, false);
    let phone = Phone::new("e6 read-only");
    let host = phone.pair(&inv.uri);
    assert_eq!(host.role, DeviceRole::ReadOnly);

    // No session is created for a read-only device.
    assert_eq!(
        phone
            .attach(&host.id, AttachTarget::New { name: None }, false)
            .err(),
        Some(CoreError::ReadOnly)
    );
    // An ordinary refusal for the role: the host is not marked revoked.
    assert!(!phone.core.host(host.id.clone()).unwrap().revoked);
    let id = wait(phone.core.sessions(host.id.clone()))
        .unwrap()
        .into_iter()
        .find(|s| s.name == "shared")
        .expect("listed")
        .id;
    let (t, _) = phone
        .attach(&host.id, AttachTarget::Existing { id }, false)
        .expect("a read-only attachment");
    assert_eq!(t.layout().role, DeviceRole::ReadOnly);
    td.scripts().output(pane, b"watch only\r\n");
    until("the output", T, || t.visible_text().contains("watch only"));

    // Input and intents: refused locally.
    let _ = t.key(key(KeyCode::Character { text: "x".into() }));
    let _ = t.key(key(KeyCode::Enter));
    t.text("rm -rf ~".into());
    t.delete_backward(3);
    assert!(matches!(
        t.paste("pasted text".into()),
        PasteOutcome::Refused { .. }
    ));
    t.paste_confirmed("confirmed paste".into());
    t.select_tab(0);
    t.next_pane(true);
    t.answer_prompt(1, true);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        td.scripts().written(pane).is_empty(),
        "nothing reached the program: {:?}",
        String::from_utf8_lossy(&td.scripts().written(pane))
    );
    t.detach();

    // The daemon's own refusal: the same device's key on a connection of
    // its own (the device agent over the phone's state directory).
    let agent = hermitty_device_agent::DeviceAgent::new(
        hermitty_device_agent::AgentConfig {
            state_dir: phone.state_dir(),
            platform: hermitty_pairing::Platform::Android,
            device_name: "e6 read-only".into(),
            broker_policy: hermitty_broker_client::AddressPolicy::default(),
            connect_step: Duration::from_secs(4),
        },
        phone.signer.device() as Arc<dyn KeySigner>,
        Arc::new(hermitty_crypto::MemoryKeyStore::default()),
    )
    .expect("agent");
    let c = agent
        .connect(
            &td.tls_key().unwrap().key_id(),
            hermitty_device_agent::RoutePref::DirectOnly,
            None,
            Instant::now() + T,
        )
        .expect("connected as the read-only device");
    let mut conn =
        Connection::open(c.transport, HelloOptions::new(ClientKind::Mobile, "e6")).expect("hello");
    assert_eq!(conn.server().role_ceiling, Role::ReadOnly);
    let r = conn.control(ControlMsg::NewSession {
        name: Some("not allowed".into()),
        launch: Launch::default(),
        size: None,
        attach: None,
    });
    assert!(
        matches!(r, Err(hermitty_session_client::ClientError::Daemon { .. })),
        "the daemon refuses a read-only device's NewSession: {r:?}"
    );
}

// ------------------------------------------------- roles changed later

/// `DeviceSet` from the local admin: this phone's role on the host.
fn set_role(admin: &TestConn, phone: &Phone, role: DeviceRole) {
    admin.send(ControlMsg::DeviceSet {
        key_id: phone.signer.device().key_id().0,
        name: None,
        role: Some(exit7_common::wire_role(role)),
        expires_ms: None,
    });
    let m = admin.expect("Done", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    });
    assert_eq!(m, ControlMsg::Done, "the role was set");
}

fn written(td: &hermitty_sessiond::testing::TestDaemon, pane: PaneId) -> String {
    String::from_utf8_lossy(&td.scripts().written(pane)).into_owned()
}

/// Mobile spec 5.5, supporter-services 7.3: the host lowers a paired
/// phone's role (`devices role … ro`). The daemon closes the phone's
/// connections; the link reconnects and resumes, and the hello's ceiling
/// turns the attachment read-only: the layout says so, input is refused
/// locally, the host list says so (`on_hosts_changed`), also in a core
/// started afresh on the same state. Raised again, the next connection
/// picks it up (the host list), and a fresh attach is read-write again
/// (a resumed attachment stays read-only, as the daemon keeps it).
#[test]
fn a_role_lowered_after_pairing_reaches_the_phone_and_raised_again_too() {
    let td = tls_daemon(|_| {});
    let local = td.connect();
    session(&local, "lowered");
    let pane = last_pane(&td);
    let inv = invite(&local, DeviceRole::ReadWrite, true, false, false);
    let phone = Phone::new("e6 lowered");
    let host = phone.pair(&inv.uri);
    assert_eq!(host.role, DeviceRole::ReadWrite);
    assert!(!host.revoked);
    let id = wait(phone.core.sessions(host.id.clone()))
        .unwrap()
        .into_iter()
        .find(|s| s.name == "lowered")
        .expect("listed")
        .id;
    let (t, ev) = phone
        .attach(&host.id, AttachTarget::Existing { id: id.clone() }, false)
        .expect("attached");
    assert_eq!(t.layout().role, DeviceRole::ReadWrite);
    td.scripts().output(pane, b"ready\r\n");
    until("on screen", T, || t.visible_text().contains("ready"));
    t.text("one".into());
    until("typed", T, || written(&td, pane).contains("one"));
    let changes = |p: &Phone| {
        p.events
            .0
            .snapshot()
            .iter()
            .filter(|e| matches!(e, hermitty_mobile_core::testing::CoreEvent::HostsChanged))
            .count()
    };
    let before = changes(&phone);

    // Lowered: the daemon closes the connection, the link resumes with a
    // read-only ceiling.
    set_role(&local, &phone, DeviceRole::ReadOnly);
    ev.0.wait_for(
        T,
        |e| matches!(e, TerminalEvent::Layout(l) if l.role == DeviceRole::ReadOnly),
    )
    .expect("the layout turns read-only");
    until("live again", T, || {
        matches!(t.state(), hermitty_mobile_core::ConnState::Live { .. })
    });
    assert_eq!(t.layout().role, DeviceRole::ReadOnly);
    until("the host list says read-only", T, || {
        phone.core.host(host.id.clone()).unwrap().role == DeviceRole::ReadOnly
    });
    assert!(changes(&phone) > before, "on_hosts_changed fired");
    // Input is refused here, nothing reaches the program.
    t.text("two".into());
    let _ = t.key(key(KeyCode::Enter));
    assert!(matches!(
        t.paste("pasted".into()),
        PasteOutcome::Refused { .. }
    ));
    std::thread::sleep(Duration::from_millis(500));
    let w = written(&td, pane);
    assert!(!w.contains("two") && !w.contains("pasted"), "{w:?}");
    assert!(!phone.core.host(host.id.clone()).unwrap().revoked);

    // A core started afresh on the same state shows the lowered role
    // before any connection.
    {
        let mut cfg = hermitty_mobile_core::testing::config(&phone.dir);
        cfg.device_name = "e6 lowered".into();
        let again = hermitty_mobile_core::MobileCore::with_clock(
            cfg,
            phone.signer.clone(),
            phone.store.clone(),
            Arc::new(hermitty_mobile_core::testing::TestTrust::new(&[])),
            Arc::new(hermitty_mobile_core::testing::RecordingCoreEvents::default()),
            Arc::new(hermitty_mobile_core::api::rt::SystemClock),
        )
        .expect("a second core");
        let h = again.host(host.id.clone()).expect("still paired");
        assert_eq!(h.role, DeviceRole::ReadOnly);
        again.shutdown();
    }

    // Raised again: nothing closes; the next connection's hello says so.
    set_role(&local, &phone, DeviceRole::ReadWrite);
    until("the host list says read-write again", T, || {
        let _ = wait(phone.core.sessions(host.id.clone()));
        phone.core.host(host.id.clone()).unwrap().role == DeviceRole::ReadWrite
    });
    // A fresh attach is read-write; typing works.
    t.detach();
    let (t2, _) = phone
        .attach(&host.id, AttachTarget::Existing { id }, false)
        .expect("attached again");
    assert_eq!(t2.layout().role, DeviceRole::ReadWrite);
    until("on screen", T, || t2.visible_text().contains("ready"));
    t2.text("three".into());
    until("typed after the raise", T, || {
        written(&td, pane).contains("three")
    });
}

/// The host is authoritative (7.3): a phone paired read-write whose
/// stored role is a stale read-only (recorded before the host raised it
/// again) types on its first fresh attach, without a second one.
#[test]
fn a_stale_read_only_role_does_not_pin_the_first_fresh_attach() {
    let td = tls_daemon(|_| {});
    let local = td.connect();
    let sid = session(&local, "stale");
    let pane = last_pane(&td);
    let inv = invite(&local, DeviceRole::ReadWrite, true, false, false);
    let phone = Phone::new("e6 stale");
    let host = phone.pair(&inv.uri);
    assert_eq!(host.role, DeviceRole::ReadWrite);
    // Lowered: a connection (the session list) records read-only.
    set_role(&local, &phone, DeviceRole::ReadOnly);
    until("the host list says read-only", T, || {
        let _ = wait(phone.core.sessions(host.id.clone()));
        phone.core.host(host.id.clone()).unwrap().role == DeviceRole::ReadOnly
    });
    // Raised again on the host; the phone has not connected since.
    set_role(&local, &phone, DeviceRole::ReadWrite);
    assert_eq!(
        phone.core.host(host.id.clone()).unwrap().role,
        DeviceRole::ReadOnly,
        "stale until a connection says otherwise"
    );
    let (t, _) = phone
        .attach(
            &host.id,
            AttachTarget::Existing {
                id: format!("{:x}", sid.0),
            },
            false,
        )
        .expect("attached");
    assert_eq!(t.layout().role, DeviceRole::ReadWrite);
    td.scripts().output(pane, b"ready\r\n");
    until("on screen", T, || t.visible_text().contains("ready"));
    t.text("first".into());
    until("typed on the first attach", T, || {
        written(&td, pane).contains("first")
    });
    assert_eq!(
        phone.core.host(host.id.clone()).unwrap().role,
        DeviceRole::ReadWrite,
        "the attach recorded what the host said"
    );
}

/// Item 2 of the second emulator run: a host that no longer knows this
/// device (revoked there) refuses its first request `Forbidden`; an
/// attach straight to a session marks the host revoked
/// (`HostSummary::revoked`, `HostAlert::Revoked`) without a session list
/// before it.
#[test]
fn an_attach_refused_as_not_paired_marks_the_host_revoked() {
    let td = tls_daemon(|_| {});
    let local = td.connect();
    let sid = session(&local, "gone");
    let inv = invite(&local, DeviceRole::ReadWrite, true, false, false);
    let phone = Phone::new("e6 revoked");
    let host = phone.pair(&inv.uri);
    local.send(ControlMsg::DeviceRevoke {
        key_id: phone.signer.device().key_id().0,
    });
    let m = local.expect("Done", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    });
    assert_eq!(m, ControlMsg::Done);
    assert!(!phone.core.host(host.id.clone()).unwrap().revoked);
    let r = phone.attach(
        &host.id,
        AttachTarget::Existing {
            id: format!("{:x}", sid.0),
        },
        false,
    );
    assert!(
        matches!(&r, Err(CoreError::Refused { detail }) if detail.contains("no longer paired")),
        "{:?}",
        r.as_ref().err()
    );
    until("marked revoked", T, || {
        phone.core.host(host.id.clone()).unwrap().revoked
    });
    assert!(phone.events.0.snapshot().iter().any(|e| matches!(
        e,
        hermitty_mobile_core::testing::CoreEvent::HostAlert(h, hermitty_mobile_core::HostAlert::Revoked)
            if *h == host.id
    )));
}

// --------------------------------------------------------- grant prompts

const PLUGIN: &str = "dev.example.grants";

#[derive(Default)]
struct HostState {
    waker: Option<Arc<dyn hermitty_core::Waker>>,
    requests: Vec<hermitty_core::plugins::PluginRequest>,
    ui: Vec<(String, hermitty_core::plugins::UiEvent)>,
}

/// A plugin host that asks for grants when the test says so and records
/// the answers.
#[derive(Clone, Default)]
struct ScriptedHost(Arc<Mutex<HostState>>);

impl ScriptedHost {
    fn state(&self) -> MutexGuard<'_, HostState> {
        self.0.lock().expect("host state")
    }

    fn ask(&self, prompt: u64) {
        let waker = {
            let mut s = self.state();
            s.requests
                .push(hermitty_core::plugins::PluginRequest::Confirm {
                    plugin: PLUGIN.into(),
                    prompt,
                    window: None,
                    request: hermitty_core::ConfirmRequest {
                        title: "Allow pty.write?".into(),
                        detail: "type into the shell".into(),
                        accept: "Allow".into(),
                        destructive: false,
                    },
                });
            s.waker.clone().expect("the host started")
        };
        waker.wake();
    }

    fn answers(&self) -> Vec<(u64, bool)> {
        self.state()
            .ui
            .iter()
            .filter_map(|(p, e)| match e {
                hermitty_core::plugins::UiEvent::Confirmed(id, yes) if p == PLUGIN => {
                    Some((*id, *yes))
                }
                _ => None,
            })
            .collect()
    }
}

impl hermitty_core::plugins::PluginBridge for ScriptedHost {
    fn start(
        &mut self,
        start: hermitty_core::plugins::BridgeStart,
    ) -> Result<(), hermitty_core::plugins::BridgeError> {
        self.state().waker = Some(start.waker);
        Ok(())
    }
    fn contributions(&self) -> Arc<hermitty_core::plugins::Contributions> {
        Arc::default()
    }
    fn run_action(
        &mut self,
        a: &hermitty_config::ActionRef,
        _: hermitty_core::plugins::Invocation,
    ) -> Result<(), hermitty_core::action::ActionError> {
        Err(hermitty_core::action::ActionError::Unknown(a.id().into()))
    }
    fn ui_event(&mut self, plugin: &str, event: hermitty_core::plugins::UiEvent) {
        self.state().ui.push((plugin.into(), event));
    }
    fn core_event(&mut self, _: hermitty_core::plugins::CoreEvent) {}
    fn set_enabled(&mut self, _: &str, _: bool) {}
    fn take_requests(&mut self) -> Vec<hermitty_core::plugins::PluginRequest> {
        std::mem::take(&mut self.state().requests)
    }
    fn shutdown(&mut self) {}
    fn channel_open(&mut self, _: hermitty_core::plugins::ChannelOpen) -> Result<(), String> {
        Ok(())
    }
    fn channel_data(&mut self, _chan: u64, _bytes: Vec<u8>) {}
}

impl hermitty_core::plugins::BridgeFactory for ScriptedHost {
    fn create(
        &self,
        _: &hermitty_core::plugins::PluginsConfig,
    ) -> Box<dyn hermitty_core::plugins::PluginBridge> {
        Box::new(self.clone())
    }
}

fn prompts(ev: &hermitty_mobile_core::testing::RecordingTerminalEvents) -> Vec<u64> {
    ev.0.snapshot()
        .iter()
        .filter_map(|e| match e {
            TerminalEvent::Prompt(p) => Some(p.id),
            _ => None,
        })
        .collect()
}

#[test]
fn grant_prompts_reach_only_the_admin_phone() {
    let host = ScriptedHost::default();
    let td = tls_daemon(|o| o.plugin_factory = Some(Arc::new(host.clone())));
    let local = td.connect();
    session(&local, "grants");
    let pane = last_pane(&td);
    let mut phones = Vec::new();
    for role in [
        DeviceRole::ReadOnly,
        DeviceRole::ReadWrite,
        DeviceRole::Admin,
    ] {
        let inv = invite(&local, role, true, false, false);
        let p = Phone::new(&format!("e6 {role:?}"));
        let h = p.pair(&inv.uri);
        assert_eq!(h.role, role);
        let id = wait(p.core.sessions(h.id.clone()))
            .unwrap()
            .into_iter()
            .find(|s| s.name == "grants")
            .expect("listed")
            .id;
        let (t, ev) = p
            .attach(&h.id, AttachTarget::Existing { id }, false)
            .expect("attached");
        phones.push((p, t, ev));
    }
    td.scripts().output(pane, b"ready\r\n");
    for (_, t, _) in &phones {
        until("the pane on screen", T, || {
            t.visible_text().contains("ready")
        });
    }
    // The read-write phone is the most recently active client (the Phase 5
    // rule would have asked it).
    phones[1].1.text("x".into());
    until("typed", T, || td.scripts().written(pane) == b"x");
    until("the plugin host started", T, || {
        host.state().waker.is_some()
    });

    host.ask(1);
    until("the admin phone is asked", T, || {
        prompts(&phones[2].2) == [1]
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        prompts(&phones[0].2).is_empty(),
        "the read-only phone was asked"
    );
    assert!(
        prompts(&phones[1].2).is_empty(),
        "the read-write phone was asked"
    );
    // Answers from phones that were not asked count for nothing.
    phones[0].1.answer_prompt(1, true);
    phones[1].1.answer_prompt(1, true);
    std::thread::sleep(Duration::from_millis(500));
    assert!(host.answers().is_empty(), "{:?}", host.answers());
    phones[2].1.answer_prompt(1, true);
    until("the admin's answer reached the plugin", T, || {
        host.answers() == [(1, true)]
    });
}

/// The host is authoritative (7.3): a phone paired read-write that the
/// host raises to admin (`devices role PHONE admin`) shows admin after
/// its next connection (the host list), and after a fresh attach its
/// layout says admin and the grant prompts reach it; its answer reaches
/// the plugin.
#[test]
fn a_role_raised_above_the_pairing_shows_and_admin_prompts_arrive() {
    let plugin = ScriptedHost::default();
    let td = tls_daemon(|o| o.plugin_factory = Some(Arc::new(plugin.clone())));
    let local = td.connect();
    session(&local, "raised");
    let pane = last_pane(&td);
    let inv = invite(&local, DeviceRole::ReadWrite, true, false, false);
    let phone = Phone::new("e6 raised");
    let host = phone.pair(&inv.uri);
    assert_eq!(host.role, DeviceRole::ReadWrite);
    let id = wait(phone.core.sessions(host.id.clone()))
        .unwrap()
        .into_iter()
        .find(|s| s.name == "raised")
        .expect("listed")
        .id;
    let (t, _) = phone
        .attach(&host.id, AttachTarget::Existing { id: id.clone() }, false)
        .expect("attached");
    assert_eq!(t.layout().role, DeviceRole::ReadWrite);

    set_role(&local, &phone, DeviceRole::Admin);
    until("the host list says admin", T, || {
        let _ = wait(phone.core.sessions(host.id.clone()));
        phone.core.host(host.id.clone()).unwrap().role == DeviceRole::Admin
    });
    // A fresh attach is the host's admin.
    t.detach();
    let (t, ev) = phone
        .attach(&host.id, AttachTarget::Existing { id }, false)
        .expect("attached again");
    assert_eq!(t.layout().role, DeviceRole::Admin);
    td.scripts().output(pane, b"ready\r\n");
    until("on screen", T, || t.visible_text().contains("ready"));
    t.text("x".into());
    until("typed", T, || written(&td, pane).contains('x'));
    until("the plugin host started", T, || {
        plugin.state().waker.is_some()
    });
    plugin.ask(1);
    until("the raised phone is asked", T, || prompts(&ev) == [1]);
    t.answer_prompt(1, true);
    until("its answer reached the plugin", T, || {
        plugin.answers() == [(1, true)]
    });
}

// ----------------------------------------------------------------- OSC 52

fn clipboard(ev: &hermitty_mobile_core::testing::RecordingTerminalEvents) -> Vec<(String, bool)> {
    ev.0.snapshot()
        .iter()
        .filter_map(|e| match e {
            TerminalEvent::Clipboard(c) => Some((c.text.clone(), c.allowed)),
            _ => None,
        })
        .collect()
}

#[test]
fn osc52_writes_follow_the_policy_and_reads_are_never_answered() {
    let td = tls_daemon(|o| {
        o.config_toml =
            "clipboard.osc52_write = \"allow\"\nclipboard.osc52_read = \"allow\"\n".into();
    });
    let admin = td.connect();
    let inv = invite(&admin, DeviceRole::ReadWrite, true, false, false);
    let phone = Phone::new("e6 clipboard");
    let host = phone.pair(&inv.uri);
    let (t, ev) = phone
        .attach(
            &host.id,
            AttachTarget::New {
                name: Some("clip".into()),
            },
            false,
        )
        .expect("attached");
    let pane = last_pane(&td);
    td.scripts().output(pane, b"ready\r\n");
    until("on screen", T, || t.visible_text().contains("ready"));
    assert_eq!(phone.core.settings().osc52, Osc52Policy::Ask, "the default");

    let set = |p: Osc52Policy| {
        let mut s = phone.core.settings();
        s.osc52 = p;
        phone.core.update_settings(s).expect("settings");
    };
    // Ask: offered, not written.
    td.scripts().output(pane, b"\x1b]52;c;YXNrZWQ=\x07one\r\n");
    until("asked", T, || clipboard(&ev) == [("asked".into(), false)]);
    t.allow_clipboard(false);
    // Allow: the shell writes it.
    set(Osc52Policy::Allow);
    td.scripts()
        .output(pane, b"\x1b]52;c;YWxsb3dlZA==\x07two\r\n");
    until("allowed", T, || {
        clipboard(&ev).last() == Some(&("allowed".into(), true))
    });
    // Never: nothing reaches the shell.
    set(Osc52Policy::Never);
    td.scripts()
        .output(pane, b"\x1b]52;c;bmV2ZXI=\x07three\r\n");
    until("the output after it", T, || {
        t.visible_text().contains("three")
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !clipboard(&ev).iter().any(|(s, _)| s == "never"),
        "{:?}",
        clipboard(&ev)
    );
    // A read: no content goes back to the program.
    td.scripts().output(pane, b"\x1b]52;c;?\x07four\r\n");
    until("the output after the read", T, || {
        t.visible_text().contains("four")
    });
    std::thread::sleep(Duration::from_millis(800));
    let written = td.scripts().written(pane);
    for secret in [&b"YXNrZWQ"[..], b"YWxsb3dlZA", b"asked", b"allowed"] {
        assert!(
            !exit7_common::contains(&written, secret),
            "a clipboard read was answered: {:?}",
            String::from_utf8_lossy(&written)
        );
    }
    assert_eq!(clipboard(&ev).len(), 2, "a read is not a write");
}

// --------------------------------------------------------- agent decisions

#[test]
fn only_an_admin_phone_decides_agent_permissions() {
    const TEST: &str = "exit7_roles agents";
    let Some(w) = agents_world(TEST, true, "demo = true") else {
        return;
    };
    let local = w.td().connect();
    let mut chans = Vec::new();
    for role in [DeviceRole::ReadWrite, DeviceRole::Admin] {
        let inv = invite(&local, role, true, false, false);
        let p = Phone::new(&format!("e6 agents {role:?}"));
        let h = p.pair(&inv.uri);
        let ev = Arc::new(RecordingAgentsEvents::default());
        let ch = match open_agents(&p, &h.id, ev.clone()) {
            Ok(c) => c,
            Err(why) => {
                skip(TEST, &why);
                return;
            }
        };
        chans.push((p, ch, ev));
    }
    let demo = |ev: &RecordingAgentsEvents| {
        until_some("the demo sessions", SLOW, || {
            ev.0.snapshot().iter().rev().find_map(|e| match e {
                AgentsEvent::Sessions(s) => s
                    .iter()
                    .find(|x| x.id.ends_with("demo-claude"))
                    .map(|x| x.id.clone()),
                _ => None,
            })
        })
    };

    // Read-write: the plugin's greeting says no, the phone refuses.
    let (_, rw, rw_ev) = &chans[0];
    let key = demo(rw_ev);
    assert!(!rw.can_decide());
    rw.subscribe(key.clone());
    let req = until_some("the demo request offered", SLOW, || {
        rw.pending().into_iter().next()
    });
    assert!(!req.can_answer);
    assert!(matches!(
        rw.decide(req.id.clone(), true),
        Err(CoreError::Refused { .. })
    ));

    // Admin: accepted.
    let (_, ad, ad_ev) = &chans[1];
    let key = demo(ad_ev);
    until("the admin may decide", T, || ad.can_decide());
    ad.subscribe(key);
    let req = until_some("the demo request offered to the admin", SLOW, || {
        ad.pending().into_iter().next()
    });
    assert!(req.can_answer);
    ad.decide(req.id.clone(), true).expect("an admin decides");
    ad_ev
        .0
        .wait_for(SLOW, |e| {
            *e == AgentsEvent::PermissionClosed(req.id.clone(), PermissionOutcome::Allow)
        })
        .expect("closed allow");
    ad_ev
        .0
        .wait_for(
            SLOW,
            |e| matches!(e, AgentsEvent::Result(op, true, _) if op == "decide"),
        )
        .expect("a successful decide result");
    // The read-write phone saw it close too, never as its own decision.
    rw_ev
        .0
        .wait_for(SLOW, |e| matches!(e, AgentsEvent::PermissionClosed(..)))
        .expect("closed for the watcher too");
    assert!(
        !rw_ev
            .0
            .snapshot()
            .iter()
            .any(|e| matches!(e, AgentsEvent::Result(op, true, _) if op == "decide"))
    );
}
