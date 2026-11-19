//! The differential runner: replay a corpus case into a reference engine (the
//! oracle) and a candidate engine, compare normalised snapshots at every
//! checkpoint, and report each divergence by field.

use std::fmt::Write as _;
use std::path::Path;

use crabitty_vt_core::{CellState, Engine, Size};
use serde::Deserialize;

use crate::BoxError;
use crate::corpus::{Case, EventKind};
use crate::snapshot::{Snapshot, TRACKED_MODES};

/// Builds a fresh engine of the given size; `Ok(None)` means unavailable.
pub type Factory<'a> = &'a dyn Fn(Size) -> Result<Option<Box<dyn Engine>>, BoxError>;

/// How many divergences per checkpoint the text report lists in full.
const LIST_LIMIT: usize = 12;

/// One field that differs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Divergence {
    /// Field path, for example `cell[1,0].fg` or `cursor.col`.
    pub field: String,
    /// Reference value.
    pub expected: String,
    /// Candidate value.
    pub actual: String,
}

/// Result of one checkpoint.
#[derive(Clone, Debug)]
pub struct CheckpointResult {
    /// Checkpoint name.
    pub name: String,
    /// Byte offset into the stream.
    pub offset: usize,
    /// Divergences not covered by the allow-list.
    pub divergences: Vec<Divergence>,
    /// Divergences covered by the allow-list.
    pub allowed: usize,
    /// Reference screen text, for the report.
    pub expected_text: String,
    /// Candidate screen text, for the report.
    pub actual_text: String,
}

/// Result of one case.
#[derive(Clone, Debug)]
pub struct CaseResult {
    /// Case id.
    pub id: String,
    /// Set when the case was not compared, with the reason.
    pub skipped: Option<String>,
    /// Per-checkpoint results.
    pub checkpoints: Vec<CheckpointResult>,
}

impl CaseResult {
    /// Divergences across all checkpoints.
    pub fn divergence_count(&self) -> usize {
        self.checkpoints.iter().map(|c| c.divergences.len()).sum()
    }

    /// Compared and found no unexplained divergence.
    pub fn passed(&self) -> bool {
        self.skipped.is_none() && self.divergence_count() == 0
    }
}

/// Result of a corpus run.
#[derive(Clone, Debug)]
pub struct Report {
    /// Reference engine name.
    pub reference: String,
    /// Candidate engine name.
    pub candidate: String,
    /// Per-case results, in corpus order.
    pub cases: Vec<CaseResult>,
}

impl Report {
    /// Cases compared and failing.
    pub fn failed(&self) -> usize {
        self.cases
            .iter()
            .filter(|c| c.skipped.is_none() && !c.passed())
            .count()
    }

    /// Cases compared and passing.
    pub fn passed(&self) -> usize {
        self.cases.iter().filter(|c| c.passed()).count()
    }

    /// Cases not compared.
    pub fn skipped(&self) -> usize {
        self.cases.iter().filter(|c| c.skipped.is_some()).count()
    }

    /// Total unexplained divergences.
    pub fn divergences(&self) -> usize {
        self.cases.iter().map(CaseResult::divergence_count).sum()
    }

    /// True only if at least one case was compared and none failed.
    pub fn conforms(&self) -> bool {
        self.failed() == 0 && self.passed() > 0
    }

    /// Human-readable report.
    pub fn render(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(
            s,
            "conformance: candidate `{}` vs reference `{}`",
            self.candidate, self.reference
        );
        for case in &self.cases {
            if let Some(why) = &case.skipped {
                let _ = writeln!(s, "\nSKIP {}: {why}", case.id);
                continue;
            }
            if case.passed() {
                let _ = writeln!(s, "\nPASS {}", case.id);
                continue;
            }
            let _ = writeln!(
                s,
                "\nFAIL {} ({} divergences)",
                case.id,
                case.divergence_count()
            );
            for cp in case
                .checkpoints
                .iter()
                .filter(|c| !c.divergences.is_empty())
            {
                let _ = writeln!(
                    s,
                    "  checkpoint `{}` at byte {}: {} divergences{}",
                    cp.name,
                    cp.offset,
                    cp.divergences.len(),
                    if cp.allowed > 0 {
                        format!(" ({} more allow-listed)", cp.allowed)
                    } else {
                        String::new()
                    }
                );
                for d in cp.divergences.iter().take(LIST_LIMIT) {
                    let _ = writeln!(
                        s,
                        "    {:<34} expected {:<22} got {}",
                        d.field, d.expected, d.actual
                    );
                }
                if cp.divergences.len() > LIST_LIMIT {
                    let _ = writeln!(s, "    ... and {} more", cp.divergences.len() - LIST_LIMIT);
                }
                let _ = writeln!(s, "    screen (reference | candidate):");
                let exp: Vec<&str> = cp.expected_text.lines().collect();
                let act: Vec<&str> = cp.actual_text.lines().collect();
                let width = exp
                    .iter()
                    .map(|l| l.chars().count())
                    .max()
                    .unwrap_or(0)
                    .max(8);
                for i in 0..exp.len().max(act.len()) {
                    let e = exp.get(i).copied().unwrap_or("");
                    let a = act.get(i).copied().unwrap_or("");
                    let pad = width - e.chars().count().min(width);
                    let _ = writeln!(s, "      |{e}{}| |{a}|", " ".repeat(pad));
                }
            }
        }
        let _ = writeln!(
            s,
            "\nsummary: {} passed, {} failed, {} skipped, {} divergences",
            self.passed(),
            self.failed(),
            self.skipped(),
            self.divergences()
        );
        s
    }
}

/// An allow-listed, explained divergence. Every entry needs a reason and a
/// specification reference (ADR 0118).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Allow {
    /// Case id.
    pub case: String,
    /// Checkpoint name; all checkpoints if absent.
    #[serde(default)]
    pub checkpoint: Option<String>,
    /// Field path prefix, for example `cell[0,5]`.
    pub field: String,
    /// Why the difference is intended.
    pub reason: String,
    /// The specification section that justifies it.
    pub spec: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowFile {
    #[serde(default)]
    allow: Vec<Allow>,
}

/// Loads `allow.toml` from the corpus root if present.
pub fn load_allow_list(corpus_root: &Path) -> Result<Vec<Allow>, BoxError> {
    let path = corpus_root.join("allow.toml");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let file: AllowFile = toml::from_str(&std::fs::read_to_string(&path)?)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    for a in &file.allow {
        if a.reason.trim().is_empty() || a.spec.trim().is_empty() {
            return Err(format!(
                "{}: entry for {} needs reason and spec",
                path.display(),
                a.case
            )
            .into());
        }
    }
    Ok(file.allow)
}

fn fmt_bytes(b: &[u8]) -> String {
    let mut s = String::from("\"");
    for &c in b {
        match c {
            0x1b => s.push_str("\\e"),
            b'\r' => s.push_str("\\r"),
            b'\n' => s.push_str("\\n"),
            0x20..=0x7e if c != b'"' && c != b'\\' => s.push(c as char),
            _ => {
                let _ = write!(s, "\\x{c:02x}");
            }
        }
    }
    s.push('"');
    s
}

fn fmt_attrs(a: &crabitty_vt_core::Attributes) -> String {
    let names = [
        (a.bold, "bold"),
        (a.faint, "faint"),
        (a.italic, "italic"),
        (a.blink, "blink"),
        (a.inverse, "inverse"),
        (a.invisible, "invisible"),
        (a.strikethrough, "strikethrough"),
        (a.overline, "overline"),
    ];
    let set: Vec<&str> = names
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, n)| *n)
        .collect();
    if set.is_empty() {
        "none".into()
    } else {
        set.join("+")
    }
}

fn push<T: std::fmt::Debug + PartialEq>(out: &mut Vec<Divergence>, field: String, e: &T, a: &T) {
    if e != a {
        out.push(Divergence {
            field,
            expected: format!("{e:?}"),
            actual: format!("{a:?}"),
        });
    }
}

fn compare_cell(out: &mut Vec<Divergence>, r: usize, c: usize, e: &CellState, a: &CellState) {
    let f = |name: &str| format!("cell[{r},{c}].{name}");
    push(out, f("text"), &e.text, &a.text);
    push(out, f("width"), &e.width, &a.width);
    push(out, f("fg"), &e.style.fg, &a.style.fg);
    push(out, f("bg"), &e.style.bg, &a.style.bg);
    push(
        out,
        f("underline_color"),
        &e.style.underline_color,
        &a.style.underline_color,
    );
    if e.style.attributes != a.style.attributes {
        out.push(Divergence {
            field: f("attributes"),
            expected: fmt_attrs(&e.style.attributes),
            actual: fmt_attrs(&a.style.attributes),
        });
    }
    push(out, f("underline"), &e.style.underline, &a.style.underline);
}

/// Field-by-field comparison of a reference (`expected`) and a candidate
/// (`actual`) snapshot.
pub fn compare(expected: &Snapshot, actual: &Snapshot) -> Vec<Divergence> {
    let mut out = Vec::new();
    push(&mut out, "size".into(), &expected.size, &actual.size);
    push(
        &mut out,
        "cursor.col".into(),
        &expected.cursor.col,
        &actual.cursor.col,
    );
    push(
        &mut out,
        "cursor.row".into(),
        &expected.cursor.row,
        &actual.cursor.row,
    );
    push(
        &mut out,
        "cursor.pending_wrap".into(),
        &expected.cursor.pending_wrap,
        &actual.cursor.pending_wrap,
    );
    push(
        &mut out,
        "cursor.visible".into(),
        &expected.cursor.visible,
        &actual.cursor.visible,
    );
    push(&mut out, "screen".into(), &expected.screen, &actual.screen);
    push(
        &mut out,
        "at_ground".into(),
        &expected.at_ground,
        &actual.at_ground,
    );
    if expected.replies != actual.replies {
        out.push(Divergence {
            field: "replies".into(),
            expected: fmt_bytes(&expected.replies),
            actual: fmt_bytes(&actual.replies),
        });
    }
    let blank = Some(CellState::blank());
    for (r, (er, ar)) in expected.rows.iter().zip(&actual.rows).enumerate() {
        if er.wrapped.is_some() && er.wrapped != ar.wrapped {
            push(
                &mut out,
                format!("row[{r}].wrapped"),
                &er.wrapped,
                &ar.wrapped,
            );
        }
        for (c, (ec, ac)) in er.cells.iter().zip(&ar.cells).enumerate() {
            let ec = ec.as_ref().or(blank.as_ref()).cloned().unwrap_or_default();
            let ac = ac.as_ref().or(blank.as_ref()).cloned().unwrap_or_default();
            compare_cell(&mut out, r, c, &ec, &ac);
        }
    }
    // Modes last. A mode the reference does not know is not compared; modes
    // the candidate does not know at all are folded into one divergence.
    let mut unknown = Vec::new();
    for (i, (mode, label)) in TRACKED_MODES.iter().enumerate() {
        let (e, a) = (expected.modes[i], actual.modes[i]);
        match (e, a) {
            (None, _) => {}
            (Some(_), None) => unknown.push(format!("{mode:?}")),
            (Some(ev), Some(av)) if ev != av => {
                push(&mut out, format!("mode {mode:?} ({label})"), &ev, &av);
            }
            _ => {}
        }
    }
    if !unknown.is_empty() {
        out.push(Divergence {
            field: "modes.unknown_to_candidate".into(),
            expected: format!("{} known", unknown.len()),
            actual: unknown.join(" "),
        });
    }
    out
}

fn is_allowed(allow: &[Allow], case: &str, checkpoint: &str, d: &Divergence) -> bool {
    allow.iter().any(|a| {
        a.case == case
            && a.checkpoint.as_deref().is_none_or(|c| c == checkpoint)
            && d.field.starts_with(&a.field)
    })
}

/// Replays `case` into fresh engines from both factories and compares them at
/// every checkpoint (plus an implied `end` checkpoint).
pub fn run_case(
    case: &Case,
    reference: Factory<'_>,
    candidate: Factory<'_>,
    allow: &[Allow],
) -> Result<CaseResult, BoxError> {
    let id = case.meta.id.clone();
    if !case.meta.oracle {
        return Ok(CaseResult {
            id,
            skipped: Some("case is not marked for oracle comparison".into()),
            checkpoints: Vec::new(),
        });
    }
    let size = Size::new(case.meta.cols, case.meta.rows);
    let Some(mut reference) = reference(size)? else {
        return Ok(CaseResult {
            id,
            skipped: Some("reference engine unavailable".into()),
            checkpoints: Vec::new(),
        });
    };
    let Some(mut candidate) = candidate(size)? else {
        return Ok(CaseResult {
            id,
            skipped: Some("candidate engine unavailable".into()),
            checkpoints: Vec::new(),
        });
    };

    let mut checkpoints = Vec::new();
    let mut fed = 0usize;
    let end_has_checkpoint = case.meta.events.iter().any(|e| {
        e.kind == EventKind::Checkpoint
            && e.at == case.stream.len()
            && e.name.as_deref() == Some("end")
    });
    let implied_end = crate::corpus::Event {
        at: case.stream.len(),
        kind: EventKind::Checkpoint,
        name: Some("end".into()),
        cols: None,
        rows: None,
    };
    let events = case
        .meta
        .events
        .iter()
        .chain((!end_has_checkpoint).then_some(&implied_end));
    for ev in events {
        let chunk = &case.stream[fed..ev.at];
        reference.feed(chunk);
        candidate.feed(chunk);
        fed = ev.at;
        match ev.kind {
            EventKind::Resize => {
                let s = Size::new(ev.cols.unwrap_or(1), ev.rows.unwrap_or(1));
                reference.resize(s);
                candidate.resize(s);
            }
            EventKind::Checkpoint => {
                let name = ev.name.clone().unwrap_or_default();
                let e = Snapshot::capture(reference.as_mut());
                let a = Snapshot::capture(candidate.as_mut());
                let (allowed, divergences): (Vec<_>, Vec<_>) = compare(&e, &a)
                    .into_iter()
                    .partition(|d| is_allowed(allow, &id, &name, d));
                checkpoints.push(CheckpointResult {
                    name,
                    offset: ev.at,
                    divergences,
                    allowed: allowed.len(),
                    expected_text: e.text(),
                    actual_text: a.text(),
                });
            }
        }
    }
    Ok(CaseResult {
        id,
        skipped: None,
        checkpoints,
    })
}

/// Runs every case and collects a report.
pub fn run_corpus(
    cases: &[Case],
    reference: Factory<'_>,
    candidate: Factory<'_>,
    allow: &[Allow],
) -> Result<Report, BoxError> {
    let size = Size::new(80, 24);
    let name = |f: Factory<'_>| -> Result<String, BoxError> {
        Ok(f(size)?.map_or_else(|| "unavailable".to_string(), |e| e.name().to_string()))
    };
    Ok(Report {
        reference: name(reference)?,
        candidate: name(candidate)?,
        cases: cases
            .iter()
            .map(|c| run_case(c, reference, candidate, allow))
            .collect::<Result<_, _>>()?,
    })
}
