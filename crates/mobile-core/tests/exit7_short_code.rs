//! Exit test E3, `exit7_short_code` (mobile spec 20.4, 5.3 item 3; threat
//! P8): short-code pairing with the real phone core against the real
//! daemon over loopback TLS.
//! - `pair_check(endpoint, code)` returns the daemon key's id and
//!   fingerprint as the daemon presented them, and sends nothing: the
//!   registry has no device and the daemon's access log has no `pair`
//!   record;
//! - `pair_confirmed` with a wrong key id (the user compared and the
//!   fingerprint did not match, or a man in the middle presented another
//!   key) fails before any proof: no device, no `pair` record, and the
//!   invitation is still unused;
//! - `pair_confirmed` with the key id `pair_check` returned pairs (one
//!   `pair` record, the device in the registry with its role).
//!
//! The endpoint is typed as a host name (`localhost:<port>`, 7.2), as a
//! user types it.

// `testing`: the fakes of 11.5 (`cargo test --all-features`, as `just test` runs).
#![cfg(all(target_os = "linux", feature = "testing"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod exit7_common;

use std::time::Duration;

use crabitty_mobile_core::{CoreError, DeviceRole, fingerprint_of};
use crabitty_sessiond::testing::TestDaemon;
use exit7_common::{Phone, T, invite, tls_daemon, until, wait};

/// The access log's lines whose action is `pair`.
fn pair_records(td: &TestDaemon) -> usize {
    let dir = td.state_dir().join("sessiond");
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("access.log") {
                continue;
            }
            for l in std::fs::read_to_string(e.path())
                .unwrap_or_default()
                .lines()
            {
                let v: serde_json::Value = serde_json::from_str(l).unwrap_or_default();
                if v["access"]["action"] == "pair" {
                    n += 1;
                }
            }
        }
    }
    n
}

#[test]
fn the_fingerprint_comes_first_a_wrong_key_sends_no_proof_and_the_right_one_pairs() {
    let td = tls_daemon(|_| {});
    let admin = td.connect();
    let inv = invite(&admin, DeviceRole::ReadOnly, true, false, false);
    let (prefix, secret16) = crabitty_pairing::short_form(&inv.inv_id, &inv.secret);
    let code = crabitty_pairing::short_code_encode(prefix, &secret16);
    let endpoint = format!("localhost:{}", td.tls_addr().expect("listener").port());
    let daemon = td.tls_key().expect("the listener's key");
    let reg = td.device_service().expect("registry");
    let phone = Phone::new("e3 phone");
    let me = {
        phone.core.device_fingerprint().expect("device key");
        phone.signer.device().key_id()
    };
    // A first record would show the log works: the daemon writes its own
    // records (none for a pair yet).
    assert_eq!(pair_records(&td), 0);

    // Step 1: the fingerprint to compare; nothing sent.
    let check = wait(phone.core.pair_check(endpoint.clone(), code.clone())).expect("checked");
    assert_eq!(check.key_id, daemon.key_id().hex());
    assert_eq!(
        check.fingerprint,
        fingerprint_of(check.key_id.clone()).unwrap()
    );
    assert!(check.fingerprint.starts_with("SHA256:"));
    assert!(
        reg.registry().lookup(&me).is_none(),
        "no device after the check"
    );
    assert!(phone.core.hosts().is_empty());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(pair_records(&td), 0, "no pair record after the check");

    // Step 2 with a key the user did not see: refused before any proof.
    let wrong = crabitty_crypto::Identity::generate()
        .unwrap()
        .key_id()
        .hex();
    let r = wait(
        phone
            .core
            .pair_confirmed(endpoint.clone(), code.clone(), wrong.clone()),
    );
    assert!(
        matches!(
            r,
            Err(CoreError::KeyChanged { .. }
                | CoreError::Refused { .. }
                | CoreError::Invalid { .. }
                | CoreError::Unreachable { .. })
        ),
        "a wrong key id is refused: {r:?}"
    );
    assert!(reg.registry().lookup(&me).is_none(), "no device");
    assert!(phone.core.hosts().is_empty());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(pair_records(&td), 0, "no proof reached the daemon");

    // Step 2 with the key the check returned: paired, with the same
    // (still unused) invitation.
    let host = wait(
        phone
            .core
            .pair_confirmed(endpoint.clone(), code, check.key_id.clone()),
    )
    .expect("paired after the comparison");
    assert_eq!(host.id, check.key_id);
    assert_eq!(host.fingerprint, check.fingerprint);
    assert_eq!(host.role, DeviceRole::ReadOnly);
    assert_eq!(host.endpoints, vec![endpoint]);
    let r = reg.registry();
    assert_eq!(r.lookup(&me).expect("registered").name, "e3 phone");
    until("one pair record", T, || pair_records(&td) == 1);
}

#[test]
fn a_wrong_code_is_refused_and_pairs_nothing() {
    let td = tls_daemon(|_| {});
    let admin = td.connect();
    let inv = invite(&admin, DeviceRole::ReadWrite, true, false, false);
    let (prefix, _) = crabitty_pairing::short_form(&inv.inv_id, &inv.secret);
    let code = crabitty_pairing::short_code_encode(prefix, &[0x11; 16]);
    let endpoint = td.tls_addr().expect("listener").to_string();
    let phone = Phone::new("e3 wrong code");
    let check = wait(phone.core.pair_check(endpoint.clone(), code.clone())).expect("checked");
    let r = wait(phone.core.pair_confirmed(endpoint, code, check.key_id));
    assert!(r.is_err(), "{r:?}");
    assert!(phone.core.hosts().is_empty());
    assert!(
        td.device_service()
            .unwrap()
            .registry()
            .lookup(&phone.signer.device().key_id())
            .is_none()
    );
}
