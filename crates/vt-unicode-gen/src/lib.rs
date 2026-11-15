//! Generator for vt-core's Unicode tables (docs/specs/vt-core.md section 10).
//!
//! Reads the pinned Unicode 18.0.0 UCD files from a local cache directory and
//! renders the committed outputs:
//!
//! - `crates/vt-core/src/unicode/tables.rs`: a three-level lookup table of
//!   packed per-code-point classes (width code, Grapheme_Cluster_Break,
//!   Extended_Pictographic, Indic_Conjunct_Break, Emoji);
//! - `crates/vt-core/tests/data/`: `GraphemeBreakTest.txt` and
//!   `EastAsianWidth.txt` verbatim, the fully-qualified subset of
//!   `emoji-test.txt`, and the Unicode License v3 text.
//!
//! Implemented only from UAX #11, UAX #29, UAX #44 and UTS #51 and the data
//! files themselves.

#![forbid(unsafe_code)]

pub mod emit;
pub mod policy;
pub mod store;
pub mod trie;
pub mod ucd;

use std::path::{Path, PathBuf};

/// Error type of the tool.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// One file the generator owns, relative to the repository root.
#[derive(Clone, Debug)]
pub struct Output {
    /// Path relative to the repository root, `/`-separated.
    pub path: &'static str,
    /// Exact contents.
    pub contents: String,
}

/// The generated table module.
pub const TABLES_RS: &str = "crates/vt-core/src/unicode/tables.rs";

/// The repository root, from this crate's location.
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

/// Everything `generate` writes, plus the table for reporting.
pub fn render(
    manifest: &store::Manifest,
    cache: &Path,
) -> Result<(Vec<Output>, trie::Trie), BoxError> {
    let read = |name: &str| -> Result<String, BoxError> {
        store::read_verified(cache, manifest.entry(name)?)
    };
    let eaw = read("EastAsianWidth.txt")?;
    let gc = read("DerivedGeneralCategory.txt")?;
    let core = read("DerivedCoreProperties.txt")?;
    let gcb = read("GraphemeBreakProperty.txt")?;
    let emoji = read("emoji-data.txt")?;
    let gcb_test = read("GraphemeBreakTest.txt")?;
    let emoji_test = read("emoji-test.txt")?;

    let props = ucd::parse(&ucd::Sources {
        east_asian_width: &eaw,
        general_category: &gc,
        core_properties: &core,
        grapheme_break: &gcb,
        emoji_data: &emoji,
    })?;
    let values: Vec<u16> = props
        .iter()
        .enumerate()
        .map(|(cp, p)| policy::class(cp as u32, p))
        .collect();
    let table = trie::build(&values)?;

    let outputs = vec![
        Output {
            path: TABLES_RS,
            contents: emit::tables_rs(manifest, &table),
        },
        Output {
            path: "crates/vt-core/tests/data/GraphemeBreakTest.txt",
            contents: gcb_test,
        },
        Output {
            path: "crates/vt-core/tests/data/EastAsianWidth.txt",
            contents: eaw,
        },
        Output {
            path: "crates/vt-core/tests/data/emoji-test-fully-qualified.txt",
            contents: emit::emoji_test_subset(&emoji_test),
        },
        Output {
            path: "crates/vt-core/tests/data/UNICODE-LICENSE.txt",
            contents: store::UNICODE_LICENSE.to_string(),
        },
    ];
    Ok((outputs, table))
}

/// Compares the rendered outputs with the files under `root`. Returns the
/// paths that differ or are missing.
pub fn diff(root: &Path, outputs: &[Output]) -> Vec<String> {
    outputs
        .iter()
        .filter(|o| std::fs::read(root.join(o.path)).ok().as_deref() != Some(o.contents.as_bytes()))
        .map(|o| o.path.to_string())
        .collect()
}

/// Writes the outputs under `root`.
pub fn write(root: &Path, outputs: &[Output]) -> Result<(), BoxError> {
    for o in outputs {
        let path = root.join(o.path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, &o.contents)
            .map_err(|e| format!("writing {}: {e}", path.display()))?;
    }
    Ok(())
}
