//! Command-line front end.
//!
//! ```text
//! fetch    [--cache <dir>] [--from <dir>]   download (or copy) the pinned UCD files, verified
//! generate [--cache <dir>] [--root <dir>]   write the tables and test data from the cache
//! check    [--cache <dir>] [--root <dir>]   regenerate in memory; exit 1 if anything differs
//! ```
//!
//! Only `fetch` without `--from` uses the network. Exit codes: 0 success, 1
//! `check` found differences, 2 error.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use crabitty_vt_unicode_gen::{BoxError, diff, render, repo_root, store, write};

const USAGE: &str = "usage:
  fetch    [--cache <dir>] [--from <dir>]
  generate [--cache <dir>] [--root <dir>]
  check    [--cache <dir>] [--root <dir>]";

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

fn flag(args: &[String], name: &str) -> Result<Option<PathBuf>, BoxError> {
    match args.iter().position(|a| a == name) {
        None => Ok(None),
        Some(i) => args
            .get(i + 1)
            .map(|v| Some(PathBuf::from(v)))
            .ok_or_else(|| format!("{name} needs a value").into()),
    }
}

fn run(args: &[String]) -> Result<ExitCode, BoxError> {
    let Some(cmd) = args.first() else {
        eprintln!("{USAGE}");
        return Ok(ExitCode::from(2));
    };
    let rest = &args[1..];
    let manifest = store::Manifest::pinned()?;
    let cache = match flag(rest, "--cache")? {
        Some(p) => p,
        None => store::default_cache_dir(&manifest.version)?,
    };
    let root = flag(rest, "--root")?.unwrap_or_else(repo_root);
    match cmd.as_str() {
        "fetch" => {
            let from = flag(rest, "--from")?;
            for line in store::fetch(&manifest, &cache, from.as_deref())? {
                println!("{line}");
            }
            Ok(ExitCode::SUCCESS)
        }
        "generate" => {
            let (outputs, table) = render(&manifest, &cache)?;
            write(&root, &outputs)?;
            let (t, m, l, c) = table.sizes();
            println!(
                "Unicode {}: table {} bytes (top {t}, mid {m}, leaf {l}, classes {c}; \
                 leaf block {}, mid block {}, {} classes)",
                manifest.version,
                table.total_bytes(),
                1u32 << table.lo_bits,
                1u32 << table.mid_bits,
                table.classes.len()
            );
            for o in &outputs {
                println!("wrote {}", o.path);
            }
            Ok(ExitCode::SUCCESS)
        }
        "check" => {
            let (outputs, _) = render(&manifest, &cache)?;
            let stale = diff(&root, &outputs);
            if stale.is_empty() {
                println!(
                    "generated Unicode {} files are up to date",
                    manifest.version
                );
                Ok(ExitCode::SUCCESS)
            } else {
                for p in &stale {
                    eprintln!("differs from the generator output: {p}");
                }
                eprintln!(
                    "run `cargo run -p {} -- generate` and commit the result",
                    env!("CARGO_PKG_NAME")
                );
                Ok(ExitCode::from(1))
            }
        }
        _ => {
            eprintln!("{USAGE}");
            Ok(ExitCode::from(2))
        }
    }
}
