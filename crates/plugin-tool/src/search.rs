//! `search [--offline] [TEXT...]` (plugins spec 9.6 and 10): refreshes
//! the configured registry's signed index (one request, conditional, only
//! because the user asked) and searches it; `--offline` searches the
//! cached index without any request. A refresh that fails falls back to
//! the cached index with a warning.

use std::process::ExitCode;

use hermitty_plugin_registry::{RegistryError, RegistryIndex};

use crate::registry_env;

/// Loads the index: refreshed unless `offline`, else (or on failure) the
/// verified cache. Prints the freeze warning.
pub(crate) fn load_index(offline: bool) -> Result<RegistryIndex, String> {
    let mut client = registry_env::open(offline)?;
    let now = registry_env::now();
    if !offline {
        match client.refresh(now) {
            Ok(r) => {
                if r.stale {
                    eprintln!(
                        "warning: the registry index was generated more than 30 days ago; the registry may be frozen"
                    );
                }
                return Ok(r.index);
            }
            Err(
                e @ (RegistryError::NotConfigured
                | RegistryError::KeyNotPinned
                | RegistryError::Config(_)),
            ) => {
                return Err(e.to_string());
            }
            Err(e) => {
                eprintln!("warning: {}", registry_env::plain(&e));
                eprintln!("warning: using the cached index");
            }
        }
    }
    let cached = client.cached().map_err(|e| e.to_string())?;
    let idx = cached
        .ok_or_else(|| "no cached registry index (run without --offline to fetch it)".to_owned())?;
    if idx.is_stale(now) {
        eprintln!("warning: the cached registry index is more than 30 days old");
    }
    Ok(idx)
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}

/// Runs `search`.
pub fn run(args: &[String]) -> ExitCode {
    let offline = args.iter().any(|a| a == "--offline");
    let terms: Vec<&str> = args
        .iter()
        .filter(|a| *a != "--offline")
        .map(String::as_str)
        .collect();
    if let Some(bad) = terms.iter().find(|t| t.starts_with("--")) {
        eprintln!("unknown option {bad}\nusage: search [--offline] [TEXT...]");
        return ExitCode::from(2);
    }
    let idx = match load_index(offline) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("{}", registry_env::plain(&e));
            return ExitCode::from(1);
        }
    };
    let host = hermitty_plugin_api::version::host_api();
    let hits = idx.search(&terms.join(" "));
    if hits.is_empty() {
        println!("no plugins match");
        return ExitCode::SUCCESS;
    }
    for p in hits {
        let version = match p.resolve(None, &host) {
            Some(r) => r.version.clone(),
            None => format!("(none for API {host})"),
        };
        println!("{:<40} {:<14} {}", p.id, version, p.name);
        let d = first_line(&p.description);
        if !d.is_empty() || !p.publisher.is_empty() {
            let by = if p.publisher.is_empty() {
                String::new()
            } else {
                format!(" (by {})", p.publisher)
            };
            println!("    {d}{by}");
        }
    }
    ExitCode::SUCCESS
}
