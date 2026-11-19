//! Specification expectations for corpus cases.
//!
//! The differential runner (`diff`) compares an engine with the oracle; it
//! cannot say which of them is right. Each corpus case may therefore carry
//! `[[expect]]` entries: what the cited specification says the state must be
//! at a named checkpoint. `expect --engine <e>` checks them against any
//! engine. Where the oracle does not meet an expectation, that is an
//! oracle-versus-spec divergence: a candidate for the allow-list, recorded in
//! `corpus/oracle-deviations.toml` with a reason and a citation.
//!
//! ```toml
//! [[expect]]
//! at = "end"                 # checkpoint name
//! what = "cell"              # text | cursor | reply | reply-prefix | cell | mode
//!                            # | screen | wrapped | title | scrollback
//! row = 0
//! col = 2
//! field = "fg"               # cell only: text | width | fg | bg | underline
//!                            #            | underline-color | attrs
//! value = "p1"
//! spec = "ECMA-48 8.3.117"   # required
//! ```
//!
//! Value formats: colours `default`, `p<N>`, `rgb(r,g,b)`; widths `narrow`,
//! `wide`, `continuation`; underline `none`, `single`, `double`, `curly`,
//! `dotted`, `dashed`; attrs `none` or names joined by `+` in the order bold,
//! faint, italic, blink, inverse, invisible, strikethrough, overline; cursor
//! `row,col` (0-based) with an optional ` pending`; modes `set` / `reset`
//! with `mode = "?1049"` (DEC) or `"4"` (ANSI); replies in the escape
//! language of [`crate::vttest::unescape`]; `text` compares one row's text
//! with trailing blanks removed.

use std::fmt::Write as _;
use std::path::Path;

use serde::Deserialize;

use crate::BoxError;
use crate::corpus::{Case, EventKind};
use crate::diff::Factory;
use crate::snapshot::Snapshot;
use crabitty_vt_core::{CellState, CellWidth, Color, Mode, Screen, Size, Underline};

/// What an expectation checks.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum What {
    /// One row's text.
    Text,
    /// Cursor position.
    Cursor,
    /// Exact reply bytes since the previous checkpoint.
    Reply,
    /// Reply bytes start with the value.
    ReplyPrefix,
    /// One cell field.
    Cell,
    /// A mode's value.
    Mode,
    /// Active screen.
    Screen,
    /// A row's soft-wrap flag.
    Wrapped,
    /// Window title.
    Title,
    /// Number of scrollback rows.
    Scrollback,
}

/// One expectation.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expectation {
    /// Checkpoint name.
    pub at: String,
    /// Kind.
    pub what: What,
    /// Row (text, cell, wrapped).
    #[serde(default)]
    pub row: Option<u16>,
    /// Column (cell).
    #[serde(default)]
    pub col: Option<u16>,
    /// Cell field.
    #[serde(default)]
    pub field: Option<String>,
    /// Mode (`?n` DEC, `n` ANSI).
    #[serde(default)]
    pub mode: Option<String>,
    /// Expected value.
    pub value: String,
    /// Specification citation.
    pub spec: String,
}

fn parse_mode(m: &str) -> Option<Mode> {
    match m.strip_prefix('?') {
        Some(n) => n.parse().ok().map(Mode::Dec),
        None => m.parse().ok().map(Mode::Ansi),
    }
}

impl Expectation {
    /// Checks that the fields this kind needs are present.
    pub fn validate(&self) -> Result<(), String> {
        if self.spec.trim().is_empty() {
            return Err("spec citation is required".into());
        }
        let need = |ok: bool, what: &str| if ok { Ok(()) } else { Err(what.to_string()) };
        match self.what {
            What::Text | What::Wrapped => need(self.row.is_some(), "needs row"),
            What::Cell => {
                need(
                    self.row.is_some() && self.col.is_some(),
                    "needs row and col",
                )?;
                need(
                    matches!(
                        self.field.as_deref(),
                        Some(
                            "text"
                                | "width"
                                | "fg"
                                | "bg"
                                | "underline"
                                | "underline-color"
                                | "attrs"
                        )
                    ),
                    "needs a valid field",
                )
            }
            What::Mode => need(
                self.mode.as_deref().and_then(parse_mode).is_some()
                    && matches!(self.value.as_str(), "set" | "reset"),
                "needs mode and value set|reset",
            ),
            What::Reply | What::ReplyPrefix => crate::vttest::unescape(&self.value)
                .map(|_| ())
                .map_err(|e| e.to_string()),
            What::Cursor | What::Screen | What::Title | What::Scrollback => Ok(()),
        }
    }

    /// Short label for reports.
    pub fn label(&self) -> String {
        let mut s = format!("{:?}", self.what).to_lowercase();
        if let Some(r) = self.row {
            let _ = write!(s, " row {r}");
        }
        if let Some(c) = self.col {
            let _ = write!(s, " col {c}");
        }
        if let Some(f) = &self.field {
            let _ = write!(s, " {f}");
        }
        if let Some(m) = &self.mode {
            let _ = write!(s, " {m}");
        }
        s
    }
}

/// Formats a colour in the expectation syntax.
pub fn fmt_color(c: Color) -> String {
    match c {
        Color::Default => "default".into(),
        Color::Palette(n) => format!("p{n}"),
        Color::Rgb(r, g, b) => format!("rgb({r},{g},{b})"),
    }
}

fn fmt_underline(u: Underline) -> &'static str {
    match u {
        Underline::None => "none",
        Underline::Single => "single",
        Underline::Double => "double",
        Underline::Curly => "curly",
        Underline::Dotted => "dotted",
        Underline::Dashed => "dashed",
    }
}

fn fmt_attrs(c: &CellState) -> String {
    let a = &c.style.attributes;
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
    let set: Vec<&str> = names.iter().filter(|(o, _)| *o).map(|(_, n)| *n).collect();
    if set.is_empty() {
        "none".into()
    } else {
        set.join("+")
    }
}

fn fmt_cell(c: &CellState, field: &str) -> String {
    match field {
        "text" => c.text.clone(),
        "width" => match c.width {
            CellWidth::Narrow => "narrow".into(),
            CellWidth::Wide => "wide".into(),
            CellWidth::Continuation => "continuation".into(),
        },
        "fg" => fmt_color(c.style.fg),
        "bg" => fmt_color(c.style.bg),
        "underline" => fmt_underline(c.style.underline).into(),
        "underline-color" => fmt_color(c.style.underline_color),
        "attrs" => fmt_attrs(c),
        _ => "?".into(),
    }
}

/// State captured at one checkpoint for expectation checks.
#[derive(Debug)]
pub struct Capture {
    /// Normalised snapshot (cells with a single space read as empty text).
    pub snap: Snapshot,
    /// Title, if the engine reports it.
    pub title: Option<String>,
    /// Scrollback length, if reported.
    pub scrollback: Option<usize>,
    /// Modes asked for by expectations.
    pub modes: Vec<(String, Option<bool>)>,
}

/// Result of one expectation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Check {
    /// Holds.
    Ok,
    /// Does not hold: the actual value.
    Mismatch(String),
    /// The engine cannot report this.
    Unsupported,
}

/// Evaluates `x` against a capture.
pub fn evaluate(x: &Expectation, cap: &Capture) -> Check {
    let actual: Option<String> = match x.what {
        What::Text => {
            let r = usize::from(x.row.unwrap_or(0));
            Some(cap.snap.text().lines().nth(r).unwrap_or("").to_string())
        }
        What::Cursor => {
            let c = cap.snap.cursor;
            // `row,col` compares the position only; `row,col pending` also
            // requires the pending-wrap flag, `row,col nopending` its absence.
            if x.value.ends_with("pending") {
                let p = if c.pending_wrap {
                    "pending"
                } else {
                    "nopending"
                };
                Some(format!("{},{} {p}", c.row, c.col))
            } else {
                Some(format!("{},{}", c.row, c.col))
            }
        }
        What::Reply => Some(escape(&cap.snap.replies)),
        What::ReplyPrefix => {
            let want = crate::vttest::unescape(&x.value).unwrap_or_default();
            return if cap.snap.replies.starts_with(&want) {
                Check::Ok
            } else {
                Check::Mismatch(escape(&cap.snap.replies))
            };
        }
        What::Cell => {
            let (r, c) = (
                usize::from(x.row.unwrap_or(0)),
                usize::from(x.col.unwrap_or(0)),
            );
            let blank = CellState::blank();
            let cell = cap
                .snap
                .rows
                .get(r)
                .and_then(|row| row.cells.get(c))
                .cloned()
                .flatten()
                .unwrap_or(blank);
            Some(fmt_cell(&cell, x.field.as_deref().unwrap_or("text")))
        }
        What::Mode => cap
            .modes
            .iter()
            .find(|(m, _)| Some(m.as_str()) == x.mode.as_deref())
            .and_then(|(_, v)| *v)
            .map(|b| if b { "set" } else { "reset" }.to_string()),
        What::Screen => Some(
            match cap.snap.screen {
                Screen::Primary => "primary",
                Screen::Alternate => "alternate",
            }
            .into(),
        ),
        What::Wrapped => cap
            .snap
            .rows
            .get(usize::from(x.row.unwrap_or(0)))
            .and_then(|r| r.wrapped)
            .map(|b| b.to_string()),
        What::Title => cap.title.clone(),
        What::Scrollback => cap.scrollback.map(|n| n.to_string()),
    };
    let want = match x.what {
        What::Reply => escape(&crate::vttest::unescape(&x.value).unwrap_or_default()),
        _ => x.value.clone(),
    };
    match actual {
        None => Check::Unsupported,
        Some(a) if a == want => Check::Ok,
        Some(a) => Check::Mismatch(a),
    }
}

/// Bytes in the expectation escape language.
pub fn escape(b: &[u8]) -> String {
    let mut s = String::new();
    for &c in b {
        match c {
            0x1b => s.push_str("\\e"),
            b'\r' => s.push_str("\\r"),
            b'\n' => s.push_str("\\n"),
            b'\t' => s.push_str("\\t"),
            b'\\' => s.push_str("\\\\"),
            0x20..=0x7e => s.push(c as char),
            _ => {
                let _ = write!(s, "\\x{c:02x}");
            }
        }
    }
    s
}

/// One failed or unsupported expectation.
#[derive(Clone, Debug)]
pub struct Finding {
    /// Case id.
    pub case: String,
    /// Checkpoint.
    pub at: String,
    /// What was checked.
    pub label: String,
    /// Expected value.
    pub expected: String,
    /// Actual value, or `None` when the engine cannot report it.
    pub actual: Option<String>,
    /// Citation.
    pub spec: String,
}

/// Result of checking every case.
#[derive(Clone, Debug, Default)]
pub struct ExpectReport {
    /// Expectations evaluated.
    pub checked: usize,
    /// Expectations that held.
    pub held: usize,
    /// Mismatches.
    pub mismatches: Vec<Finding>,
    /// Expectations the engine cannot report.
    pub unsupported: Vec<Finding>,
}

/// Replays every case into a fresh engine and evaluates its expectations.
pub fn run(cases: &[Case], factory: Factory<'_>) -> Result<Option<ExpectReport>, BoxError> {
    let mut rep = ExpectReport::default();
    for case in cases {
        if case.meta.expects.is_empty() {
            continue;
        }
        let Some(mut engine) = factory(Size::new(case.meta.cols, case.meta.rows))? else {
            return Ok(None);
        };
        let mut fed = 0;
        let end = crate::corpus::Event {
            at: case.stream.len(),
            kind: EventKind::Checkpoint,
            name: Some("end".into()),
            cols: None,
            rows: None,
        };
        let has_end = case
            .meta
            .events
            .iter()
            .any(|e| e.name.as_deref() == Some("end"));
        for ev in case.meta.events.iter().chain((!has_end).then_some(&end)) {
            engine.feed(&case.stream[fed..ev.at]);
            fed = ev.at;
            match ev.kind {
                EventKind::Resize => {
                    engine.resize(Size::new(ev.cols.unwrap_or(1), ev.rows.unwrap_or(1)))
                }
                EventKind::Checkpoint => {
                    let name = ev.name.clone().unwrap_or_default();
                    let xs: Vec<&Expectation> =
                        case.meta.expects.iter().filter(|x| x.at == name).collect();
                    let modes = xs
                        .iter()
                        .filter_map(|x| x.mode.clone())
                        .map(|m| {
                            let v = parse_mode(&m).and_then(|md| engine.mode(md));
                            (m, v)
                        })
                        .collect();
                    let cap = Capture {
                        title: engine.title(),
                        scrollback: engine.scrollback_len(),
                        snap: Snapshot::capture(engine.as_mut()),
                        modes,
                    };
                    for x in xs {
                        rep.checked += 1;
                        let finding = |actual| Finding {
                            case: case.meta.id.clone(),
                            at: name.clone(),
                            label: x.label(),
                            expected: x.value.clone(),
                            actual,
                            spec: x.spec.clone(),
                        };
                        match evaluate(x, &cap) {
                            Check::Ok => rep.held += 1,
                            Check::Mismatch(a) => rep.mismatches.push(finding(Some(a))),
                            Check::Unsupported => rep.unsupported.push(finding(None)),
                        }
                    }
                }
            }
        }
    }
    Ok(Some(rep))
}

/// A recorded oracle-versus-spec divergence (`corpus/oracle-deviations.toml`).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deviation {
    /// Case id.
    pub case: String,
    /// Checkpoint.
    pub at: String,
    /// Expectation label prefix (as printed by `expect`).
    pub label: String,
    /// What the oracle does instead.
    pub observed: String,
    /// Why this is a divergence from the spec (or why the expectation may be
    /// wrong), for the allow-list review.
    pub reason: String,
    /// Specification citation.
    pub spec: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviationFile {
    #[serde(default)]
    deviation: Vec<Deviation>,
}

/// Loads `oracle-deviations.toml` from the corpus root (empty if absent).
pub fn load_deviations(root: &Path) -> Result<Vec<Deviation>, BoxError> {
    let p = root.join("oracle-deviations.toml");
    if !p.is_file() {
        return Ok(Vec::new());
    }
    let f: DeviationFile = toml::from_str(&std::fs::read_to_string(&p)?)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    for d in &f.deviation {
        if d.reason.trim().is_empty() || d.spec.trim().is_empty() {
            return Err(format!("{}: {} needs reason and spec", p.display(), d.case).into());
        }
    }
    Ok(f.deviation)
}

/// Whether a finding is a recorded deviation.
pub fn is_recorded(devs: &[Deviation], f: &Finding) -> bool {
    devs.iter()
        .any(|d| d.case == f.case && d.at == f.at && f.label.starts_with(&d.label))
}

/// Text report.
pub fn render(rep: &ExpectReport, devs: &[Deviation], engine: &str) -> String {
    let mut s = String::new();
    let mut unrecorded = 0;
    for f in &rep.mismatches {
        let known = is_recorded(devs, f);
        if !known {
            unrecorded += 1;
        }
        let _ = writeln!(
            s,
            "{} {} @{}: {}: expected {:?}, got {:?} [{}]",
            if known { "KNOWN" } else { "MISMATCH" },
            f.case,
            f.at,
            f.label,
            f.expected,
            f.actual.as_deref().unwrap_or(""),
            f.spec
        );
    }
    let _ = writeln!(
        s,
        "expect `{engine}`: {} checked, {} held, {} mismatched ({} recorded as known deviations), {} unsupported by the engine",
        rep.checked,
        rep.held,
        rep.mismatches.len(),
        rep.mismatches.len() - unrecorded,
        rep.unsupported.len()
    );
    s
}
