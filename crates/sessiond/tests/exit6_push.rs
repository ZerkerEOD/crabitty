//! Exit test 8, `exit_push` (supporter-services spec 23.5; EXIT6): the
//! real daemon (`TestDaemon` with every port and its TLS listener on
//! loopback; relay and grant exchanges through the plugin tool's real
//! `net-fetch` helper) enrolled with the real Go relay by its relay grant
//! (`--authorizer remote` against the Go fake supporter service, a
//! `TESTKEY-` credential made per run), the relay's `fake` push provider
//! recording each delivery, and a scripted device:
//! - the device pairs over TLS by the pairing URI (read-only: receiving
//!   notifications is a read-only capability) and derives `K_notify`
//!   epoch 1 from that connection's exporter (10.2);
//! - it obtains its own device relay grant from the relay's grant endpoint
//!   with the credential, registers a push token `fake:<its key id>` with
//!   the relay (`POST /v1/push`, signed, with its grant) and names the
//!   `push_id` to the daemon with `PushTarget` on its paired connection;
//! - a rule sends `command.finished` to a `push` channel; a scripted pane
//!   runs a command (OSC 133) whose command line and output carry
//!   canaries, in a session and pane whose name and title carry canaries;
//! - the relay's record holds exactly one payload for the device, which it
//!   decrypts (`PushReceiver` with `K_push` of epoch 1) to the expected
//!   fields; the plaintext carries no command or output text;
//! - the relay's database, log and record hold none of the canaries.
//!
//! `a_dead_mans_switch_firing_reaches_the_device_by_push` asserts 10.4
//! (a `WatchPaired { push: true }` watch, the daemon stopped without
//! `bye`, the relay's notice push opened with `K_notify`); it is ignored:
//! the daemon does not pass `WatchPaired.push` to the relay (26.3, "Left
//! open after J3": "`WatchPaired.push` is ignored"), so the relay never
//! pushes the notice.
//!
//! Skips, with a message, when the services checkout, Go or the plugin
//! tool is missing.

#![cfg(unix)]

mod exit6_common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use exit6_common::half_b::{
    GoProc, Supporter, fixture_key, go_relay, holding, now_ms, plugin_tool, skip, test_key,
    wait_channel, wait_for,
};
use exit6_common::sync_http::Http;
use exit6_common::{Net, invite, pair_by_uri, relaxed, session};
use hermitty_crypto::{Identity, KeySigner};
use hermitty_grant::{GrantOutcome, Service, ServiceUrl, Subject, SubjectClass};
use hermitty_relay_client::encoding::b64_decode;
use hermitty_relay_client::{
    PushDelivery, PushProvider, PushReceiver, PushToken, RelayUrl, Sequencer, SignedBy,
    SystemClock, register_push,
};
use hermitty_session_proto::msg::{ControlMsg, DeviceRole, HeartbeatResult, ServiceKind};
use hermitty_sessiond::testing::{TestDaemon, TestOptions};

const W: Duration = Duration::from_secs(30);
const SESSION: &str = "CANARYSESS-pushname";
const TITLE: &str = "CANARYTITLE-pushtitle";
const COMMAND: &str = "CANARYCMD-make-release";
const OUTPUT: &str = "CANARYOUT-secret-output";

struct Stack {
    sup: Supporter,
    relay: GoProc,
    cred: String,
    td: TestDaemon,
}

fn stack(test: &str) -> Option<Stack> {
    let tool = match plugin_tool() {
        Ok(t) => t,
        Err(why) => {
            skip(test, &why);
            return None;
        }
    };
    let cred = test_key();
    let key = fixture_key(&cred, &serde_json::json!({}), &serde_json::json!({}), None);
    let sup = match Supporter::start(&serde_json::json!([key])) {
        Ok(s) => s,
        Err(why) => {
            skip(test, &why);
            return None;
        }
    };
    let relay = match go_relay(&sup, &[]) {
        Ok(r) => r,
        Err(why) => {
            skip(test, &why);
            return None;
        }
    };
    let cfg = format!(
        r#"
[relay]
url = "{}"
interval = "1s"
deadline = "3s"
[notify]
default_rules = false
long_command = "1s"
[[notify.channel]]
name = "all"
kind = "test"
rate_limit = "10000/s"
burst = 1000
[[notify.channel]]
name = "push"
kind = "push"
[[notify.rule]]
name = "all"
events = ["*"]
channels = ["all"]
[[notify.rule]]
name = "push"
events = ["command.finished"]
channels = ["push"]
"#,
        relay.url()
    );
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        helper: Some(tool),
        tls_listen: Some("127.0.0.1:0".parse().expect("address")),
        net_limits: Some(relaxed()),
        config_toml: cfg,
        ..TestOptions::default()
    })
    .expect("test daemon");
    Some(Stack {
        sup,
        relay,
        cred,
        td,
    })
}

/// The daemon gets its relay grant and enrols with it.
fn enrol(s: &Stack) {
    let admin = s.td.connect();
    admin.send(ControlMsg::ServiceSet {
        service: ServiceKind::Relay,
        url: format!("http://{}@{}", s.cred, s.relay.addr),
    });
    let a = admin.expect("ServiceSet answer", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    });
    assert_eq!(a, ControlMsg::Done);
    wait_for("the grant enrolment and a heartbeat", W, || {
        admin.send(ControlMsg::RelayStatus);
        match admin.expect("RelayStatusReply", |m| {
            matches!(m, ControlMsg::RelayStatusReply(_))
        }) {
            ControlMsg::RelayStatusReply(r) => r
                .enrollment
                .filter(|e| matches!(e.last, HeartbeatResult::Ok { .. }))
                .map(|_| ()),
            _ => None,
        }
    });
}

/// A paired device: its key, its paired TLS connection, `K_notify` epoch 1.
struct Device {
    key: Arc<Identity>,
    net: Net,
    k_notify: [u8; 32],
}

fn pair(s: &Stack) -> Device {
    let admin = s.td.connect();
    let key = exit6_common::fresh_device();
    let (net, role) = pair_by_uri(&s.td, &invite(&admin, DeviceRole::ReadOnly), &key);
    assert_eq!(role, DeviceRole::ReadOnly);
    let k_notify = net
        .tls_exporter
        .exporter(
            hermitty_crypto::context::exporter::NOTIFY,
            Some(&1u32.to_be_bytes()),
        )
        .expect("K_notify");
    Device { key, net, k_notify }
}

/// The device's own relay grant and its push registration at the relay.
fn register(s: &Stack, dev: &Device) -> [u8; 16] {
    let http = Http {
        addr: s.relay.addr.clone(),
    };
    let url = ServiceUrl::parse_with(
        &format!("http://{}@{}", s.cred, s.relay.addr),
        Service::Relay,
        false,
    )
    .expect("service URL");
    let install_id: [u8; 16] = hermitty_crypto::random().expect("random");
    let out = hermitty_grant::request_grants(
        &http,
        &url,
        &[Subject {
            key: dev.key.public(),
            class: SubjectClass::Device,
            platform: hermitty_grant::Platform::Android,
            install_id,
            name: None,
        }],
    )
    .expect("grant request");
    let grant = match out.into_iter().next() {
        Some(GrantOutcome::Granted(g)) => g,
        o => panic!("{o:?}"),
    };
    let relay = RelayUrl::parse(&s.relay.url()).expect("relay URL");
    let seqs = Sequencer::in_memory();
    let clock = SystemClock::new();
    let by = SignedBy {
        relay: &relay,
        key: &*dev.key as &dyn KeySigner,
        seqs: &seqs,
        clock: &clock,
    };
    let token = PushToken::parse(&format!("fake:{}", dev.key.key_id().hex())).expect("token");
    register_push(&http, &by, Some(grant.raw()), PushProvider::Fake, &token)
        .expect("push registration")
}

/// The relay's fake-provider record: `(token, delivered body)` per line.
fn record(s: &Stack) -> Vec<(String, Vec<u8>)> {
    std::fs::read_to_string(s.relay.dir.0.join("push.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).ok()?;
            Some((
                v["token"].as_str()?.to_owned(),
                b64_decode(v["payload"].as_str()?)?,
            ))
        })
        .collect()
}

#[test]
fn a_rule_pushes_command_finished_to_the_paired_device_sealed() {
    let Some(s) = stack("exit_push payload") else {
        return;
    };
    enrol(&s);
    let mut dev = pair(&s);
    let push_id = register(&s, &dev);
    dev.net.control(ControlMsg::PushTarget {
        push_id,
        relay_url: s.relay.url(),
        enabled: true,
    });
    let a = dev.net.expect("PushTarget answer", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    });
    assert_eq!(a, ControlMsg::Done);

    // A command finishes in a pane whose session and title carry canaries.
    let admin = s.td.connect();
    session(&admin, SESSION);
    let pane = *s.td.scripts().started().last().expect("a pane");
    let scripts = s.td.scripts();
    scripts.output(pane, format!("\x1b]2;{TITLE}\x07").as_bytes());
    scripts.output(
        pane,
        format!("\x1b]133;A\x07$ \x1b]133;B\x07{COMMAND}\r\n\x1b]133;C\x07").as_bytes(),
    );
    let started = Instant::now();
    scripts.output(pane, format!("{OUTPUT}\r\n").as_bytes());
    // The command runs longer than `notify.long_command` (1 s).
    while started.elapsed() < Duration::from_millis(1200) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let t0 = now_ms();
    scripts.output(pane, b"\x1b]133;D;0\x07");
    wait_channel(&s.td.state_dir(), "all", "command.finished", 1, W);

    let token = format!("fake:{}", dev.key.key_id().hex());
    let mine = |r: &[(String, Vec<u8>)]| -> Vec<Vec<u8>> {
        r.iter()
            .filter(|(t, _)| *t == token)
            .filter_map(|(_, b)| match PushDelivery::parse(b) {
                Some(PushDelivery::Payload(p)) => Some(p),
                _ => None,
            })
            .collect()
    };
    let payloads = wait_for("the push at the relay's provider", W, || {
        let p = mine(&record(&s));
        (!p.is_empty()).then_some(p)
    });
    assert_eq!(payloads.len(), 1, "exactly one payload");
    let daemon_key = s.td.tls_key().expect("daemon key").key_id();
    let mut rx = PushReceiver::new();
    rx.set_key(daemon_key, 1, &dev.k_notify).expect("key");
    let got = rx
        .receive(&push_id, &payloads[0], now_ms())
        .expect("the device decrypts it");
    assert_eq!(got.daemon, daemon_key);
    assert_eq!(got.epoch, 1);
    let p = &got.payload;
    assert_eq!(p.kind, "command.finished");
    assert_eq!(p.session, SESSION);
    assert_eq!(p.title, TITLE);
    assert!(
        p.at_ms >= t0.saturating_sub(5_000) && p.at_ms <= now_ms(),
        "{p:?}"
    );
    let plain = String::from_utf8(p.to_json().expect("json").to_vec()).expect("utf-8");
    assert!(
        !plain.contains(COMMAND) && !plain.contains(OUTPUT) && !plain.contains("CANARYCMD"),
        "{plain}"
    );
    // Another key does not open it: the payload is sealed to this device.
    let mut other = PushReceiver::new();
    other.set_key(daemon_key, 1, &[0x5a; 32]).expect("key");
    assert!(other.receive(&push_id, &payloads[0], now_ms()).is_none());

    // What the relay keeps holds no canary.
    let needles: [&[u8]; 4] = [
        SESSION.as_bytes(),
        TITLE.as_bytes(),
        COMMAND.as_bytes(),
        OUTPUT.as_bytes(),
    ];
    let found = holding(&s.relay.dir.0, &needles);
    assert!(found.is_empty(), "the relay holds {found:?}");
    let found = holding(&s.sup.proc.dir.0, &needles);
    assert!(found.is_empty(), "the supporter service holds {found:?}");
    // Still exactly one for this device.
    assert_eq!(mine(&record(&s)).len(), 1);
}

/// 10.4: a watch asked with `WatchPaired { push: true }` fires
/// `unreachable` when the daemon stops without `bye`, and the relay pushes
/// the sealed notice to the device, which opens it with `K_notify`.
#[test]
#[ignore = "WatchPaired.push is not passed to the relay (supporter-services 26.3: \"WatchPaired.push is ignored\"); the relay never pushes the notice"]
fn a_dead_mans_switch_firing_reaches_the_device_by_push() {
    let Some(s) = stack("exit_push dead man's switch") else {
        return;
    };
    enrol(&s);
    let mut dev = pair(&s);
    let push_id = register(&s, &dev);
    dev.net.control(ControlMsg::PushTarget {
        push_id,
        relay_url: s.relay.url(),
        enabled: true,
    });
    dev.net.expect("PushTarget answer", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    });
    dev.net.control(ControlMsg::WatchPaired { push: true });
    let (handle, epoch) = match dev.net.expect("WatchPairedGranted", |m| {
        matches!(
            m,
            ControlMsg::WatchPairedGranted { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::WatchPairedGranted { handle, epoch, .. } => (handle, epoch),
        m => panic!("{m:?}"),
    };
    assert_eq!(epoch, 1);
    let Stack {
        sup: _sup,
        relay,
        td,
        ..
    } = s;
    let k = hermitty_relay_client::NotifyKey::from_bytes(dev.k_notify);
    let token = format!("fake:{}", dev.key.key_id().hex());
    // The daemon stops without `bye` (its heartbeats end; the relay's
    // deadline is 3 s).
    drop(dev);
    drop(td);
    let sealed = wait_for("the notice push", Duration::from_secs(60), || {
        std::fs::read_to_string(relay.dir.0.join("push.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let v: serde_json::Value = serde_json::from_str(l).ok()?;
                (v["token"].as_str()? == token).then_some(())?;
                b64_decode(v["payload"].as_str()?)
            })
            .find_map(|b| match PushDelivery::parse(&b) {
                Some(PushDelivery::Notice { handle: h, sealed }) if h == handle => Some(sealed),
                _ => None,
            })
    });
    let n = hermitty_relay_client::open_notice(&k, &handle, &sealed).expect("K_notify opens it");
    assert!(format!("{:?}", n.kind).contains("Unreachable"), "{n:?}");
}
