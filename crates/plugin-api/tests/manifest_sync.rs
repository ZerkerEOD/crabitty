//! The manifest's `sync` declaration (`docs/specs/supporter-services.md`
//! section 11.5): which files of its data directory a plugin may hand to
//! settings sync. Paths come from an untrusted manifest and are joined to
//! a directory on every desktop that syncs, so traversal, absolute paths,
//! drives, device names and hidden files are refused, and the list is
//! capped.

use crabitty_plugin_api::Manifest;
use crabitty_plugin_api::index::{FileStamp, INDEX_VERSION, IndexEntry, ManifestIndex};
use crabitty_plugin_api::manifest::{
    MAX_SYNC_FILE_BYTES, MAX_SYNC_FILES, MAX_SYNC_PATH_BYTES, ManifestError, sync_path,
};

fn manifest(sync: &str) -> String {
    format!(
        "manifest = 1\nid = \"dev.example.ssh\"\nname = \"S\"\nversion = \"0.1.0\"\napi = \"1.0\"\n\
         kind = \"component\"\n{sync}\n[entry]\ncomponent = \"m.wasm\"\n"
    )
}

fn parse(sync: &str) -> Result<Manifest, ManifestError> {
    Manifest::parse(manifest(sync).as_bytes())
}

#[test]
fn a_manifest_without_sync_declares_none() {
    assert!(parse("").unwrap().sync.is_empty());
    assert!(parse("sync = []").unwrap().sync.is_empty());
}

#[test]
fn accepted_paths() {
    let m = parse(r#"sync = ["hosts.toml", "inventory/groups.toml", "a-b_c.1/x.json"]"#).unwrap();
    assert_eq!(
        m.sync,
        ["hosts.toml", "inventory/groups.toml", "a-b_c.1/x.json"]
    );
    for ok in [
        "hosts.toml",
        "h",
        "a/b/c/d.toml",
        "x.y.z",
        "UPPER.TOML",
        "console.toml",
        "nullable",
        "com10",
    ] {
        assert_eq!(sync_path(ok), Ok(()), "{ok}");
    }
    let longest = format!("{}/{}", "a".repeat(63), "b".repeat(64));
    assert_eq!(longest.len(), MAX_SYNC_PATH_BYTES);
    assert_eq!(sync_path(&longest), Ok(()));
}

#[test]
fn traversal_absolute_and_odd_paths_are_refused() {
    for bad in [
        "",
        "/etc/passwd",
        "/hosts.toml",
        "../hosts.toml",
        "a/../../b",
        "..",
        ".",
        "./hosts.toml",
        "a/./b",
        ".hidden",
        "a/.git/config",
        "a//b",
        "a/",
        "C:hosts.toml",
        "C:\\x",
        "c:/x",
        "a\\b",
        "\\\\server\\share\\x",
        "hosts.toml.",
        "x..y",
        "hosts..toml",
        "a/b...c",
        "hosts.toml ",
        " hosts.toml",
        "a b",
        "host\u{0}s",
        "a\nb",
        "h\u{e4}sts.toml",
        "a\u{202e}b",
        "nul",
        "NUL.toml",
        "con",
        "aux.json",
        "com1",
        "LPT9.txt",
        "dir/prn",
        "conin$",
        "a/b/c/d/e",
        "~/x",
        "$HOME/x",
        "%APPDATA%",
        "a:b",
        "*",
        "a?",
    ] {
        assert!(sync_path(bad).is_err(), "{bad:?}");
    }
    assert!(sync_path(&"a".repeat(65)).is_err());
    assert!(sync_path(&format!("{}/{}", "a".repeat(64), "b".repeat(64))).is_err());
}

#[test]
fn the_manifest_refuses_bad_lists() {
    let many: Vec<String> = (0..=MAX_SYNC_FILES).map(|i| format!("\"f{i}\"")).collect();
    let e = parse(&format!("sync = [{}]", many.join(","))).unwrap_err();
    assert!(e.to_string().contains("at most 8"), "{e}");
    let exact: Vec<String> = (0..MAX_SYNC_FILES).map(|i| format!("\"f{i}\"")).collect();
    assert_eq!(
        parse(&format!("sync = [{}]", exact.join(",")))
            .unwrap()
            .sync
            .len(),
        MAX_SYNC_FILES
    );
    for bad in [
        r#"sync = ["../x"]"#,
        r#"sync = ["/abs"]"#,
        r#"sync = ["hosts.toml", "HOSTS.toml"]"#,
        r#"sync = ["a", "a"]"#,
        r#"sync = "hosts.toml""#,
        r#"sync = [1]"#,
        r#"sync = [["a"]]"#,
        "[sync]\nfiles = [\"a\"]",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
    // The message clips a hostile path.
    let e = parse(&format!("sync = [\"../{}\"]", "x".repeat(5000))).unwrap_err();
    assert!(e.to_string().len() < 400, "{e}");
}

#[test]
fn limits() {
    assert_eq!(MAX_SYNC_FILES, 8);
    assert_eq!(MAX_SYNC_FILE_BYTES, 1024 * 1024);
}

/// The manifest index carries `sync` (its layout version moved with the
/// manifest's shape).
#[test]
fn sync_survives_the_index() {
    assert_eq!(INDEX_VERSION, 4);
    let m = parse(r#"sync = ["hosts.toml"]"#).unwrap();
    let idx = ManifestIndex {
        api_version: "x".into(),
        entries: vec![IndexEntry {
            manifest: m,
            trust: crabitty_plugin_api::TrustLevel::Unsigned,
            enabled: true,
            dir: "/p".into(),
            manifest_stamp: FileStamp::default(),
            entry_sha256: [0; 32],
            palette: vec![],
            profiles: vec![],
        }],
    };
    let decoded = ManifestIndex::decode(&idx.encode().unwrap()).unwrap();
    assert_eq!(decoded.entries[0].manifest.sync, ["hosts.toml"]);
}
