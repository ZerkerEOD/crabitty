//! Fuzz target bodies (docs/specs/remote-sessions.md 23.4), shared by
//! the cargo-fuzz binaries in `fuzz/` and the crate's stable replay
//! test over `fuzz/seeds/` and `fuzz/regressions/`. Each body must never
//! panic on any input. Owner: WP-PROTO; WP-0 wrote them over the
//! skeleton's stubs.

/// Frame headers, fragmentation and lanes.
pub fn frames(data: &[u8]) {
    let mut d = crate::Decoder::new(crate::Limits::default());
    if d.push(data).is_ok() {
        while let Ok(Some(_)) = d.next() {}
    }
}

/// History pages.
pub fn history_page(data: &[u8]) {
    let _ = crate::snapshot::decode_page(data, &crate::Limits::default());
}

/// Layout documents.
pub fn layout_doc(data: &[u8]) {
    if let Ok(doc) = postcard::from_bytes::<crate::layout::LayoutDoc>(data) {
        let _ = doc.validate(&crate::Limits::default());
    }
}

/// Every message kind, both directions (postcard bodies).
pub fn messages(data: &[u8]) {
    let _ = postcard::from_bytes::<crate::Message>(data);
}

/// The record stream.
pub fn records(data: &[u8]) {
    for r in crate::records::RecordReader::new(data) {
        if r.is_err() {
            break;
        }
    }
}

/// The snapshot container and sections, into `restore_state`.
pub fn snapshot(data: &[u8]) {
    let _ = crate::snapshot::decode(data, &crate::Limits::default());
}

/// Zstd bodies under the per-kind output cap and the 1:256 ratio.
pub fn zstd_bounded(data: &[u8]) {
    // WP-PROTO: the bounded decompressor once it exists (RUSTSEC-2026-0344:
    // only with ruzstd 0.9.1 or later).
    let _ = data;
}
