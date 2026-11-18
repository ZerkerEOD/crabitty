//! Exit test 10, `exit_managed_rules` (supporter-services spec 23.5 and
//! 12; EXIT6): a desktop (an admin device paired over real TLS with the
//! host's registry) pushes its notification rules to a host (a real
//! `TestDaemon` with its event bus and `test` channels) with
//! `ManagedApply`:
//! - the answer lists the channel secrets the host is missing (only the
//!   name travels; the secret never does);
//! - an event on the host is delivered through a managed rule;
//! - a host rule of the same name wins over the managed one;
//! - scalars (owner question 42, the spec's default): a scalar the host
//!   sets explicitly wins; a managed scalar fills one the host left unset;
//! - the document is stored privately and every apply is an access-log
//!   record with its SHA-256;
//! - a read-write device may not push rules; an empty document removes
//!   them;
//! - a host with `notify.accept_managed = false` refuses.

#![cfg(unix)]

mod exit6_common;

use std::time::Duration;

use exit6_common::half_b::{channel_lines, of_type, wait_channel};
use exit6_common::{Net, fresh_device, invite, pair_by_uri, relaxed, session, wait_until};
use hermitty_session_proto::msg::{ControlMsg, DeviceRole, ErrorCode, SessionTarget};
use hermitty_sessiond::testing::{TestDaemon, TestOptions};

/// The host's own `[notify]`: a `test` channel and a rule named `shared`
/// for bells; a `witness` rule that shows every `osc.notify` event was
/// raised (the positive control for "the host's `shared` wins");
/// `long_command` set explicitly.
const HOST: &str = r#"
notify.default_rules = false
notify.long_command = "11s"
[[notify.channel]]
name = "host"
kind = "test"
[[notify.rule]]
name = "shared"
events = ["bell"]
channels = ["host"]
[[notify.channel]]
name = "witness"
kind = "test"
[[notify.rule]]
name = "witness"
events = ["osc.notify"]
channels = ["witness"]
"#;

/// The desktop's rules: a managed `test` channel, a rule for bells to it,
/// a rule named like the host's (`shared`, for `osc.notify`: ignored), a
/// channel that names a secret the host lacks, and two scalars.
const DOC: &str = r#"
[notify]
long_command = "99s"
log_text = true
[[notify.channel]]
name = "managed"
kind = "test"
[[notify.channel]]
name = "pager"
kind = "slack"
secret = "EXIT6B_PAGER_TOKEN"
[[notify.rule]]
name = "m-bell"
events = ["bell"]
channels = ["managed"]
[[notify.rule]]
name = "shared"
events = ["osc.notify"]
channels = ["managed"]
"#;

fn host(extra: &str) -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        tls_listen: Some("127.0.0.1:0".parse().expect("address")),
        net_limits: Some(relaxed()),
        config_toml: format!("{extra}{HOST}"),
        ..TestOptions::default()
    })
    .expect("host daemon")
}

/// A device paired with `role`, past its hello.
fn device(td: &TestDaemon, role: DeviceRole) -> Net {
    let admin = td.connect();
    let (n, r) = pair_by_uri(td, &invite(&admin, role), &fresh_device());
    assert_eq!(r, role);
    n
}

fn apply(n: &mut Net, doc: &str) -> ControlMsg {
    n.control(ControlMsg::ManagedApply { doc: doc.into() });
    n.expect("ManagedApplied or Error", |m| {
        matches!(
            m,
            ControlMsg::ManagedApplied { .. } | ControlMsg::Error { .. }
        )
    })
}

fn managed_file(td: &TestDaemon) -> std::path::PathBuf {
    td.state_dir()
        .join("sessiond")
        .join(hermitty_sessiond::managed::MANAGED_FILE)
}

#[test]
fn a_desktop_pushes_rules_and_the_host_keeps_its_own() {
    let td = host("");
    let admin = td.connect();
    let sid = session(&admin, "managed");
    let pane = *td.scripts().started().last().expect("a pane");

    // A read-write device may not push rules (admin only, 6.4).
    let mut rw = device(&td, DeviceRole::ReadWrite);
    match apply(&mut rw, DOC) {
        ControlMsg::Error { code, .. } => assert_eq!(code, ErrorCode::Forbidden),
        m => panic!("{m:?}"),
    }
    assert!(!managed_file(&td).exists());

    // The admin desktop pushes them over TLS.
    let mut desk = device(&td, DeviceRole::Admin);
    match apply(&mut desk, DOC) {
        ControlMsg::ManagedApplied { missing_secrets } => {
            assert_eq!(missing_secrets, vec!["EXIT6B_PAGER_TOKEN".to_owned()]);
        }
        m => panic!("{m:?}"),
    }
    // Stored privately, as sent (12).
    let f = managed_file(&td);
    let meta = std::fs::metadata(&f).expect("managed-notify.toml");
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o777,
        0o600
    );
    assert!(std::fs::read_to_string(&f).unwrap().contains("m-bell"));

    // Scalars: the host's explicit `long_command` wins, the managed
    // `log_text` fills the unset one (owner question 42's default).
    let managed = td
        .phase6()
        .and_then(|p| p.managed.clone())
        .expect("managed rules");
    let eff = managed.effective();
    assert_eq!(
        eff.long_command.as_std(),
        Duration::from_secs(11),
        "{eff:?}"
    );
    assert!(eff.log_text, "{eff:?}");

    // An event on the host: a bell reaches the managed channel through
    // `m-bell` and the host's channel through its own `shared`.
    desk.attach(SessionTarget::Id(sid));
    td.scripts().output(pane, b"\x1b]9;exit6b managed\x07");
    td.scripts().output(pane, b"\x07");
    let state = td.state_dir();
    wait_channel(&state, "managed", "bell", 1, Duration::from_secs(10));
    wait_channel(&state, "host", "bell", 1, Duration::from_secs(10));
    // The managed `shared` (osc.notify) is left out: the host's rule of
    // that name wins. The notification was raised (the host's `witness`
    // rule delivered it), before the bell.
    wait_channel(&state, "witness", "osc.notify", 1, Duration::from_secs(10));
    assert!(
        of_type(&state, "managed", "osc.notify").is_empty(),
        "{:#?}",
        channel_lines(&state, "managed")
    );
    assert!(of_type(&state, "host", "osc.notify").is_empty());

    // The access log records each apply with the document's SHA-256.
    let hash: String = hermitty_crypto::sha256(DOC.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert!(
        wait_until(|| exit6_common::half_b::holding(&state, &[hash.as_bytes()])
            .iter()
            .any(|(p, _)| p
                .file_name()
                .is_some_and(|n| n.to_string_lossy().contains("access")))),
        "a managed_apply record with sha256 {hash}"
    );

    // An empty document removes them.
    match apply(&mut desk, "") {
        ControlMsg::ManagedApplied { missing_secrets } => assert!(missing_secrets.is_empty()),
        m => panic!("{m:?}"),
    }
    assert!(!managed_file(&td).exists());
    // (A fresh pane: a pane's bells are coalesced.)
    let before = of_type(&state, "managed", "bell").len();
    let sid2 = session(&admin, "managed-2");
    let pane2 = *td.scripts().started().last().expect("a pane");
    let mut viewer = device(&td, DeviceRole::ReadOnly);
    viewer.attach(SessionTarget::Id(sid2));
    td.scripts().output(pane2, b"\x07");
    wait_channel(&state, "host", "bell", 2, Duration::from_secs(10));
    assert_eq!(of_type(&state, "managed", "bell").len(), before);
}

#[test]
fn a_host_that_refuses_managed_rules_keeps_its_own() {
    let td = host("notify.accept_managed = false\n");
    let mut desk = device(&td, DeviceRole::Admin);
    match apply(&mut desk, DOC) {
        ControlMsg::Error { message, .. } => {
            assert!(message.contains("accept_managed"), "{message}");
        }
        m => panic!("{m:?}"),
    }
    assert!(!managed_file(&td).exists());
    // Removing is always allowed (and there is nothing to remove).
    assert!(matches!(
        apply(&mut desk, ""),
        ControlMsg::ManagedApplied { .. }
    ));
    // A document that is invalid is refused whole, with its diagnostics.
    let td2 = host("");
    let mut d2 = device(&td2, DeviceRole::Admin);
    match apply(
        &mut d2,
        "[notify]\naccept_managed = true\n[[notify.rule]]\nname = \"x\"\nevents = [\"bell\"]\nchannels = [\"nowhere\"]\n",
    ) {
        ControlMsg::Error { code, .. } => assert_eq!(code, ErrorCode::Invalid),
        m => panic!("{m:?}"),
    }
    assert!(!managed_file(&td2).exists());
}
