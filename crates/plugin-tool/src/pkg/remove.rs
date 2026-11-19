//! `remove ID [--purge] [--yes]` (spec 7.6, 9.6): uninstalls a plugin, its
//! grants, its lock entry, its cached archive and AOT artefacts; with
//! `--purge` also its storage and its keychain entries (asks first
//! unless `--yes`). Bundled plugins
//! can only be disabled.

use std::process::ExitCode;

use crabitty_plugin_package::store::Installer as _;

use super::{Args, Ctx, Outcome, confirm, plugin_id};

pub fn run(args: &[String]) -> Outcome {
    let a = Args::parse(args, &[], &["purge", "yes"])?;
    let id = plugin_id(a.pos.first(), "remove ID [--purge] [--yes]")?;
    let purge = a.flag("purge");
    if purge && !a.flag("yes") && !confirm(&format!("Delete {id} and everything it stored?")) {
        eprintln!("not removed (pass --yes to confirm --purge)");
        return Ok(ExitCode::from(1));
    }
    let ctx = Ctx::new()?;
    let mut inst = ctx.installer()?;
    inst.remove(&id, purge).map_err(|e| e.to_string())?;
    println!("removed {id}{}", if purge { " and its data" } else { "" });
    if purge {
        // Its keychain entries (spec 6.8): only its own service.
        let service = crabitty_plugin_host::seams::secret_service(id.as_str());
        match crabitty_keychain::platform().purge(&service) {
            Ok(0) => {}
            Ok(n) => println!(
                "removed {n} keychain entr{}",
                if n == 1 { "y" } else { "ies" }
            ),
            Err(crabitty_keychain::KeychainError::Unavailable(why)) => {
                println!("keychain not checked ({why})");
            }
            Err(e) => eprintln!("warning: its keychain entries were not removed: {e}"),
        }
    }
    Ok(ExitCode::SUCCESS)
}
