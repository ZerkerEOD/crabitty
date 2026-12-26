//! The committed component (`pkg/agents-ui.wasm`) is built from the sources
//! in this checkout: `build.sh` records their hash in `agents-ui.sources`,
//! and this test works it out again. The daemon side's files that
//! `src/lib.rs` compiles in are part of it: a new message or agent there
//! changes the component too.

use std::path::Path;

use sha2::{Digest, Sha256};

/// The files of `plugins/agents` compiled into the component, in the order
/// `build.sh` hashes them, after this crate's own.
const SHARED: [&str; 3] = [
    "../agents/src/cmdline.rs",
    "../agents/src/sanitize.rs",
    "../agents/src/schema.rs",
];

fn dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// Every `src/**/*.rs`, in byte order of its path (with `/` on every
/// system).
fn own_files() -> Vec<String> {
    fn walk(base: &Path, rel: &str, out: &mut Vec<String>) {
        for e in std::fs::read_dir(base.join(rel)).unwrap() {
            let e = e.unwrap();
            let name = format!("{rel}/{}", e.file_name().to_str().unwrap());
            if e.file_type().unwrap().is_dir() {
                walk(base, &name, out);
            } else if name.ends_with(".rs") {
                out.push(name);
            }
        }
    }
    let mut files = Vec::new();
    walk(dir(), "src", &mut files);
    files.sort();
    files
}

/// The hash `build.sh` records: Cargo.toml, then each file as path, NUL,
/// contents.
fn sources_hash() -> String {
    let mut h = Sha256::new();
    h.update(std::fs::read(dir().join("Cargo.toml")).unwrap());
    for f in own_files()
        .into_iter()
        .chain(SHARED.iter().map(|s| (*s).to_owned()))
    {
        h.update(f.as_bytes());
        h.update([0]);
        h.update(std::fs::read(dir().join(&f)).unwrap());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn the_committed_component_is_built_from_these_sources() {
    // Broken, a change of this crate or of the shared messages would ship
    // with the old component, and only a person using it would notice.
    let recorded = std::fs::read_to_string(dir().join("agents-ui.sources")).unwrap_or_else(|e| {
        panic!(
            "agents-ui.sources cannot be read ({e}): pkg/agents-ui.wasm has not been rebuilt \
             since this check was added. Run plugins/agents-ui/build.sh and commit \
             pkg/agents-ui.wasm and agents-ui.sources."
        )
    });
    assert_eq!(
        recorded.trim(),
        sources_hash(),
        "pkg/agents-ui.wasm is stale: run plugins/agents-ui/build.sh and commit \
         pkg/agents-ui.wasm and agents-ui.sources"
    );
}

#[test]
fn every_file_compiled_in_from_elsewhere_is_hashed() {
    // Broken, a third shared file could be compiled into the component
    // without its changes ever making the check above fail.
    let mut found = Vec::new();
    for f in own_files() {
        let text = std::fs::read_to_string(dir().join(&f)).unwrap();
        for l in text.lines() {
            if let Some(p) = l
                .trim()
                .strip_prefix("#[path = \"")
                .and_then(|r| r.strip_suffix("\"]"))
            {
                // Paths are relative to src/; the list is to the crate.
                found.push(p.strip_prefix("../").unwrap_or(p).to_owned());
            }
        }
    }
    found.sort();
    assert_eq!(found, SHARED);
    let script = std::fs::read_to_string(dir().join("build.sh")).unwrap();
    for f in SHARED {
        assert!(script.contains(f), "build.sh does not hash {f}");
    }
}

#[test]
fn the_copied_placeholder_rule_is_the_services_own() {
    // Broken, the window would offer to resume a row that only stands for a
    // pane or a process, because the service named such rows another way.
    let rule = |file: &str| {
        let text = std::fs::read_to_string(dir().join(file)).unwrap();
        let from = text
            .find("pub fn is_placeholder(")
            .unwrap_or_else(|| panic!("{file} has no is_placeholder"));
        let end = text[from..].find("\n}").unwrap();
        text[from..from + end].to_owned()
    };
    assert_eq!(rule("src/registry.rs"), rule("../agents/src/registry.rs"));
}
