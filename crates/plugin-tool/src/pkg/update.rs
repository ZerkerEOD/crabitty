//! `update [ID] [--key KEY] [--grant CAP] [--yes] [--allow-downgrade]
//! [--allow-key-change]` (plugins spec 9.6, 10.1): refreshes the
//! registry's signed index on request, and installs the newer compatible
//! release of every plugin pinned in `plugins.lock` (or of `ID`) through the
//! same path as `install ID` (download checked against the index, signature,
//! key pinning, no silent downgrade, consent for new capabilities).

use std::process::ExitCode;

use hermitty_plugin_api::PluginId;

use super::{Args, Outcome};
use crate::registry_env;

const USAGE: &str =
    "update [ID] [--key KEY] [--grant CAP] [--yes] [--allow-downgrade] [--allow-key-change]";

pub fn run(args: &[String]) -> Outcome {
    let a = Args::parse(
        args,
        &["key", "grant"],
        &["yes", "allow-downgrade", "allow-key-change"],
    )?;
    let only = match a.pos.as_slice() {
        [] => None,
        [id] => Some(PluginId::parse(id).map_err(|e| format!("{id}: {e}"))?),
        _ => return Err(format!("usage: {USAGE}")),
    };
    let installed = crate::outdated::installed()?;
    let installed: Vec<_> = installed
        .into_iter()
        .filter(|(id, _)| only.as_ref().is_none_or(|o| o == id))
        .collect();
    if installed.is_empty() {
        println!(
            "{}",
            match &only {
                Some(id) => format!("{id} is not installed from a registry"),
                None => "no plugins installed from a registry".to_owned(),
            }
        );
        return Ok(ExitCode::SUCCESS);
    }
    let mut client = registry_env::open(false)?;
    let refreshed = client
        .refresh(registry_env::now())
        .map_err(|e| crate::registry_env::plain(&e))?;
    if refreshed.stale {
        eprintln!("warning: the registry index is older than 30 days; the registry may be frozen");
    }
    let index = refreshed.index;
    let host = hermitty_plugin_api::version::host_api();
    let mut code = ExitCode::SUCCESS;
    let mut any = false;
    for u in index.updates(installed.iter().map(|(i, v)| (i, v)), &host) {
        if u.installed_yanked {
            eprintln!(
                "warning: {} {} was withdrawn by the registry",
                u.id, u.installed
            );
        }
        let Some(v) = &u.available else { continue };
        let (Some(plugin), Some(release)) = (
            index.plugin(u.id.as_str()),
            index.plugin(u.id.as_str()).and_then(|p| p.release(v)),
        ) else {
            continue;
        };
        any = true;
        println!("updating {} {} -> {v}", u.id, u.installed);
        match super::install::install_release(&client, &index, plugin, release, &a) {
            Ok(c) if c == ExitCode::SUCCESS => {}
            Ok(c) => code = c,
            Err(e) => {
                eprintln!("{}: {}", u.id, registry_env::plain(&e));
                code = ExitCode::from(1);
            }
        }
    }
    if !any {
        println!("all up to date");
    }
    Ok(code)
}
