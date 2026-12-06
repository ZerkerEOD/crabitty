//! Fuzz target bodies (docs/specs/remote-sessions.md 23.4), shared by
//! the cargo-fuzz binaries in `fuzz/` and the crate's stable replay
//! test over `fuzz/seeds/` and `fuzz/regressions/`. Each body must never
//! panic on any input.

/// Event envelopes: an accepted event must serialise to JSON that parses
/// back to the same event, within the caps.
pub fn event_json(data: &[u8]) {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    let l = crate::EventLimits::default();
    if let Ok(e) = crate::Event::from_json(s, &l) {
        let j = e.to_json();
        let back = crate::Event::from_json(&j, &l).expect("an accepted event re-parses");
        assert_eq!(back, e, "round trip");
        assert_eq!(back.to_json(), j, "stable form");
    }
}

/// Outbox journal segments: replayed into an in-memory journal state.
pub fn outbox_segment(data: &[u8]) {
    let _ = crate::outbox::replay_segment(data);
}

/// `[notify]` rules, channels and triggers; the rule set must stay
/// within its limits, and evaluating an event against it must not panic.
pub fn rules_toml(data: &[u8]) {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(t) = s.parse::<toml::Table>() else {
        return;
    };
    let (mut rs, _) = crate::RuleSet::load(&t);
    assert!(rs.rules().len() <= crate::MAX_RULES + crate::RuleSet::default_rules().len());
    assert!(rs.channels().len() <= crate::MAX_CHANNELS + crate::BUILTIN_CHANNELS.len());
    assert!(rs.triggers().len() <= crate::MAX_TRIGGERS);
    rs.set_zone(std::sync::Arc::new(crate::Zone::utc()));
    let mut e = crate::Event::new(
        crate::EventKind::CommandFinished,
        crate::Origin::Daemon,
        crate::HostRef {
            id: "0123456789abcdef".into(),
            label: "host".into(),
            tags: vec!["prod".into()],
        },
        1_763_301_787_412,
    );
    e.data.insert("exit_code".into(), 2.into());
    e.data.insert("duration_ms".into(), 60_000.into());
    let mut cd = crate::Cooldowns::default();
    let now = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_763_301_787_412);
    let _ = rs.evaluate(&e, &crate::Facts::default(), now, &mut cd);
    let _ = rs.triggers().matches("deploy", "Deployment succeeded");
}
