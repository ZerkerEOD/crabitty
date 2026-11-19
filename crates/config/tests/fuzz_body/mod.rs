//! The body of the `config_file` fuzz target, shared by the cargo-fuzz
//! project (`fuzz/fuzz_targets/config_file.rs` includes this file) and the
//! stable replay (`tests/config_fuzz_replay.rs`).

use crabitty_config::edit::{self, Edit};
use crabitty_config::placement;
use crabitty_config::services::service_url_error;
use crabitty_config::{Layer, decode_snapshot, encode_snapshot, parse_str, validate};

/// Arbitrary bytes as a config file (the user file, `local.toml`), as a
/// managed document and as the editor's input never panic; an accepted
/// file resolves to a configuration that validates, survives the startup
/// snapshot unchanged and holds no service address with a credential; an
/// accepted managed document sets only managed keys; an edit the editor
/// accepts produces a file that loads.
pub fn check(bytes: &[u8]) {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return;
    };
    if let Ok(l) = parse_str(text, Layer::Local) {
        let c = l.config;
        assert_eq!(validate(&c), Ok(()), "accepted but invalid");
        assert_eq!(service_url_error("services.sync", &c.services.sync), None);
        assert_eq!(
            service_url_error("services.tunnel", &c.services.tunnel),
            None
        );
        assert_eq!(
            decode_snapshot(&encode_snapshot(1, &c), 1).as_ref(),
            Some(&c),
            "snapshot round trip"
        );
    }
    if let Ok(t) = placement::parse_managed(text) {
        for (section, v) in &t {
            assert_eq!(section, "notify", "managed document outside [notify]");
            for key in v.as_table().expect("a table").keys() {
                assert!(
                    placement::is_managed(&format!("notify.{key}")),
                    "managed document sets notify.{key}"
                );
            }
        }
    }
    let edits = [
        Edit::set("sync.enabled", true),
        Edit::set("sessiond.listen.address", "127.0.0.1:7443"),
        Edit::unset("services.sync"),
    ];
    if let Ok(out) = edit::apply_edits(text, &edits) {
        let c = parse_str(&out, Layer::User)
            .expect("an accepted edit loads")
            .config;
        assert!(c.sync.enabled);
        assert_eq!(c.services.sync, "");
    }
}
