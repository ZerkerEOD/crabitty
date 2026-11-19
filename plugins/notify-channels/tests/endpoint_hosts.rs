//! The host a channel's options send to, for the channel's
//! `allow_private` exception and per-call endpoint grant (spec 14.1): the
//! table in `endpoint_hosts.json` runs against this plugin's
//! `endpoint_host` here and against the session daemon's
//! `channel_endpoint_host` in `crates/sessiond` (`events::endpoint`), so
//! the two stay the same.
//!
//! A case's `host` is what both return; `plugin_host`, when present, is
//! this plugin's answer where it deliberately differs: the plugin also
//! names its default endpoint (`ntfy.sh`, a fixed public service already
//! in the manifest), and it answers nothing for options it refuses as a
//! whole (the daemon reads only the endpoint keys; the delivery fails
//! the plugin's validation before any request is made).

use crabitty_plugin_notify_channels::endpoint_host;
use serde_json::Value;

const TABLE: &str = include_str!("endpoint_hosts.json");

#[test]
fn the_shared_table_agrees_with_endpoint_host() {
    let cases: Vec<Value> = serde_json::from_str(TABLE).expect("the table parses");
    assert!(cases.len() >= 20);
    for c in &cases {
        let kind = c["kind"].as_str().expect("kind");
        let options = c["options"].to_string();
        let want = match c.get("plugin_host") {
            Some(v) => v.as_str(),
            None => c["host"].as_str(),
        };
        assert_eq!(
            endpoint_host(kind, &options).as_deref(),
            want,
            "{kind} {options}"
        );
    }
}
