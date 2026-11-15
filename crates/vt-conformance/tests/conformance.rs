//! End-to-end tests of the differential rig.
//!
//! `null_engine_fails_conformance` is the Phase 0 exit evidence (spec section
//! 9, item 18): the rig runs the corpus against the oracle and `NullEngine`
//! fails it. The test passes when the failures are detected, so `cargo test`
//! stays green. It skips when the oracle is not cached.

use hermitty_vt_conformance::diff::{self, Factory};
use hermitty_vt_conformance::{BoxError, EngineKind, corpus, ghostty};
use hermitty_vt_core::{CellState, CursorState, Engine, Mode, NullEngine, Screen, Size};

fn cases() -> Vec<corpus::Case> {
    corpus::load_all(&corpus::default_corpus_dir()).expect("corpus loads")
}

fn oracle_or_skip() -> bool {
    ghostty::ready_or_skip()
}

#[test]
fn corpus_is_well_formed() {
    let cases = cases();
    assert!(
        (5..=10).contains(&cases.len()),
        "starter corpus has {} cases",
        cases.len()
    );
    for c in &cases {
        assert!(c.meta.id.starts_with("basic/"), "{}", c.meta.id);
        assert!(!c.stream.is_empty(), "{} has an empty stream", c.meta.id);
        assert_eq!(c.meta.licence, "Apache-2.0", "{}", c.meta.id);
    }
    assert!(
        diff::load_allow_list(&corpus::default_corpus_dir())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn null_engine_fails_conformance() {
    if !oracle_or_skip() {
        return;
    }
    let reference = |s| EngineKind::Oracle.build(s);
    let candidate = |s| EngineKind::Null.build(s);
    let report = diff::run_corpus(&cases(), &reference, &candidate, &[]).unwrap();
    println!("{}", report.render());

    assert_eq!(report.skipped(), 0, "every case was compared");
    assert!(!report.conforms(), "NullEngine must not conform");
    assert_eq!(
        report.failed(),
        report.cases.len(),
        "NullEngine must fail every case"
    );
    let all: Vec<_> = report
        .cases
        .iter()
        .flat_map(|c| &c.checkpoints)
        .flat_map(|cp| &cp.divergences)
        .collect();
    // The kinds of divergence the rig must be able to see.
    for field in [
        "cell[0,0].text",
        "cursor.col",
        ".fg",
        ".width",
        "replies",
        "screen",
        "modes.unknown_to_candidate",
        "row[0].wrapped",
    ] {
        assert!(
            all.iter().any(|d| d.field.contains(field)),
            "no divergence on {field}"
        );
    }
}

#[test]
fn oracle_agrees_with_itself() {
    if !oracle_or_skip() {
        return;
    }
    let make = |s| EngineKind::Oracle.build(s);
    let report = diff::run_corpus(&cases(), &make, &make, &[]).unwrap();
    assert!(report.conforms(), "{}", report.render());
}

#[test]
fn feeding_byte_by_byte_matches_bulk_in_oracle() {
    // Chunking invariance (report 18 self-test): split points must not matter.
    if !oracle_or_skip() {
        return;
    }
    for case in cases() {
        let size = Size::new(case.meta.cols, case.meta.rows);
        let mut bulk = EngineKind::Oracle.build(size).unwrap().unwrap();
        let mut bytewise = EngineKind::Oracle.build(size).unwrap().unwrap();
        bulk.feed(&case.stream);
        for b in &case.stream {
            bytewise.feed(std::slice::from_ref(b));
        }
        let a = hermitty_vt_conformance::snapshot::Snapshot::capture(bulk.as_mut());
        let b = hermitty_vt_conformance::snapshot::Snapshot::capture(bytewise.as_mut());
        let d = diff::compare(&a, &b);
        assert!(d.is_empty(), "{}: {d:#?}", case.meta.id);
    }
}

/// A fake engine that prints one fixed character, so divergence detection can
/// be tested without the oracle.
struct OneCell(NullEngine);

impl Engine for OneCell {
    fn name(&self) -> &str {
        "one-cell"
    }
    fn reset(&mut self) {}
    fn resize(&mut self, size: Size) {
        self.0.resize(size);
    }
    fn feed(&mut self, bytes: &[u8]) {
        self.0.feed(bytes);
    }
    fn at_ground(&self) -> bool {
        true
    }
    fn take_replies(&mut self) -> Vec<u8> {
        b"\x1b[0n".to_vec()
    }
    fn size(&self) -> Size {
        self.0.size()
    }
    fn cursor(&self) -> CursorState {
        CursorState {
            col: 1,
            ..self.0.cursor()
        }
    }
    fn active_screen(&self) -> Screen {
        Screen::Primary
    }
    fn mode(&self, _mode: Mode) -> Option<bool> {
        Some(true)
    }
    fn cell(&self, row: u16, col: u16) -> Option<CellState> {
        let mut c = self.0.cell(row, col)?;
        if (row, col) == (0, 0) {
            c.text = "x".into();
        }
        Some(c)
    }
    fn row_wrapped(&self, row: u16) -> Option<bool> {
        self.0.row_wrapped(row)
    }
}

#[test]
fn runner_detects_divergence_offline() {
    let reference = |s: Size| -> Result<Option<Box<dyn Engine>>, BoxError> {
        Ok(Some(Box::new(OneCell(NullEngine::new(s)))))
    };
    let null = |s| EngineKind::Null.build(s);
    let (r, n): (Factory<'_>, Factory<'_>) = (&reference, &null);

    let same = diff::run_corpus(&cases(), n, n, &[]).unwrap();
    assert!(same.conforms(), "null vs null must agree");

    let report = diff::run_corpus(&cases(), r, n, &[]).unwrap();
    assert!(!report.conforms());
    let text = report.render();
    assert!(text.contains("FAIL basic/plain-text"), "{text}");
    let fields: Vec<&str> = report
        .cases
        .iter()
        .flat_map(|c| &c.checkpoints)
        .flat_map(|cp| &cp.divergences)
        .map(|d| d.field.as_str())
        .collect();
    assert!(fields.contains(&"cell[0,0].text"));
    assert!(fields.contains(&"replies"));
    assert!(fields.contains(&"cursor.col"));
    // Every reference mode is Some(true) and null knows none.
    assert!(fields.contains(&"modes.unknown_to_candidate"));
}

#[test]
fn allow_list_suppresses_matching_divergences() {
    let reference = |s: Size| -> Result<Option<Box<dyn Engine>>, BoxError> {
        Ok(Some(Box::new(OneCell(NullEngine::new(s)))))
    };
    let null = |s| EngineKind::Null.build(s);
    let case = cases()
        .into_iter()
        .find(|c| c.meta.id == "basic/plain-text")
        .unwrap();
    let allow: Vec<diff::Allow> = toml::from_str::<toml::Table>(
        r#"
        [[allow]]
        case = "basic/plain-text"
        field = ""
        reason = "test: everything"
        spec = "n/a (unit test)"
        "#,
    )
    .unwrap()["allow"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.clone().try_into().unwrap())
        .collect();
    let res = diff::run_case(&case, &reference, &null, &allow).unwrap();
    assert!(res.passed());
    assert!(res.checkpoints.iter().all(|c| c.allowed > 0));
}

#[test]
fn vt_core_engine_runs_through_the_rig_offline() {
    // The Phase 1 stub engine must already be drivable end to end: every
    // case replays and snapshots without panicking. It is not expected to
    // conform yet.
    let vt = |s| EngineKind::VtCore.build(s);
    let report = diff::run_corpus(&cases(), &vt, &vt, &[]).unwrap();
    assert_eq!(report.candidate, "vt-core");
    assert!(report.conforms(), "an engine must agree with itself");
    assert_eq!(EngineKind::parse("vt-core"), Some(EngineKind::VtCore));
}
