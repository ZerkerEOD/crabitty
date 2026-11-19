//! The 20-plugin fixture of plugins spec 13.2 at the index level: build an
//! index of 20 plugins (each with 16 actions, 8 settings, 4 panels and 200
//! cached palette entries), then time encode, decode and a file read.
//! Prints numbers; not a check (`cargo test --release -p
//! <this crate> --test index_timing -- --ignored --nocapture`).

use std::fmt::Write as _;
use std::time::Instant;

use crabitty_plugin_api::Manifest;
use crabitty_plugin_api::index::{CachedEntry, FileStamp, IndexEntry, ManifestIndex};

fn manifest(n: usize) -> Manifest {
    let mut t = format!(
        "manifest = 1\nid = \"dev.fixture.plugin-{n}\"\nname = \"Fixture {n}\"\nversion = \"1.0.{n}\"\n\
         api = \"1.0.0-draft.1\"\nkind = \"component\"\ndescription = \"{}\"\n\
         capabilities = [\"ui.notify\", \"ui.status\", \"ui.panel\", \"terminal.info\"]\n\
         activation = [\"onCommand:a0\"]\n[entry]\ncomponent = \"p.wasm\"\n",
        "x".repeat(200)
    );
    for a in 0..16 {
        let _ = write!(
            t,
            "[[actions]]\nname = \"a{a}\"\ntitle = \"Fixture {n} action {a}\"\nkeys = []\n"
        );
    }
    for s in 0..8 {
        let _ = write!(
            t,
            "[[settings]]\nkey = \"s{s}\"\ntype = \"integer\"\ndefault = \"1\"\nmin = 0\nmax = 9\ntitle = \"Setting {s}\"\n"
        );
    }
    for p in 0..4 {
        let _ = write!(t, "[[panels]]\nid = \"p{p}\"\ntitle = \"Panel {p}\"\n");
    }
    Manifest::parse(t.as_bytes()).unwrap()
}

#[test]
#[ignore = "timing report, not a check"]
fn twenty_plugin_index() {
    let t = Instant::now();
    let entries: Vec<IndexEntry> = (0..20)
        .map(|n| IndexEntry {
            manifest: manifest(n),
            trust: crabitty_plugin_api::TrustLevel::Signed,
            enabled: true,
            dir: format!("/home/u/.local/share/x/plugins/p{n}/1.0.0").into(),
            manifest_stamp: FileStamp::default(),
            entry_sha256: [n as u8; 32],
            palette: (0..200)
                .map(|i| CachedEntry {
                    action: "a0".into(),
                    argument: Some(format!("host-{i}")),
                    title: format!("Connect to host-{i}.example.internal"),
                    keywords: "prod web".into(),
                })
                .collect(),
            profiles: vec![],
        })
        .collect();
    let parse_ms = t.elapsed().as_secs_f64() * 1e3;
    let idx = ManifestIndex {
        api_version: crabitty_plugin_api::API_VERSION.into(),
        entries,
    };
    let bytes = idx.encode().unwrap();
    let path = std::env::temp_dir().join(format!("index-timing-{}.bin", std::process::id()));
    std::fs::write(&path, &bytes).unwrap();
    let mut decode = Vec::new();
    for _ in 0..50 {
        let t = Instant::now();
        let back = ManifestIndex::read(&path).unwrap();
        decode.push(t.elapsed().as_secs_f64() * 1e3);
        assert_eq!(back.entries.len(), 20);
    }
    decode.sort_by(f64::total_cmp);
    let _ = std::fs::remove_file(&path);
    println!(
        "20 manifests parsed from TOML: {parse_ms:.2} ms; index {} bytes; read+decode median {:.3} ms, max {:.3} ms (N=50, warm page cache)",
        bytes.len(),
        decode[decode.len() / 2],
        decode[decode.len() - 1]
    );
}
