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
//!   own. That short link may close before the announcement arrives, so
//!   the phone holds the key the daemon seals with (the previous epoch's
//!   until the phone acknowledges) and the next rule push opens; the
//!   phone's next connection settles the new epoch, and a push sealed
//!   under it opens with that epoch's key alone.
//! - `a_missed_epoch_announcement_is_repeated_at_the_next_connection`: the
//!   daemon records a new epoch with no connection to announce it on (what
//!   a missed announcement leaves); a push still opens, and the phone's
//!   next connection carries the announcement again.
//! - `a_phone_that_missed_an_epoch_keeps_readable_pushes_when_the_next_rollover_is_due`:
//!   the missed epoch began 31 days ago, so a rollover is due at the
//!   phone's next connection; the daemon announces the missed epoch again
//!   instead, rolls over at the connection after, and every push opens
//!   with the keys the phone holds at that moment.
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

use crabitty_mobile_core::{
    AttachTarget, ConnState, DeviceRole, PlatformKeyStore, PushOpen, PushProvider,
    PushRegistration, PushState,
};
use crabitty_relay_client::PushDelivery;
use crabitty_session_proto::msg::{ControlMsg, HeartbeatResult, ServiceKind};
use crabitty_sessiond::testing::TestDaemon;
use exit7_common::{
    GoService, Phone, SLOW, Supporter, T, invite, lagging_clock, last_pane, now_ms, relay_record,
    session, skip, start_relay, tls_daemon, until, until_some, wait, workspace_binary,
};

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
    let tool = match workspace_binary(crabitty_brand::PLUGIN_TOOL_BINARY_NAME) {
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
# `push` is built in; declaring it as here still works and wins (the
# other exit test of pushes relies on the built-in one).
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
    // Which step opened a connection that moved the epoch (a run shows it
    // when a later step finds the epoch moved further than expected).
    let step = |what: &str| {
        eprintln!(
            "exit7_push: {name}: after {what}: daemon epoch {}",
            daemon_epoch(s.td(), &phone)
        );
    };
    let host = phone.pair(&inv.uri).id;
    step("pairing");
    wait(phone.core.set_relay_url(Some(s.relay_with_credential()))).expect("relay URL set");
    step("the relay URL");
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
    step("notifications on");
    let token = format!("fake:{}", phone.device_key_id());
    wait(phone.core.push_register(PushRegistration {
        provider: PushProvider::Fake,
        token: token.clone(),
    }))
    .expect("push registration");
    step("the push registration");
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
    step("push on");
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
    crabitty_mobile_core::open_push(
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

/// The daemon's current `K_notify` epoch for the phone (0: not registered).
fn daemon_epoch(td: &TestDaemon, phone: &Phone) -> u32 {
    daemon_entry(td, phone).map_or(0, |e| e.notify_epoch)
}

/// The daemon's registry entry for the phone.
fn daemon_entry(td: &TestDaemon, phone: &Phone) -> Option<crabitty_pairing::DeviceEntry> {
    let reg = td.device_service().expect("registry").registry();
    reg.lookup(&phone.signer.device().key_id()).cloned()
}

/// The `K_notify` epoch the phone's push index opens with for `host`
/// (`push.json`, kept in step by the core's `NotifyEpoch` signal).
fn index_epoch(phone: &Phone, host: &str) -> Option<u64> {
    let text = std::fs::read_to_string(phone.state_dir().join("mobile/push.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("hosts")?
        .as_array()?
        .iter()
        .find(|h| h.get("id").and_then(|i| i.as_str()) == Some(host))?
        .get("epoch")?
        .as_u64()
}

/// What both ends hold of the phone's `K_notify` epochs, for a failure
/// message: the daemon's entry, the names (never the values) of the
/// phone's keys, the phone's own record of the host, its events and its
/// push index.
fn epoch_report(td: &TestDaemon, phone: &Phone) -> String {
    let daemon = daemon_entry(td, phone).map_or_else(
        || "no entry".to_owned(),
        |e| {
            format!(
                "epoch {}, unacknowledged {}, sealing epoch {}, began {} ms",
                e.notify_epoch,
                e.epoch_unacked,
                e.sealing_epoch(),
                e.epoch_started_ms
            )
        },
    );
    let names: Vec<String> = phone
        .store
        .entries()
        .iter()
        .map(|(s, n, _)| format!("{s}/{n}"))
        .collect();
    format!(
        "daemon: {daemon}\nphone key names: {names:?}\nphone events: {:?}\n\
         daemons.json: {}\npush.json: {}",
        phone.events.0.snapshot(),
        std::fs::read_to_string(phone.state_dir().join("device/daemons.json")).unwrap_or_default(),
        std::fs::read_to_string(phone.state_dir().join("mobile/push.json")).unwrap_or_default(),
    )
}

/// As `until`, with what both ends hold in the failure message.
fn until_epochs(
    what: &str,
    limit: Duration,
    td: &TestDaemon,
    phone: &Phone,
    mut f: impl FnMut() -> bool,
) {
    let end = Instant::now() + limit;
    while !f() {
        assert!(
            Instant::now() < end,
            "not within {limit:?}: {what}\n{}",
            epoch_report(td, phone)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The newest epoch whose `K_notify` of `host` the phone holds.
fn newest_held_epoch(phone: &Phone, host: &str) -> Option<u32> {
    phone
        .store
        .entries()
        .iter()
        .filter_map(|(_, n, _)| {
            n.strip_prefix("pair-")?
                .strip_prefix(host)?
                .strip_prefix('-')?
                .parse::<u32>()
                .ok()
        })
        .max()
}

/// Opens `bytes` once the phone's push index names the newest epoch the
/// phone holds (the core updates the index on its own thread after it
/// stored the key); a failure names what both ends hold.
fn open_or_report(td: &TestDaemon, phone: &Phone, host: &str, bytes: Vec<u8>, what: &str) {
    until_epochs(
        "the phone's push index names the newest epoch it holds",
        T,
        td,
        phone,
        || {
            newest_held_epoch(phone, host)
                .is_some_and(|e| index_epoch(phone, host) == Some(u64::from(e)))
        },
    );
    let got = open(phone, bytes);
    assert!(
        matches!(got, PushOpen::Notification { .. }),
        "{what} did not open: {got:?}\n{}",
        epoch_report(td, phone)
    );
}

/// The rule pushes the relay recorded for `token`, waiting until there
/// are at least `n`.
fn payloads_at_least(relay: &GoService, token: &str, n: usize) -> Vec<Vec<u8>> {
    until_some("the rule's push at the relay's provider", SLOW, || {
        let p = recorded(relay, token, is_payload);
        (p.len() >= n).then_some(p)
    })
}

/// Attaches the phone on a new terminal connection (which reads every
/// message the daemon sends) and waits until the daemon holds the phone's
/// acknowledgement of its current epoch, the phone holds that epoch's
/// key and its push index opens with it. Returns the epoch.
fn next_connection_settles_the_epoch(s: &Stack, phone: &Phone, host: &str, name: &str) -> u32 {
    let (t, _) = phone
        .attach(
            host,
            AttachTarget::New {
                name: Some(name.into()),
            },
            false,
        )
        .expect("attached");
    until_epochs("the terminal link is live", T, s.td(), phone, || {
        matches!(t.state(), ConnState::Live { .. })
    });
    until_epochs(
        "the daemon has the phone's acknowledgement of its current epoch, the phone holds \
         that epoch's key and its push index names it",
        T,
        s.td(),
        phone,
        || {
            daemon_entry(s.td(), phone).is_some_and(|e| {
                !e.epoch_unacked
                    && e.sealing_epoch() == e.notify_epoch
                    && phone_has_epoch(phone, host, e.notify_epoch)
                    && index_epoch(phone, host) == Some(u64::from(e.notify_epoch))
            })
        },
    );
    t.detach();
    daemon_epoch(s.td(), phone)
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
    // The short connections so far (the push link, the session list) may
    // have closed before their announcement arrived; the daemon repeats an
    // unacknowledged epoch instead of rolling over, so one connection that
    // reads everything settles it first.
    next_connection_settles_the_epoch(&s, &phone, &host, "rollover-settle");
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
        until_epochs("the daemon's next epoch", T, s.td(), &phone, || {
            daemon_epoch(s.td(), &phone) > before
        });
        let e = daemon_epoch(s.td(), &phone);
        // The daemon records the acknowledgement too before the next
        // attachment: an epoch still unacknowledged there would be
        // repeated, not rolled over.
        until_epochs(
            "the phone derived the same epoch and the daemon has its acknowledgement",
            T,
            s.td(),
            &phone,
            || {
                phone_has_epoch(&phone, &host, e)
                    && daemon_entry(s.td(), &phone)
                        .is_some_and(|d| d.notify_epoch == e && !d.epoch_unacked)
            },
        );
        t.detach();
    }
    let now = daemon_epoch(s.td(), &phone);
    assert!(
        now >= watch_epoch + 2,
        "two rollovers after the watch: {watch_epoch} -> {now}\n{}",
        epoch_report(s.td(), &phone)
    );
    assert!(
        !phone_has_epoch(&phone, &host, watch_epoch),
        "the phone no longer holds the watch's first epoch ({watch_epoch})\n{}",
        epoch_report(s.td(), &phone)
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

/// Broken, this shows a push the phone cannot open after the push link
/// started a new epoch (sealed with a key the phone does not hold), or a
/// phone that still lacks the new epoch's key after its next connection,
/// or a daemon that never seals under the new epoch. A failure prints what
/// both ends hold.
#[test]
fn a_new_epoch_announced_on_the_push_link_reaches_the_phone() {
    let back = Arc::new(AtomicU64::new(0));
    let Some(s) = stack("exit7_push epoch on the push link", Some(back.clone())) else {
        return;
    };
    // The push registration's own connection is the first after pairing:
    // the daemon starts epoch 2 on it.
    let (phone, host, token) = phone_with_push(&s, "e4 push link", Some(&back));
    until_epochs("the daemon's epoch 2", T, s.td(), &phone, || {
        daemon_epoch(s.td(), &phone) >= 2
    });
    back.store(0, Ordering::SeqCst);
    // The push link reads only while it waits for its two answers, and the
    // daemon sends the announcement from a thread of its own after it
    // recorded the epoch and re-sealed the watch: when the announcement
    // comes after the link's last answer the phone never reads it. The
    // daemon then seals with the previous epoch, which the phone holds,
    // until the phone acknowledges the new one, and announces it again at
    // the phone's next connection. So the phone must hold the key of the
    // epoch the daemon seals with at every moment, not yet the current
    // epoch's.
    let at_first = daemon_entry(s.td(), &phone).expect("registered");
    assert!(
        phone_has_epoch(&phone, &host, at_first.sealing_epoch()),
        "the phone holds K_notify of the epoch the daemon seals with\n{}",
        epoch_report(s.td(), &phone)
    );
    eprintln!(
        "exit7_push: the push link's announcement of epoch {} was {}",
        at_first.notify_epoch,
        if at_first.epoch_unacked {
            "not acknowledged (missed, or its acknowledgement not yet recorded)"
        } else {
            "acknowledged"
        }
    );
    session(&s.td().connect(), SESSION);
    finish_a_command(s.td());
    let first = payloads_at_least(&s.relay, &token, 1);
    open_or_report(
        s.td(),
        &phone,
        &host,
        first[0].clone(),
        "a push sealed with the daemon's sealing epoch",
    );

    // The next connection settles the epoch, whichever way the push link
    // went, and a push sealed under it opens with the phone's key alone.
    let now = next_connection_settles_the_epoch(&s, &phone, &host, "pushlink-next");
    assert!(now >= 2, "{}", epoch_report(s.td(), &phone));
    forget_epochs_below(&phone, &host, now);
    finish_a_command(s.td());
    let both = payloads_at_least(&s.relay, &token, 2);
    open_or_report(
        s.td(),
        &phone,
        &host,
        both.last().expect("a push").clone(),
        "a push sealed under the new epoch",
    );
}

/// Deletes the phone's `K_notify` keys of `host` below `epoch`, so that a
/// push opens only if it was sealed under `epoch` itself.
fn forget_epochs_below(phone: &Phone, host: &str, epoch: u32) {
    for (service, name, _) in phone.store.entries() {
        let older = name
            .strip_prefix("pair-")
            .and_then(|r| r.strip_prefix(host))
            .and_then(|r| r.strip_prefix('-'))
            .and_then(|e| e.parse::<u32>().ok())
            .is_some_and(|e| e < epoch);
        if older {
            phone.store.delete(service, name).expect("deleted");
        }
    }
}

/// The state an announcement the phone never read leaves (supporter
/// services 10.2, hand-over): the daemon has recorded a new epoch that the
/// phone has not acknowledged. Broken, this shows either a push the phone
/// cannot open while it holds only the previous epoch's key (the daemon
/// sealed with an epoch nobody confirmed), or a next connection that does
/// not announce the epoch again, so the phone never gets its key and the
/// daemon never seals under it.
#[test]
fn a_missed_epoch_announcement_is_repeated_at_the_next_connection() {
    let Some(s) = stack("exit7_push missed epoch announcement", None) else {
        return;
    };
    let (phone, host, token) = phone_with_push(&s, "e4 missed epoch", None);
    let id = phone.signer.device().key_id();
    let before = daemon_entry(s.td(), &phone).expect("registered");
    assert!(
        !before.epoch_unacked && before.notify_epoch >= 1,
        "{}",
        epoch_report(s.td(), &phone)
    );
    let missed = before.notify_epoch + 1;
    // What the daemon does on a rollover, without a connection that could
    // carry the announcement to the phone.
    s.td()
        .device_service()
        .expect("registry")
        .set_notify_epoch(&id, missed)
        .expect("the next epoch is recorded");
    let e = daemon_entry(s.td(), &phone).expect("registered");
    assert!(
        e.epoch_unacked && e.sealing_epoch() == before.notify_epoch,
        "{}",
        epoch_report(s.td(), &phone)
    );
    assert!(
        !phone_has_epoch(&phone, &host, missed),
        "{}",
        epoch_report(s.td(), &phone)
    );

    session(&s.td().connect(), SESSION);
    finish_a_command(s.td());
    let first = payloads_at_least(&s.relay, &token, 1);
    open_or_report(
        s.td(),
        &phone,
        &host,
        first[0].clone(),
        "a push sealed while the phone missed the announcement",
    );

    let now = next_connection_settles_the_epoch(&s, &phone, &host, "missed-next");
    assert_eq!(now, missed, "{}", epoch_report(s.td(), &phone));
    forget_epochs_below(&phone, &host, missed);
    finish_a_command(s.td());
    let both = payloads_at_least(&s.relay, &token, 2);
    open_or_report(
        s.td(),
        &phone,
        &host,
        both.last().expect("a push").clone(),
        "a push sealed under the epoch announced again",
    );
}

/// Broken, this shows a phone that missed an epoch change and came back
/// only after the next rollover was due losing its pushes: the daemon
/// would move on to the next epoch and seal with the missed one, which
/// the phone never held. As built, the due rollover repeats the missed
/// epoch first; every push opens with what the phone holds at that
/// moment, and the rollover follows at the connection after the
/// acknowledgement. The registry's clock is moved back only while the
/// missed epoch is recorded, so at every connection both clocks agree.
#[test]
fn a_phone_that_missed_an_epoch_keeps_readable_pushes_when_the_next_rollover_is_due() {
    let back = Arc::new(AtomicU64::new(0));
    let Some(s) = stack("exit7_push missed then due", Some(back.clone())) else {
        return;
    };
    let (phone, host, token) = phone_with_push(&s, "e4 missed then due", None);
    let id = phone.signer.device().key_id();
    let before = daemon_entry(s.td(), &phone).expect("registered");
    assert!(!before.epoch_unacked, "{}", epoch_report(s.td(), &phone));
    let missed = before.notify_epoch + 1;
    // The missed change, recorded as if it began 31 days ago: the next
    // rollover is due at the phone's next connection.
    back.store(31 * DAY_MS, Ordering::SeqCst);
    s.td()
        .device_service()
        .expect("registry")
        .set_notify_epoch(&id, missed)
        .expect("the next epoch is recorded");
    back.store(0, Ordering::SeqCst);
    assert!(
        !phone_has_epoch(&phone, &host, missed),
        "{}",
        epoch_report(s.td(), &phone)
    );

    session(&s.td().connect(), SESSION);
    let mut pushes = 0;
    let mut push_opens = |what: &str| {
        let e = daemon_entry(s.td(), &phone).expect("registered");
        assert!(
            phone_has_epoch(&phone, &host, e.sealing_epoch()),
            "the phone holds the epoch the daemon seals with ({what})\n{}",
            epoch_report(s.td(), &phone)
        );
        finish_a_command(s.td());
        pushes += 1;
        let all = payloads_at_least(&s.relay, &token, pushes);
        open_or_report(
            s.td(),
            &phone,
            &host,
            all.last().expect("a push").clone(),
            what,
        );
    };
    push_opens("a push while the phone missed the change");

    // The next connection: the rollover is due, but the missed epoch is
    // announced again instead.
    let now = next_connection_settles_the_epoch(&s, &phone, &host, "due-first");
    assert_eq!(now, missed, "{}", epoch_report(s.td(), &phone));
    forget_epochs_below(&phone, &host, missed);
    push_opens("a push sealed under the repeated epoch");

    // Acknowledged and still due: the connection after makes the rollover.
    let next = next_connection_settles_the_epoch(&s, &phone, &host, "due-second");
    assert_eq!(next, missed + 1, "{}", epoch_report(s.td(), &phone));
    forget_epochs_below(&phone, &host, next);
    push_opens("a push sealed under the epoch after the rollover");
}
