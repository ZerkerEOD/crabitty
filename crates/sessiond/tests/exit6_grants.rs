//! Exit test 7, `exit_grants` (supporter-services spec 23.5; EXIT6): the
//! real daemon (`TestDaemon` with every port, its grant agent and relay
//! agent making their exchanges through the plugin tool's real `net-fetch`
//! helper) against the real Go relay (`cmd/relay serve --authorizer
//! remote`, its grant endpoint `POST /v1/grant`) and the Go fake supporter
//! service (`cmd/fake-entitlement`, 9.7), all on loopback, with a
//! `TESTKEY-` credential made per run and set with `ServiceSet`.
//!
//! - **active**: the grant is stored (key store only), `ServiceStatus` is
//!   `Ready`, the relay agent enrols with the grant and heartbeats;
//! - **no limit value, level or tier on the client**: the fixture's named
//!   limits carry distinctive values and its key a `level` and a `tier`;
//!   none of them appears in any file under the daemon's root (state, logs,
//!   access log, events) or in any answer the test received; the credential
//!   appears only in the key store, never in a file of the daemon, the
//!   relay (database, log) or the fake (request log);
//! - **inactive** (the key's relay service made inactive with a reason):
//!   the per-subject `not_entitled` answer, the `service.ending` event on a
//!   `test` channel, `ServiceStatus` `Ending` with the reason; the relay
//!   grant then runs out at its period end and the relay answers the
//!   heartbeats `402 lapsed`;
//! - **over the fixture's device cap** (`max_devices.daemon = 1`): a second
//!   daemon with the same credential is refused (`limited`, its
//!   `service.grant_failed` event) while the first keeps renewing;
//! - **unreachable** (the fake answers 503): within the grace
//!   (`--entitlement-grace 3s`) the relay extends the known subject's
//!   grant and the daemon stores it; past the grace it fails closed
//!   (`unavailable`, `service.grant_failed`) and the grant held keeps
//!   working (the relay still accepts heartbeats).
//!
//! Renewals: the Go grant endpoint allows 10 requests a minute per address
//! (not configurable), so each test runs its own relay and makes renewal
//! due only where it needs repeated renewals (a fixture `period_end` an
//! hour or seconds ahead bounds the grant's expiry under the renewal
//! margin of 9.6; the agent then renews about once a second). Waits are
//! for conditions or wall-clock instants, with deadlines.
//!
//! Not here: the core dump setting (a property of the daemon process, not
//! of an in-process test daemon); the desktop's deposit of grants on remote
//! daemons (unbuilt, 26.3). Skips, with a message, when the services
//! checkout, Go or the plugin tool is missing.

#![cfg(unix)]

mod exit6_common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use exit6_common::half_b::{
    GoProc, Supporter, fixture_key, go_relay, holding, now_ms, plugin_tool, skip, test_key,
    wait_channel, wait_for,
};
use hermitty_crypto::{KeyId, KeyStore};
use hermitty_grant::Service;
use hermitty_grant::testing::Claims;
use hermitty_session_proto::msg::{ControlMsg, HeartbeatResult, ServiceKind, ServiceState};
use hermitty_sessiond::testing::{TestConn, TestDaemon, TestOptions};

const W: Duration = Duration::from_secs(30);
/// Distinctive limit values (test data only; the product holds none).
const LIM_A: u64 = 4_861_193;
const LIM_B: u64 = 7_390_357;

struct Stack {
    sup: Supporter,
    relay: GoProc,
    tool: PathBuf,
    cred: String,
    key: serde_json::Value,
}

fn stack(
    test: &str,
    max_devices: serde_json::Value,
    period_end: Option<String>,
    extra: &[&str],
) -> Option<Stack> {
    let tool = match plugin_tool() {
        Ok(t) => t,
        Err(why) => {
            skip(test, &why);
            return None;
        }
    };
    let cred = test_key();
    let key = fixture_key(
        &cred,
        &serde_json::json!({ "relay.watches": LIM_A, "relay.pushes_day": LIM_B }),
        &max_devices,
        period_end.as_deref(),
    );
    let sup = match Supporter::start(&serde_json::json!([key.clone()])) {
        Ok(s) => s,
        Err(why) => {
            skip(test, &why);
            return None;
        }
    };
    let relay = match go_relay(&sup, extra) {
        Ok(r) => r,
        Err(why) => {
            skip(test, &why);
            return None;
        }
    };
    Some(Stack {
        sup,
        relay,
        tool,
        cred,
        key,
    })
}

fn daemon(s: &Stack) -> TestDaemon {
    let cfg = format!(
        r#"
[relay]
url = "{}"
interval = "1s"
deadline = "3s"
[notify]
default_rules = false
[[notify.channel]]
name = "svc"
kind = "test"
[[notify.rule]]
name = "svc"
events = ["service.*"]
channels = ["svc"]
"#,
        s.relay.url()
    );
    TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        helper: Some(s.tool.clone()),
        config_toml: cfg,
        ..TestOptions::default()
    })
    .expect("test daemon")
}

/// Answers the test received (their `Debug`), for the searches.
#[derive(Default)]
struct Seen(Vec<String>);

impl Seen {
    fn ask(&mut self, c: &TestConn, m: ControlMsg) -> ControlMsg {
        c.send(m);
        let a = c.expect("an answer", |m| {
            matches!(
                m,
                ControlMsg::Done
                    | ControlMsg::Error { .. }
                    | ControlMsg::ServiceStatusReply { .. }
                    | ControlMsg::RelayStatusReply(_)
                    | ControlMsg::GrantNeedsReply { .. }
                    | ControlMsg::DaemonInfoReply { .. }
            )
        });
        self.0.push(format!("{a:?}"));
        a
    }

    fn set(&mut self, c: &TestConn, s: &Stack) {
        let url = format!("http://{}@{}", s.cred, s.relay.addr);
        let a = self.ask(
            c,
            ControlMsg::ServiceSet {
                service: ServiceKind::Relay,
                url,
            },
        );
        assert_eq!(a, ControlMsg::Done, "ServiceSet");
    }

    /// `(state, grant expiry, reason)` of the relay service.
    fn status(&mut self, c: &TestConn) -> (ServiceState, Option<u64>, Option<String>) {
        match self.ask(
            c,
            ControlMsg::ServiceStatus {
                service: ServiceKind::Relay,
            },
        ) {
            ControlMsg::ServiceStatusReply {
                state,
                grant_exp_ms,
                reason,
                ..
            } => (state, grant_exp_ms, reason),
            m => panic!("{m:?}"),
        }
    }

    /// The last heartbeat, when enrolled.
    fn beat(&mut self, c: &TestConn) -> Option<HeartbeatResult> {
        match self.ask(c, ControlMsg::RelayStatus) {
            ControlMsg::RelayStatusReply(r) => r.enrollment.map(|e| e.last),
            m => panic!("{m:?}"),
        }
    }
}

fn daemon_id(td: &TestDaemon) -> KeyId {
    td.phase6()
        .and_then(|p| p.keys.clone())
        .expect("daemon keys")
        .current(true)
        .expect("daemon identity")
        .key_id()
}

fn store(td: &TestDaemon) -> std::sync::Arc<dyn KeyStore> {
    td.ports().key_store.clone().expect("key store")
}

/// The relay grant the daemon stores for its own subject.
fn stored_grant(td: &TestDaemon) -> Option<String> {
    let v = store(td)
        .get(
            &hermitty_sessiond::services::grant_service(),
            &hermitty_sessiond::services::grant_name(Service::Relay, &daemon_id(td)),
        )
        .ok()??;
    String::from_utf8(v).ok()
}

fn files_holding(root: &Path, needles: &[&[u8]]) -> Vec<(PathBuf, String)> {
    holding(root, needles)
}

fn period_end_in(ms: u64) -> String {
    hermitty_notify::format_rfc3339((now_ms() + ms) / 1000 * 1000)
}

#[test]
fn an_active_grant_enrols_and_no_limit_value_or_credential_reaches_the_client() {
    let Some(s) = stack("exit_grants active", serde_json::json!({}), None, &[]) else {
        return;
    };
    let td = daemon(&s);
    let admin = td.connect();
    let mut seen = Seen::default();
    seen.set(&admin, &s);
    // The grant is requested at once (none is held) and stored.
    let token = wait_for("the relay grant", W, || stored_grant(&td));
    let c = Claims::of_token(&token).expect("a grant");
    assert_eq!(c.sub, daemon_id(&td));
    assert_eq!(
        c.lim.get("relay.watches"),
        Some(&LIM_A),
        "values travel in grants"
    );
    wait_for("Ready", W, || {
        let (st, exp, _) = seen.status(&admin);
        (st == ServiceState::Ready && exp == Some(c.exp * 1000)).then_some(())
    });
    // The relay agent enrolled with the grant and heartbeats.
    wait_for("a heartbeat through the grant enrolment", W, || {
        matches!(seen.beat(&admin), Some(HeartbeatResult::Ok { .. })).then_some(())
    });
    seen.ask(&admin, ControlMsg::DaemonInfo);

    // The credential only in the key store.
    let held = store(&td)
        .get(
            &hermitty_sessiond::services::credential_service(),
            Service::Relay.as_str(),
        )
        .unwrap();
    assert_eq!(held.as_deref(), Some(s.cred.as_bytes()));
    let cred = s.cred.as_bytes();
    let a = LIM_A.to_string();
    let b = LIM_B.to_string();
    let needles: [&[u8]; 6] = [
        cred,
        a.as_bytes(),
        b.as_bytes(),
        b"TESTTIER",
        b"\"tier\"",
        b"\"level\"",
    ];
    let found = files_holding(&td.root, &needles);
    assert!(found.is_empty(), "client state holds {found:?}");
    for m in &seen.0 {
        let l = m.to_ascii_lowercase();
        assert!(
            !m.contains(&s.cred)
                && !m.contains(&a)
                && !m.contains(&b)
                && !l.contains("tier")
                && !l.contains("level"),
            "an answer carries a value: {m}"
        );
    }
    // Neither service keeps the credential in clear.
    for root in [&s.relay.dir.0, &s.sup.proc.dir.0] {
        let found = files_holding(root, &[cred]);
        assert!(found.is_empty(), "{found:?}");
    }
    let reqs = s.sup.requests();
    assert!(!reqs.is_empty(), "the relay asked the supporter service");
    assert!(reqs.iter().all(|r| !r.to_string().contains(&s.cred)));
}

#[test]
fn an_inactive_answer_ends_the_service_and_the_relay_lapses() {
    // The grant expires at the period end, 20 s ahead: renewal is due at
    // once and the relay lapses soon after the refusal.
    let end = period_end_in(20_000);
    let Some(s) = stack(
        "exit_grants inactive",
        serde_json::json!({}),
        Some(end),
        &[],
    ) else {
        return;
    };
    let td = daemon(&s);
    let admin = td.connect();
    let mut seen = Seen::default();
    seen.set(&admin, &s);
    let token = wait_for("the relay grant", W, || stored_grant(&td));
    let exp_ms = Claims::of_token(&token).unwrap().exp * 1000;
    wait_for("a heartbeat", W, || {
        matches!(seen.beat(&admin), Some(HeartbeatResult::Ok { .. })).then_some(())
    });
    // Support ends for the relay.
    let mut k = s.key.clone();
    k["services"]["relay"]["active"] = false.into();
    k["services"]["relay"]["reason"] = "TESTREASON support ended".into();
    s.sup.put_key(&k);
    let ev = wait_channel(&td.state_dir(), "svc", "service.ending", 1, W);
    assert!(ev[0].contains("\"service\":\"relay\""), "{ev:?}");
    let (st, exp, reason) = seen.status(&admin);
    assert_eq!(st, ServiceState::Ending);
    assert!(exp.is_some());
    let reason = reason.unwrap_or_default();
    // The code with the daemon's own text: the supporter service's free
    // text never reaches a client (threat model item 16).
    assert!(
        reason.contains("not_entitled") && !reason.contains("TESTREASON"),
        "{reason}"
    );
    assert!(
        exit6_common::half_b::holding(&td.state_dir(), &[b"TESTREASON".as_slice()]).is_empty(),
        "the supporter's reason reached the daemon's files (events included)"
    );
    // The held grant runs out: the relay answers `402 lapsed`.
    wait_for("the relay lapse", Duration::from_secs(60), || {
        match seen.beat(&admin) {
            Some(HeartbeatResult::Failed { message, .. })
                if now_ms() >= exp_ms && message.contains("lapsed") =>
            {
                Some(())
            }
            _ => None,
        }
    });
    assert!(of_type_count(&td, "service.ending") == 1, "one event");
}

fn of_type_count(td: &TestDaemon, ty: &str) -> usize {
    exit6_common::half_b::of_type(&td.state_dir(), "svc", ty).len()
}

#[test]
fn a_daemon_over_the_device_cap_is_refused_and_the_first_keeps_renewing() {
    let end = period_end_in(3_600_000);
    let Some(s) = stack(
        "exit_grants cap",
        serde_json::json!({ "daemon": 1 }),
        Some(end),
        &[],
    ) else {
        return;
    };
    let a = daemon(&s);
    let b = daemon(&s);
    let (ca, cb) = (a.connect(), b.connect());
    let mut seen = Seen::default();
    seen.set(&ca, &s);
    wait_for("the first daemon's grant", W, || stored_grant(&a));
    seen.set(&cb, &s);
    let ev = wait_channel(&b.state_dir(), "svc", "service.grant_failed", 1, W);
    assert!(ev[0].contains("limited"), "{ev:?}");
    let refused_at = now_ms();
    let (st, exp, reason) = seen.status(&cb);
    assert_eq!(st, ServiceState::Failed);
    assert_eq!(exp, None);
    // The code with the daemon's own text, not the service's words.
    let reason = reason.unwrap_or_default();
    assert!(
        reason.contains("limited") && !reason.contains("device limit"),
        "{reason}"
    );
    assert!(stored_grant(&b).is_none(), "the new subject holds nothing");
    // The earlier one renews after the refusal.
    wait_for("the first daemon renews", W, || {
        let t = stored_grant(&a)?;
        (Claims::of_token(&t)?.iat * 1000 >= refused_at).then_some(())
    });
    // Valid, due again within the renewal margin, with a credential.
    assert_eq!(seen.status(&ca).0, ServiceState::Renewing);
}

#[test]
fn an_outage_extends_known_grants_within_the_grace_then_fails_closed() {
    let end = period_end_in(3_600_000);
    let Some(s) = stack(
        "exit_grants outage",
        serde_json::json!({}),
        Some(end),
        &["--entitlement-grace", "3s"],
    ) else {
        return;
    };
    let td = daemon(&s);
    let admin = td.connect();
    let mut seen = Seen::default();
    seen.set(&admin, &s);
    wait_for("a heartbeat", W, || {
        matches!(seen.beat(&admin), Some(HeartbeatResult::Ok { .. })).then_some(())
    });
    let g0 = stored_grant(&td).expect("a grant");
    s.sup
        .set_faults(&serde_json::json!({ "status": 503, "delay_ms": 0, "malformed": false }));
    // Within the grace: the relay extends the known subject's grant and the
    // daemon stores the extension.
    wait_for("an extended grant", W, || {
        let log = std::fs::read_to_string(&s.relay.log).unwrap_or_default();
        let t = stored_grant(&td)?;
        (log.contains("grant extended during an entitlement outage") && t != g0).then_some(())
    });
    // Past it: fail closed.
    let ev = wait_channel(&td.state_dir(), "svc", "service.grant_failed", 1, W);
    assert!(ev[0].contains("unavailable"), "{ev:?}");
    let (st, exp, reason) = seen.status(&admin);
    assert!(
        reason.as_deref().unwrap_or("").contains("unavailable"),
        "{reason:?}"
    );
    assert!(exp.is_some_and(|e| e > now_ms()), "the held grant is valid");
    assert_ne!(st, ServiceState::Ending);
    // The held grant keeps working: heartbeats are still accepted.
    let after = now_ms();
    wait_for("a heartbeat after the failure", W, || {
        match seen.beat(&admin) {
            Some(HeartbeatResult::Ok { at_ms }) if at_ms > after => Some(()),
            _ => None,
        }
    });
}
