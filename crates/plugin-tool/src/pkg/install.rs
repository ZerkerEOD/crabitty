//! `install FILE [--sig SIG] [--key KEY]... [--grant CAP]... [--yes]
//! [--allow-downgrade] [--allow-key-change]` (spec 7.2 to 7.5, 9.6).
//!
//! Reads the package and its signature (`FILE.minisig` unless `--sig`),
//! verifies and checks it without writing anything, shows what it is and
//! what it asks for, and installs only after consent: `--yes` or an
//! answer on the terminal. Capabilities that need their own confirmation
//! ("individual") are granted only by `--grant CAP` or a yes on the
//! terminal; first-use capabilities are asked when used; "never" cells are
//! never granted. Installing by registry id needs the registry client
//! (work package WP-REG) and is refused here.

use std::process::ExitCode;

use hermitty_plugin_api::{Capability, GrantMode};
use hermitty_plugin_package::fsutil::read_capped;
use hermitty_plugin_package::installer::sig_path;
use hermitty_plugin_package::lockfile::Source;
use hermitty_plugin_package::rollback::UpdateCheck;
use hermitty_plugin_package::store::{InstallError, Installer as _, Staged, limits};

use super::{Args, Ctx, Outcome, confirm, plain, public_key};

const USAGE: &str = "install FILE [--sig SIG] [--key KEY] [--grant CAP] [--yes] \
                     [--allow-downgrade] [--allow-key-change]";

pub fn run(args: &[String]) -> Outcome {
    let a = Args::parse(
        args,
        &["sig", "key", "grant"],
        &["yes", "allow-downgrade", "allow-key-change"],
    )?;
    let [file] = a.pos.as_slice() else {
        return Err(format!("usage: {USAGE}"));
    };
    let path = std::path::Path::new(file);
    if !path.exists() && hermitty_plugin_api::PluginId::parse(file).is_ok() {
        return Err(format!(
            "{file}: installing by id needs the plugin registry, which this build does not \
             include yet; download the package and install the file"
        ));
    }
    let bytes = read_capped(path, limits::MAX_ARCHIVE)
        .map_err(|e| format!("{file}: {e}"))?
        .ok_or_else(|| format!("{file}: no such file"))?;
    let sig_file = a
        .value("sig")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| sig_path(path));
    let sig = match read_capped(&sig_file, 4096) {
        Ok(Some(b)) => Some(String::from_utf8(b).map_err(|_| "the signature is not text")?),
        Ok(None) if a.value("sig").is_some() => {
            return Err(format!("{}: no such file", sig_file.display()));
        }
        Ok(None) => None,
        Err(e) => return Err(format!("{}: {e}", sig_file.display())),
    };
    let ctx = Ctx::new()?;
    let mut inst = ctx.installer()?;
    let keys = a
        .values("key")
        .into_iter()
        .map(public_key)
        .collect::<Result<Vec<_>, _>>()?;
    inst.set_extra_keys(keys);
    // AOT compile at install (spec 4.3): WP-HOST installs a hook here that
    // runs this tool's `compile` subcommand for the new component
    // (`inst.set_aot_hook(...)`). Until then the host compiles on the
    // first activation's cache miss.
    let source = Source::File(
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .into_owned(),
    );
    let mut staged = inst
        .stage_from(&bytes, sig.as_deref(), source)
        .map_err(explain)?;
    describe(&staged);
    if staged.update == Some(UpdateCheck::Current) {
        println!("already installed; nothing to do");
        return Ok(ExitCode::SUCCESS);
    }
    if !confirm_update(&mut staged, &a) {
        return Ok(ExitCode::from(1));
    }
    let Some(granted) = consent(&staged, &a)? else {
        println!("not installed");
        return Ok(ExitCode::from(1));
    };
    let m = staged.manifest.clone();
    inst.commit(staged, &granted).map_err(explain)?;
    println!("installed {} {}", m.id, m.version);
    Ok(ExitCode::SUCCESS)
}

/// A message with the next step for the common failures.
pub(super) fn explain(e: InstallError) -> String {
    match e {
        InstallError::Signature(hermitty_plugin_package::signature::VerifyError::BadSignature) => {
            "the signature does not verify with any known key; if you trust the publisher, \
             pass their public key with --key"
                .into()
        }
        e => e.to_string(),
    }
}

/// Prints what the package is.
pub(super) fn describe(s: &Staged) {
    let m = &s.manifest;
    println!("{} {} ({})", m.id, m.version, plain(&m.name));
    if !m.publisher.is_empty() {
        println!("  publisher (as the package says): {}", plain(&m.publisher));
    }
    println!("  trust: {}", s.trust.label());
    if let Some(v) = &s.verified {
        println!("  signed by key {}", v.key);
    }
    if s.trust.is_untrusted() {
        println!(
            "  warning: this plugin is not endorsed by the project; install it only if you \
             trust where it came from"
        );
    }
    if let Some(u) = &s.update {
        println!("  update: {}", u.describe());
    }
}

/// Asks for (or takes from flags) the confirmations a downgrade or key
/// change needs.
pub(super) fn confirm_update(s: &mut Staged, a: &Args) -> bool {
    match s.missing_confirmation() {
        None => true,
        Some(UpdateCheck::Downgrade) => {
            s.confirmed.downgrade =
                a.flag("allow-downgrade") || confirm("warning: install the older version anyway?");
            if !s.confirmed.downgrade {
                eprintln!("refused: pass --allow-downgrade to install an older version");
            }
            s.confirmed.downgrade
        }
        Some(_) => {
            s.confirmed.key_change = a.flag("allow-key-change")
                || confirm(
                    "WARNING: the signer changed; this can mean the package was replaced by someone else. Continue?",
                );
            if !s.confirmed.key_change {
                eprintln!("refused: pass --allow-key-change if you know why the signer changed");
            }
            s.confirmed.key_change
        }
    }
}

/// Shows the capabilities the package asks for (new ones only, for an
/// update) and returns the ones to grant, or `None` without consent.
pub(super) fn consent(s: &Staged, a: &Args) -> Result<Option<Vec<Capability>>, String> {
    let wanted: Vec<Capability> = a
        .values("grant")
        .into_iter()
        .map(|c| Capability::parse(c).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    let m = &s.manifest;
    let mut granted = Vec::new();
    let mut individual = Vec::new();
    if !s.new_capabilities.is_empty() {
        println!(
            "  {}capabilities:",
            if s.update.is_some() { "new " } else { "" }
        );
    }
    for c in &s.new_capabilities {
        let mode = c.grant(s.trust, m.kind);
        let note = match mode {
            GrantMode::Declared | GrantMode::Install => "granted with this install",
            GrantMode::Individual => "needs its own yes",
            GrantMode::FirstUse => "asked when first used",
            GrantMode::Never => "never granted at this trust level",
        };
        println!(
            "    {:<40} {:<7} {note}",
            c.to_string(),
            format!("{:?}", c.risk())
        );
        match mode {
            GrantMode::Declared | GrantMode::Install => granted.push(c.clone()),
            GrantMode::Individual => individual.push(c.clone()),
            GrantMode::FirstUse | GrantMode::Never => {}
        }
    }
    for w in &wanted {
        if !s.manifest.capabilities.contains(w) {
            return Err(format!("--grant {w}: the plugin does not declare it"));
        }
    }
    if !(a.flag("yes") || confirm("Install?")) {
        return Ok(None);
    }
    for c in individual {
        if wanted.contains(&c) || confirm(&format!("Allow {c}?")) {
            granted.push(c);
        } else {
            println!("    {c}: not granted (grant it later with `grants ID --grant {c}`)");
        }
    }
    Ok(Some(granted))
}
