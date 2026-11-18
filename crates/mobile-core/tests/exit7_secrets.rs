//! Exit test E9, Rust half (`exit7_secrets`; mobile spec 20.4, 6.2, 6.3;
//! threats P1, P6, P16, P17): after a phone did what E1 to E4 do, its
//! secrets are only in the key store.
//!
//! The world: the Go fake entitlement server, the Go broker and the Go
//! relay (`fake` provider), all `--authorizer remote` against the fake; a
//! `TestDaemon` with its TLS listener, its broker link registered with
//! the tunnel grant and its relay enrolment (grants from a `TESTKEY-`
//! credential made for this run; its exchanges through the plugin tool's
//! `net-fetch` helper). The phone pairs with an invitation offering both
//! routes (the URI secret; the paired broker ticket; `K_notify`), attaches
//! directly and through the broker and types, sets the relay with the
//! credential, registers for push (its relay grant), and renews its
//! ticket.
//!
//! Then every secret the phone holds (every key-store value except the
//! push token, which is the provider's address and no secret of the
//! phone's) and the URI secret and the credential are searched for, raw
//! and in every base64, hex and zstd view, in: every file under the
//! phone's directories (state, cache), every `on_log` line, and
//! `diagnostics()`. None may appear. Positive controls: the key store
//! holds the classes the spec names (a `K_notify`, the ticket, the relay
//! grant, the credential), and the search finds a needle planted in a
//! scratch file.
//!
//! Not covered: `K_sync` (the phone does not join theme sync here; the
//! sync module's own tests keep it in the key store). The static half of
//! E9 (manifest, entitlements, backup exclusion) is
//! `scripts/phase7/static.sh`.

// `testing`: the fakes of 11.5 (`cargo test --all-features`, as `just test` runs).
#![cfg(all(target_os = "linux", feature = "testing"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod exit7_common;

use exit7_common::{
    Phone, SLOW, Search, Supporter, T, grant_and_deposit, invite, last_pane, session, skip,
    start_broker, start_relay, tls_daemon, until, wait, wait_registered, workspace_binary,
};
use hermitty_grant::Service;
use hermitty_mobile_core::testing::CoreEvent;
use hermitty_mobile_core::{
    AttachTarget, ConnState, DeviceRole, PushProvider, PushRegistration, PushState, RoutePref,
};
use hermitty_relay_client::encoding::{b64_decode, hex_decode};
use hermitty_session_proto::msg::{ControlMsg, HeartbeatResult, ServiceKind};

const TEST: &str = "exit7_secrets";

fn hex_bytes(s: &str) -> Option<Vec<u8>> {
    if s.len() < 32 || !s.len().is_multiple_of(2) || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// The needles of one secret string: its decoded bytes (hex or base64)
/// and its text, each when 16 bytes or longer; JSON is split into its
/// string leaves.
fn needles_of(s: &str, out: &mut Vec<Vec<u8>>) {
    let s = s.trim();
    if (s.starts_with('{') || s.starts_with('['))
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(s)
    {
        let mut stack = vec![v];
        while let Some(v) = stack.pop() {
            match v {
                serde_json::Value::String(t) => needles_of(&t, out),
                serde_json::Value::Array(a) => stack.extend(a),
                serde_json::Value::Object(o) => stack.extend(o.into_iter().map(|(_, v)| v)),
                _ => {}
            }
        }
        return;
    }
    if let Some(b) = hex_bytes(s) {
        out.push(b);
        return;
    }
    if let Some(b) = b64_decode(s).filter(|b| b.len() >= 16) {
        out.push(b);
    }
    if s.len() >= 16 {
        out.push(s.as_bytes().to_vec());
    }
}

#[test]
fn no_secret_leaves_the_key_store() {
    let tool = match workspace_binary(hermitty_brand::PLUGIN_TOOL_BINARY_NAME) {
        Ok(t) => t,
        Err(why) => {
            skip(TEST, &why);
            return;
        }
    };
    let services = Supporter::start().and_then(|s| {
        let b = start_broker(&s, false)?;
        let r = start_relay(&s, &[])?;
        Ok((s, b, r))
    });
    let (sup, broker, relay) = match services {
        Ok(x) => x,
        Err(why) => {
            skip(TEST, &why);
            return;
        }
    };
    let cfg = format!(
        "[services]\ntunnel = \"{b}\"\n\n[broker]\nenabled = true\nallow_plain_private = true\n\n\
         [relay]\nurl = \"{r}\"\ninterval = \"1s\"\ndeadline = \"3s\"\n",
        b = broker.url(),
        r = relay.url()
    );
    let td = tls_daemon(|o| {
        o.helper = Some(tool);
        o.broker_url = Some(broker.url());
        o.config_toml = cfg;
    });
    let admin = td.connect();
    grant_and_deposit(&admin, &broker, Service::Tunnel, &sup.key);
    wait_registered(&td, &broker);
    let relay_url = format!("http://{}@{}", sup.key, relay.addr);
    admin.send(ControlMsg::ServiceSet {
        service: ServiceKind::Relay,
        url: relay_url.clone(),
    });
    assert_eq!(
        admin.expect("Done", |m| matches!(
            m,
            ControlMsg::Done | ControlMsg::Error { .. }
        )),
        ControlMsg::Done
    );
    exit7_common::until_some("the relay enrolment", SLOW, || {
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

    // E1 to E4 on one phone.
    session(&admin, "secrets");
    let pane = last_pane(&td);
    let inv = invite(&admin, DeviceRole::ReadWrite, true, true, false);
    let phone = Phone::new("e9 phone");
    let host = phone.pair(&inv.uri);
    assert!(host.hosted && !host.endpoints.is_empty());
    let id = wait(phone.core.sessions(host.id.clone()))
        .unwrap()
        .into_iter()
        .find(|s| s.name == "secrets")
        .unwrap()
        .id;
    for pref in [RoutePref::DirectOnly, RoutePref::HostedOnly] {
        phone.core.set_route_pref(host.id.clone(), pref).unwrap();
        let (t, _) = phone
            .attach(&host.id, AttachTarget::Existing { id: id.clone() }, false)
            .expect("attached");
        until("live", SLOW, || matches!(t.state(), ConnState::Live { .. }));
        td.scripts().output(pane, b"ready\r\n");
        until("on screen", T, || t.visible_text().contains("ready"));
        t.text("typed".into());
        t.detach();
    }
    phone
        .core
        .set_route_pref(host.id.clone(), RoutePref::Auto)
        .unwrap();
    wait(phone.core.set_relay_url(Some(relay_url.clone()))).expect("relay URL");
    let mut settings = phone.core.settings();
    settings.push_enabled = true;
    phone.core.update_settings(settings).expect("settings");
    wait(phone.core.push_register(PushRegistration {
        provider: PushProvider::Fake,
        token: format!("fake:{}", phone.device_key_id()),
    }))
    .expect("push registration");
    until("push On", SLOW, || {
        phone.core.host(host.id.clone()).map(|h| h.push) == Some(PushState::On)
    });
    let _ = wait(phone.core.renew_tickets());
    let _ = wait(phone.core.missed_alerts());
    phone.core.on_background();
    phone.core.on_foreground();

    // The secrets: the key store's values (positive control: each class
    // of the spec is there), the URI secret, the credential.
    let entries = phone.store.entries();
    let names: Vec<String> = entries.iter().map(|(s, n, _)| format!("{s}/{n}")).collect();
    let has = |f: &dyn Fn(&str) -> bool| names.iter().any(|n| f(&n.to_ascii_lowercase()));
    assert!(has(&|n| n.contains("pair-")), "a K_notify: {names:?}");
    assert!(has(&|n| n.contains("ticket")), "the ticket: {names:?}");
    assert!(has(&|n| n.contains("grant")), "the relay grant: {names:?}");
    assert!(
        entries.iter().any(|(_, _, v)| v.contains(&sup.key)),
        "the credential is in the key store: {names:?}"
    );
    let mut needles = Vec::new();
    for (_, n, v) in &entries {
        if n == "registration" {
            continue;
        }
        needles_of(v, &mut needles);
    }
    needles.push(inv.secret.to_vec());
    needles.push(sup.key.as_bytes().to_vec());
    needles.sort();
    needles.dedup();
    assert!(needles.len() >= 5, "{} needles", needles.len());
    let search = Search::new(&needles);
    // Positive control.
    let mut planted = b"x".to_vec();
    planted.extend_from_slice(&needles[0]);
    assert!(!search.scan(&planted, "control").is_empty());
    assert!(hex_decode::<16>(&host.id).is_some());

    let mut hits = Vec::new();
    for (p, bytes) in phone.files() {
        hits.extend(search.scan(&bytes, &p.display().to_string()));
    }
    for e in phone.events.0.snapshot() {
        if let CoreEvent::Log(_, line) = e {
            hits.extend(search.scan(line.as_bytes(), "on_log"));
        }
    }
    let diag = phone.core.diagnostics();
    assert!(!diag.is_empty());
    hits.extend(search.scan(diag.as_bytes(), "diagnostics"));
    assert!(
        !diag.contains(&sup.key) && !diag.contains(&inv.uri),
        "diagnostics: {diag}"
    );
    assert!(hits.is_empty(), "secrets outside the key store: {hits:#?}");
}
