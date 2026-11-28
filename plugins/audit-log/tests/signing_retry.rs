//! Signing when the keyring comes back: the service tries the keyring
//! again on its timer, and when it answers writes a `key` record and signs
//! its checkpoints from then on. The person is told once a run that
//! signing is unavailable.

mod common;

use std::time::Duration;

use common::*;
use crabitty_plugin_audit_log::chain::Signer;
use crabitty_plugin_audit_log::keys::{ANCHOR_V2_NAME, KEY_NAME};
use crabitty_plugin_audit_log::record::Val;
use crabitty_plugin_audit_log::service::Service;
use crabitty_plugin_audit_log::verify::{self, Options};
use crabitty_plugin_audit_log::wit::{self, Event};

fn one_command(line: &str) -> Vec<u8> {
    wit::encode_batch(&[Event::CommandFinished(wit::Command {
        pane: 1,
        command_line: Some(line.into()),
        exit_code: Some(0),
        ..Default::default()
    })])
}

const TOLD: &str = "cannot sign its records";

#[test]
fn keyring_back_mid_session_resumes_signing() {
    let dir = temp_dir("retry");
    let mut host = FakeHost {
        keyring_down: true,
        ..FakeHost::default()
    };
    let mut svc = Service::new(&dir).with_key_retry(Duration::ZERO);
    svc.handle(&mut host, "guest.activate", &activation());
    assert!(host.called_with("ui.set-status", "Audit not signed"));
    svc.handle(&mut host, "guest.on-events", &one_command("before"));
    // Still down: nothing changes, and nobody is told twice.
    svc.handle(&mut host, "guest.on-timer", &[]);
    assert!(svc.recorder().unwrap().unsigned_reason().is_some());
    // The keyring is back.
    host.keyring_down = false;
    svc.handle(&mut host, "guest.on-timer", &[]);
    assert_eq!(svc.recorder().unwrap().unsigned_reason(), None);
    // Back to the normal status of a host that passes no output.
    assert!(host.called_with("ui.set-status", "Audit: commands only"));
    svc.handle(&mut host, "guest.on-events", &one_command("after"));
    // Switched off and on again in the same run: not told again.
    svc.handle(&mut host, "guest.deactivate", &[]);
    host.keyring_down = true;
    svc.handle(&mut host, "guest.activate", &activation());
    svc.handle(&mut host, "guest.deactivate", &[]);
    let told = host
        .calls
        .iter()
        .filter(|(n, a)| n == "ui.notify" && a.windows(TOLD.len()).any(|w| w == TOLD.as_bytes()))
        .count();
    assert_eq!(told, 1, "told once a run");

    let seed = host.secrets[KEY_NAME].strip_prefix("ed25519:").unwrap();
    let key = Signer::from_seed(&crabitty_plugin_audit_log::chain::unhex::<32>(seed).unwrap());
    let rs = chain_records(&dir.join("log2"));
    let at = |kind: &str| rs.iter().position(|r| r.kind == kind).unwrap();
    let k = &rs[at("key")];
    assert_eq!(k.get("previous"), Some(&Val::Null));
    assert_eq!(k.str("current"), Some(key.public_hex().as_str()));
    // Before the key record nothing is signed; right after it a signed
    // checkpoint; the command after it is covered by a signed checkpoint.
    let before = &rs[..at("key")];
    assert!(before.iter().all(|r| r.str("sig").is_none()));
    assert!(
        before
            .iter()
            .any(|r| r.kind == "gap" && r.str("reason") == Some("signing-unavailable"))
    );
    let next = &rs[at("key") + 1];
    assert_eq!(next.kind, "checkpoint");
    assert!(next.str("sig").is_some());
    let after_cmd = rs
        .iter()
        .position(|r| r.str("command") == Some("after"))
        .unwrap();
    assert!(
        rs[after_cmd..]
            .iter()
            .any(|r| r.kind == "checkpoint" && r.str("sig").is_some())
    );
    assert!(host.secrets.contains_key(ANCHOR_V2_NAME));
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    let p = rep.primary();
    assert!(rep.ok() && p.signed > 0 && p.unsigned > 0, "{rep}");
    assert_eq!(p.key, Some(key.public_hex()));
    let _ = std::fs::remove_dir_all(&dir);
}
