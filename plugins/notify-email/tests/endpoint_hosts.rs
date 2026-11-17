//! The SMTP endpoint a channel's options name, for the channel's
//! `allow_private` exception and per-call `net.connect` grant (spec 14.1):
//! the table in `endpoint_hosts.json` runs against this plugin's option
//! parser here and against the session daemon's `channel_endpoint` in
//! `crates/sessiond` (`events::endpoint`), so the two stay the same.

use hermitty_plugin_notify_email::options::Config;
use serde_json::Value;

const TABLE: &str = include_str!("endpoint_hosts.json");

#[test]
fn the_shared_table_agrees_with_the_option_parser() {
    let cases: Vec<Value> = serde_json::from_str(TABLE).expect("the table parses");
    assert!(cases.len() >= 10);
    for c in &cases {
        let options = c["options"].to_string();
        let got = Config::parse(&options).ok();
        assert_eq!(
            got.as_ref().map(|c| c.host.as_str()),
            c["host"].as_str(),
            "{options}"
        );
        assert_eq!(
            got.map(|c| u64::from(c.port)),
            c.get("port").and_then(Value::as_u64),
            "{options}"
        );
    }
}
