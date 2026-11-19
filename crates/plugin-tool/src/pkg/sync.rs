//! `sync [--from DIR]... [--yes] [--grant CAP]... [--prune]
//! [--allow-downgrade] [--allow-key-change]` (owner spec 5.6, spec 7.6):
//! installs exactly what `plugins.lock` pins, by hash, offline: archives
//! come from the archive cache or from `--from` directories. Grants are
//! never synced (spec 16): each plugin asks as at install. Plugins the lock
//! file does not list are reported, and removed with `--prune`. Entries
//! whose archive is only in a registry need the registry client (work
//! package WP-REG) and are reported.

use std::path::PathBuf;
use std::process::ExitCode;

use crabitty_plugin_package::installer::SyncAction;
use crabitty_plugin_package::lockfile::Source;
use crabitty_plugin_package::store::Installer as _;

use super::install::{confirm_update, consent, describe, explain};
use super::{Args, Ctx, Outcome};

pub fn run(args: &[String]) -> Outcome {
    let a = Args::parse(
        args,
        &["from", "grant", "key"],
        &["yes", "prune", "allow-downgrade", "allow-key-change"],
    )?;
    if !a.pos.is_empty() {
        return Err("usage: sync [--from DIR] [--yes] [--grant CAP] [--prune]".into());
    }
    let ctx = Ctx::new()?;
    let mut inst = ctx.installer()?;
    let keys = a
        .values("key")
        .into_iter()
        .map(super::public_key)
        .collect::<Result<Vec<_>, _>>()?;
    inst.set_extra_keys(keys);
    let lock = inst.read_lock().map_err(|e| e.to_string())?;
    let from: Vec<PathBuf> = a.values("from").into_iter().map(PathBuf::from).collect();
    let plan = inst.sync_plan(&lock).map_err(|e| e.to_string())?;
    let mut failed = 0;
    for step in plan {
        match step {
            SyncAction::Current(e) => println!("{} {}: up to date", e.id, e.version),
            SyncAction::Install(e) => {
                let Some((bytes, sig)) = inst
                    .find_archive(&e.sha256, &from)
                    .map_err(|e| e.to_string())?
                else {
                    let hint = match &e.source {
                        Source::Registry(url) => format!(
                            "it comes from the registry {url}, which needs the registry client"
                        ),
                        _ => "pass the directory holding it with --from".into(),
                    };
                    eprintln!(
                        "{} {}: archive sha256 {} not found; {hint}",
                        e.id, e.version, e.sha256
                    );
                    failed += 1;
                    continue;
                };
                let mut staged = match inst.stage_from(&bytes, sig.as_deref(), e.source.clone()) {
                    Ok(s) => s,
                    Err(err) => {
                        eprintln!("{}: {}", e.id, explain(err));
                        failed += 1;
                        continue;
                    }
                };
                if staged.manifest.id.as_str() != e.id
                    || staged.manifest.version.to_string() != e.version
                {
                    eprintln!(
                        "{}: the archive with that hash is {} {}, not what the lock file says",
                        e.id, staged.manifest.id, staged.manifest.version
                    );
                    failed += 1;
                    continue;
                }
                describe(&staged);
                if !confirm_update(&mut staged, &a) {
                    failed += 1;
                    continue;
                }
                match consent(&staged, &a)? {
                    None => {
                        println!("{}: skipped", e.id);
                        failed += 1;
                    }
                    Some(granted) => match inst.commit(staged, &granted) {
                        Ok(()) => println!("{} {}: installed", e.id, e.version),
                        Err(err) => {
                            eprintln!("{}: {}", e.id, explain(err));
                            failed += 1;
                        }
                    },
                }
            }
            SyncAction::Extra(id) => {
                if a.flag("prune") {
                    inst.remove(&id, false).map_err(|e| e.to_string())?;
                    println!("{id}: removed (not in the lock file)");
                } else {
                    println!("{id}: installed but not in the lock file (--prune removes it)");
                }
            }
        }
    }
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}
