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
    let (recorded, authored): (Vec<_>, Vec<_>) = cases
        .iter()
        .partition(|c| c.meta.id.starts_with("recorded/"));
    // Spec section 13 item 3: at least 60 cases, at least 5 recorded sessions.
    assert!(
        authored.len() >= 60,
        "{} hand-authored cases",
        authored.len()
    );
    assert!(recorded.len() >= 5, "{} recorded sessions", recorded.len());
    for c in &authored {
        assert!(!c.stream.is_empty(), "{} has an empty stream", c.meta.id);
        assert_eq!(c.meta.licence, "Apache-2.0", "{}", c.meta.id);
        assert!(
            c.meta.provenance.contains("hand-written"),
            "{} provenance",
            c.meta.id
        );
        // Every hand-authored case cites a specification.
        let d = &c.meta.description;
        assert!(
            [
                "ECMA-48", "xterm", "VT510", "DEC", "UAX", "UTS", "Unicode", "OSC 8", "semantic",
                "spec", "Kitty", "ITU"
            ]
            .iter()
            .any(|s| d.contains(s)),
            "{} has no spec citation",
            c.meta.id
        );
    }
    for c in &recorded {
        assert!(
            c.dir.join("record.toml").is_file(),
            "{} has no session script",
            c.meta.id
        );
        assert!(c.meta.tags.iter().any(|t| t == "recorded"), "{}", c.meta.id);
    }
    // Phase 1 feature areas (spec section 11 via section 4) each have a case.
    let tags: std::collections::BTreeSet<&str> = cases
        .iter()
        .flat_map(|c| c.meta.tags.iter().map(String::as_str))
        .collect();
    for t in [
        "cursor",
        "cup",
        "erase",
        "ech",
        "ich",
        "dch",
        "il",
        "dl",
        "scroll-region",
        "decslrm",
        "origin",
        "wrap",
        "tabs",
        "sgr",
        "colon",
        "underline",
        "charset",
        "alt-screen",
        "save-cursor",
        "irm",
        "rep",
        "wide",
        "combining",
        "emoji",
        "resize",
        "title",
        "hyperlink",
        "osc133",
        "decrqm",
        "sync",
    ] {
        assert!(tags.contains(t), "no case tagged {t}");
    }
    // The allow-list (empty in Phase 0) holds explained divergences only:
    // `load_allow_list` rejects an entry without reason or spec; here every
    // entry must name an existing case and checkpoint and a non-empty field,
    // so no entry can silence a whole case or the whole corpus.
    let allow = diff::load_allow_list(&corpus::default_corpus_dir()).unwrap();
    for a in &allow {
        let case = cases
            .iter()
            .find(|c| c.meta.id == a.case)
            .unwrap_or_else(|| panic!("allow.toml names unknown case {}", a.case));
        assert!(
            !a.field.is_empty(),
            "allow.toml entry for {} has no field",
            a.case
        );
        let cp = a
            .checkpoint
            .as_deref()
            .unwrap_or_else(|| panic!("allow.toml entry for {} has no checkpoint", a.case));
        assert!(
            cp == "end"
                || case
                    .meta
                    .events
                    .iter()
                    .any(|e| e.name.as_deref() == Some(cp)),
            "allow.toml: {} has no checkpoint {cp}",
            a.case
        );
    }
}

#[test]
fn oracle_meets_spec_expectations_or_deviation_is_recorded() {
    if !oracle_or_skip() {
        return;
    }
    let root = corpus::default_corpus_dir();
    let make = |s| EngineKind::Oracle.build(s);
    let rep = hermitty_vt_conformance::expect::run(&cases(), &make)
        .unwrap()
        .unwrap();
    let devs = hermitty_vt_conformance::expect::load_deviations(&root).unwrap();
    let text = hermitty_vt_conformance::expect::render(&rep, &devs, "oracle");
    println!("{text}");
    assert!(rep.checked >= 250, "{} expectations", rep.checked);
    for f in &rep.mismatches {
        assert!(
            hermitty_vt_conformance::expect::is_recorded(&devs, f),
            "unrecorded oracle deviation: {f:?}"
        );
    }
    // Every recorded deviation still happens (the list does not go stale).
    for d in &devs {
        assert!(
            rep.mismatches
                .iter()
                .any(|f| f.case == d.case && f.at == d.at && f.label.starts_with(&d.label)),
            "stale deviation {d:?}"
        );
    }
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
