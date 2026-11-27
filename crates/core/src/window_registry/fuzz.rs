//! Fuzz target bodies, shared by the cargo-fuzz binaries in `fuzz/` and
//! the crate's stable replay test over `fuzz/seeds/` and
//! `fuzz/regressions/`. A body must never panic on any input.

use super::{
    MAX_ADOPTED, MAX_FILE_BYTES, MAX_PANES, MAX_WINDOWS, VERSION, VERSION_NO_MARK, WindowKind,
    decode, encode,
};

/// Any bytes as a record file: the reader refuses them or accepts them,
/// and what it accepts is within the bounds and encodes back to the same
/// bytes. A file of an older version reads the same from its new form; one
/// of the first version, which has no mark of a quit, reads without it.
pub fn registry_decode(data: &[u8]) {
    let Ok(doc) = decode(data) else {
        return;
    };
    assert!(data.len() <= MAX_FILE_BYTES, "an accepted file is small");
    assert!(doc.windows.len() <= MAX_WINDOWS, "windows");
    assert!(doc.adopted.len() <= MAX_ADOPTED, "adopted records");
    let panes: usize = doc
        .windows
        .iter()
        .map(|w| match &w.kind {
            WindowKind::Plain { panes, .. } => panes.len(),
            _ => 0,
        })
        .sum();
    assert!(panes <= MAX_PANES, "panes");
    let again = encode(&doc).expect("an accepted record encodes");
    if data[8..12] == VERSION.to_le_bytes() {
        assert_eq!(again, data, "one written form");
    } else {
        if data[8..12] == VERSION_NO_MARK.to_le_bytes() {
            assert!(!doc.quit, "a first-version record holds no mark");
        }
        assert_eq!(
            decode(&again).as_ref(),
            Ok(&doc),
            "the same in the new form"
        );
    }
}
