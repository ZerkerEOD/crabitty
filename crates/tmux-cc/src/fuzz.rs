//! Fuzz target bodies (docs/specs/remote-sessions.md 23.4), shared by
//! the cargo-fuzz binaries in `fuzz/` and the crate's stable replay
//! test over `fuzz/seeds/` and `fuzz/regressions/`. Each body must never
//! panic on any input. Owner: WP-TMUX; WP-0 wrote them over the
//! skeleton's stubs.

/// Control-mode output, including layouts (ADR 0107).
pub fn control(data: &[u8]) {
    let mut p = crate::ControlParser::default();
    let _ = p.feed(data);
    if let Ok(s) = std::str::from_utf8(data) {
        let _ = crate::layout_to_tree(s);
    }
}
