//! Exit test E4, `exit7_push` (mobile spec 20.4, 8.2, 8.3; threats P5,
//! P9): the real phone core registers for push through its own flow and
//! opens what the real Go relay's `fake` provider recorded.
//!
//! The world: the Go fake entitlement server and the Go relay
//! (`--authorizer remote`, `--push-providers fake`, `--dev`); a
//! `TestDaemon` (TLS listener; its relay and grant exchanges through the
//! plugin tool's real `net-fetch` helper) enrolled with the relay by the
//! grant of a `TESTKEY-` credential (`ServiceSet`); a rule sending
//! `command.finished` to a `push` channel.
//!
//! - `a_rule_and_the_dead_mans_switch_reach_the_phone`: the phone pairs
//!   over TLS, is told the relay with the credential (`set_relay_url`),
//!   registers a `fake` token (`push_register`): the core dials the host,
//!   asks `WatchPaired { push: true }`, obtains its own relay grant,
//!   registers at the relay and names the `push_id` to the host (the
//!   host's push state becomes `On`). A command in a session and pane
//!   whose name, title, command line and output carry canaries finishes;
//!   the one payload the relay recorded for the token opens with the
//!   app-process `open_push` to kind `command.finished`, the session's
//!   name and the title, and nothing else (no command or output canary in
//!   any field); opened again it is `Duplicate`. The daemon then stops
//!   without `bye`: the relay's notice push opens with `open_push` too.
//! - `an_epoch_rollover_reseals_the_watch_and_the_next_notice_opens`: the
//!   daemon's registry clock runs 31 days behind, so every connection of
//!   the phone starts a new `K_notify` epoch (10.2: "the first attach more
//!   than 30 days after the epoch began"). After the push set-up, two
//!   terminal attachments move the epoch twice; the phone then holds only
//!   the last two epochs' keys, so the dead-man's-switch notice opens
//!   only if the relay re-sealed the watch (18.3, DAEMON7).
//! - `a_new_epoch_announced_on_the_push_link_reaches_the_phone`: the
//!   first connection after the epoch ended is the push registration's
//!   own; the next rule push is sealed under the new epoch and must open.
//!
//! Skips, with a message, without the services checkout, Go, or the
//! plugin tool (`cargo build --workspace --bins`).

// `testing`: the fakes of 11.5 (`cargo test --all-features`, as `just test` runs).
#![cfg(all(target_os = "linux", feature = "testing"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod exit7_common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use exit7_common::{
    GoService, Phone, SLOW, Supporter, T, invite, lagging_clock, last_pane, now_ms, relay_record,
    session, skip, start_relay, tls_daemon, until, until_some, wait, workspace_binary,
};
use hermitty_mobile_core::{
    AttachTarget, ConnState, DeviceRole, PushOpen, PushProvider, PushRegistration, PushState,
};
use hermitty_relay_client::PushDelivery;
use hermitty_session_proto::msg::{ControlMsg, HeartbeatResult, ServiceKind};
use hermitty_sessiond::testing::TestDaemon;

const SESSION: &str = "CANARYSESS-phonepush";
const TITLE: &str = "CANARYTITLE-phonetitle";
const COMMAND: &str = "CANARYCMD-make-release";
const OUTPUT: &str = "CANARYOUT-secret-output";
const DAY_MS: u64 = 86_400_000;

struct Stack {
    sup: Supporter,
    relay: GoService,
    td: Option<TestDaemon>,
}

impl Stack {
    fn td(&self) -> &TestDaemon {
        self.td.as_ref().expect("the daemon runs")
    }

    /// `http://<credential>@<relay>` (the user's relay setting, 5.8).
    fn relay_with_credential(&self) -> String {
        format!("http://{}@{}", self.sup.key, self.relay.addr)
    }
}

fn stack(test: &str, clock: Option<Arc<AtomicU64>>) -> Option<Stack> {
    let tool = match workspace_binary(hermitty_brand::PLUGIN_TOOL_BINARY_NAME) {
        Ok(t) => t,
        Err(why) => {
            skip(test, &why);
            return None;
        }
    };
    let sup = match Supporter::start() {
        Ok(s) => s,
        Err(why) => {
            skip(test, &why);
            return None;
        }
    };
    let relay = match start_relay(&sup, &[]) {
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
name = "Phone"
events = ["command.finished"]
channels = ["push"]
"#,
        relay.url()
    );
    let td = tls_daemon(|o| {
        o.helper = Some(tool);
        o.config_toml = cfg;
        o.device_clock = clock.map(lagging_clock);
    });
    let s = Stack {
        sup,
        relay,
        td: Some(td),
    };
    enrol(&s);
    Some(s)
}

/// The daemon's relay grant (`ServiceSet` with the credential) and its
/// enrolment with a first heartbeat.
fn enrol(s: &Stack) {
    let admin = s.td().connect();
    admin.send(ControlMsg::ServiceSet {
        service: ServiceKind::Relay,
        url: s.relay_with_credential(),
    });
    let a = admin.expect("ServiceSet answer", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    });
    assert_eq!(a, ControlMsg::Done);
    until_some("the grant, the enrolment and a heartbeat", SLOW, || {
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

/// Pairs a phone (read-write over TLS), tells it the relay and registers
/// its `fake` token; returns the phone, its host id and the token.
fn phone_with_push(s: &Stack, name: &str, lag: Option<&AtomicU64>) -> (Phone, String, String) {
    let admin = s.td().connect();
    let inv = invite(&admin, DeviceRole::ReadWrite, true, false, false);
    // The invitation's expiry is on the real clock (the phone checks it);
    // the pairing then records the epoch's start on the lagging clock.
    if let Some(l) = lag {
        l.store(31 * DAY_MS, Ordering::SeqCst);
    }
    let phone = Phone::new(name);
    let host = phone.pair(&inv.uri).id;
    wait(phone.core.set_relay_url(Some(s.relay_with_credential()))).expect("relay URL set");
    // The relay's unsigned routes of 18.5, through the phone's exchange.
    let info = wait(phone.core.relay_push_info()).expect("the relay answers the phone");
    assert!(
        info.providers
            .as_ref()
            .is_some_and(|p| p.iter().any(|n| n == "fake")),
        "{info:?}"
    );
    // "Notifications on" (5.8), as the shell sets it before it hands the
    // token over.
    let mut settings = phone.core.settings();
    settings.push_enabled = true;
    phone.core.update_settings(settings).expect("settings");
    let token = format!("fake:{}", phone.device_key_id());
    wait(phone.core.push_register(PushRegistration {
        provider: PushProvider::Fake,
        token: token.clone(),
    }))
    .expect("push registration");
    let end = Instant::now() + 2 * SLOW;
    while phone.core.host(host.clone()).map(|h| h.push) != Some(PushState::On) {
        assert!(
            Instant::now() < end,
            "the host's push state is not On: {:?}\nphone events: {:?}\nkey store: {:?}\n\
             push.json: {}\nrelay log: {}\nentitlement requests: {}",
            phone.core.host(host.clone()).map(|h| h.push),
            phone.events.0.snapshot(),
            phone
                .store
                .entries()
                .iter()
                .map(|(s, n, _)| format!("{s}/{n}"))
                .collect::<Vec<_>>(),
            std::fs::read_to_string(phone.state_dir().join("mobile/push.json")).unwrap_or_default(),
            s.relay.log_text(),
            std::fs::read_to_string(&s.sup.request_log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    (phone, host, token)
}

/// The relay's deliveries to `token`: sealed events and notices.
fn deliveries(relay: &GoService, token: &str) -> Vec<PushDelivery> {
    relay_record(relay)
        .into_iter()
        .filter(|(t, _)| t == token)
        .filter_map(|(_, b)| PushDelivery::parse(&b))
        .collect()
}

/// The raw recorded bytes of the deliveries to `token` that `pick`
/// accepts.
fn recorded(relay: &GoService, token: &str, pick: fn(&PushDelivery) -> bool) -> Vec<Vec<u8>> {
    relay_record(relay)
        .into_iter()
        .filter(|(t, b)| t == token && PushDelivery::parse(b).as_ref().is_some_and(pick))
        .map(|(_, b)| b)
        .collect()
}

fn is_payload(d: &PushDelivery) -> bool {
    matches!(d, PushDelivery::Payload(_))
}

fn is_notice(d: &PushDelivery) -> bool {
    matches!(d, PushDelivery::Notice { .. })
}

fn open(phone: &Phone, bytes: Vec<u8>) -> PushOpen {
    hermitty_mobile_core::open_push(
        phone.state_dir().to_string_lossy().into_owned(),
        phone.store.clone(),
        bytes,
        now_ms(),
    )
}

/// Runs a command longer than `notify.long_command` in the newest pane:
/// its line and output carry the canaries; the title is set first.
fn finish_a_command(td: &TestDaemon) {
    let pane = last_pane(td);
    let scripts = td.scripts();
    scripts.output(pane, format!("\x1b]2;{TITLE}\x07").as_bytes());
    scripts.output(
        pane,
        format!("\x1b]133;A\x07$ \x1b]133;B\x07{COMMAND}\r\n\x1b]133;C\x07").as_bytes(),
    );
    let started = Instant::now();
    scripts.output(pane, format!("{OUTPUT}\r\n").as_bytes());
    while started.elapsed() < Duration::from_millis(1200) {
        std::thread::sleep(Duration::from_millis(50));
    }
    scripts.output(pane, b"\x1b]133;D;0\x07");
}

#[test]
fn a_rule_and_the_dead_mans_switch_reach_the_phone() {
    let Some(mut s) = stack("exit7_push rule and dead man's switch", None) else {
        return;
    };
    let (phone, host, token) = phone_with_push(&s, "e4 phone", None);

    // A rule push: command.finished.
    session(&s.td().connect(), SESSION);
    let t0 = now_ms();
    finish_a_command(s.td());
    let payloads = until_some("the rule's push at the relay's provider", SLOW, || {
        let p = recorded(&s.relay, &token, is_payload);
        (!p.is_empty()).then_some(p)
    });
    std::thread::sleep(Duration::from_millis(500));
    let payloads = {
        let again = recorded(&s.relay, &token, is_payload);
        assert_eq!(again.len(), payloads.len());
        again
    };
    assert_eq!(payloads.len(), 1, "exactly one payload for one event");
    let content = match open(&phone, payloads[0].clone()) {
        PushOpen::Notification { content } => content,
        other => panic!("the phone could not open the rule's push: {other:?}"),
    };
    assert_eq!(content.host, host);
    assert_eq!(content.kind, "command.finished");
    assert_eq!(content.session.as_deref(), Some(SESSION));
    assert_eq!(content.title, TITLE);
    assert!(content.at_ms >= t0.saturating_sub(5_000) && content.at_ms <= now_ms());
    let all = format!("{content:?}");
    assert!(
        !all.contains("CANARYCMD") && !all.contains("CANARYOUT"),
        "no command line or output in a notification: {all}"
    );
    // The same payload again: a duplicate (push-seen.json).
    assert_eq!(open(&phone, payloads[0].clone()), PushOpen::Duplicate);

    // The dead-man's switch: the daemon stops without `bye`.
    drop(s.td.take());
    let notice = until_some("the notice push", Duration::from_secs(90), || {
        recorded(&s.relay, &token, is_notice).into_iter().next()
    });
    match open(&phone, notice.clone()) {
        PushOpen::Notification { content } => {
            assert_eq!(content.host, host);
            assert!(
                content.kind.contains("unreachable"),
                "the notice says the host is unreachable: {content:?}"
            );
            assert!(content.session.is_none());
        }
        other => panic!("the phone could not open the notice: {other:?}"),
    }
    assert!(deliveries(&s.relay, &token).len() >= 2);
    s.relay.kill();
}

/// Waits until the daemon's registry has the phone at `epoch`.
fn daemon_epoch(td: &TestDaemon, phone: &Phone) -> u32 {
    let reg = td.device_service().expect("registry").registry();
    reg.lookup(&phone.signer.device().key_id())
        .map_or(0, |e| e.notify_epoch)
}

/// Whether the phone's key store holds `K_notify` of `epoch` for `host`.
fn phone_has_epoch(phone: &Phone, host: &str, epoch: u32) -> bool {
    let suffix = format!("{host}-{epoch}");
    phone
        .store
        .entries()
        .iter()
        .any(|(_, n, _)| n.starts_with("pair-") && n.ends_with(&suffix))
}

#[test]
fn an_epoch_rollover_reseals_the_watch_and_the_next_notice_opens() {
    let back = Arc::new(AtomicU64::new(0));
    let Some(mut s) = stack("exit7_push epoch rollover", Some(back.clone())) else {
        return;
    };
    let (phone, host, token) = phone_with_push(&s, "e4 rollover", Some(&back));
    session(&s.td().connect(), "rollover");
    let list = wait(phone.core.sessions(host.clone())).expect("sessions");
    let id = list
        .iter()
        .find(|x| x.name == "rollover")
        .expect("listed")
        .id
        .clone();
    let watch_epoch = daemon_epoch(s.td(), &phone);
    // Two terminal attachments, each starting a new epoch; the second
    // ends the 31-day lag, so no later connection rolls over.
    for last in [false, true] {
        let before = daemon_epoch(s.td(), &phone);
        if last {
            back.store(0, Ordering::SeqCst);
        }
        let (t, _) = phone
            .attach(&host, AttachTarget::Existing { id: id.clone() }, false)
            .expect("attached");
        until("live", T, || matches!(t.state(), ConnState::Live { .. }));
        until("the daemon's next epoch", T, || {
            daemon_epoch(s.td(), &phone) > before
        });
        let e = daemon_epoch(s.td(), &phone);
        until("the phone derived the same epoch", T, || {
            phone_has_epoch(&phone, &host, e)
        });
        t.detach();
    }
    let now = daemon_epoch(s.td(), &phone);
    assert!(
        now >= watch_epoch + 2,
        "two rollovers after the watch: {watch_epoch} -> {now}"
    );
    assert!(
        !phone_has_epoch(&phone, &host, watch_epoch),
        "the phone no longer holds the watch's first epoch ({watch_epoch})"
    );

    drop(s.td.take());
    let notice = until_some("the re-sealed notice push", Duration::from_secs(90), || {
        recorded(&s.relay, &token, is_notice).into_iter().next()
    });
    match open(&phone, notice) {
        PushOpen::Notification { content } => assert_eq!(content.host, host),
        other => panic!(
            "the notice did not open with the phone's current epoch ({now}): {other:?}; \
             the relay did not re-seal the watch"
        ),
    }
    s.relay.kill();
}

#[test]
#[ignore = "product defect (EXIT7): a NotifyEpoch the daemon sends on a phone connection without a notice sink (push registration link, agents channel, ticket renewal) is never handled; the daemon has already moved to the new epoch, the phone keeps the old K_notify and every later push is Unreadable; fix needs the phone's short connections to handle notices and the daemon to re-announce an epoch the device did not take up"]
fn a_new_epoch_announced_on_the_push_link_reaches_the_phone() {
    let back = Arc::new(AtomicU64::new(0));
    let Some(s) = stack("exit7_push epoch on the push link", Some(back.clone())) else {
        return;
    };
    // The push registration's own connection is the first after pairing:
    // the daemon starts epoch 2 on it.
    let (phone, host, token) = phone_with_push(&s, "e4 push link", Some(&back));
    until("the daemon's epoch 2", T, || {
        daemon_epoch(s.td(), &phone) >= 2
    });
    back.store(0, Ordering::SeqCst);
    session(&s.td().connect(), SESSION);
    finish_a_command(s.td());
    let p = until_some("the rule's push", SLOW, || {
        recorded(&s.relay, &token, is_payload).into_iter().next()
    });
    assert!(
        phone_has_epoch(&phone, &host, daemon_epoch(s.td(), &phone)),
        "the phone holds K_notify of the daemon's current epoch"
    );
    assert!(
        matches!(open(&phone, p), PushOpen::Notification { .. }),
        "a push sealed under the new epoch opens"
    );
}
