//! The esctest2 runner (ADR 0118): run the pinned, unmodified esctest2 as a
//! separate `python3` process on the PTY bridge against a chosen engine, read
//! per-test outcomes from its log file, write a machine-readable result, and
//! enforce the ratchet in `esctest-expect.toml`.
//!
//! Only esctest2's command-line interface and the lines it prints are used
//! (`Run test: <name>`, `Passed.`, `*** TEST <name> FAILED:`, `Fails as
//! expected: …`). None of its code or test logic lives here.
//!
//! Timeouts: esctest2's own `--timeout` bounds every read of a terminal reply
//! (default here 0.2 s, as report 18 proposes), so an engine that never
//! answers fails each test quickly. On top of that the runner kills the run if
//! the PTY is silent for `stall` (default 20 s) and records the test in
//! progress as `timeout`, so nothing can hang CI.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::externals::{self, Located};
use crate::pty::{Bridge, Pace, Program, Wait};
use crate::{BoxError, EngineKind};
use crabitty_vt_core::Size;

/// Outcome of one esctest2 test.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Outcome {
    /// `Passed.`
    Pass,
    /// esctest2's own expected failure for the xterm profile ("Fails as
    /// expected"); esctest2 counts these as known bugs, not failures.
    KnownBug,
    /// `*** TEST … FAILED`.
    Fail,
    /// Started but never finished (the run stalled or hit its deadline).
    Timeout,
}

impl Outcome {
    /// Name used in result files.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::KnownBug => "known-bug",
            Self::Fail => "fail",
            Self::Timeout => "timeout",
        }
    }

    /// Counts as a failure for the ratchet.
    pub fn is_failure(self) -> bool {
        matches!(self, Self::Fail | Self::Timeout)
    }
}

/// Parses an esctest2 log into `(test name, outcome)`, in run order. A test
/// that started but has no outcome line is reported as [`Outcome::Timeout`].
pub fn parse_log(log: &str) -> Vec<(String, Outcome)> {
    let mut out: Vec<(String, Option<Outcome>)> = Vec::new();
    for line in log.lines() {
        if let Some(name) = line.strip_prefix("Run test: ") {
            out.push((name.trim().to_string(), None));
            continue;
        }
        let Some((_, outcome)) = out.last_mut() else {
            continue;
        };
        if line.starts_with("*** TEST ") && line.trim_end().ends_with("FAILED:") {
            *outcome = Some(Outcome::Fail);
        } else if line.starts_with("Passed.") && outcome.is_none() {
            *outcome = Some(Outcome::Pass);
        } else if line.starts_with("Fails as expected") && outcome.is_none() {
            *outcome = Some(Outcome::KnownBug);
        } else if line.starts_with("*** ") && line.contains(" tests passed") {
            // Final summary: stop attributing lines to the last test.
            break;
        }
    }
    out.into_iter()
        .map(|(n, o)| (n, o.unwrap_or(Outcome::Timeout)))
        .collect()
}

/// The summary line esctest2 prints at the end, if present:
/// `(passed, known bugs, failed)`.
pub fn parse_summary(log: &str) -> Option<(usize, usize, usize)> {
    let line = log
        .lines()
        .find(|l| l.starts_with("*** ") && l.contains(" tests passed"))?;
    let nums: Vec<usize> = line
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect();
    match nums.as_slice() {
        [p, k, f, ..] => Some((*p, *k, *f)),
        _ => None,
    }
}

/// Options for one run.
#[derive(Clone, Debug)]
pub struct Options {
    /// Terminal size presented to esctest2.
    pub size: Size,
    /// esctest2 `--timeout` (seconds per reply read).
    pub reply_timeout: f64,
    /// Kill the run after this much PTY silence.
    pub stall: Duration,
    /// Overall limit.
    pub deadline: Duration,
    /// esctest2 `--include` regex.
    pub include: Option<String>,
    /// esctest2 `--max-vt-level` (ADR 0118: 5).
    pub max_vt_level: u8,
    /// Pass esctest2's `--options xtermWinopsEnabled`. esctest2 uses it to
    /// mean "xterm's window operations are not disallowed": title reports
    /// (XTWINOPS 20/21), size reports, OSC 52 selection reads and the
    /// DECCOLM switch that DECNCSM needs (mode 40). Without it esctest2's
    /// xterm profile expects those tests to fail and reports a pass as
    /// "Should have failed". The vt-core conformance configuration
    /// ([`crate::conformance_config`]) enables title and size reports and
    /// vt-core honours mode 40, so the default is on.
    pub xterm_winops: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            size: Size::new(80, 24),
            reply_timeout: 0.2,
            stall: Duration::from_secs(20),
            deadline: Duration::from_secs(1800),
            include: None,
            max_vt_level: 5,
            xterm_winops: true,
        }
    }
}

/// One finished run.
#[derive(Clone, Debug)]
pub struct RunResult {
    /// Engine name as it reports itself.
    pub engine: String,
    /// Pinned esctest2 commit.
    pub commit: String,
    /// Arguments passed to esctest2.
    pub args: Vec<String>,
    /// Per-test outcomes, sorted by name.
    pub tests: BTreeMap<String, Outcome>,
    /// esctest2's own summary `(passed, known bugs, failed)`, if it finished.
    pub summary: Option<(usize, usize, usize)>,
    /// How the run ended.
    pub ended: Wait,
    /// Wall-clock duration.
    pub elapsed: Duration,
}

impl RunResult {
    /// Number of tests with `outcome`.
    pub fn count(&self, outcome: Outcome) -> usize {
        self.tests.values().filter(|o| **o == outcome).count()
    }

    /// One-line summary.
    pub fn summary_line(&self) -> String {
        format!(
            "esctest2 {} against `{}`: {} tests, {} pass, {} known-bug, {} fail, {} timeout ({:.0} s, {:?})",
            &self.commit[..8],
            self.engine,
            self.tests.len(),
            self.count(Outcome::Pass),
            self.count(Outcome::KnownBug),
            self.count(Outcome::Fail),
            self.count(Outcome::Timeout),
            self.elapsed.as_secs_f64(),
            self.ended
        )
    }

    /// Machine-readable result (JSON, stable key order).
    pub fn to_json(&self) -> String {
        let mut s = String::from("{\n");
        let _ = writeln!(s, "  \"suite\": \"esctest2\",");
        let _ = writeln!(s, "  \"commit\": {},", json_str(&self.commit));
        let _ = writeln!(s, "  \"engine\": {},", json_str(&self.engine));
        let args: Vec<String> = self.args.iter().map(|a| json_str(a)).collect();
        let _ = writeln!(s, "  \"args\": [{}],", args.join(", "));
        let _ = writeln!(s, "  \"ended\": \"{:?}\",", self.ended);
        let _ = writeln!(s, "  \"total\": {},", self.tests.len());
        for o in [
            Outcome::Pass,
            Outcome::KnownBug,
            Outcome::Fail,
            Outcome::Timeout,
        ] {
            let _ = writeln!(s, "  \"{}\": {},", o.as_str(), self.count(o));
        }
        s.push_str("  \"tests\": {\n");
        let n = self.tests.len();
        for (i, (name, o)) in self.tests.iter().enumerate() {
            let _ = writeln!(
                s,
                "    {}: \"{}\"{}",
                json_str(name),
                o.as_str(),
                if i + 1 < n { "," } else { "" }
            );
        }
        s.push_str("  }\n}\n");
        s
    }
}

fn json_str(v: &str) -> String {
    let mut s = String::from("\"");
    for c in v.chars() {
        match c {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(s, "\\u{:04x}", c as u32);
            }
            c => s.push(c),
        }
    }
    s.push('"');
    s
}

/// Runs esctest2 against `kind`. `Ok(Err(msg))` means the run could not
/// happen here (esctest2, python3, the oracle or a PTY is missing).
pub fn run(kind: EngineKind, opts: &Options) -> Result<Result<RunResult, String>, BoxError> {
    if !crate::pty::SUPPORTED {
        return Ok(Err(
            "the PTY bridge is not available on this platform".into()
        ));
    }
    let script = match externals::esctest()? {
        Located::Ready(p) => p,
        Located::Absent(msg) => return Ok(Err(msg)),
    };
    let Some(mut engine) = kind.build(opts.size)? else {
        return Ok(Err(
            "engine unavailable (the oracle is not fetched; run fetch-oracle)".into(),
        ));
    };
    let ext = externals::pinned("esctest2")?;
    let work = scratch_dir("esctest")?;
    let log = work.join("esctest.log");
    let mut args = vec![
        "--expected-terminal=xterm".to_string(),
        format!("--max-vt-level={}", opts.max_vt_level),
        format!("--timeout={}", opts.reply_timeout),
        format!("--logfile={}", log.display()),
    ];
    if opts.xterm_winops {
        // esctest2 escargs: `--options` takes space-separated values (nargs
        // "+"), so the value is its own argument.
        args.push("--options".to_string());
        args.push("xtermWinopsEnabled".to_string());
    }
    if let Some(inc) = &opts.include {
        args.push(format!("--include={inc}"));
    }
    // -E -s: ignore PYTHON* variables and the user site directory. (-I would
    // also drop the script directory from sys.path, which esctest2 needs.)
    let mut prog = Program::new("python3").arg("-E").arg("-s").arg(&script);
    for a in &args {
        prog = prog.arg(a);
    }
    prog = prog.env("TERM", "xterm");
    prog.cwd = Some(work.clone());

    let start = Instant::now();
    let mut bridge = Bridge::spawn(&prog, opts.size)?;
    // `Idle` here means silence for `stall`: esctest2 always writes while it
    // tests, so it is stuck. It is killed below; the open test becomes a
    // timeout.
    let ended = bridge.run_until_idle(engine.as_mut(), Pace::new(opts.stall, opts.deadline))?;
    bridge.kill();
    let text = fs::read_to_string(&log).unwrap_or_default();
    let tests = parse_log(&text).into_iter().collect();
    let result = RunResult {
        engine: engine.name().to_string(),
        commit: ext.commit,
        args,
        tests,
        summary: parse_summary(&text),
        ended,
        elapsed: start.elapsed(),
    };
    fs::remove_dir_all(&work).ok();
    Ok(Ok(result))
}

/// A private scratch directory for one run, under the system temp dir.
pub fn scratch_dir(tag: &str) -> Result<PathBuf, BoxError> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let dir = std::env::temp_dir().join(format!(
        "vt-conformance-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

// --- the ratchet -------------------------------------------------------------

/// One expected failure.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedFailure {
    /// esctest2 test name, `Class.test_name`.
    pub test: String,
    /// Why it fails. Required.
    pub reason: String,
    /// Specification reference (required once the reason is a decision
    /// rather than "not implemented yet").
    #[serde(default)]
    pub spec: Option<String>,
}

/// `esctest-expect.toml`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectFile {
    /// Engine the list applies to.
    pub engine: String,
    /// Pinned esctest2 commit the list was made against.
    pub commit: String,
    /// Expected failures.
    #[serde(default, rename = "fail")]
    pub fails: Vec<ExpectedFailure>,
}

/// The committed ratchet file.
pub fn default_expect_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("esctest-expect.toml")
}

/// Loads and validates a ratchet file.
pub fn load_expect(path: &Path) -> Result<ExpectFile, BoxError> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let f: ExpectFile = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut seen = BTreeSet::new();
    for e in &f.fails {
        if e.reason.trim().is_empty() {
            return Err(format!("{}: {} has no reason", path.display(), e.test).into());
        }
        if !seen.insert(e.test.as_str()) {
            return Err(format!("{}: {} is listed twice", path.display(), e.test).into());
        }
    }
    Ok(f)
}

/// Ratchet verdict.
#[derive(Clone, Debug, Default)]
pub struct Verdict {
    /// Failing tests that are not listed: regressions. Non-empty fails the run.
    pub regressions: Vec<(String, Outcome)>,
    /// Listed tests that now pass: shrink the list.
    pub now_passing: Vec<String>,
    /// Listed tests that did not run at all (renamed upstream, filtered out).
    pub not_run: Vec<String>,
}

impl Verdict {
    /// The run is acceptable.
    pub fn ok(&self) -> bool {
        self.regressions.is_empty()
    }

    /// Report text.
    pub fn render(&self) -> String {
        let mut s = String::new();
        if !self.regressions.is_empty() {
            let _ = writeln!(
                s,
                "RATCHET FAILED: {} test(s) fail that are not in the expected-failure list:",
                self.regressions.len()
            );
            for (t, o) in &self.regressions {
                let _ = writeln!(s, "  {t} ({})", o.as_str());
            }
        }
        if !self.now_passing.is_empty() {
            let _ = writeln!(
                s,
                "{} listed test(s) now pass. Shrink the list (remove these entries, \
                 or rerun with --update-expect):",
                self.now_passing.len()
            );
            for t in &self.now_passing {
                let _ = writeln!(s, "  {t}");
            }
        }
        if !self.not_run.is_empty() {
            let _ = writeln!(
                s,
                "{} listed test(s) did not run (filtered by --include, or renamed upstream).",
                self.not_run.len()
            );
        }
        if self.ok() && self.now_passing.is_empty() {
            s.push_str("ratchet: OK, no regressions and nothing to remove\n");
        }
        s
    }
}

/// Compares a run with the expected-failure list.
pub fn ratchet(result: &RunResult, expect: &ExpectFile) -> Verdict {
    let listed: BTreeSet<&str> = expect.fails.iter().map(|e| e.test.as_str()).collect();
    let mut v = Verdict::default();
    for (name, o) in &result.tests {
        let is_listed = listed.contains(name.as_str());
        if o.is_failure() && !is_listed {
            v.regressions.push((name.clone(), *o));
        } else if !o.is_failure() && is_listed {
            v.now_passing.push(name.clone());
        }
    }
    for t in listed {
        if !result.tests.contains_key(t) {
            v.not_run.push(t.to_string());
        }
    }
    v
}

fn toml_str(v: &str) -> String {
    // Basic TOML string: escape backslash and quote; names and reasons are
    // single-line.
    format!(
        "\"{}\"",
        v.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', " ")
    )
}

/// Rewrites the ratchet from `result`: keeps the reason of every entry that
/// still fails, adds new failures with `reason`, drops entries that pass.
pub fn updated_expect(result: &RunResult, old: Option<&ExpectFile>, reason: &str) -> String {
    let old_reasons: BTreeMap<&str, &ExpectedFailure> = old
        .map(|o| o.fails.iter().map(|e| (e.test.as_str(), e)).collect())
        .unwrap_or_default();
    let mut s = String::new();
    s.push_str(concat!(
        "# esctest2 expected-failure ratchet (ADR 0118; spec docs/specs/vt-core.md section 13).\n\
         #\n\
         # A run fails if a test that is NOT listed here fails or times out. A listed\n\
         # test that passes must be removed (the list only shrinks). Every entry has a\n\
         # reason; an entry that records a decision (not just \"not implemented yet\")\n\
         # also needs `spec`, the specification section that justifies it.\n\
         #\n\
         # Regenerate after a vt-core change with:\n\
         #   cargo run -p ",
        env!("CARGO_PKG_NAME"),
        " -- esctest --engine vt-core --update-expect\n\n",
    ));
    let _ = writeln!(s, "engine = {}", toml_str(&result.engine));
    let _ = writeln!(s, "commit = {}", toml_str(&result.commit));
    for (name, o) in &result.tests {
        if !o.is_failure() {
            continue;
        }
        let _ = write!(s, "\n[[fail]]\ntest = {}\n", toml_str(name));
        match old_reasons.get(name.as_str()) {
            Some(e) => {
                let _ = writeln!(s, "reason = {}", toml_str(&e.reason));
                if let Some(sp) = &e.spec {
                    let _ = writeln!(s, "spec = {}", toml_str(sp));
                }
            }
            None => {
                let _ = writeln!(s, "reason = {}", toml_str(reason));
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "Reading X window info for 0x0\n\
Run test: ATests.test_one\nPassed.\n\n\
Run test: ATests.test_two\n*** TEST ATests.test_two FAILED:\nTraceback (most recent call last):\n  File \"x\", line 1\nPassed.\n\n\
Run test: BTests.test_three\nFails as expected: Not supported\nKNOWN BUG: Traceback\n\n\
Run test: BTests.test_four\n";

    #[test]
    fn parses_outcomes() {
        let got = parse_log(LOG);
        assert_eq!(
            got,
            vec![
                ("ATests.test_one".into(), Outcome::Pass),
                ("ATests.test_two".into(), Outcome::Fail),
                ("BTests.test_three".into(), Outcome::KnownBug),
                ("BTests.test_four".into(), Outcome::Timeout),
            ]
        );
        assert_eq!(parse_summary(LOG), None);
        let done = format!("{LOG}Passed.\n\n*** 2 tests passed, 1 known bugs, 1 TEST FAILED ***\n");
        assert_eq!(parse_summary(&done), Some((2, 1, 1)));
        assert_eq!(parse_log(&done)[3].1, Outcome::Pass);
    }

    fn result() -> RunResult {
        RunResult {
            engine: "e".into(),
            commit: "2798f12149a19c3295e9b4853ab2da4b2eff1b2b".into(),
            args: vec![],
            tests: parse_log(LOG).into_iter().collect(),
            summary: None,
            ended: Wait::Exited,
            elapsed: Duration::ZERO,
        }
    }

    #[test]
    fn ratchet_flags_regressions_and_shrinks() {
        let r = result();
        let expect: ExpectFile = toml::from_str(
            r#"
            engine = "e"
            commit = "x"
            [[fail]]
            test = "ATests.test_two"
            reason = "r"
            [[fail]]
            test = "ATests.test_one"
            reason = "r"
            [[fail]]
            test = "Gone.test"
            reason = "r"
            "#,
        )
        .unwrap();
        let v = ratchet(&r, &expect);
        assert_eq!(
            v.regressions,
            vec![("BTests.test_four".to_string(), Outcome::Timeout)]
        );
        assert_eq!(v.now_passing, vec!["ATests.test_one".to_string()]);
        assert_eq!(v.not_run, vec!["Gone.test".to_string()]);
        assert!(!v.ok());

        let text = updated_expect(&r, Some(&expect), "new");
        let back: ExpectFile = toml::from_str(&text).unwrap();
        let names: Vec<&str> = back.fails.iter().map(|e| e.test.as_str()).collect();
        assert_eq!(names, ["ATests.test_two", "BTests.test_four"]);
        assert_eq!(back.fails[1].reason, "new");
        assert!(ratchet(&r, &back).ok());
    }

    #[test]
    fn json_is_escaped() {
        let j = result().to_json();
        assert!(j.contains("\"ATests.test_one\": \"pass\""));
        assert!(j.contains("\"timeout\": 1"));
        assert_eq!(json_str("a\"b\\\n"), "\"a\\\"b\\\\\\u000a\"");
    }
}
