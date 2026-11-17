//! The shipped manifest parses with the host's own parser and agrees with
//! the code: one `[[channel_kind]]` `email` whose declared options are
//! the ones `validate` accepts.

use hermitty_plugin_api::manifest::HostKind;
use hermitty_plugin_api::{Capability, Manifest, PluginKind};
use hermitty_plugin_notify_email::{KIND, service};

const MANIFEST: &str = include_str!("../plugin.toml");

#[test]
fn the_manifest_declares_the_email_kind() {
    let m = Manifest::parse(MANIFEST.as_bytes()).expect("the manifest parses");
    assert_eq!(m.kind, PluginKind::Service);
    assert!(m.runs_in(HostKind::Daemon) && m.runs_in(HostKind::Gui));
    assert_eq!(m.channel_kinds.len(), 1);
    let k = &m.channel_kinds[0];
    assert_eq!(k.id, KIND);
    assert!(MANIFEST.contains("\"onNotifyKind:email\""));
    let mut opts = serde_json::Map::new();
    for o in &k.options {
        let v = match o.key.as_str() {
            "host" => "smtp.example.org".into(),
            "port" => serde_json::json!(587),
            "tls" => "starttls".into(),
            "from" => "a@example.org".into(),
            "to" => serde_json::json!(["b@example.org"]),
            "username" => "a@example.org".into(),
            "helo" => "host.example.org".into(),
            other => panic!("no sample for {other}"),
        };
        opts.insert(o.key.clone(), v);
    }
    let json = serde_json::Value::Object(opts).to_string();
    service::validate(KIND, &json).unwrap();
    for o in k.options.iter().filter(|o| o.required) {
        let mut v: serde_json::Value = serde_json::from_str(&json).unwrap();
        v.as_object_mut().unwrap().remove(&o.key);
        assert!(
            service::validate(KIND, &v.to_string()).is_err(),
            "{}",
            o.key
        );
    }
    let tls = k.options.iter().find(|o| o.key == "tls").unwrap();
    assert_eq!(tls.choices, ["starttls", "implicit"]);
    assert!(
        m.capabilities
            .iter()
            .all(|c| matches!(c, Capability::NetConnect { .. })),
        "only net.connect"
    );
}
