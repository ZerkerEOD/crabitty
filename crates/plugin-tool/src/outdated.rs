//! `outdated [--offline]` (plugins spec 10.1: update checks only on
//! request): compares the plugins pinned in `plugins.lock` with the
//! registry's signed index and lists newer compatible versions, the
//! capabilities they add (an update re-prompts for those), and installed
//! versions the registry has yanked. Changes nothing; `update` installs.

use std::process::ExitCode;

use crabitty_plugin_api::PluginId;
use crabitty_plugin_package::lockfile::LockFile;

use crate::registry_env;

/// Largest lock file read.
const MAX_LOCK_BYTES: u64 = 1 << 20;

/// The plugins pinned in `plugins.lock`.
pub(crate) fn installed() -> Result<Vec<(PluginId, semver::Version)>, String> {
    let Some(dir) = registry_env::config_dir() else {
        return Ok(Vec::new());
    };
    let path = dir.join("plugins.lock");
    let text = match std::fs::metadata(&path) {
        Ok(m) if m.len() > MAX_LOCK_BYTES => {
            return Err(format!("{}: too large", path.display()));
        }
        Ok(_) => std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let lock = LockFile::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = Vec::new();
    for e in lock.plugins {
        match (PluginId::parse(&e.id), semver::Version::parse(&e.version)) {
            (Ok(id), Ok(v)) => out.push((id, v)),
            _ => eprintln!(
                "warning: {}: skipping malformed entry {:?}",
                path.display(),
                e.id
            ),
        }
    }
    Ok(out)
}

/// Runs `outdated`.
pub fn run(args: &[String]) -> ExitCode {
    let mut offline = false;
    for a in args {
        match a.as_str() {
            "--offline" => offline = true,
            other => {
                eprintln!("unknown argument {other:?}\nusage: outdated [--offline]");
                return ExitCode::from(2);
            }
        }
    }
    let installed = match installed() {
        Ok(i) => i,
        Err(e) => {
            eprintln!("{}", registry_env::plain(&e));
            return ExitCode::from(1);
        }
    };
    if installed.is_empty() {
        println!("no plugins installed from a registry");
        return ExitCode::SUCCESS;
    }
    let idx = match crate::search::load_index(offline) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("{}", registry_env::plain(&e));
            return ExitCode::from(1);
        }
    };
    let host = crabitty_plugin_api::version::host_api();
    let updates = idx.updates(installed.iter().map(|(i, v)| (i, v)), &host);
    if updates.is_empty() {
        println!("all {} plugins are up to date", installed.len());
        return ExitCode::SUCCESS;
    }
    for u in updates {
        let available = u
            .available
            .as_ref()
            .map_or_else(|| "-".to_owned(), ToString::to_string);
        let mut notes = Vec::new();
        if u.installed_yanked {
            notes.push("installed version yanked".to_owned());
        }
        if !u.new_capabilities.is_empty() {
            notes.push(format!(
                "new capabilities: {}",
                u.new_capabilities.join(", ")
            ));
        }
        println!(
            "{:<40} {:<14} -> {:<14} {}",
            u.id.as_str(),
            u.installed.to_string(),
            available,
            notes.join("; ")
        );
    }
    ExitCode::SUCCESS
}
