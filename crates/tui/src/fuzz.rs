//! Fuzz target bodies (docs/specs/remote-sessions.md 23.4), shared by
//! the cargo-fuzz binaries in `fuzz/` and the crate's stable replay
//! test over `fuzz/seeds/` and `fuzz/regressions/`. Each body must never
//! panic on any input. Owner: WP-TUIR; WP-0 wrote them over the
//! skeleton's stubs.

/// Outer-terminal input: keys, mouse, paste, focus, probe replies.
pub fn outer_input(data: &[u8]) {
    let now = std::time::Instant::now();
    let mut d = crate::InputDecoder::default();
    let _ = d.feed(data, now);
    let _ = d.timeout(now);
    let mut p = crate::Probe::new(now);
    let _ = p.feed(data, now);
}
