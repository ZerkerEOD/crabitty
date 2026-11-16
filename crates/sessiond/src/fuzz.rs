//! Fuzz target bodies (docs/specs/remote-sessions.md 23.4), shared by
//! the cargo-fuzz binaries in `fuzz/` and the crate's stable replay
//! test over `fuzz/seeds/` and `fuzz/regressions/`. Each body must never
//! panic on any input. Owner: WP-STREAM, WP-PHOST, WP-PERSIST; WP-0 wrote them over the
//! skeleton's stubs.

/// The bridge preamble (WP-STREAM).
pub fn bridge_preamble(data: &[u8]) {
    if let Ok(b) = <&[u8; hermitty_session_transport::preamble::PREAMBLE_LEN]>::try_from(data) {
        let _ = hermitty_session_transport::preamble::parse(b);
    }
}

/// Hook calls (WP-PHOST).
pub fn hook_payload(data: &[u8]) {
    // WP-PHOST: the hook payload checks once they exist.
    let _ = data;
}

/// Persisted layout files (WP-PERSIST).
pub fn persisted_layout(data: &[u8]) {
    // WP-PERSIST: the layout file reader once it exists.
    let _ = data;
}
