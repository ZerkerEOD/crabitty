//! Command-line front end for the conformance rig.
//!
//! See [`USAGE`] and the crate README. Exit codes: 0 ok, 1 the check failed
//! (divergences, ratchet regressions, golden mismatches), 2 the run could not
//! happen here (oracle, external suite, python3 or a PTY missing).

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use crabitty_vt_conformance::{
    BoxError, EngineKind, corpus, diff, esctest, expect, externals, ghostty, pty, record, snapshot,
    store, vttest,
};
use crabitty_vt_core::Size;

/// Command-line usage.
const USAGE: &str = "usage:
  fetch-oracle [--from <file>]          download (or install) the pinned oracle
  oracle-status
  fetch-externals [--from <dir>]        download esctest2 and vttest into the cache, build vttest
  diff --engine <e> [--corpus <dir>]    corpus: engine vs the oracle
  expect --engine <e> [--corpus <dir>]  corpus: engine vs the specification expectations
  show-case --engine <e> --case <id>    print a case's screen at each checkpoint
  esctest --engine <e> [--include <re>] [--timeout <s>] [--stall-secs <n>] [--out <file>]
          [--expect <file>] [--update-expect [--reason <text>]] [--cols <n> --rows <n>]
  vttest <show|bless|check> --engine <e> [--menu <n>]... [--dir <dir>] [--verbose]
  vttest bless --engine <e> --menu <n> (--pause <p[,p]> --reason <why, with spec>)...
  vttest review --menu <n> --pauses <p,p,...> --by <reviewer, date> [--note <text>]
  record --engine <e> --script <record.toml> --id <suite/name> [--program-version <v>]
  pty-run --engine <e> [--cols <n> --rows <n>] [--max-secs <n>] -- <program> [args...]
engines: null, oracle, vt-core";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

fn flag(args: &[String], name: &str) -> Result<Option<String>, BoxError> {
    match args.iter().position(|a| a == name) {
        None => Ok(None),
        Some(i) => args
            .get(i + 1)
            .cloned()
            .map(Some)
            .ok_or_else(|| format!("{name} needs a value").into()),
    }
}

fn engine_flag(args: &[String]) -> Result<EngineKind, BoxError> {
    let name = flag(args, "--engine")?.ok_or("needs --engine <null|oracle|vt-core>")?;
    EngineKind::parse(&name)
        .ok_or_else(|| format!("unknown engine {name:?}; expected null, oracle or vt-core").into())
}

fn size_flags(args: &[String], cols: u16, rows: u16) -> Result<Size, BoxError> {
    let c = flag(args, "--cols")?.map_or(Ok(cols), |s| s.parse())?;
    let r = flag(args, "--rows")?.map_or(Ok(rows), |s| s.parse())?;
    if c == 0 || r == 0 {
        return Err("--cols and --rows must be at least 1".into());
    }
    Ok(Size::new(c, r))
}

fn has(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn default_out(name: &str) -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/conformance")
        .join(name)
}

/// `esctest`: exit 0 ok, 1 ratchet failed, 2 could not run.
fn cmd_esctest(rest: &[String]) -> Result<ExitCode, BoxError> {
    let kind = engine_flag(rest)?;
    let mut opts = esctest::Options {
        size: size_flags(rest, 80, 24)?,
        include: flag(rest, "--include")?,
        ..esctest::Options::default()
    };
    if let Some(t) = flag(rest, "--timeout")? {
        opts.reply_timeout = t.parse()?;
    }
    if let Some(t) = flag(rest, "--stall-secs")? {
        opts.stall = std::time::Duration::from_secs(t.parse()?);
    }
    let result = match esctest::run(kind, &opts)? {
        Ok(r) => r,
        Err(msg) => {
            eprintln!("SKIP esctest2: {msg}");
            return Ok(ExitCode::from(2));
        }
    };
    let out = flag(rest, "--out")?.map_or_else(
        || default_out(&format!("esctest-{}.json", engine_slug(kind))),
        PathBuf::from,
    );
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&out, result.to_json())?;
    println!("{}", result.summary_line());
    if let Some((p, k, f)) = result.summary {
        println!("esctest2's own summary: {p} passed, {k} known bugs, {f} failed");
    }
    println!("result written to {}", out.display());

    // The ratchet applies to vt-core by default, to other engines only on request.
    let expect_path = match flag(rest, "--expect")? {
        Some(p) => Some(PathBuf::from(p)),
        None if kind == EngineKind::VtCore => Some(esctest::default_expect_path()),
        None => None,
    };
    let Some(expect_path) = expect_path else {
        return Ok(ExitCode::SUCCESS);
    };
    let old = if expect_path.is_file() {
        Some(esctest::load_expect(&expect_path)?)
    } else {
        None
    };
    if has(rest, "--update-expect") {
        if opts.include.is_some() {
            return Err("--update-expect needs a full run (no --include)".into());
        }
        let reason = flag(rest, "--reason")?
            .unwrap_or_else(|| "not triaged yet: fails on the current engine".into());
        std::fs::write(
            &expect_path,
            esctest::updated_expect(&result, old.as_ref(), &reason),
        )?;
        println!("rewrote {}", expect_path.display());
        return Ok(ExitCode::SUCCESS);
    }
    let Some(expect) = old else {
        return Err(format!(
            "{} does not exist; use --update-expect",
            expect_path.display()
        )
        .into());
    };
    if expect.engine != result.engine {
        eprintln!(
            "note: {} was made for engine `{}`, this run is `{}`",
            expect_path.display(),
            expect.engine,
            result.engine
        );
    }
    let verdict = esctest::ratchet(&result, &expect);
    print!("{}", verdict.render());
    Ok(if verdict.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

/// `vttest <bless|check|show>`: exit 0 ok, 1 mismatches, 2 could not run.
fn cmd_vttest(rest: &[String]) -> Result<ExitCode, BoxError> {
    let action = rest
        .first()
        .ok_or("vttest needs an action: bless, check or show")?;
    let opts = &rest[1..];
    let dir = flag(opts, "--dir")?.map_or_else(vttest::default_dir, PathBuf::from);
    let mut only = Vec::new();
    for (i, a) in opts.iter().enumerate() {
        if a == "--menu" {
            let v = opts.get(i + 1).ok_or("--menu needs a number")?;
            only.push(v.parse::<u8>()?);
        }
    }
    if action == "review" {
        // Bookkeeping only: no run, no engine.
        let [menu] = only.as_slice() else {
            return Err("review needs exactly one --menu".into());
        };
        let pauses = flag(opts, "--pauses")?
            .ok_or("review needs --pauses <n,n,...>")?
            .split(',')
            .map(|p| p.trim().parse::<usize>())
            .collect::<Result<Vec<_>, _>>()?;
        let by = flag(opts, "--by")?.unwrap_or_default();
        let note = flag(opts, "--note")?;
        println!(
            "{}",
            vttest::mark_reviewed(&dir, *menu, &pauses, &by, note.as_deref())?
        );
        return Ok(ExitCode::SUCCESS);
    }
    // `bless --pause <p[,p...]> --reason <text>`, repeatable: each reason
    // applies to the pauses named since the previous reason.
    let mut rebless: Vec<(usize, String)> = Vec::new();
    let mut pending: Vec<usize> = Vec::new();
    for (i, a) in opts.iter().enumerate() {
        if a == "--pause" {
            let v = opts.get(i + 1).ok_or("--pause needs a number")?;
            for p in v.split(',') {
                pending.push(p.trim().parse()?);
            }
        } else if a == "--reason" {
            let r = opts.get(i + 1).ok_or("--reason needs a text")?;
            rebless.extend(pending.drain(..).map(|p| (p, r.clone())));
        }
    }
    if !pending.is_empty() {
        return Err("every --pause needs a following --reason".into());
    }
    let kind = engine_flag(opts)?;
    let verbose = action == "show" || has(opts, "--verbose");
    let replay = match vttest::replay(kind, &dir, &only, verbose)? {
        Ok(r) => r,
        Err(msg) => {
            eprintln!("SKIP vttest: {msg}");
            return Ok(ExitCode::from(2));
        }
    };
    match action.as_str() {
        "show" => Ok(ExitCode::SUCCESS),
        "bless" if !rebless.is_empty() => {
            for line in vttest::rebless_pauses(&dir, &replay, &rebless)? {
                println!("{line}");
            }
            Ok(ExitCode::SUCCESS)
        }
        "bless" => {
            for line in vttest::bless(&dir, &replay)? {
                println!("{line}");
            }
            println!("goldens are UNREVIEWED until a person reviews them (see the manifest)");
            Ok(ExitCode::SUCCESS)
        }
        "check" => {
            let manifest = vttest::load_manifest(&dir)?;
            let mismatches = vttest::check(&dir, &replay)?;
            for m in &replay.menus {
                let status = manifest
                    .menus
                    .iter()
                    .find(|e| e.id == m.id)
                    .map_or_else(|| "no goldens".to_string(), |e| e.review_summary());
                let bad = mismatches.iter().filter(|x| x.menu == m.id).count();
                println!(
                    "menu {:>2}: {:>3} pauses, {} mismatching ({status}){}",
                    m.id,
                    m.pauses.len(),
                    bad,
                    if m.notes.is_empty() {
                        String::new()
                    } else {
                        format!("; {}", m.notes.join("; "))
                    }
                );
            }
            for x in &mismatches {
                println!("MISMATCH menu {} pause {}:\n{}", x.menu, x.pause, x.detail);
            }
            Ok(if mismatches.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
        }
        other => Err(format!("unknown vttest action {other:?}").into()),
    }
}

fn engine_slug(kind: EngineKind) -> &'static str {
    match kind {
        EngineKind::Null => "null",
        EngineKind::Oracle => "oracle",
        EngineKind::VtCore => "vt-core",
    }
}

fn run(args: &[String]) -> Result<ExitCode, BoxError> {
    let Some(cmd) = args.first() else {
        eprintln!("{USAGE}");
        return Ok(ExitCode::from(2));
    };
    let rest = &args[1..];
    match cmd.as_str() {
        "fetch-oracle" => {
            let entry = store::ghostty_vt()?;
            if let Some(src) = flag(rest, "--from")? {
                let dest = store::install_from(&entry, &PathBuf::from(src))?;
                println!("installed and verified: {}", dest.display());
            } else {
                for line in store::fetch(&entry)? {
                    println!("{line}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        "fetch-externals" => {
            let from = flag(rest, "--from")?.map(PathBuf::from);
            for line in externals::fetch(from.as_deref())? {
                println!("{line}");
            }
            Ok(ExitCode::SUCCESS)
        }
        "esctest" => cmd_esctest(rest),
        "show-case" => {
            let kind = engine_flag(rest)?;
            let id = flag(rest, "--case")?.ok_or("show-case needs --case <id>")?;
            let root =
                flag(rest, "--corpus")?.map_or_else(corpus::default_corpus_dir, PathBuf::from);
            let case = corpus::Case::load(&root.join(&id))?;
            let mut e = kind
                .build(Size::new(case.meta.cols, case.meta.rows))?
                .ok_or("engine unavailable")?;
            let mut fed = 0;
            let end = case.stream.len();
            let mut points: Vec<(usize, String, Option<Size>)> = case
                .meta
                .events
                .iter()
                .map(|ev| {
                    let s = ev
                        .cols
                        .zip(ev.rows)
                        .map(|(c, r)| Size::new(c, r))
                        .filter(|_| ev.kind == corpus::EventKind::Resize);
                    (ev.at, ev.name.clone().unwrap_or_default(), s)
                })
                .collect();
            points.push((end, "end".into(), None));
            for (at, name, resize) in points {
                e.feed(&case.stream[fed..at]);
                fed = at;
                if let Some(s) = resize {
                    e.resize(s);
                    continue;
                }
                let snap = snapshot::Snapshot::capture(e.as_mut());
                println!(
                    "--- {name} @ byte {at}: cursor {},{} replies {:?}",
                    snap.cursor.row,
                    snap.cursor.col,
                    expect::escape(&snap.replies)
                );
                print!("{}", snap.text());
            }
            Ok(ExitCode::SUCCESS)
        }
        "record" => {
            let kind = engine_flag(rest)?;
            let script = PathBuf::from(
                flag(rest, "--script")?.ok_or("record needs --script <record.toml>")?,
            );
            let id = flag(rest, "--id")?.ok_or("record needs --id <suite/name>")?;
            let root =
                flag(rest, "--corpus")?.map_or_else(corpus::default_corpus_dir, PathBuf::from);
            let versions = flag(rest, "--program-version")?.unwrap_or_default();
            let session = record::load_session(&script)?;
            let rec = record::record(&session, kind)?;
            let dir = root.join(&id);
            record::write_case(&dir, &id, &script, &session, &rec, &versions)?;
            println!(
                "recorded {} bytes, {} checkpoints into {}",
                rec.stream.len(),
                rec.checkpoints.len(),
                dir.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        "expect" => {
            let kind = engine_flag(rest)?;
            let root =
                flag(rest, "--corpus")?.map_or_else(corpus::default_corpus_dir, PathBuf::from);
            let cases = corpus::load_all(&root)?;
            let factory = |s| kind.build(s);
            let Some(rep) = expect::run(&cases, &factory)? else {
                eprintln!("SKIP expect: engine unavailable (fetch the oracle first)");
                return Ok(ExitCode::from(2));
            };
            // Recorded oracle-versus-spec deviations only excuse the oracle.
            let devs = if kind == EngineKind::Oracle {
                expect::load_deviations(&root)?
            } else {
                Vec::new()
            };
            let name = kind
                .build(Size::new(80, 24))?
                .map_or_else(|| "unavailable".to_string(), |e| e.name().to_string());
            print!("{}", expect::render(&rep, &devs, &name));
            let bad = rep
                .mismatches
                .iter()
                .filter(|f| !expect::is_recorded(&devs, f))
                .count();
            Ok(if bad == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
        }
        "vttest" => cmd_vttest(rest),
        "pty-run" => {
            let sep = rest
                .iter()
                .position(|a| a == "--")
                .ok_or("pty-run needs `-- <program> [args...]`")?;
            let opts = &rest[..sep];
            let cmd = &rest[sep + 1..];
            let kind = engine_flag(opts)?;
            let size = size_flags(opts, 80, 24)?;
            let secs: u64 = flag(opts, "--max-secs")?.map_or(Ok(30), |s| s.parse())?;
            let prog = cmd.first().ok_or("missing program")?;
            let mut p = pty::Program::new(prog);
            p.args = cmd[1..].iter().map(Into::into).collect();
            let mut engine = kind.build(size)?.ok_or("engine unavailable")?;
            let mut bridge = pty::Bridge::spawn(&p, size)?;
            let w = bridge.run_until_exit(engine.as_mut(), std::time::Duration::from_secs(secs))?;
            let snap = snapshot::Snapshot::capture(engine.as_mut());
            print!("{}", snap.text());
            eprintln!(
                "pty-run: {w:?}, status {:?}, {} bytes from the program",
                bridge.status(),
                bridge.transcript().len()
            );
            Ok(ExitCode::SUCCESS)
        }
        "oracle-status" => match ghostty::availability() {
            Ok(None) => {
                println!("oracle ready");
                Ok(ExitCode::SUCCESS)
            }
            Ok(Some(msg)) => {
                println!("oracle not installed: {msg}");
                Ok(ExitCode::from(2))
            }
            Err(msg) => Err(format!("oracle present but unusable: {msg}").into()),
        },
        "diff" => {
            let engine =
                flag(rest, "--engine")?.ok_or("diff needs --engine <null|oracle|vt-core>")?;
            let kind = EngineKind::parse(&engine).ok_or_else(|| {
                format!("unknown engine {engine:?}; expected null, oracle or vt-core")
            })?;
            let root =
                flag(rest, "--corpus")?.map_or_else(corpus::default_corpus_dir, PathBuf::from);
            if let Some(msg) =
                ghostty::availability().map_err(|e| format!("oracle present but unusable: {e}"))?
            {
                eprintln!("cannot run the differential corpus: {msg}");
                return Ok(ExitCode::from(2));
            }
            let cases = corpus::load_all(&root)?;
            let allow = diff::load_allow_list(&root)?;
            let reference = |s| EngineKind::Oracle.build(s);
            let candidate = |s| kind.build(s);
            let report = diff::run_corpus(&cases, &reference, &candidate, &allow)?;
            print!("{}", report.render());
            Ok(if report.conforms() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
        }
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!("unknown command {other:?}\n{USAGE}").into()),
    }
}
