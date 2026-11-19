//! The shipped manifest parses with the host's own parser and agrees
//! with the code: one `[[channel_kind]]` and one `onNotifyKind:` per kind,
//! every option a kind accepts declared (and nothing else), and the
//! fixed public endpoints covered by the `net:` grant.

use crabitty_plugin_api::manifest::HostKind;
use crabitty_plugin_api::{Capability, Manifest, PluginKind};
use crabitty_plugin_notify_channels::KINDS;

const MANIFEST: &str = include_str!("../plugin.toml");

fn manifest() -> Manifest {
    Manifest::parse(MANIFEST.as_bytes()).expect("the manifest parses")
}

#[test]
fn kinds_and_activation_match_the_code() {
    let m = manifest();
    assert_eq!(m.kind, PluginKind::Component);
    assert!(m.runs_in(HostKind::Daemon) && m.runs_in(HostKind::Gui));
    let ids: Vec<&str> = m.channel_kinds.iter().map(|k| k.id.as_str()).collect();
    assert_eq!(ids, KINDS);
    for k in KINDS {
        assert!(
            MANIFEST.contains(&format!("\"onNotifyKind:{k}\"")),
            "activation for {k}"
        );
    }
}

#[test]
fn declared_options_are_the_accepted_ones() {
    let m = manifest();
    for k in &m.channel_kinds {
        // Every declared option is accepted by `validate` (with the
        // required ones present, unknown keys would be refused).
        let mut opts = serde_json::Map::new();
        for o in &k.options {
            let v = match (k.id.as_str(), o.key.as_str()) {
                ("ntfy", "topic") => "alerts".into(),
                (_, "server") | (_, "homeserver") => "https://example.org".into(),
                ("pushover", "user") => "uQiRzpo4DXghDmr9QzzfQu27cmVRsG".into(),
                ("pushover", "device") => "phone".into(),
                ("matrix", "room") => "!a:example.org".into(),
                ("telegram", "chat_id") => "-100123".into(),
                ("webhook", "url") => "https://example.org/hook".into(),
                (_, "priority") => serde_json::json!(1),
                (kind, key) => panic!("no sample for {kind}.{key}"),
            };
            opts.insert(o.key.clone(), v);
        }
        let json = serde_json::Value::Object(opts).to_string();
        crabitty_plugin_notify_channels::validate(&k.id, &json)
            .unwrap_or_else(|e| panic!("{}: {e}", k.id));
        // Required options really are required.
        for o in k.options.iter().filter(|o| o.required) {
            let mut v: serde_json::Value = serde_json::from_str(&json).unwrap();
            v.as_object_mut().unwrap().remove(&o.key);
            assert!(
                crabitty_plugin_notify_channels::validate(&k.id, &v.to_string()).is_err(),
                "{}.{} is required",
                k.id,
                o.key
            );
        }
    }
}

#[test]
fn fixed_endpoints_are_granted() {
    let m = manifest();
    let patterns: Vec<String> = m
        .capabilities
        .iter()
        .filter_map(|c| match c {
            Capability::Net { patterns } => Some(patterns.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    let covered = |url: &str| {
        patterns.iter().any(|p| match p.strip_suffix('*') {
            Some(prefix) => url.starts_with(prefix),
            None => url == p,
        })
    };
    for url in [
        "https://ntfy.sh/",
        "https://api.pushover.net/1/messages.json",
        "https://matrix-client.matrix.org/_matrix/client/v3/rooms/x/send/m.room.message/t",
        "https://discord.com/api/webhooks/1/x?wait=true",
        "https://hooks.slack.com/services/T/B/x",
        "https://api.telegram.org/bot1:x/sendMessage",
    ] {
        assert!(covered(url), "{url} is not granted");
    }
}
