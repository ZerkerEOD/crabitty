//! The body of the `manifest` fuzz target (spec 5.6), shared by the
//! cargo-fuzz project (`fuzz/fuzz_targets/manifest.rs` includes this file)
//! and the stable replay (`tests/manifest_fuzz_replay.rs`).

use hermitty_plugin_api::Manifest;
use hermitty_plugin_api::index::{FileStamp, IndexEntry, ManifestIndex};

/// Parsing arbitrary bytes as `plugin.toml` never panics; over 64 KiB is
/// always refused; parsing is deterministic; an accepted manifest
/// survives an index round trip unchanged and its shown strings carry no
/// control or bidirectional-formatting characters.
pub fn check(bytes: &[u8]) {
    let first = Manifest::parse(bytes);
    if bytes.len() > 64 * 1024 {
        assert!(first.is_err(), "a manifest over 64 KiB was accepted");
    }
    let second = Manifest::parse(bytes);
    assert_eq!(
        format!("{first:?}"),
        format!("{second:?}"),
        "parsing is not deterministic"
    );
    let Ok(m) = first else { return };
    for s in std::iter::once(m.name.as_str())
        .chain(m.actions.iter().map(|a| a.title.as_str()))
        .chain(m.status.iter().map(|s| s.title.as_str()))
        .chain(m.panels.iter().map(|p| p.title.as_str()))
        .chain(m.channel_kinds.iter().map(|k| k.title.as_str()))
        .chain(
            m.channel_kinds
                .iter()
                .flat_map(|k| k.options.iter().map(|o| o.title.as_str())),
        )
    {
        assert!(
            !s.chars().any(|c| c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
            "a shown string kept a control or bidi character: {s:?}"
        );
    }
    // API 1.1 invariants (remote-sessions spec 16): one or two distinct
    // hosts; hooks and served channels only with the daemon; bounded hook
    // timeouts.
    assert!(
        !m.hosts.is_empty() && m.hosts.len() <= 2,
        "hosts {:?}",
        m.hosts
    );
    assert!(
        m.hosts.len() < 2 || m.hosts[0] != m.hosts[1],
        "duplicate host"
    );
    let daemon = m.runs_in(hermitty_plugin_api::manifest::HostKind::Daemon);
    assert!(daemon || m.hooks.is_empty(), "a hook without the daemon");
    assert!(
        daemon || m.channels.iter().all(|c| c.plugin.is_some()),
        "a served channel without the daemon"
    );
    assert!(m.hooks.iter().all(|h| (1..=600).contains(&h.timeout_s)));
    // Settings sync (supporter-services spec 11.5): at most 8 files, each
    // a relative path inside the data directory.
    assert!(m.sync.len() <= hermitty_plugin_api::manifest::MAX_SYNC_FILES);
    for p in &m.sync {
        assert!(hermitty_plugin_api::manifest::sync_path(p).is_ok(), "{p:?}");
        assert!(
            !p.starts_with('/') && !p.contains("..") && !p.contains('\\') && !p.contains(':'),
            "{p:?}"
        );
    }
    let idx = ManifestIndex {
        api_version: "x".into(),
        entries: vec![IndexEntry {
            manifest: m,
            trust: hermitty_plugin_api::TrustLevel::Unsigned,
            enabled: true,
            dir: "/p".into(),
            manifest_stamp: FileStamp::default(),
            entry_sha256: [0; 32],
            palette: vec![],
            profiles: vec![],
        }],
    };
    let enc = idx.encode().expect("an accepted manifest encodes");
    assert_eq!(
        ManifestIndex::decode(&enc).expect("decodes"),
        idx,
        "index round trip"
    );
}
