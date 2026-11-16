//! Fuzz target bodies (docs/specs/remote-sessions.md 23.4), shared by
//! the cargo-fuzz binaries in `fuzz/` and the crate's stable replay
//! test over `fuzz/seeds/` and `fuzz/regressions/`. Each body must never
//! panic on any input. Owner: WP-RELAYC; WP-0 wrote them over the
//! skeleton's stubs.

/// Relay answers: inbox JSON and sealed blobs.
pub fn relay_answers(data: &[u8]) {
    // WP-RELAYC: the inbox and notice parsers once they exist.
    let _ = data;
}
