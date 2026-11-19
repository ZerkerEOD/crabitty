//! Tests of [`crabitty_notify::endpoint`] (shared with the GUI) that need
//! the plugin host's grammar: its grants admit exactly the channel's
//! endpoint in the broker's own terms, and its private-address rule is the
//! broker's.

use std::net::IpAddr;

use crabitty_notify::endpoint::*;
use crabitty_plugin_api::Capability;
use crabitty_plugin_host::net::{Pattern, Url};
use serde_json::Value;

/// The table shared with the bundled plugins' tests.
const TABLES: [&str; 2] = [
    include_str!("../../../../plugins/notify-channels/tests/endpoint_hosts.json"),
    include_str!("../../../../plugins/notify-email/tests/endpoint_hosts.json"),
];

#[test]
fn the_shared_tables_agree() {
    let mut cases: Vec<Value> = Vec::new();
    for t in TABLES {
        let more: Vec<Value> = serde_json::from_str(t).expect("the table parses");
        assert!(more.len() >= 10);
        cases.extend(more);
    }
    for c in &cases {
        let kind = c["kind"].as_str().unwrap();
        let options = c["options"].to_string();
        let want = c["host"].as_str();
        assert_eq!(
            channel_endpoint_host(kind, &options).as_deref(),
            want,
            "{kind} {options}"
        );
        let want_port = c.get("port").and_then(Value::as_u64);
        assert_eq!(
            channel_endpoint(kind, &options).map(|e| u64::from(e.port)),
            want_port,
            "port of {kind} {options}"
        );
    }
}

fn grant(kind: &str, options: &str, allow_private: bool) -> Option<String> {
    DeliveryEndpoint::for_channel(kind, options, allow_private)
        .grant
        .map(|e| e.capability())
}

#[test]
fn allow_private_host_only_when_set() {
    let o = r#"{"topic":"a","server":"https://NTFY.lan:8080/base"}"#;
    let on = DeliveryEndpoint::for_channel("ntfy", o, true);
    assert_eq!(on.allow_private_host.as_deref(), Some("ntfy.lan"));
    let off = DeliveryEndpoint::for_channel("ntfy", o, false);
    assert_eq!(off.allow_private_host, None);
    assert_eq!(
        DeliveryEndpoint::for_channel("slack", "{}", true),
        DeliveryEndpoint::default()
    );
    let mail = r#"{"host":"Mail.LAN","from":"a@b","to":"c@d"}"#;
    assert_eq!(
        DeliveryEndpoint::for_channel(EMAIL_KIND, mail, true)
            .allow_private_host
            .as_deref(),
        Some("mail.lan")
    );
    assert_eq!(
        DeliveryEndpoint::for_channel(EMAIL_KIND, mail, false).allow_private_host,
        None
    );
}

#[test]
fn grants_name_exactly_one_endpoint() {
    let cases = [
        (
            "ntfy",
            r#"{"server":"https://ntfy.example.org"}"#,
            false,
            "net:https://ntfy.example.org:443/*",
        ),
        (
            "gotify",
            r#"{"server":"https://Push.Example.org:8443/g/"}"#,
            false,
            "net:https://push.example.org:8443/*",
        ),
        (
            "matrix",
            r#"{"homeserver":"https://[2001:db9::1]:8448"}"#,
            false,
            "net:https://[2001:db9::1]:8448/*",
        ),
        (
            "webhook",
            r#"{"url":"https://hooks.example.org/x?token=abc"}"#,
            false,
            "net:https://hooks.example.org:443/*",
        ),
        (
            "webhook",
            r#"{"url":"http://10.0.0.5:8080/hook"}"#,
            true,
            "net:http://10.0.0.5:8080/*",
        ),
        (
            "ntfy",
            r#"{"server":"https://ntfy.lan"}"#,
            true,
            "net:https://ntfy.lan:443/*",
        ),
        (
            EMAIL_KIND,
            r#"{"host":"smtp.example.org"}"#,
            false,
            "net.connect:smtp.example.org:587",
        ),
        (
            EMAIL_KIND,
            r#"{"host":"smtp.example.org","tls":"implicit"}"#,
            false,
            "net.connect:smtp.example.org:465",
        ),
        (
            EMAIL_KIND,
            r#"{"host":"smtp.example.org","port":"2525"}"#,
            false,
            "net.connect:smtp.example.org:2525",
        ),
        (
            EMAIL_KIND,
            r#"{"host":"192.168.1.2","port":25}"#,
            true,
            "net.connect:192.168.1.2:25",
        ),
    ];
    for (kind, o, private, want) in cases {
        let got = grant(kind, o, private);
        assert_eq!(got.as_deref(), Some(want), "{kind} {o}");
        // The host's own parser reads it as one exact grant.
        assert!(Capability::parse(want).is_ok(), "{want}");
    }
}

#[test]
fn a_net_grant_admits_its_origin_only() {
    let g = grant(
        "gotify",
        r#"{"server":"https://push.example.org:8443/g"}"#,
        false,
    )
    .unwrap();
    let p = Pattern::parse(g.strip_prefix("net:").unwrap()).unwrap();
    let ok = |u: &str| p.matches(&Url::parse(u).unwrap());
    assert!(ok("https://push.example.org:8443/g/message"));
    assert!(ok("https://PUSH.example.org:8443/other?x"));
    assert!(!ok("https://push.example.org/g/message"));
    assert!(!ok("http://push.example.org:8443/g/message"));
    assert!(!ok("https://evil.push.example.org:8443/"));
    assert!(!ok("https://push.example.org.evil:8443/"));
    // Not a literal pattern: special addresses stay refused.
    assert!(!p.names_host_literally());
}

#[test]
fn a_connect_grant_admits_its_target_only() {
    let g = grant(
        EMAIL_KIND,
        r#"{"host":"smtp.example.org","port":2525}"#,
        false,
    )
    .unwrap();
    let c = Capability::parse(&g).unwrap();
    assert!(c.admits_connect("smtp.example.org", 2525));
    assert!(c.admits_connect("SMTP.example.org", 2525));
    assert!(!c.admits_connect("smtp.example.org", 25));
    assert!(!c.admits_connect("example.org", 2525));
}

#[test]
fn refused_for_malformed_or_odd_input() {
    for (kind, o) in [
        ("ntfy", "{}"),
        ("ntfy", "not json"),
        ("ntfy", "[1]"),
        ("ntfy", r#"{"server":""}"#),
        ("ntfy", r#"{"server":7}"#),
        ("ntfy", r#"{"server":7,"url":"https://a.example"}"#),
        ("webhook", r#"{"url":"https://user:pw@hooks.example.org/"}"#),
        ("webhook", r#"{"url":"https://@hooks.example.org/"}"#),
        ("webhook", r#"{"url":"https:///x"}"#),
        ("webhook", r#"{"url":"https://:443/x"}"#),
        ("webhook", r#"{"url":"https://h.example:0/"}"#),
        ("webhook", r#"{"url":"https://h.example:65536/"}"#),
        ("webhook", r#"{"url":"https://h.example:+443/"}"#),
        ("webhook", r#"{"url":"https://h.example:/"}"#),
        ("webhook", r#"{"url":"https://*.example.org/"}"#),
        ("webhook", r#"{"url":"https://h.example/#f"}"#),
        ("webhook", r#"{"url":"https://h.example\\@evil/"}"#),
        ("webhook", r#"{"url":"https://h .example/"}"#),
        ("webhook", r#"{"url":"https://hé.example/"}"#),
        ("webhook", r#"{"url":"ftp://h.example/"}"#),
        ("webhook", r#"{"url":"h.example/x"}"#),
        ("webhook", r#"{"url":"https://[zz]/"}"#),
        ("webhook", r#"{"url":"https://[::1/"}"#),
        ("webhook", r#"{"url":"https://-h.example/"}"#),
        ("webhook", r#"{"url":"https://2130706433/"}"#),
        ("webhook", r#"{"url":"https://127.1/"}"#),
        ("webhook", r#"{"url":"https://0x7f.0.0.1/"}"#),
        (EMAIL_KIND, "{}"),
        (EMAIL_KIND, r#"{"host":"user@smtp.example.org"}"#),
        (EMAIL_KIND, r#"{"host":"smtp.example.org:25"}"#),
        (EMAIL_KIND, r#"{"host":"::1"}"#),
        (EMAIL_KIND, r#"{"host":"smtp.example.org","port":0}"#),
        (EMAIL_KIND, r#"{"host":"smtp.example.org","port":70000}"#),
        (EMAIL_KIND, r#"{"host":"smtp.example.org","port":-25}"#),
        (EMAIL_KIND, r#"{"host":"smtp.example.org","port":"25x"}"#),
        (EMAIL_KIND, r#"{"host":"smtp.example.org","tls":"none"}"#),
        (EMAIL_KIND, r#"{"host":"127.1"}"#),
    ] {
        for private in [false, true] {
            let d = DeliveryEndpoint::for_channel(kind, o, private);
            assert_eq!(d.grant, None, "{kind} {o}");
        }
    }
}

#[test]
fn private_hosts_need_allow_private() {
    for (kind, o) in [
        ("webhook", r#"{"url":"https://10.0.0.5/hook"}"#),
        ("webhook", r#"{"url":"https://127.0.0.1:8080/"}"#),
        ("webhook", r#"{"url":"https://[::1]:8080/"}"#),
        ("webhook", r#"{"url":"https://[::ffff:192.168.0.1]/"}"#),
        ("webhook", r#"{"url":"https://169.254.169.254/latest"}"#),
        ("ntfy", r#"{"server":"https://localhost:2586"}"#),
        ("ntfy", r#"{"server":"http://ntfy.lan"}"#),
        (EMAIL_KIND, r#"{"host":"127.0.0.1"}"#),
        (EMAIL_KIND, r#"{"host":"localhost"}"#),
        (EMAIL_KIND, r#"{"host":"10.1.2.3","port":25}"#),
    ] {
        assert_eq!(grant(kind, o, false), None, "{kind} {o}");
        assert!(grant(kind, o, true).is_some(), "{kind} {o}");
    }
    // A public address literal needs no exception.
    assert!(grant("webhook", r#"{"url":"https://198.51.99.7/"}"#, false).is_some());
}

#[test]
fn messages_lose_url_paths_and_the_secret() {
    let m = "denied: net:https://api.telegram.org:443/bot123:ABC/sendMessage?x=1 (not granted)";
    assert_eq!(
        redact_message(m, None),
        "denied: net:https://api.telegram.org:443/<redacted> (not granted)"
    );
    assert_eq!(
        redact_message("HTTPS://u:p@h.example/x\"tail", None),
        "HTTPS://h.example/<redacted>\"tail"
    );
    assert_eq!(
        redact_message(
            "see http://h.example and https://hooks.slack.com/services/T/B/X",
            None
        ),
        "see http://h.example and https://hooks.slack.com/<redacted>"
    );
    assert_eq!(
        redact_message("bad token tok-123 at end", Some("tok-123")),
        "bad token <redacted> at end"
    );
    assert_eq!(redact_message("plain", Some("")), "plain");
    assert_eq!(redact_message("https://", None), "https://");
}

#[test]
fn the_private_address_rule_is_the_brokers() {
    let mut addrs: Vec<IpAddr> = Vec::new();
    for a in 0..=255u8 {
        for b in [0u8, 1, 16, 31, 64, 100, 127, 168, 254, 255] {
            addrs.push(IpAddr::from([a, b, 0, 1]));
            addrs.push(IpAddr::from([a, b, 2, 7]));
        }
    }
    for s in [
        0x0000u16, 0x0064, 0x2001, 0x2002, 0x2400, 0xfc00, 0xfd12, 0xfe80, 0xfebf, 0xfec0, 0xff02,
    ] {
        for t in [0u16, 0x0db8, 0xff9b, 1] {
            addrs.push(IpAddr::from([s, t, 0, 0, 0, 0, 0, 1]));
        }
    }
    addrs.push("::1".parse().unwrap());
    addrs.push("::".parse().unwrap());
    addrs.push("::ffff:10.0.0.1".parse().unwrap());
    addrs.push("::ffff:8.8.8.8".parse().unwrap());
    for a in addrs {
        assert_eq!(
            special_address(a),
            crabitty_plugin_host::net::is_special(a),
            "{a}"
        );
    }
}

/// The attempt a plugin's `deliver` sees is 1 for the first attempt and
/// counts up with each retry (`NotifyDelivery::attempt`), and it carries
/// the channel's endpoint rules.
#[test]
fn a_plugin_delivery_numbers_attempts_from_one_and_carries_the_endpoint() {
    let t: toml::Table = r#"
default_rules = false
[[channel]]
name = "phone"
kind = "ntfy"
allow_private = true
[channel.options]
server = "http://10.0.0.5:8080"
"#
    .parse()
    .unwrap();
    let (rules, diags) = crabitty_notify::RuleSet::load(&t);
    assert!(diags.is_empty(), "{diags:?}");
    let spec = rules.channel("phone").unwrap().clone();
    let host = crabitty_notify::HostRef {
        id: "0123456789abcdef".into(),
        label: "h".into(),
        tags: Vec::new(),
    };
    let e = crabitty_notify::Event::new(
        crabitty_notify::EventKind::Bell,
        crabitty_notify::Origin::Daemon,
        host,
        1_794_837_787_412,
    );
    let mut d = crabitty_notify::Delivery {
        event: e,
        channel: "phone".into(),
        kind: "ntfy".into(),
        rule: "r".into(),
        template: crabitty_notify::Template::Short,
        include_command: false,
        attempt: 0,
    };
    let first = crate::actor::services::notify_delivery(&d, &spec, None);
    assert_eq!(first.attempt, 1, "the first attempt");
    assert_eq!(first.allow_private_host.as_deref(), Some("10.0.0.5"));
    assert_eq!(
        first.endpoint_grant.as_deref(),
        Some("net:http://10.0.0.5:8080/*")
    );
    d.attempt = 2;
    assert_eq!(
        crate::actor::services::notify_delivery(&d, &spec, None).attempt,
        3,
        "after two failed attempts"
    );
}
