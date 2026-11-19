//! `dev DIR`, `dev --remove ID`, `dev` (spec 4.9): registers an unpacked
//! plugin directory for developer mode. The host loads it (Unsigned, badge
//! "dev"), watches it and reloads on change, only while
//! `plugins.developer_mode = true`; never for a bundled plugin's id, never
//! from the registry.

use std::process::ExitCode;

use super::{Args, Ctx, Outcome};

pub fn run(args: &[String]) -> Outcome {
    let a = Args::parse(args, &["remove"], &[])?;
    let ctx = Ctx::new()?;
    let mut inst = ctx.installer()?;
    if let Some(id) = a.value("remove") {
        let id = crabitty_plugin_api::PluginId::parse(id).map_err(|e| e.to_string())?;
        return if inst.dev_unregister(&id).map_err(|e| e.to_string())? {
            println!("{id} is no longer loaded from its directory");
            Ok(ExitCode::SUCCESS)
        } else {
            Err(format!("{id} is not a development directory"))
        };
    }
    match a.pos.as_slice() {
        [] => {
            let list = inst.dev_entries().map_err(|e| e.to_string())?.dev;
            if list.is_empty() {
                println!("no development directories");
            }
            for d in list {
                println!("{:<40} {}", d.id.to_string(), d.path);
            }
            Ok(ExitCode::SUCCESS)
        }
        [dir] => {
            let e = inst
                .dev_register(std::path::Path::new(dir))
                .map_err(|e| e.to_string())?;
            println!("{} is loaded from {} (unsigned, dev)", e.id, e.path);
            if !ctx.plugins().developer_mode {
                println!("note: set plugins.developer_mode = true in your config for it to load");
            }
            Ok(ExitCode::SUCCESS)
        }
        _ => Err("usage: dev [DIR | --remove ID]".into()),
    }
}
