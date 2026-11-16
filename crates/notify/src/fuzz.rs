//! Fuzz target bodies (docs/specs/remote-sessions.md 23.4), shared by
//! the cargo-fuzz binaries in `fuzz/` and the crate's stable replay
//! test over `fuzz/seeds/` and `fuzz/regressions/`. Each body must never
//! panic on any input. Owner: WP-NOTIFY; WP-0 wrote them over the
//! skeleton's stubs.

/// Event envelopes.
pub fn event_json(data: &[u8]) {
    if let Ok(s) = std::str::from_utf8(data) {
        let _ = crate::Event::from_json(s, &crate::EventLimits::default());
    }
}

/// Outbox journal segments.
pub fn outbox_segment(data: &[u8]) {
    // WP-NOTIFY: the segment reader once it exists.
    let _ = data;
}

/// `[notify]` rules, channels and triggers.
pub fn rules_toml(data: &[u8]) {
    if let Ok(s) = std::str::from_utf8(data)
        && let Ok(t) = s.parse::<toml::Table>()
    {
        let _ = crate::RuleSet::load(&t);
    }
}
