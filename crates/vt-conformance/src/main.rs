//! Command-line front end for the conformance rig.
//!
//! ```text
//! fetch-oracle [--from <file>]   download (or install a local copy of) the pinned oracle
//! oracle-status                  say whether the oracle is cached and verified
//! diff --engine <null|oracle|vt-core> [--corpus <dir>]
//!                                run the corpus: candidate engine vs the oracle
//! ```
//!
//! Exit codes for `diff`: 0 conforms, 1 divergences found, 2 the run could not
//! happen (for example the oracle is not cached).

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use hermitty_vt_conformance::{BoxError, EngineKind, corpus, diff, ghostty, store};

const USAGE: &str = "usage:
  fetch-oracle [--from <file>]
  oracle-status
  diff --engine <null|oracle|vt-core> [--corpus <dir>]";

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
