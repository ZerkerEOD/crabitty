//! The committed outputs must equal what the generator renders from the
//! pinned UCD files. Needs the cache (`fetch`, network once); without it the
//! test says so and skips. CI runs `fetch` then the `check` subcommand.

use crabitty_vt_unicode_gen::{diff, render, repo_root, store, trie, ucd};

#[test]
fn manifest_is_valid() {
    let m = store::Manifest::pinned().expect("ucd.toml parses");
    assert_eq!(m.version, "18.0.0");
    for name in [
        "EastAsianWidth.txt",
        "DerivedGeneralCategory.txt",
        "DerivedCoreProperties.txt",
        "GraphemeBreakProperty.txt",
        "GraphemeBreakTest.txt",
        "emoji-data.txt",
        "emoji-test.txt",
    ] {
        m.entry(name).expect("pinned");
    }
}

#[test]
fn committed_outputs_match_the_generator() {
    let m = store::Manifest::pinned().expect("manifest");
    let cache = store::default_cache_dir(&m.version).expect("cache dir");
    if !store::all_present(&cache, &m) {
        println!(
            "SKIP: UCD {} not cached at {}; run `cargo run -p {} -- fetch`",
            m.version,
            cache.display(),
            env!("CARGO_PKG_NAME")
        );
        return;
    }
    let (outputs, table) = render(&m, &cache).expect("render");
    let stale = diff(&repo_root(), &outputs);
    assert!(stale.is_empty(), "stale generated files: {stale:?}");
    println!("tables: {} bytes", table.total_bytes());
}

#[test]
fn range_parsing() {
    assert_eq!(ucd::parse_range("0041").unwrap(), (0x41, 0x41));
    assert_eq!(ucd::parse_range("3400..4DBF").unwrap(), (0x3400, 0x4DBF));
    assert!(ucd::parse_range("110000").is_err());
    assert!(ucd::parse_range("0042..0041").is_err());
    assert!(ucd::parse_range("zz").is_err());
}

#[test]
fn trie_round_trips_and_dedupes() {
    let mut values = vec![0u16; ucd::CODE_POINTS];
    for (i, v) in values.iter_mut().enumerate().take(0x3_0000).skip(0x2_0000) {
        *v = (i % 7) as u16;
    }
    values[0x10_FFFF] = 9;
    let t = trie::build(&values).expect("build");
    for cp in [0u32, 0x2_0000, 0x2_0001, 0x2_FFFF, 0x10_FFFF, 0x10_FFFE] {
        assert_eq!(t.get(cp), values[cp as usize]);
    }
    assert!(t.total_bytes() < 0x11_0000 / 4);
}

#[test]
fn verify_rejects_tampering() {
    let entry = store::FileEntry {
        path: "x.txt".into(),
        size: 3,
        sha256: store::sha256_hex(b"abc"),
    };
    assert!(store::verify(&entry, b"abc").is_ok());
    assert!(store::verify(&entry, b"abd").is_err());
    assert!(store::verify(&entry, b"abcd").is_err());
}
