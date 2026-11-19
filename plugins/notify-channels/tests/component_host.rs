//! The committed component (`notify_channels.wasm`, built by `build.sh`)
//! in the real plugin host: the test kit installs it with the shipped
//! manifest at trust level Bundled, and the host's `NotifyKinds` (what
//! the daemon's and the GUI's rule engines call) validates and delivers
//! through the component's `notify-channel` export; its `net.fetch`
//! calls go through the host's real broker (patterns, resolver, private
//! address rule, the channel's `allow_private` exception) to the test
//! kit's scripted network. Nothing leaves the machine.

use std::path::Path;

use crabitty_core::plugins::{NotifyDelivery, PluginBridge};
use crabitty_plugin_api::TrustLevel;
use crabitty_plugin_notify_channels::KINDS;
use crabitty_plugin_notify_channels::kinds::matrix::txn_id;
use crabitty_plugin_testkit::Testkit;
use sha2::{Digest, Sha256};

const MANIFEST: &str = include_str!("../plugin.toml");
const EVENT: &str = "01JD3K7Q8W2N5X0V6B9C4M1R7T";

fn dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// The hash `build.sh` records: Cargo.toml, then every `src/**/*.rs` in
/// byte order of its path, each as path, NUL, contents.
fn sources_hash() -> String {
    fn walk(base: &Path, rel: &str, out: &mut Vec<String>) {
        for e in std::fs::read_dir(base.join(rel)).unwrap() {
            let e = e.unwrap();
            let name = format!("{rel}/{}", e.file_name().to_str().unwrap());
            if e.file_type().unwrap().is_dir() {
                walk(base, &name, out);
            } else if name.ends_with(".rs") {
                out.push(name);
            }
        }
    }
    let mut files = Vec::new();
    walk(dir(), "src", &mut files);
    files.sort();
    let mut h = Sha256::new();
    h.update(std::fs::read(dir().join("Cargo.toml")).unwrap());
    for f in files {
        h.update(f.as_bytes());
        h.update([0]);
        h.update(std::fs::read(dir().join(&f)).unwrap());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn the_committed_component_is_built_from_these_sources() {
    let recorded = std::fs::read_to_string(dir().join("notify_channels.sources")).unwrap();
    assert_eq!(
        recorded.trim(),
        sources_hash(),
        "notify_channels.wasm is stale: run plugins/notify-channels/build.sh"
    );
}

fn kit(resolve: &[(&str, &str)], respond: &[(&str, &[u8])]) -> Testkit {
    let mut b = Testkit::load(dir().join("notify_channels.wasm"))
        .manifest(MANIFEST)
        .trust(TrustLevel::Bundled)
        .grant_all();
    for (h, ip) in resolve {
        b = b.resolve(h, ip);
    }
    for (url, body) in respond {
        b = b.respond(url, 200, body, &[("Content-Type", "application/json")]);
    }
    b.start().expect("the host starts the component")
}

fn delivery(kind: &str, options: &str, secret: &str) -> NotifyDelivery {
    NotifyDelivery {
        event_id: EVENT.into(),
        channel: "ops".into(),
        kind: kind.into(),
        options_json: options.into(),
        secret: Some(secret.into()),
        text: "bell · deploy/make · prod1\nsee https://evil.example <b>x</b>".into(),
        envelope_json: format!(r#"{{"v":1,"id":"{EVENT}","type":"bell"}}"#),
        attempt: 1,
        allow_private_host: None,
        endpoint_grant: None,
    }
}

#[test]
fn kinds_validate_and_deliver_through_the_host_broker() {
    let mut kit = kit(&[], &[("https://ntfy.sh:443/", br#"{"id":"hostid1"}"#)]);
    let kinds = kit
        .host()
        .notify_kinds()
        .expect("the host serves channel kinds");
    let mut declared: Vec<String> = kinds.kinds().into_iter().map(|(k, _)| k).collect();
    declared.sort();
    let mut want: Vec<String> = KINDS.iter().map(|k| (*k).to_owned()).collect();
    want.sort();
    assert_eq!(declared, want);
    assert!(kinds.validate("ntfy", r#"{"topic":"alerts"}"#).is_ok());
    assert!(kinds.validate("ntfy", r#"{"topic":"bad topic"}"#).is_err());

    let secret = "tk_0123456789abcdefghijklmnopq";
    let r = kinds.deliver(delivery("ntfy", r#"{"topic":"alerts"}"#, secret));
    assert_eq!(r.unwrap(), Some("hostid1".to_owned()));
    let reqs = kit.fake.net.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1);
    let q = &reqs[0];
    assert_eq!(q.method, "POST");
    assert_eq!(q.url.to_url_string(), "https://ntfy.sh:443/");
    let auth = q
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .map(|(_, v)| v.as_str());
    assert_eq!(auth, Some(format!("Bearer {secret}").as_str()));
    let j: serde_json::Value = serde_json::from_slice(&q.body).unwrap();
    assert_eq!(j["topic"], "alerts");
    assert!(!j["message"].as_str().unwrap().contains("https://evil"));

    // A host the manifest does not grant: refused by the broker, not
    // retried, and the message names no secret.
    let e = kinds
        .deliver(delivery(
            "webhook",
            r#"{"url":"https://hooks.example.org/x"}"#,
            "0123456789abcdef-key",
        ))
        .unwrap_err();
    assert!(!e.retryable && e.message.contains("denied"), "{e:?}");
    assert!(!e.message.contains("0123456789abcdef-key"));
}

#[test]
fn the_channels_own_endpoint_is_admitted_for_its_call_only() {
    let mut kit = kit(
        &[("hooks.example.org", "93.184.216.34")],
        &[("https://hooks.example.org:443/x", b"{}")],
    );
    let kinds = kit.host().notify_kinds().unwrap();
    let opts = r#"{"url":"https://hooks.example.org/x"}"#;
    let with_token = r#"{"url":"https://hooks.example.org/x?token=t0k3n"}"#;
    let key = "0123456789abcdef-key";
    let e = kinds
        .deliver(delivery("webhook", with_token, key))
        .unwrap_err();
    assert!(!e.retryable && e.message.contains("denied"), "{e:?}");
    // The broker's denial names the origin, not the path or query.
    assert!(!e.message.contains("t0k3n"), "{e:?}");
    let mut d = delivery("webhook", opts, key);
    d.endpoint_grant = Some("net:https://hooks.example.org:443/*".into());
    assert!(kinds.deliver(d).is_ok());
    // Another endpoint's grant does not help, and the grant ends with the
    // call.
    let mut d = delivery("webhook", opts, key);
    d.endpoint_grant = Some("net:https://other.example.org:443/*".into());
    assert!(kinds.deliver(d).is_err());
    assert!(kinds.deliver(delivery("webhook", opts, key)).is_err());
}

#[test]
fn allow_private_admits_exactly_the_channels_host() {
    let opts = r#"{"homeserver":"https://matrix-client.matrix.org","room":"!r:m.org"}"#;
    let url = format!(
        "https://matrix-client.matrix.org:443/_matrix/client/v3/rooms/%21r%3Am.org/send/m.room.message/{}",
        txn_id(EVENT, "ops")
    );
    let mut kit = kit(
        &[("matrix-client.matrix.org", "10.1.2.3")],
        &[(url.as_str(), br#"{"event_id":"$e1:m.org"}"#)],
    );
    let kinds = kit.host().notify_kinds().unwrap();
    let token = "syt_bot_0123456789";
    let e = kinds.deliver(delivery("matrix", opts, token)).unwrap_err();
    assert!(!e.retryable && e.message.contains("private"), "{e:?}");
    let mut d = delivery("matrix", opts, token);
    d.allow_private_host = Some("matrix-client.matrix.org".into());
    assert_eq!(kinds.deliver(d).unwrap(), Some("$e1:m.org".to_owned()));
    let mut d = delivery("matrix", opts, token);
    d.allow_private_host = Some("other.example".into());
    assert!(kinds.deliver(d).is_err());
}
