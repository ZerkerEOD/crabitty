//! Format agreement with the Go registry service (plugins spec 10.3, 10.4):
//! the service's golden tree (the `<dir>-services` repository,
//! `internal/registry/testdata/golden/`, in the sibling checkout) must be
//! a tree this client accepts: the index verifies with the tree's registry
//! key and trusted comment, parses under the client's strict rules, and
//! every release's archive has the index's size and SHA-256, carries a
//! valid plugin signature whose statement names the release, and scans as
//! a package (gzip-compressed ustar) whose manifest matches the index.
//!
//! The re-encoding check compares the client's serialisation of the parsed
//! index with the Go bytes; where they differ the test prints the first
//! difference (the client never re-encodes an index on the wire, so this is
//! a format-agreement report, not a protocol requirement).
//!
//! Skipped, with a message, when the sibling checkout is absent (CI checks
//! out this repository only).

use std::path::PathBuf;

use hermitty_plugin_api::{Manifest, PluginId};
use hermitty_plugin_registry::RegistryIndex;

/// The sibling repository's directory name.
fn services() -> String {
    format!("{}-services", hermitty_brand::DIR_NAME)
}

fn golden() -> Option<PathBuf> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join(services())
        .join("internal/registry/testdata/golden");
    // The checkout this worktree belongs to keeps the sibling one level
    // further up when the worktree is nested; try both.
    let alt = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .find_map(|a| {
            let c = a.join(services()).join("internal/registry/testdata/golden");
            c.is_dir().then_some(c)
        });
    if p.is_dir() {
        Some(p)
    } else if let Some(a) = alt {
        Some(a)
    } else {
        eprintln!(
            "SKIPPED: the Go registry service checkout (../{}) is not present",
            services()
        );
        None
    }
}

/// The base64 key of a minisign public key file.
fn key_of(text: &str) -> String {
    text.lines()
        .find(|l| !l.starts_with("untrusted comment:") && !l.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// The archive kind by its first bytes (for the report).
fn kind(b: &[u8]) -> &'static str {
    if b.starts_with(b"PK\x03\x04") {
        "ZIP"
    } else if b.starts_with(&[0x1f, 0x8b]) {
        "gzip"
    } else if b.len() >= 262 && &b[257..262] == b"ustar" {
        "plain tar"
    } else {
        "unknown"
    }
}

/// Checks the Go tree. Panics where the two sides disagree on something
/// security-relevant (signatures, statements, hashes, sizes, the index's
/// rules); returns the format differences the client refuses or encodes
/// differently, for the Go side to correct.
fn differences(g: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let key = key_of(&std::fs::read_to_string(g.join("registry.pub")).unwrap());
    let bytes = std::fs::read(g.join("v1/index.json")).unwrap();
    let sig = std::fs::read_to_string(g.join("v1/index.json.minisig")).unwrap();
    let idx = RegistryIndex::verify(&bytes, &sig, &key, 0).expect("the Go index verifies");
    assert!(!idx.plugins.is_empty());

    let mut checked = 0;
    for p in &idx.plugins {
        let id = PluginId::parse(&p.id).expect("plugin id");
        for r in &p.releases {
            // Relative URLs resolve against the registry base, as the client does.
            let path = g.join(&r.url);
            let Ok(archive) = std::fs::read(&path) else {
                out.push(format!(
                    "{} {}: the tree has no archive at its relative URL {}",
                    p.id, r.version, r.url
                ));
                continue;
            };
            assert_eq!(archive.len() as u64, r.size, "{} size", r.version);
            assert_eq!(
                hermitty_plugin_package::hex(&<sha2::Sha256 as sha2::Digest>::digest(&archive)),
                r.sha256,
                "{} sha256",
                r.version
            );
            if let Some(k) = &r.key {
                let s = std::fs::read_to_string(format!("{}.minisig", path.display()))
                    .unwrap_or_else(|_| panic!("{}: a keyed release needs .minisig", r.version));
                let (_, comment) =
                    hermitty_plugin_package::signature::verify_detached(&archive, &s, &[k])
                        .unwrap_or_else(|e| panic!("{} {}: signature: {e:?}", p.id, r.version));
                let st = hermitty_plugin_package::signature::Statement::parse(&comment)
                    .expect("statement");
                assert_eq!(st.id, id);
                assert_eq!(st.version.to_string(), r.version);
            }
            match hermitty_plugin_package::archive::scan(
                &archive,
                &hermitty_plugin_package::archive::Limits::default(),
            ) {
                Ok(scan) => {
                    let m = Manifest::parse(&scan.manifest)
                        .unwrap_or_else(|e| panic!("{} {}: manifest: {e}", p.id, r.version));
                    assert_eq!(m.id, id);
                    assert_eq!(m.version.to_string(), r.version);
                }
                Err(e) => out.push(format!(
                    "{} {}: archive is {}; the client reads gzip-compressed ustar only ({e})",
                    p.id,
                    r.version,
                    kind(&archive)
                )),
            }
            checked += 1;
        }
    }
    assert!(checked > 0, "no archive was checked");

    let ours = serde_json::to_vec(&idx).unwrap();
    if ours != bytes {
        let at = ours
            .iter()
            .zip(&bytes)
            .position(|(a, b)| a != b)
            .unwrap_or(ours.len().min(bytes.len()));
        let ctx = |b: &[u8]| {
            String::from_utf8_lossy(&b[at.saturating_sub(30)..(at + 50).min(b.len())]).into_owned()
        };
        out.push(format!(
            "index.json re-encoding differs at byte {at}: go `{}` / rust `{}`",
            ctx(&bytes),
            ctx(&ours)
        ));
    }
    out
}

/// Everything security-relevant agrees; format differences are printed
/// (`DIFFERENCE` lines) for the Go side.
#[test]
fn the_go_services_golden_tree_verifies() {
    let Some(g) = golden() else { return };
    for d in differences(&g) {
        println!("DIFFERENCE: {d}");
    }
}

/// The strict form: no difference at all. Ignored until the Go service
/// writes gzip-compressed ustar archives and the same index encoding (run
/// Skipped when the services checkout is absent.
#[test]
fn the_go_services_golden_tree_is_accepted_strictly() {
    let Some(g) = golden() else { return };
    let d = differences(&g);
    assert!(d.is_empty(), "{d:#?}");
}
