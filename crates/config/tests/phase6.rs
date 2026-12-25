//! The Phase 6 keys (`docs/specs/supporter-services.md` section 19):
//! defaults equal the spec's block, bounds and scopes, which keys are
//! synced, the `Local` layer (`local.toml`) and its order, compatibility
//! with Phase 5 files, and credentials kept out of the config file.

mod common;

use common::TempDir;
use crabitty_config::edit::{self, Edit};
use crabitty_config::placement::{HOST_ONLY, is_host_only, is_synced};
use crabitty_config::services::{PublicBind, Services};
use crabitty_config::units::Duration;
use crabitty_config::{
    ApplyScope, Config, Diagnostic, Layer, SETTINGS, Section, Severity, Sources, diff, load,
    parse_str, scope_of,
};
use serde_json::Value;

/// The schema block of section 19, kept as a fixture beside the tests.
const SCHEMA: &str = include_str!("fixtures/schema-phase6.toml");

/// Every key section 19 adds.
const PHASE6_KEYS: &[&str] = &[
    "sessiond.listen.enabled",
    "sessiond.listen.address",
    "sessiond.listen.allow_public_bind",
    "notify.accept_managed",
    "broker.enabled",
    "broker.allow_plain_private",
    "services.sync",
    "services.tunnel",
    "sync.enabled",
    "sync.interval",
];

/// The TOML block of section 19.
fn spec_block() -> String {
    SCHEMA.to_owned()
}

fn accepted(text: &str) -> Config {
    match parse_str(text, Layer::User) {
        Ok(l) => {
            assert!(l.warnings.is_empty(), "{text}\n{:#?}", l.warnings);
            l.config
        }
        Err(r) => panic!("{text}\nrejected: {:#?}", r.diagnostics),
    }
}

fn errors(text: &str) -> Vec<Diagnostic> {
    match parse_str(text, Layer::User) {
        Ok(l) => panic!("{text}\naccepted: {:#?}", l.config),
        Err(r) => r
            .diagnostics
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .collect(),
    }
}

fn sources(dir: &TempDir, overrides: &[&str]) -> Sources {
    Sources {
        system: Some(dir.join("system.toml")),
        user: Some(dir.join("config.toml")),
        overrides: overrides.iter().map(|s| (*s).to_owned()).collect(),
        prefers_dark: None,
    }
}

// ------------------------------------------------------------ keys

#[test]
fn the_spec_block_is_exactly_the_defaults() {
    let block = spec_block();
    assert_eq!(accepted(&block), Config::default());
    // And every key of the block is one of the new keys.
    for key in PHASE6_KEYS {
        let leaf = key.rsplit('.').next().unwrap();
        assert!(block.contains(&format!("{leaf} =")), "{key} not in 19");
    }
}

#[test]
fn defaults() {
    let c = Config::default();
    assert!(!c.sessiond.listen.enabled);
    assert_eq!(c.sessiond.listen.address, "");
    assert_eq!(c.sessiond.listen.allow_public_bind, PublicBind::Refuse);
    assert!(c.notify.accept_managed);
    assert!(!c.broker.enabled);
    assert!(!c.broker.allow_plain_private);
    assert_eq!(c.services, Services::default());
    assert!(!c.sync.enabled);
    assert_eq!(c.sync.interval, Duration::from_secs(600));
}

#[test]
fn every_new_key_is_live_and_in_the_schema() {
    let schema = crabitty_config::json_schema();
    let root = schema.as_value();
    for key in PHASE6_KEYS {
        assert_eq!(scope_of(key), Some(ApplyScope::Live), "{key}");
        let mut node = root;
        for part in key.split('.') {
            node = resolve(root, &resolve(root, node)["properties"][part]);
        }
        let description = node["description"].as_str().unwrap_or("");
        assert!(description.len() > 20, "{key}: {description:?}");
        for word in ["supporter", "tier", "price", "purchase", "Phase"] {
            assert!(
                !description.to_lowercase().contains(&word.to_lowercase()),
                "{key}: {description}"
            );
        }
    }
    let count = SETTINGS
        .iter()
        .filter(|s| PHASE6_KEYS.contains(&s.path))
        .count();
    assert_eq!(count, PHASE6_KEYS.len());
}

fn resolve<'a>(root: &'a Value, mut v: &'a Value) -> &'a Value {
    loop {
        if let Some(r) = v.get("$ref").and_then(Value::as_str) {
            v = &root["$defs"][r.trim_start_matches("#/$defs/")];
        } else if let Some(a) = v.get("allOf").and_then(Value::as_array) {
            v = &a[0];
        } else {
            return v;
        }
    }
}

#[test]
fn values_and_bounds() {
    let c = accepted(
        r#"
[sessiond.listen]
enabled = true
address = "100.64.1.2:7443"
allow_public_bind = "i-understand"
[notify]
accept_managed = false
[broker]
enabled = true
allow_plain_private = true
[services]
sync = "https://sync.example:8443/v"
tunnel = "http://127.0.0.1:9000"
[sync]
enabled = true
interval = "1m"
"#,
    );
    assert!(c.sessiond.listen.enabled);
    assert_eq!(c.sessiond.listen.address, "100.64.1.2:7443");
    assert!(c.sessiond.listen.allow_public_bind.allowed());
    assert!(!c.notify.accept_managed);
    assert!(c.broker.enabled && c.broker.allow_plain_private);
    assert_eq!(c.services.sync, "https://sync.example:8443/v");
    assert_eq!(c.services.tunnel, "http://127.0.0.1:9000");
    assert_eq!(c.sync.interval, Duration::from_secs(60));
    assert_eq!(
        accepted("sync.interval = \"24h\"").sync.interval,
        Duration::from_secs(86_400)
    );

    for (text, key) in [
        ("sync.interval = \"59s\"", "sync.interval"),
        ("sync.interval = \"25h\"", "sync.interval"),
        ("sync.interval = 600", "sync.interval"),
        ("sync.enabled = \"yes\"", "sync.enabled"),
        (
            "sessiond.listen.address = \"localhost:7443\"",
            "sessiond.listen.address",
        ),
        (
            "sessiond.listen.address = \"10.0.0.1\"",
            "sessiond.listen.address",
        ),
        (
            "sessiond.listen.address = \"10.0.0.1:0\"",
            "sessiond.listen.address",
        ),
        (
            "sessiond.listen.allow_public_bind = \"yes\"",
            "sessiond.listen.allow_public_bind",
        ),
        (
            "sessiond.listen.allow_public_bind = true",
            "sessiond.listen.allow_public_bind",
        ),
        ("sessiond.listen = 1", "sessiond.listen"),
        ("broker.enabled = 1", "broker.enabled"),
        ("notify.accept_managed = \"no\"", "notify.accept_managed"),
        ("services.sync = \"sync.example\"", "services.sync"),
        ("services.tunnel = \"https://x/?q=1\"", "services.tunnel"),
        ("services = \"https://x\"", "services"),
    ] {
        let e = errors(text);
        assert!(
            e.iter().any(|d| d.message.contains(key) && d.line == 1),
            "{text}: {e:#?}"
        );
    }
}

// ------------------------------------------------------------ credentials

/// Spec 9.5 and principle 6: the file holds addresses only; a credential is
/// refused wherever it comes from (user file, `local.toml`, `-o`), and no
/// message repeats it.
#[test]
fn credentials_are_refused_in_every_layer_without_being_repeated() {
    let secret = "TESTKEY-c0ffee";
    for key in ["services.sync", "services.tunnel", "relay.url"] {
        let text = format!("{key} = \"https://{secret}@svc.example/x\"\n");
        let e = errors(&text);
        assert!(e.iter().any(|d| d.message.contains(key)), "{e:#?}");
        for d in &e {
            assert!(!d.message.contains(secret), "{d}");
            assert!(!d.to_string().contains("c0ffee"), "{d}");
        }

        let dir = TempDir::new("cred");
        std::fs::write(dir.join("local.toml"), &text).unwrap();
        let r = load(&sources(&dir, &[])).expect_err("local.toml with a credential");
        assert!(
            r.diagnostics
                .iter()
                .any(|d| d.layer == Layer::Local && d.message.contains(key))
        );
        assert!(r.diagnostics.iter().all(|d| !d.message.contains(secret)));

        let o = format!("{key}=\"https://u:{secret}@svc.example\"");
        let r = load(&sources(&dir_without_local(), &[&o])).expect_err("override");
        assert!(
            r.diagnostics.iter().all(|d| !d.message.contains("c0ffee")),
            "{:#?}",
            r.diagnostics
        );
    }
    // The editor refuses to write one.
    let e = edit::apply_edits(
        "",
        &[Edit::set("services.sync", format!("https://{secret}@x"))],
    )
    .unwrap_err();
    assert!(!e.to_string().contains(secret), "{e}");
    // A snapshot carrying one (built in code) is not valid.
    let mut c = Config::default();
    c.services.tunnel = format!("https://{secret}@x");
    assert!(crabitty_config::validate(&c).is_err());
    // `Debug` of the whole configuration never shows one.
    c.services.sync = format!("{secret}@y");
    c.relay.url = format!("https://{secret}@z");
    let d = format!("{c:?}{c:#?}");
    assert!(!d.contains(secret), "Debug leaks the credential");
}

fn dir_without_local() -> TempDir {
    TempDir::new("no-local")
}

// ------------------------------------------------------------ placement

/// Spec 11.5: which tables sync carries.
#[test]
fn host_specific_keys_are_never_synced() {
    for key in [
        "sessiond.listen.enabled",
        "sessiond.listen.address",
        "sessiond.listen.allow_public_bind",
        "broker.enabled",
        "broker.allow_plain_private",
        "services.sync",
        "services.tunnel",
        "sync.enabled",
        "sync.interval",
        "relay.url",
        "session.host",
    ] {
        assert!(is_host_only(key), "{key}");
    }
    assert!(is_synced("notify.accept_managed"));
    assert!(is_synced("notify.rule"));
    assert!(is_synced("session.lost_after"));
    // Every key of the schema is classified, and the host-only ones are
    // exactly those under the tables of 11.5 plus `[broker]`.
    let host_only: Vec<&str> = SETTINGS
        .iter()
        .map(|s| s.path)
        .filter(|p| is_host_only(p))
        .collect();
    for p in &host_only {
        assert!(
            HOST_ONLY
                .iter()
                .any(|t| p == t || p.starts_with(&format!("{t}."))),
            "{p}"
        );
    }
    assert!(host_only.len() >= 30, "{host_only:?}");
}

// ------------------------------------------------------------ Layer::Local

#[test]
fn local_layer_sits_between_user_and_profile() {
    assert!(Layer::User < Layer::Local);
    assert!(Layer::Local < Layer::Profile(String::new()));
    assert!(Layer::Local < Layer::Session);
    assert!(Layer::Local < Layer::CommandLine);

    let dir = TempDir::new("local-order");
    std::fs::write(
        dir.join("system.toml"),
        "font.size = 10\nwindow.padding = 1\nwindow.rows = 30\nwindow.columns = 90\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("config.toml"),
        "window.padding = 2\nwindow.rows = 31\n[font]\nsize = 11\nfamily = [\"A\"]\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("local.toml"),
        "window.padding = 3\n[font]\nsize = 12\nligatures = false\n",
    )
    .unwrap();
    let c = load(&sources(&dir, &["font.size=13"])).unwrap().config;
    assert_eq!(c.font.size, 13.0, "override over local");
    assert_eq!(c.window.padding, 3, "local over user");
    assert_eq!(c.window.rows, 31, "user over system");
    assert_eq!(c.window.columns, 90, "system over defaults");
    // Tables merge key by key across the user file and local.toml.
    assert_eq!(c.font.family, ["A"]);
    assert!(!c.font.ligatures);
}

#[test]
fn local_file_is_next_to_the_user_file() {
    let s = Sources {
        system: None,
        user: Some("/c/dir/config.toml".into()),
        overrides: Vec::new(),
        prefers_dark: None,
    };
    assert_eq!(s.local_file(), Some("/c/dir/local.toml".into()));
    let none = Sources::default();
    assert_eq!(none.local_file(), None);
    let itself = Sources {
        user: Some("/c/local.toml".into()),
        ..Sources::default()
    };
    assert_eq!(itself.local_file(), None, "never loaded twice");
    assert_eq!(crabitty_config::LOCAL_FILE_NAME, "local.toml");
}

#[test]
fn a_broken_local_file_rejects_the_load_with_its_layer() {
    let dir = TempDir::new("local-broken");
    std::fs::write(dir.join("config.toml"), "font.size = 12\n").unwrap();
    std::fs::write(dir.join("local.toml"), "font.size = 1000\n").unwrap();
    let r = load(&sources(&dir, &[])).unwrap_err();
    let d = &r.diagnostics[0];
    assert_eq!(d.layer, Layer::Local);
    assert_eq!(d.file.as_deref(), Some(dir.join("local.toml").as_path()));
    assert_eq!((d.line, d.column > 0), (1, true));
    // An unknown key there is a warning, as in the user file.
    std::fs::write(dir.join("local.toml"), "nope = 1\n").unwrap();
    let l = load(&sources(&dir, &[])).unwrap();
    assert_eq!(l.warnings[0].layer, Layer::Local);
}

#[test]
fn the_fingerprint_follows_local_toml_only_once_it_exists() {
    let dir = TempDir::new("local-fp");
    let s = sources(&dir, &[]);
    let missing = s.fingerprint();
    std::fs::write(dir.join("local.toml"), "font.size = 12\n").unwrap();
    let present = s.fingerprint();
    assert_ne!(present, missing);
    std::fs::write(dir.join("local.toml"), "font.size = 120\n").unwrap();
    assert_ne!(s.fingerprint(), present);
    std::fs::remove_file(dir.join("local.toml")).unwrap();
    assert_eq!(
        s.fingerprint(),
        missing,
        "no local.toml: the fingerprint of a Phase 5 build"
    );
}

/// The settings screen's "this device only" toggle (spec 19).
#[test]
fn move_key_between_the_user_file_and_local_toml() {
    let dir = TempDir::new("move");
    let user = dir.join("config.toml");
    let local = dir.join("local.toml");
    std::fs::write(&user, "# mine\n[font]\nsize = 14 # big\nligatures = true\n").unwrap();
    let read = |p: &std::path::Path| edit::read_config_file(p).unwrap();
    let (u, l) = (read(&user), read(&local));
    let (us, ls) = edit::move_key(&user, u.stamp, &local, l.stamp, &["font", "size"])
        .unwrap()
        .expect("moved");
    let (u, l) = (read(&user), read(&local));
    assert_eq!(u.stamp, Some(us));
    assert_eq!(l.stamp, Some(ls));
    assert_eq!(u.text, "# mine\n[font]\nligatures = true\n");
    assert!(l.text.contains("size = 14"), "{}", l.text);
    let c = load(&sources(&dir, &[])).unwrap().config;
    assert_eq!(c.font.size, 14.0);
    // And back.
    edit::move_key(&local, l.stamp, &user, u.stamp, &["font", "size"])
        .unwrap()
        .expect("moved back");
    assert!(read(&user).text.contains("size = 14"));
    assert!(!read(&local).text.contains("size"));
    // A key the source does not set: nothing to move, nothing written.
    let (u, l) = (read(&user), read(&local));
    assert_eq!(
        edit::move_key(&local, l.stamp, &user, u.stamp, &["font", "size"]).unwrap(),
        None
    );
    assert_eq!(read(&user), u);
    // A stale stamp is refused.
    assert!(matches!(
        edit::move_key(&user, None, &local, l.stamp, &["font", "ligatures"]),
        Err(edit::EditError::Changed)
    ));
    // Unknown keys are refused.
    assert!(matches!(
        edit::move_key(&user, u.stamp, &local, l.stamp, &["font", "nope"]),
        Err(edit::EditError::UnknownKey(_))
    ));
}

/// Writing the user file checks that file alone: a broken `local.toml`
/// beside it does not block the settings screen.
#[test]
fn editing_the_user_file_ignores_a_broken_local_file() {
    let dir = TempDir::new("edit-alone");
    let user = dir.join("config.toml");
    std::fs::write(&user, "font.size = 12\n").unwrap();
    std::fs::write(dir.join("local.toml"), "font.size = 9999\n").unwrap();
    let f = edit::read_config_file(&user).unwrap();
    edit::write_user_file(&user, f.stamp, &[Edit::set("font.size", 13)]).unwrap();
    assert_eq!(
        edit::read_config_file(&user).unwrap().text,
        "font.size = 13\n"
    );
}

// ------------------------------------------------------------ compatibility

/// Schema v1 is extended compatibly: the example configuration of the
/// last Phase 5 build (`tests/fixtures/config-phase5.toml`) loads and
/// resolves to today's defaults, so the new keys take their defaults. Its
/// one warning is the key that has since gone, which nothing read
/// (`parking.restore_replaces`). Broken, this shows an old file refused,
/// warned about anything else, or loading to other values.
#[test]
fn a_phase5_config_loads_unchanged() {
    let old = include_str!("fixtures/config-phase5.toml");
    assert!(!old.contains("[sync]") && !old.contains("accept_managed"));
    // It writes out the defaults of its day: `parking.ctrl_z` was off.
    let mut then = Config::default();
    then.parking.ctrl_z = false;
    // New windows were ordinary windows then.
    then.sessiond.default_persistent = false;
    // Focus did not follow the pointer then.
    then.splits.focus_follows_mouse = false;
    let l = parse_str(old, Layer::User).expect("the old file loads");
    assert_eq!(l.warnings.len(), 1, "{:#?}", l.warnings);
    assert!(
        l.warnings[0].message.contains("parking.restore_replaces"),
        "{:#?}",
        l.warnings
    );
    assert_eq!(l.config, then);
    // A Phase 5 file with values set keeps them.
    let c = accepted(include_str!("fixtures/snapshot-v6.toml"));
    assert_eq!(c.sessiond.host_tags, ["prod", "eu"]);
    assert_eq!(c.relay.url, "https://relay.example");
    assert_eq!(c.sessiond.listen, Default::default());
    assert!(c.notify.accept_managed);
    let c = accepted(include_str!("edit-corpus/phase5.toml"));
    assert_eq!(c.sync, Default::default());
}

#[test]
fn diff_reports_the_new_sections() {
    let a = Config::default();
    let b = accepted(
        "broker.enabled = true\nservices.sync = \"https://s\"\nsync.enabled = true\n\
         sessiond.listen.enabled = true\nnotify.accept_managed = false\n",
    );
    let changes = diff(&a, &b);
    let got: Vec<(Section, &str)> = changes.iter().map(|c| (c.section, c.path)).collect();
    assert_eq!(
        got,
        [
            (Section::Sessiond, "sessiond.listen.enabled"),
            (Section::Notify, "notify.accept_managed"),
            (Section::Broker, "broker.enabled"),
            (Section::Services, "services.sync"),
            (Section::Sync, "sync.enabled"),
        ]
    );
    assert!(changes.iter().all(|c| c.scope == ApplyScope::Live));
}

/// The editor writes every new key (the settings screen's path).
#[test]
fn the_editor_writes_every_new_key() {
    let edits = [
        Edit::set("sessiond.listen.enabled", true),
        Edit::set("sessiond.listen.address", "[fd00::1]:7443"),
        Edit::set("sessiond.listen.allow_public_bind", "i-understand"),
        Edit::set("notify.accept_managed", false),
        Edit::set("broker.enabled", true),
        Edit::set("broker.allow_plain_private", true),
        Edit::set("services.sync", "https://s.example"),
        Edit::set("services.tunnel", "https://t.example"),
        Edit::set("sync.enabled", true),
        Edit::set("sync.interval", "30m"),
    ];
    assert_eq!(edits.len(), PHASE6_KEYS.len());
    let out = edit::apply_edits("# keep\n", &edits).unwrap();
    assert!(out.starts_with("# keep\n"));
    let c = accepted(&out);
    assert_eq!(c.sync.interval, Duration::from_secs(1800));
    assert_eq!(c.sessiond.listen.address, "[fd00::1]:7443");
    let reset: Vec<Edit> = PHASE6_KEYS.iter().map(|k| Edit::unset(k)).collect();
    let back = edit::apply_edits(&out, &reset).unwrap();
    assert_eq!(accepted(&back), Config::default());
}
