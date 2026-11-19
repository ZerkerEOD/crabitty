//! Replays every committed seed (`../seeds/<target>/`) and every minimised
//! crasher (`../regressions/<target>/`) through the same target bodies the
//! libFuzzer binaries use. Runs on stable: `cargo test` in this directory.

use std::path::{Path, PathBuf};

use crabitty_vt_core_fuzz_harness::TARGETS;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("harness lives inside the fuzz directory")
        .to_path_buf()
}

fn inputs(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && !p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with('.') || n.ends_with(".md"))
        })
        .collect();
    v.sort();
    v
}

/// Runs each input in its own panic boundary so one failure reports every
/// failing file, not just the first.
fn replay(kind: &str) -> usize {
    let mut failures = Vec::new();
    let mut total = 0;
    for (name, f) in TARGETS {
        for path in inputs(&root().join(kind).join(name)) {
            let data = std::fs::read(&path).expect("readable input");
            total += 1;
            if std::panic::catch_unwind(|| f(&data)).is_err() {
                failures.push(path.display().to_string());
            }
        }
    }
    assert!(
        failures.is_empty(),
        "failing {kind} inputs:\n{}",
        failures.join("\n")
    );
    total
}

#[test]
fn seeds_pass() {
    let n = replay("seeds");
    assert!(
        n >= TARGETS.len(),
        "expected seeds for every target, found {n}"
    );
}

#[test]
fn regressions_pass() {
    replay("regressions");
}

#[test]
fn every_target_has_seed_and_regression_directories() {
    for (name, _) in TARGETS {
        assert!(
            root().join("seeds").join(name).is_dir(),
            "seeds/{name} missing"
        );
        assert!(
            root().join("regressions").join(name).is_dir(),
            "regressions/{name} missing"
        );
    }
}

#[test]
fn empty_and_tiny_inputs_pass() {
    for (_, f) in TARGETS {
        f(&[]);
        f(&[0]);
        f(&[0xFF; 3]);
    }
}
